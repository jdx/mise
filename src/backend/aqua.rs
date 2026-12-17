use crate::backend::backend_type::BackendType;
use crate::backend::elf_glibc;
use crate::backend::options::{BackendOptions, VersionOrder};
use crate::backend::{PartialReleaseDate, SecurityFeature, VersionInfo};

use crate::args::BackendArg;
use crate::backend::http::HttpBackend;
use crate::backend::platform_target::PlatformTarget;
use crate::backend::static_helpers::{
    ensure_plain_bin_name, ensure_safe_relative_bin_path, forget_locked_login,
    get_filename_from_url, lock_url, rename_binary_name, resolve_lock_url, with_login_of,
};
use crate::config::{Settings, SettingsExt};
use crate::duration::parse_into_timestamp;
use crate::file::{ExtractOptions, ExtractionFormat};
use crate::http::HTTP;
use crate::install_context::InstallContext;
use crate::lockfile::{ChecksumSource, PlatformInfo, ProvenanceType};
use crate::path::{Path, PathBuf, PathExt};
use crate::plugins::VERSION_REGEX;
use crate::registry::REGISTRY;
use crate::toolset::{EPHEMERAL_OPT_KEYS, ToolRequest, ToolVersion, ToolVersionOptions};
use crate::ui::progress_report::SingleReport;
use crate::{
    aqua::aqua_registry_wrapper::{
        AQUA_REGISTRY, AquaChecksum, AquaChecksumType, AquaCosign, AquaGithubArtifactAttestations,
        AquaMinisign, AquaMinisignType, AquaPackage, AquaPackageType,
    },
    cache::{CacheManager, CacheManagerBuilder},
};
use crate::{
    backend::{self, Backend, MISE_BINS_DIR, strict_metadata},
    config::Config,
};
use crate::{file, github, minisign};
use aqua_registry::AquaRegistryError;
use async_trait::async_trait;
use eyre::{ContextCompat, Result, WrapErr, bail, eyre};
use indexmap::IndexSet;
use itertools::Itertools;
use regex::Regex;
use std::borrow::Cow;
use std::fmt::Debug;
use std::sync::LazyLock;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    sync::Arc,
};
use url::Url;

#[derive(Debug)]
pub(crate) struct AquaBackend {
    ba: Arc<BackendArg>,
    id: String,
    version_tags_cache: CacheManager<Vec<(String, String)>>,
    verification_target: Option<PlatformTarget>,
    /// The tool's `libc` option, set on the copy that installs or locks it. See
    /// [`AquaBackend::with_tool_libc`].
    tool_libc: Option<&'static str>,
    /// Set for the second attempt of an install whose glibc build the host
    /// cannot run. See [`AquaBackend::keeping_registry_asset`].
    keep_registry_asset: bool,
}

/// What [`AquaBackend::install`] unpacks: the resolved package, the archive on
/// disk, and whether this asset is the libc sibling of the registry default.
struct AquaInstall<'a> {
    tv: &'a ToolVersion,
    pkg: &'a AquaPackage,
    version: &'a str,
    tarball_path: &'a Path,
    filename: &'a str,
    selected_libc_sibling: bool,
}

#[derive(Debug, Clone, Copy)]
struct AquaOptions<'a> {
    values: BackendOptions<'a>,
}

struct MinisignCheck<'a> {
    artifact_path: &'a Path,
    artifact_filename: &'a str,
    pkg: &'a AquaPackage,
    config: &'a AquaMinisign,
    checksum: Option<&'a AquaChecksum>,
    version: &'a str,
    download_dir: &'a Path,
    progress: Option<&'a dyn SingleReport>,
}

impl<'a> AquaOptions<'a> {
    fn new(raw: &'a ToolVersionOptions) -> Self {
        Self {
            values: BackendOptions::new(raw),
        }
    }

    fn symlink_bins(&self) -> bool {
        self.values.bool("symlink_bins")
    }

    /// The `rename_exe` option as written: a new name for the package's executable, or a
    /// table of executable name (or glob) = new name.
    fn rename_exe(&self) -> Option<&'a toml::Value> {
        self.values.raw().opts.get("rename_exe")
    }

    /// The per-tool `libc` option, normalized to `gnu` or `musl`.
    fn libc(&self) -> Result<Option<&'static str>> {
        self.values.libc("aqua")
    }

    /// The per-tool `slsa_signer_identity` and `slsa_signer_issuer` options. They supply the
    /// expected SLSA signer when the registry entry names the provenance asset but not who
    /// signed it, and take precedence over registry metadata.
    fn slsa_signer(&self) -> Result<Option<(&'a str, &'a str)>> {
        // A present but empty or non-string value is an error: skipping it would silently
        // turn off the SLSA check the user asked for.
        let signer_option = |key: &str| -> Result<Option<&'a str>> {
            let Some(value) = self.values.raw().opts.get(key) else {
                return Ok(None);
            };
            match value.as_str() {
                Some(s) if !s.is_empty() => Ok(Some(s)),
                _ => bail!("invalid aqua `{key}` option {value}: expected a non-empty string"),
            }
        };
        match (
            signer_option("slsa_signer_identity")?,
            signer_option("slsa_signer_issuer")?,
        ) {
            (Some(identity), Some(issuer)) => Ok(Some((identity, issuer))),
            (None, None) => Ok(None),
            _ => bail!("aqua `slsa_signer_identity` and `slsa_signer_issuer` must be set together"),
        }
    }

    fn var(&self, name: &str) -> Result<Option<String>> {
        self.canonical_var_options()?
            .get(name)
            .map(|value| toml_string_var(&format!("vars.{name}"), value).map(Some))
            .unwrap_or(Ok(None))
    }

    fn lockfile_options(&self) -> Result<BTreeMap<String, String>> {
        let mut options: BTreeMap<String, String> = self
            .canonical_var_options()?
            .into_iter()
            .filter_map(|(key, value)| {
                toml_value_to_string(value).map(|value| (format!("vars.{key}"), value))
            })
            .collect();
        if let Some(libc) = self.libc()? {
            options.insert("libc".to_string(), libc.to_string());
        }
        Ok(options)
    }

    fn canonical_var_options(&self) -> Result<BTreeMap<String, &toml::Value>> {
        let mut vars = BTreeMap::new();
        for (key, value) in self.values.raw().iter() {
            if matches!(
                key.as_str(),
                "symlink_bins"
                    | "rename_exe"
                    | "libc"
                    | "slsa_signer_identity"
                    | "slsa_signer_issuer"
            ) || EPHEMERAL_OPT_KEYS.contains(&key.as_str())
            {
                continue;
            }

            if key == "vars" {
                if let toml::Value::Table(table) = value {
                    Self::insert_nested_var_options(&mut vars, table)?;
                }
                continue;
            }

            let key = if let Some(key) = key.strip_prefix("vars.") {
                key.to_string()
            } else {
                key.clone()
            };
            Self::insert_var_option(&mut vars, key, value)?;
        }
        Ok(vars)
    }

    fn insert_var_option<'b>(
        result: &mut BTreeMap<String, &'b toml::Value>,
        key: String,
        value: &'b toml::Value,
    ) -> Result<()> {
        if result.contains_key(&key) {
            bail!("conflicting aqua var `{key}`: use only one spelling");
        }
        result.insert(key, value);
        Ok(())
    }

    fn insert_nested_var_options<'b>(
        result: &mut BTreeMap<String, &'b toml::Value>,
        table: &'b toml::Table,
    ) -> Result<()> {
        for (key, value) in table {
            Self::insert_var_option(result, key.clone(), value)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AquaFileLink {
    src: PathBuf,
    dst: PathBuf,
    hard: bool,
    explicit_link: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GithubAttestationStatus {
    Verified,
    Unavailable,
}

/// What `install_version_` needs before it fetches anything, and the point at which aqua can
/// already tell that a version is not installable on this machine.
/// The version as aqua templates it (`{{.Version}}`), and the release tag it
/// names, when mise knows it.
#[derive(Clone, Copy)]
struct AquaVersion<'a> {
    v: &'a str,
    release_tag: Option<&'a str>,
}

/// What the lockfile's checksum for this platform stood for before the install
/// wrote to the entry.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LockedChecksum {
    /// The lockfile had none; a checksum now in the entry is this install's.
    Absent,
    /// It came without its URL, as a lockfile that is not trusted keeps it: it
    /// pins the bytes and replaces no check.
    Pinned,
    /// It stands for a download that was verified when the lockfile was written
    /// ([`PlatformInfo::has_vouched_checksum`]).
    Vouched,
}

struct ResolvedPackage {
    platform_key: String,
    existing_platform: Option<String>,
    existing_url_api: Option<String>,
    pkg: AquaPackage,
    v: String,
    v_prefixed: Option<String>,
    /// `v`, when it is the release tag and not a guess: the tag was listed, or
    /// is in the lockfile's URL and maps back to the version, or the recipe's
    /// `version_prefix` makes it.
    release_tag: Option<String>,
}

/// The versions an aqua fuzzy `query` selects. Resolution runs this for every
/// aqua tool, so only `latest`, which has a fixed pattern, uses a regex; any
/// other query is matched as a literal, optionally followed by `-` or `.` and
/// at least one more character.
pub(crate) fn aqua_fuzzy_match(
    versions: Vec<String>,
    query: &str,
    filter_prereleases: bool,
) -> Vec<String> {
    static LATEST: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\D*[0-9].*([-.].+)?$").unwrap());
    let latest = query == "latest";
    let exact = if latest {
        r"\D*[0-9].*".to_string()
    } else {
        regex::escape(query)
    };
    let matches = |v: &str| {
        if latest {
            return LATEST.is_match(v);
        }
        v.strip_prefix(query).is_some_and(|rest| {
            rest.is_empty()
                || rest
                    .strip_prefix(['-', '.'])
                    .is_some_and(|tail| !tail.is_empty() && !tail.contains('\n'))
        })
    };
    versions
        .into_iter()
        .filter(|v| {
            if exact == *v {
                return true;
            }
            if filter_prereleases && VERSION_REGEX.is_match(v) {
                return false;
            }
            matches(v)
        })
        .collect()
}

#[async_trait]
impl Backend for AquaBackend {
    fn version_order(&self, opts: &ToolVersionOptions) -> Result<VersionOrder> {
        VersionOrder::from_options_or(opts, self.ba.registry_version_order().unwrap_or_default())
    }

    fn resolves_locked_url_from_checksum(&self) -> bool {
        true
    }

    fn get_type(&self) -> BackendType {
        BackendType::Aqua
    }

    async fn description(&self) -> Option<String> {
        // `self.id`, not `ba.tool_name`: the registry is keyed by aqua package name, and
        // `from_arg` is what turns a bare `jq` into `jqlang/jq`. Looking it up by the
        // short name misses every tool named the usual way, and `.ok()` hides that.
        AQUA_REGISTRY
            .package(&self.id)
            .await
            .ok()
            .and_then(|p| p.description.clone())
    }

    /// By the package's repository, not the aqua package name: `kubernetes/kubectl`
    /// is released from kubernetes/kubernetes. A version or platform override can name
    /// another repository, so the package is resolved as an install resolves
    /// it: by the version's release tag, which picks one override where the
    /// version alone can match several. Not validated: a release this platform
    /// can't install still comes from that repository. Finding the tag can
    /// list the repository's releases, so it is only done when an override
    /// names another repository.
    async fn advisory_queries(
        &self,
        _config: &Arc<Config>,
        tv: &ToolVersion,
    ) -> Vec<crate::audit::AdvisoryQuery> {
        let Ok(pkg) = AQUA_REGISTRY.package(&self.id).await else {
            return vec![];
        };
        let pkg = if pkg.overrides_name_other_repositories() {
            let Ok(ResolvedPackage { pkg, .. }) = self.resolve_package(tv).await else {
                return vec![];
            };
            pkg
        } else {
            pkg
        };
        crate::audit::github_queries(&pkg.repo_owner, &pkg.repo_name, &tv.version)
    }

    async fn install_operation_count(&self, tv: &ToolVersion, _ctx: &InstallContext) -> usize {
        let pkg = match self.package_with_version_candidates(tv).await {
            Ok(pkg) => pkg,
            Err(_) => return 3, // fall back to default
        };
        let format = pkg
            .format(&tv.version, os().as_ref(), arch().as_ref())
            .unwrap_or_default();

        let mut count = 1; // download
        // Count checksum operation if explicitly configured OR if this is a GitHub release
        // (GitHub API may provide a digest even without explicit checksum config)
        if pkg.checksum.as_ref().is_some_and(|c| c.enabled())
            || pkg.package_type() == AquaPackageType::GithubRelease
        {
            count += 1;
        }
        if needs_extraction(format, &pkg.package_type()) {
            count += 1;
        }
        count
    }

    async fn security_info(&self) -> Vec<SecurityFeature> {
        // Keyed by aqua package name, same as `description` above.
        let pkg = match AQUA_REGISTRY.package(&self.id).await {
            Ok(pkg) => pkg,
            Err(_) => return vec![],
        };

        // Release assets inform only the checksum entry: mise can verify the
        // GitHub API digest even without checksum config.
        let release_assets = if !pkg.repo_owner.is_empty() && !pkg.repo_name.is_empty() {
            let repo = format!("{}/{}", pkg.repo_owner, pkg.repo_name);
            github::list_releases(&repo)
                .await
                .ok()
                .and_then(|releases| releases.first().cloned())
                .map(|r| r.assets)
                .unwrap_or_default()
        } else {
            vec![]
        };

        Self::security_features(&pkg, &release_assets)
    }

    fn ba(&self) -> &Arc<BackendArg> {
        &self.ba
    }

    async fn _list_remote_versions(&self, config: &Arc<Config>) -> Result<Vec<VersionInfo>> {
        Ok(self._list_remote_versions_checked(config).await?.0)
    }

    async fn _list_remote_versions_checked(
        &self,
        _config: &Arc<Config>,
    ) -> Result<(Vec<VersionInfo>, bool)> {
        let pkg = match AQUA_REGISTRY.package(&self.id).await {
            Ok(pkg) => pkg,
            Err(e) => {
                backend::record_version_listing_failure(&self.ba, &e);
                warn_once!("Remote versions cannot be fetched for {}: {e:#}", self.id);
                return Ok((vec![], false));
            }
        };

        if pkg.repo_owner.is_empty() || pkg.repo_name.is_empty() {
            warn_once!(
                "aqua package {} has no repo_owner and/or repo_name, so its versions cannot be listed. Pin an exact version to install it.",
                self.id
            );
            return Ok((vec![], false));
        }

        // Always fetch the pre-release superset; the shared remote-versions
        // cache stores it untouched and the trait's read path filters on
        // `VersionInfo.prerelease` based on the current tool opts.
        let listed = match get_tags_with_release_dates(&pkg).await {
            Ok(listed) => listed,
            Err(e) => {
                if strict_metadata() {
                    return Err(e).wrap_err_with(|| {
                        format!("failed to fetch aqua release metadata for {}", self.id)
                    });
                }
                backend::record_version_listing_failure(&self.ba, &e);
                warn_once!("Remote versions cannot be fetched for {}: {e:#}", self.id);
                return Ok((vec![], false));
            }
        };

        let target = PlatformTarget::from_current();
        let (target_os, target_arch) = Self::to_aqua_platform(&target);
        let target_libc = Self::target_variant_libc(&target, None);
        let mut versions = Vec::new();
        for (tag, created_at, prerelease) in listed.tags.into_iter().rev() {
            let (version, versioned_pkg) = match versioned_package_from_tag(
                &pkg,
                &tag,
                target_os,
                target_arch,
                target_libc.as_deref(),
            ) {
                Ok(Some(versioned)) => versioned,
                Ok(None) => continue,
                Err(e) => {
                    warn!("[{}] aqua version filter error: {e}", self.ba());
                    continue;
                }
            };

            // Validate the package has assets
            if package_has_asset(&versioned_pkg) {
                let release_url = format!(
                    "https://github.com/{}/{}/releases/tag/{}",
                    pkg.repo_owner, pkg.repo_name, tag
                );
                versions.push(VersionInfo {
                    version,
                    created_at,
                    release_url: Some(release_url),
                    prerelease,
                    ..Default::default()
                });
            }
        }
        Ok((versions, listed.incomplete))
    }

    /// Date one `github_tag` version for the release-age cutoff: the listing
    /// dates only what mise-versions knows, and a commit lookup for every tag
    /// would cost thousands of requests, so resolution asks for the few
    /// candidates it is deciding on.
    async fn fetch_version_created_at(
        &self,
        _config: &Arc<Config>,
        version: &str,
    ) -> Result<Option<String>> {
        let pkg = AQUA_REGISTRY.package(&self.id).await?;
        if pkg.version_source.as_deref() != Some("github_tag")
            || pkg.repo_owner.is_empty()
            || pkg.repo_name.is_empty()
        {
            return Ok(None);
        }
        // The tag comes from the same dated listing the candidate came from, not
        // the names-only cache, which refreshes separately and can lag a new tag.
        let target = PlatformTarget::from_current();
        let (target_os, target_arch) = Self::to_aqua_platform(&target);
        let target_libc = Self::target_variant_libc(&target, None);
        // Only tags with an asset, the same selection `_list_remote_versions` makes. A version
        // can have several tags and installing picks one, so it is as new as its newest. A tag
        // that cannot be dated does not take away what is known about the others.
        let listed = get_tags_with_release_dates(&pkg).await?;
        let mut dates: Vec<String> = listed.floors.get(version).cloned().into_iter().collect();
        let mut failed = None;
        let mut undated = None;
        for (tag, _, _) in listed.tags.into_iter().rev() {
            let Ok(Some((v, versioned_pkg))) = versioned_package_from_tag(
                &pkg,
                &tag,
                target_os,
                target_arch,
                target_libc.as_deref(),
            ) else {
                continue;
            };
            if v != version || !package_has_asset(&versioned_pkg) {
                continue;
            }
            match tag_release_date(&pkg, &versioned_pkg, &tag).await {
                Ok(Some(date)) => dates.push(date),
                Ok(None) => undated = Some(tag),
                Err(e) => failed = Some(e),
            }
        }
        let Some(at_least) = newest_date(dates.iter().map(|date| Some(date.as_str()))) else {
            return failed.map_or(Ok(None), Err);
        };
        let reason = match (failed, undated) {
            (Some(e), _) => format!("{e:#}"),
            (None, Some(tag)) => format!("tag {tag} has no date"),
            (None, None) => return Ok(Some(at_least)),
        };
        Err(PartialReleaseDate { at_least, reason }.into())
    }

    // No `latest_stable_version` override: the trait tries
    // `latest_stable_version_info` first and only falls back to the string
    // variant when it returns `None`. Delegating one to the other would repeat
    // the registry lookup and the `/releases/latest` request to reach the same
    // `None`.
    async fn latest_stable_version_info(
        &self,
        config: &Arc<Config>,
    ) -> Result<Option<VersionInfo>> {
        let opts = config
            .get_tool_opts_with_overrides(&self.ba)
            .await?
            .literal();
        if self.include_prereleases(&opts) {
            return Ok(None);
        }
        let tool_libc = AquaOptions::new(&opts).libc()?;
        self.latest_marked_release_info(tool_libc).await
    }

    /// aqua knows, from the registry entry alone, when a version cannot be installed here:
    /// `no_asset`, an `error_message`, a platform outside `supported_envs`, or a package type
    /// this backend does not implement. `validate` has always said so during the install; this
    /// makes `--dry-run` ask the same question before answering "would install".
    async fn verify_install_feasible(&self, _ctx: &InstallContext, tv: &ToolVersion) -> Result<()> {
        if self
            .url_fallback(tv, &PlatformTarget::from_current())
            .await?
            .is_some()
        {
            return Ok(());
        }
        self.resolve_validated_package(tv).await.map(|_| ())
    }

    async fn platform_unsupported_reason(
        &self,
        version: &str,
        request_options: Option<&ToolVersionOptions>,
    ) -> Option<String> {
        // Judged from the recipe alone, with no release tag lookup. A recipe
        // that cannot be read says nothing.
        let pkg = AQUA_REGISTRY.package(&self.id).await.ok()?;
        let target = PlatformTarget::from_current();
        // The URL may come from the registry or from the tool's own options: the
        // request's when one is named, else what the config gives the tool.
        let ba = Arc::new((*self.ba).clone().for_registry_version(Some(version)));
        let options = match request_options {
            Some(request) => {
                // Layered as an install does: the user's keys replace the
                // registry's, a whole `platforms` table included.
                let mut options = ba.registry_opts();
                options.apply_overrides(request);
                options
            }
            None => {
                let config = Config::get().await.ok()?;
                config.get_tool_opts_with_overrides(&ba).await.ok()?
            }
        };
        if self
            .has_url_fallback(&options, version, None, None, &target)
            .await
            .ok()?
        {
            return None;
        }
        let (target_os, target_arch) = Self::to_aqua_platform(&target);
        let libc = Self::target_variant_libc(&target, self.tool_libc);
        let pkg =
            lock_package_for_version(pkg, version, None, target_os, target_arch, libc.as_deref())
                .ok()?;
        validate(&pkg, version).err().map(|err| err.to_string())
    }

    async fn install_version_(
        &self,
        ctx: &InstallContext,
        mut tv: ToolVersion,
    ) -> Result<ToolVersion> {
        if let Some(backend) = self.with_tool_libc(&tv)? {
            return backend.install_version_(ctx, tv).await;
        }
        // As requested, for a second attempt that starts over with another asset.
        let requested = tv.clone();
        if let Some(http) = self
            .url_fallback(&tv, &PlatformTarget::from_current())
            .await?
        {
            // The installer may already have chosen the directory (the identity
            // layout does). The http backend would otherwise use its sibling
            // named after the version, or with `shared_extraction` replace the
            // directory with a link into its cache.
            let (exact, explicit) = (tv.install_path_is_exact, tv.install_path_is_explicit);
            let allocated = tv.install_path.is_some();
            tv.install_path_is_exact |= allocated;
            tv.install_path_is_explicit |= allocated;
            let mut tv = http.install_version_(ctx, tv).await?;
            (tv.install_path_is_exact, tv.install_path_is_explicit) = (exact, explicit);
            return Ok(tv);
        }
        let ResolvedPackage {
            platform_key,
            existing_platform,
            existing_url_api,
            mut pkg,
            v,
            v_prefixed,
            release_tag,
        } = self.resolve_validated_package(&tv).await?;

        // Validate lockfile URL matches expected asset pattern from registry
        // This handles cases where the registry format changed (e.g., raw binary -> tar.gz)
        // Only validate for GithubRelease packages - other types use fixed URL formats
        // In locked mode, trust the lockfile URL without validation to avoid API calls
        let validated_url = if let Some(ref url) = existing_platform {
            if ctx.locked || pkg.package_type() != AquaPackageType::GithubRelease {
                existing_platform // Trust lockfile URL in locked mode or for non-release types
            } else {
                let cached_filename = get_filename_from_url(url);
                // Check assets for both version variants (with and without v prefix)
                let version_variants: Vec<&str> = match &v_prefixed {
                    Some(vp) => vec![v.as_str(), vp.as_str()],
                    None => vec![v.as_str()],
                };
                let matches = version_variants.iter().any(|ver| {
                    pkg.asset_strs(ver, os().as_ref(), arch().as_ref())
                        .unwrap_or_default()
                        .iter()
                        .any(|expected| {
                            locked_asset_matches_expected(
                                &cached_filename,
                                expected,
                                &PlatformTarget::from_current(),
                                self.tool_libc,
                            )
                        })
                });
                if matches {
                    existing_platform
                } else {
                    warn!(
                        "lockfile asset '{}' doesn't match registry, refreshing",
                        cached_filename
                    );
                    None
                }
            }
        } else {
            None
        };

        let (url, url_api, v, filename, api_digest) = if let Some(validated_url) =
            validated_url.clone()
        {
            let url = validated_url;
            let filename = get_filename_from_url(&url);
            let v = locked_install_version(
                &pkg,
                &tv.version,
                &v,
                v_prefixed.as_deref(),
                &url,
                &filename,
            );
            // mise.lock names the archive without the login of the package's `url`.
            let url = locked_download_url(&pkg, &v, url);
            (url, existing_url_api.clone(), v, filename, None)
        } else if ctx.locked
            && !tv
                .lock_platforms
                .get(&platform_key)
                .is_some_and(PlatformInfo::is_pinned_without_url)
        {
            bail!(
                "No lockfile URL found for {} on platform {} (--locked mode requires pre-resolved URLs)",
                self.id,
                platform_key
            );
        } else {
            let (url, url_api, v, digest) = if pkg.package_type() == AquaPackageType::Http {
                let (url, resolved_version) = resolve_aqua_http_url(
                    &pkg,
                    &v,
                    v_prefixed.as_deref(),
                    os().as_ref(),
                    arch().as_ref(),
                )
                .await?;
                (url, None, resolved_version, None)
            } else if let Some(v_prefixed) = v_prefixed {
                // Try v-prefixed version first because most aqua packages use v-prefixed versions
                match self.get_url(&pkg, v_prefixed.as_ref()).await {
                    // If the url is already checked, use it
                    Ok((url, url_api, true, digest)) => (url, url_api, v_prefixed, digest),
                    Ok((url_prefixed, url_api_prefixed, false, digest_prefixed)) => {
                        let (url, url_api, _, digest) = self.get_url(&pkg, &v).await?;
                        // If the v-prefixed URL is the same as the non-prefixed URL, use it
                        if url == url_prefixed {
                            (url_prefixed, url_api_prefixed, v_prefixed, digest_prefixed)
                        } else {
                            // If they are different, check existence
                            let probe_url = select_github_probe_url(
                                pkg.private,
                                &url_prefixed,
                                url_api_prefixed.as_deref(),
                            );
                            match HTTP.head(probe_url).await {
                                Ok(_) => {
                                    (url_prefixed, url_api_prefixed, v_prefixed, digest_prefixed)
                                }
                                Err(_) => (url, url_api, v, digest),
                            }
                        }
                    }
                    Err(err) => {
                        let (url, url_api, _, digest) =
                            self.get_url(&pkg, &v).await.map_err(|e| err.wrap_err(e))?;
                        (url, url_api, v, digest)
                    }
                }
            } else {
                let (url, url_api, _, digest) = self.get_url(&pkg, &v).await?;
                (url, url_api, v, digest)
            };
            let filename = get_filename_from_url(&url);

            (url, url_api, v.to_string(), filename, digest)
        };

        let release_tag =
            install_release_tag(&pkg, &v, release_tag.as_deref(), validated_url.is_some());

        let original_pkg = pkg.clone();
        let original_linux_replacement = pkg.replacements.get("linux").cloned();
        pkg = Self::apply_selected_asset_libc_replacement(pkg, os().as_ref(), &filename);
        let selected_libc_sibling =
            original_linux_replacement != pkg.replacements.get("linux").cloned();

        let format = pkg
            .format(&v, os().as_ref(), arch().as_ref())
            .unwrap_or_default();

        // Public repos download from the browser URL; private repos return 404/HTML there
        // and must be fetched from the API asset endpoint instead.
        let download_url = select_github_download_url(pkg.private, &url, url_api.as_deref()).await;
        // verify() still compares a digest mise-versions supplied after the
        // download; it just may not pick a kept file.
        let pin_digest =
            crate::versions_host::digest_download_pin(api_digest.as_deref(), url_api.as_deref());
        self.download(ctx, &tv, &download_url, &filename, pin_digest.as_deref())
            .await?;

        // Snapshot before any mutation so verify() knows whether the lockfile
        // originally contained a checksum (vs. one we just wrote from api_digest),
        // and whether it stands for a verified download: the checksum a lockfile
        // that is not trusted keeps has no URL until it is filled in below.
        let locked_checksum = match tv.lock_platforms.get(&platform_key) {
            Some(p) if p.has_vouched_checksum() => LockedChecksum::Vouched,
            Some(p) if p.checksum.is_some() => LockedChecksum::Pinned,
            _ => LockedChecksum::Absent,
        };
        let lockfile_has_checksum = locked_checksum != LockedChecksum::Absent;

        if validated_url.is_none() {
            let platform_info = tv.lock_platforms.entry(platform_key).or_default();
            platform_info.url = Some(lock_url(&url));
            platform_info.url_api = url_api.as_deref().map(lock_url);
            if let Some(digest) = api_digest.clone()
                && !lockfile_has_checksum
            {
                debug!("using GitHub API digest for checksum verification");
                platform_info.checksum = Some(digest);
            }
        }

        // Advance to checksum operation if applicable
        if pkg.checksum.as_ref().is_some_and(|c| c.enabled()) || api_digest.is_some() {
            ctx.pr.next_operation();
        }
        let version = AquaVersion {
            v: &v,
            release_tag: release_tag.as_deref(),
        };
        self.verify(ctx, &mut tv, &pkg, version, &filename, locked_checksum)
            .await?;
        if validated_url.is_some() {
            let archive = tv.download_path().join(&filename);
            if let Some(info) = tv.lock_platforms.get_mut(&self.get_platform_key()) {
                forget_locked_login(info, &url, &archive)?;
            }
        }

        // Advance to extraction operation if applicable
        if needs_extraction(format, &pkg.package_type()) {
            ctx.pr.next_operation();
        }
        let tarball_path = tv.download_path().join(&filename);
        let srcs = self.install(
            Some(ctx.pr.as_ref()),
            AquaInstall {
                tv: &tv,
                pkg: &pkg,
                version: &v,
                tarball_path: &tarball_path,
                filename: &filename,
                selected_libc_sibling,
            },
        )?;

        if let Some((needed, host)) = unmet_glibc(&srcs).await {
            let problem = format!("{filename} needs glibc {needed}, but this host has {host}");
            // A lockfile pin is the user's choice of archive, so it is not swapped. A
            // URL rejected above as stale pins nothing, but a checksum beside it
            // still does: the archive just passed it, and another one would not.
            let pinned = validated_url.is_some()
                || requested
                    .lock_platforms
                    .get(&self.get_platform_key())
                    .is_some_and(|p| p.checksum.is_some());
            if !pinned && self.replaced_registry_asset(&original_pkg, &v, &filename)? {
                info!(
                    "{}: {problem}; using the asset the registry names",
                    tv.style()
                );
                // Files are reused by name, and a checksum file can have one name
                // for both builds while listing only the archive it came with.
                file::remove_all(requested.download_path())?;
                return self
                    .keeping_registry_asset()
                    .install_version_(ctx, requested)
                    .await;
            }
            warn!(
                "{}: {problem}. If the release has a musl build, set `libc = \"musl\"` for this tool and reinstall it",
                tv.style()
            );
        }

        Ok(tv)
    }

    async fn list_bin_paths(&self, config: &Arc<Config>, tv: &ToolVersion) -> Result<Vec<PathBuf>> {
        // A directory supplied by `mise link` keeps its own layout. It has no
        // `.mise-bins` to filter through unless it brought one.
        if is_user_linked(tv) {
            let install_path = tv.install_path();
            if !install_path.join(MISE_BINS_DIR).is_dir() {
                let bin = install_path.join("bin");
                return Ok(vec![if bin.is_dir() { bin } else { install_path }]);
            }
        } else if let Some(http) = self
            .url_fallback(tv, &PlatformTarget::from_current())
            .await?
        {
            let mut tv = tv.clone();
            tv.install_path = Some(tv.install_path());
            return http.list_bin_paths(config, &tv).await;
        }
        let runtime_path = tv.runtime_path();
        let mise_bins_dir = tv.install_path().join(MISE_BINS_DIR);
        let request_options = tv.request.options().literal();
        let opts = AquaOptions::new(&request_options);
        // An install made before `symlink_bins` was turned on (by the user, or by a
        // registry entry that gained it) has no `.mise-bins`. It keeps its old bin
        // paths until it is reinstalled, rather than dropping off PATH.
        if mise_bins_dir.is_dir() {
            return Ok(vec![runtime_path.join(MISE_BINS_DIR)]);
        }

        let install_path = tv.install_path();

        // For linked versions (external symlinks created via `mise link`),
        // skip aqua registry lookup — the linked install has its own layout.
        if let Ok(Some(target)) = file::resolve_symlink(&install_path)
            && target.is_absolute()
        {
            let bin = install_path.join("bin");
            return Ok(if bin.is_dir() {
                vec![bin]
            } else {
                vec![install_path]
            });
        }

        let cache_key = opts.lockfile_options()?;
        let cache: CacheManager<Vec<PathBuf>> =
            // The cached value now holds the unfiltered candidate dirs (existence
            // checked live below), so pre-fix caches poisoned with `[]` (#6468)
            // must not be trusted. No filename version bump is needed for that:
            // `CacheManagerBuilder` folds `built_info::PKG_VERSION` into the cache
            // key, so old caches are ignored automatically once this ships in a
            // new mise version.
            CacheManagerBuilder::new(tv.cache_path().join("bin_paths.msgpack.z"))
                .with_fresh_file(install_path.clone())
                .with_fresh_duration(Settings::get().fetch_remote_versions_cache())
                .with_cache_key(format!("{cache_key:?}"))
                .build();

        let candidates = match cache
            .get_or_try_init_async(async || {
                // Boxed: only a missing cache entry runs this, and held inline
                // its 5 KB are moved around on every call that finds one.
                let pkg = Box::pin(self.package_with_version_candidates(tv)).await?;
                // Pure: no filesystem reads, so a mid-install call can never
                // cache a transient-empty result.
                Self::candidate_bin_paths_for_platform(
                    &pkg,
                    &tv.version,
                    &install_path,
                    os().as_ref(),
                    arch().as_ref(),
                )
            })
            .await
        {
            Ok(candidates) => candidates,
            Err(err)
                if Self::is_registry_unavailable(&err)
                    && Self::has_legacy_root_bin(&self.ba, &install_path) =>
            {
                debug!(
                    "unable to resolve current Aqua bin paths for {}: {err:#}; using compatible root-level binary layout",
                    tv.style()
                );
                return Ok(vec![runtime_path]);
            }
            Err(err) => return Err(err),
        };

        let mut paths: Vec<_> = candidates
            .iter()
            // Existence checked LIVE, on the install_path basis (matches the
            // original pre-`strip_prefix` filter). Returned paths are
            // runtime_path-based, exactly as before.
            .filter(|rel| install_path.join(rel).exists())
            .map(|rel| rel.mount(&runtime_path))
            .collect();
        if paths.is_empty() && Self::has_legacy_root_bin(&self.ba, &install_path) {
            paths.push(runtime_path);
        }
        Ok(paths)
    }

    fn records_install_tree(&self, _tv: &ToolVersion) -> bool {
        true
    }

    /// Not on a platform with a `url`: an install may take that URL in place of
    /// the recipe, which `mise lock` cannot tell without asking the registry, so
    /// neither side records a tree for it. Other platforms of the tool still do.
    fn records_install_tree_on(&self, tv: &ToolVersion, target: &PlatformTarget) -> bool {
        let options = tv.request.options();
        BackendOptions::new(&options)
            .platform_string_for_target_without_base("url", target)
            .is_none()
    }

    fn unpack_artifacts(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
        artifacts: &[PathBuf],
        dest: &Path,
    ) -> Result<()> {
        let Some(artifact) = artifacts.first() else {
            bail!("mise.lock records no artifact");
        };
        if artifacts.len() > 1 {
            bail!("{} records more than one artifact", self.id);
        }
        let backend = match self.with_tool_libc(tv)? {
            Some(backend) => backend,
            None => self.duplicate(),
        };
        let filename = artifact
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let mut tv = tv.clone();
        tv.install_path = Some(dest.to_path_buf());
        crate::backend::static_helpers::for_target(target, || {
            let (pkg, v, selected_libc_sibling) =
                backend.package_for_unpack(&tv, target, &filename)?;
            backend.install(
                None,
                AquaInstall {
                    tv: &tv,
                    pkg: &pkg,
                    version: &v,
                    tarball_path: artifact,
                    filename: &filename,
                    selected_libc_sibling,
                },
            )?;
            eyre::Ok(())
        })
    }

    fn needs_real_artifacts(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
        artifacts: &[PathBuf],
    ) -> bool {
        let is_jar = |name: &std::ffi::OsStr| {
            name.to_string_lossy()
                .to_ascii_lowercase()
                .ends_with(".jar")
        };
        let filename = artifacts
            .first()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if artifacts
            .iter()
            .any(|path| path.file_name().is_some_and(is_jar))
        {
            return true;
        }
        // An install refuses a binary Android's loader cannot run, which reads the
        // bytes' interpreter, and a renamed executable may become a wrapped jar.
        if target.os_name() == "android" {
            return true;
        }
        let raw_opts = tv.request.options().literal();
        if AquaOptions::new(&raw_opts)
            .rename_exe()
            .is_some_and(names_a_jar)
        {
            return true;
        }
        // An archive's jar is wrapped too, and the list holds no bytes to tell a jar from
        // a program.
        crate::backend::static_helpers::for_target(target, || {
            let Ok((pkg, v, _)) = self.package_for_unpack(tv, target, &filename) else {
                return false;
            };
            Self::srcs_for_platform(
                &pkg,
                &v,
                Path::new("install"),
                os().as_ref(),
                arch().as_ref(),
            )
            .is_ok_and(|links| {
                links
                    .iter()
                    .any(|link| link.src.file_name().is_some_and(is_jar))
            })
        })
    }

    fn artifact_formats(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
        artifacts: &[PathBuf],
    ) -> Vec<ExtractionFormat> {
        let filename = artifacts
            .first()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let format = crate::backend::static_helpers::for_target(target, || {
            self.package_for_unpack(tv, target, &filename)
                .ok()
                .and_then(|(pkg, v, _)| {
                    let format = pkg.format(&v, os().as_ref(), arch().as_ref()).ok()?;
                    Self::effective_extraction_format(&pkg, format).ok()
                })
        });
        let format = format.unwrap_or_else(|| ExtractionFormat::from_file_name(&filename));
        // `dmg` and `pkg` unpack, but mise-versions has no list for them.
        if matches!(format, ExtractionFormat::Raw)
            && artifacts.first().is_some_and(|path| {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                name.ends_with(".dmg") || name.ends_with(".pkg")
            })
        {
            return vec![ExtractionFormat::from_file_name("tool.7z")];
        }
        vec![format]
    }

    fn resolve_lockfile_options(
        &self,
        request: &ToolRequest,
        _target: &PlatformTarget,
    ) -> Result<BTreeMap<String, String>> {
        let request_options = request.options().literal();
        AquaOptions::new(&request_options).lockfile_options()
    }

    /// Every option that is not `symlink_bins`, `libc` or an SLSA signer is an aqua var, and
    /// the lockfile options already carry each var under its canonical `vars.<name>` key
    /// whichever way it was spelled. Adding the raw keys on top would make `foo = "1"`,
    /// `vars.foo = "1"` and `vars = { foo = "1" }` three different installs of one thing.
    ///
    /// `slsa_signer_identity` and `slsa_signer_issuer` name who is expected to have signed a
    /// provenance file. An install verified against one signer is not what a request with
    /// another signer requirement asked for, so they are part of the identity.
    /// `symlink_bins` and `rename_exe` change the install directory.
    fn install_identity_options(&self, tv: &ToolVersion) -> BTreeMap<String, String> {
        let request_options = tv.request.options().literal();
        let options = AquaOptions::new(&request_options);
        let mut result = options.lockfile_options().unwrap_or_default();
        // A URL for this platform may install in place of the recipe, so what it
        // downloads and how it is unpacked are part of the identity too.
        let raw_options = tv.request.options();
        if BackendOptions::new(&raw_options)
            .platform_string_for_target_without_base("url", &PlatformTarget::from_current())
            .is_some()
        {
            result.extend(HttpBackend::from_arg((*self.ba).clone()).install_identity_options(tv));
        }
        for key in super::static_helpers::LISTING_ONLY_OPT_KEYS {
            result.remove(&format!("vars.{key}"));
        }
        if options.symlink_bins() {
            result.insert("symlink_bins".to_string(), "true".to_string());
        }
        if let Some(rename) = options.rename_exe() {
            let rename = toml_value_to_string(rename).unwrap_or_else(|| rename.to_string());
            result.insert("rename_exe".to_string(), rename);
        }
        if let Ok(Some((identity, issuer))) = options.slsa_signer() {
            result.insert("slsa_signer_identity".to_string(), identity.to_string());
            result.insert("slsa_signer_issuer".to_string(), issuer.to_string());
        }
        result
    }

    fn fuzzy_match_filter(
        &self,
        versions: Vec<String>,
        query: &str,
        filter_prereleases: bool,
    ) -> Vec<String> {
        aqua_fuzzy_match(versions, query, filter_prereleases)
    }

    /// Resolve platform-specific lock information for any target platform.
    /// This enables cross-platform lockfile generation without installation.
    async fn resolve_lock_info(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
    ) -> Result<PlatformInfo> {
        if let Some(backend) = self.with_tool_libc(tv)? {
            return backend.resolve_lock_info(tv, target).await;
        }
        if let Some(http) = self.url_fallback(tv, target).await? {
            return http.resolve_lock_info(tv, target).await;
        }
        let (target_os, target_arch) = Self::to_aqua_platform(target);

        // Get version tag
        let tag = match self.listed_release_tag(tv, target).await {
            Some(tag) => Some(tag),
            None => match self.get_version_tags().await {
                Ok(tags) => tags
                    .iter()
                    .find(|(version, _)| version == &tv.version)
                    .map(|(_, tag)| tag.clone()),
                Err(e) => {
                    warn!(
                        "[{}] failed to fetch version tags for lockfile, URL may be incorrect: {e}",
                        self.id
                    );
                    None
                }
            },
        };
        let tag_is_none = tag.is_none();
        if tag_is_none && !tv.version.starts_with('v') {
            debug!(
                "[{}] no tag found for version {} during lock, will try with 'v' prefix",
                self.id, tv.version
            );
        }
        // Get package and apply version/overrides directly for the target platform.
        // Using package_with_version() here would apply overrides for the current host
        // platform first, which can leak host-specific overrides into cross-platform lock.
        let pkg = AQUA_REGISTRY.package(&self.id).await?;
        let mut v = tag.clone().unwrap_or_else(|| tv.version.clone());
        let mut v_prefixed = (tag_is_none && !tv.version.starts_with('v')).then(|| format!("v{v}"));
        let raw_opts = tv.request.options().literal();
        let opts = AquaOptions::new(&raw_opts);
        let target_libc = Self::target_variant_libc(target, self.tool_libc);
        let pkg = lock_package_for_version(
            pkg,
            &tv.version,
            tag.as_deref(),
            target_os,
            target_arch,
            target_libc.as_deref(),
        )?;
        let pkg = Self::apply_aqua_libc_replacement(
            pkg,
            target_os,
            Self::asset_libc(target, self.tool_libc),
        );
        let mut pkg = Self::apply_tool_options(pkg, &opts)?;

        // Apply version prefix if present
        if let Some(prefix) = &pkg.version_prefix
            && !v.starts_with(prefix)
        {
            v = format!("{prefix}{v}");
            v_prefixed = v_prefixed.map(|vp| {
                if vp.starts_with(prefix) {
                    vp
                } else {
                    format!("{prefix}{vp}")
                }
            });
        }
        ensure_url_safe_version(&v)?;
        let known_tag = (tag.is_some() || pkg.version_prefix.is_some()).then(|| v.clone());

        // Check if this platform is supported
        if !is_platform_supported(&pkg.supported_envs, target_os, target_arch) {
            debug!(
                "aqua package {} does not support {}: supported_envs={:?}",
                self.id,
                target.to_key(),
                pkg.supported_envs
            );
            return Err(crate::errors::Error::UnsupportedTarget(format!(
                "aqua package {} does not support {}",
                self.id,
                target.to_key()
            ))
            .into());
        }

        // Get URL and checksum for the target platform
        let (url, url_api, checksum) = match pkg.package_type() {
            AquaPackageType::GithubRelease => {
                // Try v-prefixed version first (most aqua packages use v-prefixed tags),
                // then fall back to the non-prefixed version.
                let candidates: Vec<&str> = match &v_prefixed {
                    Some(vp) => vec![vp.as_str(), v.as_str()],
                    None => vec![v.as_str()],
                };
                let mut result = None;
                // A release that has the asset, but under a download URL naming another file,
                // is refused like at install, unless another tag spelling has the asset.
                let mut refused = None;
                for candidate in &candidates {
                    let asset_strs = pkg.asset_strs(candidate, target_os, target_arch)?;
                    match self
                        .github_release_asset_for_target(&pkg, candidate, asset_strs, target)
                        .await
                    {
                        Ok((url, url_api, digest)) => {
                            v = candidate.to_string();
                            result = Some((Some(url), url_api, digest));
                            break;
                        }
                        Err(e) if e.downcast_ref::<AssetUrlNamesAnotherFile>().is_some() => {
                            refused.get_or_insert(e);
                        }
                        Err(e) => {
                            debug!(
                                "Failed to get GitHub release asset for {} on {}: {}",
                                self.id,
                                target.to_key(),
                                e
                            );
                        }
                    }
                }
                match (result, refused) {
                    (Some(result), _) => result,
                    (None, Some(e)) => return Err(e),
                    (None, None) => (None, None, None),
                }
            }
            AquaPackageType::GithubArchive => (
                Some(self.github_archive_url(&pkg, &v)),
                Some(self.github_archive_api_url(&pkg, &v)),
                None,
            ),
            AquaPackageType::GithubContent => {
                if pkg.path.is_some() {
                    (
                        Some(self.github_content_url(&pkg, &v)),
                        Some(self.github_content_api_url(&pkg, &v)),
                        None,
                    )
                } else {
                    bail!("github_content package requires `path`")
                }
            }
            AquaPackageType::Http => {
                let (url, resolved_version) =
                    resolve_aqua_http_url(&pkg, &v, v_prefixed.as_deref(), target_os, target_arch)
                        .await?;
                v = resolved_version;
                (Some(url), None, None)
            }
            _ => (None, None, None),
        };

        let name = url.as_ref().map(|u| get_filename_from_url(u));
        if let Some(filename) = &name {
            pkg = Self::apply_selected_asset_libc_replacement(pkg, target_os, filename);
        }

        // A digest from a release mise-versions served is recorded but marked,
        // unless the lock-time provenance check below downloads the artifact.
        let mut mirror_digest = checksum.is_some()
            && url_api
                .as_deref()
                .is_some_and(crate::versions_host::is_mirrored_asset_api_url);

        // Try to get checksum from checksum file if not available from GitHub API
        let mut checksum_file_error = None;
        let mut checksum = match checksum {
            Some(c) => Some(c),
            None => match self
                .fetch_checksum_from_file(&pkg, &v, target_os, target_arch, name.as_deref(), target)
                .await
            {
                Ok(checksum) => checksum,
                Err(e) => {
                    checksum_file_error = Some(e);
                    None
                }
            },
        };

        // Detect provenance from aqua registry config
        // A registry requirement is recorded without asking anyone (a "none" answer is
        // exactly what it must not trust); the lock-time verification below still has to
        // pass.
        let required = self.registry_required_provenance(tv, &pkg);
        let mut provenance = required
            .clone()
            .or_else(|| self.detect_provenance_type(&pkg));
        if required.is_none()
            && matches!(provenance, Some(ProvenanceType::GithubAttestations))
            && let Some(digest) = checksum.as_deref().filter(|d| d.starts_with("sha256:"))
            && let Some(attestations) = &pkg.github_artifact_attestations
        {
            match self
                .detect_github_attestations(&pkg, attestations, digest)
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    provenance = self.detect_non_github_provenance_type(&pkg);
                }
                Err(e) => {
                    if Settings::get().provenance_api_failures_fatal
                        || !crate::github::sigstore::is_api_failure(match &e {
                            crate::github::sigstore::DetectError::SourceCreation(e)
                            | crate::github::sigstore::DetectError::Fetch(e) => e,
                        })
                    {
                        return Err(eyre!("{e}")).wrap_err_with(|| {
                            format!(
                                "GitHub attestation API query failed for {}/{}",
                                pkg.repo_owner, pkg.repo_name
                            )
                        });
                    }
                    warn!(
                        "GitHub attestation API query failed for {}/{}, skipping attestation provenance: {e}",
                        pkg.repo_owner, pkg.repo_name
                    );
                    provenance = self.detect_non_github_provenance_type(&pkg);
                }
            }
        }

        // Resolve SLSA provenance URL for all platforms (not just current).
        // This ensures deterministic lockfile output regardless of host platform.
        if matches!(provenance, Some(ProvenanceType::Slsa { url: None })) {
            match self
                .resolve_slsa_url(&pkg, &v, target_os, target_arch, target)
                .await
            {
                Ok((canonical_url, _url_api)) => {
                    provenance = Some(ProvenanceType::Slsa {
                        url: Some(canonical_url),
                    });
                }
                Err(e) => {
                    warn!(
                        "failed to resolve SLSA provenance URL for {} ({}-{}), \
                         lockfile entry will use short form: {e}",
                        self.id, target_os, target_arch
                    );
                }
            }
        }

        // Record only cryptographically verified provenance for the target artifact.
        let mut verified_at_lock_time = false;
        if provenance.is_some()
            && let Some(ref artifact_url) = url
        {
            let mut verifier = Self::from_arg(self.ba.as_ref().clone());
            verifier.verification_target = Some(target.clone());
            verifier.tool_libc = self.tool_libc;
            match verifier
                .verify_provenance_at_lock_time(
                    &pkg,
                    AquaVersion {
                        v: &v,
                        release_tag: selected_release_tag(&pkg, &v, known_tag.as_deref())
                            .as_deref(),
                    },
                    artifact_url,
                    provenance.as_ref().unwrap(),
                    required.is_some(),
                    &mut checksum,
                )
                .await
            {
                Ok(verified) => {
                    provenance = verified;
                    // The artifact was downloaded and checked against it.
                    mirror_digest = false;
                    verified_at_lock_time = true;
                }
                Err(e) => {
                    return Err(e.wrap_err(format!(
                        "lock-time provenance verification failed{}",
                        super::lock_scratch::length_hint()
                    )));
                }
            }
        }
        if let Some(required) = &required
            && (!verified_at_lock_time || provenance.as_ref() != Some(required))
        {
            bail!(
                "mise registry requires {required} provenance for {}@{} but none was verified. \
                 This may indicate a downgrade attack.",
                self.ba(),
                tv.version
            );
        }
        if let Some(e) = checksum_file_error {
            match checksum_file_fallback(
                verified_at_lock_time && provenance.is_some(),
                Settings::get().generate_lockfiles(),
            ) {
                ChecksumFileFallback::Refuse => bail!(
                    "could not read the checksum file the aqua registry declares for {} on {}: {e:#}",
                    self.ba(),
                    target.to_key()
                ),
                ChecksumFileFallback::DropChecksum => checksum = None,
                ChecksumFileFallback::KeepChecksum => {}
            }
            warn!(
                "[{}] failed to get checksum from checksum file: {e:#}",
                self.ba()
            );
        }
        // The URLs are recorded without the login of the package's `url`, which
        // an install puts back ([`locked_download_url`]). An artifact with no
        // checksum yet is hashed from the URL with the login.
        let download_url = url.as_deref().and_then(crate::lockfile::LoginUrl::of);
        let url = match url {
            Some(url) => Some(resolve_lock_url(&url, None, &mut checksum).await?),
            None => None,
        };
        Ok(PlatformInfo {
            download_url,
            checksum_source: mirror_digest.then_some(ChecksumSource::VersionsHost),
            url,
            url_api: url_api.as_deref().map(lock_url),
            checksum,
            provenance,
            github_attestations: None,
            ..Default::default()
        })
    }
}

impl AquaBackend {
    fn verification_target(&self) -> PlatformTarget {
        self.verification_target
            .clone()
            .unwrap_or_else(PlatformTarget::from_current)
    }

    fn verification_os(&self) -> Cow<'static, str> {
        self.verification_target
            .as_ref()
            .map(|target| Cow::Owned(Self::to_aqua_platform(target).0.to_string()))
            .unwrap_or_else(os)
    }

    /// Whether `target` installs from the `platforms.<target>.url` option: the
    /// registry recipe has no build for it and `options` names a URL there.
    ///
    /// A platform the recipe supports is never redirected, so the option cannot
    /// take an install away from the recipe's checksum and provenance checks.
    async fn has_url_fallback(
        &self,
        options: &ToolVersionOptions,
        version: &str,
        tv: Option<&ToolVersion>,
        locked_url: Option<&str>,
        target: &PlatformTarget,
    ) -> Result<bool> {
        if BackendOptions::new(options)
            .platform_string_for_target_without_base("url", target)
            .is_none()
        {
            return Ok(false);
        }
        let (os, arch) = Self::to_aqua_platform(target);
        // The recipe the install itself would pick: the one for the tool's `libc`.
        let tool_libc = AquaOptions::new(&options.literal())
            .libc()?
            .or(self.tool_libc);
        let libc = Self::target_variant_libc(target, tool_libc);
        let pkg = AQUA_REGISTRY.package(&self.id).await?;
        let for_tag = |tag: Option<&str>| {
            lock_package_for_version(pkg.clone(), version, tag, os, arch, libc.as_deref())
        };
        // Overrides scoped by tag prefix need the release tag to pick one: the
        // locked one, else the one `resolve_package` would find. If none can be
        // picked, leave the install to the recipe and its error.
        let locked_tag =
            locked_url.and_then(|url| locked_release_tag(&pkg, url, version, target, tool_libc));
        let pkg = match for_tag(locked_tag.as_deref()) {
            Ok(pkg) => pkg,
            Err(_) => {
                let listed = match tv {
                    Some(tv) => self.listed_release_tag(tv, target).await,
                    None => None,
                };
                let tag = match listed {
                    Some(tag) => Some(tag),
                    None => self.get_version_tags().await.ok().and_then(|tags| {
                        tags.iter()
                            .find(|(v, _)| v == version)
                            .map(|(_, tag)| tag.clone())
                    }),
                };
                match for_tag(tag.as_deref()) {
                    Ok(pkg) => pkg,
                    Err(_) => return Ok(false),
                }
            }
        };
        if is_platform_supported(&pkg.supported_envs, os, arch) {
            return Ok(false);
        }
        // Where the http backend would key the download by `avx2()`, `--locked`
        // checks aqua's entry and not that one. An expression that also reads
        // `version` reaches the backend unrendered and does this.
        if HttpBackend::from_arg((*self.ba).clone()).template_uses(Some(options), "avx2") {
            bail!("an aqua `platforms.<target>.url` option cannot use avx2()");
        }
        Ok(true)
    }

    /// The http backend to install `tv` on `target` with, where
    /// [`Self::has_url_fallback`]. The backend stays `aqua:`, so a lockfile
    /// shared between platforms records one backend for all of them.
    async fn url_fallback(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
    ) -> Result<Option<HttpBackend>> {
        let locked_url = tv
            .lock_platforms
            .get(&self.get_platform_key_for(tv))
            .filter(|_| target == &PlatformTarget::from_current())
            .and_then(|info| info.url.as_deref());
        Ok(self
            .has_url_fallback(
                &tv.request.options(),
                &tv.version,
                Some(tv),
                locked_url,
                target,
            )
            .await?
            .then(|| HttpBackend::from_arg((*self.ba).clone())))
    }

    fn verification_arch(&self) -> Cow<'static, str> {
        self.verification_target
            .as_ref()
            .map(|target| Cow::Owned(Self::to_aqua_platform(target).1.to_string()))
            .unwrap_or_else(arch)
    }
    /// Resolve the registry entry for `tv` and decide whether it can be installed here at all.
    ///
    /// Split out of `install_version_` so `verify_install_feasible` can reach `validate` without
    /// downloading anything. Extracted rather than reimplemented on purpose: skipping the tag
    /// lookup would select a different `version_overrides` block, and a feasibility check reading
    /// the wrong block would call a tool impossible when it installs fine -- a worse answer than
    /// the optimism it replaces.
    async fn resolve_validated_package(&self, tv: &ToolVersion) -> Result<ResolvedPackage> {
        let resolved = self.resolve_package(tv).await?;
        validate(&resolved.pkg, &resolved.v)?;
        ensure_url_safe_version(&resolved.v)?;
        Ok(resolved)
    }

    /// The package, version override and release tag an install of `tv` uses,
    /// before checking that this platform can install it.
    async fn resolve_package(&self, tv: &ToolVersion) -> Result<ResolvedPackage> {
        // Check if URL already exists in lockfile platforms first
        // This allows us to skip API calls when lockfile has the URL
        let platform_key = self.get_platform_key();
        let existing_platform = tv
            .lock_platforms
            .get(&platform_key)
            .and_then(|asset| asset.url.clone());
        // Private repos download via the API asset endpoint; carry it from the lockfile so
        // `--locked` installs of private tools can still fall back to it.
        let existing_url_api = tv
            .lock_platforms
            .get(&platform_key)
            .and_then(|asset| asset.url_api.clone());

        let pkg = AQUA_REGISTRY.package(&self.id).await?;
        // Skip get_version_tags() API call if the lockfile URL contains the release tag.
        // Keep the tag for selecting Aqua version overrides, which may be scoped by prefix.
        let raw_opts = tv.request.options().literal();
        let tool_libc = AquaOptions::new(&raw_opts).libc()?;
        let locked_tag = existing_platform.as_deref().and_then(|url| {
            locked_release_tag(
                &pkg,
                url,
                &tv.version,
                &PlatformTarget::from_current(),
                tool_libc,
            )
        });
        let tag = if let Some(tag) = locked_tag {
            Some(tag)
        } else if existing_platform.is_some() {
            None
        } else if let Some(tag) = self
            .listed_release_tag(tv, &PlatformTarget::from_current())
            .await
        {
            Some(tag)
        } else {
            match self.get_version_tags().await {
                Ok(tags) => tags
                    .iter()
                    .find(|(version, _)| version == &tv.version)
                    .map(|(_, tag)| tag.clone()),
                Err(e) => {
                    warn!(
                        "[{}] failed to fetch version tags, URL may be incorrect: {e}",
                        self.id
                    );
                    None
                }
            }
        };
        if tag.is_none() && existing_platform.is_none() && !tv.version.starts_with('v') {
            debug!(
                "[{}] no tag found for version {}, will try with 'v' prefix",
                self.id, tv.version
            );
        }
        let mut v = tag.clone().unwrap_or_else(|| tv.version.clone());
        let mut v_prefixed =
            (tag.is_none() && !tv.version.starts_with('v')).then(|| format!("v{v}"));
        let pkg = Self::package_for_release(tv, pkg, tag.as_deref())?;
        if let Some(prefix) = &pkg.version_prefix
            && !v.starts_with(prefix)
        {
            v = format!("{prefix}{v}");
            // Don't add prefix to v_prefixed if it already starts with the prefix
            v_prefixed = v_prefixed.map(|vp| {
                if vp.starts_with(prefix) {
                    vp
                } else {
                    format!("{prefix}{vp}")
                }
            });
        }
        let release_tag = match tag {
            Some(_) => Some(v.clone()),
            None => pkg.version_prefix.is_some().then(|| v.clone()),
        };

        Ok(ResolvedPackage {
            platform_key,
            existing_platform,
            existing_url_api,
            pkg,
            v,
            v_prefixed,
            release_tag,
        })
    }

    /// The package with the version override for the release `tag`, or for
    /// the version when its tag is not known. Nothing here checks that this
    /// platform can install it.
    fn package_for_release(
        tv: &ToolVersion,
        pkg: AquaPackage,
        tag: Option<&str>,
    ) -> Result<AquaPackage> {
        let versions = resolved_package_version_candidates(&tv.version, tag, &pkg);
        let versions = versions.iter().map(|v| v.as_ref()).collect_vec();
        Self::package_with_options_for_pkg(tv, pkg, &versions)
    }

    fn package_with_options_for_pkg(
        tv: &ToolVersion,
        pkg: AquaPackage,
        versions: &[&str],
    ) -> Result<AquaPackage> {
        let raw_opts = tv.request.options().literal();
        let opts = AquaOptions::new(&raw_opts);
        Self::package_for_target(&PlatformTarget::from_current(), pkg, versions, &opts)
    }

    fn package_for_target(
        target: &PlatformTarget,
        pkg: AquaPackage,
        versions: &[&str],
        opts: &AquaOptions<'_>,
    ) -> Result<AquaPackage> {
        let tool_libc = opts.libc()?;
        let (target_os, target_arch) = Self::to_aqua_platform(target);
        let target_libc = Self::target_variant_libc(target, tool_libc);
        let pkg = pkg.with_version_libc(versions, target_os, target_arch, target_libc.as_deref());
        let pkg =
            Self::apply_aqua_libc_replacement(pkg, target_os, Self::asset_libc(target, tool_libc));
        Self::apply_tool_options(pkg, opts)
    }

    async fn package_with_version_candidates(&self, tv: &ToolVersion) -> Result<AquaPackage> {
        let pkg = AQUA_REGISTRY.package(&self.id).await?;
        let versions = package_version_candidates(&tv.version, &pkg);
        let versions = versions.iter().map(|v| v.as_ref()).collect_vec();
        Self::package_with_options_for_pkg(tv, pkg, &versions)
    }

    /// The aqua platform name and architecture for a target, so a lockfile
    /// target resolves the assets that platform would install.
    fn to_aqua_platform(target: &PlatformTarget) -> (&str, &str) {
        let target_os = match target.os_name() {
            "macos" => "darwin",
            // No aqua recipe publishes Android assets. The Linux build is the
            // closest one, and Android keeps the musl-only preference below.
            "android" => "linux",
            other => other,
        };
        let target_arch = to_aqua_arch(target.arch_name());
        (target_os, target_arch)
    }

    /// The libc to select assets for. A libc the target platform names wins, then the tool's
    /// `libc` option, then the `libc` setting on the current platform.
    ///
    /// The platform wins even over the tool option because a lockfile entry is keyed by it: the
    /// tool's `libc = "glibc"` must not put a gnu build the registry doesn't name under
    /// `linux-x64-musl`. That includes the current platform when `libc = "musl"` is set, since
    /// `Platform::current()` turns the setting into its qualifier. See [`Self::asset_libc`] for
    /// which assets a musl platform then takes.
    fn target_libc(target: &PlatformTarget, tool_libc: Option<&str>) -> Option<String> {
        target.libc().or(tool_libc).map(str::to_string).or_else(|| {
            if target.is_current() {
                Settings::get().libc().map(str::to_string)
            } else {
                None
            }
        })
    }

    /// The libc to rewrite registry asset names to, or `None` to use the registry's names as
    /// they are.
    ///
    /// A musl platform that nothing asked for explicitly keeps the registry's names: aqua
    /// registries list the builds that exist, and a tool whose entry names only a gnu build
    /// has no musl build for mise to invent. The tool's `libc` option and `libc = "musl"` in
    /// settings are explicit, so they still select the musl build.
    fn asset_libc(target: &PlatformTarget, tool_libc: Option<&str>) -> Option<String> {
        if target.os_name() == "android" {
            return Some("musl".to_string());
        }
        let libc = Self::target_libc(target, tool_libc)?;
        if libc == "musl" && !Self::musl_requested(tool_libc) {
            return None;
        }
        Some(libc)
    }

    fn musl_requested(tool_libc: Option<&str>) -> bool {
        tool_libc == Some("musl") || Settings::get().libc() == Some("musl")
    }

    /// The libc qualifier for an asset on a target, which makes an Android target
    /// a musl target whatever the tool asked for.
    fn target_variant_libc(target: &PlatformTarget, tool_libc: Option<&str>) -> Option<String> {
        // Bionic only runs static musl binaries, so an Android target is a musl
        // target whatever the tool asked for.
        if target.os_name() == "android" {
            return Some("musl".to_string());
        }
        if target.os_name() != "linux" {
            return None;
        }
        Some(Self::target_libc(target, tool_libc).unwrap_or_else(|| "gnu".to_string()))
    }

    /// A copy of `self` that carries `tv`'s `libc` option, or `None` when `self` already
    /// does. Install and lock run on that copy so every asset they look up, including
    /// checksum, signature and provenance files, agrees on one libc.
    fn with_tool_libc(&self, tv: &ToolVersion) -> Result<Option<Self>> {
        let raw_opts = tv.request.options().literal();
        let tool_libc = AquaOptions::new(&raw_opts).libc()?;
        if tool_libc == self.tool_libc {
            return Ok(None);
        }
        let mut backend = self.duplicate();
        backend.tool_libc = tool_libc;
        Ok(Some(backend))
    }

    /// The registry package and version an install of `tv` on `target` unpacks
    /// `filename` as. `mise lock` has already recorded the URL on `tv`.
    fn package_for_unpack(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
        filename: &str,
    ) -> Result<(AquaPackage, String, bool)> {
        let pkg = self.load_package()?;
        let raw_opts = tv.request.options().literal();
        let opts = AquaOptions::new(&raw_opts);
        let tool_libc = opts.libc()?.or(self.tool_libc);
        let url = tv
            .lock_platforms
            .get(&target.to_key())
            .and_then(|info| info.url.as_deref());
        // The tag an install of the locked URL selects overrides by, and no other
        // (`resolve_package`): another pick could lay out another tree.
        let tag = url.and_then(|url| locked_release_tag(&pkg, url, &tv.version, target, tool_libc));
        let versions = resolved_package_version_candidates(&tv.version, tag.as_deref(), &pkg);
        let versions = versions.iter().map(|v| v.as_ref()).collect_vec();
        let mut pkg = Self::package_for_target(target, pkg, &versions, &opts)?;
        let (target_os, target_arch) = Self::to_aqua_platform(target);
        if !is_platform_supported(&pkg.supported_envs, target_os, target_arch)
            && BackendOptions::new(&tv.request.options())
                .platform_string_for_target_without_base("url", target)
                .is_some()
        {
            bail!(
                "{} installs {} from a platform URL, which this digest does not unpack yet",
                self.id,
                target.to_key()
            );
        }
        let mut v = tag.clone().unwrap_or_else(|| tv.version.clone());
        let v_prefixed = (tag.is_none() && !tv.version.starts_with('v')).then(|| format!("v{v}"));
        if let Some(prefix) = &pkg.version_prefix
            && !v.starts_with(prefix)
        {
            v = format!("{prefix}{v}");
        }
        if let Some(url) = url {
            // The install's own reconstruction from the locked URL, so the tree
            // recorded is the one an install of that URL produces.
            let url_filename = get_filename_from_url(url);
            v = locked_install_version(
                &pkg,
                &tv.version,
                &v,
                v_prefixed.as_deref(),
                url,
                &url_filename,
            );
        }
        let before = pkg.replacements.get("linux").cloned();
        pkg = Self::apply_selected_asset_libc_replacement(pkg, target_os, filename);
        let selected_libc_sibling = before != pkg.replacements.get("linux").cloned();
        Ok((pkg, v, selected_libc_sibling))
    }

    fn load_package(&self) -> Result<AquaPackage> {
        let id = self.id.clone();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(AQUA_REGISTRY.package(&id))
        })
        .join()
        .map_err(|_| eyre!("aqua registry lookup panicked"))?
    }

    fn duplicate(&self) -> Self {
        let mut backend = Self::from_arg(self.ba.as_ref().clone());
        backend.verification_target = self.verification_target.clone();
        backend.tool_libc = self.tool_libc;
        backend.keep_registry_asset = self.keep_registry_asset;
        backend
    }

    /// A copy of `self` that downloads the asset the registry names rather than
    /// its sibling for another libc.
    fn keeping_registry_asset(&self) -> Self {
        let mut backend = self.duplicate();
        backend.keep_registry_asset = true;
        backend
    }

    /// Whether `filename` is a gnu build that mise chose over the asset the
    /// registry names, because nothing asked for a libc.
    fn replaced_registry_asset(&self, pkg: &AquaPackage, v: &str, filename: &str) -> Result<bool> {
        let preference = libc_asset_preference(&PlatformTarget::from_current(), self.tool_libc);
        if self.keep_registry_asset
            || preference != LibcAssetPreference::GlibcWithFallback
            || pkg.package_type() != AquaPackageType::GithubRelease
        {
            return Ok(false);
        }
        let is_gnu = asset_name_tokens(filename)
            .iter()
            .any(|token| matches!(token.as_str(), "gnu" | "glibc"));
        Ok(is_gnu
            && !pkg
                .asset_strs(v, os().as_ref(), arch().as_ref())?
                .iter()
                .any(|expected| expected.eq_ignore_ascii_case(filename)))
    }

    fn apply_aqua_libc_replacement(
        mut pkg: AquaPackage,
        target_os: &str,
        libc: Option<String>,
    ) -> AquaPackage {
        let Some(libc) = libc else {
            return pkg;
        };
        if target_os != "linux" {
            return pkg;
        }
        let Some(linux) = pkg.replacements.get_mut("linux") else {
            return pkg;
        };
        if is_aqua_linux_libc_replacement(linux) {
            let libc = if libc == "musl" { "musl" } else { "gnu" };
            let prefix = linux
                .strip_suffix("-gnu")
                .or_else(|| linux.strip_suffix("-musl"))
                .unwrap_or("unknown-linux");
            *linux = format!("{prefix}-{libc}");
        }
        pkg
    }

    fn apply_selected_asset_libc_replacement(
        pkg: AquaPackage,
        target_os: &str,
        filename: &str,
    ) -> AquaPackage {
        let tokens = asset_name_tokens(filename);
        let libc = if tokens.iter().any(|token| token == "musl") {
            Some("musl")
        } else if tokens
            .iter()
            .any(|token| matches!(token.as_str(), "gnu" | "glibc"))
        {
            Some("gnu")
        } else {
            None
        };
        Self::apply_aqua_libc_replacement(pkg, target_os, libc.map(str::to_string))
    }

    /// A lockfile that records SLSA provenance must not install without an expected signer,
    /// or the SLSA requirement would be dropped without a word.
    fn ensure_locked_slsa_signer(
        tv: &ToolVersion,
        locked_provenance: Option<&ProvenanceType>,
        pkg: &AquaPackage,
    ) -> Result<()> {
        if locked_provenance.is_some_and(ProvenanceType::is_slsa)
            && !pkg
                .slsa_provenance
                .as_ref()
                .is_some_and(|s| s.has_signer_identity())
        {
            bail!(
                "Lockfile requires SLSA provenance for {tv}, but Aqua registry metadata has no signer_identity and signer_issuer. Set slsa_signer_identity and slsa_signer_issuer in the tool options, or refresh the lockfile after choosing another verification method."
            );
        }
        Ok(())
    }

    /// Applies the tool options that change the package itself. Install and lock both resolve
    /// the package, so they share this to stay in agreement.
    fn apply_tool_options(pkg: AquaPackage, opts: &AquaOptions<'_>) -> Result<AquaPackage> {
        let pkg = Self::apply_var_options(pkg, opts)?;
        Self::apply_slsa_signer_options(pkg, opts)
    }

    /// Sets the expected SLSA signer from the tool options on every provenance configuration
    /// in the package, including version overrides. Packages without SLSA provenance are left
    /// alone: the options name the signer, not where the provenance asset lives.
    fn apply_slsa_signer_options(
        mut pkg: AquaPackage,
        opts: &AquaOptions<'_>,
    ) -> Result<AquaPackage> {
        let Some((identity, issuer)) = opts.slsa_signer()? else {
            return Ok(pkg);
        };
        let set_signer = |pkg: &mut AquaPackage| {
            if let Some(slsa) = pkg.slsa_provenance.as_mut() {
                slsa.signer_identity = Some(identity.to_string());
                slsa.signer_issuer = Some(issuer.to_string());
            }
        };
        set_signer(&mut pkg);
        pkg.version_overrides.iter_mut().for_each(set_signer);
        Ok(pkg)
    }

    fn apply_var_options(pkg: AquaPackage, opts: &AquaOptions<'_>) -> Result<AquaPackage> {
        if pkg.vars.is_empty() {
            return Ok(pkg);
        }
        let mut var_values = HashMap::new();
        for var in &pkg.vars {
            if let Some(value) = opts.var(&var.name)? {
                var_values.insert(var.name.clone(), value);
            }
        }
        pkg.with_var_values(var_values)
    }

    /// Security checks mise performs when installing `pkg`, across the base
    /// package and every version override.
    ///
    /// Provenance and signatures come from registry config only, because mise
    /// verifies nothing else: a `.sig` or `.intoto.jsonl` release asset without
    /// matching config is never checked.
    fn security_features(
        pkg: &AquaPackage,
        release_assets: &[github::GithubAsset],
    ) -> Vec<SecurityFeature> {
        let mut features = vec![];
        let all_pkgs: Vec<&AquaPackage> = std::iter::once(pkg)
            .chain(pkg.version_overrides.iter())
            .collect();

        // Checksum - check registry config OR actual release assets
        let has_checksum_config = all_pkgs.iter().any(|p| {
            p.checksum
                .as_ref()
                .is_some_and(|checksum| checksum.enabled())
        });
        let has_checksum_assets = release_assets.iter().any(|a| {
            let name = a.name.to_lowercase();
            name.contains("sha256")
                || name.contains("checksum")
                || name.ends_with(".sha256")
                || name.ends_with(".sha512")
        });
        if has_checksum_config || has_checksum_assets {
            let algorithm = all_pkgs
                .iter()
                .filter_map(|p| p.checksum.as_ref())
                .find_map(|c| c.algorithm.as_ref().map(|a| a.to_string()))
                .or_else(|| {
                    if has_checksum_assets {
                        Some("sha256".to_string())
                    } else {
                        None
                    }
                });
            features.push(SecurityFeature::Checksum { algorithm });
        }

        // GitHub Artifact Attestations require registry config so the badge
        // matches lock/install provenance verification behavior.
        if all_pkgs
            .iter()
            .any(|p| Self::has_github_attestations_config(p))
        {
            let signer_workflow = all_pkgs
                .iter()
                .filter_map(|p| {
                    p.github_artifact_attestations
                        .as_ref()
                        .filter(|a| a.enabled != Some(false))
                })
                .chain(all_pkgs.iter().filter_map(|p| {
                    Self::checksum_github_attestations_config(p)
                        .map(|(_, attestations)| attestations)
                }))
                .find_map(|a| a.signer_workflow.clone());
            features.push(SecurityFeature::GithubAttestations { signer_workflow });
        }

        if all_pkgs.iter().any(|p| {
            p.slsa_provenance
                .as_ref()
                .is_some_and(|s| s.enabled.unwrap_or(true) && s.has_signer_identity())
        }) {
            features.push(SecurityFeature::Slsa { level: None });
        }

        // Only a key or bundle is verified natively; Cosign `opts` are not run.
        if all_pkgs.iter().any(|p| {
            Self::binary_cosign_config(p).is_some() || Self::checksum_cosign_config(p).is_some()
        }) {
            features.push(SecurityFeature::Cosign);
        }

        if all_pkgs.iter().any(|p| {
            p.minisign
                .as_ref()
                .is_some_and(|m| m.enabled.unwrap_or(true))
                || Self::checksum_minisign_config(p).is_some()
        }) {
            let public_key = all_pkgs
                .iter()
                .filter_map(|p| p.minisign.as_ref().filter(|m| m.enabled != Some(false)))
                .chain(
                    all_pkgs
                        .iter()
                        .filter_map(|p| Self::checksum_minisign_config(p).map(|(_, m)| m)),
                )
                .find_map(|m| m.public_key.clone());
            features.push(SecurityFeature::Minisign { public_key });
        }

        features
    }

    fn has_native_cosign(cosign: &AquaCosign) -> bool {
        cosign.enabled != Some(false) && (cosign.key.is_some() || cosign.bundle.is_some())
    }

    fn binary_cosign_config(pkg: &AquaPackage) -> Option<&AquaCosign> {
        pkg.cosign
            .as_ref()
            .filter(|cosign| Self::has_native_cosign(cosign))
    }

    fn checksum_cosign_config(pkg: &AquaPackage) -> Option<(&AquaChecksum, &AquaCosign)> {
        let checksum = pkg
            .checksum
            .as_ref()
            .filter(|checksum| checksum.enabled())?;
        let cosign = checksum
            .cosign
            .as_ref()
            .filter(|cosign| Self::has_native_cosign(cosign))?;
        Some((checksum, cosign))
    }

    fn checksum_minisign_config(pkg: &AquaPackage) -> Option<(&AquaChecksum, &AquaMinisign)> {
        let checksum = pkg
            .checksum
            .as_ref()
            .filter(|checksum| checksum.enabled())?;
        let minisign = checksum
            .minisign
            .as_ref()
            .filter(|minisign| minisign.enabled != Some(false))?;
        Some((checksum, minisign))
    }

    fn checksum_github_attestations_config(
        pkg: &AquaPackage,
    ) -> Option<(&AquaChecksum, &AquaGithubArtifactAttestations)> {
        let checksum = pkg
            .checksum
            .as_ref()
            .filter(|checksum| checksum.enabled())?;
        let attestations = checksum
            .github_artifact_attestations
            .as_ref()
            .filter(|attestations| attestations.enabled != Some(false))?;
        Some((checksum, attestations))
    }

    /// The provenance the mise registry requires for `tv`: GitHub attestations, when
    /// the registry marks this backend as publishing them from a version on
    /// (`attestations_since`) and the aqua recipe declares them. From that version
    /// on, "no attestation for this file" is a downgrade, not a release that has
    /// none. Earlier versions, versions the registry can't place, and users who
    /// turned GitHub attestations off keep the recipe's best-effort check.
    fn registry_required_provenance(
        &self,
        tv: &ToolVersion,
        pkg: &AquaPackage,
    ) -> Option<ProvenanceType> {
        let settings = Settings::get();
        (settings.github_attestations
            && settings.aqua.github_attestations
            && Self::has_github_attestations_config(pkg)
            && crate::registry::requires_github_attestations(
                &self.ba.full_without_opts(),
                &tv.version,
            ))
        .then_some(ProvenanceType::GithubAttestations)
    }

    fn has_github_attestations_config(pkg: &AquaPackage) -> bool {
        pkg.github_artifact_attestations
            .as_ref()
            .is_some_and(|attestations| attestations.enabled != Some(false))
            || Self::checksum_github_attestations_config(pkg).is_some()
    }

    /// Detect provenance type from aqua registry package config.
    ///
    /// Returns the highest-priority provenance type that is configured and
    /// enabled for the package, based on the verified `ProvenanceType` priority
    /// order: GithubAttestations > Slsa > Cosign > Minisign.
    ///
    /// This detection is based on registry metadata only — no cryptographic
    /// verification happens here. Actual verification occurs at install time
    /// (and is always performed when `locked_verify_provenance` or `paranoid`
    /// is enabled).
    fn detect_provenance_type(&self, pkg: &AquaPackage) -> Option<ProvenanceType> {
        let settings = Settings::get();

        // Check for GitHub artifact attestations (highest priority)
        // The registry metadata (enabled flag, predicate_type, signer_workflow) is sufficient for
        // detection at lock-time. Actual cryptographic verification happens at
        // install time (always when locked_verify_provenance/paranoid is enabled,
        // or on first install when the lockfile doesn't yet have provenance).
        if settings.github_attestations
            && settings.aqua.github_attestations
            && Self::has_github_attestations_config(pkg)
        {
            return Some(ProvenanceType::GithubAttestations);
        }

        self.detect_non_github_provenance_type(pkg)
    }

    fn detect_non_github_provenance_type(&self, pkg: &AquaPackage) -> Option<ProvenanceType> {
        let settings = Settings::get();

        // Check for SLSA provenance
        if settings.slsa
            && settings.aqua.slsa
            && let Some(slsa) = &pkg.slsa_provenance
            && slsa.enabled != Some(false)
            && slsa.has_signer_identity()
        {
            return Some(ProvenanceType::Slsa { url: None });
        }

        // Check for cosign.
        // Only record cosign provenance if we can actually verify it natively
        // (key-based or bundle-based). Tools that only use opts require the external
        // cosign CLI which we don't shell out to.
        if settings.aqua.cosign
            && (Self::binary_cosign_config(pkg).is_some()
                || Self::checksum_cosign_config(pkg).is_some())
        {
            return Some(ProvenanceType::Cosign);
        }

        // Check for minisign
        if settings.aqua.minisign
            && (pkg
                .minisign
                .as_ref()
                .is_some_and(|minisign| minisign.enabled != Some(false))
                || Self::checksum_minisign_config(pkg).is_some())
        {
            return Some(ProvenanceType::Minisign);
        }

        None
    }

    async fn detect_github_attestations(
        &self,
        pkg: &AquaPackage,
        attestations: &AquaGithubArtifactAttestations,
        digest: &str,
    ) -> std::result::Result<bool, crate::github::sigstore::DetectError> {
        crate::github::sigstore::detect_attestations_with_predicate_type(
            &pkg.repo_owner,
            &pkg.repo_name,
            github::API_URL,
            digest,
            attestations.predicate_type.as_deref(),
            true,
        )
        .await
    }

    /// Verify provenance at lock time by downloading the artifact to a scratch directory
    /// and running the appropriate cryptographic verification. Only called for the
    /// current platform during `mise lock`.
    async fn verify_provenance_at_lock_time(
        &self,
        pkg: &AquaPackage,
        version: AquaVersion<'_>,
        artifact_url: &str,
        detected: &ProvenanceType,
        attestations_required: bool,
        checksum: &mut Option<String>,
    ) -> Result<Option<ProvenanceType>> {
        let AquaVersion { v, release_tag } = version;
        let tmp_dir = super::lock_scratch::download_dir()?;
        let filename = get_filename_from_url(artifact_url);
        let artifact_path = tmp_dir.path().join(&filename);

        info!(
            "downloading artifact for lock-time provenance verification: {}",
            filename
        );
        HTTP.download_file(artifact_url, &artifact_path, None)
            .await?;
        if let Some((algorithm, expected)) = checksum
            .as_deref()
            .and_then(|checksum| checksum.split_once(':'))
        {
            crate::hash::ensure_checksum(&artifact_path, expected, None, algorithm)?;
        }
        if checksum.is_none() {
            *checksum = Some(format!(
                "sha256:{}",
                crate::hash::file_hash_sha256(&artifact_path, None)?
            ));
        }
        let expected_checksum = checksum.as_deref();

        // GitHub attestations are the only mechanism that can come back with nothing to
        // check. As at install, that is not the end of it: the next mechanism the registry
        // declares (SLSA, cosign or minisign) still has to vouch for the artifact, or bytes
        // nobody signed would be locked on the strength of their own checksum, and a later
        // install would trust that entry without looking at any signature.
        let detected = match detected {
            ProvenanceType::GithubAttestations => {
                let status = if let Some(attestations) = pkg
                    .github_artifact_attestations
                    .as_ref()
                    .filter(|attestations| attestations.enabled != Some(false))
                {
                    self.run_github_attestation_check(
                        &artifact_path,
                        pkg,
                        attestations,
                        release_tag,
                    )
                    .await?
                } else {
                    let (checksum_config, attestations) =
                        Self::checksum_github_attestations_config(pkg).wrap_err(
                            "GitHub attestation provenance detected but no supported binary/checksum config found",
                        )?;
                    let checksum_path = self
                        .download_checksum_file(checksum_config, pkg, v, tmp_dir.path(), None)
                        .await?;
                    let status = self
                        .run_github_attestation_check(
                            &checksum_path,
                            pkg,
                            attestations,
                            release_tag,
                        )
                        .await?;
                    if status == GithubAttestationStatus::Verified {
                        self.verify_checksum_file_matches_expected(
                            checksum_config,
                            &checksum_path,
                            &artifact_path,
                            &filename,
                            expected_checksum,
                        )?;
                    }
                    status
                };
                match status {
                    GithubAttestationStatus::Verified => {
                        return Ok(Some(ProvenanceType::GithubAttestations));
                    }
                    GithubAttestationStatus::Unavailable if attestations_required => {
                        bail!(
                            "mise registry requires GitHub artifact attestations for {}/{} {v} \
                             but none exist for {filename}. This may indicate a downgrade attack.",
                            pkg.repo_owner,
                            pkg.repo_name
                        );
                    }
                    GithubAttestationStatus::Unavailable => {
                        match self.detect_non_github_provenance_type(pkg) {
                            Some(next) => next,
                            None => return Ok(None),
                        }
                    }
                }
            }
            detected => detected.clone(),
        };

        match detected {
            ProvenanceType::GithubAttestations => {
                unreachable!("detect_non_github_provenance_type never returns GitHub attestations")
            }
            ProvenanceType::Slsa { .. } => {
                let provenance_url = self
                    .run_slsa_check(&artifact_path, pkg, v, release_tag, tmp_dir.path(), None)
                    .await?;
                Ok(Some(ProvenanceType::Slsa {
                    url: Some(provenance_url),
                }))
            }
            ProvenanceType::Minisign => {
                if let Some(minisign) = pkg
                    .minisign
                    .as_ref()
                    .filter(|minisign| minisign.enabled != Some(false))
                {
                    self.run_minisign_check(MinisignCheck {
                        artifact_path: &artifact_path,
                        artifact_filename: &filename,
                        pkg,
                        config: minisign,
                        checksum: None,
                        version: v,
                        download_dir: tmp_dir.path(),
                        progress: None,
                    })
                    .await?;
                } else {
                    let (checksum_config, minisign) = Self::checksum_minisign_config(pkg).wrap_err(
                        "minisign provenance detected but no supported binary/checksum config found",
                    )?;
                    let checksum_path = self
                        .download_checksum_file(checksum_config, pkg, v, tmp_dir.path(), None)
                        .await?;
                    let checksum_filename = checksum_path
                        .file_name()
                        .and_then(|f| f.to_str())
                        .unwrap_or("checksum");
                    self.run_minisign_check(MinisignCheck {
                        artifact_path: &checksum_path,
                        artifact_filename: checksum_filename,
                        pkg,
                        config: minisign,
                        checksum: Some(checksum_config),
                        version: v,
                        download_dir: tmp_dir.path(),
                        progress: None,
                    })
                    .await?;
                    self.verify_checksum_file_matches_expected(
                        checksum_config,
                        &checksum_path,
                        &artifact_path,
                        &filename,
                        expected_checksum,
                    )?;
                }
                Ok(Some(ProvenanceType::Minisign))
            }
            ProvenanceType::Cosign => {
                if let Some(cosign) = Self::binary_cosign_config(pkg) {
                    self.run_cosign_check(&artifact_path, cosign, pkg, v, tmp_dir.path(), None)
                        .await?;
                } else {
                    let (checksum_config, cosign) = Self::checksum_cosign_config(pkg).wrap_err(
                        "cosign provenance detected but no supported binary/checksum config found",
                    )?;
                    let checksum_path = self
                        .download_checksum_file(checksum_config, pkg, v, tmp_dir.path(), None)
                        .await?;
                    self.run_cosign_check(&checksum_path, cosign, pkg, v, tmp_dir.path(), None)
                        .await?;
                    self.verify_checksum_file_matches_expected(
                        checksum_config,
                        &checksum_path,
                        &artifact_path,
                        &filename,
                        expected_checksum,
                    )?;
                }
                Ok(Some(ProvenanceType::Cosign))
            }
        }
    }

    // --- Shared verification helpers used by both lock-time and install-time ---

    /// Run GitHub artifact attestation verification against an already-downloaded artifact.
    /// An attestation made for a tag other than `release_tag`, when mise knows it, does not
    /// count: every release of the repository is attested, older ones included.
    async fn run_github_attestation_check(
        &self,
        artifact_path: &Path,
        pkg: &AquaPackage,
        attestations: &AquaGithubArtifactAttestations,
        release_tag: Option<&str>,
    ) -> Result<GithubAttestationStatus> {
        let release_tag = release_tag.map(str::to_string);
        let tags = release_tag.as_slice();
        // The aqua registry stores signer_workflow as a regex pattern (e.g. `\.github/workflows/release\.yaml`).
        // sigstore-verification's verify_attestations() uses plain str::contains(), not regex, so we must
        // unescape regex metacharacter escapes (e.g. `\.` → `.`) before passing the value through.
        let signer_workflow = attestations
            .signer_workflow
            .as_deref()
            .map(unescape_regex_literal);
        let repo = format!("{}/{}", pkg.repo_owner, pkg.repo_name);
        let predicate_type = attestations.predicate_type.as_deref();
        let mut verified_repo = repo.clone();

        let mut result = crate::github::sigstore::verify_attestation_with_predicate_type(
            crate::github::sigstore::PredicateAttestationRequest {
                artifact_path,
                owner: &pkg.repo_owner,
                repo: &pkg.repo_name,
                tags,
                expected_workflow: signer_workflow.as_deref(),
                predicate_type,
                api_url: None,
                use_versions_host: true,
            },
        )
        .await;

        // GitHub keeps release URLs working after a repository transfer, but the
        // certificate identity uses the canonical repository name. Verification
        // errors may aggregate a workflow mismatch with failures from unrelated
        // attestations, so resolve a confirmed transfer through GitHub and retry
        // with the same workflow policy rebased to the canonical repository.
        if attestation_needs_transfer_retry(&result)
            && let Ok(canonical_repo) = github::canonical_repo(&repo).await
            && !canonical_repo.eq_ignore_ascii_case(&repo)
            && let Some((canonical_owner, canonical_name)) = canonical_repo.split_once('/')
        {
            let canonical_workflow = signer_workflow
                .as_deref()
                .map(|workflow| rebase_github_signer_workflow(workflow, &repo, &canonical_repo));
            debug!(
                "retrying GitHub attestation verification for transferred repository {repo} as {canonical_repo}"
            );
            verified_repo.clone_from(&canonical_repo);
            result = crate::github::sigstore::verify_attestation_with_predicate_type(
                crate::github::sigstore::PredicateAttestationRequest {
                    artifact_path,
                    owner: canonical_owner,
                    repo: canonical_name,
                    tags,
                    expected_workflow: canonical_workflow.as_deref(),
                    predicate_type,
                    api_url: None,
                    use_versions_host: true,
                },
            )
            .await;
        }

        match result {
            Ok(true) => {
                debug!("GitHub attestations verified for {verified_repo}");
                Ok(GithubAttestationStatus::Verified)
            }
            Ok(false) => Err(eyre!(
                "GitHub artifact attestations verification returned false"
            )),
            Err(crate::github::sigstore::AttestationError::NoAttestations) => {
                Ok(GithubAttestationStatus::Unavailable)
            }
            Err(e)
                if !Settings::get().provenance_api_failures_fatal
                    && crate::github::sigstore::is_api_failure(&e) =>
            {
                warn!(
                    "GitHub artifact attestations API failed for {}/{}; skipping attestation provenance: {e}",
                    pkg.repo_owner, pkg.repo_name
                );
                Ok(GithubAttestationStatus::Unavailable)
            }
            Err(e) => Err(eyre!(
                "GitHub artifact attestations verification failed: {e}"
            )),
        }
    }

    /// Resolve the SLSA provenance canonical URL and optional API URL for a target
    /// platform without downloading or probing. `canonical_url` carries the real
    /// filename and is what gets stored as the lockfile provenance URL; `api_url`
    /// (if present) is the GitHub API asset endpoint that can serve private-repo
    /// assets — the actual reachability probe is deferred to download time (see
    /// `run_slsa_check`).
    async fn resolve_slsa_url(
        &self,
        pkg: &AquaPackage,
        v: &str,
        target_os: &str,
        target_arch: &str,
        target: &PlatformTarget,
    ) -> Result<(String, Option<String>)> {
        let slsa = pkg
            .slsa_provenance
            .as_ref()
            .wrap_err("SLSA provenance detected but no config found")?;

        let mut slsa_pkg = pkg.clone();
        (slsa_pkg.repo_owner, slsa_pkg.repo_name) =
            resolve_repo_info(slsa.repo_owner.as_ref(), slsa.repo_name.as_ref(), pkg);

        match slsa.r#type.as_deref().unwrap_or_default() {
            "github_release" => {
                let asset_strs = slsa.asset_strs(&slsa_pkg, v, target_os, target_arch)?;
                let (url, url_api, _) = self
                    .github_release_asset_for_target(&slsa_pkg, v, asset_strs, target)
                    .await?;
                Ok((url, url_api))
            }
            "http" => slsa
                .url(&slsa_pkg, v, target_os, target_arch)
                .map(|url| (url, None)),
            t => Err(eyre!("unsupported slsa type: {t}")),
        }
    }

    fn slsa_signer_identity(
        &self,
        pkg: &AquaPackage,
        version: &str,
    ) -> Result<Option<(String, String)>> {
        let Some(slsa) = pkg
            .slsa_provenance
            .as_ref()
            .filter(|s| s.has_signer_identity())
        else {
            return Ok(None);
        };
        let identity = pkg.parse_aqua_str(
            slsa.signer_identity.as_deref().unwrap(),
            version,
            &Default::default(),
            self.verification_os().as_ref(),
            self.verification_arch().as_ref(),
        )?;
        let issuer = pkg.parse_aqua_str(
            slsa.signer_issuer.as_deref().unwrap(),
            version,
            &Default::default(),
            self.verification_os().as_ref(),
            self.verification_arch().as_ref(),
        )?;
        Ok(Some((identity, issuer)))
    }

    /// Download SLSA provenance file and verify against an already-downloaded artifact.
    /// Returns the provenance download URL on success.
    async fn run_slsa_check(
        &self,
        artifact_path: &Path,
        pkg: &AquaPackage,
        v: &str,
        release_tag: Option<&str>,
        download_dir: &Path,
        pr: Option<&dyn SingleReport>,
    ) -> Result<String> {
        let (identity, issuer) = self.slsa_signer_identity(pkg, v)?.ok_or_else(|| {
            eyre!("SLSA provenance requires signer_identity and signer_issuer in Aqua registry metadata")
        })?;
        let source_repository = slsa_source_repository(pkg);
        let source_tag = slsa_source_tag(pkg, release_tag);
        if source_tag.is_none() {
            debug!("no release tag known for {v}; not checking the SLSA provenance's tag");
        }
        let signer = crate::github::sigstore::SlsaSignerIdentity {
            identity: &identity,
            issuer: &issuer,
            source_repository: Some(&source_repository),
            source_tag,
        };
        let target = self.verification_target();
        let (provenance_url, url_api) = self
            .resolve_slsa_url(
                pkg,
                v,
                self.verification_os().as_ref(),
                self.verification_arch().as_ref(),
                &target,
            )
            .await?;
        let download_url =
            select_github_download_url(pkg.private, &provenance_url, url_api.as_deref()).await;
        let provenance_path = download_dir.join(get_filename_from_url(&provenance_url));
        HTTP.download_file(&download_url, &provenance_path, pr)
            .await?;

        match crate::github::sigstore::verify_slsa_provenance(
            artifact_path,
            &provenance_path,
            1u8,
            signer,
        )
        .await
        {
            Ok(true) => {
                debug!("SLSA provenance verified");
                Ok(provenance_url)
            }
            Ok(false) => Err(eyre!("SLSA provenance verification failed")),
            Err(e) if crate::github::sigstore::is_slsa_subject_mismatch(&e) => {
                debug!(
                    "SLSA provenance did not cover downloaded artifact; trying archive content subjects: {e}"
                );
                match self
                    .run_slsa_archive_content_check(artifact_path, &provenance_path, pkg, v, signer)
                    .await?
                {
                    true => Ok(provenance_url),
                    false => Err(eyre!("SLSA archive content verification failed")),
                }
            }
            Err(e) => Err(e.into()),
        }
    }

    async fn run_slsa_archive_content_check(
        &self,
        artifact_path: &Path,
        provenance_path: &Path,
        pkg: &AquaPackage,
        v: &str,
        signer: crate::github::sigstore::SlsaSignerIdentity<'_>,
    ) -> Result<bool> {
        let format = pkg.format(
            v,
            self.verification_os().as_ref(),
            self.verification_arch().as_ref(),
        )?;
        let format = Self::effective_extraction_format(pkg, format)?;
        if !format.is_archive() {
            return Err(eyre!(
                "SLSA provenance subject mismatch and content-level fallback is only supported for archives"
            ));
        }
        // Aqua extraction does not auto-strip archive top-level directories.
        // Keep strip_components=0 so SLSA subjects are compared against the
        // same relative paths Aqua installs. The GitHub backend has separate
        // auto-strip behavior and mirrors it in its own fallback.
        let contents = file::archive_content_files(artifact_path, format, 0)?;
        let artifacts = contents
            .into_iter()
            .map(|content| crate::github::sigstore::SlsaArtifact {
                name: content.name,
                sha256: content.sha256,
            })
            .collect::<Vec<_>>();
        crate::github::sigstore::verify_slsa_provenance_artifacts(
            provenance_path,
            &artifacts,
            1u8,
            signer,
        )
        .await
        .map_err(|e| eyre!("content-level SLSA verification failed: {e}"))
    }

    /// Download minisign signature and verify against an already-downloaded artifact.
    async fn run_minisign_check(&self, check: MinisignCheck<'_>) -> Result<()> {
        let template_ctx = check
            .checksum
            .map(|checksum| {
                checksum.template_ctx(
                    check.pkg,
                    check.version,
                    self.verification_os().as_ref(),
                    self.verification_arch().as_ref(),
                )
            })
            .transpose()?;
        let sig_path = match check.config._type() {
            AquaMinisignType::GithubRelease => {
                let asset = if let Some(ctx) = &template_ctx {
                    let mut overrides = ctx.clone();
                    overrides.insert("Asset".to_string(), check.artifact_filename.to_string());
                    check.pkg.parse_aqua_str(
                        check.config.asset.as_ref().unwrap(),
                        check.version,
                        &overrides,
                        self.verification_os().as_ref(),
                        self.verification_arch().as_ref(),
                    )?
                } else {
                    check.config.asset(
                        check.pkg,
                        check.artifact_filename,
                        check.version,
                        self.verification_os().as_ref(),
                        self.verification_arch().as_ref(),
                    )?
                };
                let asset_strs = IndexSet::from([asset]);
                let (repo_owner, repo_name) = resolve_repo_info(
                    check.config.repo_owner.as_ref(),
                    check.config.repo_name.as_ref(),
                    check.pkg,
                );
                let mut sig_pkg = check.pkg.clone();
                sig_pkg.repo_owner = repo_owner;
                sig_pkg.repo_name = repo_name;
                let (url, download_url) = self
                    .github_release_asset_urls(&sig_pkg, check.version, asset_strs)
                    .await?;
                let path = check.download_dir.join(get_filename_from_url(&url));
                HTTP.download_file(&download_url, &path, check.progress)
                    .await?;
                path
            }
            AquaMinisignType::Http => {
                let url = if let Some(ctx) = &template_ctx {
                    check.pkg.parse_aqua_str(
                        check.config.url.as_ref().unwrap(),
                        check.version,
                        ctx,
                        self.verification_os().as_ref(),
                        self.verification_arch().as_ref(),
                    )?
                } else {
                    check.config.url(
                        check.pkg,
                        check.version,
                        self.verification_os().as_ref(),
                        self.verification_arch().as_ref(),
                    )?
                };
                let path = check
                    .download_dir
                    .join(format!("{}.minisig", check.artifact_filename));
                HTTP.download_file(&url, &path, check.progress).await?;
                path
            }
        };
        let data = file::read(check.artifact_path)?;
        let sig = file::read_to_string(&sig_path)?;
        // The key signs every release, so the signature must also name this file: otherwise an
        // older release's archive and its own signature pass as the requested version
        minisign::verify_for_file(
            &check.config.public_key(
                check.pkg,
                check.version,
                self.verification_os().as_ref(),
                self.verification_arch().as_ref(),
            )?,
            &data,
            &sig,
            check.artifact_filename,
        )?;
        debug!("minisign verified");
        Ok(())
    }

    /// Download cosign key/signature/bundle and verify a target file.
    async fn run_cosign_check(
        &self,
        target_path: &Path,
        cosign: &AquaCosign,
        pkg: &AquaPackage,
        v: &str,
        download_dir: &Path,
        pr: Option<&dyn SingleReport>,
    ) -> Result<()> {
        if let Some(key) = &cosign.key {
            let mut key_pkg = pkg.clone();
            (key_pkg.repo_owner, key_pkg.repo_name) =
                resolve_repo_info(key.repo_owner.as_ref(), key.repo_name.as_ref(), pkg);
            let (key_url, key_download_url) = match key.r#type.as_deref().unwrap_or_default() {
                "github_release" => {
                    let asset_strs = key.asset_strs(
                        pkg,
                        v,
                        self.verification_os().as_ref(),
                        self.verification_arch().as_ref(),
                    )?;
                    self.github_release_asset_urls(&key_pkg, v, asset_strs)
                        .await?
                }
                "http" => {
                    let url = key.url(
                        pkg,
                        v,
                        self.verification_os().as_ref(),
                        self.verification_arch().as_ref(),
                    )?;
                    (url.clone(), url)
                }
                t => return Err(eyre!("unsupported cosign key type: {t}")),
            };
            let key_path = download_dir.join(get_filename_from_url(&key_url));
            HTTP.download_file(&key_download_url, &key_path, pr).await?;

            let sig_path = if let Some(signature) = &cosign.signature {
                let mut sig_pkg = pkg.clone();
                (sig_pkg.repo_owner, sig_pkg.repo_name) = resolve_repo_info(
                    signature.repo_owner.as_ref(),
                    signature.repo_name.as_ref(),
                    pkg,
                );
                let (sig_url, sig_download_url) =
                    match signature.r#type.as_deref().unwrap_or_default() {
                        "github_release" => {
                            let asset_strs = signature.asset_strs(
                                pkg,
                                v,
                                self.verification_os().as_ref(),
                                self.verification_arch().as_ref(),
                            )?;
                            self.github_release_asset_urls(&sig_pkg, v, asset_strs)
                                .await?
                        }
                        "http" => {
                            let url = signature.url(
                                pkg,
                                v,
                                self.verification_os().as_ref(),
                                self.verification_arch().as_ref(),
                            )?;
                            (url.clone(), url)
                        }
                        t => return Err(eyre!("unsupported cosign signature type: {t}")),
                    };
                let path = download_dir.join(get_filename_from_url(&sig_url));
                HTTP.download_file(&sig_download_url, &path, pr).await?;
                path
            } else {
                target_path.with_extension("sig")
            };

            match crate::github::sigstore::verify_cosign_signature_with_key(
                target_path,
                &sig_path,
                &key_path,
            )
            .await
            {
                Ok(true) => {
                    debug!("cosign (key) verified");
                    Ok(())
                }
                Ok(false) => Err(eyre!("cosign key-based verification returned false")),
                Err(e) => Err(eyre!("cosign key-based verification failed: {e}")),
            }
        } else if let Some(bundle) = &cosign.bundle {
            let mut bundle_pkg = pkg.clone();
            (bundle_pkg.repo_owner, bundle_pkg.repo_name) =
                resolve_repo_info(bundle.repo_owner.as_ref(), bundle.repo_name.as_ref(), pkg);
            let (bundle_url, bundle_download_url) =
                match bundle.r#type.as_deref().unwrap_or_default() {
                    "github_release" => {
                        let asset_strs = bundle.asset_strs(
                            pkg,
                            v,
                            self.verification_os().as_ref(),
                            self.verification_arch().as_ref(),
                        )?;
                        self.github_release_asset_urls(&bundle_pkg, v, asset_strs)
                            .await?
                    }
                    "http" => {
                        let url = bundle.url(
                            pkg,
                            v,
                            self.verification_os().as_ref(),
                            self.verification_arch().as_ref(),
                        )?;
                        (url.clone(), url)
                    }
                    t => return Err(eyre!("unsupported cosign bundle type: {t}")),
                };
            let bundle_path = download_dir.join(get_filename_from_url(&bundle_url));
            HTTP.download_file(&bundle_download_url, &bundle_path, pr)
                .await?;

            let opts = cosign.opts(
                pkg,
                v,
                self.verification_os().as_ref(),
                self.verification_arch().as_ref(),
            )?;
            let result = if let Some(key_url) = cosign_opt_value(&opts, "--key") {
                let key_path = download_dir.join(get_filename_from_url(key_url));
                HTTP.download_file(key_url, &key_path, pr).await?;
                crate::github::sigstore::verify_cosign_signature_with_key(
                    target_path,
                    &bundle_path,
                    &key_path,
                )
                .await
            } else {
                let identity = crate::github::sigstore::CosignIdentity::from_opts(&opts)?;
                crate::github::sigstore::verify_cosign_signature(
                    target_path,
                    &bundle_path,
                    &identity,
                )
                .await
            };

            match result {
                Ok(true) => {
                    debug!("cosign (bundle) verified");
                    Ok(())
                }
                Ok(false) => Err(eyre!("cosign bundle-based verification returned false")),
                Err(e) => Err(eyre!("cosign bundle-based verification failed: {e}")),
            }
        } else {
            Err(eyre!("cosign detected but no key or bundle configured"))
        }
    }

    /// Download checksum file to the given directory.
    async fn download_checksum_file(
        &self,
        checksum: &AquaChecksum,
        pkg: &AquaPackage,
        v: &str,
        download_dir: &Path,
        pr: Option<&dyn SingleReport>,
    ) -> Result<PathBuf> {
        let (url, download_url) = self.resolve_checksum_file_url(checksum, pkg, v).await?;
        let path = download_dir.join(get_filename_from_url(&url));
        HTTP.download_file(&download_url, &path, pr).await?;
        Ok(path)
    }

    /// Returns `(canonical_url, transport_url)` for the checksum file (see
    /// `github_release_asset_urls`).
    async fn resolve_checksum_file_url(
        &self,
        checksum: &AquaChecksum,
        pkg: &AquaPackage,
        v: &str,
    ) -> Result<(String, String)> {
        match checksum._type() {
            AquaChecksumType::GithubRelease => {
                let asset_strs = checksum.asset_strs(
                    pkg,
                    v,
                    self.verification_os().as_ref(),
                    self.verification_arch().as_ref(),
                )?;
                self.github_release_asset_urls(pkg, v, asset_strs).await
            }
            AquaChecksumType::Http => checksum
                .url(
                    pkg,
                    v,
                    self.verification_os().as_ref(),
                    self.verification_arch().as_ref(),
                )
                .map(|url| (url.clone(), url)),
        }
    }

    /// Bind the downloaded artifact to a checksum file whose signature has already been
    /// verified. The expected checksum (usually GitHub's asset digest, which is sha256 and
    /// follows a re-upload) can only be compared with the signed digest when both use the
    /// same algorithm. Otherwise the artifact itself is hashed with the signed file's
    /// algorithm: skipping the comparison would leave nothing tying it to the signature.
    fn verify_checksum_file_matches_expected(
        &self,
        checksum_config: &AquaChecksum,
        checksum_path: &Path,
        artifact_path: &Path,
        artifact_filename: &str,
        expected_checksum: Option<&str>,
    ) -> Result<()> {
        let checksum_content = file::read_to_string_bom(checksum_path)?;
        let checksum_str = self.parse_checksum_from_content(
            &checksum_content,
            checksum_config,
            artifact_filename,
        )?;
        let algorithm = checksum_config.algorithm();
        let checksum_val = format!("{algorithm}:{checksum_str}");
        if let Some(expected) = expected_checksum
            && same_checksum_algorithm(expected, &checksum_val)
        {
            if expected != checksum_val {
                bail!(
                    "verified checksum file digest does not match expected checksum for {artifact_filename}"
                );
            }
            return Ok(());
        }
        crate::hash::ensure_checksum(artifact_path, &checksum_str, None, algorithm.as_ref())
            .wrap_err_with(|| {
                format!(
                    "verified checksum file digest does not match downloaded {artifact_filename}"
                )
            })
    }

    pub(crate) fn from_arg(ba: BackendArg) -> Self {
        let full = ba.full_without_opts();
        let mut id = full.split_once(":").unwrap_or(("", &full)).1;
        if !id.contains("/") {
            // A bare name that is not in mise's registry may be a package of a custom
            // aqua registry, which can only be looked up asynchronously. If no registry
            // has it, `AQUA_REGISTRY.package` reports "package not found" on first use.
            id = REGISTRY
                .get(id)
                .and_then(|t| t.backends.iter().find_map(|s| s.full.strip_prefix("aqua:")))
                .unwrap_or(id);
        }
        let cache_path = ba.cache_path().to_path_buf();
        Self {
            id: id.to_string(),
            ba: Arc::new(ba),
            verification_target: None,
            tool_libc: None,
            keep_registry_asset: false,
            // Bumped from `version_tags.msgpack.z`: this cache used to be filtered
            // by the inline `prerelease` opt, so previously cached lists could be
            // missing pre-release tags needed at install/lock time. The new cache
            // always stores the superset.
            version_tags_cache: CacheManagerBuilder::new(
                cache_path.join("version_tags_v2.msgpack.z"),
            )
            // The directory is named by the kebab-cased short name, which two
            // packages can share.
            .with_cache_key(id.to_string())
            .with_fresh_duration(Settings::get().fetch_remote_versions_cache())
            .build(),
        }
    }

    /// From mise-versions for any public repository, the package's own or
    /// another it reads (kubectl's releases are kubernetes/kubernetes', a
    /// checksum or signer can live elsewhere): its release data is pinned to
    /// the repository asked for, and what it describes is verified on
    /// download.
    async fn get_github_release(&self, repo: &str, tag: &str) -> Result<github::GithubRelease> {
        github::get_release_for_url_with_versions_host(github::API_URL, repo, tag, true).await
    }

    /// The release GitHub marks as "Latest", with the metadata that came back
    /// with it.
    ///
    /// Returning the release date matters for `minimum_release_age`: without it
    /// the trait has to recover the date by looking this version up in the
    /// cached remote-version list, and a list that has not yet caught up with
    /// upstream makes an eligible release look ineligible. See
    /// `latest_stable_candidate_allowed_by_before_date`.
    /// `tool_libc` is the tool's `libc` option. This fast path is per tool, unlike the version
    /// list, which is one cache shared by every configuration of the tool.
    async fn latest_marked_release_info(
        &self,
        tool_libc: Option<&str>,
    ) -> Result<Option<VersionInfo>> {
        if Settings::get().offline() {
            trace!("Skipping latest stable version due to offline mode");
            return Ok(None);
        }

        let pkg = match AQUA_REGISTRY.package(&self.id).await {
            Ok(pkg) => pkg,
            Err(e) => {
                warn!("Latest version cannot be fetched: {}", e);
                return Ok(None);
            }
        };

        if pkg.repo_owner.is_empty() || pkg.repo_name.is_empty() {
            warn_once!(
                "aqua package {} has no repo_owner and/or repo_name, so its versions cannot be listed. Pin an exact version to install it.",
                self.id
            );
            return Ok(None);
        }

        if pkg.version_source.as_deref() == Some("github_tag") {
            return Ok(None);
        }

        let repo = format!("{}/{}", pkg.repo_owner, pkg.repo_name);
        let release = match self.get_github_release(&repo, "latest").await {
            Ok(release) => release,
            // GitHub's "latest" mark can't be read for a release without
            // assets, which mise-versions doesn't serve (kubernetes,
            // terraform, vault). A fresh whole release list gives the newest
            // stable release instead, which is where the mark sits unless a
            // maintainer moved it.
            // Only when the mark is known to be unreadable (a 404); after a
            // temporary failure the newest stable release could differ from it.
            Err(e) => {
                let listed = if crate::http::error_code(&e) == Some(404) {
                    github::newest_listed_stable_release(&repo).await
                } else {
                    None
                };
                match listed {
                    Some(listed) => github::GithubRelease {
                        tag_name: listed.tag_name,
                        draft: false,
                        prerelease: false,
                        created_at: listed.released_at.clone().unwrap_or_default(),
                        published_at: listed.released_at,
                        assets: vec![],
                    },
                    None => {
                        debug!(
                            "Failed to fetch latest GitHub release for aqua package {}: {e}",
                            self.id
                        );
                        return Ok(None);
                    }
                }
            }
        };

        let target = PlatformTarget::from_current();
        let (target_os, target_arch) = Self::to_aqua_platform(&target);
        let target_libc = Self::target_variant_libc(&target, tool_libc);
        match marked_release_version_info(
            &pkg,
            &release,
            target_os,
            target_arch,
            target_libc.as_deref(),
        ) {
            Ok(info) => Ok(info),
            Err(e) => {
                debug!(
                    "Failed to resolve latest GitHub release tag for aqua package {}: {e}",
                    self.id
                );
                Ok(None)
            }
        }
    }

    /// The release tag the versions host's list records for `tv`'s version, so
    /// installing or locking a registry tool for `target` doesn't fetch the
    /// whole release list (`get_version_tags`) just to find it. Accepted only
    /// when this package maps the tag back to the version, which is the test
    /// `get_version_tags` applies to the tags it lists.
    ///
    /// Only a hint: the host's list can trail a retag upstream, and a tag
    /// returned here is the only spelling tried for `target`, without the
    /// `v` alternative or the URL probe it would otherwise get. So it is
    /// confirmed for `target` first (see [`Self::confirm_listed_tag`]); `None`
    /// sends that target down the old path, alternatives and probe included.
    async fn listed_release_tag(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
    ) -> Option<String> {
        let version = tv.version.as_str();
        let config = Config::get().await.ok()?;
        let url = self.listed_release_url(&config, version).await?;
        let pkg = AQUA_REGISTRY.package(&self.id).await.ok()?;
        let repo_url = format!("https://github.com/{}/{}", pkg.repo_owner, pkg.repo_name);
        let tag = backend::release_tag_from_url(&url, &repo_url)?;
        let (target_os, target_arch) = Self::to_aqua_platform(target);
        // Mapped as `get_version_tags` maps the tags it lists.
        let target_libc = Self::target_variant_libc(target, None);
        let (listed, _) =
            versioned_package_from_tag(&pkg, &tag, target_os, target_arch, target_libc.as_deref())
                .ok()??;
        if listed != version {
            return None;
        }
        let raw_opts = tv.request.options().literal();
        let opts = AquaOptions::new(&raw_opts);
        self.confirm_listed_tag(pkg, &tag, target, &opts)
            .await
            .then_some(tag)
    }

    /// Whether `tag` installs `pkg` for `target`, checked without a GitHub
    /// API request beyond the one installing makes anyway (see
    /// [`ListedTagCheck`]). URL packages probe `target`'s own artifact: the
    /// host's may not exist, or may exist where `target`'s doesn't.
    async fn confirm_listed_tag(
        &self,
        pkg: AquaPackage,
        tag: &str,
        target: &PlatformTarget,
        opts: &AquaOptions<'_>,
    ) -> bool {
        let repo = format!("{}/{}", pkg.repo_owner, pkg.repo_name);
        let Ok(pkg) = Self::package_for_target(target, pkg, &[tag], opts) else {
            return false;
        };
        let v = version_with_prefix(tag, pkg.version_prefix.as_deref());
        let (target_os, target_arch) = Self::to_aqua_platform(target);
        let confirmed = match self.listed_tag_check(&pkg, &v, target_os, target_arch) {
            // The same release fetch installing makes for this tag (cached),
            // and the asset it would pick for `target` must be on it.
            ListedTagCheck::Release => match self.get_github_release(&repo, &v).await {
                Ok(release) => self.release_has_target_asset(&pkg, &v, &release, target),
                Err(e) => {
                    debug!("[{}] listed tag {tag} did not resolve: {e:#}", self.id);
                    false
                }
            },
            ListedTagCheck::ArtifactUrl(url) => artifact_url_exists(&url).await,
            ListedTagCheck::Unconfirmable => false,
        };
        if !confirmed {
            debug!(
                "[{}] not relying on listed tag {tag} for {}",
                self.id,
                target.to_key()
            );
        }
        confirmed
    }

    /// Whether `release` holds the asset installing `pkg` as `v` would select
    /// for `target`. A release that exists without it is the wrong spelling
    /// for this target (`1.2.3` and `v1.2.3` can carry different assets).
    fn release_has_target_asset(
        &self,
        pkg: &AquaPackage,
        v: &str,
        release: &github::GithubRelease,
        target: &PlatformTarget,
    ) -> bool {
        let (target_os, target_arch) = Self::to_aqua_platform(target);
        pkg.asset_strs(v, target_os, target_arch)
            .is_ok_and(|asset_strs| {
                select_github_release_asset(
                    &release.assets,
                    &asset_strs,
                    libc_asset_preference(target, self.tool_libc),
                )
                .is_some()
            })
    }

    /// How [`Self::confirm_listed_tag`] confirms a listed tag for `pkg`,
    /// installed as version `v` on `target_os`/`target_arch`.
    fn listed_tag_check(
        &self,
        pkg: &AquaPackage,
        v: &str,
        target_os: &str,
        target_arch: &str,
    ) -> ListedTagCheck {
        match pkg.package_type() {
            // The release lookup installing makes next; it is cached.
            AquaPackageType::GithubRelease => ListedTagCheck::Release,
            // A private repository's browser URLs need the API to reach.
            _ if pkg.private => ListedTagCheck::Unconfirmable,
            AquaPackageType::Http => pkg
                .url(v, target_os, target_arch)
                .map_or(ListedTagCheck::Unconfirmable, ListedTagCheck::ArtifactUrl),
            AquaPackageType::GithubArchive => {
                ListedTagCheck::ArtifactUrl(self.github_archive_url(pkg, v))
            }
            AquaPackageType::GithubContent if pkg.path.is_some() => {
                ListedTagCheck::ArtifactUrl(self.github_content_url(pkg, v))
            }
            _ => ListedTagCheck::Unconfirmable,
        }
    }

    async fn get_version_tags(&self) -> Result<Vec<(String, String)>> {
        self.version_tags_cache
            .get_or_try_init_async_if(
                || async {
                    let pkg = AQUA_REGISTRY.package(&self.id).await?;
                    let mut versions = Vec::new();
                    if !pkg.repo_owner.is_empty() && !pkg.repo_name.is_empty() {
                        // Always fetch the superset; install/lock resolution needs
                        // every tag (including pre-releases) regardless of the
                        // current `prerelease` opt, since the user may have pinned
                        // a pre-release version under a project-local override.
                        let tags = get_tags(&pkg).await?;
                        let target = PlatformTarget::from_current();
                        let (target_os, target_arch) = Self::to_aqua_platform(&target);
                        let target_libc = Self::target_variant_libc(&target, None);
                        for tag in tags.into_iter().rev() {
                            let (version, _) = match versioned_package_from_tag(
                                &pkg,
                                &tag,
                                target_os,
                                target_arch,
                                target_libc.as_deref(),
                            ) {
                                Ok(Some(versioned)) => versioned,
                                Ok(None) => continue,
                                Err(e) => {
                                    warn!("[{}] aqua version filter error: {e}", self.ba());
                                    continue;
                                }
                            };
                            versions.push((version, tag));
                        }
                    } else {
                        bail!(
                            "aqua package {} does not have repo_owner and/or repo_name.",
                            self.id
                        );
                    }
                    Ok(versions)
                },
                // Don't cache an empty tag list: the all-filtered happy path can
                // produce `[]` (valid repo, but no platform-matching release), and
                // a transient registry blip could too. Caching it would persist a
                // miss — same class as #9444 "don't cache empty version lists".
                |versions| !versions.is_empty(),
            )
            .await
    }

    /// Returns `(url, url_api, checked, digest)` where `url_api` is the GitHub API asset
    /// endpoint used as a download fallback for private repositories.
    async fn get_url(
        &self,
        pkg: &AquaPackage,
        v: &str,
    ) -> Result<(String, Option<String>, bool, Option<String>)> {
        match pkg.package_type() {
            AquaPackageType::GithubRelease => self
                .github_release_url(pkg, v)
                .await
                .map(|(url, url_api, digest)| (url, url_api, true, digest)),
            AquaPackageType::GithubContent => {
                if pkg.path.is_some() {
                    Ok((
                        self.github_content_url(pkg, v),
                        Some(self.github_content_api_url(pkg, v)),
                        false,
                        None,
                    ))
                } else {
                    bail!("github_content package requires `path`")
                }
            }
            AquaPackageType::GithubArchive => Ok((
                self.github_archive_url(pkg, v),
                Some(self.github_archive_api_url(pkg, v)),
                false,
                None,
            )),
            AquaPackageType::Http => pkg
                .url(v, os().as_ref(), arch().as_ref())
                .map(|url| (url, None, false, None)),
            ref t => bail!("unsupported aqua package type: {t}"),
        }
    }

    async fn github_release_url(
        &self,
        pkg: &AquaPackage,
        v: &str,
    ) -> Result<(String, Option<String>, Option<String>)> {
        let target = PlatformTarget::from_current();
        let asset_strs = pkg.asset_strs(v, os().as_ref(), arch().as_ref())?;
        self.github_release_asset_for_target(pkg, v, asset_strs, &target)
            .await
    }

    /// Resolve a GitHub release asset to `(canonical_url, transport_url)`.
    ///
    /// `canonical_url` is the browser download URL (`github.com/.../releases/download/...`),
    /// which carries the real asset filename — use it for filename derivation and for any
    /// URL persisted as metadata (e.g. the stored SLSA provenance URL). `transport_url` is
    /// the URL to actually download from: for private repos the browser URL returns
    /// 404/HTML, so it falls back to the API asset endpoint
    /// (`api.github.com/.../releases/assets/{id}`, see `github::pick_reachable_asset_url`).
    /// The two differ only when the fallback fires, so callers must not derive filenames
    /// from `transport_url`. Used for auxiliary assets (provenance, signatures, checksum
    /// files) so they install from private repos too, not just the main artifact.
    async fn github_release_asset_urls(
        &self,
        pkg: &AquaPackage,
        v: &str,
        asset_strs: IndexSet<String>,
    ) -> Result<(String, String)> {
        let target = self.verification_target();
        self.github_release_asset_urls_for_target(pkg, v, asset_strs, &target)
            .await
    }

    async fn github_release_asset_urls_for_target(
        &self,
        pkg: &AquaPackage,
        v: &str,
        asset_strs: IndexSet<String>,
        target: &PlatformTarget,
    ) -> Result<(String, String)> {
        let (url, url_api, _) = self
            .github_release_asset_for_target(pkg, v, asset_strs, target)
            .await?;
        let transport = select_github_download_url(pkg.private, &url, url_api.as_deref()).await;
        Ok((url, transport))
    }

    async fn github_release_asset_for_target(
        &self,
        pkg: &AquaPackage,
        v: &str,
        asset_strs: IndexSet<String>,
        target: &PlatformTarget,
    ) -> Result<(String, Option<String>, Option<String>)> {
        // Aqua metadata sometimes names only one libc variant even when the release
        // publishes both. Prefer the target libc sibling while retaining the exact
        // metadata asset as a fallback for unqualified Linux targets.
        let preference = if self.keep_registry_asset {
            LibcAssetPreference::Exact
        } else {
            libc_asset_preference(target, self.tool_libc)
        };
        self.github_release_asset_matching(pkg, v, asset_strs, preference)
            .await
    }

    /// Returns `(browser_download_url, api_asset_url, digest)`.
    ///
    /// The browser download URL (`github.com/.../releases/download/...`) is kept as the
    /// canonical URL so filename derivation, lockfile storage and version detection are
    /// unchanged. The API asset endpoint (`api.github.com/.../releases/assets/{id}`) is
    /// returned alongside because the browser URL returns 404/HTML for **private**
    /// repositories even with a valid token — only the API endpoint serves private assets
    /// (with a bearer token and `Accept: application/octet-stream`, both added
    /// automatically by `host_auth_headers` for github API URLs). The download path probes
    /// the browser URL and falls back to the API URL when it isn't directly reachable.
    /// This mirrors how the github backend already handles private repositories.
    async fn github_release_asset_matching(
        &self,
        pkg: &AquaPackage,
        v: &str,
        asset_strs: IndexSet<String>,
        libc_preference: LibcAssetPreference,
    ) -> Result<(String, Option<String>, Option<String>)> {
        let gh_id = format!("{}/{}", pkg.repo_owner, pkg.repo_name);
        let gh_release = self.get_github_release(&gh_id, v).await?;

        // Prioritize order of asset_strs
        let asset = select_github_release_asset(&gh_release.assets, &asset_strs, libc_preference)
            .wrap_err_with(|| {
            format!(
                "no asset found: {}\nAvailable assets:\n{}",
                asset_strs.iter().join(", "),
                gh_release.assets.iter().map(|a| &a.name).join("\n")
            )
        })?;
        ensure_download_url_names_asset(asset)?;

        Ok((
            asset.browser_download_url.to_string(),
            Some(asset.url.to_string()),
            asset.digest.clone(),
        ))
    }

    /// Built from path segments like the API URLs below, so the tag (which may hold `/`, as in
    /// `cli/v1.2.3`) cannot add `..` segments, a query or a fragment.
    fn github_archive_url(&self, pkg: &AquaPackage, v: &str) -> String {
        let mut url = Url::parse("https://github.com").expect("GitHub URL should be valid");
        url.path_segments_mut()
            .expect("GitHub URL should support path segments")
            .extend([
                pkg.repo_owner.as_str(),
                pkg.repo_name.as_str(),
                "archive",
                "refs",
                "tags",
            ])
            .extend(format!("{v}.tar.gz").split('/'));
        url.to_string()
    }

    /// Names the tag in full, like the archive URL above. See [`Self::github_content_url`].
    fn github_archive_api_url(&self, pkg: &AquaPackage, v: &str) -> String {
        let mut url = Url::parse(github::API_URL).expect("GitHub API URL should be valid");
        url.path_segments_mut()
            .expect("GitHub API URL should support path segments")
            .extend([
                "repos",
                pkg.repo_owner.as_str(),
                pkg.repo_name.as_str(),
                "tarball",
                "refs",
                "tags",
                v,
            ]);
        url.to_string()
    }

    /// The version is looked up under `refs/tags`, like the archive URL above. In the ref
    /// position GitHub also resolves a branch, a full ref or a commit id, including the head of
    /// an unmerged pull request or a commit pushed to a fork. A version can come from a config
    /// that needs no trust or from the versions host, so it may only select a tag the
    /// repository's owners created.
    fn github_content_url(&self, pkg: &AquaPackage, v: &str) -> String {
        let mut url = Url::parse("https://raw.githubusercontent.com")
            .expect("GitHub content URL should be valid");
        {
            let mut segments = url
                .path_segments_mut()
                .expect("GitHub content URL should support path segments");
            segments.extend([
                pkg.repo_owner.as_str(),
                pkg.repo_name.as_str(),
                "refs",
                "tags",
            ]);
            segments.extend(v.split('/'));
            segments.extend(pkg.path.as_deref().unwrap().split('/'));
        }
        url.to_string()
    }

    fn github_content_api_url(&self, pkg: &AquaPackage, v: &str) -> String {
        let mut url = Url::parse(github::API_URL).expect("GitHub API URL should be valid");
        {
            let mut segments = url
                .path_segments_mut()
                .expect("GitHub API URL should support path segments");
            segments.extend([
                "repos",
                pkg.repo_owner.as_str(),
                pkg.repo_name.as_str(),
                "contents",
            ]);
            segments.extend(pkg.path.as_deref().unwrap().split('/'));
        }
        // Names the tag in full. See [`Self::github_content_url`].
        url.query_pairs_mut()
            .append_pair("ref", &format!("refs/tags/{v}"));
        url.to_string()
    }

    /// Fetch checksum from a checksum file without downloading the actual tarball.
    /// This is used for cross-platform lockfile generation.
    ///
    /// `Ok(None)` means the registry declares no checksum for the artifact. A declared
    /// checksum file that cannot be found, downloaded or that has no row for the artifact
    /// is an error, as it is for an install.
    async fn fetch_checksum_from_file(
        &self,
        pkg: &AquaPackage,
        v: &str,
        target_os: &str,
        target_arch: &str,
        filename: Option<&str>,
        target: &PlatformTarget,
    ) -> Result<Option<String>> {
        let Some(checksum_config) = &pkg.checksum else {
            return Ok(None);
        };
        if !checksum_config.enabled() {
            return Ok(None);
        }
        let Some(filename) = filename else {
            return Ok(None);
        };

        // Get the checksum file URL
        let url = match checksum_config._type() {
            AquaChecksumType::GithubRelease => {
                let asset_strs = checksum_config.asset_strs(pkg, v, target_os, target_arch)?;
                // No filename derivation is needed here, so the transport URL is all that
                // is needed.
                self.github_release_asset_urls_for_target(pkg, v, asset_strs, target)
                    .await
                    .wrap_err("could not find the checksum file in the release")?
                    .1
            }
            AquaChecksumType::Http => checksum_config.url(pkg, v, target_os, target_arch)?,
        };

        // Download checksum file content. `get_text` decodes with BOM sniffing (reqwest's
        // `text_with_charset` -> `encoding_rs::Encoding::decode`), so a UTF-16 checksum file is
        // handled here without help — unlike the install path above, which reads from disk. It
        // also detects an HTML body and retries over https, which reading bytes would skip.
        let checksum_content = HTTP
            .get_text(&url)
            .await
            // The URL stays out: a private one can carry a token in its query.
            .wrap_err("could not download the checksum file")?;

        // Parse checksum from file content
        let checksum_str =
            self.parse_checksum_from_content(&checksum_content, checksum_config, filename)?;

        Ok(Some(format!(
            "{}:{}",
            checksum_config.algorithm(),
            checksum_str
        )))
    }

    /// Parse a checksum from checksum file content for a specific filename.
    fn parse_checksum_from_content(
        &self,
        content: &str,
        checksum_config: &AquaChecksum,
        filename: &str,
    ) -> Result<String> {
        let mut checksum_file = content.to_string();

        if checksum_config.file_format() == "regexp" {
            let pattern = checksum_config.pattern();
            if let Some(file_pattern) = &pattern.file {
                let re = regex::Regex::new(file_pattern.as_str())?;
                let Some(line) = checksum_file
                    .lines()
                    .find(|l| re.captures(l).is_some_and(|c| c[1].to_string() == filename))
                else {
                    bail!("no checksum entry found for {filename} in checksum file");
                };
                checksum_file = line.to_string();
            }
            let re = regex::Regex::new(pattern.checksum.as_str())?;
            if let Some(caps) = re.captures(checksum_file.as_str()) {
                checksum_file = caps[1].to_string();
            } else {
                debug!(
                    "no checksum found matching {} in checksum file",
                    pattern.checksum
                );
            }
        }

        // Standard format: "<hash>  <filename>" or "<hash> *<filename>"
        let entries = checksum_file
            .lines()
            .filter_map(|l| {
                let split = l.split_whitespace().collect_vec();
                if split.len() == 2 {
                    Some((
                        split[0].to_string(),
                        split[1]
                            .rsplit_once('/')
                            .map(|(_, f)| f)
                            .unwrap_or(split[1])
                            .trim_matches('*')
                            .to_string(),
                    ))
                } else {
                    None
                }
            })
            .collect_vec();

        let checksum_str = if let Some((c, _)) = entries.iter().find(|(_, f)| f == filename) {
            c.clone()
        } else if entries.is_empty() {
            // No "<hash>  <filename>" entries were found at all, so the file is either a
            // single bare checksum (no filename column) or was already reduced to just the
            // checksum by the regexp format handling above. There's nothing to disambiguate
            // against, so use the content as-is.
            checksum_file
        } else {
            // The file lists checksums for other filenames, but not this one. Silently
            // falling back to some other entry's checksum would produce a wrong-but-valid-
            // looking checksum, so treat this as an error instead.
            bail!("no checksum entry found for {filename} in checksum file");
        };

        let checksum_str = checksum_str
            .split_whitespace()
            .next()
            .unwrap_or(&checksum_str);
        Ok(checksum_str.to_string())
    }

    async fn download(
        &self,
        ctx: &InstallContext,
        tv: &ToolVersion,
        url: &str,
        filename: &str,
        api_digest: Option<&str>,
    ) -> Result<()> {
        let tarball_path = tv.download_path().join(filename);
        if tarball_path.exists() {
            // Say so: a reporter that only sees the fetch vanish would show a
            // suspiciously instant install, and the download cache is why.
            ctx.pr.set_message(format!("cached {filename}"));
            return Ok(());
        }
        ctx.pr.set_message(format!("download {filename}"));
        // The lockfile's checksum, or else the digest the GitHub API gave for the
        // release asset, which verify() checks the same way.
        let pinned = tv
            .lock_platforms
            .get(&self.get_platform_key())
            .and_then(|platform| platform.pin_checksum().cloned())
            .or_else(|| api_digest.map(str::to_string));
        let headers = crate::http::host_auth_headers(&reqwest::Url::parse(url)?)?;
        HTTP.download_file_linked(
            url,
            &tarball_path,
            &headers,
            pinned.as_deref(),
            Some(ctx.pr.as_ref()),
        )
        .await?;
        Ok(())
    }

    async fn verify(
        &self,
        ctx: &InstallContext,
        tv: &mut ToolVersion,
        pkg: &AquaPackage,
        version: AquaVersion<'_>,
        filename: &str,
        locked_checksum: LockedChecksum,
    ) -> Result<()> {
        // Reuse checksum-backed provenance, SLSA included: the lockfile asserts it was
        // verified when it was written, so the signer is not needed to install from it.
        // Only a checksum that still has its URL asserts that; one without it, as an
        // untrusted lockfile keeps it, is compared below and every check still runs.
        // Still check that the recorded provenance type's setting is enabled —
        // disabling a verification setting with a provenance-bearing lockfile is a downgrade.
        //
        // When locked_verify_provenance is enabled (or paranoid mode is on), always
        // re-verify provenance at install time regardless of what the lockfile contains.
        // This closes the gap where lock-time detection records provenance from registry
        // metadata without cryptographic verification.
        let settings = Settings::get();
        let force_verify = settings.force_provenance_verify();
        let platform_key = self.get_platform_key();
        let recorded_provenance = tv
            .lock_platforms
            .get(&platform_key)
            .and_then(|p| p.provenance.clone());
        // A lockfile entry stands in for verification only when it records what the
        // registry requires: it may have been written after a wrong "no attestations".
        let required = self.registry_required_provenance(tv, pkg);
        let has_lockfile_integrity = tv
            .lock_platforms
            .get(&platform_key)
            .is_some_and(PlatformInfo::has_checksum_and_provenance)
            && required
                .as_ref()
                .is_none_or(|required| recorded_provenance.as_ref() == Some(required));
        let locked_provenance = required.or(recorded_provenance.clone());
        let lockfile_has_checksum = locked_checksum != LockedChecksum::Absent;
        let lockfile_vouches = locked_checksum == LockedChecksum::Vouched;
        if lockfile_vouches && has_lockfile_integrity && !force_verify {
            self.ensure_provenance_setting_enabled(tv, &platform_key)?;
        } else if !force_verify && locked_provenance.is_none() && lockfile_vouches {
            debug!(
                "skipping provenance detection for {} \
                 (lockfile has checksum but no provenance)",
                tv.style()
            );
        } else {
            // Verifying for real needs the expected signer; without one the locked SLSA
            // requirement would be dropped silently.
            Self::ensure_locked_slsa_signer(tv, recorded_provenance.as_ref(), pkg)?;
            self.verify_provenance(ctx, tv, pkg, version, filename, locked_checksum)
                .await?;
        }

        let tarball_path = tv.download_path().join(filename);
        if let Err(err) = self.verify_checksum(ctx, tv, &tarball_path) {
            let url = tv
                .lock_platforms
                .get(&platform_key)
                .and_then(|platform| platform.url.clone());
            return Err(match url {
                Some(url) => {
                    github::with_checksum_mismatch_note(
                        err,
                        &url,
                        &tarball_path,
                        lockfile_has_checksum,
                    )
                    .await
                }
                None => err,
            });
        }
        Ok(())
    }

    async fn verify_provenance(
        &self,
        ctx: &InstallContext,
        tv: &mut ToolVersion,
        pkg: &AquaPackage,
        version: AquaVersion<'_>,
        filename: &str,
        locked_checksum: LockedChecksum,
    ) -> Result<()> {
        let AquaVersion { v, release_tag } = version;
        // Check if the lockfile expects provenance for this platform, then clear it
        // so we can detect whether verification actually re-set it. The registry's
        // requirement, when there is one, takes precedence: a lockfile may have been
        // written without it.
        let platform_key = self.get_platform_key();
        let locked_provenance = tv
            .lock_platforms
            .get_mut(&platform_key)
            .and_then(|pi| pi.provenance.take());
        let expected = self
            .registry_required_provenance(tv, pkg)
            .or(locked_provenance);
        let expected_provenance = expected.as_ref();

        // When the lockfile specifies a provenance type, only run that specific mechanism.
        // This prevents false-positive downgrade errors when a tool supports multiple mechanisms
        // (e.g., both minisign and cosign) that would otherwise compete for the provenance slot.
        let skip_attestations = expected_provenance.is_some_and(|l| !l.is_github_attestations());
        let skip_slsa = expected_provenance.is_some_and(|l| !l.is_slsa());
        let skip_minisign = expected_provenance.is_some_and(|l| !l.is_minisign());
        let skip_cosign = expected_provenance.is_some_and(|l| !l.is_cosign());

        if !skip_attestations
            && let Some(status) = self
                .verify_github_artifact_attestations(ctx, tv, pkg, v, release_tag, filename)
                .await?
        {
            match status {
                GithubAttestationStatus::Verified => {
                    let pi = tv.lock_platforms.entry(platform_key.clone()).or_default();
                    if pi.provenance.is_none() {
                        pi.provenance = Some(ProvenanceType::GithubAttestations);
                    }
                }
                GithubAttestationStatus::Unavailable => {}
            }
        }
        if !skip_slsa {
            // Short-circuit: if a higher-priority mechanism already recorded provenance, skip SLSA
            let already_verified = tv
                .lock_platforms
                .get(&platform_key)
                .and_then(|pi| pi.provenance.as_ref())
                .is_some_and(|p| *p > ProvenanceType::Slsa { url: None });
            if !already_verified {
                self.verify_slsa(ctx, tv, pkg, v, release_tag, filename)
                    .await?;
            }
        }
        if !skip_minisign {
            // Short-circuit: if SLSA or GithubAttestations already recorded provenance, skip minisign.
            // Cosign runs later, so it cannot be set at this point.
            let already_verified = tv
                .lock_platforms
                .get(&platform_key)
                .and_then(|pi| pi.provenance.as_ref())
                .is_some_and(|p| p.is_slsa() || p.is_github_attestations());
            if !already_verified {
                self.verify_minisign(ctx, tv, pkg, v, filename).await?;
            }
        }

        let download_path = tv.download_path();
        let mut cosign_already_verified = tv
            .lock_platforms
            .get(&platform_key)
            .and_then(|pi| pi.provenance.as_ref())
            .is_some_and(|p| *p > ProvenanceType::Cosign);

        if !skip_cosign
            && Settings::get().aqua.cosign
            && !cosign_already_verified
            && let Some(cosign) = Self::binary_cosign_config(pkg)
        {
            let artifact_path = download_path.join(filename);
            self.cosign_artifact(ctx, cosign, pkg, v, tv, &artifact_path)
                .await?;
            cosign_already_verified = true;
        }

        if let Some(checksum) = &pkg.checksum
            && checksum.enabled()
        {
            let platform_key = self.get_platform_key();
            // A checksum the lockfile pins without vouching for it is held to the
            // publisher's below, not taken in its place.
            let needs_checksum = locked_checksum == LockedChecksum::Pinned
                || tv
                    .lock_platforms
                    .get(&platform_key)
                    .is_none_or(|pi| pi.checksum.is_none());

            let checksum_cosign = (!skip_cosign && Settings::get().aqua.cosign)
                .then(|| Self::checksum_cosign_config(pkg).map(|(_, cosign)| cosign))
                .flatten();
            let checksum_github_attestations = (!skip_attestations
                && Settings::get().github_attestations
                && Settings::get().aqua.github_attestations)
                .then(|| {
                    Self::checksum_github_attestations_config(pkg)
                        .map(|(_, attestations)| attestations)
                })
                .flatten();
            let checksum_minisign = (!skip_minisign && Settings::get().aqua.minisign)
                .then(|| Self::checksum_minisign_config(pkg).map(|(_, minisign)| minisign))
                .flatten();
            let needs_cosign = checksum_cosign.is_some();
            let needs_github_attestations = checksum_github_attestations.is_some();
            let needs_minisign = checksum_minisign.is_some();
            let needs_verified_checksum_binding = needs_checksum
                || needs_github_attestations
                || needs_minisign
                || (needs_cosign && !cosign_already_verified);
            // `(canonical_url, transport_url)`: name the file from the canonical URL but
            // download from the transport URL (which falls back to the API endpoint for
            // private repos).
            let checksum_url = if needs_verified_checksum_binding {
                Some(self.resolve_checksum_file_url(checksum, pkg, v).await?)
            } else {
                None
            };
            let checksum_path = checksum_url
                .as_ref()
                .map(|(url, _)| download_path.join(get_filename_from_url(url)))
                .unwrap_or_else(|| download_path.join(format!("{filename}.checksum")));
            // Re-download only if the checksum file doesn't exist yet. An existing file
            // from a prior attempt is trusted because the download directory is version-specific
            // and the final artifact is independently verified by verify_checksum at the end.
            if let Some((_, download_url)) = checksum_url.as_ref()
                && !checksum_path.exists()
            {
                HTTP.download_file(download_url, &checksum_path, Some(ctx.pr.as_ref()))
                    .await?;
            }
            let checksum_asset_name = checksum_path
                .file_name()
                .and_then(|f| f.to_str())
                .unwrap_or("checksum");

            if let Some(attestations) = checksum_github_attestations
                && checksum_path.exists()
                && !tv
                    .lock_platforms
                    .get(&platform_key)
                    .and_then(|pi| pi.provenance.as_ref())
                    .is_some_and(|p| p.is_github_attestations())
            {
                match self
                    .run_github_attestation_check(&checksum_path, pkg, attestations, release_tag)
                    .await?
                {
                    GithubAttestationStatus::Verified => {
                        self.record_provenance(tv, ProvenanceType::GithubAttestations);
                    }
                    GithubAttestationStatus::Unavailable => {}
                }
            }

            if let Some(minisign) = checksum_minisign
                && checksum_path.exists()
                && !tv
                    .lock_platforms
                    .get(&platform_key)
                    .and_then(|pi| pi.provenance.as_ref())
                    .is_some_and(|p| p.is_slsa() || p.is_github_attestations())
            {
                let checksum_filename = checksum_asset_name;
                self.run_minisign_check(MinisignCheck {
                    artifact_path: &checksum_path,
                    artifact_filename: checksum_filename,
                    pkg,
                    config: minisign,
                    checksum: Some(checksum),
                    version: v,
                    download_dir: &download_path,
                    progress: Some(ctx.pr.as_ref()),
                })
                .await?;
                self.record_provenance(tv, ProvenanceType::Minisign);
            }

            if let Some(cosign) = checksum_cosign
                && !cosign_already_verified
                && checksum_path.exists()
            {
                self.cosign_checksums(ctx, cosign, pkg, v, tv, &checksum_path)
                    .await?;
            }

            if needs_verified_checksum_binding && checksum_path.exists() {
                let checksum_content = file::read_to_string_bom(&checksum_path)?;
                let checksum_str =
                    self.parse_checksum_from_content(&checksum_content, checksum, filename)?;
                let checksum_val = format!("{}:{}", checksum.algorithm(), checksum_str);
                let platform_key = self.get_platform_key();
                let artifact_path = tv.download_path().join(filename);
                let platform_info = tv.lock_platforms.entry(platform_key).or_default();
                if let Some(existing_checksum) = &platform_info.checksum {
                    if same_checksum_algorithm(existing_checksum, &checksum_val) {
                        if existing_checksum != &checksum_val {
                            bail!(
                                "verified checksum file digest does not match existing checksum for {filename}"
                            );
                        }
                    } else if let Some((algorithm, expected)) = existing_checksum.split_once(':') {
                        // The signed file uses another algorithm, so replacing the
                        // pin would drop it unchecked.
                        crate::hash::ensure_checksum(&artifact_path, expected, None, algorithm)?;
                    }
                }
                platform_info.checksum = Some(checksum_val);
            }
        }
        if let Some(pi) = tv.lock_platforms.get_mut(&platform_key)
            && pi.provenance.is_some()
        {
            pi.github_attestations = None;
        }

        // If lockfile recorded verified provenance, verify that the type matches
        // (checked after all verification methods including cosign have had a chance to record)
        if let Some(expected) = expected_provenance {
            let platform_key = self.get_platform_key();
            let got = tv
                .lock_platforms
                .get(&platform_key)
                .and_then(|pi| pi.provenance.as_ref());
            if !got.is_some_and(|g| std::mem::discriminant(g) == std::mem::discriminant(expected)) {
                let got_str = got
                    .map(|g| g.to_string())
                    .unwrap_or_else(|| "no verification".to_string());
                return Err(eyre!(
                    "Lockfile or mise registry requires {expected} provenance for {tv} but {got_str} was used. \
                     This may indicate a downgrade attack. Enable the corresponding verification setting \
                     or update the lockfile."
                ));
            }
        }

        Ok(())
    }

    /// When skipping full provenance re-verification (lockfile has checksum+provenance),
    /// check that the setting for the recorded provenance type is still enabled.
    /// Disabling a verification setting while the lockfile expects it is a downgrade.
    pub(crate) fn ensure_provenance_setting_enabled(
        &self,
        tv: &ToolVersion,
        platform_key: &str,
    ) -> Result<()> {
        super::ensure_provenance_setting_enabled(tv, platform_key, |provenance| {
            let settings = Settings::get();
            Ok(match provenance {
                ProvenanceType::GithubAttestations => {
                    !settings.github_attestations || !settings.aqua.github_attestations
                }
                ProvenanceType::Slsa { .. } => !settings.slsa || !settings.aqua.slsa,
                ProvenanceType::Cosign => !settings.aqua.cosign,
                ProvenanceType::Minisign => !settings.aqua.minisign,
            })
        })
    }

    async fn verify_minisign(
        &self,
        ctx: &InstallContext,
        tv: &mut ToolVersion,
        pkg: &AquaPackage,
        v: &str,
        filename: &str,
    ) -> Result<()> {
        if !Settings::get().aqua.minisign {
            return Ok(());
        }
        if let Some(minisign) = &pkg.minisign {
            if minisign.enabled == Some(false) {
                debug!("minisign is disabled for {tv}");
                return Ok(());
            }
            ctx.pr.set_message("verify minisign".to_string());
            debug!("minisign: {:?}", minisign);
            let artifact_path = tv.download_path().join(filename);
            let download_path = tv.download_path();
            self.run_minisign_check(MinisignCheck {
                artifact_path: &artifact_path,
                artifact_filename: filename,
                pkg,
                config: minisign,
                checksum: None,
                version: v,
                download_dir: &download_path,
                progress: Some(ctx.pr.as_ref()),
            })
            .await?;

            // Record minisign provenance if no higher-priority verification already recorded
            let platform_key = self.get_platform_key();
            let pi = tv.lock_platforms.entry(platform_key).or_default();
            if pi.provenance.is_none() {
                pi.provenance = Some(ProvenanceType::Minisign);
            }
        }
        Ok(())
    }

    async fn verify_slsa(
        &self,
        ctx: &InstallContext,
        tv: &mut ToolVersion,
        pkg: &AquaPackage,
        v: &str,
        release_tag: Option<&str>,
        filename: &str,
    ) -> Result<()> {
        let settings = Settings::get();
        if !settings.slsa || !settings.aqua.slsa {
            return Ok(());
        }
        if let Some(slsa) = &pkg.slsa_provenance {
            if slsa.enabled == Some(false) {
                debug!("slsa is disabled for {tv}");
                return Ok(());
            }
            if !slsa.has_signer_identity() {
                debug!("skipping SLSA for {tv}: Aqua registry has no expected signer identity");
                return Ok(());
            }

            ctx.pr.set_message("verify slsa".to_string());
            let artifact_path = tv.download_path().join(filename);
            let provenance_url = self
                .run_slsa_check(
                    &artifact_path,
                    pkg,
                    v,
                    release_tag,
                    &tv.download_path(),
                    Some(ctx.pr.as_ref()),
                )
                .await?;

            ctx.pr.set_message("✓ SLSA provenance verified".to_string());
            // Record provenance in lockfile only if not already set by a
            // higher-priority verification (github-attestations runs first)
            let platform_key = self.get_platform_key();
            let pi = tv.lock_platforms.entry(platform_key).or_default();
            if pi.provenance.is_none() {
                pi.provenance = Some(ProvenanceType::Slsa {
                    url: Some(provenance_url),
                });
            }
        }
        Ok(())
    }

    async fn verify_github_artifact_attestations(
        &self,
        ctx: &InstallContext,
        tv: &ToolVersion,
        pkg: &AquaPackage,
        _v: &str,
        release_tag: Option<&str>,
        filename: &str,
    ) -> Result<Option<GithubAttestationStatus>> {
        // Check if attestations are enabled via global and aqua-specific settings
        let settings = Settings::get();
        if !settings.github_attestations || !settings.aqua.github_attestations {
            debug!("GitHub artifact attestations verification disabled");
            return Ok(None);
        }

        if let Some(github_attestations) = &pkg.github_artifact_attestations {
            if github_attestations.enabled == Some(false) {
                debug!("GitHub artifact attestations verification is disabled for {tv}");
                return Ok(None);
            }

            ctx.pr
                .set_message("verify GitHub artifact attestations".to_string());
            let artifact_path = tv.download_path().join(filename);
            match self
                .run_github_attestation_check(&artifact_path, pkg, github_attestations, release_tag)
                .await?
            {
                GithubAttestationStatus::Verified => {}
                GithubAttestationStatus::Unavailable => {
                    return Ok(Some(GithubAttestationStatus::Unavailable));
                }
            }

            ctx.pr
                .set_message("✓ GitHub artifact attestations verified".to_string());
            return Ok(Some(GithubAttestationStatus::Verified));
        }

        Ok(None)
    }

    async fn cosign_artifact(
        &self,
        ctx: &InstallContext,
        cosign: &AquaCosign,
        pkg: &AquaPackage,
        v: &str,
        tv: &mut ToolVersion,
        artifact_path: &Path,
    ) -> Result<()> {
        let download_path = tv.download_path();
        ctx.pr
            .set_message("verify artifact with cosign".to_string());
        self.run_cosign_check(
            artifact_path,
            cosign,
            pkg,
            v,
            &download_path,
            Some(ctx.pr.as_ref()),
        )
        .await?;

        ctx.pr.set_message("✓ Cosign verified".to_string());
        self.record_cosign_provenance(tv);
        Ok(())
    }

    async fn cosign_checksums(
        &self,
        ctx: &InstallContext,
        cosign: &AquaCosign,
        pkg: &AquaPackage,
        v: &str,
        tv: &mut ToolVersion,
        checksum_path: &Path,
    ) -> Result<()> {
        let download_path = tv.download_path();
        ctx.pr
            .set_message("verify checksums with cosign".to_string());
        self.run_cosign_check(
            checksum_path,
            cosign,
            pkg,
            v,
            &download_path,
            Some(ctx.pr.as_ref()),
        )
        .await?;

        ctx.pr.set_message("✓ Cosign verified".to_string());
        self.record_cosign_provenance(tv);
        Ok(())
    }

    fn record_cosign_provenance(&self, tv: &mut ToolVersion) {
        self.record_provenance(tv, ProvenanceType::Cosign);
    }

    fn record_provenance(&self, tv: &mut ToolVersion, provenance: ProvenanceType) {
        let platform_key = self.get_platform_key();
        let pi = tv.lock_platforms.entry(platform_key).or_default();
        if pi.provenance.as_ref().is_none_or(|p| *p < provenance) {
            pi.provenance = Some(provenance);
        }
    }

    fn effective_extraction_format(pkg: &AquaPackage, format: &str) -> Result<ExtractionFormat> {
        let extraction_format = ExtractionFormat::from_ext(format);
        if extraction_format.is_none() && !matches!(format, "" | "dmg" | "pkg") {
            bail!("unsupported aqua package format: {format}");
        }
        let extraction_format = extraction_format.unwrap_or(ExtractionFormat::Raw);
        if pkg.package_type() == AquaPackageType::GithubArchive
            && extraction_format == ExtractionFormat::Raw
        {
            // The aqua registry can omit format for GitHub-generated archive downloads.
            // Historically Raw reached untar/open_tar, which treated it as gzip-tar.
            Ok(ExtractionFormat::TarGz)
        } else {
            Ok(extraction_format)
        }
    }

    fn install(
        &self,
        pr: Option<&dyn SingleReport>,
        install: AquaInstall<'_>,
    ) -> Result<Vec<AquaFileLink>> {
        let AquaInstall {
            tv,
            pkg,
            version: v,
            tarball_path,
            filename,
            selected_libc_sibling,
        } = install;
        if let Some(pr) = pr {
            pr.set_message(format!("extract {filename}"));
        }
        let install_path = tv.install_path();
        file::remove_all(&install_path)?;
        let format = pkg.format(v, os().as_ref(), arch().as_ref())?;
        let mut bin_names: Vec<Cow<'_, str>> = pkg
            .files
            .iter()
            .filter_map(
                |file| match file.src(pkg, v, os().as_ref(), arch().as_ref()) {
                    Ok(Some(s)) => Some(Cow::Owned(s)),
                    Ok(None) => Some(Cow::Borrowed(file.name.as_str())),
                    Err(_) => None,
                },
            )
            .collect();
        if bin_names.is_empty() {
            let fallback_name = pkg
                .name
                .as_deref()
                .and_then(|n| n.split('/').next_back())
                .unwrap_or(&pkg.repo_name);
            bin_names = vec![Cow::Borrowed(fallback_name)];
        }
        let bin_paths: Vec<_> = bin_names
            .iter()
            .map(|name| join_registry_path(&install_path, name))
            .map_ok(|path| complete_windows_ext(path, pkg, os().as_ref(), v))
            .map_ok(|path| complete_raw_windows_exe(path, pkg, os().as_ref(), arch().as_ref(), v))
            .collect::<Result<_>>()?;
        let first_bin_path = bin_paths
            .first()
            .expect("at least one bin path should exist");
        let extract_opts = ExtractOptions {
            pr,
            ..Default::default()
        };
        let extraction_format = Self::effective_extraction_format(pkg, format)?;
        let mut make_executable = false;
        if let AquaPackageType::GithubArchive = pkg.package_type() {
            file::extract_archive(
                tarball_path,
                &install_path,
                extraction_format,
                &extract_opts,
            )?;
            #[cfg(unix)]
            if !crate::backend::static_helpers::unpacks_for_windows() {
                Self::rebase_embedded_guest_rootfs_links(&install_path, pkg)?;
            }
            file::ensure_symlinks_stay_within(&install_path)?;
            make_executable = true;
        } else if let AquaPackageType::GithubContent = pkg.package_type() {
            if let Some(parent) = first_bin_path.parent() {
                file::create_dir_all(parent)?;
            }
            file::copy(tarball_path, first_bin_path)?;
            make_executable = true;
        } else if matches!(format, "" | "raw") {
            if let Some(parent) = first_bin_path.parent() {
                file::create_dir_all(parent)?;
            }
            file::copy(tarball_path, first_bin_path)?;
            make_executable = true;
        } else if format == "dmg" {
            file::un_dmg(tarball_path, &install_path, extract_opts.pr)?;
        } else if format == "pkg" {
            file::un_pkg(tarball_path, &install_path)?;
        } else if extraction_format.is_compressed_file() {
            file::decompress_file(tarball_path, first_bin_path, extraction_format)?;
            make_executable = true;
        } else {
            file::extract_archive(
                tarball_path,
                &install_path,
                extraction_format,
                &extract_opts,
            )?;
            #[cfg(unix)]
            if !crate::backend::static_helpers::unpacks_for_windows() {
                Self::rebase_embedded_guest_rootfs_links(&install_path, pkg)?;
            }
            // The bins are chmodded and linked by name below, which would
            // follow a link the archive shipped out of the install directory.
            file::ensure_symlinks_stay_within(&install_path)?;
            make_executable = true;
        }

        if make_executable {
            let candidates: Vec<_> =
                Self::srcs_for_platform(pkg, v, &install_path, os().as_ref(), arch().as_ref())?
                    .into_iter()
                    .map(|link| link.src)
                    .collect();
            Self::make_bins_executable(&bin_paths, &candidates)?;
        }

        let raw_opts = tv.request.options().literal();
        let opts = AquaOptions::new(&raw_opts);
        let mut srcs =
            Self::srcs_for_platform(pkg, v, &install_path, os().as_ref(), arch().as_ref())?;
        // A disk image or package keeps the links it ships, and the renames, links,
        // permissions and launchers below would follow one out of the install.
        if matches!(format, "dmg" | "pkg") {
            ensure_layout_within(&install_path, &srcs)?;
        }
        if let Some(rename) = opts.rename_exe() {
            srcs = Self::rename_installed_links(srcs, rename, &install_path)?;
        }
        for link in &srcs {
            // The case-aware `exists`: a source Windows finds only by folding
            // case stops `mise lock` from recording a Windows digest without
            // the link.
            if link.src != link.dst && crate::backend::static_helpers::exists(&link.src) {
                Self::create_file_link(link)?;
            }
        }

        // A Windows install runs a jar through its association and writes no shell
        // launcher; nor does `mise lock` laying one out on a Unix host.
        #[cfg(unix)]
        if !crate::backend::static_helpers::unpacks_for_windows() {
            Self::wrap_jar_bins(&srcs, filename)?;
        }

        // Bionic provides no glibc or musl loader, so an asset that names no
        // libc can still be linked against one and die at exec. The interpreter
        // says which build it is, whatever the file is called.
        let host_os = crate::backend::static_helpers::unpack_target()
            .map(|target| target.os_name().to_string())
            .unwrap_or_else(|| Settings::get().os().to_string());
        if host_os == "android" {
            Self::ensure_binaries_run_on_android(&srcs)?;
        }

        if opts.symlink_bins() {
            // Made even when none of the declared bins exist, so that `list_bin_paths`
            // never takes this install for one made before `symlink_bins` was turned
            // on and exposes everything next to the declared bins.
            file::create_dir_all(tv.install_path().join(MISE_BINS_DIR))?;
        }
        if opts.symlink_bins() || selected_libc_sibling {
            self.create_symlink_bin_dir(tv, &srcs)?;
        }

        Ok(srcs)
    }

    /// Make a `.jar` package runnable, as aqua does by running it through
    /// `java -jar`. The jar keeps a `.jar` name next to a launcher script that
    /// takes the exposed binary name. Java itself comes from the user.
    #[cfg(unix)]
    fn wrap_jar_bins(srcs: &[AquaFileLink], download_filename: &str) -> Result<()> {
        use std::io::Read;
        use std::os::unix::fs::PermissionsExt;
        let download_is_jar = download_filename.to_ascii_lowercase().ends_with(".jar");
        // Several links can share one source (aliases); the first one moves the
        // file, so later ones reuse where it went.
        let mut moved: HashMap<&Path, PathBuf> = HashMap::new();
        for link in srcs {
            let jar = if let Some(jar) = moved.get(link.src.as_path()) {
                jar.clone()
            } else {
                let src_is_jar = link
                    .src
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("jar"));
                if !(src_is_jar || download_is_jar) {
                    continue;
                }
                if !fs::metadata(&link.src).is_ok_and(|meta| meta.is_file()) {
                    continue;
                }
                // A jar is a zip archive; anything else is already a program.
                let mut magic = [0u8; 4];
                if fs::File::open(&link.src)
                    .and_then(|mut f| f.read_exact(&mut magic))
                    .is_err()
                    || magic != *b"PK\x03\x04"
                {
                    continue;
                }
                let jar = if src_is_jar && link.src != link.dst {
                    link.src.clone()
                } else {
                    let mut jar = link.src.clone().into_os_string();
                    jar.push(".jar");
                    PathBuf::from(jar)
                };
                if jar != link.src {
                    // Moves the file the dst symlink points at, so remove dst first.
                    if link.dst != link.src && link.dst.is_symlink() {
                        fs::remove_file(&link.dst)?;
                    }
                    fs::rename(&link.src, &jar)?;
                }
                // The launcher is the command; the jar must not be shimmed too.
                fs::set_permissions(&jar, fs::Permissions::from_mode(0o644))?;
                moved.insert(link.src.as_path(), jar.clone());
                jar
            };
            // The launcher always takes the exposed name (`link.dst`), the path
            // `.mise-bins` and the registry's `files` refer to.
            let launcher = &link.dst;
            if launcher.is_symlink() || launcher.exists() {
                fs::remove_file(launcher)?;
            }
            // Relative, so a digest of a scratch unpack matches the install it
            // stands for. The launcher and the jar are both inside the install.
            // Both are taken through their real directories, as the launcher's
            // `pwd -P` sees them: a link such as `bin -> x/y/bin` moves it.
            let real_dir = |path: &Path| -> Result<PathBuf> {
                let parent = path.parent().unwrap_or(path);
                Ok(fs::canonicalize(parent)?)
            };
            let launcher_dir = real_dir(launcher)?;
            let jar_real = real_dir(&jar)?.join(jar.file_name().unwrap_or_default());
            let jar_arg = relative_path(&launcher_dir, &jar_real)
                .ok_or_else(|| eyre!("jar launcher is not inside the install"))?
                .to_string_lossy()
                .into_owned();
            // `java` resolves a relative jar from the caller's directory, so the
            // launcher finds its own directory first, following the links the
            // `.mise-bins` entries are. The working directory stays the caller's.
            let script = format!(
                "#!/bin/sh\nself=$0\ncase $self in /*) ;; *) self=./$self ;; esac\nwhile [ -L \"$self\" ]; do\n  target=$(readlink \"$self\") || target=\n  if [ -z \"$target\" ]; then\n    echo \"mise: cannot resolve $self (readlink failed)\" >&2\n    exit 1\n  fi\n  case $target in\n    /*) self=$target ;;\n    *) self=${{self%/*}}/$target ;;\n  esac\ndone\nhere=$(cd -P \"${{self%/*}}/\" && pwd -P)\nexec java -jar \"$here\"/'{}' \"$@\"\n",
                jar_arg.replace('\'', "'\\''")
            );
            file::write(launcher, script)?;
            file::make_executable(launcher)?;
        }
        Ok(())
    }

    /// Reject an installed binary whose dynamic loader Android does not have.
    ///
    /// Reading the interpreter, rather than trusting the asset name, also covers
    /// an unqualified `...-linux` asset that is really linked against glibc: the
    /// name cannot tell a static build from a dynamically linked one.
    fn ensure_binaries_run_on_android(srcs: &[AquaFileLink]) -> Result<()> {
        for src in srcs.iter().map(|link| &link.src) {
            let Some(interpreter) = elf_interpreter(src) else {
                continue;
            };
            if !is_android_interpreter(&interpreter) {
                bail!(
                    "{} needs the dynamic loader {interpreter}, which Android does not provide; the release has no static build for this platform",
                    src.display()
                );
            }
        }
        Ok(())
    }

    /// Marks each expected binary executable, falling back to an alternate layout (such as a
    /// macOS universal archive) when the expected path is absent.
    fn make_bins_executable(bin_paths: &[PathBuf], candidates: &[PathBuf]) -> Result<()> {
        for bin_path in bin_paths {
            // bin_path should exist, but doesn't when the registry is outdated
            if bin_path.exists() {
                file::make_executable(bin_path)?;
            } else if let Some(alt) = candidates
                .iter()
                .find(|c| c.exists() && c.file_name() == bin_path.file_name())
            {
                file::make_executable(alt)?;
            } else {
                warn!("bin path does not exist: {}", bin_path.display());
            }
        }
        Ok(())
    }

    /// Rebase the guest-rootfs links shipped by SmolVM-style sidecars before
    /// applying the archive containment check. The marker is the guest agent
    /// binary, which is mounted with this directory as the guest's `/`.
    #[cfg(unix)]
    fn rebase_embedded_guest_rootfs_links(install_path: &Path, pkg: &AquaPackage) -> Result<()> {
        if pkg.repo_owner != "smol-machines" || pkg.repo_name != "smolvm" {
            return Ok(());
        }
        for entry in fs::read_dir(install_path)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let rootfs = entry.path().join("agent-rootfs");
            if Self::is_smolvm_agent_rootfs(&rootfs) {
                file::rebase_guest_rootfs_absolute_symlinks(&rootfs)?;
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    fn is_smolvm_agent_rootfs(rootfs: &Path) -> bool {
        let mut path = rootfs.to_path_buf();
        for component in ["usr", "local", "bin"] {
            if !fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_dir()) {
                return false;
            }
            path.push(component);
        }
        if !fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_dir()) {
            return false;
        }
        fs::symlink_metadata(path.join("smolvm-agent"))
            .is_ok_and(|metadata| metadata.file_type().is_file())
    }

    /// Creates a `.mise-bins` directory with symlinks only to the binaries defined in the aqua registry.
    /// This prevents bundled dependencies (like Python in aws-cli) from being exposed on PATH.
    fn create_symlink_bin_dir(&self, tv: &ToolVersion, srcs: &[AquaFileLink]) -> Result<()> {
        let symlink_dir = tv.install_path().join(MISE_BINS_DIR);
        Self::create_symlink_bin_dir_at(&symlink_dir, srcs)
    }

    fn create_symlink_bin_dir_at(symlink_dir: &Path, srcs: &[AquaFileLink]) -> Result<()> {
        let srcs = srcs.iter().filter(|link| link.dst.exists()).collect_vec();
        if srcs.is_empty() {
            return Ok(());
        }
        file::create_dir_all(symlink_dir)?;

        for link in srcs {
            if let Some(bin_name) = link.dst.file_name() {
                let symlink_path = symlink_dir.join(bin_name);
                if !symlink_path.exists() {
                    super::mise_bins::link(&link.dst, &symlink_path)?;
                }
            }
        }
        Ok(())
    }

    /// Candidate bin-path *directories* for a package, relative to `install_path`.
    ///
    /// Pure with respect to install state: depends only on the package
    /// definition and the target platform, NEVER on whether the paths currently
    /// exist on disk. Callers (and the shim layer) filter existence live.
    /// Keeping `.exists()` out of this function is what makes the result safe to
    /// cache across processes — caching an existence-filtered value computed
    /// mid-install is what dropped shims in #6468.
    fn candidate_bin_paths_for_platform(
        pkg: &AquaPackage,
        version: &str,
        install_path: &Path,
        os: &str,
        arch: &str,
    ) -> Result<Vec<PathBuf>> {
        let srcs = Self::srcs_for_platform(pkg, version, install_path, os, arch)?;
        let paths: Vec<PathBuf> = if srcs.is_empty() {
            vec![install_path.to_path_buf()]
        } else {
            srcs.iter()
                .map(|link| link.dst.parent().unwrap().to_path_buf())
                .collect()
        };
        Ok(paths
            .into_iter()
            .unique()
            .filter_map(|p| p.strip_prefix(install_path).ok().map(|p| p.to_path_buf()))
            .collect())
    }

    fn has_legacy_root_bin(ba: &BackendArg, install_path: &Path) -> bool {
        [&ba.short, &ba.tool_name]
            .into_iter()
            .filter_map(|name| name.rsplit([':', '/']).next())
            .unique()
            .map(|name| install_path.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)))
            .any(|path| path.is_file() && file::is_executable(&path))
    }

    fn is_registry_unavailable(err: &eyre::Report) -> bool {
        matches!(
            err.downcast_ref::<AquaRegistryError>(),
            Some(AquaRegistryError::RegistryNotAvailable(_))
        )
    }

    fn srcs_for_platform(
        pkg: &AquaPackage,
        version: &str,
        install_path: &Path,
        os: &str,
        arch: &str,
    ) -> Result<Vec<AquaFileLink>> {
        if pkg.files.is_empty() {
            let fallback_name = pkg
                .name
                .as_deref()
                .and_then(|n| n.split('/').next_back())
                .unwrap_or(&pkg.repo_name);

            let mut path = join_registry_path(install_path, fallback_name)?;
            path = complete_windows_ext(path, pkg, os, version);
            path = complete_raw_windows_exe(path, pkg, os, arch, version);

            return Ok(vec![AquaFileLink {
                src: path.clone(),
                dst: path,
                hard: false,
                explicit_link: false,
            }]);
        }

        let versions = version_candidates(version, pkg.version_prefix.as_deref());
        let files: Vec<AquaFileLink> = pkg
            .files
            .iter()
            .map(|f| {
                let srcs = versions
                    .iter()
                    .map(|version| {
                        Self::file_link_for_version(
                            f,
                            pkg,
                            version.as_ref(),
                            install_path,
                            os,
                            arch,
                        )
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok(srcs.into_iter().flatten())
            })
            .flatten_ok()
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .unique_by(|link| (link.src.to_path_buf(), link.dst.to_path_buf()))
            .collect();
        Ok(files)
    }

    fn file_link_for_version(
        f: &aqua_registry::AquaFile,
        pkg: &AquaPackage,
        version: &str,
        install_path: &Path,
        os: &str,
        arch: &str,
    ) -> Result<Vec<AquaFileLink>> {
        let explicit_link = f.link.is_some();
        // Like aqua, a file without `src` is found at its `name`.
        let link = f.link(pkg, version, os, arch)?;
        f.src_candidates(pkg, version, os, arch)?
            .into_iter()
            .map(|src| {
                let src = src.unwrap_or_else(|| f.name.clone());
                let mut src = join_registry_path(install_path, &src)?;
                let mut dst = join_registry_path(
                    src.parent().wrap_err_with(|| {
                        format!("file source has no parent: {}", src.display())
                    })?,
                    link.as_deref().unwrap_or(f.name.as_str()),
                )?;
                src = complete_windows_ext(src, pkg, os, version);
                src = complete_raw_windows_exe(src, pkg, os, arch, version);
                dst = complete_windows_dst_ext(&src, dst, pkg, os, version);
                dst = complete_raw_windows_exe(dst, pkg, os, arch, version);

                Ok(AquaFileLink {
                    src,
                    dst,
                    hard: f.hard,
                    explicit_link,
                })
            })
            .collect()
    }

    /// The links with `rename_exe` applied: each executable it names keeps its source and is
    /// exposed under the new name, in the same directory.
    ///
    /// A string renames the package's executable, so the package must expose exactly one. A
    /// table maps an executable name, or a glob such as `kubectl-*`, to its new name; on
    /// Windows a name matches with or without its `.exe`, which the new name keeps.
    fn renamed_links(links: Vec<AquaFileLink>, value: &toml::Value) -> Result<Vec<AquaFileLink>> {
        let exposed_name = |link: &AquaFileLink| {
            link.dst
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        };
        let names: Vec<String> = links.iter().filter_map(exposed_name).unique().collect();
        let mut renames: BTreeMap<String, String> = BTreeMap::new();
        match value {
            toml::Value::String(new_name) => {
                ensure_plain_bin_name("rename_exe", new_name)?;
                match names.as_slice() {
                    [] => {}
                    [only] => {
                        renames.insert(only.clone(), rename_binary_name(only, new_name));
                    }
                    // The package already has the wanted name, so renaming another
                    // executable to it would collide.
                    // Only Windows runs `tool.exe` as `tool`; elsewhere they are two
                    // commands. Case is ignored everywhere, as in the collision check
                    // below, which would reject a table renaming to another case.
                    _ if names.iter().any(|name| {
                        let name = name.to_lowercase();
                        let new_name = new_name.to_lowercase();
                        name == new_name
                            || (crate::backend::static_helpers::unpacks_for_windows()
                                && without_windows_exe_suffix(&name) == new_name)
                    }) =>
                    {
                        bail!(
                            "rename_exe = \"{new_name}\" is not needed: this package already has an executable of that name (it has {})\nhint: remove rename_exe",
                            names.join(", "),
                        )
                    }
                    _ => bail!(
                        "rename_exe = \"{new_name}\" needs a package with one executable, but this one has {}\nhint: name the executable to rename: rename_exe = {{ \"{}\" = \"{new_name}\" }}",
                        names.join(", "),
                        without_windows_exe_suffix(&names[0]),
                    ),
                }
            }
            toml::Value::Table(entries) => {
                // Validate every entry before renaming anything.
                let mut targets = Vec::with_capacity(entries.len());
                for (pattern, target) in entries {
                    let Some(target) = target.as_str() else {
                        bail!(
                            "rename_exe: the new name for `{pattern}` must be a string, not {}",
                            toml_value_kind(target)
                        );
                    };
                    ensure_plain_bin_name("rename_exe", target)?;
                    let glob = glob::Pattern::new(pattern)
                        .map_err(|e| eyre!("invalid rename_exe pattern `{pattern}`: {e}"))?;
                    targets.push((pattern, glob, target));
                }
                for (pattern, glob, target) in targets {
                    let matched = names
                        .iter()
                        .filter(|name| {
                            let stem = without_windows_exe_suffix(name);
                            name.as_str() == pattern
                                || stem == pattern
                                || glob.matches(name)
                                || glob.matches(stem)
                        })
                        .collect_vec();
                    if matched.is_empty() {
                        // Which executables a recipe lists can differ between platforms and
                        // versions, so one config can name an executable this install lacks.
                        warn!(
                            "rename_exe: no executable matches `{pattern}`; this package has {}",
                            names.join(", ")
                        );
                    }
                    for name in matched {
                        let new_name = rename_binary_name(name, target);
                        if let Some(previous) = renames.insert(name.clone(), new_name.clone())
                            && previous != new_name
                        {
                            bail!(
                                "rename_exe renames `{name}` twice, to `{previous}` and to `{new_name}`"
                            );
                        }
                    }
                }
            }
            other => bail!(
                "rename_exe must be a string or a table, not {}",
                toml_value_kind(other)
            ),
        }

        let renamed: Vec<AquaFileLink> = links
            .iter()
            .cloned()
            .map(|mut link| {
                if let Some(new_name) = exposed_name(&link).and_then(|name| renames.get(&name)) {
                    link.dst = link.dst.with_file_name(new_name);
                }
                link
            })
            .collect();

        // Names are compared ignoring case, as Windows and macOS filesystems do, so a
        // rename that is safe on one platform is not an overwrite on another.
        let fold = |path: &Path| path.to_string_lossy().to_lowercase();

        // Two executables must not end up with one command name, or the second link would
        // replace the first, or `.mise-bins` would expose only one of them. Names in
        // different directories count too. Links that already shared a name are one command:
        // a recipe entry can list several candidate paths for its file (a per-architecture
        // and a universal macOS build), and `rename_exe` renames them alike.
        let file_name = |path: &Path| {
            path.file_name()
                .map(|name| name.to_string_lossy().to_lowercase())
                .unwrap_or_default()
        };
        let mut final_names: HashMap<String, &AquaFileLink> = HashMap::new();
        for (before, after) in links.iter().zip(&renamed) {
            if let Some(other) = final_names.insert(file_name(&after.dst), before)
                && file_name(&other.dst) != file_name(&before.dst)
            {
                bail!(
                    "rename_exe gives `{}` and `{}` the same name, `{}`",
                    other.dst.file_name().unwrap_or_default().to_string_lossy(),
                    before.dst.file_name().unwrap_or_default().to_string_lossy(),
                    after.dst.file_name().unwrap_or_default().to_string_lossy(),
                );
            }
        }

        // A new name must not land on a file another executable still runs from. A file
        // that is itself moved to a new name is out of the way first, so names can swap.
        let staying: HashSet<String> = links
            .iter()
            .zip(&renamed)
            .filter(|(before, after)| !Self::moves_in_place(before, after, &links))
            .map(|(before, _)| fold(&before.src))
            .collect();
        for (before, after) in links.iter().zip(&renamed) {
            let target = fold(&after.dst);
            if before.dst != after.dst && target != fold(&before.src) && staying.contains(&target) {
                bail!(
                    "rename_exe cannot rename `{}` to `{}`: the package has a file of that name that another executable runs from",
                    before.dst.file_name().unwrap_or_default().to_string_lossy(),
                    after.dst.file_name().unwrap_or_default().to_string_lossy(),
                );
            }
        }

        Ok(renamed)
    }

    /// Whether `rename_exe` moves this executable's file rather than linking it: the file
    /// sits at its own name and no other link uses it.
    fn moves_in_place(before: &AquaFileLink, after: &AquaFileLink, links: &[AquaFileLink]) -> bool {
        before.src == before.dst
            && before.dst != after.dst
            && links.iter().filter(|l| l.src == before.src).count() == 1
    }

    /// Applies `rename_exe` to an extracted install. An executable linked from another file
    /// only gets a link with the new name. One that sits at its own name is moved, so the
    /// old name goes away, unless something else still uses that file: another link, a
    /// symlink in the archive, or a `.jar` launcher, which needs the `.jar` name. Then the
    /// file stays and the new name links to it.
    fn rename_installed_links(
        links: Vec<AquaFileLink>,
        value: &toml::Value,
        install_path: &Path,
    ) -> Result<Vec<AquaFileLink>> {
        let original = links.clone();
        let mut renamed = Self::renamed_links(links, value)?;
        let referenced = Self::symlinked_files(install_path, &original, &renamed)?;
        let moves: Vec<bool> = original
            .iter()
            .zip(&renamed)
            .map(|(before, after)| {
                Self::moves_in_place(before, after, &original)
                    && !before
                        .src
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("jar"))
                    && fs::symlink_metadata(&before.src).is_ok_and(|meta| {
                        meta.file_type().is_file() || meta.file_type().is_symlink()
                    })
                    && !referenced.contains(&before.src)
            })
            .collect();

        // Nothing may be replaced: a new name must be free once the files that move are out
        // of the way. It may be the executable's own source, which then becomes the
        // executable. The filesystem decides whether two names differing in case are one.
        let moving: Vec<&Path> = original
            .iter()
            .zip(&moves)
            .filter(|(_, moves)| **moves)
            .map(|(before, _)| before.src.as_path())
            .collect();
        for (before, after) in original.iter().zip(&renamed) {
            if before.dst == after.dst
                || after.dst == before.src
                || fs::symlink_metadata(&after.dst).is_err()
                || moving.iter().any(|src| same_dir_entry(src, &after.dst))
                || same_dir_entry(&before.src, &after.dst)
            {
                continue;
            }
            bail!(
                "rename_exe cannot rename `{}` to `{}`: the package already has a file of that name",
                before.dst.file_name().unwrap_or_default().to_string_lossy(),
                after.dst.file_name().unwrap_or_default().to_string_lossy(),
            );
        }

        // Every file moves into a new staging directory first, so one rename never
        // overwrites a file another rename has yet to move, as when two executables swap
        // names. The directory did not exist before, so nothing in the package and no new
        // name can be inside it.
        if !moves.contains(&true) {
            return Ok(renamed);
        }
        let staging = tempfile::Builder::new()
            .prefix(".mise-rename-exe-")
            .tempdir_in(install_path)
            .wrap_err("failed to create a staging directory for rename_exe")?;
        let mut staged = vec![];
        for (i, ((before, after), moves)) in original
            .iter()
            .zip(renamed.iter_mut())
            .zip(&moves)
            .enumerate()
        {
            if !*moves {
                continue;
            }
            let temp = staging.path().join(i.to_string());
            fs::rename(&before.src, &temp).wrap_err_with(|| {
                format!(
                    "failed to rename {} to {}",
                    before.src.display(),
                    temp.display()
                )
            })?;
            after.src = after.dst.clone();
            staged.push((temp, after.dst.clone()));
        }
        for (temp, dst) in staged {
            fs::rename(&temp, &dst).wrap_err_with(|| {
                format!("failed to rename {} to {}", temp.display(), dst.display())
            })?;
        }
        staging
            .close()
            .wrap_err("failed to remove the rename_exe staging directory")?;
        Ok(renamed)
    }

    /// The sources of renamed executables that a symlink elsewhere in the install goes
    /// through, directly or by way of other symlinks. Moving one would leave that symlink
    /// dangling. Two symlinks that only point at the same file do not depend on each other.
    fn symlinked_files(
        install_path: &Path,
        original: &[AquaFileLink],
        renamed: &[AquaFileLink],
    ) -> Result<HashSet<PathBuf>> {
        let candidates: Vec<&PathBuf> = original
            .iter()
            .zip(renamed)
            .filter(|(before, after)| Self::moves_in_place(before, after, original))
            .map(|(before, _)| &before.src)
            .collect();
        let mut referenced = HashSet::new();
        if candidates.is_empty() {
            return Ok(referenced);
        }
        for entry in walkdir::WalkDir::new(install_path) {
            let entry = entry?;
            if !entry.path_is_symlink() {
                continue;
            }
            let hops = symlink_hops(entry.path());
            for src in &candidates {
                if !same_dir_entry(entry.path(), src)
                    && hops.iter().any(|hop| same_dir_entry(hop, src))
                {
                    referenced.insert((*src).clone());
                }
            }
        }
        Ok(referenced)
    }

    fn create_file_link(link: &AquaFileLink) -> Result<()> {
        if let Some(parent) = link.dst.parent() {
            file::create_dir_all(parent)?;
        }

        // On case-insensitive filesystems src and dst can be different
        // strings but the same on-disk file; without this guard the branches
        // below would overwrite src with a self-referential link.
        if link.dst.exists() && same_disk_entry(&link.src, &link.dst) {
            return Ok(());
        }

        // A Windows install copies or hard links; so does `mise lock` laying
        // one out on another host.
        let for_windows = crate::backend::static_helpers::unpacks_for_windows();
        if link.hard || (for_windows && link.explicit_link) {
            if link.dst.is_dir() {
                return Err(eyre!(
                    "destination is a directory, cannot create hard link: {}",
                    link.dst.display()
                ));
            }
            if link.dst.is_file() || link.dst.is_symlink() {
                fs::remove_file(&link.dst)?;
            }
            // A copy keeps the name a tool dispatches on, so it stands in
            // where the filesystem refuses hard links, as on Android.
            file::hard_link_or_copy(&link.src, &link.dst).wrap_err_with(|| {
                format!(
                    "failed to hard link or copy {} {}",
                    link.src.display(),
                    link.dst.display()
                )
            })?;
            return Ok(());
        }

        if for_windows {
            file::copy(&link.src, &link.dst)?;
        } else {
            let target = link
                .dst
                .parent()
                .and_then(|parent| relative_path(parent, &link.src))
                .unwrap_or_else(|| link.src.clone());
            file::make_symlink(&target, &link.dst)?;
        }
        Ok(())
    }
}

/// Joins a path a registry entry names (`files[].src`, `name`, `link`, or the
/// package name when there are no files) onto a directory of the install. A
/// downloaded registry is remote data, so an absolute path or `..` must not
/// place the download, its chmod or its link outside the install directory.
fn join_registry_path(dir: &Path, path: &str) -> Result<PathBuf> {
    // The standard registry has `src: ./cmd/topicctl`.
    let rel = path.strip_prefix("./").unwrap_or(path);
    ensure_safe_relative_bin_path("aqua registry file", rel)?;
    Ok(dir.join(path))
}

/// Each path a chain of symlinks starting at `link` passes through, in order, ending at the
/// first entry that is not a symlink. Each hop is resolved from the directory of the
/// symlink that names it, as the filesystem does.
fn symlink_hops(link: &Path) -> Vec<PathBuf> {
    let mut hops = vec![];
    let mut current = link.to_path_buf();
    // The kernel gives up on a longer chain (ELOOP), and so does this.
    for _ in 0..40 {
        let (Ok(target), Some(dir)) = (fs::read_link(&current), current.parent()) else {
            break;
        };
        let next = dir.join(target);
        hops.push(next.clone());
        if !fs::symlink_metadata(&next).is_ok_and(|meta| meta.file_type().is_symlink()) {
            break;
        }
        current = next;
    }
    hops
}

/// Whether two paths name one directory entry, without following a symlink: `tool` and
/// `TOOL` on a case-insensitive filesystem are one entry, but a symlink and the file it
/// points at are two, and so are two hard links to one file.
fn same_dir_entry(a: &Path, b: &Path) -> bool {
    // Different files are never one entry; checking that first skips listing directories.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (fs::symlink_metadata(a), fs::symlink_metadata(b)) {
            (Ok(am), Ok(bm)) if am.dev() == bm.dev() && am.ino() == bm.ino() => {}
            _ => return false,
        }
    }
    matches!((dir_entry(a), dir_entry(b)), (Some(a), Some(b)) if a == b)
}

/// The directory entry `path` names, as its canonical directory and the entry's exact name,
/// without following a symlink. An entry with exactly that name wins. When there is none,
/// yet the filesystem found the path, it took another spelling of the name, and
/// [`other_spelling`] picks the entry.
fn dir_entry(path: &Path) -> Option<(PathBuf, std::ffi::OsString)> {
    let id = file_id(path)?;
    let parent = fs::canonicalize(path.parent()?).ok()?;
    let name = path.file_name()?;
    let names: Vec<std::ffi::OsString> = fs::read_dir(&parent)
        .ok()?
        .filter_map(|entry| entry.ok().map(|entry| entry.file_name()))
        .collect();
    if let Some(exact) = names.iter().find(|n| n.as_os_str() == name) {
        return Some((parent, exact.clone()));
    }
    let entries: Vec<_> = names
        .into_iter()
        .map(|n| {
            let entry_id = file_id(&parent.join(&n)).flatten();
            (n, entry_id)
        })
        .collect();
    let actual = other_spelling(name, &entries, id)?.clone();
    Some((parent, actual))
}

/// The device and inode of the entry `path` names, without following a symlink: `None` if
/// there is no entry, `Some(None)` where the platform does not report them (Windows).
fn file_id(path: &Path) -> Option<Option<(u64, u64)>> {
    let meta = fs::symlink_metadata(path).ok();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.map(|meta| Some((meta.dev(), meta.ino())))
    }
    #[cfg(not(unix))]
    {
        meta.map(|_| None)
    }
}

/// Which of a directory's `entries` the filesystem reached for `name` when no entry has
/// exactly that name: one whose name differs in case, or (on APFS) in Unicode
/// normalization. Where the platform reports inodes, the entry is the one with the inode
/// the path reached. Two hard links to one file in one directory share an inode, so a
/// name that matches ignoring case decides between them, and without one the entry is
/// unknown. Without inodes (Windows) the entry is the one whose name matches ignoring case.
fn other_spelling<'a>(
    name: &std::ffi::OsStr,
    entries: &'a [(std::ffi::OsString, Option<(u64, u64)>)],
    id: Option<(u64, u64)>,
) -> Option<&'a std::ffi::OsString> {
    let folded = name.to_string_lossy().to_lowercase();
    let same_case = |n: &&std::ffi::OsString| n.to_string_lossy().to_lowercase() == folded;
    let Some(id) = id else {
        return entries.iter().map(|(n, _)| n).find(same_case);
    };
    let same_file: Vec<&std::ffi::OsString> = entries
        .iter()
        .filter(|(_, entry_id)| *entry_id == Some(id))
        .map(|(n, _)| n)
        .collect();
    match same_file.as_slice() {
        [only] => Some(only),
        _ => same_file.into_iter().find(|n| same_case(n)),
    }
}

fn same_disk_entry(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (fs::metadata(a), fs::metadata(b)) {
            (Ok(am), Ok(bm)) => am.dev() == bm.dev() && am.ino() == bm.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        match (fs::canonicalize(a), fs::canonicalize(b)) {
            (Ok(ac), Ok(bc)) => ac == bc,
            _ => false,
        }
    }
}

fn same_checksum_algorithm(a: &str, b: &str) -> bool {
    match (a.split_once(':'), b.split_once(':')) {
        (Some((a_algo, _)), Some((b_algo, _))) => a_algo.eq_ignore_ascii_case(b_algo),
        _ => true,
    }
}

fn relative_path(from: &Path, to: &Path) -> Option<PathBuf> {
    let from_components = from.components().collect_vec();
    let to_components = to.components().collect_vec();
    let common_len = from_components
        .iter()
        .zip(&to_components)
        .take_while(|(from, to)| from == to)
        .count();

    let mut result = PathBuf::new();
    for component in &from_components[common_len..] {
        match component {
            std::path::Component::Normal(_) => result.push(".."),
            std::path::Component::CurDir => {}
            _ => return None,
        }
    }
    for component in &to_components[common_len..] {
        match component {
            std::path::Component::Normal(_) | std::path::Component::CurDir => {
                result.push(component.as_os_str())
            }
            _ => return None,
        }
    }
    if result.as_os_str().is_empty() {
        Some(PathBuf::from("."))
    } else {
        Some(result)
    }
}

fn unescape_regex_literal(pattern: &str) -> Cow<'_, str> {
    // Fast path: If there are no backslashes, we return the original slice.
    // .contains() is highly optimized and avoids any heap allocation.
    if !pattern.contains('\\') {
        return Cow::Borrowed(pattern);
    }

    // Slow path: We have escapes to process, so we must allocate a new String.
    // Capacity is set to pattern.len() to ensure exactly one allocation.
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars();

    while let Some(c) = chars.next() {
        if c == '\\' {
            // If there's a character after the backslash, push it (unescaping).
            if let Some(next) = chars.next() {
                out.push(next);
            } else {
                // Handle trailing backslash: push the backslash itself.
                out.push(c);
            }
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

fn rebase_github_signer_workflow(workflow: &str, old_repo: &str, canonical_repo: &str) -> String {
    workflow
        .strip_prefix(old_repo)
        .filter(|suffix| suffix.starts_with('/'))
        .map_or_else(
            || workflow.to_string(),
            |suffix| format!("{canonical_repo}{suffix}"),
        )
}

/// A failed verification may become valid after resolving a repository transfer.
/// Only a verified attestation can skip the canonical-repository lookup.
fn attestation_needs_transfer_retry(
    result: &std::result::Result<bool, crate::github::sigstore::AttestationError>,
) -> bool {
    !matches!(result, Ok(true))
}

/// An executable's name without the Windows extension that makes it runnable, so
/// `rename_exe` can name `krew.exe` as `krew`.
fn without_windows_exe_suffix(name: &str) -> &str {
    [".exe", ".cmd", ".bat"]
        .into_iter()
        .find_map(|ext| {
            let split = name.len().checked_sub(ext.len())?;
            (name.is_char_boundary(split) && name[split..].eq_ignore_ascii_case(ext))
                .then(|| &name[..split])
        })
        .unwrap_or(name)
}

fn toml_value_to_string(value: &toml::Value) -> Option<String> {
    match value {
        toml::Value::String(s) => Some(s.clone()),
        _ => None,
    }
}

fn toml_string_var(key: &str, value: &toml::Value) -> Result<String> {
    match value {
        toml::Value::String(s) => Ok(s.clone()),
        value => bail!(
            "aqua var `{}` must be a string, got {}",
            key,
            toml_value_kind(value)
        ),
    }
}

fn toml_value_kind(value: &toml::Value) -> &'static str {
    match value {
        toml::Value::String(_) => "string",
        toml::Value::Integer(_) | toml::Value::Float(_) => "number",
        toml::Value::Boolean(_) => "boolean",
        toml::Value::Array(_) => "array",
        toml::Value::Table(_) => "object",
        toml::Value::Datetime(_) => "datetime",
    }
}

fn cosign_opt_value<'a>(opts: &'a [String], flag: &str) -> Option<&'a str> {
    opts.windows(2)
        .find(|pair| pair[0] == flag)
        .map(|pair| pair[1].as_str())
}

/// `url`, the archive mise.lock names for `pkg` at `v`, with the login of the
/// package's own `url` put back when that is a URL on the same server (scheme,
/// host and port). mise.lock records it without the login ([`lock_url`]), and
/// an `http` package from a registry that needs one is downloaded from it.
fn locked_download_url(pkg: &AquaPackage, v: &str, url: String) -> String {
    if pkg.package_type() != AquaPackageType::Http {
        return url;
    }
    let Ok(template) = pkg.url(v, os().as_ref(), arch().as_ref()) else {
        return url;
    };
    match (Url::parse(&url), Url::parse(&template)) {
        (Ok(locked), Ok(base)) if !base.username().is_empty() || base.password().is_some() => {
            with_login_of(locked, &base).to_string()
        }
        _ => url,
    }
}

async fn select_github_download_url(
    private: bool,
    browser_url: &str,
    api_url: Option<&str>,
) -> String {
    match api_url {
        // No probe for private repos, but an asset ID that mise-versions or a
        // lockfile supplied still has to be confirmed before it is used.
        Some(api_url) if private => github::checked_api_asset_url(browser_url, api_url).await,
        Some(api_url) => github::pick_reachable_asset_url(browser_url, api_url).await,
        None => browser_url.to_string(),
    }
}

fn select_github_probe_url<'a>(
    private: bool,
    browser_url: &'a str,
    api_url: Option<&'a str>,
) -> &'a str {
    if private {
        api_url.unwrap_or(browser_url)
    } else {
        browser_url
    }
}

async fn resolve_aqua_http_url(
    pkg: &AquaPackage,
    version: &str,
    prefixed_version: Option<&str>,
    target_os: &str,
    target_arch: &str,
) -> Result<(String, String)> {
    let url = pkg.url(version, target_os, target_arch)?;
    let Some(prefixed_version) = prefixed_version else {
        return Ok((url, version.to_string()));
    };
    let Ok(prefixed_url) = pkg.url(prefixed_version, target_os, target_arch) else {
        return Ok((url, version.to_string()));
    };
    if prefixed_url == url || artifact_url_exists(&prefixed_url).await {
        Ok((prefixed_url, prefixed_version.to_string()))
    } else {
        Ok((url, version.to_string()))
    }
}

fn version_with_prefix<'a>(version: &'a str, version_prefix: Option<&str>) -> Cow<'a, str> {
    if let Some(prefix) = version_prefix
        && !version.starts_with(prefix)
    {
        Cow::Owned(format!("{prefix}{version}"))
    } else {
        Cow::Borrowed(version)
    }
}

fn version_candidates<'a>(version: &'a str, version_prefix: Option<&str>) -> Vec<Cow<'a, str>> {
    let mut candidates = vec![version_with_prefix(version, version_prefix)];
    if let Some(prefix) = version_prefix {
        let base = version.strip_prefix(prefix).unwrap_or(version);
        if !prefix.is_empty() && !starts_with_v(base) && !ends_with_v(prefix) {
            candidates.push(Cow::Owned(format!("{prefix}v{base}")));
        }
    } else if !starts_with_v(version) {
        candidates.push(Cow::Owned(format!("v{version}")));
    }
    candidates.into_iter().unique().collect()
}

fn package_version_candidates<'a>(version: &'a str, pkg: &AquaPackage) -> Vec<Cow<'a, str>> {
    let mut candidates = version_candidates(version, None);
    let prefixes = pkg
        .version_prefix
        .iter()
        .map(String::as_str)
        .chain(
            pkg.version_overrides
                .iter()
                .filter_map(|vo| vo.version_prefix.as_deref()),
        )
        .unique();
    for prefix in prefixes {
        candidates.extend(version_candidates(version, Some(prefix)));
    }
    candidates.into_iter().unique().collect()
}

/// Keep an exact release tag authoritative, otherwise include registry prefixes.
fn resolved_package_version_candidates<'a>(
    version: &'a str,
    tag: Option<&'a str>,
    pkg: &AquaPackage,
) -> Vec<Cow<'a, str>> {
    if let Some(tag) = tag {
        vec![Cow::Borrowed(tag)]
    } else {
        // Tag lookup can miss a pinned release, and locked HTTP URLs have no release
        // tag. Include registry prefixes before selecting version overrides, otherwise
        // packages such as openai/codex keep their empty top-level asset and format.
        package_version_candidates(version, pkg)
    }
}

/// Select lock metadata only when the version candidates agree on a prefix family.
fn lock_package_for_version(
    pkg: AquaPackage,
    version: &str,
    tag: Option<&str>,
    os: &str,
    arch: &str,
    libc: Option<&str>,
) -> Result<AquaPackage> {
    let candidates = resolved_package_version_candidates(version, tag, &pkg);
    let versions = candidates.iter().map(|v| v.as_ref()).collect_vec();
    // Without a prefix on any override every candidate resolves to the root prefix,
    // so there is nothing to disambiguate and no reason to clone the package.
    let has_override_prefix = pkg
        .version_overrides
        .iter()
        .any(|vo| vo.version_prefix.is_some());
    if tag.is_none() && has_override_prefix {
        let prefixes = versions
            .iter()
            .filter(|v| pkg.version_constraint_ok(&[v]))
            .map(|v| {
                pkg.clone()
                    .with_version_libc(&[v], os, arch, libc)
                    .version_prefix
                    .unwrap_or_default()
            })
            .unique()
            .collect_vec();
        if prefixes.len() > 1 {
            bail!(
                "ambiguous aqua version prefixes for {version}: {}; no exact release tag matched",
                prefixes
                    .iter()
                    .map(|prefix| if prefix.is_empty() { "(none)" } else { prefix })
                    .join(", ")
            );
        }
    }
    Ok(pkg.with_version_libc(&versions, os, arch, libc))
}

/// How a tag from the versions host is confirmed before installing relies on
/// it as the only spelling.
#[derive(Debug, PartialEq, Eq)]
enum ListedTagCheck {
    /// Fetch its GitHub release, which installing release assets does anyway.
    Release,
    /// Probe the artifact the package downloads, on the artifact's own host.
    ArtifactUrl(String),
    /// Nothing cheap confirms it; keep looking the tag up as before.
    Unconfirmable,
}

/// Whether an artifact URL answers. Some artifact hosts reject HEAD even
/// though GET is supported; `get_async` only waits for the response headers,
/// and dropping the response avoids downloading the artifact.
async fn artifact_url_exists(url: &str) -> bool {
    HTTP.head(url).await.is_ok() || HTTP.get_async(url).await.is_ok()
}

/// Fail unless everything an install does to `srcs` stays inside `root`, once the
/// links the image ships are followed: the directories holding each source and
/// destination, a source that is itself a link (a jar's mode is changed), and the
/// `.mise-bins` directory, which must be neither a link nor outside.
fn ensure_layout_within(root: &Path, srcs: &[AquaFileLink]) -> Result<()> {
    let real_root = fs::canonicalize(root)?;
    let outside = |path: &Path, what: &str| -> Result<()> {
        bail!(
            "{} is outside of {} through a link the image ships ({what})",
            path.display(),
            root.display()
        )
    };
    let parent_within = |path: &Path| -> Result<()> {
        let mut dir = path.parent();
        while let Some(candidate) = dir {
            if fs::symlink_metadata(candidate).is_ok() {
                if !fs::canonicalize(candidate)?.starts_with(&real_root) {
                    outside(path, "its directory")?;
                }
                return Ok(());
            }
            dir = candidate.parent();
        }
        Ok(())
    };
    let bins = root.join(MISE_BINS_DIR);
    if fs::symlink_metadata(&bins).is_ok_and(|meta| meta.file_type().is_symlink()) {
        outside(&bins, "the bins directory")?;
    }
    parent_within(&bins.join("x"))?;
    for link in srcs {
        parent_within(&link.src)?;
        parent_within(&link.dst)?;
        if fs::symlink_metadata(&link.src).is_ok_and(|meta| meta.file_type().is_symlink())
            && fs::canonicalize(&link.src).is_ok_and(|real| !real.starts_with(&real_root))
        {
            outside(&link.src, "the file")?;
        }
    }
    Ok(())
}

/// Whether a `rename_exe` value (a name, or a table of names) names a jar.
fn names_a_jar(value: &toml::Value) -> bool {
    match value {
        toml::Value::String(name) => name.to_ascii_lowercase().ends_with(".jar"),
        toml::Value::Table(table) => table.values().any(names_a_jar),
        _ => false,
    }
}

/// The version spelling an install from the locked `url` fills into the recipe's
/// templates. `v` and `v_prefixed` are the candidates the install started from.
///
/// A GitHub release URL names it as the tag, while the asset name can add a `v` of
/// its own (Godot releases `Godot_v4.8-stable_linux.x86_64.zip` under `4.8-stable`).
/// Otherwise it is guessed from the URL or filename: version_prefix (e.g., "jq-" for
/// jq), "v" prefix, or the raw version.
fn locked_install_version(
    pkg: &AquaPackage,
    version: &str,
    v: &str,
    v_prefixed: Option<&str>,
    url: &str,
    filename: &str,
) -> String {
    let tag = (pkg.package_type() == AquaPackageType::GithubRelease)
        .then(|| github_release_tag_from_url(url))
        .flatten()
        .filter(|tag| tag == v || v_prefixed == Some(tag.as_str()));
    if let Some(tag) = tag {
        return tag;
    }
    let has = |needle: &str| url.contains(needle) || filename.contains(needle);
    if let Some(prefix) = &pkg.version_prefix {
        let prefixed_version = format!("{prefix}{version}");
        if has(&prefixed_version) {
            return prefixed_version;
        }
    }
    if has(&format!("v{version}")) {
        format!("v{version}")
    } else {
        version.to_string()
    }
}

fn github_release_tag_from_url(url: &str) -> Option<String> {
    let url = Url::parse(url).ok()?;
    if url.host_str()? != "github.com" {
        return None;
    }
    let segments = url.path_segments()?.collect::<Vec<_>>();
    let [_owner, _name, "releases", "download", tag, _asset] = segments.as_slice() else {
        return None;
    };
    urlencoding::decode(tag).ok().map(Cow::into_owned)
}

/// What a lock entry does when the checksum file the registry declares could not vouch for the
/// artifact.
#[derive(Debug, PartialEq, Eq)]
enum ChecksumFileFallback {
    /// Fail the platform.
    Refuse,
    /// Record the entry without a checksum, so the install reads the checksum file itself.
    DropChecksum,
    /// Keep the checksum of the artifact that verified provenance covers.
    KeepChecksum,
}

/// An install refuses an artifact the declared checksum file does not vouch for, and an install
/// that finds a checksum in the lockfile does not read the checksum file. Without the file, the
/// only checksum a lock entry can hold is the hash of whatever the download host served, so only
/// provenance verified at lock time may stand in for the file. Without it, `generate` mode fails
/// the platform, and merge mode records the entry without that hash.
fn checksum_file_fallback(provenance_verified: bool, generate: bool) -> ChecksumFileFallback {
    match (provenance_verified, generate) {
        (true, _) => ChecksumFileFallback::KeepChecksum,
        (false, true) => ChecksumFileFallback::Refuse,
        (false, false) => ChecksumFileFallback::DropChecksum,
    }
}

/// The release tag of a locked URL, when it names the locked version. A listed tag was mapped to
/// the version when it was listed; a locked URL's tag could name another release, whose override
/// declares that release's checks, so the recipe is then selected from the version instead. The
/// tag is mapped for `target` with the libc the install selects the recipe for, the target's and
/// then the tool's `libc` option, so an override for that libc applies its `version_prefix` here
/// too.
fn locked_release_tag(
    pkg: &AquaPackage,
    url: &str,
    version: &str,
    target: &PlatformTarget,
    tool_libc: Option<&str>,
) -> Option<String> {
    let tag = github_release_tag_from_url(url)?;
    let (target_os, target_arch) = AquaBackend::to_aqua_platform(target);
    let target_libc = AquaBackend::target_variant_libc(target, tool_libc);
    versioned_package_from_tag(pkg, &tag, target_os, target_arch, target_libc.as_deref())
        .ok()
        .flatten()
        .is_some_and(|(tag_version, _)| tag_version == version)
        .then_some(tag)
}

fn starts_with_v(s: &str) -> bool {
    s.starts_with('v') || s.starts_with('V')
}

fn ends_with_v(s: &str) -> bool {
    s.ends_with('v') || s.ends_with('V')
}

fn complete_windows_ext(
    mut path: PathBuf,
    pkg: &AquaPackage,
    target_os: &str,
    version: &str,
) -> PathBuf {
    let Some(file_name) = path
        .file_name()
        .map(|file_name| file_name.to_string_lossy().into_owned())
    else {
        return path;
    };
    let completed = pkg.complete_windows_ext_to_file_src(&file_name, version, target_os);
    if completed != file_name {
        path.set_file_name(completed);
    }
    path
}

/// Keeps the `.exe` of a raw Windows download whose recipe turns
/// `complete_windows_ext` off, which `complete_windows_ext` would leave bare.
fn complete_raw_windows_exe(
    mut path: PathBuf,
    pkg: &AquaPackage,
    target_os: &str,
    arch: &str,
    version: &str,
) -> PathBuf {
    let Some(file_name) = path
        .file_name()
        .map(|file_name| file_name.to_string_lossy().into_owned())
    else {
        return path;
    };
    let completed = pkg.raw_windows_exe_name(&file_name, version, target_os, arch);
    if completed != file_name {
        path.set_file_name(completed);
    }
    path
}

fn complete_windows_dst_ext(
    src: &Path,
    mut dst: PathBuf,
    pkg: &AquaPackage,
    target_os: &str,
    version: &str,
) -> PathBuf {
    let Some(src_file_name) = src
        .file_name()
        .map(|file_name| file_name.to_string_lossy().into_owned())
    else {
        return dst;
    };
    let Some(dst_file_name) = dst
        .file_name()
        .map(|file_name| file_name.to_string_lossy().into_owned())
    else {
        return dst;
    };
    let completed =
        pkg.complete_windows_ext_to_file_dst(&src_file_name, &dst_file_name, version, target_os);
    if completed != dst_file_name {
        dst.set_file_name(completed);
    }
    dst
}

/// Returns install-time-only option keys for the Aqua backend.
///
/// Aqua registry vars may be provided either as a nested `vars` table or as
/// flat top-level keys whose names are declared by the registry package. The
/// flat names are not statically knowable here, so `is_install_time_option_key`
/// handles the precise filtering rule.
pub(crate) fn install_time_option_keys() -> Vec<String> {
    vec!["vars".into()]
}

pub(crate) fn is_install_time_option_key(key: &str) -> bool {
    key != "symlink_bins"
}

#[cfg(test)]
mod tests;

// A monorepo can fill the first tag page entirely with tags from other components.
fn list_all_github_tags(pkg: &AquaPackage) -> bool {
    pkg.version_prefix
        .iter()
        .chain(
            pkg.version_overrides
                .iter()
                .filter_map(|rule| rule.version_prefix.as_ref()),
        )
        .any(|prefix| prefix.contains('/'))
}

async fn get_tags(pkg: &AquaPackage) -> Result<Vec<String>> {
    if pkg.version_source.as_deref() == Some("github_tag") {
        // Names only: resolving a tag needs no dates.
        return github::list_tags(
            &format!("{}/{}", pkg.repo_owner, pkg.repo_name),
            list_all_github_tags(pkg),
        )
        .await;
    }
    Ok(get_tags_with_release_dates(pkg)
        .await?
        .tags
        .into_iter()
        .map(|(tag, _, _)| tag)
        .collect())
}

#[cfg(test)]
fn version_from_tag(pkg: &AquaPackage, tag: &str) -> Result<Option<String>> {
    let target = PlatformTarget::from_current();
    let (target_os, target_arch) = AquaBackend::to_aqua_platform(&target);
    let target_libc = AquaBackend::target_variant_libc(&target, None);
    Ok(
        versioned_package_from_tag(pkg, tag, target_os, target_arch, target_libc.as_deref())?
            .map(|(version, _)| version),
    )
}

fn versioned_package_from_tag(
    pkg: &AquaPackage,
    tag: &str,
    target_os: &str,
    target_arch: &str,
    target_libc: Option<&str>,
) -> Result<Option<(String, AquaPackage)>> {
    if !pkg.version_filter_ok(tag)? || !pkg.version_constraint_ok(&[tag]) {
        return Ok(None);
    }

    let mut version = tag;
    let versioned_pkg = pkg
        .clone()
        .with_version_libc(&[tag], target_os, target_arch, target_libc);
    if let Some(prefix) = &versioned_pkg.version_prefix {
        let Some(stripped) = version.strip_prefix(prefix) else {
            return Ok(None);
        };
        version = stripped;
    }
    let version = version.strip_prefix('v').unwrap_or(version);
    Ok(Some((version.to_string(), versioned_pkg)))
}

fn package_has_asset(pkg: &AquaPackage) -> bool {
    !pkg.no_asset.unwrap_or(false) && pkg.error_message.is_none()
}

/// Describe the release GitHub marks as "Latest" for the fast path in
/// [`Backend::latest_stable_version_info`].
///
/// The release date has to travel with the version. Without it the trait falls
/// back to looking the version up in the cached remote-version list to apply a
/// `minimum_release_age` cutoff, and a list that has not caught up with upstream
/// then hides a release that is in fact old enough to install.
///
/// `None` means the tag does not map to an installable version on this platform,
/// so the caller should fall through to the full listing.
fn marked_release_version_info(
    pkg: &AquaPackage,
    release: &github::GithubRelease,
    target_os: &str,
    target_arch: &str,
    target_libc: Option<&str>,
) -> Result<Option<VersionInfo>> {
    let Some((version, versioned_pkg)) =
        versioned_package_from_tag(pkg, &release.tag_name, target_os, target_arch, target_libc)?
    else {
        return Ok(None);
    };
    if !package_has_asset(&versioned_pkg) {
        return Ok(None);
    }
    Ok(Some(VersionInfo {
        version,
        created_at: Some(release.released_at().to_string()),
        release_url: Some(format!(
            "https://github.com/{}/{}/releases/tag/{}",
            pkg.repo_owner, pkg.repo_name, release.tag_name
        )),
        prerelease: Some(release.prerelease),
        ..Default::default()
    }))
}

/// A tag, when it was released if known, and whether it is a pre-release if known.
type DatedTag = (String, Option<String>, Option<bool>);

struct ListedTags {
    tags: Vec<DatedTag>,
    /// Versions are missing because a repository could not be read.
    incomplete: bool,
    /// For a version with several tags that the listing leaves undated: the newest date known
    /// of them, which the version cannot be older than.
    floors: HashMap<String, String>,
}

/// Get tags with optional release timestamps and a pre-release flag.
///
/// Always fetches the pre-release superset so the shared remote-versions cache
/// is independent of the `prerelease` tool option; callers filter on the
/// returned `prerelease` flag at read time. Git tags (the `github_tag` version
/// source) carry no pre-release flag, so those entries are reported as `None`
/// ("unknown") and rely on the shared regex-based fuzzy-match filter.
async fn get_tags_with_release_dates(pkg: &AquaPackage) -> Result<ListedTags> {
    if let Some("github_tag") = pkg.version_source.as_deref() {
        // Tags carry no prerelease flag. Their dates are the ones mise-versions
        // already has; the rest stay `None` and are dated one at a time by
        // `fetch_version_created_at`, since a commit lookup per tag is thousands
        // of requests for a repository like aws/aws-cli.
        let repo = format!("{}/{}", pkg.repo_owner, pkg.repo_name);
        let tags = github::list_tags_with_known_dates(&repo, list_all_github_tags(pkg)).await?;
        let mut tags: Vec<_> = tags.into_iter().map(|t| (t.name, t.date, None)).collect();
        // A version or platform override can change where a tag's files come from.
        let target = PlatformTarget::from_current();
        let (target_os, target_arch) = AquaBackend::to_aqua_platform(&target);
        let target_libc = AquaBackend::target_variant_libc(&target, None);
        let release_repos: HashMap<String, String> = tags
            .iter()
            .filter_map(|(tag, _, _)| {
                let (_, versioned_pkg) = versioned_package_from_tag(
                    pkg,
                    tag,
                    target_os,
                    target_arch,
                    target_libc.as_deref(),
                )
                .ok()??;
                // Versions that are not listed need no date
                if !package_has_asset(&versioned_pkg) {
                    return None;
                }
                Some((tag.clone(), release_repo(&versioned_pkg)?))
            })
            .collect();
        let mut releases = HashMap::new();
        let mut unreadable = HashSet::new();
        for release_repo in release_repos.values() {
            if releases.contains_key(release_repo) || unreadable.contains(release_repo) {
                continue;
            }
            match github::list_release_versions(github::API_URL, release_repo, false).await {
                Ok(listed) => {
                    releases.insert(release_repo.clone(), listed);
                }
                // The package's own repository: without it there is nothing to date by
                Err(e) if *release_repo == repo => return Err(e),
                Err(e) => {
                    warn!("could not list the releases of {release_repo}: {e:#}");
                    unreadable.insert(release_repo.clone());
                }
            }
        }
        // An override's repository that cannot be read takes only its own versions out of the
        // list: undated, they would pass the release-age cutoff.
        let undatable: HashSet<&str> = release_repos
            .iter()
            .filter(|(_, release_repo)| unreadable.contains(*release_repo))
            .map(|(tag, _)| tag.as_str())
            .collect();
        let version_of = |tag: &str| {
            versioned_package_from_tag(pkg, tag, target_os, target_arch, target_libc.as_deref())
                .ok()
                .flatten()
                .map(|(version, _)| version)
        };
        hide_versions_of(&mut tags, &undatable, version_of);
        date_by_release(&mut tags, &releases, &release_repos);
        // Only tags that are listed date a version
        let floors = date_versions_by_newest_tag(&mut tags, |tag| {
            versioned_package_from_tag(pkg, tag, target_os, target_arch, target_libc.as_deref())
                .ok()
                .flatten()
                .filter(|(_, versioned_pkg)| package_has_asset(versioned_pkg))
                .map(|(version, _)| version)
        });
        return Ok(ListedTags {
            tags,
            incomplete: !unreadable.is_empty(),
            floors,
        });
    }
    let repo = format!("{}/{}", pkg.repo_owner, pkg.repo_name);
    let releases = github::list_release_versions(github::API_URL, &repo, false).await?;
    let tags = releases
        .into_iter()
        .map(|r| (r.tag_name, r.released_at, Some(r.prerelease)))
        .collect();
    Ok(ListedTags {
        tags,
        incomplete: false,
        floors: HashMap::new(),
    })
}

/// When `tag` was released: by its release, for a package that downloads from one and has it,
/// else by its commit.
async fn tag_release_date(
    pkg: &AquaPackage,
    versioned_pkg: &AquaPackage,
    tag: &str,
) -> Result<Option<String>> {
    if let Some(repo) = release_repo(versioned_pkg)
        && let Some(published) = release_published_at(&repo, tag).await?
    {
        return Ok(Some(published));
    }
    github::tag_commit_date(&format!("{}/{}", pkg.repo_owner, pkg.repo_name), tag).await
}

/// Drops every tag naming the same version as one of the `undatable` tags. Installing picks a tag
/// by version, so it could take the undatable one while the cutoff saw another tag's date.
fn hide_versions_of(
    tags: &mut Vec<(String, Option<String>, Option<bool>)>,
    undatable: &HashSet<&str>,
    version_of: impl Fn(&str) -> Option<String>,
) {
    if undatable.is_empty() {
        return;
    }
    let hidden: HashSet<String> = undatable.iter().filter_map(|tag| version_of(tag)).collect();
    tags.retain(|(tag, _, _)| {
        !undatable.contains(tag.as_str())
            && version_of(tag).is_none_or(|version| !hidden.contains(&version))
    });
}

/// The latest of `dates`, or `None` when there is none or any of them is unknown.
fn newest_date<'a>(dates: impl Iterator<Item = Option<&'a str>>) -> Option<String> {
    let dates: Option<Vec<_>> = dates
        .map(|date| Some((parse_into_timestamp(date?).ok()?, date?)))
        .collect();
    dates?
        .into_iter()
        .max_by_key(|(timestamp, _)| *timestamp)
        .map(|(_, date)| date.to_string())
}

/// Gives every tag of a version the newest of their dates: installing picks a tag by version, so
/// an older tag's date must not pass the release-age cutoff for it. A version with an undated tag
/// is left undated, for `fetch_version_created_at` to date all of its tags; the newest date
/// known for it is returned.
fn date_versions_by_newest_tag(
    tags: &mut [DatedTag],
    version_of: impl Fn(&str) -> Option<String>,
) -> HashMap<String, String> {
    let mut by_version: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, (tag, _, _)) in tags.iter().enumerate() {
        if let Some(version) = version_of(tag) {
            by_version.entry(version).or_default().push(i);
        }
    }
    let mut floors = HashMap::new();
    for (version, of_version) in by_version {
        if of_version.len() < 2 {
            continue;
        }
        let known = of_version.iter().filter_map(|&i| tags[i].1.as_deref());
        let newest = newest_date(known.map(Some));
        let all_known = of_version.iter().all(|&i| tags[i].1.is_some());
        for &i in &of_version {
            tags[i].1 = newest.clone().filter(|_| all_known);
        }
        if let Some(newest) = newest.filter(|_| !all_known) {
            floors.insert(version, newest);
        }
    }
    floors
}

/// The repository whose release holds `pkg`'s files, for a package that downloads from one.
fn release_repo(pkg: &AquaPackage) -> Option<String> {
    (pkg.package_type() == AquaPackageType::GithubRelease)
        .then(|| format!("{}/{}", pkg.repo_owner, pkg.repo_name))
}

/// Dates each tag whose files come from a release by when GitHub published that release, for a
/// package whose versions are tags. A tag's own date is the commit's, which whoever tags writes,
/// so a backdated commit would pass the release-age cutoff at once. `releases` holds each
/// repository's own. A tag with no release listed in its repository is left undated, and
/// `fetch_version_created_at` asks for its release.
fn date_by_release(
    tags: &mut [(String, Option<String>, Option<bool>)],
    releases: &HashMap<String, Vec<github::ReleaseVersion>>,
    release_repos: &HashMap<String, String>,
) {
    let published: HashMap<(&str, &str), Option<&String>> = releases
        .iter()
        .flat_map(|(repo, releases)| {
            releases
                .iter()
                .map(|r| ((repo.as_str(), r.tag_name.as_str()), r.released_at.as_ref()))
        })
        .collect();
    for (name, date, _) in tags {
        let Some(repo) = release_repos.get(name.as_str()) else {
            continue;
        };
        *date = published
            .get(&(repo.as_str(), name.as_str()))
            .copied()
            .flatten()
            .cloned();
    }
}

/// When GitHub published the release of `tag`, or `None` when it has none. A release the
/// versions host lacks may only be too new for it to have seen, so GitHub is asked before that
/// is believed.
async fn release_published_at(repo: &str, tag: &str) -> Result<Option<String>> {
    for use_versions_host in [true, false] {
        match github::get_release_with_versions_host(repo, tag, use_versions_host).await {
            Ok(release) => return Ok(Some(release.released_at().to_string())),
            Err(e) if crate::http::error_code(&e) == Some(404) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(None)
}

/// The version or tag is rendered into registry URL templates (`{{.Version}}`) and checksum and
/// signature options, none of which encode it. It can come from a config file or from release
/// metadata, so refuse anything that would change the URL's structure: a percent escape (`%2e%2e`
/// resolves like `..`), a query or fragment, a backslash, or a `.`/`..` path segment.
fn ensure_url_safe_version(version: &str) -> Result<()> {
    if let Some(c) = version
        .chars()
        .find(|c| matches!(c, '%' | '#' | '?' | '\\'))
    {
        bail!(
            "invalid version {version:?}: contains {c:?}, which cannot be used in a download URL"
        );
    }
    if version
        .split('/')
        .any(|segment| matches!(segment, "." | ".."))
    {
        bail!("invalid version {version:?}: contains a relative path segment");
    }
    Ok(())
}

/// Whether `tv` is a directory outside mise's own that `mise link` points at. The
/// http backend's links into its extraction cache are not.
fn is_user_linked(tv: &ToolVersion) -> bool {
    matches!(
        file::resolve_symlink(&tv.install_path()),
        Ok(Some(target)) if target.is_absolute() && !target.starts_with(HttpBackend::tarballs_dir())
    )
}

/// Reject a package the aqua registry says cannot be installed here: no asset,
/// an upstream error, an environment the recipe does not support, or a package
/// type this backend does not handle.
fn validate(pkg: &AquaPackage, version: &str) -> Result<()> {
    if pkg.no_asset.unwrap_or(false) {
        bail!("no asset released");
    }
    if let Some(message) = &pkg.error_message {
        bail!("{}", message);
    }
    if !is_platform_supported(&pkg.supported_envs, os().as_ref(), arch().as_ref()) {
        bail!(
            "unsupported env: {}/{} (supported: {:?})",
            os().as_ref(),
            arch().as_ref(),
            pkg.supported_envs
        );
    }
    match pkg.package_type() {
        AquaPackageType::Cargo => {
            bail!(
                "package type `cargo` is not supported in the aqua backend. Use the cargo backend instead{}.",
                pkg.crate_name
                    .as_deref()
                    .filter(|name| !name.is_empty())
                    .or_else(|| {
                        pkg.name
                            .as_deref()
                            .and_then(|s| s.strip_prefix("crates.io/"))
                    })
                    .map(|name| format!(": cargo:{}", name.escape_debug()))
                    .unwrap_or_default()
            )
        }
        AquaPackageType::GoInstall => {
            let backend = go_install_backend(pkg, version)?;
            bail!(
                "package type `go_install` is not supported in the aqua backend. Use the go backend instead: {backend}."
            )
        }
        AquaPackageType::GoBuild => {
            bail!(
                "package type `{}` is not supported in the aqua backend. Use the go backend instead{}.",
                pkg.package_type(),
                pkg.path
                    .as_ref()
                    .map(|path| format!(": go:{path}"))
                    .unwrap_or_else(|| {
                        format!(": go:github.com/{}/{}", pkg.repo_owner, pkg.repo_name)
                    })
            )
        }
        _ => {}
    }
    Ok(())
}

fn go_install_backend(pkg: &AquaPackage, version: &str) -> Result<String> {
    let path = match pkg.path.as_deref() {
        Some(path) => pkg.parse_aqua_str(
            path,
            version,
            &Default::default(),
            os().as_ref(),
            arch().as_ref(),
        )?,
        None => format!("github.com/{}/{}", pkg.repo_owner, pkg.repo_name),
    };
    Ok(format!("go:{path}"))
}

/// Resolve repo owner and name from an override config, falling back to pkg defaults.
/// The repository whose workflow run must have made a package's SLSA
/// provenance, as slsa-verifier's `--source-uri` took it: the recipe's
/// `source_uri`, or else the repository the provenance is published in.
fn slsa_source_repository(pkg: &AquaPackage) -> String {
    let slsa = pkg.slsa_provenance.as_ref();
    if let Some(source_uri) = slsa.and_then(|s| s.source_uri.clone()) {
        return source_uri;
    }
    let (owner, name) = resolve_repo_info(
        slsa.and_then(|s| s.repo_owner.as_ref()),
        slsa.and_then(|s| s.repo_name.as_ref()),
        pkg,
    );
    format!("{owner}/{name}")
}

/// The release tag of `v`, the version an install or lock picked for `pkg`.
/// A GitHub release package's asset was found in the release `v` names, so
/// `v` is its tag. For other packages, a `v` whose URL happened to work is no
/// tag, so it counts only when it is `known_tag`: listed, locked, or made by
/// `version_prefix`.
fn selected_release_tag(pkg: &AquaPackage, v: &str, known_tag: Option<&str>) -> Option<String> {
    if pkg.package_type() == AquaPackageType::GithubRelease {
        return Some(v.to_string());
    }
    known_tag.filter(|tag| *tag == v).map(str::to_string)
}

/// The release tag an install's checks bind to. For a download from a lockfile URL, the tag
/// resolved before the URL was read, as the URL only hints at `v` (the prefix may not be in it).
/// When none was, because the URL names another release than the locked version's or no
/// release at all, a GitHub release package's tag is `v`, the release its provenance is fetched
/// from. Without it, provenance built from any release of the package would pass for the
/// artifact the URL points at.
fn install_release_tag(
    pkg: &AquaPackage,
    v: &str,
    resolved_tag: Option<&str>,
    from_lockfile_url: bool,
) -> Option<String> {
    if !from_lockfile_url {
        return selected_release_tag(pkg, v, resolved_tag);
    }
    match resolved_tag {
        Some(tag) => Some(tag.to_string()),
        None => selected_release_tag(pkg, v, None),
    }
}

/// The tag a package's SLSA provenance must have been built from, as
/// slsa-verifier's `--source-tag` took it: the recipe's `source_tag`, or else
/// the version's release tag, when mise knows it. A `source_tag` of `-` turns
/// the check off, for tools built from a branch.
fn slsa_source_tag<'a>(pkg: &'a AquaPackage, release_tag: Option<&'a str>) -> Option<&'a str> {
    match pkg
        .slsa_provenance
        .as_ref()
        .and_then(|s| s.source_tag.as_deref())
    {
        Some("-") => None,
        Some(tag) => Some(tag),
        None => release_tag,
    }
}

fn resolve_repo_info(
    override_owner: Option<&String>,
    override_name: Option<&String>,
    pkg: &AquaPackage,
) -> (String, String) {
    let owner = override_owner
        .cloned()
        .unwrap_or_else(|| pkg.repo_owner.clone());
    let name = override_name
        .cloned()
        .unwrap_or_else(|| pkg.repo_name.clone());
    (owner, name)
}

/// Check if extraction is needed based on format and package type.
fn needs_extraction(format: &str, pkg_type: &AquaPackageType) -> bool {
    (!format.is_empty() && format != "raw")
        || matches!(
            pkg_type,
            AquaPackageType::GithubArchive | AquaPackageType::GithubContent
        )
}

/// Check if a platform is supported by the package's supported_envs.
/// Returns true if supported, false if not.
fn is_platform_supported(supported_envs: &[String], os: &str, arch: &str) -> bool {
    if supported_envs.is_empty() {
        return true;
    }
    let envs: HashSet<&str> = supported_envs.iter().map(|s| s.as_str()).collect();
    let os_arch = format!("{os}/{arch}");
    let mut myself: HashSet<&str> = ["all", os, arch, os_arch.as_str()].into();
    // Windows ARM64 can typically run AMD64 binaries via emulation
    if os == "windows" && arch == "arm64" {
        myself.insert("windows/amd64");
        myself.insert("amd64");
    }
    !envs.is_disjoint(&myself)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LibcAssetPreference {
    Exact,
    GlibcWithFallback,
    GlibcStrict,
    MuslStrict,
}

/// Which libc an asset name may carry on this target.
///
/// Android is `MuslStrict`: bionic runs static musl builds and never a gnu one,
/// so a gnu asset is refused rather than installed to fail at exec.
fn libc_asset_preference(target: &PlatformTarget, tool_libc: Option<&str>) -> LibcAssetPreference {
    // A glibc build installs on Android and then fails at exec on bionic, so
    // take the musl sibling, or the registry's unqualified asset, but never gnu.
    if target.os_name() == "android" {
        return LibcAssetPreference::MuslStrict;
    }
    if target.os_name() != "linux" {
        return LibcAssetPreference::Exact;
    }
    match AquaBackend::target_libc(target, tool_libc).as_deref() {
        Some("gnu") => LibcAssetPreference::GlibcStrict,
        Some("musl") if AquaBackend::musl_requested(tool_libc) => LibcAssetPreference::MuslStrict,
        // A musl platform nobody asked for takes the registry's asset as named.
        Some("musl") => LibcAssetPreference::Exact,
        _ => LibcAssetPreference::GlibcWithFallback,
    }
}

fn is_aqua_linux_libc_replacement(replacement: &str) -> bool {
    matches!(
        replacement,
        "unknown-linux-gnu" | "unknown-linux-musl" | "linux-gnu" | "linux-musl"
    )
}

/// A release asset matched by its name whose download URL names another file.
#[derive(Debug, thiserror::Error)]
#[error("release asset {name} has a download URL that names another file: {url}")]
struct AssetUrlNamesAnotherFile {
    name: String,
    url: String,
}

/// The asset is matched by `name`, but the download, the line read from a verified checksum file
/// and the lockfile entry are named after its download URL, so the two must agree.
fn ensure_download_url_names_asset(asset: &github::GithubAsset) -> Result<()> {
    if get_filename_from_url(&asset.browser_download_url) != asset.name {
        return Err(AssetUrlNamesAnotherFile {
            name: asset.name.clone(),
            url: asset.browser_download_url.clone(),
        }
        .into());
    }
    Ok(())
}

fn select_github_release_asset<'a>(
    assets: &'a [github::GithubAsset],
    asset_strs: &IndexSet<String>,
    libc_preference: LibcAssetPreference,
) -> Option<&'a github::GithubAsset> {
    let assets_with_tokens = if libc_preference != LibcAssetPreference::Exact {
        assets
            .iter()
            .map(|asset| (asset, asset_name_tokens(&asset.name)))
            .collect_vec()
    } else {
        vec![]
    };
    asset_strs.iter().find_map(|expected| {
        let exact = assets
            .iter()
            .find(|a| a.name == *expected || a.name.to_lowercase() == expected.to_lowercase());

        let expected_tokens = asset_name_tokens(expected);
        if libc_preference != LibcAssetPreference::Exact
            && let Some(preferred_asset) = assets_with_tokens.iter().find_map(|(asset, tokens)| {
                is_libc_variant_of_expected_asset(tokens, &expected_tokens, libc_preference)
                    .then_some(*asset)
            })
        {
            return Some(preferred_asset);
        }

        exact.filter(|_| exact_asset_matches_libc_preference(&expected_tokens, libc_preference))
    })
}

fn exact_asset_matches_libc_preference(
    asset_tokens: &[String],
    preference: LibcAssetPreference,
) -> bool {
    match preference {
        LibcAssetPreference::Exact | LibcAssetPreference::GlibcWithFallback => true,
        LibcAssetPreference::GlibcStrict => !asset_tokens.iter().any(|token| token == "musl"),
        LibcAssetPreference::MuslStrict => !asset_tokens
            .iter()
            .any(|token| matches!(token.as_str(), "gnu" | "glibc")),
    }
}

/// Whether a lockfile's asset is still the one to install for `expected`.
///
/// A musl platform that nothing asked for takes the registry's asset as named, but a lockfile
/// written before that recorded the musl sibling of a gnu asset. Its checksum belongs to that
/// archive, so it stays valid rather than being refreshed to the registry's asset.
fn locked_asset_matches_expected(
    actual: &str,
    expected: &str,
    target: &PlatformTarget,
    tool_libc: Option<&str>,
) -> bool {
    let preference = libc_asset_preference(target, tool_libc);
    asset_name_matches_expected(actual, expected, preference)
        || (preference == LibcAssetPreference::Exact
            && target.os_name() == "linux"
            && asset_name_matches_expected(actual, expected, LibcAssetPreference::MuslStrict))
}

fn asset_name_matches_expected(
    actual: &str,
    expected: &str,
    preference: LibcAssetPreference,
) -> bool {
    let actual_tokens = asset_name_tokens(actual);
    let expected_tokens = asset_name_tokens(expected);
    ((actual == expected || actual.eq_ignore_ascii_case(expected))
        && exact_asset_matches_libc_preference(&actual_tokens, preference))
        || is_libc_variant_of_expected_asset(&actual_tokens, &expected_tokens, preference)
}

fn is_libc_variant_of_expected_asset(
    asset_tokens: &[String],
    expected_tokens: &[String],
    preference: LibcAssetPreference,
) -> bool {
    let asset_matches = match preference {
        LibcAssetPreference::Exact => false,
        LibcAssetPreference::GlibcWithFallback | LibcAssetPreference::GlibcStrict => asset_tokens
            .iter()
            .any(|token| matches!(token.as_str(), "gnu" | "glibc")),
        LibcAssetPreference::MuslStrict => asset_tokens.iter().any(|token| token == "musl"),
    };
    asset_matches
        && !expected_tokens.iter().any(|token| match preference {
            LibcAssetPreference::Exact => false,
            LibcAssetPreference::GlibcWithFallback | LibcAssetPreference::GlibcStrict => {
                matches!(token.as_str(), "gnu" | "glibc")
            }
            LibcAssetPreference::MuslStrict => token == "musl",
        })
        && itertools::equal(
            asset_tokens
                .iter()
                .filter(|token| !matches!(token.as_str(), "musl" | "gnu" | "glibc")),
            expected_tokens
                .iter()
                .filter(|token| !matches!(token.as_str(), "musl" | "gnu" | "glibc")),
        )
}

/// The `PT_INTERP` path of an ELF file, or `None` when the file is not ELF or has
/// no interpreter, which is what a fully static binary looks like.
fn elf_interpreter(path: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};

    let mut file = std::fs::File::open(path).ok()?;
    let mut header = [0u8; 64];
    let read = file.read(&mut header).ok()?;
    if read < 52 || !header.starts_with(b"\x7fELF") {
        return None;
    }
    let is_64 = header[4] == 2;
    // Every Android architecture is little-endian, so a big-endian ELF is not a
    // binary this check can find an Android loader for.
    if header[5] != 1 {
        return None;
    }
    let (phoff, phentsize, phnum) = if is_64 {
        (
            le_u64(&header, 0x20)?,
            usize::from(le_u16(&header, 0x36)?),
            usize::from(le_u16(&header, 0x38)?),
        )
    } else {
        (
            u64::from(le_u32(&header, 0x1c)?),
            usize::from(le_u16(&header, 0x2a)?),
            usize::from(le_u16(&header, 0x2c)?),
        )
    };
    if phentsize == 0 || phnum == 0 {
        return None;
    }
    // A downloaded file is untrusted. Read one program header at a time into a
    // buffer whose size comes from an ELF header field's own width (at most
    // 64 KiB), so no read allocates more than the file can justify, and bound
    // the interpreter by the file's length and the length a path can have.
    let file_len = file.metadata().ok()?.len();
    let mut entry = vec![0u8; phentsize];
    for index in 0..phnum {
        let phdr_offset = phoff.checked_add(u64::try_from(index * phentsize).ok()?)?;
        file.seek(SeekFrom::Start(phdr_offset)).ok()?;
        if file.read_exact(&mut entry).is_err() {
            return None;
        }
        if le_u32(&entry, 0)? != 3 {
            continue; // not PT_INTERP
        }
        let (offset, size) = if is_64 {
            (le_u64(&entry, 8)?, le_u64(&entry, 32)?)
        } else {
            (
                u64::from(le_u32(&entry, 4)?),
                u64::from(le_u32(&entry, 16)?),
            )
        };
        let size = usize::try_from(size).ok()?;
        if size == 0 || size > 4096 || offset.checked_add(size as u64)? > file_len {
            return None;
        }
        let mut buf = vec![0u8; size];
        file.seek(SeekFrom::Start(offset)).ok()?;
        file.read_exact(&mut buf).ok()?;
        let end = buf.iter().position(|byte| *byte == 0).unwrap_or(buf.len());
        return Some(String::from_utf8_lossy(&buf[..end]).into_owned());
    }
    None
}

/// The glibc version the installed binaries need and the older one the host has,
/// or `None` when they can run or there is no host glibc to compare with.
async fn unmet_glibc(srcs: &[AquaFileLink]) -> Option<(String, String)> {
    if Settings::get().os() != "linux" {
        return None;
    }
    let needed = srcs
        .iter()
        .filter_map(|link| elf_glibc::required_glibc(&link.src))
        .collect_vec();
    if needed.is_empty() {
        return None;
    }
    let host = crate::packslip_requirements::glibc_version().await?;
    let needed = needed
        .into_iter()
        .find(|needed| elf_glibc::is_older(&host, needed))?;
    Some((needed, host))
}

/// Whether a `PT_INTERP` path is one of bionic's own loaders.
///
/// Android's interpreter is `/system/bin/linker64` on 64-bit and
/// `/system/bin/linker` on 32-bit, with the ASan and runtime-APEX variants.
/// Compared exactly: the path comes from the downloaded file, so a binary naming
/// `/system/bin/linker_anything` must not pass as a loader Android provides.
fn is_android_interpreter(interpreter: &str) -> bool {
    matches!(
        interpreter,
        "/system/bin/linker"
            | "/system/bin/linker64"
            | "/system/bin/linker_asan"
            | "/system/bin/linker_asan64"
            | "/apex/com.android.runtime/bin/linker"
            | "/apex/com.android.runtime/bin/linker64"
    )
}

fn le_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    bytes
        .get(offset..offset + 2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
}

fn le_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    bytes
        .get(offset..offset + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn le_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    bytes
        .get(offset..offset + 8)
        .map(|b| u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
}

fn asset_name_tokens(name: &str) -> Vec<String> {
    name.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(|token| token.to_lowercase())
        .collect()
}

/// The aqua platform name for the binaries this host should install.
///
/// Reads the settings rather than `env::consts`, so `os = "linux"` resolves
/// Linux assets. Android is reported as `linux`: aqua metadata has no Android
/// packages, and the Linux build is the one mise installs there.
static AQUA_OS: LazyLock<String> = LazyLock::new(|| to_aqua_os(Settings::get().os()).to_string());

/// The aqua platform name for a mise OS name.
///
/// aqua calls macOS `darwin`, and has no Android packages, so an Android host
/// takes the Linux recipes. Split out so the mapping is testable: the cached
/// [`AQUA_OS`] cannot be re-evaluated in-process.
fn to_aqua_os(os: &str) -> &str {
    match os {
        "macos" => "darwin",
        "android" => "linux",
        other => other,
    }
}

/// The aqua platform name for the binaries this host installs.
pub(crate) fn os() -> Cow<'static, str> {
    if let Some(target) = crate::backend::static_helpers::unpack_target() {
        return Cow::Owned(to_aqua_os(target.os_name()).to_string());
    }
    Cow::Borrowed(AQUA_OS.as_str())
}

static AQUA_ARCH: LazyLock<String> =
    LazyLock::new(|| to_aqua_arch(Settings::get().arch()).to_string());

/// The aqua architecture name for the binaries this host installs.
pub(crate) fn arch() -> Cow<'static, str> {
    if let Some(target) = crate::backend::static_helpers::unpack_target() {
        return Cow::Owned(to_aqua_arch(target.arch_name()).to_string());
    }
    Cow::Borrowed(AQUA_ARCH.as_str())
}

fn to_aqua_arch(arch: &str) -> &str {
    match arch {
        "x64" => "amd64",
        other => other,
    }
}

#[cfg(test)]
mod lock_candidate_tests {
    use crate::github::GithubAsset;
    use crate::platform::Platform;

    use super::*;
    use crate::config::settings::SettingsPartial;
    use confique::Layer;

    /// Pins the `libc` setting so a test does not depend on the runner's `MISE_LIBC` or
    /// global config. Dropping the guard restores the default settings.
    fn pin_libc_setting(libc: &str) -> crate::test::SettingsGuard {
        let guard = crate::test::SettingsGuard::lock();
        let mut partial = SettingsPartial::empty();
        partial.libc = Some(libc.to_string());
        Settings::reset(Some(partial));
        guard
    }

    fn build_lock_candidates(
        version: &str,
        tag: Option<&str>,
        version_prefix: Option<&str>,
    ) -> (String, Vec<String>) {
        let tag_is_none = tag.is_none();
        let mut v = tag.unwrap_or(version).to_string();
        let mut v_prefixed = (tag_is_none && !version.starts_with('v')).then(|| format!("v{v}"));

        if let Some(prefix) = version_prefix
            && !v.starts_with(prefix)
        {
            v = format!("{prefix}{v}");
            v_prefixed = v_prefixed.map(|vp| {
                if vp.starts_with(prefix) {
                    vp
                } else {
                    format!("{prefix}{vp}")
                }
            });
        }

        let candidates = match &v_prefixed {
            Some(vp) => vec![vp.clone(), v.clone()],
            None => vec![v.clone()],
        };
        (v, candidates)
    }

    // When tag lookup fails (e.g. rate limit), we try both v-prefixed and bare versions.
    #[test]
    fn test_lock_candidates_no_tag() {
        let (v, candidates) = build_lock_candidates("10.20.0", None, None);
        assert_eq!(v, "10.20.0");
        assert_eq!(candidates, vec!["v10.20.0", "10.20.0"]);
    }

    #[test]
    fn test_same_checksum_algorithm() {
        assert!(same_checksum_algorithm("sha256:abc", "SHA256:def"));
        assert!(!same_checksum_algorithm("sha256:abc", "sha512:def"));
        assert!(same_checksum_algorithm("abc", "sha256:def"));
    }

    /// A UTF-16LE checksum file is read, not rejected.
    ///
    /// The fixture is the real line for the artifact in #5399, taken from PowerShell v7.4.10's
    /// `hashes.sha256` — which that release published as UTF-16LE. Before this, the install died
    /// at `read_to_string` with "stream did not contain valid UTF-8".
    #[test]
    fn test_verify_checksum_file_reads_utf16() {
        const ARTIFACT: &str = "powershell-7.4.10-linux-x64.tar.gz";
        const DIGEST: &str = "d91b9172668f4b6aef4abce8c780cd298872c7a0f4487cc47444d26877ba49f6";

        let mut bytes = vec![0xff, 0xfe];
        bytes.extend(
            format!("{DIGEST} *{ARTIFACT}\n")
                .encode_utf16()
                .flat_map(u16::to_le_bytes),
        );
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("hashes.sha256");
        std::fs::write(&path, bytes).unwrap();

        let backend = AquaBackend::from_arg(BackendArg::new(
            "powershell-core".to_string(),
            Some("aqua:PowerShell/PowerShell".to_string()),
        ));
        let checksum: AquaChecksum = serde_json::from_str(r#"{"algorithm":"sha256"}"#).unwrap();

        backend
            .verify_checksum_file_matches_expected(
                &checksum,
                &path,
                &tmp.path().join(ARTIFACT),
                ARTIFACT,
                Some(&format!("sha256:{DIGEST}")),
            )
            .unwrap();

        // a wrong expectation must be caught — otherwise the assertion above would also pass on a
        // file that was never actually parsed
        let err = backend
            .verify_checksum_file_matches_expected(
                &checksum,
                &path,
                &tmp.path().join(ARTIFACT),
                ARTIFACT,
                Some(&format!("sha256:{}", "0".repeat(64))),
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("does not match expected checksum"), "{err}");
    }

    /// A signed sha512 checksum file cannot be compared with GitHub's sha256 asset digest, so
    /// the downloaded artifact itself has to match it. Skipping the check let `mise lock`
    /// record a re-uploaded artifact as signature-verified.
    #[test]
    fn test_verify_checksum_file_hashes_artifact_when_algorithms_differ() {
        const ARTIFACT: &str = "tool_linux_amd64";

        let tmp = tempfile::TempDir::new().unwrap();
        let artifact = tmp.path().join(ARTIFACT);
        std::fs::write(&artifact, "published").unwrap();
        let sums = tmp.path().join("SHA512SUMS");
        let digest = crate::hash::file_hash_prog::<sha2::Sha512>(&artifact, None).unwrap();
        std::fs::write(&sums, format!("{digest}  {ARTIFACT}\n")).unwrap();

        let backend = AquaBackend::from_arg(BackendArg::new(
            "tool".to_string(),
            Some("aqua:owner/repo".to_string()),
        ));
        let checksum: AquaChecksum = serde_json::from_str(r#"{"algorithm":"sha512"}"#).unwrap();
        // the asset digest follows a re-upload, the signed file does not
        let verify = || {
            let api_digest = crate::hash::file_hash_sha256(&artifact, None).unwrap();
            backend.verify_checksum_file_matches_expected(
                &checksum,
                &sums,
                &artifact,
                ARTIFACT,
                Some(&format!("sha256:{api_digest}")),
            )
        };

        verify().unwrap();

        std::fs::write(&artifact, "replaced").unwrap();
        let err = format!("{:?}", verify().unwrap_err());
        assert!(err.contains("does not match downloaded"), "{err}");
    }

    /// A checksum file listing several other filenames, but not the requested one, must not
    /// silently hand back some other entry's checksum (or the raw file content) as if it were a
    /// match — that produced a wrong-but-valid-looking checksum, as reported in a case where the
    /// target asset's filename changed and no line in the multi-platform checksums file matched.
    #[test]
    fn test_parse_checksum_from_content_errors_on_filename_mismatch() {
        let backend = AquaBackend::from_arg(BackendArg::new(
            "tool".to_string(),
            Some("aqua:owner/repo".to_string()),
        ));
        let checksum: AquaChecksum = serde_json::from_str(r#"{"algorithm":"sha256"}"#).unwrap();
        let content = "\
            aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  tool-1.0.0-linux-amd64.tar.gz\n\
            bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb  tool-1.0.0-darwin-amd64.tar.gz\n";

        let err = backend
            .parse_checksum_from_content(content, &checksum, "tool-1.0.0-windows-amd64.zip")
            .unwrap_err()
            .to_string();
        assert!(err.contains("tool-1.0.0-windows-amd64.zip"), "{err}");
    }

    /// A checksum file with no filename column at all (a single bare hash) is a legitimate,
    /// unambiguous format still supported via the same fallback the mismatch case above disables.
    #[test]
    fn test_parse_checksum_from_content_accepts_bare_single_checksum() {
        let backend = AquaBackend::from_arg(BackendArg::new(
            "tool".to_string(),
            Some("aqua:owner/repo".to_string()),
        ));
        let checksum: AquaChecksum = serde_json::from_str(r#"{"algorithm":"sha256"}"#).unwrap();
        const DIGEST: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

        let result = backend
            .parse_checksum_from_content(&format!("{DIGEST}\n"), &checksum, "tool-1.0.0.tar.gz")
            .unwrap();
        assert_eq!(result, DIGEST);
    }

    /// The `file_format: "regexp"` path has its own line-selection step ahead of the raw-entries
    /// fallback above. If it can't find a line for the requested filename, it must not fall
    /// through to running the checksum pattern against the whole (still multi-entry) file — that
    /// would extract some other line's digest instead of erroring, bypassing the mismatch check.
    #[test]
    fn test_parse_checksum_from_content_errors_on_regexp_filename_mismatch() {
        let backend = AquaBackend::from_arg(BackendArg::new(
            "tool".to_string(),
            Some("aqua:owner/repo".to_string()),
        ));
        let checksum: AquaChecksum = serde_json::from_str(
            r#"{"algorithm":"sha256","file_format":"regexp","pattern":{"checksum":"^(\\S+)","file":"\\S+\\s+(\\S+)$"}}"#,
        )
        .unwrap();
        let content = "\
            aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  tool-1.0.0-linux-amd64.tar.gz\n\
            bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb  tool-1.0.0-darwin-amd64.tar.gz\n";

        let err = backend
            .parse_checksum_from_content(content, &checksum, "tool-1.0.0-windows-amd64.zip")
            .unwrap_err()
            .to_string();
        assert!(err.contains("tool-1.0.0-windows-amd64.zip"), "{err}");
    }

    /// The counterpart over HTTP, which needs no decoding of its own: reqwest's `text()` goes
    /// through `text_with_charset` -> `encoding_rs::Encoding::decode`, which sniffs the BOM and
    /// strips it. Pinned here because that is a property of the *transport*, easy to lose by
    /// swapping `get_text` for a byte-level read on the assumption it needs the same help the
    /// file path does.
    #[tokio::test]
    async fn test_fetch_checksum_from_file_decodes_a_utf16_body() {
        const ARTIFACT: &str = "tool-1.0.0-linux-amd64.tar.gz";
        const DIGEST: &str = "d91b9172668f4b6aef4abce8c780cd298872c7a0f4487cc47444d26877ba49f6";

        let mut body = vec![0xff, 0xfe];
        body.extend(
            format!("{DIGEST} *{ARTIFACT}\n")
                .encode_utf16()
                .flat_map(u16::to_le_bytes),
        );
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/hashes.sha256")
            .with_status(200)
            .with_body(body)
            .expect(1)
            .create_async()
            .await;

        let mut pkg = AquaPackage::default();
        pkg.checksum = Some(
            serde_json::from_str(&format!(
                r#"{{"type":"http","algorithm":"sha256","url":"{}/hashes.sha256"}}"#,
                server.url()
            ))
            .unwrap(),
        );
        let backend = AquaBackend::from_arg(BackendArg::new(
            "tool".to_string(),
            Some("aqua:owner/repo".to_string()),
        ));
        let target = PlatformTarget::new(crate::platform::Platform::parse("linux-x64").unwrap());

        let checksum = backend
            .fetch_checksum_from_file(&pkg, "1.0.0", "linux", "amd64", Some(ARTIFACT), &target)
            .await
            .unwrap();

        mock.assert_async().await;
        assert_eq!(checksum, Some(format!("sha256:{DIGEST}")));
    }

    /// `Ok(None)` is kept for a registry that declares no checksum. A declared checksum file
    /// that does not answer is an error, so `mise lock` cannot take it for "no checksum".
    #[tokio::test]
    async fn test_fetch_checksum_from_file_fails_when_the_declared_file_is_missing() {
        const ARTIFACT: &str = "tool-1.0.0-linux-amd64.tar.gz";

        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/hashes.sha256")
            .with_status(404)
            .create_async()
            .await;

        let checksum: AquaChecksum = serde_json::from_str(&format!(
            r#"{{"type":"http","algorithm":"sha256","url":"{}/hashes.sha256"}}"#,
            server.url()
        ))
        .unwrap();
        let backend = AquaBackend::from_arg(BackendArg::new(
            "tool".to_string(),
            Some("aqua:owner/repo".to_string()),
        ));
        let target = PlatformTarget::new(crate::platform::Platform::parse("linux-x64").unwrap());

        let mut pkg = AquaPackage::default();
        pkg.checksum = Some(checksum);
        let err = backend
            .fetch_checksum_from_file(&pkg, "1.0.0", "linux", "amd64", Some(ARTIFACT), &target)
            .await
            .unwrap_err();
        mock.assert_async().await;
        assert!(format!("{err:#}").contains("/hashes.sha256"), "{err:#}");

        let disabled: AquaChecksum = serde_json::from_str(&format!(
            r#"{{"type":"http","algorithm":"sha256","enabled":false,"url":"{}/hashes.sha256"}}"#,
            server.url()
        ))
        .unwrap();
        assert!(!disabled.enabled());
        pkg.checksum = Some(disabled);
        let none = backend
            .fetch_checksum_from_file(&pkg, "1.0.0", "linux", "amd64", Some(ARTIFACT), &target)
            .await
            .unwrap();
        assert_eq!(none, None);

        pkg.checksum = None;
        let none = backend
            .fetch_checksum_from_file(&pkg, "1.0.0", "linux", "amd64", Some(ARTIFACT), &target)
            .await
            .unwrap();
        assert_eq!(none, None);
    }

    #[test]
    fn test_lock_candidates_no_tag_with_version_prefix() {
        let (v, candidates) = build_lock_candidates("1.7.1", None, Some("jq-"));
        assert_eq!(v, "jq-1.7.1");
        assert_eq!(candidates, vec!["jq-v1.7.1", "jq-1.7.1"]);
    }

    #[test]
    fn test_locked_http_url_gets_the_package_login() {
        let package = |kind: AquaPackageType, url: &str| {
            let mut pkg = AquaPackage::default();
            pkg.r#type = Some(kind);
            pkg.url = url.to_string();
            pkg
        };
        let template = "https://ci:token@dl.example/{{.Version}}/tool.tar.gz";
        let pkg = package(AquaPackageType::Http, template);
        let locked = |url: &str| locked_download_url(&pkg, "v1.0.0", url.to_string());

        // mise.lock records the URL without the login; the install puts it back.
        assert_eq!(
            locked("https://dl.example/v1.0.0/tool.tar.gz"),
            "https://ci:token@dl.example/v1.0.0/tool.tar.gz"
        );
        // Only on the server of the package's URL.
        for other in [
            "https://mirror.example/v1.0.0/tool.tar.gz",
            "http://dl.example/v1.0.0/tool.tar.gz",
            "https://dl.example:8443/v1.0.0/tool.tar.gz",
        ] {
            assert_eq!(locked(other), other);
        }
        // A login the lockfile still holds is the one used.
        assert_eq!(
            locked("https://old:login@dl.example/v1.0.0/tool.tar.gz"),
            "https://old:login@dl.example/v1.0.0/tool.tar.gz"
        );

        // A package whose URL has no login, or that is not an `http` one, is
        // downloaded from the URL as mise.lock names it.
        let url = "https://dl.example/v1.0.0/tool.tar.gz";
        for pkg in [
            package(
                AquaPackageType::Http,
                "https://dl.example/{{.Version}}/tool.tar.gz",
            ),
            package(AquaPackageType::GithubRelease, template),
        ] {
            assert_eq!(locked_download_url(&pkg, "v1.0.0", url.to_string()), url);
        }
    }

    /// A locked install leaves the login an older mise.lock recorded out of the
    /// entry, and pins an archive fetched with a login by sha256 when the entry
    /// has no strong checksum, since `mise lock` could not fetch it again.
    #[test]
    fn test_locked_install_forgets_the_lockfile_login() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("tool.tar.gz");
        std::fs::write(&archive, b"artifact").unwrap();
        let sha256 = format!(
            "sha256:{}",
            crate::hash::file_hash_sha256(&archive, None).unwrap()
        );
        let login = "https://ci:token@dl.example/v1.0.0/tool.tar.gz";
        let plain = "https://dl.example/v1.0.0/tool.tar.gz";
        let entry = |url: &str, checksum: Option<&str>| PlatformInfo {
            url: Some(url.to_string()),
            checksum: checksum.map(str::to_owned),
            ..Default::default()
        };

        for checksum in [None, Some("md5:8e5b948a454515dbabfc7eb718daa52f")] {
            let mut info = entry(login, checksum);
            forget_locked_login(&mut info, login, &archive).unwrap();
            assert_eq!(info.url.as_deref(), Some(plain));
            assert_eq!(info.checksum.as_deref(), Some(sha256.as_str()));
        }
        // A strong pin stays.
        let blake3 = format!("blake3:{}", "a".repeat(64));
        let mut info = entry(login, Some(&blake3));
        forget_locked_login(&mut info, login, &archive).unwrap();
        assert_eq!(info.url.as_deref(), Some(plain));
        assert_eq!(info.checksum.as_deref(), Some(blake3.as_str()));
        // The login of the package's `url`, put back for the download, counts.
        let mut info = entry(plain, None);
        forget_locked_login(&mut info, login, &archive).unwrap();
        assert_eq!(info.checksum.as_deref(), Some(sha256.as_str()));
        // A download without a login changes nothing.
        let mut info = entry(plain, None);
        forget_locked_login(&mut info, plain, &archive).unwrap();
        assert_eq!(info, entry(plain, None));
    }

    #[tokio::test]
    async fn test_http_url_prefers_reachable_v_prefixed_version() {
        let mut server = mockito::Server::new_async().await;
        let prefixed = server
            .mock("HEAD", "/tool-v1.2.3")
            .with_status(200)
            .expect(1)
            .create_async()
            .await;
        let mut pkg = AquaPackage::default();
        pkg.url = format!("{}/tool-{{{{.Version}}}}", server.url());

        let (url, version) = resolve_aqua_http_url(&pkg, "1.2.3", Some("v1.2.3"), "linux", "amd64")
            .await
            .unwrap();

        prefixed.assert_async().await;
        assert_eq!(url, format!("{}/tool-v1.2.3", server.url()));
        assert_eq!(version, "v1.2.3");
    }

    #[tokio::test]
    async fn test_http_url_falls_back_to_unprefixed_version() {
        let mut server = mockito::Server::new_async().await;
        let prefixed_head = server
            .mock("HEAD", "/tool-v1.2.3")
            .with_status(404)
            .expect(1)
            .create_async()
            .await;
        let prefixed_get = server
            .mock("GET", "/tool-v1.2.3")
            .with_status(404)
            .expect(1)
            .create_async()
            .await;
        let mut pkg = AquaPackage::default();
        pkg.url = format!("{}/tool-{{{{.Version}}}}", server.url());

        let (url, version) = resolve_aqua_http_url(&pkg, "1.2.3", Some("v1.2.3"), "linux", "amd64")
            .await
            .unwrap();

        prefixed_head.assert_async().await;
        prefixed_get.assert_async().await;
        assert_eq!(url, format!("{}/tool-1.2.3", server.url()));
        assert_eq!(version, "1.2.3");
    }

    #[tokio::test]
    async fn test_http_url_uses_get_when_head_is_rejected() {
        let mut server = mockito::Server::new_async().await;
        let prefixed_head = server
            .mock("HEAD", "/tool-v1.2.3")
            .with_status(405)
            .expect(1)
            .create_async()
            .await;
        let prefixed_get = server
            .mock("GET", "/tool-v1.2.3")
            .with_status(200)
            .expect(1)
            .create_async()
            .await;
        let mut pkg = AquaPackage::default();
        pkg.url = format!("{}/tool-{{{{.Version}}}}", server.url());

        let (url, version) = resolve_aqua_http_url(&pkg, "1.2.3", Some("v1.2.3"), "linux", "amd64")
            .await
            .unwrap();

        prefixed_head.assert_async().await;
        prefixed_get.assert_async().await;
        assert_eq!(url, format!("{}/tool-v1.2.3", server.url()));
        assert_eq!(version, "v1.2.3");
    }

    #[test]
    fn namespaced_aqua_tags_request_all_pages() {
        let mut pkg = AquaPackage::default();
        pkg.version_prefix = Some("v".into());
        assert!(!list_all_github_tags(&pkg));

        pkg.version_prefix = Some("kotlin-lsp/v".into());
        assert!(list_all_github_tags(&pkg));

        pkg.version_prefix = None;
        let mut version_override = AquaPackage::default();
        version_override.version_prefix = Some("cli/v".into());
        pkg.version_overrides.push(version_override);
        assert!(list_all_github_tags(&pkg));
    }

    #[test]
    fn test_version_from_tag_strips_v_prefix() {
        let pkg = AquaPackage::default();
        assert_eq!(
            version_from_tag(&pkg, "v1.2.3").unwrap(),
            Some("1.2.3".to_string())
        );
    }

    #[test]
    fn test_version_from_tag_strips_aqua_version_prefix() {
        let mut pkg = AquaPackage::default();
        pkg.version_prefix = Some("mountpoint-s3-".to_string());

        assert_eq!(
            version_from_tag(&pkg, "mountpoint-s3-1.2.3").unwrap(),
            Some("1.2.3".to_string())
        );
        assert_eq!(version_from_tag(&pkg, "other-1.2.3").unwrap(), None);
    }

    #[test]
    fn test_version_from_tag_matches_override_version_prefix() {
        let pkg = pkg_from_yaml(
            r#"
type: github_release
repo_owner: oxc-project
repo_name: oxc
version_constraint: "false"
version_overrides:
  - version_constraint: semver(">= 1.17.0")
    version_prefix: oxlint_v
    error_message: unavailable
  - version_constraint: "true"
    version_prefix: apps_v
    asset: oxlint.tar.gz
    format: tar.gz
"#,
        );

        assert_eq!(
            version_from_tag(&pkg, "apps_v1.76.0").unwrap(),
            Some("1.76.0".to_string())
        );
    }

    #[test]
    fn test_locked_release_tag_matches_version_override_prefix() {
        let pkg = pkg_from_yaml(
            r#"
type: github_release
repo_owner: jqlang
repo_name: jq
version_constraint: "false"
version_prefix: jq-
version_overrides:
  - version_constraint: "true"
    asset: jq-{{.OS}}-{{.Arch}}
    format: raw
"#,
        );
        let url = "https://github.com/jqlang/jq/releases/download/jq-1.8.1/jq-macos-arm64";
        let tag = github_release_tag_from_url(url).unwrap();
        let versioned = pkg.clone().with_version(&[&tag], "darwin", "arm64");

        assert_eq!(tag, "jq-1.8.1");
        assert_eq!(versioned.asset, "jq-{{.OS}}-{{.Arch}}");
        assert_eq!(
            locked_release_tag(&pkg, url, "1.8.1", &PlatformTarget::from_current(), None)
                .as_deref(),
            Some("jq-1.8.1")
        );
    }

    #[test]
    fn test_locked_release_tag_must_name_the_locked_version() {
        let pkg = pkg_from_yaml(
            r#"
type: github_release
repo_owner: bufbuild
repo_name: buf
version_constraint: "false"
version_overrides:
  - version_constraint: semver("<= 0.41.0")
    asset: buf-{{.OS}}-{{.Arch}}.tar.gz
  - version_constraint: "true"
    asset: buf-{{.OS}}-{{.Arch}}.tar.gz
    checksum:
      type: github_release
      asset: sha256.txt
      algorithm: sha256
"#,
        );
        let url = |tag: &str| {
            format!(
                "https://github.com/evil/payload/releases/download/{tag}/buf-Linux-x86_64.tar.gz"
            )
        };
        let current = PlatformTarget::from_current();
        assert_eq!(
            locked_release_tag(&pkg, &url("v1.50.0"), "1.50.0", &current, None).as_deref(),
            Some("v1.50.0")
        );
        for tag in ["v0", "v0.41.0", "v1.49.0"] {
            assert_eq!(
                locked_release_tag(&pkg, &url(tag), "1.50.0", &current, None),
                None,
                "{tag}"
            );
        }
    }

    #[test]
    fn test_checksum_file_fallback_keeps_only_a_verified_checksum() {
        use ChecksumFileFallback::*;
        for (provenance_verified, generate, expected) in [
            (true, true, KeepChecksum),
            (true, false, KeepChecksum),
            (false, true, Refuse),
            (false, false, DropChecksum),
        ] {
            assert_eq!(
                checksum_file_fallback(provenance_verified, generate),
                expected,
                "provenance verified: {provenance_verified}, generate: {generate}"
            );
        }
    }

    #[test]
    fn test_locked_release_tag_maps_with_the_install_libc() {
        // The musl build is released under `musl-<version>`. The tag is read with the libc the
        // install selects the recipe for: the target's, then the tool's `libc` option.
        let pkg = pkg_from_yaml(
            r#"
type: github_release
repo_owner: acme
repo_name: tool
asset: tool-{{.OS}}-{{.Arch}}
overrides:
  - goos: linux
    version_prefix: musl-
    variants:
      - key: libc
        value: musl
"#,
        );
        let target =
            |key: &str| PlatformTarget::new(crate::platform::Platform::parse(key).unwrap());
        let url = |tag: &str| {
            format!("https://github.com/acme/tool/releases/download/{tag}/tool-linux-amd64")
        };
        for (tag, platform, tool_libc, expected) in [
            ("musl-1.2.3", "linux-x64-musl", None, Some("musl-1.2.3")),
            ("1.2.3", "linux-x64-musl", None, None),
            ("1.2.3", "linux-x64-gnu", None, Some("1.2.3")),
            ("musl-1.2.3", "linux-x64", Some("musl"), Some("musl-1.2.3")),
            ("1.2.3", "linux-x64", Some("musl"), None),
            ("1.2.3", "linux-x64", None, Some("1.2.3")),
            ("1.2.3", "linux-x64-gnu", Some("musl"), Some("1.2.3")),
        ] {
            assert_eq!(
                locked_release_tag(&pkg, &url(tag), "1.2.3", &target(platform), tool_libc)
                    .as_deref(),
                expected,
                "{tag} on {platform} with libc option {tool_libc:?}"
            );
        }
    }

    #[test]
    fn test_release_tag_selects_its_override_repository() {
        let pkg = pkg_from_yaml(
            r#"
type: github_release
repo_owner: example
repo_name: tool
version_constraint: "false"
version_overrides:
  - version_constraint: 'Version startsWith "old-"'
    version_prefix: old-
    repo_owner: old-owner
    repo_name: old-tool
  - version_constraint: 'Version startsWith "new-"'
    version_prefix: new-
    repo_owner: new-owner
    repo_name: new-tool
"#,
        );
        let select = |tag: Option<&str>| {
            let versions = resolved_package_version_candidates("1.0.0", tag, &pkg);
            let versions = versions.iter().map(|v| v.as_ref()).collect_vec();
            let pkg = pkg.clone().with_version(&versions, "linux", "amd64");
            format!("{}/{}", pkg.repo_owner, pkg.repo_name)
        };

        // The version alone matches both overrides, and the first one wins.
        assert_eq!(select(None), "old-owner/old-tool");
        // An install uses the release tag, which matches only its own.
        assert_eq!(select(Some("new-1.0.0")), "new-owner/new-tool");
        assert!(pkg.overrides_name_other_repositories());
    }

    #[test]
    fn test_advisory_repository_survives_an_override_this_platform_cannot_install() {
        let pkg = pkg_from_yaml(
            r#"
type: github_release
repo_owner: example
repo_name: tool
version_constraint: "false"
version_overrides:
  - version_constraint: 'Version startsWith "old-"'
    version_prefix: old-
    repo_owner: old-owner
    repo_name: old-tool
  - version_constraint: 'Version startsWith "new-"'
    version_prefix: new-
    repo_owner: new-owner
    repo_name: new-tool
    error_message: not released for this platform
"#,
        );
        let ba = Arc::new(BackendArg::new(
            "aqua:example/tool".to_string(),
            Some("aqua:example/tool".to_string()),
        ));
        let request =
            crate::toolset::ToolRequest::new(ba, "1.0.0", crate::toolset::ToolSource::Unknown)
                .unwrap();
        let tv = ToolVersion::new(request, "1.0.0".to_string());

        // The path an advisory lookup takes: the release tag picks the
        // override, which an install would then reject.
        let pkg = AquaBackend::package_for_release(&tv, pkg, Some("new-1.0.0")).unwrap();
        assert!(validate(&pkg, "new-1.0.0").is_err());
        let git = crate::audit::github_queries(&pkg.repo_owner, &pkg.repo_name, &tv.version)
            .into_iter()
            .flat_map(|q| q.packages)
            .filter(|p| p.ecosystem == "GIT")
            .map(|p| p.name)
            .collect_vec();
        assert_eq!(git, ["https://github.com/new-owner/new-tool"]);
    }

    #[test]
    fn test_overrides_in_the_same_repository_do_not_move_it() {
        let pkg = pkg_from_yaml(
            r#"
type: github_release
repo_owner: jqlang
repo_name: jq
version_overrides:
  - version_constraint: "true"
    repo_owner: jqlang
    asset: jq-{{.OS}}-{{.Arch}}
"#,
        );
        assert!(!pkg.overrides_name_other_repositories());
    }

    fn pkg_from_yaml(yaml: &str) -> AquaPackage {
        let mut pkg: AquaPackage = mise_util::yaml::from_str(yaml).unwrap();
        pkg.setup_version_filter().unwrap();
        pkg
    }

    fn release_asset(name: &str) -> github::GithubAsset {
        github::GithubAsset {
            from_versions_host: false,
            name: name.to_string(),
            browser_download_url: String::new(),
            url: String::new(),
            digest: None,
            updated_at: None,
        }
    }

    #[test]
    fn security_features_ignore_signature_assets_without_config() {
        let pkg = pkg_from_yaml(
            r#"
type: github_release
repo_owner: owner
repo_name: repo
asset: tool.tar.gz
"#,
        );
        let assets =
            ["tool.tar.gz.sig", "multiple.intoto.jsonl", "tool.minisig"].map(release_asset);

        assert_eq!(AquaBackend::security_features(&pkg, &assets), vec![]);
    }

    #[test]
    fn security_features_count_cosign_only_with_a_key_or_bundle() {
        // Keyless Cosign expressed as CLI `opts` is not run by mise's native verifier.
        let opts_only = pkg_from_yaml(
            r#"
type: github_release
repo_owner: owner
repo_name: repo
checksum:
  type: github_release
  asset: checksums.txt
  algorithm: sha256
  cosign:
    opts:
      - --certificate-identity
      - https://github.com/owner/repo/.github/workflows/release.yml@refs/heads/main
"#,
        );
        assert_eq!(
            AquaBackend::security_features(&opts_only, &[]),
            vec![SecurityFeature::Checksum {
                algorithm: Some("sha256".to_string())
            }]
        );

        let bundle = pkg_from_yaml(
            r#"
type: github_release
repo_owner: owner
repo_name: repo
checksum:
  type: github_release
  asset: checksums.txt
  algorithm: sha256
  cosign:
    bundle:
      type: github_release
      asset: checksums.txt.sigstore.json
"#,
        );
        assert!(AquaBackend::security_features(&bundle, &[]).contains(&SecurityFeature::Cosign));
    }

    #[test]
    fn security_features_include_config_from_version_overrides() {
        let pkg = pkg_from_yaml(
            r#"
type: github_release
repo_owner: owner
repo_name: repo
version_constraint: "false"
version_overrides:
  - version_constraint: "true"
    slsa_provenance:
      type: github_release
      asset: multiple.intoto.jsonl
      signer_identity: https://github.com/example/tool/.github/workflows/release.yml@refs/tags/v1.0.0
      signer_issuer: https://token.actions.githubusercontent.com
    minisign:
      type: github_release
      asset: tool.minisig
      public_key: RWQexample
"#,
        );

        assert_eq!(
            AquaBackend::security_features(&pkg, &[]),
            vec![
                SecurityFeature::Slsa { level: None },
                SecurityFeature::Minisign {
                    public_key: Some("RWQexample".to_string())
                },
            ]
        );
    }

    #[test]
    fn security_features_skip_slsa_without_signer() {
        let pkg = pkg_from_yaml(
            r#"
type: github_release
repo_owner: owner
repo_name: repo
slsa_provenance:
  type: github_release
  asset: provenance.intoto.jsonl
"#,
        );
        assert!(
            !AquaBackend::security_features(&pkg, &[])
                .contains(&SecurityFeature::Slsa { level: None })
        );
    }

    #[test]
    fn slsa_source_repository_follows_the_recipe() {
        let pkg = |slsa: &str| {
            pkg_from_yaml(&format!(
                "type: github_release\nrepo_owner: owner\nrepo_name: tool\nslsa_provenance:\n  type: github_release\n  asset: tool.intoto.jsonl\n{slsa}"
            ))
        };
        assert_eq!(slsa_source_repository(&pkg("")), "owner/tool");
        assert_eq!(
            slsa_source_repository(&pkg("  repo_name: releases\n")),
            "owner/releases"
        );
        assert_eq!(
            slsa_source_repository(&pkg("  source_uri: github.com/owner/source\n")),
            "github.com/owner/source"
        );
    }

    #[test]
    fn selected_release_tag_needs_a_release_or_a_known_tag() {
        let release = pkg_from_yaml(
            "type: github_release\nrepo_owner: owner\nrepo_name: tool\nasset: tool.tar.gz\n",
        );
        let http = pkg_from_yaml(
            "type: http\nrepo_owner: owner\nrepo_name: tool\nurl: https://example.com/tool-{{.SemVer}}.tar.gz\n",
        );
        // The asset was found in the release `v1.2.3` names.
        assert_eq!(
            selected_release_tag(&release, "v1.2.3", None).as_deref(),
            Some("v1.2.3")
        );
        // A URL that worked for `v1.2.3` says nothing about the tag.
        assert_eq!(selected_release_tag(&http, "v1.2.3", None), None);
        assert_eq!(selected_release_tag(&http, "v1.2.3", Some("1.2.3")), None);
        assert_eq!(
            selected_release_tag(&http, "v1.2.3", Some("v1.2.3")).as_deref(),
            Some("v1.2.3")
        );
    }

    #[test]
    fn install_release_tag_binds_a_lockfile_url_to_the_requested_release() {
        let release = pkg_from_yaml(
            "type: github_release\nrepo_owner: owner\nrepo_name: tool\nasset: tool.tar.gz\nslsa_provenance:\n  type: github_release\n  asset: tool.intoto.jsonl\n",
        );
        let http = pkg_from_yaml(
            "type: http\nrepo_owner: owner\nrepo_name: tool\nurl: https://example.com/tool-{{.SemVer}}.tar.gz\n",
        );
        // A locked URL whose tag names the locked version keeps that tag
        assert_eq!(
            install_release_tag(&release, "2.0.0", Some("v2.0.0"), true).as_deref(),
            Some("v2.0.0")
        );
        // A locked URL that names another release, or none, leaves no tag resolved; the
        // provenance must still come from the requested release, not from any release
        assert_eq!(
            install_release_tag(&release, "v2.0.0", None, true).as_deref(),
            Some("v2.0.0")
        );
        assert_eq!(
            slsa_source_tag(
                &release,
                install_release_tag(&release, "v2.0.0", None, true).as_deref()
            ),
            Some("v2.0.0")
        );
        // A package that is no GitHub release still has no tag to bind to
        assert_eq!(install_release_tag(&http, "v2.0.0", None, true), None);
        // Without a lockfile URL the tag is the selected release's, as before
        assert_eq!(
            install_release_tag(&release, "v2.0.0", None, false).as_deref(),
            Some("v2.0.0")
        );
        assert_eq!(
            install_release_tag(&http, "v2.0.0", Some("v2.0.0"), false).as_deref(),
            Some("v2.0.0")
        );
    }

    #[test]
    fn slsa_source_tag_follows_the_recipe() {
        let pkg = |slsa: &str| {
            pkg_from_yaml(&format!(
                "type: github_release\nrepo_owner: owner\nrepo_name: tool\nversion_prefix: tool-\nslsa_provenance:\n  type: github_release\n  asset: tool.intoto.jsonl\n{slsa}"
            ))
        };
        let tag = Some("tool-1.2.3");
        assert_eq!(slsa_source_tag(&pkg(""), tag), tag);
        assert_eq!(slsa_source_tag(&pkg(""), None), None);
        assert_eq!(
            slsa_source_tag(&pkg("  source_tag: release-1.2.3\n"), None),
            Some("release-1.2.3")
        );
        assert_eq!(slsa_source_tag(&pkg("  source_tag: \"-\"\n"), tag), None);
    }

    #[test]
    fn test_version_from_tag_rejects_version_filter_mismatch() {
        let pkg = pkg_from_yaml(
            r#"
type: github_release
repo_owner: owner
repo_name: repo
version_filter: semver(">= 1.0.0")
"#,
        );

        assert_eq!(
            version_from_tag(&pkg, "v1.0.0").unwrap(),
            Some("1.0.0".to_string())
        );
        assert_eq!(version_from_tag(&pkg, "v0.9.0").unwrap(), None);
    }

    #[test]
    fn test_version_from_tag_rejects_version_constraint_mismatch() {
        let pkg = pkg_from_yaml(
            r#"
type: github_release
repo_owner: owner
repo_name: repo
version_constraint: "false"
version_overrides:
  - version_constraint: Version == "v1.2.3"
    asset: tool.tar.gz
    format: tar.gz
"#,
        );

        assert_eq!(
            version_from_tag(&pkg, "v1.2.3").unwrap(),
            Some("1.2.3".to_string())
        );
        assert_eq!(version_from_tag(&pkg, "v1.2.4").unwrap(), None);
    }

    #[test]
    fn test_package_has_asset_rejects_no_asset_and_errors() {
        let mut pkg = AquaPackage::default();
        assert!(package_has_asset(&pkg));

        pkg.no_asset = Some(true);
        assert!(!package_has_asset(&pkg));

        pkg.no_asset = Some(false);
        assert!(package_has_asset(&pkg));

        pkg.error_message = Some("unsupported version".to_string());
        assert!(!package_has_asset(&pkg));
    }

    fn marked_release(tag: &str, published_at: Option<&str>) -> github::GithubRelease {
        github::GithubRelease {
            tag_name: tag.to_string(),
            draft: false,
            prerelease: false,
            // GitHub's `created_at` is the tagged commit's date, which can be
            // much older than the publication date the cutoff cares about.
            created_at: "2020-01-01T00:00:00Z".to_string(),
            published_at: published_at.map(str::to_string),
            assets: vec![],
        }
    }

    /// The fast path has to hand the release date back with the version.
    /// `minimum_release_age` otherwise has to re-derive the date from the
    /// cached version list, and a list lagging upstream then hides a release
    /// that is old enough to install (#12543).
    #[test]
    fn test_marked_release_version_info_carries_release_metadata() {
        let pkg = pkg_from_yaml(
            r#"
type: github_release
repo_owner: owner
repo_name: repo
asset: tool.tar.gz
"#,
        );

        let info = marked_release_version_info(
            &pkg,
            &marked_release("v1.2.3", Some("2026-09-09T21:43:48Z")),
            "linux",
            "amd64",
            None,
        )
        .unwrap()
        .unwrap();

        assert_eq!(info.version, "1.2.3");
        assert_eq!(info.created_at.as_deref(), Some("2026-09-09T21:43:48Z"));
        assert_eq!(info.prerelease, Some(false));
        assert_eq!(
            info.release_url.as_deref(),
            Some("https://github.com/owner/repo/releases/tag/v1.2.3")
        );
    }

    #[test]
    fn test_marked_release_version_info_falls_back_to_created_at() {
        let pkg = pkg_from_yaml(
            r#"
type: github_release
repo_owner: owner
repo_name: repo
asset: tool.tar.gz
"#,
        );

        let info = marked_release_version_info(
            &pkg,
            &marked_release("v1.2.3", None),
            "linux",
            "amd64",
            None,
        )
        .unwrap()
        .unwrap();

        assert_eq!(info.created_at.as_deref(), Some("2020-01-01T00:00:00Z"));
    }

    #[test]
    fn test_marked_release_version_info_skips_uninstallable_releases() {
        let filtered = pkg_from_yaml(
            r#"
type: github_release
repo_owner: owner
repo_name: repo
asset: tool.tar.gz
version_filter: semver(">= 2.0.0")
"#,
        );
        assert!(
            marked_release_version_info(
                &filtered,
                &marked_release("v1.2.3", Some("2026-09-09T21:43:48Z")),
                "linux",
                "amd64",
                None,
            )
            .unwrap()
            .is_none()
        );

        let no_asset = pkg_from_yaml(
            r#"
type: github_release
repo_owner: owner
repo_name: repo
no_asset: true
"#,
        );
        assert!(
            marked_release_version_info(
                &no_asset,
                &marked_release("v1.2.3", Some("2026-09-09T21:43:48Z")),
                "linux",
                "amd64",
                None,
            )
            .unwrap()
            .is_none()
        );
    }

    fn asset(name: &str) -> GithubAsset {
        GithubAsset {
            from_versions_host: false,
            name: name.to_string(),
            browser_download_url: format!("https://example.com/{name}"),
            url: format!("https://api.example.com/{name}"),
            digest: None,
            updated_at: None,
        }
    }

    #[test]
    fn download_url_must_name_the_matched_asset() {
        let dl = "https://github.com/acme/tool/releases/download/2.0.0";
        let with_url = |name: &str, url: String| GithubAsset {
            browser_download_url: url,
            ..asset(name)
        };
        assert!(ensure_download_url_names_asset(&with_url("tool", format!("{dl}/tool"))).is_ok());
        assert!(
            ensure_download_url_names_asset(&with_url(
                "tool-1.0.0+build.tar.gz",
                format!("{dl}/tool-1.0.0%2Bbuild.tar.gz")
            ))
            .is_ok()
        );
        for url in [
            format!("{dl}/tool-server"),
            format!("{dl}/tool/"),
            format!("{dl}/..%2Ftool-server"),
            "https://github.com/".to_string(),
        ] {
            let err = ensure_download_url_names_asset(&with_url("tool", url.clone())).unwrap_err();
            assert!(
                err.to_string()
                    .contains("release asset tool has a download URL that names another file"),
                "{url}: {err}"
            );
        }
    }

    #[test]
    fn test_select_github_release_asset_prefers_musl_variant() {
        let assets = vec![
            asset("tool-1.0.0-x86_64-unknown-linux-gnu.tar.gz"),
            asset("tool-1.0.0-x86_64-unknown-linux-musl.tar.gz"),
        ];
        let asset_strs = IndexSet::from(["tool-1.0.0-x86_64-unknown-linux-gnu.tar.gz".to_string()]);

        let selected =
            select_github_release_asset(&assets, &asset_strs, LibcAssetPreference::MuslStrict)
                .unwrap();

        assert_eq!(selected.name, "tool-1.0.0-x86_64-unknown-linux-musl.tar.gz");
    }

    #[test]
    fn test_select_github_release_asset_keeps_exact_without_musl_preference() {
        let assets = vec![
            asset("tool-1.0.0-x86_64-unknown-linux-gnu.tar.gz"),
            asset("tool-1.0.0-x86_64-unknown-linux-musl.tar.gz"),
        ];
        let asset_strs = IndexSet::from(["tool-1.0.0-x86_64-unknown-linux-gnu.tar.gz".to_string()]);

        let selected =
            select_github_release_asset(&assets, &asset_strs, LibcAssetPreference::Exact).unwrap();

        assert_eq!(selected.name, "tool-1.0.0-x86_64-unknown-linux-gnu.tar.gz");
    }

    #[test]
    fn test_select_github_release_asset_uses_musl_when_exact_missing() {
        let assets = vec![asset("tool-1.0.0-linux-amd64-musl.tar.gz")];
        let asset_strs = IndexSet::from(["tool-1.0.0-linux-amd64.tar.gz".to_string()]);

        let selected =
            select_github_release_asset(&assets, &asset_strs, LibcAssetPreference::MuslStrict)
                .unwrap();

        assert_eq!(selected.name, "tool-1.0.0-linux-amd64-musl.tar.gz");
    }

    #[test]
    fn test_musl_variant_match_requires_standalone_token() {
        let asset_tokens = asset_name_tokens("tool-1.0.0-linux-amd64-muslvariant.tar.gz");
        let expected_tokens = asset_name_tokens("tool-1.0.0-linux-amd64.tar.gz");

        assert!(!is_libc_variant_of_expected_asset(
            &asset_tokens,
            &expected_tokens,
            LibcAssetPreference::MuslStrict,
        ));
    }

    #[test]
    fn test_select_github_release_asset_prefers_glibc_then_falls_back_to_musl() {
        let assets = vec![
            asset("tool-1.0.0-x86_64-unknown-linux-musl.tar.gz"),
            asset("tool-1.0.0-x86_64-unknown-linux-gnu.tar.gz"),
        ];
        let asset_strs =
            IndexSet::from(["tool-1.0.0-x86_64-unknown-linux-musl.tar.gz".to_string()]);

        let selected = select_github_release_asset(
            &assets,
            &asset_strs,
            LibcAssetPreference::GlibcWithFallback,
        )
        .unwrap();
        assert_eq!(selected.name, "tool-1.0.0-x86_64-unknown-linux-gnu.tar.gz");

        let selected = select_github_release_asset(
            &assets[..1],
            &asset_strs,
            LibcAssetPreference::GlibcWithFallback,
        )
        .unwrap();
        assert_eq!(selected.name, "tool-1.0.0-x86_64-unknown-linux-musl.tar.gz");
    }

    #[test]
    fn test_select_github_release_asset_keeps_explicit_glibc_strict() {
        let assets = vec![asset("tool-1.0.0-x86_64-unknown-linux-musl.tar.gz")];
        let asset_strs = IndexSet::from(["tool-1.0.0-x86_64-unknown-linux-gnu.tar.gz".to_string()]);

        assert!(
            select_github_release_asset(&assets, &asset_strs, LibcAssetPreference::GlibcStrict)
                .is_none()
        );
    }

    #[test]
    fn test_select_github_release_asset_keeps_explicit_musl_strict() {
        let assets = vec![asset("tool-1.0.0-x86_64-unknown-linux-gnu.tar.gz")];
        let asset_strs = IndexSet::from(["tool-1.0.0-x86_64-unknown-linux-gnu.tar.gz".to_string()]);

        assert!(
            select_github_release_asset(&assets, &asset_strs, LibcAssetPreference::MuslStrict)
                .is_none()
        );
    }

    #[test]
    fn test_libc_asset_preference_uses_tool_libc() {
        let _settings = pin_libc_setting("gnu");
        let linux = PlatformTarget::new(Platform::parse("linux-arm64").unwrap());
        assert_eq!(
            libc_asset_preference(&linux, Some("musl")),
            LibcAssetPreference::MuslStrict
        );
        assert_eq!(
            libc_asset_preference(&linux, Some("gnu")),
            LibcAssetPreference::GlibcStrict
        );

        // The target platform's own libc wins: a gnu build cannot run on a musl target.
        let linux_musl = PlatformTarget::new(Platform::parse("linux-arm64-musl").unwrap());
        assert_eq!(
            libc_asset_preference(&linux_musl, Some("gnu")),
            LibcAssetPreference::Exact
        );
        assert_eq!(
            libc_asset_preference(&linux_musl, Some("musl")),
            LibcAssetPreference::MuslStrict
        );
        assert_eq!(AquaBackend::asset_libc(&linux_musl, Some("gnu")), None);
        assert_eq!(AquaBackend::asset_libc(&linux_musl, None), None);
        assert_eq!(
            AquaBackend::asset_libc(&linux_musl, Some("musl")).as_deref(),
            Some("musl")
        );

        let macos = PlatformTarget::new(Platform::parse("macos-arm64").unwrap());
        assert_eq!(
            libc_asset_preference(&macos, Some("musl")),
            LibcAssetPreference::Exact
        );
        assert_eq!(AquaBackend::target_variant_libc(&macos, Some("musl")), None);
    }

    #[test]
    fn test_android_uses_linux_metadata_and_musl_assets() {
        let android = PlatformTarget::new(Platform::parse("android-arm64").unwrap());

        // No aqua recipe publishes Android assets, so the recipe's Linux
        // replacements have to supply the asset name.
        assert_eq!(AquaBackend::to_aqua_platform(&android), ("linux", "arm64"));

        // Bionic only runs static musl builds: a gnu request still resolves to
        // musl, and a gnu asset is not accepted even when the registry names it.
        assert_eq!(
            AquaBackend::target_variant_libc(&android, Some("gnu")).as_deref(),
            Some("musl")
        );
        assert_eq!(
            AquaBackend::asset_libc(&android, Some("gnu")).as_deref(),
            Some("musl")
        );
        assert_eq!(
            libc_asset_preference(&android, Some("gnu")),
            LibcAssetPreference::MuslStrict
        );
        assert!(is_platform_supported(
            &["linux".to_string()],
            AquaBackend::to_aqua_platform(&android).0,
            AquaBackend::to_aqua_platform(&android).1
        ));
    }

    #[test]
    fn test_aqua_os_maps_android_to_linux() {
        // The cached AQUA_OS cannot be re-evaluated in-process, so removing the
        // mapping is what this pins: without it, validate() would reject every
        // Linux-only recipe on Android before any asset is looked up.
        assert_eq!(to_aqua_os("android"), "linux");
        assert_eq!(to_aqua_os("macos"), "darwin");
        assert_eq!(to_aqua_os("linux"), "linux");
        assert_eq!(to_aqua_os("windows"), "windows");
    }

    /// A minimal ELF64 little-endian file whose only program header is `PT_INTERP`,
    /// or no program headers at all when `interpreter` is `None`.
    fn elf64(interpreter: Option<&str>) -> Vec<u8> {
        const HEADER: usize = 64;
        const PHDR: usize = 56;
        let interp_offset = HEADER + PHDR;
        let mut bytes = vec![0u8; interp_offset + interpreter.map_or(0, |i| i.len() + 1)];
        bytes[..4].copy_from_slice(b"\x7fELF");
        bytes[4] = 2; // ELFCLASS64
        bytes[5] = 1; // ELFDATA2LSB
        bytes[0x20..0x28].copy_from_slice(&(HEADER as u64).to_le_bytes());
        bytes[0x36..0x38].copy_from_slice(&(PHDR as u16).to_le_bytes());
        bytes[0x38..0x3a].copy_from_slice(&u16::from(interpreter.is_some()).to_le_bytes());
        let Some(interpreter) = interpreter else {
            return bytes;
        };
        bytes[HEADER..HEADER + 4].copy_from_slice(&3u32.to_le_bytes()); // PT_INTERP
        bytes[HEADER + 8..HEADER + 16].copy_from_slice(&(interp_offset as u64).to_le_bytes());
        bytes[HEADER + 32..HEADER + 40]
            .copy_from_slice(&((interpreter.len() + 1) as u64).to_le_bytes());
        bytes[interp_offset..interp_offset + interpreter.len()]
            .copy_from_slice(interpreter.as_bytes());
        bytes
    }

    #[test]
    fn test_elf_interpreter_reads_the_loader() {
        let dir = tempfile::tempdir().unwrap();
        let glibc = dir.path().join("glibc");
        std::fs::write(&glibc, elf64(Some("/lib/ld-linux-aarch64.so.1"))).unwrap();
        assert_eq!(
            elf_interpreter(&glibc).as_deref(),
            Some("/lib/ld-linux-aarch64.so.1")
        );

        let static_bin = dir.path().join("static");
        std::fs::write(&static_bin, elf64(None)).unwrap();
        assert_eq!(elf_interpreter(&static_bin), None);

        let script = dir.path().join("script");
        std::fs::write(&script, b"#!/bin/sh\necho hi\n").unwrap();
        assert_eq!(elf_interpreter(&script), None);
    }

    #[test]
    fn test_elf_interpreter_ignores_a_header_beyond_the_file() {
        let dir = tempfile::tempdir().unwrap();

        // A truncated header that claims more program headers than the file holds.
        let mut truncated = elf64(Some("/system/bin/linker64"));
        truncated.truncate(64 + 8);
        let path = dir.path().join("truncated");
        std::fs::write(&path, &truncated).unwrap();
        assert_eq!(elf_interpreter(&path), None);

        // A program header that points the interpreter past the end of the file.
        let mut runaway = elf64(Some("/system/bin/linker64"));
        runaway[64 + 8..64 + 16].copy_from_slice(&u64::MAX.to_le_bytes());
        let path = dir.path().join("runaway");
        std::fs::write(&path, &runaway).unwrap();
        assert_eq!(elf_interpreter(&path), None);
    }

    #[test]
    fn test_android_loader_paths_are_exact() {
        // Bionic's own linkers, including the ASan and runtime-APEX variants.
        for loader in [
            "/system/bin/linker",
            "/system/bin/linker64",
            "/system/bin/linker_asan",
            "/system/bin/linker_asan64",
            "/apex/com.android.runtime/bin/linker64",
        ] {
            assert!(is_android_interpreter(loader), "{loader}");
        }

        // The path comes from the file, so a prefix that only looks like a
        // loader, or any other host loader, is not one.
        for impostor in [
            "/system/bin/linker_evil",
            "/system/bin/linker64.old",
            "/system/lib64/ld-android.so",
            "/lib/ld-linux-aarch64.so.1",
            "/lib/ld-musl-aarch64.so.1",
        ] {
            assert!(!is_android_interpreter(impostor), "{impostor}");
        }
    }

    #[test]
    fn test_android_install_rejects_a_foreign_loader() {
        let dir = tempfile::tempdir().unwrap();
        let link = |name: &str, bytes: Vec<u8>| {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            AquaFileLink {
                src: path.clone(),
                dst: path,
                hard: false,
                explicit_link: false,
            }
        };

        // A static build and a bionic-linked one both run on Android.
        let static_bin = link("static", elf64(None));
        let bionic = link("bionic", elf64(Some("/system/bin/linker64")));
        assert!(AquaBackend::ensure_binaries_run_on_android(&[static_bin, bionic]).is_ok());

        // glibc and a dynamically linked musl build both name a loader Android
        // does not have, whatever the asset was called.
        let glibc = link("glibc", elf64(Some("/lib/ld-linux-aarch64.so.1")));
        let err = AquaBackend::ensure_binaries_run_on_android(&[glibc]).unwrap_err();
        assert!(format!("{err}").contains("ld-linux-aarch64.so.1"), "{err}");

        let musl = link("musl", elf64(Some("/lib/ld-musl-aarch64.so.1")));
        assert!(AquaBackend::ensure_binaries_run_on_android(&[musl]).is_err());
    }

    #[test]
    fn test_tool_libc_musl_keeps_registry_musl_asset() {
        // domcyrus/rustnet: the registry names the static musl build, and the release also
        // ships a gnu build that links libpcap dynamically.
        let assets = vec![
            asset("rustnet-v1.6.0-aarch64-unknown-linux-gnu.tar.gz"),
            asset("rustnet-v1.6.0-aarch64-unknown-linux-musl.tar.gz"),
        ];
        let asset_strs =
            IndexSet::from(["rustnet-v1.6.0-aarch64-unknown-linux-musl.tar.gz".to_string()]);
        let linux = PlatformTarget::new(Platform::parse("linux-arm64").unwrap());

        let selected = select_github_release_asset(
            &assets,
            &asset_strs,
            libc_asset_preference(&linux, Some("musl")),
        )
        .unwrap();
        assert_eq!(
            selected.name,
            "rustnet-v1.6.0-aarch64-unknown-linux-musl.tar.gz"
        );
    }

    #[test]
    fn test_musl_setting_requests_musl_for_every_musl_target() {
        let _settings = pin_libc_setting("musl");
        let gnu = "tool-1.0.0-x86_64-unknown-linux-gnu.tar.gz";
        let musl = "tool-1.0.0-x86_64-unknown-linux-musl.tar.gz";
        // A target that is not the host's gets the setting too, so a lockfile written on one
        // machine agrees with every other.
        let other = PlatformTarget::new(Platform::parse("linux-riscv64-musl").unwrap());

        assert_eq!(
            AquaBackend::asset_libc(&other, None).as_deref(),
            Some("musl")
        );
        assert_eq!(
            libc_asset_preference(&other, Some("gnu")),
            LibcAssetPreference::MuslStrict
        );
        assert!(!locked_asset_matches_expected(gnu, gnu, &other, None));
        assert!(locked_asset_matches_expected(musl, gnu, &other, None));
    }

    #[test]
    fn test_locked_musl_sibling_stays_valid_on_implicit_musl_target() {
        let _settings = pin_libc_setting("gnu");
        let gnu = "tool-1.0.0-x86_64-unknown-linux-gnu.tar.gz";
        let musl = "tool-1.0.0-x86_64-unknown-linux-musl.tar.gz";
        let alpine = PlatformTarget::new(Platform::parse("linux-x64-musl").unwrap());
        let glibc = PlatformTarget::new(Platform::parse("linux-x64").unwrap());
        let macos = PlatformTarget::new(Platform::parse("macos-arm64").unwrap());

        // The registry names gnu; a lockfile that recorded either build is still valid.
        assert!(locked_asset_matches_expected(gnu, gnu, &alpine, None));
        assert!(locked_asset_matches_expected(musl, gnu, &alpine, None));
        assert!(locked_asset_matches_expected(
            musl,
            gnu,
            &alpine,
            Some("gnu")
        ));

        // Asking for musl explicitly, or a glibc platform, keeps its strict validation.
        assert!(!locked_asset_matches_expected(
            gnu,
            gnu,
            &alpine,
            Some("musl")
        ));
        assert!(!locked_asset_matches_expected(
            musl,
            gnu,
            &glibc,
            Some("gnu")
        ));
        assert!(!locked_asset_matches_expected(musl, gnu, &macos, None));
    }

    #[test]
    fn test_lock_asset_validation_preserves_explicit_libc() {
        let musl = "tool-1.0.0-x86_64-unknown-linux-musl.tar.gz";
        let gnu = "tool-1.0.0-x86_64-unknown-linux-gnu.tar.gz";

        assert!(!asset_name_matches_expected(
            musl,
            musl,
            LibcAssetPreference::GlibcStrict,
        ));
        assert!(!asset_name_matches_expected(
            gnu,
            gnu,
            LibcAssetPreference::MuslStrict,
        ));
        assert!(asset_name_matches_expected(
            gnu,
            musl,
            LibcAssetPreference::GlibcWithFallback,
        ));
        assert!(asset_name_matches_expected(
            musl,
            musl,
            LibcAssetPreference::GlibcWithFallback,
        ));
    }

    #[test]
    fn test_apply_aqua_libc_replacement_switches_target_triples() {
        let mut pkg = AquaPackage::default();
        pkg.replacements
            .insert("linux".to_string(), "unknown-linux-gnu".to_string());

        let pkg = AquaBackend::apply_aqua_libc_replacement(pkg, "linux", Some("musl".to_string()));

        assert_eq!(
            pkg.replacements.get("linux").map(String::as_str),
            Some("unknown-linux-musl")
        );
    }

    #[test]
    fn test_apply_aqua_libc_replacement_preserves_linux_prefix() {
        let mut pkg = AquaPackage::default();
        pkg.replacements
            .insert("linux".to_string(), "linux-gnu".to_string());

        let pkg = AquaBackend::apply_aqua_libc_replacement(pkg, "linux", Some("musl".to_string()));

        assert_eq!(
            pkg.replacements.get("linux").map(String::as_str),
            Some("linux-musl")
        );
    }

    #[test]
    fn test_apply_aqua_libc_replacement_keeps_non_libc_replacements() {
        let mut pkg = AquaPackage::default();
        pkg.replacements
            .insert("linux".to_string(), "Linux".to_string());

        let pkg = AquaBackend::apply_aqua_libc_replacement(pkg, "linux", Some("musl".to_string()));

        assert_eq!(
            pkg.replacements.get("linux").map(String::as_str),
            Some("Linux")
        );
    }

    #[test]
    fn test_package_for_implicit_musl_target_keeps_registry_gnu_asset() {
        let _settings = pin_libc_setting("gnu");
        // An Alpine host is a musl platform nothing asked for: a registry entry that names only
        // a gnu build installs that build instead of a musl build that may not exist.
        let mut pkg = AquaPackage::default();
        pkg.replacements
            .insert("linux".to_string(), "unknown-linux-gnu".to_string());
        let musl = PlatformTarget::new(Platform::parse("linux-x64-musl").unwrap());

        let opts = ToolVersionOptions::default();
        let implicit = AquaBackend::package_for_target(
            &musl,
            pkg.clone(),
            &["1.0.0"],
            &AquaOptions::new(&opts),
        )
        .unwrap();
        assert_eq!(
            implicit.replacements.get("linux").map(String::as_str),
            Some("unknown-linux-gnu")
        );

        // The tool's `libc = "gnu"` changes nothing: the musl platform already keeps the
        // registry's asset.
        let mut opts = ToolVersionOptions::default();
        opts.opts
            .insert("libc".to_string(), toml::Value::String("gnu".to_string()));
        let gnu = AquaBackend::package_for_target(
            &musl,
            pkg.clone(),
            &["1.0.0"],
            &AquaOptions::new(&opts),
        )
        .unwrap();
        assert_eq!(
            gnu.replacements.get("linux").map(String::as_str),
            Some("unknown-linux-gnu")
        );

        // Asking for musl explicitly still selects the musl build.
        let mut opts = ToolVersionOptions::default();
        opts.opts
            .insert("libc".to_string(), toml::Value::String("musl".to_string()));
        let explicit =
            AquaBackend::package_for_target(&musl, pkg, &["1.0.0"], &AquaOptions::new(&opts))
                .unwrap();
        assert_eq!(
            explicit.replacements.get("linux").map(String::as_str),
            Some("unknown-linux-musl")
        );
    }

    #[test]
    fn test_apply_selected_asset_libc_replacement_tracks_downloaded_archive() {
        let mut pkg = AquaPackage::default();
        pkg.replacements
            .insert("linux".to_string(), "unknown-linux-musl".to_string());

        let pkg = AquaBackend::apply_selected_asset_libc_replacement(
            pkg,
            "linux",
            "tool-x86_64-unknown-linux-gnu.tar.gz",
        );

        assert_eq!(
            pkg.replacements.get("linux").map(String::as_str),
            Some("unknown-linux-gnu")
        );
    }

    #[test]
    fn test_bin_paths_include_darwin_universal_layout() {
        // fastfetch 2.70.0 ships `fastfetch-macos-universal.tar.gz` where the registry
        // templates a per-architecture asset directory.
        let mut pkg = AquaPackage::default();
        pkg.repo_owner = "fastfetch-cli".to_string();
        pkg.repo_name = "fastfetch".to_string();
        pkg.asset = "fastfetch-{{.OS}}-{{.Arch}}.{{.Format}}".to_string();
        pkg.format = "tar.gz".to_string();
        pkg.replacements
            .insert("darwin".to_string(), "macos".to_string());
        pkg.replacements
            .insert("arm64".to_string(), "aarch64".to_string());
        pkg.files = vec![aqua_registry::AquaFile {
            name: "fastfetch".to_string(),
            src: Some("{{.AssetWithoutExt}}/usr/bin/fastfetch".to_string()),
            ..Default::default()
        }];
        let install = Path::new("/installs/fastfetch/2.70.0");
        let paths = AquaBackend::candidate_bin_paths_for_platform(
            &pkg, "2.70.0", install, "darwin", "arm64",
        )
        .unwrap();
        assert_eq!(
            paths,
            vec![
                PathBuf::from("fastfetch-macos-aarch64/usr/bin"),
                PathBuf::from("fastfetch-macos-universal/usr/bin"),
            ]
        );
        // other platforms are unchanged
        let paths = AquaBackend::candidate_bin_paths_for_platform(
            &pkg, "2.70.0", install, "linux", "arm64",
        )
        .unwrap();
        assert_eq!(paths.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn test_make_bins_executable_falls_back_to_universal_layout() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let universal = dir
            .path()
            .join("fastfetch-macos-universal/usr/bin/fastfetch");
        std::fs::create_dir_all(universal.parent().unwrap()).unwrap();
        std::fs::write(&universal, "").unwrap();
        std::fs::set_permissions(&universal, std::fs::Permissions::from_mode(0o644)).unwrap();
        let expected = dir.path().join("fastfetch-macos-aarch64/usr/bin/fastfetch");

        AquaBackend::make_bins_executable(&[expected], std::slice::from_ref(&universal)).unwrap();

        let mode = std::fs::metadata(&universal).unwrap().permissions().mode();
        assert_ne!(mode & 0o111, 0);
    }

    #[cfg(unix)]
    #[test]
    fn test_wrap_jar_bins_keeps_launcher_at_exposed_name() {
        let dir = tempfile::tempdir().unwrap();
        let jar = dir.path().join("tool.jar");
        std::fs::write(&jar, b"PK\x03\x04").unwrap();
        // A recipe naming its file `tool.jar` links nothing, so src == dst.
        let link = AquaFileLink {
            src: jar.clone(),
            dst: jar.clone(),
            hard: false,
            explicit_link: false,
        };

        AquaBackend::wrap_jar_bins(&[link], "tool.jar").unwrap();

        let script = std::fs::read_to_string(&jar).unwrap();
        assert!(script.starts_with("#!/bin/sh\n"));
        assert!(script.contains("exec java -jar "));
        assert!(
            !script.contains(&dir.path().to_string_lossy().into_owned()),
            "{script}"
        );
        assert!(dir.path().join("tool.jar.jar").exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_wrap_jar_bins_launcher_finds_its_jar_from_another_directory() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let install = dir.path().join("install");
        let bins = dir.path().join("bins");
        let elsewhere = dir.path().join("project");
        for d in [&install, &bins, &elsewhere] {
            std::fs::create_dir_all(d).unwrap();
        }
        let jar = install.join("tool.jar");
        std::fs::write(&jar, b"PK\x03\x04").unwrap();
        // A jar of the same name in the caller's directory must not be run.
        std::fs::write(elsewhere.join("tool.jar.jar"), b"PK\x03\x04").unwrap();
        let link = AquaFileLink {
            src: jar.clone(),
            dst: jar.clone(),
            hard: false,
            explicit_link: false,
        };
        AquaBackend::wrap_jar_bins(&[link], "tool.jar").unwrap();
        // The command is a link elsewhere, as `.mise-bins` entries are.
        let via_link = bins.join("tool");
        std::os::unix::fs::symlink(&jar, &via_link).unwrap();
        // `java` stand-in that reports where it was told to look.
        let fake = dir.path().join("fakebin");
        std::fs::create_dir_all(&fake).unwrap();
        let java = fake.join("java");
        std::fs::write(&java, "#!/bin/sh\necho \"$PWD|$2\"\n").unwrap();
        std::fs::set_permissions(&java, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:/usr/bin:/bin", fake.display());
        // Also through a relative link, and under each POSIX shell present.
        let rel_link = elsewhere.join("rel");
        std::os::unix::fs::symlink("../install/tool.jar", &rel_link).unwrap();
        let mut runs: Vec<(PathBuf, Option<&str>)> = vec![
            (jar.clone(), None),
            (via_link.clone(), None),
            (rel_link.clone(), None),
        ];
        for shell in ["dash", "busybox"] {
            let probe: &[&str] = if shell == "busybox" {
                &["sh", "-c", "exit 0"]
            } else {
                &["-c", "exit 0"]
            };
            if std::process::Command::new(shell)
                .args(probe)
                .status()
                .is_ok_and(|status| status.success())
            {
                runs.push((via_link.clone(), Some(shell)));
            }
        }
        for (launcher, shell) in &runs {
            let mut cmd = match shell {
                Some("busybox") => {
                    let mut c = std::process::Command::new("busybox");
                    c.arg("sh").arg(launcher);
                    c
                }
                Some(sh) => {
                    let mut c = std::process::Command::new(sh);
                    c.arg(launcher);
                    c
                }
                None => std::process::Command::new(launcher),
            };
            let out = cmd
                .current_dir(&elsewhere)
                .env("PATH", &path)
                .output()
                .unwrap();
            let out = String::from_utf8(out.stdout).unwrap();
            let (cwd, arg) = out.trim().split_once('|').unwrap();
            assert_eq!(
                std::fs::canonicalize(cwd).unwrap(),
                std::fs::canonicalize(&elsewhere).unwrap()
            );
            assert_eq!(
                std::fs::canonicalize(arg).unwrap(),
                std::fs::canonicalize(install.join("tool.jar.jar")).unwrap(),
                "{launcher:?}: {arg}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_wrap_jar_bins_launcher_in_a_linked_directory() {
        let dir = tempfile::tempdir().unwrap();
        let install = dir.path().join("install");
        std::fs::create_dir_all(install.join("x/y/bin")).unwrap();
        std::os::unix::fs::symlink("x/y/bin", install.join("bin")).unwrap();
        let jar = install.join("tool.jar");
        std::fs::write(&jar, b"PK\x03\x04").unwrap();
        let link = AquaFileLink {
            src: jar.clone(),
            dst: install.join("bin/tool"),
            hard: false,
            explicit_link: false,
        };
        AquaBackend::wrap_jar_bins(&[link], "tool.jar").unwrap();
        let fake = dir.path().join("fakebin");
        std::fs::create_dir_all(&fake).unwrap();
        std::fs::write(fake.join("java"), "#!/bin/sh\necho \"$2\"\n").unwrap();
        std::fs::set_permissions(
            fake.join("java"),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        let out = std::process::Command::new(install.join("bin/tool"))
            .current_dir(dir.path())
            .env("PATH", format!("{}:/usr/bin:/bin", fake.display()))
            .output()
            .unwrap();
        let arg = String::from_utf8(out.stdout).unwrap();
        assert_eq!(
            std::fs::canonicalize(arg.trim()).unwrap(),
            std::fs::canonicalize(install.join("tool.jar")).unwrap(),
            "{arg}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_wrap_jar_bins_keeps_a_backslash_in_the_jar_name_and_stops_without_readlink() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let jar = dir.path().join("to\\ol.jar");
        std::fs::write(&jar, b"PK\x03\x04").unwrap();
        let link = AquaFileLink {
            src: jar.clone(),
            dst: dir.path().join("tool"),
            hard: false,
            explicit_link: false,
        };
        AquaBackend::wrap_jar_bins(&[link], "to\\ol.jar").unwrap();
        let launcher = dir.path().join("tool");
        let script = std::fs::read_to_string(&launcher).unwrap();
        assert!(script.contains("/'to\\ol.jar'"), "{script}");
        let fake = dir.path().join("fakebin");
        std::fs::create_dir_all(&fake).unwrap();
        std::fs::write(fake.join("java"), "#!/bin/sh\necho \"$2\"\n").unwrap();
        std::fs::set_permissions(fake.join("java"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let run = |launcher: &Path| {
            std::process::Command::new(launcher)
                .env("PATH", &fake)
                .output()
                .unwrap()
        };
        let out = run(&launcher);
        assert!(String::from_utf8_lossy(&out.stdout).ends_with("to\\ol.jar\n"));
        // Reached through a link, the launcher needs `readlink`; without it, it
        // stops instead of handing java a wrong path.
        let linked = dir.path().join("linked");
        std::os::unix::fs::symlink(&launcher, &linked).unwrap();
        let out = run(&linked);
        assert!(!out.status.success());
        assert!(out.stdout.is_empty());
        assert!(String::from_utf8_lossy(&out.stderr).contains("cannot resolve"));
    }

    #[cfg(unix)]
    #[test]
    fn test_ensure_layout_within_refuses_what_leaves_the_install() {
        let dir = tempfile::tempdir().unwrap();
        let install = dir.path().join("install");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(install.join("real")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("file"), b"PK\x03\x04").unwrap();
        let link = |src: PathBuf, dst: PathBuf| AquaFileLink {
            src,
            dst,
            hard: false,
            explicit_link: false,
        };
        let ok = link(install.join("real/tool"), install.join("later/tool"));
        assert!(ensure_layout_within(&install, std::slice::from_ref(&ok)).is_ok());
        // `Applications -> /Applications` style links nothing declared uses are fine.
        std::os::unix::fs::symlink("/Applications", install.join("Applications")).unwrap();
        assert!(ensure_layout_within(&install, std::slice::from_ref(&ok)).is_ok());

        // A shipped directory link in front of a source or destination.
        std::os::unix::fs::symlink(&outside, install.join("bin")).unwrap();
        let through = link(install.join("bin/tool"), install.join("bin/tool"));
        assert!(ensure_layout_within(&install, &[through]).is_err());

        // A jar that is a link to a file outside.
        std::os::unix::fs::symlink(outside.join("file"), install.join("real/tool.jar")).unwrap();
        let jar = link(install.join("real/tool.jar"), install.join("real/tool"));
        assert!(ensure_layout_within(&install, &[jar]).is_err());
        std::fs::remove_file(install.join("real/tool.jar")).unwrap();

        // A shipped `.mise-bins` that is a link.
        std::os::unix::fs::symlink(&outside, install.join(MISE_BINS_DIR)).unwrap();
        assert!(ensure_layout_within(&install, std::slice::from_ref(&ok)).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn test_wrap_jar_bins_launcher_resolves_nested_links_physically() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let install = dir.path().join("install");
        std::fs::create_dir_all(install.join("real/bin")).unwrap();
        std::fs::create_dir_all(install.join("real/x")).unwrap();
        std::os::unix::fs::symlink("real/bin", install.join("bin")).unwrap();
        let jar = install.join("real/x/tool.jar");
        std::fs::write(&jar, b"PK\x03\x04").unwrap();
        let link = AquaFileLink {
            src: jar.clone(),
            dst: install.join("real/x/tool"),
            hard: false,
            explicit_link: false,
        };
        AquaBackend::wrap_jar_bins(&[link], "tool.jar").unwrap();
        // bin/alias -> ../x/tool, reached as bin/alias: `bin/..` is not `real`.
        std::os::unix::fs::symlink("../x/tool", install.join("real/bin/alias")).unwrap();
        let fake = dir.path().join("fakebin");
        std::fs::create_dir_all(&fake).unwrap();
        std::fs::write(fake.join("java"), "#!/bin/sh\necho \"$2\"\n").unwrap();
        std::fs::set_permissions(fake.join("java"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let out = std::process::Command::new(install.join("bin/alias"))
            .current_dir(dir.path())
            .env("PATH", format!("{}:/usr/bin:/bin", fake.display()))
            .output()
            .unwrap();
        let arg = String::from_utf8(out.stdout).unwrap();
        assert_eq!(
            std::fs::canonicalize(arg.trim()).unwrap(),
            std::fs::canonicalize(&jar).unwrap(),
            "{arg}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_wrap_jar_bins_wraps_every_alias_and_unmarks_the_jar() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let payload = dir.path().join("payload");
        std::fs::write(&payload, b"PK\x03\x04").unwrap();
        let links: Vec<_> = ["tool", "tool-alt"]
            .iter()
            .map(|name| {
                let dst = dir.path().join(name);
                std::os::unix::fs::symlink(&payload, &dst).unwrap();
                AquaFileLink {
                    src: payload.clone(),
                    dst,
                    hard: false,
                    explicit_link: false,
                }
            })
            .collect();

        AquaBackend::wrap_jar_bins(&links, "payload.jar").unwrap();

        for name in ["tool", "tool-alt"] {
            let script = std::fs::read_to_string(dir.path().join(name)).unwrap();
            assert!(script.contains("payload.jar"), "{name}: {script}");
        }
        let mode = std::fs::metadata(dir.path().join("payload.jar"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0);
        for name in ["tool", "tool-alt"] {
            let script = std::fs::read_to_string(dir.path().join(name)).unwrap();
            assert!(
                !script.contains(&dir.path().to_string_lossy().into_owned()),
                "{name}: {script}"
            );
        }
    }
}

#[cfg(test)]
mod tree_tests {
    use super::*;
    use crate::backend::platform_target::PlatformTarget;
    use crate::platform::Platform;

    #[test]
    fn aqua_platform_names_follow_the_unpack_target() {
        let macos = PlatformTarget::new(Platform::parse("macos-arm64").unwrap());
        crate::backend::static_helpers::for_target(&macos, || {
            assert_eq!(os().as_ref(), "darwin");
            assert_eq!(arch().as_ref(), "arm64");
        });
        let linux = PlatformTarget::new(Platform::parse("linux-x64").unwrap());
        crate::backend::static_helpers::for_target(&linux, || {
            assert_eq!(os().as_ref(), "linux");
            assert_eq!(arch().as_ref(), "amd64");
        });
    }

    #[test]
    fn aqua_records_install_trees() {
        let backend = AquaBackend::from_arg(BackendArg::from("aqua:jqlang/jq"));
        let tv = crate::backend::static_helpers::test_tool_version(&backend, "1.7.1", &[]);
        assert!(backend.records_install_tree(&tv));
    }

    #[test]
    fn a_platform_url_skips_only_that_platform() {
        let backend = AquaBackend::from_arg(BackendArg::from("aqua:jqlang/jq"));
        let mut options = crate::toolset::ToolVersionOptions::default();
        options.opts.insert(
            "platforms".to_string(),
            toml::from_str::<toml::Value>("linux-x64 = { url = \"https://example.com/jq\" }")
                .unwrap(),
        );
        let request = crate::toolset::ToolRequest::new_with_options(
            backend.ba().clone(),
            "1.7.1",
            options,
            crate::toolset::ToolSource::Argument,
        )
        .unwrap();
        let tv = ToolVersion::new(request, "1.7.1".to_string());
        let linux = PlatformTarget::new(Platform::parse("linux-x64").unwrap());
        let macos = PlatformTarget::new(Platform::parse("macos-arm64").unwrap());
        assert!(!backend.records_install_tree_on(&tv, &linux));
        assert!(backend.records_install_tree_on(&tv, &macos));
    }

    /// A listed stand-in must unpack to the same tree as the real aqua
    /// archive, including the registry `files` link, on a target other than
    /// the host.
    #[cfg(unix)]
    #[test]
    fn listed_ripgrep_matches_the_unpacked_archive() {
        use crate::lockfile::PlatformInfo;
        use std::io::Write;

        enum Item<'a> {
            File(&'a str, &'a [u8], u32),
            Dir(&'a str),
        }

        fn tar(items: &[Item]) -> Vec<u8> {
            let mut builder = jdx_tar::Builder::new(Vec::new());
            for item in items {
                match item {
                    Item::File(path, data, mode) => {
                        let mut header = jdx_tar::Header::new_gnu(jdx_tar::EntryType::File);
                        header.set_mode(*mode);
                        header.set_size(data.len() as u64);
                        builder.append_data(&mut header, path, *data).unwrap();
                    }
                    Item::Dir(path) => {
                        let mut header = jdx_tar::Header::new_gnu(jdx_tar::EntryType::Directory);
                        header.set_mode(0o755);
                        header.set_size(0);
                        builder
                            .append_data(&mut header, format!("{path}/"), std::io::empty())
                            .unwrap();
                    }
                }
            }
            builder.into_inner().unwrap()
        }

        fn gz(bytes: &[u8]) -> Vec<u8> {
            let mut encoder =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            encoder.write_all(bytes).unwrap();
            encoder.finish().unwrap()
        }

        fn digests(target: &str, name: &str, bytes: &[u8], url: &str) -> (String, String) {
            let backend = AquaBackend::from_arg(BackendArg::from("aqua:BurntSushi/ripgrep"));
            let mut tv = crate::backend::static_helpers::test_tool_version(&backend, "14.1.1", &[]);
            let target = PlatformTarget::new(Platform::parse(target).unwrap());
            tv.lock_platforms.insert(
                target.to_key(),
                PlatformInfo {
                    url: Some(url.to_string()),
                    ..Default::default()
                },
            );
            let dir = tempfile::tempdir().unwrap();
            let write = |root: &str, bytes: &[u8]| {
                let path = dir.path().join(root).join("0").join(name);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, bytes).unwrap();
                path
            };
            let real = write("real", bytes);
            let formats = backend.artifact_formats(&tv, &target, std::slice::from_ref(&real));
            let format = mise_archive_list::Format::from_name(&formats[0].to_string()).unwrap();
            let list = mise_archive_list::list(format, bytes).unwrap();
            let stand_in = write("stand-in", &mise_archive_list::stand_in(0, &list).unwrap());
            let real_dest = dir.path().join("real-install");
            backend
                .unpack_artifacts(&tv, &target, &[real], &real_dest)
                .unwrap();
            let listed_dest = dir.path().join("listed-install");
            backend
                .unpack_artifacts(&tv, &target, &[stand_in], &listed_dest)
                .unwrap();
            (
                crate::install_tree::digest(&real_dest, crate::install_tree::Rule::Unix).unwrap(),
                crate::install_tree::digest_listed(
                    &listed_dest,
                    &[list],
                    crate::install_tree::Rule::Unix,
                )
                .unwrap(),
            )
        }

        let linux_bytes = gz(&tar(&[
            Item::Dir("ripgrep-14.1.1-x86_64-unknown-linux-musl"),
            Item::File(
                "ripgrep-14.1.1-x86_64-unknown-linux-musl/rg",
                b"#!/bin/sh\necho rg\n",
                0o755,
            ),
            Item::File(
                "ripgrep-14.1.1-x86_64-unknown-linux-musl/README.md",
                b"read me",
                0o644,
            ),
        ]));
        let (real, listed) = digests(
            "linux-x64",
            "ripgrep-14.1.1-x86_64-unknown-linux-musl.tar.gz",
            &linux_bytes,
            "https://github.com/BurntSushi/ripgrep/releases/download/14.1.1/ripgrep-14.1.1-x86_64-unknown-linux-musl.tar.gz",
        );
        assert_eq!(real, listed);

        let macos_bytes = gz(&tar(&[
            Item::Dir("ripgrep-14.1.1-aarch64-apple-darwin"),
            Item::File(
                "ripgrep-14.1.1-aarch64-apple-darwin/rg",
                b"#!/bin/sh\necho rg\n",
                0o755,
            ),
        ]));
        let (real, listed) = digests(
            "macos-arm64",
            "ripgrep-14.1.1-aarch64-apple-darwin.tar.gz",
            &macos_bytes,
            "https://github.com/BurntSushi/ripgrep/releases/download/14.1.1/ripgrep-14.1.1-aarch64-apple-darwin.tar.gz",
        );
        assert_eq!(real, listed);
    }
}
