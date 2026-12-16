use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fmt::{Debug, Display, Formatter};
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::Mutex as TokioMutex;

use jiff::{SignedDuration, Timestamp};

use crate::args::{BackendArg, ToolVersionType};
use crate::cmd::CmdLineRunner;
use crate::config::config_file::config_root;
use crate::config::{Config, Settings, SettingsExt, global_config_path};
use crate::file::{
    canonicalize_cached, display_path, entry_exists, remove_all_with_progress,
    remove_all_with_warning,
};
use crate::install_before::release_age_list_window_for_cutoff;
use crate::install_context::InstallContext;
use crate::lockfile::PlatformInfo;
use crate::path_env::PathEnv;
use crate::platform::Platform;
use crate::plugins::{PluginType, VERSION_REGEX};
use crate::registry::{REGISTRY, full_to_url, normalize_remote};
use crate::runtime_symlinks::is_runtime_symlink;
use crate::tera::{contains_template_syntax, get_tera, render_str};
use crate::toolset::outdated_info::OutdatedInfo;
use crate::toolset::{
    ResolveOptions, ToolRequest, ToolVersion, ToolVersionOptions, Toolset, install_state,
    is_outdated_version,
};
use crate::ui::progress_report::SingleReport;
use crate::versions_index::IndexPick;
use crate::{
    cache::{CacheManager, CacheManagerBuilder},
    plugins::PluginEnum,
};
use crate::{dirs, env, file, hash, versions_host};
use async_trait::async_trait;
use backend_type::BackendType;
use eyre::{Result, WrapErr, bail, eyre};
use indexmap::IndexSet;
use itertools::Itertools;
use platform_target::PlatformTarget;
use std::sync::LazyLock as Lazy;

use self::options::VersionOrder;

pub(crate) mod aqua;
pub(crate) mod asdf;
pub mod asset_matcher;
pub mod aube_host;
pub mod backend_type;
pub(crate) mod cargo;
pub use cargo::crates_io_versions;
mod cli_version;
pub(crate) mod conda;
pub(crate) mod dotnet;
mod elf_glibc;
mod enablement;
pub(crate) mod expr_env;
mod external_plugin_cache;
pub(crate) mod gem;
pub(crate) mod github;
pub(crate) mod go;
pub(crate) mod http;
mod idiomatic;
mod install;
pub(crate) mod jq;
mod lookup;
pub mod mise_bins;
pub(crate) mod npm;
pub(crate) mod npm_provenance;
pub(crate) mod npm_registry;
pub use npm_registry::project_versions as npm_package_versions;
mod option_spec;
pub(crate) mod options;
pub mod packslip;
mod path_entries;
pub mod pipx;
pub mod platform_target;
mod platform_tokens;
mod postinstall;
mod release_age;
pub(crate) mod release_dates;
mod remote_versions;
pub(crate) mod s3;
pub(crate) mod spinel;
pub(crate) mod spm;
pub mod static_helpers;
pub mod url_logins;
mod version_info;
pub(crate) mod version_list;
mod version_match;
pub(crate) mod vfox;
mod which;

pub(crate) use self::cli_version::semver_version_from_toolsets_or_path;
pub use self::enablement::{
    denied_backends_hint, ensure_backend_enabled, is_backend_name_allowed,
    is_disabled_backend_type, removed_backend_error,
};
pub(crate) use self::idiomatic::normalize_idiomatic_contents;
pub(crate) use self::install::{
    default_operation_weights, ensure_provenance_setting_enabled, http_install_operation_count,
    install_lock_wait_message, removes_with_sudo,
};
pub(crate) use self::lookup::{alias_backends, list_installed_excluded_by_settings, remove};
pub use self::lookup::{arg_to_backend, get, list, load_tools, platform_unsupported_reason, reset};
pub use self::option_spec::OptionSpec;
pub(crate) use self::option_spec::is_install_time_option_key_for_type;
pub(crate) use self::path_entries::{retain_path_entries, runtime_path_for_install_path};
pub(crate) use self::postinstall::is_active_postinstall_install;
pub(crate) use self::release_age::{PartialReleaseDate, warn_if_release_date_unchecked};
#[cfg(test)]
pub(crate) use self::remote_versions::resolve_in_versions_index;
pub(crate) use self::remote_versions::{
    cached_remote_versions_offline, release_tag_from_download_url, release_tag_from_url,
    resolve_from_versions_index, versions_host_tool,
};
pub use self::remote_versions::{
    list_remote_versions_across_ranges, record_version_listing_failure, version_listing_failure,
};
pub(crate) use self::version_info::strict_metadata;
pub use self::version_info::{
    GitHubReleaseInfo, SecurityFeature, VersionInfo, set_strict_metadata,
};
pub(crate) use self::version_match::{
    filter_cached_prereleases, fuzzy_match_versions, fuzzy_match_versions_pep440,
    fuzzy_version_matches, mark_prerelease,
};
pub(crate) use self::which::{
    configured_toolset_or_path_which, which_in_dirs_no_shims_spawnable,
    which_in_path_value_no_shims_spawnable, which_no_shims_spawnable,
};

use self::idiomatic::parse_matching_registry_idiomatic_file;
use self::install::{
    UNINSTALL_OPERATION_WEIGHT, block_on_lock, forget_install_cache, make_install_dirs,
    other_copy_remains, remove_system_install_with_sudo,
};
use self::path_entries::absolutize_path_entries;
use self::postinstall::{
    IN_POSTINSTALL_HOOK, POSTINSTALL_TOKEN_ENV, invalidate_postinstall_env, postinstall_config_env,
};
use self::release_age::{
    adopt_cached_remote_versions_within_release_age, apply_release_date, clear_undated_release,
    dates_every_version, effective_latest_before_date,
    latest_stable_candidate_allowed_by_before_date, note_undated_release, on_demand_release_date,
    plausible_publish_time, release_date_floor, released_after, remember_on_demand_release_date,
    remember_release_date_floor,
};
use self::remote_versions::{has_local_version_listing_option_override, listing_option_digest};
use self::version_match::{find_match_in_list, tool_option_bool};
use self::which::{is_mise_binary, which_in_dirs, which_non_pristine_spawnable};

pub type ABackend = Arc<dyn Backend>;
pub(crate) type BackendMap = BTreeMap<String, ABackend>;
pub(crate) type BackendList = Vec<ABackend>;
pub(crate) type IdiomaticVersion = (String, Option<ToolVersionOptions>);
pub(crate) type VersionCacheManager = CacheManager<Vec<VersionInfo>>;

pub(crate) const MISE_BINS_DIR: &str = ".mise-bins";

/// How much older a cached remote-version list's contents can be than the file
/// holding them. mise-versions republishes its lists about every 30 minutes;
/// this leaves room for that and for the CDN in front of it.
pub(crate) const LISTED_SNAPSHOT_LAG: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// How old a cached remote version list may be for an install-time refresh
/// (which `latest` gets when nothing installed satisfies it) to reuse it
/// instead of fetching again.
///
/// The refresh exists so a list cached up to `fetch_remote_versions_cache`
/// (1h) ago does not hide a newer release. Resolution already skips it when the
/// release-age cutoff makes the cached list sufficient (the 24h default; see
/// `Backend::adopt_cached_remote_versions_for_cutoff`), so this applies to
/// short cutoffs such as `minimum_release_age = 0`. Even then, a list written
/// in the last few minutes cannot hide much: mise-versions itself republishes
/// about every 30 minutes, and the stable-latest shortcuts (`/releases/latest`,
/// dist tags) are already reused for the whole cache duration.
const REFRESH_REUSES_LISTS_NEWER_THAN: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// mise-versions publishes one version list per registry short name, generated by
/// `mise ls-remote --strict-metadata <short>` from the entry's first backend, even
/// when its backends serve different version ranges. Every other backend of the same
/// entry lists different versions: a `min_version` boundary routes older requests to a
/// later backend, and platform or settings filtering can select one too. Compare against the declared first backend
/// rather than the filtered `RegistryTool::backends()` list, so a client-side filter
/// promoting another backend does not make it inherit the published list.
/// The runtime a tool's own option selects for it (`python` for pipx, `node` for npm). It is
/// installed as that tool's private dependency instead of being taken from the active toolset.
pub(crate) fn selected_runtime_dependency(request: &ToolRequest) -> Result<Option<ToolRequest>> {
    if let Some(python) = pipx::selected_python_dependency(request)? {
        return Ok(Some(python));
    }
    npm::selected_node_dependency(request)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{BackendArg, BackendResolution};
    use crate::toolset::{ToolRequest, ToolSource};

    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn test_include_prereleases_accepts_bool_and_string_values() {
        use crate::toolset::ToolVersionOptions;

        let backend = TestBackend::default();
        let mut opts = ToolVersionOptions::default();
        assert!(!backend.include_prereleases(&opts));

        // Inline backend args normalize scalars to strings — cover that shape.
        opts.opts
            .insert("prerelease".to_string(), toml::Value::String("true".into()));
        assert!(backend.include_prereleases(&opts));

        opts.opts.insert(
            "prerelease".to_string(),
            toml::Value::String("FALSE".into()),
        );
        assert!(!backend.include_prereleases(&opts));

        opts.opts
            .insert("prerelease".to_string(), toml::Value::String("1".into()));
        assert!(backend.include_prereleases(&opts));

        opts.opts
            .insert("prerelease".to_string(), toml::Value::String("0".into()));
        assert!(!backend.include_prereleases(&opts));

        opts.opts
            .insert("prerelease".to_string(), toml::Value::String("00".into()));
        assert!(!backend.include_prereleases(&opts));

        // Defense-in-depth: also accept a native TOML boolean, in case a future
        // config path stores the value without string normalization.
        opts.opts
            .insert("prerelease".to_string(), toml::Value::Boolean(true));
        assert!(backend.include_prereleases(&opts));

        opts.opts
            .insert("prerelease".to_string(), toml::Value::Boolean(false));
        assert!(!backend.include_prereleases(&opts));
    }

    #[test]
    fn test_include_prereleases_global_setting_overrides_per_tool_default() {
        use crate::config::settings::SettingsPartial;
        use crate::toolset::ToolVersionOptions;
        use confique::Layer;

        let _settings = crate::test::SettingsGuard::lock();
        let backend = TestBackend::default();
        let opts = ToolVersionOptions::default();
        // Sanity: with no per-tool opt and no setting, prereleases stay filtered.
        assert!(!backend.include_prereleases(&opts));

        // Flipping the global setting takes effect without any per-tool config —
        // this is the path `MISE_PRERELEASES=1` and `mise ls-remote --prerelease`
        // both ride on.
        let mut partial = SettingsPartial::empty();
        partial.prereleases = Some(true);
        Settings::reset(Some(partial));
        let res = backend.include_prereleases(&opts);
        Settings::reset(None);
        assert!(res);
    }

    /// A backend with a fixed remote-version list. Overrides the listing hook
    /// rather than `_list_remote_versions` so the shared version cache stays
    /// out of the test.
    #[derive(Debug)]
    struct VersionListBackend {
        ba: Arc<BackendArg>,
        versions: Vec<VersionInfo>,
    }

    impl VersionListBackend {
        fn new(versions: &[(&str, &str)]) -> Self {
            Self {
                ba: Arc::new("test-hidden".into()),
                versions: versions
                    .iter()
                    .map(|(version, created_at)| VersionInfo {
                        version: (*version).to_string(),
                        created_at: Some((*created_at).to_string()),
                        ..Default::default()
                    })
                    .collect(),
            }
        }
    }

    #[async_trait]
    impl Backend for VersionListBackend {
        fn ba(&self) -> &Arc<BackendArg> {
            &self.ba
        }

        async fn _list_remote_versions(
            &self,
            _config: &Arc<Config>,
        ) -> eyre::Result<Vec<VersionInfo>> {
            Ok(self.versions.clone())
        }

        async fn list_remote_versions_with_info_and_options(
            &self,
            _config: &Arc<Config>,
            _listing_opts: &ToolVersionOptions,
            _selection_opts: &ToolVersionOptions,
            _refresh: bool,
            _has_local_version_listing_override: bool,
        ) -> eyre::Result<Vec<VersionInfo>> {
            Ok(self.versions.clone())
        }

        async fn install_version_(
            &self,
            _ctx: &InstallContext,
            tv: ToolVersion,
        ) -> Result<ToolVersion> {
            Ok(tv)
        }
    }

    async fn hidden_versions(backend: &VersionListBackend, query: &str) -> Vec<String> {
        let config = Config::get().await.unwrap();
        let before: Timestamp = "2026-01-01T00:00:00Z".parse().unwrap();
        backend
            .versions_hidden_by_before_date(&config, query, before, None)
            .await
            .unwrap()
            .into_iter()
            .map(|v| v.version)
            .collect()
    }

    /// `latest` resolution falls back to the unfiltered date-filtered list when
    /// its numeric pattern matches nothing, so the hidden set must too — a tool
    /// tagged only `nightly`/`edge` would otherwise lose the explanation of why
    /// the cutoff left it with nothing.
    #[tokio::test]
    async fn test_hidden_versions_fall_back_for_non_numeric_latest() {
        let backend = VersionListBackend::new(&[
            ("nightly", "2026-06-01T00:00:00Z"),
            ("edge", "2026-06-02T00:00:00Z"),
        ]);
        assert_eq!(
            hidden_versions(&backend, "latest").await,
            ["nightly", "edge"]
        );
    }

    #[tokio::test]
    async fn test_hidden_versions_exclude_releases_older_than_the_cutoff() {
        let backend = VersionListBackend::new(&[
            ("1.0.0", "2025-06-01T00:00:00Z"),
            ("2.0.0", "2026-06-01T00:00:00Z"),
        ]);
        assert_eq!(hidden_versions(&backend, "latest").await, ["2.0.0"]);
    }

    /// Only versions the failed request could have selected are reported.
    #[tokio::test]
    async fn test_hidden_versions_are_narrowed_by_the_query() {
        let backend = VersionListBackend::new(&[
            ("1.8.0", "2026-06-01T00:00:00Z"),
            ("1.9.0", "2026-06-02T00:00:00Z"),
        ]);
        assert_eq!(hidden_versions(&backend, "1.8").await, ["1.8.0"]);
        assert!(hidden_versions(&backend, "99").await.is_empty());
    }

    /// A check that takes no lock reads an install directory without an incomplete
    /// marker as complete, so the marker has to be there before the directory is.
    #[test]
    fn create_install_dirs_marks_incomplete_before_creating_the_install_dir() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let short = format!(
            "install-dirs-marker-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let mut ba = BackendArg::new_raw(
            short.clone(),
            None,
            short.clone(),
            None,
            BackendResolution::new(false),
        );
        ba.set_installs_path(temp_dir.path().join("installs").join(&short));
        // A NUL in the downloads path makes the step after the install dir fail on every
        // platform.
        ba.set_downloads_path(temp_dir.path().join("downloads\0"));

        let backend = TestBackend { ba: Arc::new(ba) };
        let request = ToolRequest::new(backend.ba.clone(), "1.0.0", ToolSource::Argument).unwrap();
        let tv = ToolVersion::new(request, "1.0.0".into());

        assert!(backend.create_install_dirs(&tv).is_err());
        assert!(tv.install_path().exists());
        assert!(install_state::is_incomplete(tv.ba(), &tv.state_key()));
        install_state::clear_incomplete_marker(tv.ba(), &tv.state_key())?;
        Ok(())
    }

    /// A destination that cannot be created leaves no directory behind, so the marker the
    /// attempt wrote must not make an install elsewhere of the same version look unfinished.
    #[test]
    fn create_install_dirs_failing_without_a_directory_leaves_no_marker() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let short = format!(
            "install-dirs-no-dir-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let mut ba = BackendArg::new_raw(
            short.clone(),
            None,
            short.clone(),
            None,
            BackendResolution::new(false),
        );
        ba.set_installs_path(temp_dir.path().join("installs").join(&short));
        let backend = TestBackend { ba: Arc::new(ba) };
        let request = ToolRequest::new(backend.ba.clone(), "1.0.0", ToolSource::Argument).unwrap();
        let mut tv = ToolVersion::new(request, "1.0.0".into());
        tv.install_path = Some(temp_dir.path().join("dest\0"));

        assert!(backend.create_install_dirs(&tv).is_err());
        assert!(!tv.install_path().exists());
        assert!(!install_state::is_incomplete(tv.ba(), &tv.state_key()));
        Ok(())
    }

    #[derive(Debug)]
    struct TestBackend {
        ba: Arc<BackendArg>,
    }

    impl Default for TestBackend {
        fn default() -> Self {
            Self {
                ba: Arc::new("test".into()),
            }
        }
    }

    #[async_trait]
    impl Backend for TestBackend {
        fn ba(&self) -> &Arc<BackendArg> {
            &self.ba
        }

        async fn _list_remote_versions(
            &self,
            _config: &Arc<Config>,
        ) -> eyre::Result<Vec<VersionInfo>> {
            Ok(vec![])
        }

        async fn install_version_(
            &self,
            _ctx: &InstallContext,
            tv: ToolVersion,
        ) -> Result<ToolVersion> {
            Ok(tv)
        }
    }
}

#[async_trait]
pub trait Backend: Debug + Send + Sync {
    fn id(&self) -> &str {
        &self.ba().short
    }
    fn tool_name(&self) -> String {
        self.ba().tool_name()
    }
    fn get_type(&self) -> BackendType {
        BackendType::Core
    }
    fn ba(&self) -> &Arc<BackendArg>;

    /// Generates a platform key for lockfile storage.
    /// Default implementation uses the current platform key (os-arch or os-arch-qualifier),
    /// which includes the libc qualifier on musl systems.
    fn get_platform_key(&self) -> String {
        Platform::current().to_key()
    }

    /// [`Self::get_platform_key`] for one tool request, for a backend whose
    /// artifact depends on options the request sets, such as a `url` template in
    /// `mise.toml`. Callers that hold the tool version use this one.
    fn get_platform_key_for(&self, _tv: &ToolVersion) -> String {
        self.get_platform_key()
    }

    /// Resolves the lockfile options for a tool request on a target platform.
    /// These options affect artifact identity and must match exactly for lockfile lookup.
    ///
    /// For the current platform: resolves from Settings and ToolRequest options
    /// For other platforms (cross-platform mise lock): uses sensible defaults
    ///
    /// Backends should override this to return options that affect which artifact is downloaded.
    fn resolve_lockfile_options(
        &self,
        _request: &ToolRequest,
        _target: &PlatformTarget,
    ) -> Result<BTreeMap<String, String>> {
        Ok(BTreeMap::new()) // Default: no options affect artifact identity
    }

    /// [`Self::resolve_lockfile_options`] as a lock entry records them. Everything that
    /// writes, looks up or describes a lock entry goes through this, and options read from
    /// a lockfile get the same treatment, so both sides of a comparison agree.
    ///
    /// A lockfile is committed, and these values are already rendered: an index URL in
    /// `pipx_args` or `npm_args`, or an `api_url`, can carry a token that config only
    /// templates in from the environment. The options only select the lock entry; an
    /// install reads the request's own, so it still gets the credential.
    fn lockfile_options(
        &self,
        request: &ToolRequest,
        target: &PlatformTarget,
    ) -> Result<BTreeMap<String, String>> {
        Ok(crate::lockfile::strip_lock_options_credentials(
            self.resolve_lockfile_options(request, target)?,
        ))
    }

    /// Options that are not install-affecting: they only change how versions are
    /// listed or how installed files are used, so two requests that differ in
    /// them still share one installation. Everything else a request sets is part
    /// of its installation identity.
    fn identity_ignored_options(&self) -> &'static [&'static str] {
        &[]
    }

    /// The options that make one installation of a version different from another,
    /// for the identity layout (`installs/<name>-<hash>`).
    ///
    /// The base is [`Self::resolve_lockfile_options`], which is already the set of
    /// options that must match for a lockfile entry to apply. The rest of the
    /// request's options join it unless the backend lists them as
    /// [`Self::identity_ignored_options`], because leaving out a choice that does
    /// change the install would let two different installs share one directory,
    /// while including a harmless one only costs a second copy.
    fn install_identity_options(&self, tv: &ToolVersion) -> BTreeMap<String, String> {
        static_helpers::request_identity_options(self, tv)
    }

    /// Declares which tool options this backend reads, so an option it never reads can be
    /// reported instead of silently ignored. `None` (the default) leaves the options unchecked.
    fn option_spec(&self) -> Option<OptionSpec> {
        None
    }

    /// Returns all platform variants that should be locked for a given base platform.
    ///
    /// Some tools have compile-time variants (e.g., bun has baseline/musl variants)
    /// that result in different download URLs and checksums. This method allows
    /// backends to declare all variants so `mise lock` can fetch checksums for each.
    ///
    /// Default returns just the base platform. Backends should override this to
    /// return additional variants when applicable.
    ///
    /// Example: For bun on linux-x64, this might return:
    /// - linux-x64 (default, AVX2)
    /// - linux-x64-baseline (no AVX2)
    /// - linux-x64-musl (musl libc)
    /// - linux-x64-musl-baseline (musl + no AVX2)
    fn platform_variants(&self, platform: &Platform) -> Vec<Platform> {
        vec![platform.clone()] // Default: just the base platform
    }

    /// [`Self::platform_variants`] for one tool request, for a backend whose
    /// variants depend on options the request sets. Callers that hold the tool
    /// version use this one.
    fn platform_variants_for(&self, _tv: &ToolVersion, platform: &Platform) -> Vec<Platform> {
        self.platform_variants(platform)
    }

    /// Whether this backend supports URL-based locking in locked mode.
    /// Backends that use external installers (like rustup for Rust) should override
    /// this to return false, since they don't have downloadable artifacts with lockable URLs.
    fn supports_lockfile_url(&self) -> bool {
        true
    }

    /// Whether `--locked` requires a lockfile URL for this tool version.
    /// Defaults to [`Backend::supports_lockfile_url`]; a backend whose releases
    /// may or may not have a downloadable artifact overrides it.
    fn requires_lockfile_url(&self, _tv: &ToolVersion) -> bool {
        self.supports_lockfile_url()
    }

    /// Whether locked mode may resolve the download URL itself when the
    /// lockfile pins only a checksum (see
    /// [`PlatformInfo::is_pinned_without_url`](crate::lockfile::PlatformInfo::is_pinned_without_url)).
    /// Only a backend that checks the download against the kept checksum may
    /// say so; one that picks a fresh artifact would install what the lock does
    /// not pin.
    fn resolves_locked_url_from_checksum(&self) -> bool {
        false
    }

    /// Why `--locked` would refuse to install `tv` on `platform_key` from
    /// `locked_platform`, the lockfile's entry for that platform: no URL to
    /// download, or no checksum to verify the download against. `mise install
    /// --locked` refuses with this error before downloading anything, and
    /// `mise lock --check` reports it for every platform.
    fn locked_entry_error(
        &self,
        tv: &ToolVersion,
        platform_key: &str,
        locked_platform: Option<&PlatformInfo>,
    ) -> Option<eyre::Report> {
        if locked_platform.is_none() && tv.lock_unsupported_platforms.contains(platform_key) {
            return Some(eyre!(
                "{} has no build for platform {}, as mise.lock records; set the tool's `os` option to skip that platform (--locked mode)",
                tv.style(),
                platform_key
            ));
        }
        if !self.requires_lockfile_url(tv) {
            return None;
        }
        let has_lockfile_url = locked_platform.is_some_and(|p| {
            p.url.is_some()
                || (self.resolves_locked_url_from_checksum() && p.is_pinned_without_url())
        });
        if !has_lockfile_url {
            let hint = if Settings::safe_mode() && !self.resolves_locked_url_from_checksum() {
                "safe mode ignores the URLs in a project lockfile, and this backend cannot resolve its download from a checksum alone; disable safe mode or locked mode"
            } else {
                "Run `mise lock` to generate lockfile URLs, or disable locked mode"
            };
            return Some(eyre!(
                "No lockfile URL found for {} on platform {} (--locked mode)\nhint: {hint}",
                tv.style(),
                platform_key
            ));
        }
        // Refuse before downloading, so a lockfile with URLs but no checksums
        // cannot install whatever those URLs serve. Only merge mode writes
        // such entries, so the setting goes with it.
        let settings = Settings::get();
        let p = locked_platform?;
        // Each download is verified against `<algorithm>:<digest>`, and a
        // checksum without the separator, or with an algorithm mise cannot
        // compute, fails only after downloading.
        if let Some(checksum) = std::iter::once(p.checksum.as_deref())
            .chain(p.additional_artifacts.iter().map(|a| a.checksum.as_deref()))
            .flatten()
            .find(|c| !crate::hash::is_verifiable_checksum(c))
        {
            return Some(eyre!(
                "Invalid lockfile checksum {checksum:?} for {} on platform {} (--locked mode)\n\
                hint: Run `mise lock` to record checksums",
                tv.style(),
                platform_key,
            ));
        }
        if !settings
            .locked_require_checksum
            .unwrap_or(settings.generate_lockfiles())
        {
            return None;
        }
        let (url, _) = std::iter::once((p.url.as_deref(), &p.checksum))
            .chain(
                p.additional_artifacts
                    .iter()
                    .map(|a| (Some(a.url.as_str()), &a.checksum)),
            )
            .find(|(_, checksum)| checksum.is_none())?;
        Some(eyre!(
            "No lockfile checksum found for {} on platform {}{} \
            (--locked mode)\n\
            hint: Run `mise lock` to record checksums, or set locked_require_checksum = false",
            tv.style(),
            platform_key,
            url.map(|u| format!(
                " ({})",
                crate::install_layout::resolver::redact_credentials(u)
            ))
            .unwrap_or_default(),
        ))
    }

    /// Why `--locked` would refuse the extra artifacts the lockfile records
    /// for `target` in `locked_platform`, after [`Self::locked_entry_error`]
    /// accepted its main one. Only a backend that downloads more than one
    /// artifact per platform has anything to say.
    fn locked_artifacts_error(
        &self,
        _tv: &ToolVersion,
        _target: &PlatformTarget,
        _locked_platform: Option<&PlatformInfo>,
    ) -> Option<eyre::Report> {
        None
    }

    /// Why `--locked` would refuse the dependency packages the lockfile records
    /// beside `locked_platform`, the entry of `tv` on `platform_key`, after
    /// [`Self::locked_entry_error`] accepted its own artifact. Only a backend
    /// that downloads its dependencies as separately locked packages has
    /// anything to say. `mise install --locked` refuses with this error before
    /// downloading anything, and `mise lock --check` reports it.
    fn locked_dependencies_error(
        &self,
        _config: &Config,
        _tv: &ToolVersion,
        _platform_key: &str,
        _locked_platform: Option<&PlatformInfo>,
    ) -> Option<eyre::Report> {
        None
    }

    /// Why `--locked` would refuse the dependency graph the lockfile records,
    /// or should record, for `tv`. By default that is a sidecar that is
    /// missing, unreadable or edited since its digest was recorded. A backend
    /// that replays a graph also refuses one that is required but absent, or
    /// that does not describe this package. `mise lock --check` reports this
    /// for each locked version without installing anything.
    fn validate_locked_graph(&self, _config: &Config, tv: &ToolVersion) -> Result<()> {
        match tv.locked_graph_errors().into_iter().next() {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// Whether this backend's artifact-identity options describe the machine
    /// that wrote a lock entry rather than the tool request.
    ///
    /// Swift's Linux artifacts differ per distro, so its options record which
    /// distro an entry describes. An entry written before those options existed
    /// can't be attributed to a distro, and guessing the local one would apply
    /// a foreign artifact's checksum to a different tarball. Backends that
    /// return true keep such an entry's version pin but ignore its
    /// checksum/URL, and are excluded from legacy option rekeying.
    fn lockfile_options_are_host_specific(&self) -> bool {
        false
    }

    async fn description(&self) -> Option<String> {
        None
    }
    async fn security_info(&self) -> Vec<SecurityFeature> {
        vec![]
    }
    /// The OSV.dev lookups `mise audit` makes for `version` of this tool.
    /// Empty when mise knows no advisory source for it.
    async fn advisory_queries(
        &self,
        _config: &Arc<Config>,
        tv: &ToolVersion,
    ) -> Vec<crate::audit::AdvisoryQuery> {
        crate::audit::queries_for(&self.get_type(), &self.tool_name(), &tv.version)
    }
    fn get_plugin_type(&self) -> Option<PluginType> {
        None
    }
    /// If any of these tools are installing in parallel, we should wait for them to finish
    /// before installing this tool.
    fn get_dependencies(&self) -> Result<Vec<&str>> {
        Ok(vec![])
    }

    /// Install-time dependencies for a specific tool request.
    ///
    /// Most backends have fixed dependencies and inherit the default implementation.
    /// Backends whose installer is selected by tool options can override this so the
    /// dependency graph matches the installer that will actually run.
    fn get_dependencies_for(&self, _opts: &ToolVersionOptions) -> Result<Vec<&str>> {
        self.get_dependencies()
    }

    /// Plugin-declared system prerequisites (build tools, libraries, ...) that
    /// must be present on the machine before this tool can install. Distinct
    /// from [`Backend::get_dependencies`], which returns other *mise tools*.
    /// Detection is the source of truth; the package hints attached to each dep
    /// only drive optional remediation. Infallible by design — a malformed
    /// declaration must never block an install, so overrides warn and skip.
    fn system_dependencies(&self) -> Vec<crate::system::deps::SystemDep> {
        vec![]
    }

    /// Whether this backend's version source lacks an upstream prerelease flag
    /// and should mark regex-shaped versions as prereleases before caching.
    fn mark_prereleases_from_version_pattern(&self) -> bool {
        false
    }

    /// Pre-releases this backend recognises beyond the shared `VERSION_REGEX`,
    /// which only knows channel tags (`-rc1`, `-beta`): a backend with strict
    /// semver versions also treats a bare numeric suffix (`1.3.1-3`) as one.
    fn is_backend_prerelease(&self, _version: &str) -> bool {
        false
    }

    /// Whether pre-release versions should be included for this backend and
    /// current tool options. Backends can override this only for compatibility
    /// with deprecated backend-specific prerelease settings.
    fn include_prereleases(&self, opts: &crate::toolset::ToolVersionOptions) -> bool {
        if Settings::get().prereleases {
            return true;
        }

        if let Some(value) = opts.opts.get("prerelease") {
            return tool_option_bool(value);
        }

        false
    }

    /// Tool option keys whose non-registry overrides change the backend's
    /// remote version list. When any of these keys come from a backend alias,
    /// config, or inline backend arg, the versions host must be skipped because
    /// its cache is keyed by the registry/default listing.
    fn remote_version_listing_tool_option_keys(&self) -> &'static [&'static str] {
        &[]
    }

    /// Opaque context that affects this backend's remote version listing.
    ///
    /// Backends should return a digest rather than raw values. A non-empty
    /// context partitions the remote-version cache and disables the shared
    /// versions host, whose response cannot account for local context.
    /// Like `_list_remote_versions`, plus whether the list is missing versions
    /// because a source was unreachable. Such a list is returned but not left
    /// in the cache, so the next call tries again.
    async fn _list_remote_versions_checked(
        &self,
        config: &Arc<Config>,
    ) -> eyre::Result<(Vec<VersionInfo>, bool)> {
        Ok((self._list_remote_versions(config).await?, false))
    }

    /// Whether a list `_list_remote_versions` returns in this process may come
    /// from local metadata of unknown age rather than from the source. Such a
    /// list is used, but not saved to the remote-version cache: the cache file
    /// would be dated now and keep the old answer fresh for
    /// `fetch_remote_versions_cache`.
    fn remote_versions_may_be_stale(&self) -> bool {
        false
    }

    async fn remote_version_cache_context(&self, _config: &Arc<Config>) -> Result<Option<String>> {
        Ok(None)
    }

    /// dependencies which wait for install but do not warn, like cargo-binstall
    fn get_optional_dependencies(&self) -> Result<Vec<&str>> {
        Ok(vec![])
    }
    fn get_all_dependencies(&self, optional: bool) -> Result<IndexSet<BackendArg>> {
        self.get_all_dependencies_for(&self.ba().opts(), optional)
    }
    fn get_all_dependencies_for(
        &self,
        opts: &ToolVersionOptions,
        optional: bool,
    ) -> Result<IndexSet<BackendArg>> {
        let mut deps = self.get_direct_dependencies_for(opts, optional)?;
        // A lockfile or a tool alias decides which backend a dependency such as `pipx` or
        // `uv` resolves to, so two tools can end up depending on each other. Expanding each
        // tool once from a worklist, instead of recursing into it, ends the walk on a cycle.
        let mut next = 0;
        while let Some(ba) = deps.get_index(next).cloned() {
            next += 1;
            if let Ok(backend) = ba.backend() {
                let opts = backend.ba().opts();
                deps.extend(backend.get_direct_dependencies_for(&opts, optional)?);
            }
        }
        // A cycle leads back to this tool, which does not depend on itself.
        let all_fulls = self.ba().all_fulls();
        deps.retain(|ba| &**self.ba() != ba);
        deps.retain(|ba| !all_fulls.contains(&ba.full()));
        Ok(deps)
    }
    /// The dependencies this tool names itself, without those of its dependencies.
    fn get_direct_dependencies_for(
        &self,
        opts: &ToolVersionOptions,
        optional: bool,
    ) -> Result<IndexSet<BackendArg>> {
        let all_fulls = self.ba().all_fulls();
        if all_fulls.is_empty() {
            // this can happen on windows where we won't be able to install this os/arch so
            // the fact there might be dependencies is meaningless
            return Ok(Default::default());
        }
        let mut deps: Vec<&str> = self.get_dependencies_for(opts)?;
        if optional {
            deps.extend(self.get_optional_dependencies()?);
        }
        let mut deps: IndexSet<_> = deps.into_iter().map(BackendArg::from).collect();
        deps.retain(|ba| &**self.ba() != ba);
        deps.retain(|ba| !all_fulls.contains(&ba.full()));
        Ok(deps)
    }

    async fn list_remote_versions(&self, config: &Arc<Config>) -> eyre::Result<Vec<String>> {
        Ok(self
            .list_remote_versions_with_info(config)
            .await?
            .into_iter()
            .map(|v| v.version)
            .collect())
    }

    /// Like `list_remote_versions` but with explicit refresh control. Pass
    /// `refresh = true` to re-fetch the remote-versions list upstream unless
    /// the cached one was written within `REFRESH_REUSES_LISTS_NEWER_THAN`
    /// (5 minutes), or within `fetch_remote_versions_cache` when that is
    /// shorter, so `refresh` does not guarantee a request. Used by
    /// install-time resolution for selectors whose answer depends on the
    /// freshest upstream entry (e.g. `latest`).
    async fn list_remote_versions_with_refresh(
        &self,
        config: &Arc<Config>,
        refresh: bool,
    ) -> eyre::Result<Vec<String>> {
        Ok(self
            .list_remote_versions_with_info_with_refresh(config, refresh)
            .await?
            .into_iter()
            .map(|v| v.version)
            .collect())
    }

    /// List remote versions using the fully layered candidate-selection options
    /// from the request currently being resolved. By default, backend listing/source
    /// options still use the config-based path below because those affect fetching
    /// and cache provenance rather than selection from the fetched candidates.
    /// Cache-bypassing backends may instead use the active request's options when
    /// those options select the source itself.
    async fn list_remote_versions_with_selection_options(
        &self,
        config: &Arc<Config>,
        opts: &ToolVersionOptions,
        refresh: bool,
    ) -> eyre::Result<Vec<String>> {
        Ok(self
            .list_remote_versions_with_info_with_selection_options(config, opts, refresh)
            .await?
            .into_iter()
            .map(|v| v.version)
            .collect())
    }

    /// List remote versions with additional metadata like created_at timestamps.
    /// Results are cached. Backends can override `_list_remote_versions_with_info`
    /// to provide timestamp information.
    ///
    /// This method first tries the versions host (mise-versions.jdx.dev), which
    /// provides version info with created_at timestamps, and falls back to the
    /// backend's `_list_remote_versions_with_info` implementation on failure.
    /// The host is skipped when local options or a redirected source (see
    /// `remote_version_cache_context`) make the listing differ from the
    /// published one.
    ///
    /// In offline mode, this reads the existing remote-versions cache without
    /// fetching or writing. If no cache exists, it returns an empty list.
    /// The returned list applies the backend's configured `version_order`; the
    /// cached value remains in source order.
    async fn list_remote_versions_with_info(
        &self,
        config: &Arc<Config>,
    ) -> eyre::Result<Vec<VersionInfo>> {
        self.list_remote_versions_with_info_with_refresh(config, false)
            .await
    }

    async fn list_remote_versions_with_info_with_refresh(
        &self,
        config: &Arc<Config>,
        refresh: bool,
    ) -> eyre::Result<Vec<VersionInfo>> {
        let ba = self.ba().clone();
        let resolved_opts = config.resolve_tool_opts_with_overrides(&ba).await?;
        let has_local_version_listing_override = has_local_version_listing_option_override(
            &resolved_opts,
            self.remote_version_listing_tool_option_keys(),
        );
        let opts = resolved_opts.effective();
        let versions = self
            .list_remote_versions_with_info_and_options(
                config,
                opts,
                opts,
                refresh,
                has_local_version_listing_override,
            )
            .await?;
        Ok(self.version_order(opts)?.order_infos(versions))
    }

    /// Whether installed versions are ordered by publication date.
    fn orders_installed_by_release_date(&self) -> bool {
        self.orders_by_release_date(&Config::installed_tool_opts(self.ba()))
    }

    /// Whether `opts` order versions by publication date.
    fn orders_by_release_date(&self, opts: &ToolVersionOptions) -> bool {
        self.version_order(opts)
            .is_ok_and(|order| order == VersionOrder::PublishedAt)
    }

    /// List remote versions while selecting candidates with the active request's options.
    /// The default implementation keeps listing/cache provenance config-based;
    /// cache-bypassing overrides may use request options to choose their source.
    async fn list_remote_versions_with_info_with_selection_options(
        &self,
        config: &Arc<Config>,
        opts: &ToolVersionOptions,
        refresh: bool,
    ) -> eyre::Result<Vec<VersionInfo>> {
        let ba = self.ba().clone();
        let resolved_opts = config.resolve_tool_opts_with_overrides(&ba).await?;
        let has_local_version_listing_override = has_local_version_listing_option_override(
            &resolved_opts,
            self.remote_version_listing_tool_option_keys(),
        );
        let versions = self
            .list_remote_versions_with_info_and_options(
                config,
                resolved_opts.effective(),
                opts,
                refresh,
                has_local_version_listing_override,
            )
            .await?;
        Ok(self.version_order(opts)?.order_infos(versions))
    }

    /// Common remote-version listing hook for both config- and request-aware callers.
    /// Backends that bypass the shared remote-version cache should override this method.
    async fn list_remote_versions_with_info_and_options(
        &self,
        config: &Arc<Config>,
        listing_opts: &ToolVersionOptions,
        selection_opts: &ToolVersionOptions,
        refresh: bool,
        has_local_version_listing_override: bool,
    ) -> eyre::Result<Vec<VersionInfo>> {
        // The listing-relevant options shape the cached list, so they belong in its key.
        // Only local overrides count: a registry-supplied value is identical for everyone, so
        // one entry is correct for it, and leaving it out keeps the shared versions host
        // available for the default case.
        let cache_context = self
            .remote_version_cache_context_for(
                config,
                listing_opts,
                has_local_version_listing_override,
            )
            .await?;
        let remote_versions = match cache_context.as_deref() {
            Some(context) => self.get_remote_version_cache_with_context(Some(context)),
            None => self.get_remote_version_cache(),
        };
        let mut remote_versions = remote_versions.lock().await;
        let ba = self.ba().clone();
        let id = self.id();

        let versions_host_tool = if !Settings::get().use_versions_host {
            trace!(
                "Skipping versions host for {} because use_versions_host is off",
                ba.short
            );
            None
        } else if has_local_version_listing_override {
            // Checked before the context: an option override now also produces a cache
            // context, and this is the message that names the actual cause.
            trace!(
                "Skipping versions host for {} because local backend opts affect remote version listing",
                ba.short,
            );
            None
        } else if cache_context.is_some() {
            trace!(
                "Skipping versions host for {} because local context affects remote version listing",
                ba.short,
            );
            None
        } else {
            match self.versions_host_tool() {
                Ok(tool) => Some(tool),
                Err(reason) => {
                    trace!("Skipping versions host for {} because {reason}", ba.short);
                    None
                }
            }
        };

        // Read-time filter: cache stores the pre-release superset for backends
        // that honor `prerelease`. When the current opts don't opt in, drop
        // entries with `prerelease = true` before returning so flipping the
        // tool option takes effect without invalidating the cache.
        let want_prereleases = self.include_prereleases(selection_opts);

        // Dates are stored from the list before the pre-release filter: an
        // installed pre-release needs its date too, for when another request
        // does want pre-releases.
        let finish = |versions: Vec<VersionInfo>| {
            if self.orders_by_release_date(selection_opts) {
                release_dates::record_installed(&ba, &versions);
            }
            filter_cached_prereleases(versions, want_prereleases)
        };

        if Settings::get().offline() {
            return Ok(finish(cached_remote_versions_offline(
                &ba,
                &remote_versions,
            )));
        }

        let degraded = std::sync::atomic::AtomicBool::new(false);
        let fetched = std::sync::atomic::AtomicBool::new(false);
        let may_be_stale = self.remote_versions_may_be_stale();
        let fetch = || async {
            fetched.store(true, std::sync::atomic::Ordering::Relaxed);
            trace!("Listing remote versions for {}", ba.to_string());
            // Try versions host first (now returns VersionInfo with timestamps)
            if let Some(tool) = &versions_host_tool {
                match versions_host::list_versions(tool).await {
                    Ok(Some(versions)) => {
                        trace!(
                            "Got {} versions from versions host for {}",
                            versions.len(),
                            ba.to_string()
                        );
                        return Ok(versions);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        debug!("Error getting versions from versions host: {:#}", e);
                    }
                }
            }
            trace!(
                "Calling backend to list remote versions for {}",
                ba.to_string()
            );
            let (listed, listing_degraded) = crate::toolset::with_safe_mode_tool_scope(
                self.ba(),
                self._list_remote_versions_checked(config),
            )
            .await?;
            degraded.store(listing_degraded, std::sync::atomic::Ordering::Relaxed);
            let versions = listed
                .into_iter()
                .map(|v| match self.mark_prereleases_from_version_pattern() {
                    true => mark_prerelease(v),
                    false => v,
                })
                .filter(|v| match v.version.parse::<ToolVersionType>() {
                    Ok(ToolVersionType::Version(_)) => true,
                    _ => {
                        warn!("Invalid version: {id}@{}", v.version);
                        false
                    }
                })
                .collect_vec();
            if versions.is_empty()
                && self.get_type() != BackendType::Http
                && self.unresolved_latest_version().is_none()
                // A backend that just recorded a fetch failure already warned
                // with the actual cause; "No versions found" on top of it reads
                // like a second, unrelated problem.
                && version_listing_failure(&ba).is_none()
            {
                // warn_once: a single command resolves the same tool from
                // several call sites, and repeating this for each one buries
                // the actual error (usually a network failure) in spam.
                warn_once!("No versions found for {id}");
            }
            Ok(versions)
        };
        // An empty list is deliberately not written to the disk cache below, so
        // nothing memoizes a failed listing. Without this short-circuit a single
        // command re-runs the whole failing fetch — HTTP retries and backoff
        // included — once per call site that resolves this tool. This applies to
        // `refresh` too: the record is process-local, so honoring it discards no
        // cached data that `--refresh` is meant to bypass.
        let versions = if version_listing_failure(&ba).is_some() {
            trace!("Skipping remote version listing for {id} after an earlier failure");
            vec![]
        } else if refresh {
            // A list written moments ago (by this command's own first
            // resolution, or by `mise outdated` just before `mise install`) is
            // as fresh as refetching it would be.
            remote_versions
                .refresh_async_unless_newer_than(REFRESH_REUSES_LISTS_NEWER_THAN, fetch)
                .await?
        } else {
            adopt_cached_remote_versions_within_release_age(
                &ba,
                &mut remote_versions,
                [listing_opts, selection_opts],
            );
            if may_be_stale {
                // A list already in memory or a fresh cache file is used; one
                // built now from metadata of unknown age is not kept.
                remote_versions
                    .get_or_try_init_async_if(fetch, |_| {
                        !fetched.load(std::sync::atomic::Ordering::Relaxed)
                    })
                    .await?
            } else {
                remote_versions.get_or_try_init_async(fetch).await?.clone()
            }
        };
        if versions.is_empty()
            || degraded.load(std::sync::atomic::Ordering::Relaxed)
            || (refresh && may_be_stale && fetched.load(std::sync::atomic::Ordering::Relaxed))
        {
            remote_versions.clear()?;
        }
        Ok(finish(versions))
    }

    /// Use the cached remote-version list in place of an install-time refresh,
    /// when it already holds every version a release-age cutoff of `before`
    /// admits. Read without fetching anything; on `true` the list is loaded
    /// into memory, so resolution uses exactly the copy that was checked.
    ///
    /// The list's contents can be older than the file: mise-versions serves
    /// snapshots it republishes periodically. So the file must be younger than
    /// the cutoff by `LISTED_SNAPSHOT_LAG`, which the 24h default is and a
    /// cutoff of minutes is not. It must also be fresh, and date every version
    /// in a form that parses: a backend that dates its listing dates new
    /// releases too, while a version without a usable date passes any cutoff.
    async fn adopt_cached_remote_versions_for_cutoff(
        &self,
        config: &Arc<Config>,
        before: Timestamp,
    ) -> bool {
        let Ok(cutoff_age) = std::time::Duration::try_from(Timestamp::now().duration_since(before))
        else {
            return false;
        };
        let Some(max_age) = cutoff_age.checked_sub(LISTED_SNAPSHOT_LAG) else {
            return false;
        };
        let Ok(resolved_opts) = config.resolve_tool_opts_with_overrides(self.ba()).await else {
            return false;
        };
        let has_local_version_listing_override = has_local_version_listing_option_override(
            &resolved_opts,
            self.remote_version_listing_tool_option_keys(),
        );
        let Ok(cache_context) = self
            .remote_version_cache_context_for(
                config,
                resolved_opts.effective(),
                has_local_version_listing_override,
            )
            .await
        else {
            return false;
        };
        let cache = match cache_context.as_deref() {
            Some(context) => self.get_remote_version_cache_with_context(Some(context)),
            None => self.get_remote_version_cache(),
        };
        // A command that only needs a matching version keeps a list for the
        // cutoff's release-age window, not just `fetch_remote_versions_cache`.
        let fresh = release_age_list_window_for_cutoff(before)
            .or_else(|| Settings::get().fetch_remote_versions_cache());
        cache
            .lock()
            .await
            .adopt_file_if_fresh_for(fresh, |age, versions| {
                age <= max_age && dates_every_version(versions)
            })
    }

    /// The `release_url` the remote version list gives `version`, when the
    /// versions host serves that list.
    ///
    /// Installing a version needs its release tag, which the version alone
    /// does not spell (`5.8.1` is tagged `kustomize/v5.8.1`, `4.210.0` has no
    /// `v`). The versions host already lists every registry tool with each
    /// release's URL, so reading the tag from there replaces fetching the
    /// release list from the GitHub mirror, or guessing spellings that 404.
    /// `None` whenever the versions host would not serve this backend's list,
    /// or doesn't have it: the caller then looks the tag up as it did before.
    async fn listed_release_url(&self, config: &Arc<Config>, version: &str) -> Option<String> {
        let settings = Settings::get();
        if !settings.use_versions_host || settings.offline() || settings.prefer_offline() {
            return None;
        }
        let ba = self.ba().clone();
        let resolved_opts = config.resolve_tool_opts_with_overrides(&ba).await.ok()?;
        if has_local_version_listing_option_override(
            &resolved_opts,
            self.remote_version_listing_tool_option_keys(),
        ) {
            return None;
        }
        let opts = resolved_opts.effective();
        let tool = self.versions_host_tool().ok()?;
        if self
            .remote_version_cache_context_for(config, opts, false)
            .await
            .ok()?
            .is_some()
        {
            return None;
        }
        // Resolving the version has usually just cached this same list, or an
        // earlier command did; the tag of a release does not go stale.
        let cached = self.get_remote_version_cache().lock().await.get_cached();
        if let Some(release_url) = cached
            .ok()
            .and_then(|versions| versions.into_iter().find(|v| v.version == version))
            .and_then(|v| v.release_url)
        {
            return Some(release_url);
        }
        // The versions host alone, never `list_remote_versions_with_info`: on a
        // miss that falls through to the backend's own listing, the paginated
        // release list this hint exists to avoid, and a failure there would be
        // recorded against the tool for the rest of the command.
        versions_host::list_versions(&tool)
            .await
            .ok()??
            .into_iter()
            .find(|v| v.version == version)?
            .release_url
    }

    /// Backend implementation for fetching remote versions with metadata.
    /// Override this to provide version listing with optional timestamp information.
    /// Return `VersionInfo` with `created_at: None` if timestamps are not available.
    async fn _list_remote_versions(&self, config: &Arc<Config>) -> eyre::Result<Vec<VersionInfo>>;

    /// Release date for a single version, for backends whose listing cannot
    /// afford to date every version it returns.
    ///
    /// A version listing carries release dates so a release-age cutoff can hide
    /// versions that are too new, and a version with no date counts as old
    /// enough to install. That default is right for a backend whose source has
    /// no dates at all, but it lets the cutoff lapse for one that dated only
    /// part of its listing — `go:`, where reading a private module's dates
    /// costs a VCS round trip apiece, dates only the newest few. Resolution
    /// calls this for candidates it may select that arrived undated, and
    /// searches for the newest one that passes, so a backend pays a handful
    /// of queries however many versions the cutoff hides.
    ///
    /// Returning `None`, the default, keeps the shared behavior.
    async fn fetch_version_created_at(
        &self,
        _config: &Arc<Config>,
        _version: &str,
    ) -> eyre::Result<Option<String>> {
        Ok(None)
    }

    /// How long after its listed date a version may be published, for a backend
    /// whose listing dates releases earlier than that.
    ///
    /// Node.js dates a release by its oldest file, and the files of a security
    /// release are built days before it is announced. Such a listed date is
    /// only a lower bound: it shows what a release-age cutoff certainly hides,
    /// not what it admits. For a version listed within this long before the
    /// cutoff, [`Backend::fetch_version_created_at`] is asked when it was
    /// published. Versions listed earlier are taken at their listed date.
    fn max_publish_delay(&self) -> Option<SignedDuration> {
        None
    }

    /// Whether `listed`, which its listed date puts before the `before` cutoff,
    /// turns out to have been published after it. Only a backend with a
    /// [`Backend::max_publish_delay`] answers anything but `false`. A publish
    /// time that cannot be read leaves the listed date standing.
    async fn published_after_cutoff(
        &self,
        config: &Arc<Config>,
        listed: &VersionInfo,
        before: Timestamp,
        record_unchecked: bool,
    ) -> bool {
        let (Some(delay), Some(listed_at)) =
            (self.max_publish_delay(), listed.created_at_timestamp())
        else {
            return false;
        };
        // Hidden by the listed date already, or listed too long before the
        // cutoff to have been published after it. A cutoff of "now" (an age of
        // zero, computed moments ago) hides nothing that is already listed.
        let now = Timestamp::now();
        if listed_at >= before
            || before.duration_since(listed_at) > delay
            || now.duration_since(before) < SignedDuration::from_secs(1)
        {
            return false;
        }
        let published = self
            .release_date_for_cutoff(
                config,
                &listed.version,
                Some(listed),
                before,
                record_unchecked,
            )
            .await;
        VersionInfo {
            version: listed.version.clone(),
            created_at: published,
            ..Default::default()
        }
        .hidden_by_date(before)
    }

    /// Drop the candidates at the end of `matches` that were published after the
    /// cutoff, although their listed dates are older than it. Resolution takes
    /// the last candidate, so it stops at the first one that passes.
    async fn drop_matches_published_after_cutoff(
        &self,
        config: &Arc<Config>,
        matches: &mut Vec<String>,
        listed: &[VersionInfo],
        before: Timestamp,
        query: &str,
    ) {
        if self.max_publish_delay().is_none() {
            return;
        }
        while let Some(candidate) = matches.last() {
            // A version named in full is the user's own choice, not one the
            // cutoff picked.
            if candidate == query && query != "latest" && !self.is_rolling_channel(query) {
                return;
            }
            let Some(info) = listed.iter().find(|v| &v.version == candidate) else {
                return;
            };
            if !self
                .published_after_cutoff(config, info, before, true)
                .await
            {
                return;
            }
            debug!(
                "Dropping {}@{candidate}: published after the {before} cutoff",
                self.id()
            );
            matches.pop();
        }
    }

    /// Drop every version [`Backend::published_after_cutoff`] holds back, for a
    /// listing that is shown whole rather than resolved to one version.
    async fn drop_listed_published_after_cutoff(
        &self,
        config: &Arc<Config>,
        versions: &mut Vec<VersionInfo>,
        before: Timestamp,
    ) {
        if self.max_publish_delay().is_none() {
            return;
        }
        let mut hidden = HashSet::new();
        for info in versions.iter().rev() {
            if self
                .published_after_cutoff(config, info, before, false)
                .await
            {
                hidden.insert(info.version.clone());
            }
        }
        versions.retain(|v| !hidden.contains(&v.version));
    }

    /// When `listed` was released, for telling the user about a version a cutoff
    /// holds back.
    async fn release_timestamp(
        &self,
        config: &Arc<Config>,
        listed: &VersionInfo,
    ) -> Option<Timestamp> {
        let listed_at = listed.created_at_timestamp()?;
        // Whatever the listing's age: a long cutoff can hold back a release
        // published long ago, and its eligibility follows the publish time.
        if self.max_publish_delay().is_none() {
            return Some(listed_at);
        }
        let published = match on_demand_release_date(&self.ba().full(), &listed.version) {
            Some(published) => Some(published),
            None => self
                .fetch_version_created_at(config, &listed.version)
                .await
                .unwrap_or_else(|err| {
                    err.downcast_ref::<PartialReleaseDate>()
                        .map(|partial| partial.at_least.clone())
                })
                .map(|published| {
                    plausible_publish_time(self.max_publish_delay(), Some(listed), published)
                }),
        };
        VersionInfo {
            created_at: published,
            ..listed.clone()
        }
        .created_at_timestamp()
        .map_or(Some(listed_at), |published| Some(published.max(listed_at)))
    }

    /// Backend-specific fast path for the absolute latest stable version.
    ///
    /// Do not call this from CLI/toolset code. Use `latest_version` instead so
    /// release-date cutoffs are handled around this fast path.
    ///
    /// Return `Ok(None)` when the backend does not have a fast path result.
    /// `latest_version` centrally falls back to the shared version-list path,
    /// which can use the remote versions cache in offline mode.
    async fn latest_stable_version(&self, _config: &Arc<Config>) -> eyre::Result<Option<String>> {
        Ok(None)
    }

    /// Backend-specific fast path for the absolute latest stable version with
    /// metadata when the upstream endpoint already provides it.
    ///
    /// Backends may keep overriding `latest_stable_version` when they only have
    /// a version string. This metadata variant lets release-age filtering
    /// verify fast-path candidates even when the cached full version list is
    /// stale.
    async fn latest_stable_version_info(
        &self,
        _config: &Arc<Config>,
    ) -> eyre::Result<Option<VersionInfo>> {
        Ok(None)
    }

    /// [`Self::latest_stable_version_info`] for a resolution that applies the
    /// release-age cutoff `before`. A backend whose cached answer that cutoff
    /// keeps current for longer than `fetch_remote_versions_cache` overrides
    /// this to keep it for the cutoff's release-age window.
    async fn latest_stable_version_info_before(
        &self,
        config: &Arc<Config>,
        _before: Option<Timestamp>,
    ) -> eyre::Result<Option<VersionInfo>> {
        self.latest_stable_version_info(config).await
    }

    /// Backend-specific fast path for exact version requests.
    ///
    /// Return the normalized version when the backend can cheaply prove that
    /// `version` exists upstream or can defer authoritative validation to its
    /// installer. Return `Ok(None)` to fall back to normal prefix/latest
    /// resolution.
    async fn resolve_exact_version(
        &self,
        _config: &Arc<Config>,
        _version: &str,
    ) -> eyre::Result<Option<String>> {
        Ok(None)
    }

    /// Whether an opaque version string should use [`Backend::resolve_exact_version`]
    /// even when it does not have the usual dotted release shape.
    fn is_exact_version(&self, _version: &str) -> bool {
        false
    }

    /// Whether a version with at least two dots, such as "1.2.3", names one
    /// release as written. Prefer-offline commands (`exec`, `hook-env`) then use
    /// it without listing remote versions when nothing installed matches it.
    /// Return `false` for a backend whose dotted versions can still be prefixes
    /// of several releases, so those commands resolve them like `mise install`.
    fn dotted_version_names_a_release(&self, _version: &str) -> bool {
        true
    }

    /// Whether `version` names a rolling release channel (e.g. zig's "master")
    /// rather than a concrete version. Cheap (no network). Channels are re-resolved
    /// to a concrete version like "latest" so `mise upgrade`/`outdated` can track
    /// new builds instead of pinning the channel name forever. (#10251)
    fn is_rolling_channel(&self, _version: &str) -> bool {
        false
    }

    /// The latest installed version that belongs to the rolling `channel` (see
    /// [`Backend::is_rolling_channel`]), or `None`. Lets `mise x` / hook-env reuse
    /// an installed channel build without a network round-trip, while never falling
    /// back to an unrelated release (e.g. a stable Zig for `zig@master`). Cheap --
    /// it filters already-installed versions, no network. (#10251)
    fn latest_installed_channel_version(&self, _channel: &str) -> Option<String> {
        None
    }

    /// Resolve a rolling channel (see [`Backend::is_rolling_channel`]) to the
    /// concrete version it currently points at. Returns `Ok(None)` when `version`
    /// is not a channel or cannot be resolved; callers fall back to normal
    /// resolution. May hit the network, so it is only called when re-resolving is
    /// wanted (install/upgrade or first-run exec), never on the prefer-offline
    /// hook-env path. (#10251)
    async fn resolve_channel_version(
        &self,
        _config: &Arc<Config>,
        _version: &str,
    ) -> eyre::Result<Option<String>> {
        Ok(None)
    }

    /// The version to resolve in place of the moving channel `version` under an explicit
    /// release-age cutoff `before`, or `None` to resolve it as written. A channel has no
    /// release date of its own, so the cutoff cannot be applied to it as it is: a backend
    /// maps it to the concrete release the channel pointed at then, or errors when the
    /// channel's current build is too new and nothing older can stand in for it.
    /// `prefer_offline` asks a mapping that needs the network to leave the channel as written.
    async fn channel_for_cutoff(
        &self,
        _config: &Arc<Config>,
        _version: &str,
        _before: Timestamp,
        _prefer_offline: bool,
    ) -> eyre::Result<Option<String>> {
        Ok(None)
    }

    /// Whether the concrete versions of the `request` version have no order, such
    /// as content digests: a candidate is newer exactly when it differs from the
    /// installed one, however the two would sort as version strings.
    fn versions_are_unordered(&self, _request: &str) -> bool {
        false
    }

    /// Whether a rolling channel must be resolved to a concrete version before it
    /// can be used. Backends that opt in fail in offline mode when neither a lock
    /// entry nor a concrete installed channel build is available.
    fn requires_concrete_channel_version(&self, _version: &str) -> bool {
        false
    }

    /// Backend opt-in for installing an unresolved `latest` request.
    ///
    /// Most backends must resolve `latest` to a concrete version before install.
    /// Override this only when the backend can pass an unresolved selector through
    /// to its installer, and only for requests where the selector is meaningful.
    ///
    /// `ToolVersion::resolve_version` uses this as a last resort after normal
    /// latest resolution fails, and only when the backend's unfiltered remote
    /// version list is empty. If remote versions exist but are all filtered out by
    /// a release-date cutoff, this hook is not used.
    fn unresolved_latest_version(&self) -> Option<String> {
        None
    }
    /// Backend-specific validation for an install prefix that exists and is
    /// otherwise complete. Keep this check cheap: it runs anywhere mise asks
    /// whether a version is installed, including activation and doctor.
    fn is_install_path_healthy(&self, _install_path: &Path) -> bool {
        true
    }
    fn list_installed_versions(&self) -> Vec<String> {
        install_state::list_versions_for(self.ba())
    }
    fn is_version_installed(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
        check_symlink: bool,
    ) -> bool {
        let check_path_on_disk = |install_path: &Path, check_symlink: bool, state_key: &str| {
            let is_installed = install_path.exists();
            let is_active_postinstall = is_active_postinstall_install(tv, install_path);
            let is_not_incomplete =
                !install_state::is_incomplete(tv.ba(), state_key) || is_active_postinstall;
            let is_valid_symlink = !check_symlink || !is_runtime_symlink(install_path);
            let is_healthy = is_installed && self.is_install_path_healthy(install_path);
            // An identity-layout installation is complete once its receipt is there;
            // the receipt is written last.
            let has_receipt = is_active_postinstall
                || crate::install_layout::resolver::dir_name_of(install_path).is_none()
                || crate::install_layout::resolver::is_complete(install_path);

            let installed = is_healthy && is_not_incomplete && is_valid_symlink && has_receipt;
            if log::log_enabled!(log::Level::Trace) && !installed {
                let mut msg = format!(
                    "{} is not installed, path: {}",
                    self.ba(),
                    display_path(install_path)
                );
                if !is_installed {
                    msg += " (not installed)";
                }
                if !is_not_incomplete {
                    msg += " (incomplete)";
                }
                if !is_valid_symlink {
                    msg += " (runtime symlink)";
                }
                if is_installed && !is_healthy {
                    msg += " (unhealthy)";
                }
                trace!("{}", msg);
            }
            installed
        };
        let check_path = |install_path: &Path, check_symlink: bool| {
            // A postinstall hook's own mise sees its unfinished installation
            // as installed, and only while the hook runs.
            let state_key = tv.state_key();
            if *IN_POSTINSTALL_HOOK {
                return check_path_on_disk(install_path, check_symlink, &state_key);
            }
            install_state::installed_check(
                (
                    install_path.to_path_buf(),
                    tv.request.ba().clone(),
                    state_key.clone(),
                    check_symlink,
                ),
                || check_path_on_disk(install_path, check_symlink, &state_key),
            )
        };
        match tv.request {
            ToolRequest::System { .. } => true,
            _ => {
                // Embedded-aube lock graphs are part of the physical install
                // identity. A version-only request path must never satisfy a
                // graph-locked request for the same top-level version.
                if tv.aube_lock.is_some() || tv.uv_lock.is_some() {
                    return check_path(&tv.install_path(), check_symlink);
                }
                // The identity layout resolves the exact installation for this
                // request. The request's version slot is a compatibility link that
                // can point at only one variant, so it is not consulted.
                if crate::install_layout::resolver::governs(tv) {
                    return check_path(&tv.install_path(), check_symlink);
                }
                // A Version request names its directory after the version as written,
                // so it is known to differ from the resolved version without the disk.
                if let ToolRequest::Version { version, .. } = &tv.request
                    && Path::new(version)
                        .file_name()
                        .is_some_and(|f| f.to_string_lossy() != tv.version)
                {
                    return check_path(&tv.install_path(), check_symlink);
                }
                if let Some(install_path) = tv.request.install_path(config) {
                    // The request's install_path is derived from the REQUEST version
                    // (e.g., "latest" or prefix "1"), which may differ from the resolved
                    // concrete version. If they differ, the request path can refer to a
                    // stale install dir — for channel pins like `@latest` the dir is named
                    // after the channel (`installs/<id>/latest/`) from a prior install that
                    // never got a symlink (e.g., first install ran offline or remote resolution
                    // transiently returned None, leaving tv.version="latest"). We must check
                    // the RESOLVED path instead so that `mise upgrade` re-runs the backend's
                    // install hook and writes the new version to `installs/<id>/<new-version>/`.
                    // The request path decides nothing then, so it is not checked: this runs
                    // several times per tool on every hook-env. A Version request is caught
                    // above, before install_path stats its directory.
                    if matches!(
                        &tv.request,
                        ToolRequest::Version { .. } | ToolRequest::Prefix { .. }
                    ) && install_path
                        .file_name()
                        .is_some_and(|f| f.to_string_lossy() != tv.version)
                    {
                        return check_path(&tv.install_path(), check_symlink);
                    }
                    if check_path(&install_path, true) {
                        return true;
                    }
                }
                check_path(&tv.install_path(), check_symlink)
            }
        }
    }

    /// Whether an explicit install request is already satisfied.
    ///
    /// Most backends are satisfied when the version's install path exists. Some
    /// backends have extra mutable install state outside mise's install path,
    /// such as rustup components and targets.
    async fn is_install_satisfied(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
        check_symlink: bool,
    ) -> Result<bool> {
        Ok(self.is_version_installed(config, tv, check_symlink))
    }

    /// Bring an installed but unsatisfied version back in line with its
    /// request without reinstalling it. Returns `false` when the backend cannot
    /// repair in place, in which case mise reinstalls the version.
    async fn repair_install(&self, _ctx: &InstallContext, _tv: &ToolVersion) -> Result<bool> {
        Ok(false)
    }

    /// Confirm a repaired install now satisfies its request, after the
    /// tool-level `postinstall` script has run.
    async fn verify_repaired_install(
        &self,
        _ctx: &InstallContext,
        _tv: &ToolVersion,
    ) -> Result<()> {
        Ok(())
    }

    /// Confirm a newly installed version still satisfies its request after
    /// tool-level postinstall hooks have run.
    async fn verify_install(&self, _ctx: &InstallContext, _tv: &ToolVersion) -> Result<()> {
        Ok(())
    }

    async fn is_install_satisfied_or_false(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
        check_symlink: bool,
    ) -> bool {
        self.is_install_satisfied(config, tv, check_symlink)
            .await
            .unwrap_or_else(|err| {
                debug!(
                    "is_install_satisfied check failed for {}: {err:#}",
                    tv.style()
                );
                false
            })
    }
    async fn is_version_outdated(&self, config: &Arc<Config>, tv: &ToolVersion) -> bool {
        let latest = match tv.latest_version(config).await {
            Ok(latest) => latest,
            Err(e) => {
                warn!(
                    "Error getting latest version for {}: {:#}",
                    self.ba().to_string(),
                    e
                );
                return false;
            }
        };
        !self.is_version_installed(config, tv, true) || is_outdated_version(&tv.version, &latest)
    }
    fn symlink_path(&self, tv: &ToolVersion) -> Option<PathBuf> {
        let path = tv.install_path();
        if !path.is_symlink() {
            return None;
        }
        // Only skip symlinks pointing within installs (user aliases, not backend-managed)
        if let Ok(Some(target)) = file::resolve_symlink(&path) {
            let target = if target.is_absolute() {
                target
            } else {
                path.parent().unwrap_or(&path).join(&target)
            };
            // Canonicalize to resolve any ".." components before checking.
            // If target doesn't exist (canonicalize fails), don't skip - treat as needing install
            let target = canonicalize_cached(&target)?;
            // Canonicalize INSTALLS too for consistent comparison (handles symlinked data
            // dirs), and the install store, where a version link points.
            for own in [*dirs::INSTALLS, *dirs::INSTALL_STORE] {
                let own = canonicalize_cached(own).unwrap_or(own.to_path_buf());
                if target.starts_with(&own) {
                    return Some(path);
                }
            }
            // Also check shared install directories
            for shared_dir in env::shared_install_dirs() {
                let shared = canonicalize_cached(&shared_dir).unwrap_or(shared_dir.to_path_buf());
                if target.starts_with(&shared) {
                    return Some(path);
                }
            }
        }
        None
    }
    fn list_installed_versions_matching(&self, query: &str) -> Vec<String> {
        let mut versions = self.list_installed_versions();
        // No async config lookup available here; fall back to inline/registry
        // opts, which is the best we have for a sync path.
        let filter = !self.include_prereleases(&self.ba().opts());
        if self.orders_installed_by_release_date() {
            release_dates::sort_installed(self.ba(), &mut versions);
        }
        let mut matches = self.fuzzy_match_filter(versions, query, filter);
        // The source may call a release a pre-release that its name does not.
        if filter {
            matches.retain(|v| {
                v == query || !release_dates::is_version_marked_prerelease(self.ba(), v)
            });
        }
        matches
    }
    /// [`Self::list_installed_versions_matching`] in the order the options of
    /// the request being resolved ask for.
    fn list_installed_versions_matching_for(
        &self,
        query: &str,
        opts: &ToolVersionOptions,
    ) -> Vec<String> {
        let mut versions = self.list_installed_versions_matching(query);
        // The request, not the backend alone, says whether pre-releases are
        // wanted, whether the source marked them or their names say so.
        let marked = |v: &String| release_dates::is_version_marked_prerelease(self.ba(), v);
        if self.include_prereleases(opts) {
            let prereleases = self
                .list_installed_versions()
                .into_iter()
                .filter(|v| VERSION_REGEX.is_match(v) || self.is_backend_prerelease(v) || marked(v))
                .collect();
            let hidden: Vec<String> = self
                .fuzzy_match_filter(prereleases, query, false)
                .into_iter()
                .filter(|v| !versions.contains(v))
                .collect();
            if !hidden.is_empty() {
                versions.extend(hidden);
                install_state::sort_versions(&mut versions);
            }
        } else {
            versions.retain(|v| v == query || !marked(v));
        }
        if self.orders_by_release_date(opts) {
            release_dates::sort_installed(self.ba(), &mut versions);
        } else if self.orders_installed_by_release_date() {
            // Another config entry orders by date; this one does not.
            install_state::sort_versions(&mut versions);
        }
        versions
    }
    async fn list_versions_matching(
        &self,
        config: &Arc<Config>,
        query: &str,
    ) -> eyre::Result<Vec<String>> {
        let opts = config.get_tool_opts_with_overrides(self.ba()).await?;
        self.list_versions_matching_with_selection_options(config, query, &opts, None, false)
            .await
    }

    /// List versions matching a query, optionally filtered by release date.
    /// Use this when you have a `before_date` from ResolveOptions.
    async fn list_versions_matching_with_opts(
        &self,
        config: &Arc<Config>,
        query: &str,
        before_date: Option<Timestamp>,
        refresh: bool,
    ) -> eyre::Result<Vec<String>> {
        let opts = config.get_tool_opts_with_overrides(self.ba()).await?;
        self.list_versions_matching_with_selection_options(
            config,
            query,
            &opts,
            before_date,
            refresh,
        )
        .await
    }
    /// List versions matching a query using the active request's selection options.
    async fn list_versions_matching_with_selection_options(
        &self,
        config: &Arc<Config>,
        query: &str,
        selection_opts: &ToolVersionOptions,
        before_date: Option<Timestamp>,
        refresh: bool,
    ) -> eyre::Result<Vec<String>> {
        let versions = match before_date {
            Some(before) => {
                // Use version info to filter by date
                let versions_with_info = self
                    .list_remote_versions_with_info_with_selection_options(
                        config,
                        selection_opts,
                        refresh,
                    )
                    .await?;
                let filtered = VersionInfo::filter_by_date(versions_with_info, before);
                // Warn if no versions have timestamps
                if filtered.iter().all(|v| v.created_at.is_none()) && !filtered.is_empty() {
                    debug!(
                        "Backend {} does not provide release dates; release-date filter may not work as expected",
                        self.id()
                    );
                }
                filtered.into_iter().map(|v| v.version).collect()
            }
            None => {
                self.list_remote_versions_with_selection_options(config, selection_opts, refresh)
                    .await?
            }
        };
        let filter = !self.include_prereleases(selection_opts);
        let versions = self
            .match_request(config, versions, query, selection_opts, filter)
            .await?;
        let mut versions = self.version_order(selection_opts)?.order(versions);
        // Every caller that resolves a request — `latest`, a prefix, a partial
        // version — takes the last entry of this list, so the cutoff has to be
        // exact by the time it is returned.
        if let Some(before) = before_date {
            self.drop_matches_hidden_by_cutoff(
                config,
                &mut versions,
                before,
                selection_opts,
                query,
            )
            .await?;
        }
        Ok(versions)
    }

    /// The versions a request names by something other than a version prefix, such as a
    /// Java id converted from `.sdkmanrc`, among those listed for `selection_opts`. `None`
    /// matches the request as a prefix, with [`Backend::fuzzy_match_filter`].
    async fn versions_named_by(
        &self,
        _config: &Arc<Config>,
        _query: &str,
        _selection_opts: &ToolVersionOptions,
    ) -> eyre::Result<Option<HashSet<String>>> {
        Ok(None)
    }

    /// The listed versions a request matches: those [`Backend::versions_named_by`]
    /// gives, or else those it matches as a prefix.
    async fn match_request(
        &self,
        config: &Arc<Config>,
        versions: Vec<String>,
        query: &str,
        selection_opts: &ToolVersionOptions,
        filter_prereleases: bool,
    ) -> eyre::Result<Vec<String>> {
        let named = self
            .versions_named_by(config, query, selection_opts)
            .await?;
        Ok(match named {
            Some(named) => versions.into_iter().filter(|v| named.contains(v)).collect(),
            None => self.fuzzy_match_filter(versions, query, filter_prereleases),
        })
    }

    /// Remote versions the release-age cutoff excluded, in listing order.
    ///
    /// Resolution calls this only after a filtered listing already failed to
    /// produce a match, so the remote-version cache is warm and this adds no
    /// fetch. `query` narrows the result exactly as the failed resolution did,
    /// so a prefix request never reports versions it would not have selected
    /// anyway.
    async fn versions_hidden_by_before_date(
        &self,
        config: &Arc<Config>,
        query: &str,
        before: Timestamp,
        selection_opts: Option<&ToolVersionOptions>,
    ) -> eyre::Result<Vec<VersionInfo>> {
        // The active request's options, not the first config entry's: a later
        // entry can enable prereleases that the first one does not.
        let opts = match selection_opts {
            Some(opts) => opts.clone(),
            None => config.get_tool_opts_with_overrides(self.ba()).await?,
        };
        let backend = self.ba().full();
        let hidden: Vec<VersionInfo> = self
            .list_remote_versions_with_info_with_selection_options(config, &opts, false)
            .await?
            .into_iter()
            .map(|mut v| {
                // A version the listing could not afford to date, or dated before
                // it was published, may have been dated on demand while the
                // cutoff was applied. Without that, the versions this message
                // exists to name are exactly the ones it cannot see.
                let exact = on_demand_release_date(&backend, &v.version);
                let floor = release_date_floor(&backend, &v.version);
                apply_release_date(&mut v, exact, floor, before);
                v
            })
            .filter(|v| {
                v.created_at_timestamp()
                    .is_some_and(|created| created >= before)
            })
            .collect();
        let matched: HashSet<String> = self
            .match_request(
                config,
                hidden.iter().map(|v| v.version.clone()).collect(),
                query,
                &opts,
                !self.include_prereleases(&opts),
            )
            .await?
            .into_iter()
            .collect();
        // `latest` resolution falls back to the whole date-filtered list when
        // its numeric pattern matches nothing, so the hidden set has to as
        // well. Otherwise tools tagged `nightly`, `edge` and the like — the
        // ones least likely to make the cutoff obvious — drop back to the bare
        // message this exists to replace.
        let hidden = if matched.is_empty() && query == "latest" {
            hidden
        } else {
            hidden
                .into_iter()
                .filter(|v| matched.contains(&v.version))
                .collect()
        };
        Ok(self
            .version_order(&opts)?
            .order_by(hidden, |v: &VersionInfo| v.version.as_str()))
    }

    /// Select the latest query match using the active request's options.
    async fn latest_version_for_query_with_selection_options(
        &self,
        config: &Arc<Config>,
        query: &str,
        selection_opts: &ToolVersionOptions,
        before_date: Option<Timestamp>,
        refresh: bool,
    ) -> eyre::Result<Option<String>> {
        if let Some(version) = Box::pin(resolve_from_versions_index(
            self,
            config,
            query,
            IndexPick::Request,
            selection_opts,
            before_date,
            refresh,
        ))
        .await
        {
            return Ok(Some(version));
        }
        let mut matches = self
            .list_versions_matching_with_selection_options(
                config,
                query,
                selection_opts,
                before_date,
                refresh,
            )
            .await?;
        if matches.is_empty() && query == "latest" {
            // Fall back to all versions if no match
            matches = self
                .every_version_for_latest(config, selection_opts, before_date, refresh)
                .await?;
        }
        Ok(find_match_in_list(&matches, query))
    }

    /// Whether `info`, or its entry in the cached listing, is a rolling channel.
    async fn is_rolling_listed_version(
        &self,
        config: &Arc<Config>,
        info: &VersionInfo,
        selection_opts: &ToolVersionOptions,
    ) -> eyre::Result<bool> {
        if info.rolling {
            return Ok(true);
        }
        Ok(self
            .list_remote_versions_with_info_with_selection_options(config, selection_opts, false)
            .await?
            .iter()
            .any(|v| v.rolling && v.version == info.version))
    }

    /// Every version `latest` may resolve to, in order, when its numeric
    /// pattern does not describe the tool's releases: the full list after the
    /// prerelease and release-age filters.
    async fn every_version_for_latest(
        &self,
        config: &Arc<Config>,
        selection_opts: &ToolVersionOptions,
        before_date: Option<Timestamp>,
        refresh: bool,
    ) -> eyre::Result<Vec<String>> {
        let versions = match before_date {
            Some(before) => {
                let versions_with_info = self
                    .list_remote_versions_with_info_with_selection_options(
                        config,
                        selection_opts,
                        refresh,
                    )
                    .await?;
                VersionInfo::filter_by_date(versions_with_info, before)
                    .into_iter()
                    .map(|v| v.version)
                    .collect()
            }
            None => {
                self.list_remote_versions_with_selection_options(config, selection_opts, refresh)
                    .await?
            }
        };
        let mut versions = self.version_order(selection_opts)?.order(versions);
        // `list_versions_matching_with_selection_options` does this for the
        // lists it builds; this one is built here.
        if let Some(before) = before_date {
            self.drop_matches_hidden_by_cutoff(
                config,
                &mut versions,
                before,
                selection_opts,
                "latest",
            )
            .await?;
        }
        Ok(versions)
    }

    /// Drop the candidates a release-age cutoff hides but the listing left undated.
    ///
    /// `VersionInfo::filter_by_date` keeps an undated version, so a backend that
    /// could only afford to date part of its listing stops honoring the cutoff
    /// past that point. Ask [`Backend::fetch_version_created_at`] for the dates
    /// that decide the outcome: resolution takes the last entry of an ordered
    /// candidate list, so all it needs is where the hidden candidates at the
    /// end of that list begin.
    ///
    /// Each date can cost a network round trip, and how many versions sit
    /// past the cutoff is up to whoever publishes them (a Go tag on a commit
    /// dated in the future stays too new for good). So search for that point
    /// rather than walk to it: step back from the newest candidate, doubling
    /// the step, until one survives, then bisect the gap. That is a lookup per
    /// hidden version while the cutoff hides one or two, and logarithmic in
    /// the number of candidates when it hides hundreds or all of them.
    ///
    /// The check on what gets returned is exact; picking the *newest* eligible
    /// version is not. A backend whose version order is not chronological can
    /// land on an older version than it strictly had to, which is the safe
    /// direction for a supply-chain cutoff.
    async fn drop_matches_hidden_by_cutoff(
        &self,
        config: &Arc<Config>,
        matches: &mut Vec<String>,
        before: Timestamp,
        selection_opts: &ToolVersionOptions,
        query: &str,
    ) -> eyre::Result<()> {
        if matches.is_empty() {
            return Ok(());
        }
        // Cached from the listing this candidate set was built from.
        let listed = self
            .list_remote_versions_with_info_with_selection_options(config, selection_opts, false)
            .await?;
        let dated: HashSet<&str> = listed
            .iter()
            .filter(|v| v.created_at.is_some())
            .map(|v| v.version.as_str())
            .collect();
        // `filter_by_date` already checked the last dated candidate against
        // the cutoff, so only the undated ones after it are in question:
        // `lo..hi`, where everything from `hi` on is hidden.
        let mut lo = matches
            .iter()
            .rposition(|v| dated.contains(v.as_str()))
            .map_or(0, |i| i + 1);
        let mut hi = matches.len();
        let mut bisecting = false;
        while lo < hi {
            let probe = if bisecting {
                lo + (hi - lo) / 2
            } else {
                // One more than the distance covered so far: 1, 2, 4, 8...
                hi.saturating_sub(matches.len() - hi + 1).max(lo)
            };
            let candidate = &matches[probe];
            let created_at = self
                // A version the request named in full is the user's own choice,
                // not one the cutoff picked, so it needs no warning. `latest` and
                // rolling channels are moving pointers, even when a backend lists
                // one as a literal version, so they are not pins.
                .release_date_for_cutoff(
                    config,
                    candidate,
                    None,
                    before,
                    candidate != query || query == "latest" || self.is_rolling_channel(query),
                )
                .await;
            let info = VersionInfo {
                version: candidate.clone(),
                created_at,
                ..Default::default()
            };
            if info.hidden_by_date(before) {
                debug!(
                    "Dropping {}@{candidate}: released {:?}, after the {before} cutoff",
                    self.id(),
                    info.created_at
                );
                hi = probe;
            } else if info.created_at_timestamp().is_none() {
                // Allowed, and nothing to search by. Settle for it rather than
                // go on asking a source that may take the full timeout to fail.
                hi = probe + 1;
                break;
            } else {
                lo = probe + 1;
                bisecting = true;
            }
        }
        matches.truncate(hi);
        self.drop_matches_published_after_cutoff(config, matches, &listed, before, query)
            .await;
        Ok(())
    }

    /// The release date of `candidate`, read on demand when the listing left it
    /// out, for checking it against `before`. `None` means no date could be
    /// found; the version is then allowed, and recorded for the install-time
    /// warning. `listed` is the dated entry this lookup refines, for a backend
    /// with a [`Backend::max_publish_delay`].
    async fn release_date_for_cutoff(
        &self,
        config: &Arc<Config>,
        candidate: &str,
        listed: Option<&VersionInfo>,
        before: Timestamp,
        record_unchecked: bool,
    ) -> Option<String> {
        let backend = self.ba().full();
        let tool = self.ba().short.clone();
        // Reuse an answer this run already paid for; the error message
        // below asks for the same versions again.
        let known = on_demand_release_date(&backend, candidate).or_else(|| {
            release_date_floor(&backend, candidate)
                .filter(|at_least| released_after(at_least, before))
        });
        let created_at = match known {
            Some(created_at) => Some(created_at),
            None => match self.fetch_version_created_at(config, candidate).await {
                Ok(created_at) => {
                    let created_at = created_at.map(|published| {
                        plausible_publish_time(self.max_publish_delay(), listed, published)
                    });
                    remember_on_demand_release_date(&backend, candidate, created_at.as_deref());
                    if created_at.is_none() && record_unchecked {
                        note_undated_release(&tool, candidate, before, None);
                    }
                    created_at
                }
                // Part of a date is enough to hold a version back, never to pass it
                Err(err)
                    if err
                        .downcast_ref::<PartialReleaseDate>()
                        .is_some_and(|partial| released_after(&partial.at_least, before)) =>
                {
                    let at_least = err
                        .downcast_ref::<PartialReleaseDate>()
                        .map(|partial| partial.at_least.clone());
                    // A later lookup may read nothing at all
                    remember_release_date_floor(&backend, candidate, at_least.as_deref());
                    at_least
                }
                Err(err) => {
                    // Allow a version whose date could not be read, the same as
                    // one from a backend that has no dates at all. These lookups
                    // reach the network one candidate at a time, so failing the
                    // resolution here would turn a slow proxy or VCS host into
                    // an install error for a request that resolved fine before
                    // the cutoff could be checked at all. Record it for the
                    // install-time warning, like an undated version: resolution
                    // also runs for `mise env` and `mise ls`.
                    debug!(
                        "{}@{candidate}: could not read its release date to check the {before} cutoff, allowing it: {err:#}",
                        self.id()
                    );
                    if record_unchecked {
                        note_undated_release(&tool, candidate, before, Some(format!("{err:#}")));
                    }
                    None
                }
            },
        };
        if created_at.is_some() {
            // A lookup that failed earlier may have left a record; this one
            // checked the cutoff, so the install must not say it could not.
            clear_undated_release(&tool, candidate);
        }
        created_at
    }

    /// Get the latest version, optionally filtered by release date.
    ///
    /// `latest_stable_version` may use backend-specific fast paths (dist tags,
    /// latest release endpoints, plugin scripts). If the fast path returns
    /// `None`, fall back to the shared version-list path here instead of
    /// duplicating that fallback in each backend. When a cutoff is active,
    /// accept the fast path result only when remote-version metadata verifies
    /// that the candidate is older than the cutoff.
    async fn latest_version(
        &self,
        config: &Arc<Config>,
        query: Option<String>,
        before_date: Option<Timestamp>,
    ) -> eyre::Result<Option<String>> {
        self.latest_version_with_refresh(config, query, before_date, false)
            .await
    }

    /// Get the latest version without applying release-date cutoffs.
    ///
    /// This is intended for diagnostics that compare a date-filtered result
    /// with the absolute latest result. Normal resolution should use
    /// `latest_version` so global, per-tool, and default release-age cutoffs are
    /// honored.
    async fn latest_version_unfiltered(
        &self,
        config: &Arc<Config>,
        query: Option<String>,
    ) -> eyre::Result<Option<String>> {
        let opts = config.get_tool_opts_with_overrides(self.ba()).await?;
        self.latest_version_unfiltered_with_selection_options(config, query, &opts)
            .await
    }

    /// Get the latest version for a request without applying release-age cutoffs.
    async fn latest_version_unfiltered_with_selection_options(
        &self,
        config: &Arc<Config>,
        query: Option<String>,
        selection_opts: &ToolVersionOptions,
    ) -> eyre::Result<Option<String>> {
        let resolved_query = query.as_deref().unwrap_or("latest");
        self.version_order(selection_opts)?;
        if self.should_use_latest_stable_fast_path(resolved_query, selection_opts) {
            if let Some(info) = self.latest_stable_version_info(config).await? {
                return Ok(Some(info.version));
            }
            if let Some(version) = self.latest_stable_version(config).await? {
                return Ok(Some(version));
            }
        }
        self.latest_version_for_query_with_selection_options(
            config,
            resolved_query,
            selection_opts,
            None,
            false,
        )
        .await
    }

    /// Like `latest_version` but with explicit refresh control. Pass
    /// `refresh = true` to re-fetch the remote-versions list (unless it was
    /// written within `REFRESH_REUSES_LISTS_NEWER_THAN`) when falling back to
    /// the full version-list path. The `latest_stable_version` fast
    /// path is still tried first — it queries canonical upstream endpoints
    /// (e.g. GitHub's `/releases/latest`, npm dist tags) which are
    /// authoritative and not subject to the local version-list cache, so
    /// skipping it would actually return *older* results than refreshing the
    /// list (which itself may go through a versions-host cache).
    async fn latest_version_with_refresh(
        &self,
        config: &Arc<Config>,
        query: Option<String>,
        before_date: Option<Timestamp>,
        refresh: bool,
    ) -> eyre::Result<Option<String>> {
        let opts = config.get_tool_opts_with_overrides(self.ba()).await?;
        self.latest_version_with_selection_options(config, query, &opts, before_date, refresh)
            .await
    }

    /// Whether the active request can use a backend's stable-latest shortcut.
    fn should_use_latest_stable_fast_path(
        &self,
        query: &str,
        selection_opts: &ToolVersionOptions,
    ) -> bool {
        // `published_at` picks the release published most recently, which is not
        // necessarily the one the upstream marks as latest.
        query == "latest"
            && !self.include_prereleases(selection_opts)
            && !self
                .version_order(selection_opts)
                .is_ok_and(|order| order == VersionOrder::PublishedAt)
    }

    /// Get the latest version using the active request's candidate-selection options.
    async fn latest_version_with_selection_options(
        &self,
        config: &Arc<Config>,
        query: Option<String>,
        selection_opts: &ToolVersionOptions,
        before_date: Option<Timestamp>,
        refresh: bool,
    ) -> eyre::Result<Option<String>> {
        let before_date = effective_latest_before_date(self, selection_opts, before_date)?;
        let resolved_query = query.as_deref().unwrap_or("latest");
        let mut fallback_refresh = refresh;
        self.version_order(selection_opts)?;
        let latest = if self.should_use_latest_stable_fast_path(resolved_query, selection_opts) {
            match self
                .latest_stable_version_info_before(config, before_date)
                .await?
            {
                Some(info) => Some(info),
                None => self
                    .latest_stable_version(config)
                    .await?
                    .map(|version| VersionInfo {
                        version,
                        ..Default::default()
                    }),
            }
        } else {
            None
        };
        if let Some(latest) = latest {
            let version = latest.version.clone();
            match before_date {
                Some(before) => {
                    let allowed = if latest.created_at.is_some() {
                        latest_stable_candidate_allowed_by_before_date(
                            &version,
                            Some(&latest),
                            before,
                        )
                    } else {
                        let versions = self
                            .list_remote_versions_with_info_with_selection_options(
                                config,
                                selection_opts,
                                refresh,
                            )
                            .await?;
                        fallback_refresh = false;
                        let info = versions.iter().find(|v| v.version == version);
                        if info.is_some_and(|v| v.created_at.is_none()) {
                            // The listing left it undated: ask for its date the way
                            // the list path does, so a backend that dates only part
                            // of a listing still holds back a too-new stable pick.
                            let dated = VersionInfo {
                                version: version.clone(),
                                created_at: self
                                    .release_date_for_cutoff(config, &version, None, before, true)
                                    .await,
                                ..Default::default()
                            };
                            latest_stable_candidate_allowed_by_before_date(
                                &version,
                                Some(&dated),
                                before,
                            )
                        } else {
                            latest_stable_candidate_allowed_by_before_date(&version, info, before)
                        }
                    };
                    if allowed {
                        return Ok(Some(version));
                    }
                    // The `latest` pattern only matches versions that start
                    // with a digit. When the tool's own latest release does
                    // not, its releases are named some other way (Odin's
                    // `dev-2026-11a`), and the numeric matches are whatever
                    // old releases happened to be numbered: Odin's `0.12.0`
                    // from 2020. Pick from every version the cutoff allows.
                    //
                    // A rolling channel (Rust's `stable` behind a mirror) says
                    // nothing about how releases are named, and the full list
                    // would also offer its sibling channels (`beta`, `nightly`).
                    if !fuzzy_version_matches("latest", &version)
                        && !self
                            .is_rolling_listed_version(config, &latest, selection_opts)
                            .await?
                    {
                        // A stable request still leaves out what the shared
                        // matcher would treat as a pre-release, unless the
                        // listing says it is not one, and moving channels.
                        let flagged: HashMap<String, VersionInfo> = self
                            .list_remote_versions_with_info_with_selection_options(
                                config,
                                selection_opts,
                                fallback_refresh,
                            )
                            .await?
                            .into_iter()
                            .map(|v| (v.version.clone(), v))
                            .collect();
                        let versions: Vec<String> = self
                            .every_version_for_latest(
                                config,
                                selection_opts,
                                before_date,
                                fallback_refresh,
                            )
                            .await?
                            .into_iter()
                            .filter(|v| {
                                let info = flagged.get(v);
                                if info.is_some_and(|i| i.rolling) {
                                    return false;
                                }
                                let stable_by_flag =
                                    info.is_some_and(|i| i.prerelease == Some(false));
                                (stable_by_flag || !VERSION_REGEX.is_match(v))
                                    && !self.is_backend_prerelease(v)
                            })
                            .collect();
                        return Ok(find_match_in_list(&versions, resolved_query));
                    }
                }
                None => return Ok(Some(version)),
            }
        }
        self.latest_version_for_query_with_selection_options(
            config,
            resolved_query,
            selection_opts,
            before_date,
            fallback_refresh,
        )
        .await
    }
    fn latest_installed_version(&self, query: Option<String>) -> eyre::Result<Option<String>> {
        self.latest_installed_version_for(query, &Config::installed_tool_opts(self.ba()))
    }

    /// [`Self::latest_installed_version`] in the order the options of the
    /// request being resolved ask for.
    fn latest_installed_version_for(
        &self,
        query: Option<String>,
        selection_opts: &ToolVersionOptions,
    ) -> eyre::Result<Option<String>> {
        match query {
            Some(query) => {
                let matches = self.list_installed_versions_matching_for(&query, selection_opts);
                Ok(find_match_in_list(&matches, &query))
            }
            None => {
                // Lazy backend loading keeps the request's primary (user) install
                // path, even when the only installed versions live in a system or
                // shared directory. Install state has already applied that fallback
                // and records the directory that supplied the tool.
                let installs_path = release_dates::installs_path(self.ba());
                let by_date = self.orders_by_release_date(selection_opts);
                let filter = !self.include_prereleases(selection_opts);
                let installed_symlink = installs_path.join("latest");
                let recorded = release_dates::any_recorded(self.ba());
                // The generated `latest` link leaves pre-releases out, so it
                // only answers a request that leaves them out too. Once release
                // dates are stored, a link may follow them or predate them, so
                // it answers neither order.
                if filter
                    && !by_date
                    && !recorded
                    && installed_symlink.exists()
                    && let Some(target) = file::resolve_symlink(&installed_symlink)?
                {
                    let version = target
                        .file_name()
                        .ok_or_else(|| eyre!("Invalid symlink target"))?
                        .to_string_lossy()
                        .to_string();
                    // A `latest` link written before the backend could tell this
                    // version is a pre-release must not keep winning, and neither
                    // may one left pointing into an interrupted install.
                    if !self.is_backend_prerelease(&version)
                        && !install_state::is_incomplete(self.ba(), &version)
                    {
                        return Ok(Some(version));
                    }
                }
                let mut installed = file::dir_subdirs(&installs_path)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|v| !v.starts_with('.'))
                    .filter(|v| !is_runtime_symlink(&installs_path.join(v)))
                    .filter(|v| {
                        // An identity-layout version is a link, and its marker is
                        // keyed by the installation the link names.
                        let key =
                            crate::install_layout::resolver::link_target(&installs_path.join(v))
                                .and_then(|install| {
                                    install.file_name().map(|n| n.to_string_lossy().to_string())
                                })
                                .unwrap_or_else(|| v.clone());
                        !install_state::is_incomplete(self.ba(), &key)
                    })
                    .filter(|v| v != "latest")
                    .collect_vec();
                install_state::sort_versions(&mut installed);
                if by_date {
                    release_dates::sort_installed(self.ba(), &mut installed);
                }
                // Prefer a stable install, but a tool that only publishes
                // pre-releases (an npm package whose `latest` dist-tag is an rc)
                // must still resolve `latest` to what is installed.
                // Standing in for the link means leaving out what it leaves
                // out: pre-releases known by their name or marked by the source.
                let is_prerelease = |v: &str| {
                    self.is_backend_prerelease(v)
                        || recorded && VERSION_REGEX.is_match(v)
                        || release_dates::is_version_marked_prerelease(self.ba(), v)
                };
                Ok(installed
                    .iter()
                    .rfind(|v| !filter || !is_prerelease(v))
                    .or(installed.last())
                    .cloned())
            }
        }
    }

    /// Get version info for a specific version (including checksum for rolling releases)
    async fn get_version_info(&self, config: &Arc<Config>, version: &str) -> Option<VersionInfo> {
        let versions = match self.list_remote_versions_with_info(config).await {
            Ok(v) => v,
            Err(_) => return None,
        };
        versions.into_iter().find(|v| v.version == version)
    }

    /// Where to read about `version`, which `latest_version` just resolved
    /// for `query`.
    ///
    /// A plain `latest` without prereleases came from the stable-latest
    /// shortcut, which carries the release URL. The remote listing has not
    /// been read on that path, so fetching it first costs a request (for
    /// `github:` a page of releases) to learn what the shortcut already says,
    /// and it can trail the shortcut and miss the freshest release. A URL in a
    /// listing some earlier command cached is still read first, since that
    /// costs no request where asking the shortcut again might (`go:` does not
    /// cache it). Every other query was resolved from the listing, which is
    /// then cached, so that is asked first.
    async fn resolved_release_url(
        &self,
        config: &Arc<Config>,
        version: &str,
        query: &str,
        selection_opts: &ToolVersionOptions,
    ) -> Option<String> {
        let shortcut = async || {
            self.latest_stable_version_info(config)
                .await
                .ok()
                .flatten()
                // Only if it is describing the version actually being reported.
                .filter(|info| info.version == version)
                .map(|info| info.release_url)
        };
        let listed = async || {
            self.get_version_info(config, version)
                .await
                .map(|info| info.release_url)
        };
        if self.should_use_latest_stable_fast_path(query, selection_opts) {
            if let Some(release_url) = self
                .cached_version_info(config, version)
                .await
                .and_then(|info| info.release_url)
            {
                return Some(release_url);
            }
            match shortcut().await {
                Some(release_url) => release_url,
                None => listed().await.flatten(),
            }
        } else {
            match listed().await {
                Some(release_url) => release_url,
                None => shortcut().await.flatten(),
            }
        }
    }

    /// `version` from the remote listing as already cached, stale or not,
    /// without fetching anything.
    async fn cached_version_info(
        &self,
        config: &Arc<Config>,
        version: &str,
    ) -> Option<VersionInfo> {
        let resolved_opts = config
            .resolve_tool_opts_with_overrides(self.ba())
            .await
            .ok()?;
        let has_local_version_listing_override = has_local_version_listing_option_override(
            &resolved_opts,
            self.remote_version_listing_tool_option_keys(),
        );
        let cache_context = self
            .remote_version_cache_context_for(
                config,
                resolved_opts.effective(),
                has_local_version_listing_override,
            )
            .await
            .ok()?;
        let cache = match cache_context.as_deref() {
            Some(context) => self.get_remote_version_cache_with_context(Some(context)),
            None => self.get_remote_version_cache(),
        };
        let versions = cache.lock().await.get_cached().ok()?;
        versions.into_iter().find(|v| v.version == version)
    }

    /// Whether the backend's installer updates an already installed rolling
    /// version in place. When it does, a rolling reinstall skips the uninstall
    /// that would otherwise precede it, so a failed install leaves the old
    /// version usable (rustup shares one toolchain between projects).
    fn updates_rolling_version_in_place(&self) -> bool {
        false
    }

    /// Check if a rolling version has changed (by comparing checksums)
    /// Returns true if the version should be updated
    async fn is_rolling_version_outdated(&self, config: &Arc<Config>, tv: &ToolVersion) -> bool {
        use crate::toolset::install_state;

        let version = tv.request.version();

        // A rolling release keeps its name, so it resolves to itself (`nightly`
        // installs as `nightly`). A request that resolved to some other
        // version (`latest` to `1.8.2`) is not one: the checksum below would
        // compare `1.8.2`'s install against whatever `latest` names upstream.
        // Answer that without the listing, which a `latest` resolved by the
        // stable-latest shortcut has not otherwise fetched.
        if tv.version != version {
            return false;
        }

        // Get the latest version info
        let version_info = match self.get_version_info(config, &version).await {
            Some(v) if v.rolling => v,
            _ => return false, // Not rolling or not found
        };

        // The versions host carries the platform-independent rolling bit, but
        // not the checksum because release assets vary by OS and architecture.
        // Fetch direct backend metadata only for rolling entries that need it.
        let latest_checksum = match version_info.checksum {
            Some(checksum) => checksum,
            None if Settings::get().offline() => {
                trace!(
                    "No cached checksum available for rolling version {} while offline",
                    version
                );
                return false;
            }
            None => match crate::toolset::with_safe_mode_tool_scope(
                self.ba(),
                self._list_remote_versions(config),
            )
            .await
            {
                Ok(versions) => match versions
                    .into_iter()
                    .find(|info| info.version == version && info.rolling)
                    .and_then(|info| info.checksum)
                {
                    Some(checksum) => checksum,
                    None => {
                        trace!(
                            "No checksum available for rolling version {}, cannot detect updates",
                            version
                        );
                        return false;
                    }
                },
                Err(err) => {
                    debug!(
                        "Failed to fetch direct metadata for rolling version {}: {err:#}",
                        version
                    );
                    return false;
                }
            },
        };

        // Compare with stored checksum
        let stored_checksum = install_state::read_checksum(&tv.install_path());
        match stored_checksum {
            Some(stored) if stored == latest_checksum => {
                trace!("Rolling version {} checksum unchanged", version);
                false
            }
            Some(stored) => {
                trace!(
                    "Rolling version {} checksum changed: {} -> {}",
                    version, stored, latest_checksum
                );
                true
            }
            None => {
                trace!(
                    "No stored checksum for rolling version {}, assuming outdated",
                    version
                );
                true
            }
        }
    }

    fn purge(&self, pr: &dyn SingleReport) -> eyre::Result<()> {
        crate::install_layout::resolver::purge_installs(self.ba())?;
        remove_all_with_progress(self.ba().installs_path(), pr)?;
        remove_all_with_progress(self.ba().cache_path(), pr)?;
        remove_all_with_progress(self.ba().downloads_path(), pr)?;
        install_state::clear_incomplete_markers(self.ba())?;
        Ok(())
    }
    fn get_aliases(&self) -> eyre::Result<BTreeMap<String, String>> {
        Ok(BTreeMap::new())
    }

    /// Resolves a version alias that depends on remote data, such as an `lts`
    /// channel that moves with each release. `get_aliases` is synchronous and
    /// runs on every config load, so it can only hold fixed mappings.
    ///
    /// Config-defined and `get_aliases` entries win; this is asked last, and
    /// `None` leaves the version as written.
    async fn resolve_dynamic_alias(&self, _version: &str) -> eyre::Result<Option<String>> {
        Ok(None)
    }

    /// Returns a list of idiomatic filenames for this tool.
    ///
    /// This method is additive:
    /// 1. It calls `_idiomatic_filenames` to get backend-specific filenames.
    /// 2. It checks the Registry for any additional filenames defined there.
    async fn idiomatic_filenames(&self) -> Result<Vec<String>> {
        let mut filenames = self._idiomatic_filenames().await?;
        if let Some(rt) = REGISTRY.get(self.id()) {
            filenames.extend(rt.idiomatic_files.iter().map(|f| f.path.to_string()));
        }
        filenames = filenames.into_iter().unique().collect();
        Ok(filenames)
    }

    /// Backend-specific implementation for `idiomatic_filenames`.
    /// Override this to provide native idiomatic filenames for the backend.
    async fn _idiomatic_filenames(&self) -> Result<Vec<String>> {
        Ok(vec![])
    }

    /// Parses an idiomatic version file to extract the version.
    ///
    /// This handles special files like `package.json` which are parsed natively to avoid
    /// every backend needing to implement `package.json` support. For other files, it
    /// delegates to `_parse_idiomatic_file`.
    async fn parse_idiomatic_file(&self, path: &Path) -> eyre::Result<Vec<String>> {
        if let Some(versions) = REGISTRY
            .get(self.id())
            .map(|rt| parse_matching_registry_idiomatic_file(path, rt.idiomatic_files))
            .transpose()?
            .flatten()
        {
            return Ok(versions);
        }
        if crate::config::config_file::idiomatic_version::package_json::is_package_json(path) {
            return crate::config::config_file::idiomatic_version::package_json::parse(
                path,
                self.id(),
            );
        }
        self._parse_idiomatic_file(path).await
    }

    /// Parses an idiomatic version file to extract versions plus backend options
    /// implied by that file.
    async fn parse_idiomatic_file_with_options(
        &self,
        path: &Path,
    ) -> eyre::Result<Vec<(String, ToolVersionOptions)>> {
        let versions = if let Some(versions) = REGISTRY
            .get(self.id())
            .map(|rt| parse_matching_registry_idiomatic_file(path, rt.idiomatic_files))
            .transpose()?
            .flatten()
        {
            versions
                .into_iter()
                .map(|version| (version, None))
                .collect()
        } else if crate::config::config_file::idiomatic_version::package_json::is_package_json(path)
        {
            crate::config::config_file::idiomatic_version::package_json::parse_with_options(
                path,
                self.id(),
            )?
        } else {
            self._parse_idiomatic_file_with_options(path).await?
        };
        // Each version gets its own copy of the options, so a file over the limit is refused
        // before they are copied.
        crate::config::config_file::ensure_tool_request_count(path, versions.len())?;
        let options = self.ba().opts();
        versions
            .into_iter()
            .map(|(version, file_options)| {
                let mut options = options.clone();
                if let Some(file_options) = file_options {
                    // Idiomatic version files are read without trust, and
                    // `mise use` can copy these options into a mise.toml,
                    // which renders option values as templates once trusted.
                    if file_options
                        .opts_as_strings()
                        .values()
                        .any(|value| contains_template_syntax(value))
                    {
                        bail!(
                            "tool options from {} contain template syntax",
                            display_path(path)
                        );
                    }
                    options.apply_overrides(&file_options);
                }
                Ok((version, options))
            })
            .collect()
    }

    /// Backend-specific implementation for `parse_idiomatic_file_with_options`.
    /// Backends overriding this should only parse the file and return options
    /// implied by the file itself. Return `None` when a parsed version has no
    /// file-specific options. The public wrapper merges any returned options
    /// with `self.ba().opts()` so registry, alias, and backend defaults are
    /// preserved centrally.
    async fn _parse_idiomatic_file_with_options(
        &self,
        path: &Path,
    ) -> eyre::Result<Vec<IdiomaticVersion>> {
        Ok(self
            .parse_idiomatic_file(path)
            .await?
            .into_iter()
            .map(|version| (version, None))
            .collect())
    }

    /// Backend-specific implementation for `parse_idiomatic_file`.
    /// Default implementation reads the file and treats each whitespace-separated token as a version.
    /// Override to provide format-specific parsing; return `Err` on real failures so the plugin is skipped.
    async fn _parse_idiomatic_file(&self, path: &Path) -> eyre::Result<Vec<String>> {
        let contents = file::read_to_string(path)?;
        let normalized = normalize_idiomatic_contents(&contents);
        if normalized.is_empty() {
            return Ok(vec![]);
        }
        // Counted before any version is allocated: the file can be megabytes of short tokens.
        crate::config::config_file::ensure_tool_request_count(
            path,
            normalized.split_whitespace().count(),
        )?;
        Ok(normalized
            .split_whitespace()
            .map(|s| s.to_string())
            .collect())
    }

    fn plugin(&self) -> Option<&PluginEnum> {
        None
    }

    async fn install_version(
        &self,
        ctx: InstallContext,
        tv: ToolVersion,
    ) -> eyre::Result<ToolVersion> {
        // Before anything is keyed by the version: it names the install directory, which plugin
        // hooks put into shell commands, and backends format it into download URLs.
        if tv.request.uses_resolved_version_as_pathname() {
            crate::toolset::tool_request::validate_installable_version(&tv.version)?;
        }
        // Read through the BackendArg so a tool alias reaches the registry entry.
        if let Some((short, reason)) = self.ba().registry_deprecation() {
            warn_once!("{short} is deprecated: {reason}");
        }
        // Toolset installs preflight these options before doing any work, but direct callers
        // such as `install-into` must be protected here too, before `prepare_install_version`,
        // which can already run a package manager with the request's `install_env`.
        tv.request.ensure_safe_install_options()?;
        let graph_install_is_current = !ctx.locked
            && !ctx.force
            && (tv.uv_lock.is_some() || tv.aube_lock.is_some())
            && self
                .is_install_satisfied_or_false(&ctx.config, &tv, true)
                .await;
        let mut tv = if graph_install_is_current {
            if let Some(graph) = &tv.uv_lock {
                graph.warn_if_missing();
            }
            if let Some(graph) = &tv.aube_lock {
                graph.warn_if_missing();
            }
            tv
        } else {
            self.prepare_install_version(&ctx, tv).await?
        };
        if let Some(spec) = self.option_spec() {
            // A tool stub file adds its own `bin` field to the tool's options.
            let stub_keys: &[&str] =
                if matches!(tv.request.source(), crate::toolset::ToolSource::ToolStub(_)) {
                    &["bin"]
                } else {
                    &[]
                };
            spec.check(
                &crate::install_layout::resolver::redact_credentials(&self.ba().short),
                &self.get_type(),
                &tv.request.options(),
                stub_keys,
            )?;
        }

        // Check for --locked mode: if enabled and no lockfile URL exists, fail early
        // Exempt tool stubs from lockfile requirements since they are ephemeral
        // Also exempt backends that don't support URL locking (e.g., Rust uses rustup)
        // This must run before the dry-run check so that --locked --dry-run still validates
        let settings = Settings::get();
        if ctx.locked && settings.lockfile == Some(false) {
            bail!(
                "locked mode requires lockfile to be enabled\n\
                hint: Remove `lockfile = false` or set `lockfile = true`, or disable locked mode"
            );
        }
        if ctx.locked && self.requires_lockfile_url(&tv) {
            if settings.locked_require_checksum.is_some() {
                deprecated_at!(
                    "2027.10.0",
                    "2028.10.0",
                    "setting.locked_require_checksum",
                    "locked_require_checksum is no longer needed: locked mode always requires a lockfile checksum. Remove the setting."
                );
            }
            let platform_key = self.get_platform_key_for(&tv);
            let locked_platform = tv.lock_platforms.get(&platform_key);
            if let Some(err) = self
                .locked_entry_error(&tv, &platform_key, locked_platform)
                .or_else(|| {
                    self.locked_dependencies_error(&ctx.config, &tv, &platform_key, locked_platform)
                })
            {
                return Err(err);
            }
        }

        // A rolling release (e.g. a `nightly` tag) keeps the same version string,
        // so its install dir already existing does NOT mean it's up-to-date.
        let rolling_reinstall = !ctx.force
            && self.is_version_installed(&ctx.config, &tv, true)
            && self.is_rolling_version_outdated(&ctx.config, &tv).await;

        // Handle dry-run mode early to avoid plugin installation
        if ctx.dry_run {
            use crate::ui::progress_report::ProgressIcon;
            let satisfied = !ctx.force
                && self
                    .is_install_satisfied_or_false(&ctx.config, &tv, true)
                    .await
                && !rolling_reinstall;
            tv.install_satisfied = Some(satisfied);
            if satisfied {
                ctx.pr
                    .finish_with_icon("already installed".into(), ProgressIcon::Skipped);
            } else {
                // Only when an install would actually happen. Asking whether an already-installed
                // tool *could* be installed is a different question, and answering it here would
                // start failing `--dry-run` on machines whose tools predate a registry
                // restriction -- for an install that is not going to be attempted.
                self.verify_install_feasible(&ctx, &tv).await?;
                ctx.pr
                    .finish_with_icon("would install".into(), ProgressIcon::Skipped);
            }
            return Ok(tv);
        }

        // Identity layout: choose (and reserve) the directory this install goes into
        // before anything is keyed by it. A legacy install, an explicit
        // destination, or a request the layout does not cover returns `None`
        // and keeps its legacy path.
        let allocated =
            crate::install_layout::resolver::allocate(&tv, ctx.force || rolling_reinstall)?;
        if let Some(allocated) = &allocated {
            tv.install_path = Some(allocated.dir.clone());
        } else if let Some(legacy) = crate::install_layout::resolver::legacy_in_place(&tv) {
            // A legacy install is refreshed where it is. Its path is fixed now: a
            // forced reinstall removes it first, and the path would otherwise
            // resolve to a hashed directory that nothing records.
            tv.install_path = Some(legacy);
        }

        #[cfg(unix)]
        if tv.install_path_is_explicit
            && env::install_path_category(&tv.install_path()) == env::InstallPathCategory::System
            && crate::system_install::needs_elevation(&tv.install_path())
            && (ctx.force
                || rolling_reinstall
                || !self
                    .is_install_satisfied_or_false(&ctx.config, &tv, true)
                    .await)
        {
            let mut ctx = ctx;
            ctx.force |= rolling_reinstall;
            return crate::system_install::install(self, ctx, tv).await;
        }

        if let Some(plugin) = self.plugin() {
            plugin.is_installed_err()?;
        }

        // Incomplete markers are keyed by logical tool/version rather than by
        // the physical install path. Use the same logical key as link and
        // uninstall so shared and system installs cannot have their marker
        // cleared while an install is still in progress.
        let state_version = tv.state_key();
        // An identity-layout installation is shared by every spelling of its tool, so
        // it is locked by its own directory as well as by this tool's state below.
        let mut _identity_lock = block_on_lock(|| {
            crate::install_layout::resolver::lock_install(&tv.install_path(), &|pid| {
                ctx.pr.set_message(install_lock_wait_message(pid));
            })
        })?;
        // Another mise may be installing this exact version. Say so while we
        // wait on it: a row that sits in "resolving" for a minute looks hung.
        let mut _state_lock = Some(block_on_lock(|| {
            install_state::lock_tool_version_with_notice(tv.ba(), &state_version, &|pid| {
                ctx.pr.set_message(install_lock_wait_message(pid));
            })
        })?);
        // Another mise may have finished installing while we waited for the lock. The
        // installed versions this process memoized before then are stale, and the
        // configured install dependencies of later tools resolve against them.
        install_state::reset_tools();

        let mut install_satisfied = self
            .is_install_satisfied_or_false(&ctx.config, &tv, true)
            .await
            && !rolling_reinstall;

        // An identity-layout installation found in a read-only shared root, or a
        // variant standing in for a bare version, is used as it is; anything that
        // would write (a forced or incompatible install, or a postinstall hook that
        // runs even when nothing is installed) is allocated afresh in the primary
        // root first, before it can touch that directory.
        let mut allocated = allocated;
        let always_postinstall = tv
            .request
            .options()
            .postinstall()
            .is_some_and(|(_, always)| always);
        if allocated.as_ref().is_some_and(|a| a.read_only)
            && (ctx.force || rolling_reinstall || !install_satisfied || always_postinstall)
        {
            let mut bare = tv.clone();
            bare.install_path = None;
            allocated = crate::install_layout::resolver::allocate(&bare, true)?;
            tv.install_path = allocated.as_ref().map(|a| a.dir.clone());
            install_satisfied = false;
            // The destination is now the primary directory: lock that one before
            // anything is changed in it. Locks are always taken installation first,
            // then the tool's state, so the state lock is released and retaken
            // for the new destination. (A shared root is never locked.)
            _state_lock = None;
            _identity_lock = None;
            _identity_lock = block_on_lock(|| {
                crate::install_layout::resolver::lock_install(&tv.install_path(), &|pid| {
                    ctx.pr.set_message(install_lock_wait_message(pid));
                })
            })?;
            _state_lock = Some(block_on_lock(|| {
                install_state::lock_tool_version_with_notice(tv.ba(), &tv.state_key(), &|pid| {
                    ctx.pr.set_message(install_lock_wait_message(pid));
                })
            })?);
        }

        // If the install path resolved to a shared dir (but wasn't explicitly set via
        // --system/--shared), redirect forced or incompatible installs to the primary dir
        // to avoid modifying shared installs.
        if (ctx.force || !install_satisfied)
            && tv.install_path.is_none()
            && env::install_path_category(&tv.install_path()) != env::InstallPathCategory::Local
        {
            tv.install_path = Some(tv.ba().installs_path().join(tv.tv_pathname()));
            install_satisfied = false;
        }

        let will_uninstall = (ctx.force
            || (rolling_reinstall && !self.updates_rolling_version_in_place()))
            && self.is_version_installed(&ctx.config, &tv, true);

        if install_satisfied && !will_uninstall {
            // A satisfied identity-layout install is shared: make sure this tool
            // has its version link, and remember a lockfile pin that adopted it.
            if let Err(err) = crate::install_layout::resolver::note_reuse(&tv) {
                warn!("could not record the use of {}: {err:#}", tv.style());
            }
            if let Some((script, true)) = tv.request.options().postinstall() {
                tv.install_satisfied = Some(true);
                ctx.pr
                    .set_message("running custom postinstall hook".to_string());
                self.run_postinstall_hook(&ctx, &tv, script).await?;
                ctx.pr.finish_with_icon(
                    "postinstall complete".to_string(),
                    crate::ui::progress_report::ProgressIcon::Skipped,
                );
            } else {
                ctx.pr.finish_with_icon(
                    "already installed".into(),
                    crate::ui::progress_report::ProgressIcon::Skipped,
                );
            }
            return Ok(tv);
        }
        // The scheduler has released this tool only after its in-batch dependencies
        // succeeded. Validate configured dependencies before replacing the target or
        // creating any of its install directories, then reuse the stored context in
        // backend and tool-level hooks.
        ctx.dependency_context(&tv.request).await?;

        // From here the install writes into its directory: repairing it in place
        // or installing it afresh.
        if let Some(allocated) = &allocated {
            crate::install_layout::resolver::note_writing(allocated)?;
        }

        // Repair in place before anything below removes the working install.
        if !ctx.force
            && !rolling_reinstall
            && !will_uninstall
            && self.is_version_installed(&ctx.config, &tv, true)
            && self.repair_install(&ctx, &tv).await?
        {
            // The installation is complete as it stands; make sure its version link and
            // any lockfile pin are recorded.
            crate::install_layout::resolver::note_satisfied(&tv);
            self.finish_install_changes(&ctx, &tv).await?;
            self.verify_repaired_install(&ctx, &tv).await?;
            install_state::clear_incomplete_marker_best_effort(tv.ba(), &tv.state_key());
            ctx.pr.finish_with_message("updated".to_string());
            return Ok(tv);
        }

        // Query backend for its operation plan and set up progress tracking
        let mut weights = self.install_operation_weights(&tv, &ctx).await;
        if will_uninstall {
            // Removing the old install is bookkeeping next to fetching the new
            // one, so it leads the plan with a small share.
            weights.insert(0, UNINSTALL_OPERATION_WEIGHT);
        }
        ctx.pr.start_operations_weighted(&weights);

        if will_uninstall {
            // A reinstall runs no uninstall commands, and the old record goes with
            // the old files, so that a failed replacement is not left holding it.
            let install_path = tv.install_path();
            let record = crate::tool_uninstall_hooks::record_of(&install_path);
            let removed = self
                .uninstall_version_unlocked(&ctx.config, &tv, ctx.pr.as_ref(), false)
                .await;
            // Also when it failed only after the files were gone.
            crate::tool_uninstall_hooks::forget_removed(&record, &install_path);
            removed?;
            ctx.pr.next_operation();
        }

        ctx.pr.set_message("install".into());

        let old_tv = tv.clone();
        // An in-place update leaves the installed version with the backend, so a
        // failed update must not also take away mise's link to it.
        let kept_symlink = (rolling_reinstall && self.updates_rolling_version_in_place())
            .then(|| file::resolve_symlink(&tv.install_path()).ok().flatten())
            .flatten();
        let restore_kept_symlink = |tv: &ToolVersion| -> bool {
            let Some(target) = kept_symlink.as_ref() else {
                return false;
            };
            let install_path = tv.install_path();
            // A failure partway through create_install_dirs can leave a directory.
            let _ = file::remove_all(&install_path);
            let restored = install_path
                .parent()
                .map_or(Ok(()), file::create_dir_all)
                .and_then(|()| file::make_symlink(target, &install_path));
            if let Err(err) = &restored {
                warn!("failed to restore the install of {tv}: {err:#}");
            }
            restored.is_ok()
        };
        if let Err(e) = self.create_install_dirs(&tv) {
            if restore_kept_symlink(&tv) {
                self.settle_restored_install(&ctx, &tv).await;
            }
            return Err(e);
        }
        let install_env = tv.install_env();
        let install =
            crate::toolset::with_safe_mode_tool_scope(self.ba(), self.install_version_(&ctx, tv));
        let tv = match crate::env::with_install_env(install_env, install).await {
            Ok(tv) => tv,
            Err(e) => {
                self.cleanup_install_dirs_on_error(&old_tv);
                if restore_kept_symlink(&old_tv) {
                    self.settle_restored_install(&ctx, &old_tv).await;
                }
                // Pass through the error - it will be wrapped at a higher level
                return Err(e);
            }
        };

        let install_path = tv.install_path();
        // Identity layout: the receipt (it marks the install complete), the version
        // link for the requesting tool and the unlocked selection. A failure after
        // the receipt is written withdraws the install, as below.
        if let Some(allocated) = &allocated
            && let Err(err) = crate::install_layout::resolver::finish(
                &tv,
                allocated,
                ctx.force || rolling_reinstall,
            )
        {
            crate::install_layout::resolver::unpublish(&install_path);
            return Err(err);
        }
        // Everything below that can fail runs with the install already published,
        // so a failure withdraws it again instead of leaving a receipt behind.
        let bookkeeping = (|| -> eyre::Result<()> {
            let mut update_install_state = false;
            if install_path.starts_with(*dirs::INSTALLS)
                || crate::install_layout::resolver::is_primary_install(&install_path)
            {
                install_state::write_backend_meta(self.ba())?;
                update_install_state = true;
            } else if env::install_path_category(&install_path) != env::InstallPathCategory::Local {
                // For --system/--shared installs, write manifest to the target installs dir
                if let Some(installs_dir) = install_path.parent().and_then(|p| p.parent()) {
                    let manifest = installs_dir.join(".mise-installs.toml");
                    install_state::write_backend_meta_to(self.ba(), &manifest)?;
                    update_install_state = true;
                }
            }
            if update_install_state {
                install_state::add_tool_version(self.ba(), &install_path, &tv.tv_pathname());
            }
            Ok(())
        })();
        if let Err(err) = bookkeeping {
            if allocated.is_some() {
                crate::install_layout::resolver::unpublish(&install_path);
            }
            return Err(err);
        }

        self.cleanup_install_dirs(&tv);
        let mut postinstalled = false;
        let finished = match self.finish_install_changes(&ctx, &tv).await {
            Ok(()) => {
                postinstalled = true;
                // Keep the incomplete marker through the postinstall hook, so a
                // failed hook leaves a version no later resolution selects. A
                // verification failure is the backend's to track (packslip keeps
                // a usable binary and marks only its skills incomplete).
                install_state::clear_incomplete_marker_best_effort(tv.ba(), &tv.state_key());
                // A scan that ran while the marker was still there skipped this version,
                // and a reset after `add_tool_version` can have cached that scan.
                install_state::reset_tools();
                self.record_release_date(&ctx.config, &tv).await;
                self.verify_install(&ctx, &tv).await
            }
            Err(err) => Err(err),
        };
        if let Err(err) = finished {
            // A failed postinstall or verification leaves a half-done install: take
            // it back out of the layout so it is not selected, linked, or taken for
            // complete, and the next install repairs it.
            if allocated.is_some() {
                crate::install_layout::resolver::unpublish(&install_path);
            } else if postinstalled {
                // Only verification failed, and the version stays in use.
                crate::tool_uninstall_hooks::record_installed(&ctx.config, &tv).await;
            }
            return Err(err);
        }
        // Only now: a failed install must not leave commands behind to run later.
        crate::tool_uninstall_hooks::record_installed(&ctx.config, &tv).await;
        // A refresh of an unlocked request changes what every project that makes the
        // same request selects; say so rather than leave it implied.
        let selection_note = (ctx.force && allocated.as_ref().is_some_and(|a| a.selects.is_some()))
            .then_some("installed (updated the shared selection for this version)");
        ctx.pr
            .finish_with_message(selection_note.unwrap_or("installed").to_string());
        Ok(tv)
    }

    /// Keeps the release date of a new install when `version_order` depends on
    /// it. An exact version can be installed without reading the listing.
    async fn record_release_date(&self, config: &Arc<Config>, tv: &ToolVersion) {
        let opts = tv.request.options();
        if !self.orders_by_release_date(&opts) {
            return;
        }
        match self
            .list_remote_versions_with_info_with_selection_options(config, &opts, false)
            .await
        {
            Ok(versions) => {
                if let Some(info) = versions.iter().find(|v| v.version == tv.version) {
                    release_dates::record(&tv.install_path(), info);
                }
            }
            Err(err) => debug!("failed to read the release date of {tv}: {err:#}"),
        }
    }

    /// Steps shared by a fresh install and an in-place repair once the tool's
    /// files have changed.
    async fn finish_install_changes(
        &self,
        ctx: &InstallContext,
        tv: &ToolVersion,
    ) -> eyre::Result<()> {
        // Touch the data directory to trigger updates in hook-env after PATH changes.
        if let Err(err) = file::touch_dir(&dirs::DATA) {
            trace!("error touching data directory: {:?}", err);
        }
        if let Some((script, _)) = tv.request.options().postinstall() {
            ctx.pr
                .set_message("running custom postinstall hook".to_string());
            self.run_postinstall_hook(ctx, tv, script).await?;
        }
        Ok(())
    }

    async fn run_postinstall_hook(
        &self,
        ctx: &InstallContext,
        tv: &ToolVersion,
        script: &str,
    ) -> eyre::Result<()> {
        // Resolve the hook against the exact version just installed (locked) rather
        // than the request's runtime symlink: for a fuzzy request (e.g. `version = "3"`)
        // the runtime symlink (installs/python/3) still points at the previous version
        // until all installs finish and symlinks are rebuilt. Without this, both the
        // hook's env (exec_env, e.g. a backend deriving PYTHONHOME/JAVA_HOME from
        // runtime_path()) and its PATH (list_bin_paths, e.g. `pip`) would resolve to a
        // stale install (#10347).
        let tv_exact = tv.clone().with_locked();

        // Get pre-tools environment variables from config
        let mut env_vars = self.exec_env(&ctx.config, &ctx.ts, &tv_exact).await?;

        // Add pre-tools environment variables from config (#6418).
        //
        // This asked for the already-resolved env (`env_maybe`), which during an
        // install is populated only if some earlier step in the same process
        // happened to resolve it. asdf plugins do, to run their own scripts, so
        // the promise held for `dummy` in the e2e test and for nothing else:
        // every other backend reached here with an empty config env.
        //
        // `postinstall_config_env` rather than `Config::env`: hooks run one after
        // another within an install batch and an `[env]` value can read a file an
        // earlier hook just wrote, so the process-wide memo would hand every later
        // hook the first one's snapshot.
        //
        // Best-effort: a `[env]` that cannot resolve is reported by the command
        // that needs it, and should not be what fails an otherwise good install.
        match postinstall_config_env(&ctx.config).await {
            Ok(config_env) => {
                for (k, v) in config_env {
                    env_vars.entry(k).or_insert(v);
                }
            }
            Err(err) => debug!("postinstall: skipping config env: {err:#}"),
        }
        let mut install_env_removals = Vec::new();
        for (key, value) in tv.install_env() {
            match value.into_string() {
                Some(value) => {
                    env_vars.insert(key, value);
                }
                None => {
                    env_vars.remove(&key);
                    install_env_removals.push(key);
                }
            }
        }
        let dependencies = ctx.dependency_context(&tv_exact.request).await?;

        // Surface `tools = true` `[env]` *value* directives (e.g. `CLOUDSDK_PYTHON =
        // "{{ tools.python.path }}/bin/python3"`) for the tool-level `postinstall`
        // hook, resolved against this tool's already-installed dependencies. The
        // config env added above is resolved without tools (`NonToolsOnly`), so it
        // omits these; the install dependency context is fully resolved (offline) so
        // `{{ tools.<dep>.path }}` maps to a real install path — `ctx.ts` is the raw,
        // unresolved install toolset during a combined install. PATH stays owned by
        // `path_env` below. Best-effort: a `tools = true` value evaluation error
        // leaves the tool-less env untouched.
        //
        // Gated on the tool declaring dependencies. Only a `tools = true` value that
        // can reference a dependency (installed first, by depends ordering) is
        // meaningful at this tool's install time. Tools with NO dependencies keep the
        // prior contract — `tools = true` env stays unavailable in `postinstall`
        // (#6418, e2e/config/test_hooks_postinstall_env) — since a *static*
        // `tools = true` value (no `{{ tools.* }}` reference) would otherwise leak in.
        // (#10282, follow-up to #10432)
        if !dependencies.declarations.is_empty() {
            let base = env_vars.clone();
            let tool_vals = dependencies.toolset.tool_val_env(&ctx.config, &base).await;
            match tool_vals {
                Ok(vals) => {
                    for (k, v) in vals {
                        // PATH is owned by path_env; exclude any casing on Windows.
                        if !env::is_path_key(&k) {
                            env_vars.insert(k, v);
                        }
                    }
                }
                Err(e) => debug!("postinstall: skipping tools=true value directives: {e:#}"),
            }
        }

        // Use the backend's list_bin_paths to get the correct binary directories
        // instead of hardcoding install_path/bin, which may not match the actual
        // binary location for backends like aqua.
        let mut bin_paths = self.list_bin_paths(&ctx.config, &tv_exact).await?;
        retain_path_entries(&tv_exact, &mut bin_paths);
        let mut path_env = PathEnv::new();
        for p in bin_paths {
            path_env.add(p);
        }
        for p in &dependencies.paths {
            path_env.add(p.clone());
        }
        for p in env::PATH.iter() {
            path_env.add(p.clone());
        }

        // Render tera template variables (e.g. {{tools.ripgrep.path}})
        let rendered_script = if contains_template_syntax(script) {
            let tera_ctx = ctx.ts.tera_ctx(&ctx.config).await?;
            let dir = tv.request.source().path().and_then(|p| p.parent());
            let mut tera = get_tera(dir);
            render_str(&mut tera, script, tera_ctx)?
        } else {
            script.to_string()
        };

        let shell = Settings::get().default_inline_shell()?;
        let (program, shell_args) = shell.split_first().ok_or_else(|| {
            eyre!(
                "default inline shell is empty; check unix_default_inline_shell_args / windows_default_inline_shell_args"
            )
        })?;

        let token = install_state::PostinstallToken::start(tv.ba(), &tv.state_key())?;
        let mut runner = CmdLineRunner::new(program)
            .env(&*env::PATH_KEY, path_env.join())
            .env("MISE_TOOL_INSTALL_PATH", tv.install_path())
            .env("MISE_TOOL_NAME", tv.ba().short.clone())
            .env(env::MISE_TOOL_VERSION_ENV_VAR, tv.version.clone())
            .with_pr(ctx.pr.as_ref())
            .cmd_body_args(shell_args, &rendered_script)
            .envs(env_vars);
        for key in install_env_removals {
            runner = runner.env_remove(key);
        }
        // After `install_env`, which must not be able to replace or remove it.
        runner = runner.env(POSTINSTALL_TOKEN_ENV, &token.token);

        // Keep the declaring config and active project distinct. MISE_CONFIG_FILE is also a
        // legacy alias for the global config, so pin the actual global path for nested mise calls.
        if let Some(source_path) = tv.request.source().path() {
            let config_root = config_root::config_root(source_path);
            let project_root = ctx.config.project_root.as_ref().unwrap_or(&config_root);
            runner = runner
                .env("MISE_CONFIG_FILE", source_path)
                .env("MISE_GLOBAL_CONFIG_FILE", global_config_path())
                .env("MISE_CONFIG_ROOT", &config_root)
                .env("MISE_PROJECT_ROOT", project_root);
        }

        let result = runner
            .optimize_inline(
                &rendered_script,
                &[],
                Settings::get().implicit_inline_shell(),
            )
            .execute();
        // Whether or not it succeeded: it may have changed a file or command
        // output that an `[env]` value reads, and the hooks after it are entitled
        // to see that.
        invalidate_postinstall_env();
        drop(token);
        result?;
        Ok(())
    }

    /// Returns the number of operations for installation progress tracking.
    /// Override this if your backend has a different number of operations.
    /// Default is 3: download, checksum, extract
    async fn install_operation_count(&self, _tv: &ToolVersion, _ctx: &InstallContext) -> usize {
        3
    }

    /// Relative cost of each install operation, in the order they run.
    ///
    /// Only used to pace a progress display, so an estimate is fine and nothing
    /// may depend on it. The default assumes the shape almost every backend
    /// here has — fetch the artifact, then verify and unpack it — and weights
    /// the fetch accordingly. Override it where that does not hold, such as a
    /// backend that compiles from source.
    async fn install_operation_weights(&self, tv: &ToolVersion, ctx: &InstallContext) -> Vec<f64> {
        default_operation_weights(self.install_operation_count(tv, ctx).await)
    }

    /// Whether this version could install here at all, judged without downloading anything.
    ///
    /// `--dry-run` answers before `install_version_` runs, so a backend that would have refused
    /// the platform, the version or the package type never got asked, and the answer came back
    /// "would install" for something that cannot. Backends that can tell cheaply -- from data
    /// already on disk or already fetched -- override this.
    ///
    /// **The default is silence, not a claim of feasibility.** A backend that has not implemented
    /// this says nothing about whether the install would work, and `--dry-run` stays as optimistic
    /// for it as it was before.
    async fn verify_install_feasible(
        &self,
        _ctx: &InstallContext,
        _tv: &ToolVersion,
    ) -> Result<()> {
        Ok(())
    }

    /// Why this backend cannot install `version` on the current platform, when
    /// that is known without downloading anything. Asked before recommending
    /// or moving a tool to this backend.
    ///
    /// As with [`Self::verify_install_feasible`], the default says nothing: `None`
    /// is not a claim that the install would work.
    async fn platform_unsupported_reason(
        &self,
        _version: &str,
        _request_options: Option<&ToolVersionOptions>,
    ) -> Option<String> {
        None
    }

    /// Finalize backend-specific install identity before the generic installer
    /// acquires locks or creates paths derived from the tool version.
    async fn prepare_install_version(
        &self,
        _ctx: &InstallContext,
        tv: ToolVersion,
    ) -> Result<ToolVersion> {
        Ok(tv)
    }

    async fn install_version_(&self, ctx: &InstallContext, tv: ToolVersion) -> Result<ToolVersion>;

    /// Record provenance for backends that also create links in their version slots.
    fn record_user_link(&self, _link: &Path) -> Result<()> {
        Ok(())
    }
    async fn uninstall_version(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
        pr: &dyn SingleReport,
        dryrun: bool,
    ) -> eyre::Result<()> {
        let state_version = tv.state_key();
        let _identity_lock = if dryrun {
            None
        } else {
            crate::install_layout::resolver::lock_install(&tv.install_path(), &|_| {})?
        };
        let _state_lock = if dryrun {
            None
        } else {
            Some(install_state::lock_tool_version(tv.ba(), &state_version)?)
        };
        self.uninstall_version_unlocked(config, tv, pr, dryrun)
            .await
    }
    async fn uninstall_version_unlocked(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
        pr: &dyn SingleReport,
        dryrun: bool,
    ) -> eyre::Result<()> {
        pr.set_message("uninstall".into());

        if !dryrun {
            self.uninstall_version_impl(config, pr, tv).await?;
        }
        // A dry run reports once, after every path is known: each message on a live
        // progress row is drawn as a row of its own, so reporting per path repeated the row.
        let mut would_remove: Vec<String> = vec![];
        let mut rmdir = |dir: &Path| {
            if dryrun {
                // Not `exists()`, which resolves a link: a dry run has to name the entry the real
                // run would remove, and a link whose target is gone is one of them.
                if entry_exists(dir) {
                    would_remove.push(display_path(dir));
                }
                return Ok(());
            }
            remove_all_with_progress(dir, pr)
        };
        let install_path = tv.install_path();
        if !dryrun {
            crate::install_layout::resolver::guard_removal(&install_path)?;
        }
        let other_copy = other_copy_remains(tv, &install_path);
        // The marker is per version, shared by the user's and the system copy.
        // Removing the system copy while the user's stays leaves it as it is:
        // the listing resolves the version to the user's copy, which marking
        // would make look uninstalled, and for good if this process is killed.
        // A user copy being removed is the one readers resolve to, so it is
        // still marked while it is half deleted.
        let keep_marker = other_copy
            && env::install_path_category(&install_path) == env::InstallPathCategory::System;
        let was_incomplete = !dryrun && install_state::is_incomplete(tv.ba(), &tv.state_key());
        if !dryrun && !keep_marker {
            // A removal in progress leaves a directory that is not the install it was, which a
            // check that takes no lock must not read as complete; the marker is cleared below.
            install_state::mark_incomplete(tv.ba(), &tv.state_key())?;
        }
        let removed_with_sudo = if dryrun {
            false
        } else {
            match remove_system_install_with_sudo(tv, &install_path) {
                Ok(removed) => removed,
                Err(err) => {
                    // The root helper moves the installation away before deleting anything,
                    // so one still in place was not touched (sudo was unavailable or
                    // refused) and is as complete as it was.
                    if !keep_marker && !was_incomplete && install_path.exists() {
                        install_state::clear_incomplete_marker_best_effort(
                            tv.ba(),
                            &tv.state_key(),
                        );
                    }
                    return Err(err);
                }
            }
        };
        if !removed_with_sudo {
            rmdir(&install_path)?;
        }
        if !dryrun {
            // Version links into the removed installation, from every tool that
            // linked it. The catalog record stays, so a reinstall lands on the
            // same path.
            crate::install_layout::resolver::unlink_installation(&install_path);
            // Removing a system copy beside the user's leaves the marker
            // alone, so nothing else forgets that this path was installed.
            install_state::forget_installed_checks();
            // The install is gone. The marker is shared by every install of this version, so
            // it must not outlive the removal if the download or cache cleanup below fails.
            if !keep_marker {
                install_state::clear_incomplete_marker(tv.ba(), &tv.state_key())?;
            }
        }
        // The download and cache belong to the version, not to one copy of it, so they
        // stay while the user's or the system copy of the same version is still there.
        if !other_copy {
            if !Settings::get().always_keep_download {
                rmdir(&tv.download_path())?;
            }
            rmdir(&tv.cache_path())?;
        } else if !dryrun {
            forget_install_cache(tv);
        }
        if dryrun {
            if !would_remove.is_empty() {
                pr.set_message(format!("remove {}", would_remove.join(", ")));
            }
        } else {
            self.cleanup_empty_installs_dir();
        }
        Ok(())
    }
    async fn uninstall_version_impl(
        &self,
        _config: &Arc<Config>,
        _pr: &dyn SingleReport,
        _tv: &ToolVersion,
    ) -> Result<()> {
        Ok(())
    }
    /// Return the candidate bin directories for this tool version.
    ///
    /// Return *candidates*: do NOT filter on whether they currently exist, and
    /// do NOT cache an existence-filtered result. Existence is checked live by
    /// the callers that need it (shim generation in `shims::list_tool_bins`, and
    /// `which`); PATH-building callers tolerate missing dirs. Caching a
    /// `.exists()`-filtered value computed mid-install is what dropped shims in
    /// <https://github.com/jdx/mise/discussions/6468>: the cached value should be
    /// a pure function of the tool definition, not of transient install state.
    async fn list_bin_paths(
        &self,
        _config: &Arc<Config>,
        tv: &ToolVersion,
    ) -> Result<Vec<PathBuf>> {
        match tv.request {
            ToolRequest::System { .. } => Ok(vec![]),
            _ => Ok(vec![tv.runtime_path().join("bin")]),
        }
    }

    async fn exec_env(
        &self,
        _config: &Arc<Config>,
        _ts: &Toolset,
        _tv: &ToolVersion,
    ) -> Result<BTreeMap<String, String>> {
        Ok(BTreeMap::new())
    }

    async fn which(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
        bin_name: &str,
    ) -> eyre::Result<Option<PathBuf>> {
        Ok(which_in_dirs(
            self.list_bin_paths(config, tv)
                .await?
                .into_iter()
                .filter(|p| p.parent().is_some()),
            bin_name,
            false,
        ))
    }

    /// [`Self::which`] narrowed to a path the OS can spawn.
    ///
    /// Same bin paths, same directory-major traversal, stricter predicate: a shebang-only
    /// `npm` or an `npm.ps1` is skipped and the search *continues*, so an `npm.cmd` beside
    /// them wins. `None` here is a stronger statement than [`Self::which`]'s — "this tool
    /// provides nothing spawnable for `bin_name`" — which is what makes a gate built on it
    /// trustworthy.
    ///
    /// No backend overrides [`Self::which`], so the two can never disagree about which
    /// directories they searched.
    async fn which_spawnable(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
        bin_name: &str,
    ) -> eyre::Result<Option<PathBuf>> {
        Ok(which_in_dirs(
            self.list_bin_paths(config, tv)
                .await?
                .into_iter()
                .filter(|p| p.parent().is_some()),
            bin_name,
            true,
        ))
    }

    fn create_install_dirs(&self, tv: &ToolVersion) -> eyre::Result<()> {
        // Mark first: a check that takes no lock (the work list `mise install` builds, which
        // drops what it finds installed) reads a directory without a marker as complete, and
        // would otherwise see one while it is being removed, created or filled in below.
        // `create_dir_all` can return Ok without having created anything for a version Windows
        // refuses as a path; the marker sits in a directory named for the same version, so its
        // write is what reports it, naming the path.
        let was_incomplete = install_state::is_incomplete(tv.ba(), &tv.state_key());
        install_state::mark_incomplete(tv.ba(), &tv.state_key())?;
        let made = make_install_dirs(tv);
        // The marker is shared by every install of this tool version, so a setup that failed
        // without leaving a directory (an explicit destination that cannot be created) must not
        // leave behind a marker that makes a working install elsewhere look unfinished.
        if made.is_err() && !was_incomplete && !tv.install_path().exists() {
            install_state::clear_incomplete_marker_best_effort(tv.ba(), &tv.state_key());
        }
        made
    }
    fn cleanup_install_dirs_on_error(&self, tv: &ToolVersion) {
        if !Settings::get().always_keep_install {
            let install_path = tv.install_path();
            let install_removed = remove_all_with_warning(&install_path).is_ok()
                && matches!(
                    std::fs::symlink_metadata(&install_path),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound
                );
            if install_removed {
                install_state::clear_incomplete_marker_best_effort(tv.ba(), &tv.state_key());
                // The per-version cache dir is wiped at the start of every install
                // attempt, so nothing can resume from it. Like the marker, it stays
                // while the install dir could not be removed.
                let _ = remove_all_with_warning(tv.cache_path());
            }
            // Remove parent installs dir if it's now empty (no other versions present)
            let installs_path = &self.ba().installs_path();
            if installs_path.exists()
                && let Ok(entries) = file::dir_subdirs(installs_path)
                && entries.is_empty()
            {
                let _ = remove_all_with_warning(installs_path);
            }
            self.cleanup_install_dirs(tv);
        }
    }
    fn cleanup_install_dirs(&self, tv: &ToolVersion) {
        if !Settings::get().always_keep_download {
            let download_path = tv.download_path();
            if let Err(err) = crate::http::cleanup_download_dir(&download_path) {
                debug!(
                    "failed to clean download directory {}: {err:#}",
                    display_path(&download_path)
                );
            }
        }
    }
    fn cleanup_empty_installs_dir(&self) {
        let installs_path = &self.ba().installs_path();
        if file::dir_subdirs(installs_path).is_ok_and(|entries| entries.is_empty()) {
            // `dir_subdirs` skips links whose target is gone, so the alias links of the
            // version just removed (`latest`, `5`, `global`) leave the directory looking
            // empty. Drop them here: once the backend metadata below is gone, nothing
            // would visit this directory again, and they would stay forever.
            let _ = crate::runtime_symlinks::remove_missing_symlinks_in_dir(installs_path);
            let _ = file::remove_file(installs_path.join(".mise.backend.toml"));
            if installs_path
                .read_dir()
                .is_ok_and(|mut entries| entries.next().is_none())
            {
                let _ = remove_all_with_warning(installs_path);
            }
        }
    }
    /// After a failed in-place update put the previous install's link back,
    /// drop the incomplete marker `create_install_dirs` wrote (`always_keep_install`
    /// leaves it behind), but only when the backend still considers the install
    /// satisfied and its verification passes. Otherwise keep it so the next
    /// install repairs the version.
    async fn settle_restored_install(&self, ctx: &InstallContext, tv: &ToolVersion) {
        install_state::clear_incomplete_marker_best_effort(tv.ba(), &tv.state_key());
        let usable = self
            .is_install_satisfied_or_false(&ctx.config, tv, true)
            .await
            && self.verify_repaired_install(ctx, tv).await.is_ok();
        if !usable {
            let _ = install_state::mark_incomplete(tv.ba(), &tv.state_key());
        }
    }

    async fn path_env_for_cmd(&self, config: &Arc<Config>, tv: &ToolVersion) -> Result<OsString> {
        let path = self
            .list_bin_paths(config, tv)
            .await?
            .into_iter()
            .chain(
                self.dependency_toolset(config)
                    .await?
                    .list_paths(config)
                    .await,
            )
            .chain(env::PATH.clone());
        Ok(env::join_paths(path)?)
    }

    async fn dependency_toolset(&self, config: &Arc<Config>) -> eyre::Result<Toolset> {
        self.dependency_toolset_of(config, None).await
    }

    /// [`Backend::dependency_toolset`] resolving only the dependency named `only`, when
    /// one is given, and none of the others.
    async fn dependency_toolset_of(
        &self,
        config: &Arc<Config>,
        only: Option<&str>,
    ) -> eyre::Result<Toolset> {
        let dependencies = self
            .get_all_dependencies(true)?
            .into_iter()
            .map(|ba| ba.short)
            .filter(|short| only.is_none_or(|only| short == only))
            .collect();
        let mut ts: Toolset = config
            .get_tool_request_set()
            .await?
            .filter_by_tool(dependencies)
            .into();
        // Dependency envs only need PATH entries for tools that are already
        // available. Resolving offline avoids applying global release-age
        // cutoffs to helper tools like node/npm while querying another backend.
        ts.resolve_with_opts(
            config,
            &ResolveOptions {
                offline: true,
                ..Default::default()
            },
        )
        .await?;
        Ok(ts)
    }

    async fn dependency_which(&self, config: &Arc<Config>, bin: &str) -> Option<PathBuf> {
        // Never resolve a dependency to a mise shim: a shim re-enters mise and fails
        // ("No version is set for shim") when the tool is installed but not active in
        // any config. The dependency toolset below resolves the real install instead.
        if let Some(bin) = file::executable_names(bin)
            .into_iter()
            .find_map(file::which_no_shims)
        {
            return Some(bin);
        }
        let Ok(ts) = self.dependency_toolset(config).await else {
            return None;
        };
        let (b, tv) = ts.which(config, bin).await?;
        b.which(config, &tv, bin).await.ok().flatten()
    }

    async fn dependency_path_for_install(
        &self,
        config: &Arc<Config>,
        ts: Option<&Toolset>,
        bin: &str,
    ) -> Option<PathBuf> {
        if let Some(ts) = ts
            && let Some(bin) = ts.which_bin(config, bin).await
        {
            return Some(bin);
        }
        self.dependency_which(config, bin).await
    }

    /// The spawnable path for a dependency program: the same three sources as
    /// [`Self::dependency_path_for_install`] — the install's own toolset, the dependency
    /// toolset, and PATH — except every candidate must be something the OS can launch.
    ///
    /// The preference order deliberately differs from `dependency_path_for_install`,
    /// which consults PATH before the dependency toolset. This resolver stands in for
    /// the search `Command::spawn` used to perform itself: every spawn site hands the
    /// child an environment whose PATH has the dependency toolset's dirs *prepended*
    /// (`dependency_env`/`prepend_path`), and std resolves a bare program against that
    /// child PATH — so the mise-managed tool won. Resolving host PATH first here would
    /// flip that, and a system npm would beat the node-bundled one for the `ts: None`
    /// metadata probes (`npm view`, `gem sources`, `go list`). Dependency toolset first
    /// preserves the old selection.
    ///
    /// Returns `None` only when *nothing spawnable* exists in any of them, which is
    /// strictly stronger than `dependency_path_for_install`'s `None`: a `pipx.ps1`, a
    /// `pipx.vbs` or a shebang-only `pipx.pyz` satisfies that one, while this one steps
    /// past it and keeps looking. Use this for gate and bail decisions so that "we found
    /// it" and "we can run it" stop being two different questions.
    ///
    /// On unix the predicate degenerates to today's: `executable_names` yields one name,
    /// `can_execute_directly` *is* `is_executable`, and both the `is_file()` and shim
    /// filters are `cfg!(windows)`-gated. (`spawn_program` additionally short-circuits
    /// on unix and never calls this at all.)
    async fn spawnable_dependency(
        &self,
        config: &Arc<Config>,
        ts: Option<&Toolset>,
        bin: &str,
    ) -> Option<PathBuf> {
        if let Some(ts) = ts
            && let Some(bin) = ts.which_bin_spawnable(config, bin).await
        {
            return Some(bin);
        }
        if let Ok(dts) = self.dependency_toolset(config).await
            && let Some(bin) = dts.which_bin_spawnable(config, bin).await
        {
            return Some(bin);
        }
        which_non_pristine_spawnable(bin)
    }

    /// The program to hand `CmdLineRunner::new` or `cmd!` for `bin`.
    ///
    /// On Windows: a resolved absolute path when one spawnable candidate was found. mise's
    /// own lookup is PATHEXT-aware — `executable_names` expands the
    /// `windows_executable_extensions` setting — but `Command::new` is not: std only ever
    /// appends `.exe` to a bare name and then reports "program not found". mise's node
    /// install ships `npm` (a `#!/usr/bin/env bash` script), `npm.cmd` and `npm.ps1` but no
    /// `npm.exe`, and on Windows the node plugin puts the install root itself on PATH;
    /// pipx from scoop or `pip install pipx` is only ever `pipx.cmd` (discussion #5333).
    /// Handing over the resolved path skips std's weaker second lookup — std routes
    /// `.cmd`/`.bat` through cmd.exe with escaped arguments, the same way the `pip.cmd`
    /// wrappers mise synthesizes for Windows python are already run.
    ///
    /// Falls back to the bare name — today's behavior on every platform — when nothing
    /// spawnable resolved. The child still receives a PATH built from the toolset, so the
    /// fallback *is* the old code path and a genuinely missing program produces exactly the
    /// error it produces today.
    ///
    /// Unix keeps the bare name on purpose, and `cfg!(windows)` short-circuits so it does
    /// no filesystem work to get there. The unix spawn already works, and it is the child
    /// PATH that decides between a mise-managed tool and a system one
    /// (`e2e/backend/test_pipx_direct_dependencies` asserts that preference). Resolving
    /// there would move that decision out of the child's PATH and into mise.
    ///
    /// Returns `OsString`, and that is load-bearing rather than cosmetic: duct implements
    /// `IntoExecutablePath for PathBuf` as `Path::new(".").join(path)`, so a `PathBuf` in a
    /// `cmd!` program position becomes `./npm` and stops being a PATH lookup at all. duct's
    /// `OsString` impl returns the value verbatim, and std's `Command::new` never dotifies.
    async fn spawn_program(
        &self,
        config: &Arc<Config>,
        ts: Option<&Toolset>,
        bin: &str,
    ) -> OsString {
        let resolved = if cfg!(windows) {
            self.spawnable_dependency(config, ts, bin).await
        } else {
            None
        };
        match resolved {
            Some(path) => path.into_os_string(),
            None => OsString::from(bin),
        }
    }

    /// Check if a required dependency is available and show a warning if not.
    /// `provided_by` lists tool names that are known to provide the `program` binary
    /// (e.g., "npm" is provided by &["node"]). If any of these tools are configured
    /// in the toolset (even if not yet installed), the warning is suppressed since
    /// mise will install them as dependencies first.
    async fn warn_if_dependency_missing(
        &self,
        config: &Arc<Config>,
        program: &str,
        provided_by: &[&str],
        install_instructions: &str,
    ) {
        let found = self.dependency_which(config, program).await.is_some();

        if !found {
            // Check if a tool that provides this program is configured in the toolset
            // (even if not yet installed). If so, mise will install it as a dependency
            // before this tool needs it, so the warning is spurious.
            if let Ok(ts) = self.dependency_toolset(config).await
                && ts
                    .versions
                    .keys()
                    .any(|ba| provided_by.contains(&ba.short.as_str()))
            {
                return;
            }
            warn!(
                "{} may be required but was not found.\n\n{}",
                program, install_instructions
            );
        }
    }

    async fn dependency_env(&self, config: &Arc<Config>) -> eyre::Result<BTreeMap<String, String>> {
        // Use full_env_without_tools to avoid triggering `tools = true` env module
        // hooks (e.g., MiseEnv Lua hooks). Those modules may depend on tools that
        // are not in the dependency toolset, causing "command not found" errors.
        // The dependency env only needs tool bin paths on PATH, not module outputs.
        let ts = self.dependency_toolset(config).await?;
        let mut env = ts.full_env_without_tools(config).await?;
        absolutize_path_entries(&mut env, &ts.list_paths(config).await, std::path::absolute)?;

        // Remove mise shims from PATH to prevent infinite shim recursion when a
        // dependency tool (e.g., go) is configured but not installed. Without this,
        // the shim for the dependency would call `mise exec` which would call the
        // shim again infinitely.
        //
        // `is_mise_shims_dir` covers both the user shims dir (`dirs::SHIMS`) and
        // the system shims dir (`MISE_SYSTEM_DATA_DIR/shims`). Both are typically
        // on PATH in devcontainer/Docker setups built with `mise install --system`;
        // filtering only one used to leak recursion through the other (#8475
        // closed the user dir for `dependency_env`, this PR closes the system dir
        // and aligns with the dual-dir guard already in `which_shim` (#8816)).
        self.remove_dependency_shims(&mut env)?;

        Ok(env)
    }

    async fn dependency_env_for_install(
        &self,
        ctx: &InstallContext,
        tv: &ToolVersion,
    ) -> eyre::Result<BTreeMap<String, String>> {
        let dependencies = ctx.dependency_context(&tv.request).await?;
        let mut env = dependencies.base_env_for_install(&ctx.config).await?;
        // Install hooks also start in the home directory, so a relative
        // `MISE_DATA_DIR` needs the same fix as `dependency_env`.
        absolutize_path_entries(&mut env, &dependencies.paths, std::path::absolute)?;
        self.remove_dependency_shims(&mut env)?;
        Ok(env)
    }

    fn remove_dependency_shims(&self, env: &mut BTreeMap<String, String>) -> eyre::Result<()> {
        if let Some(path_val) = env.get(&*env::PATH_KEY) {
            let paths: Vec<_> = env::split_paths(path_val).collect();
            let original_len = paths.len();
            let filtered: Vec<_> = paths
                .into_iter()
                .filter(|p| !file::is_mise_dispatch_dir(p))
                .collect();
            if filtered.len() != original_len {
                let joined = env::join_paths(&filtered)?;
                env.insert(
                    env::PATH_KEY.to_string(),
                    joined.to_string_lossy().into_owned(),
                );
            }
        }
        Ok(())
    }

    /// Default fuzzy-match. `filter_prereleases = true` applies the historical
    /// behavior of dropping versions that look like pre-releases
    /// (`1.0.0-rc1`, `1.0.0-dev.5`, ...). Callers that have opted into
    /// pre-releases pass `false` to keep those tags in the match set.
    fn fuzzy_match_filter(
        &self,
        versions: Vec<String>,
        query: &str,
        filter_prereleases: bool,
    ) -> Vec<String> {
        // Same exact-match bypass as `fuzzy_match_versions`, applied with the
        // backend's own notion of a pre-release rather than the channel-tag regex.
        let versions = versions
            .into_iter()
            .filter(|v| !filter_prereleases || v == query || !self.is_backend_prerelease(v))
            .collect();
        fuzzy_match_versions(versions, query, filter_prereleases)
    }

    /// Whether [`Self::fuzzy_match_filter`] selects, for any query but
    /// `latest`, only versions the shared `fuzzy_version_matches` selects too,
    /// apart from the query itself. The versions index guarantees its coverage
    /// of a prefix in terms of that matcher, so a broader override must return
    /// `false` here, which makes such queries read the full list.
    fn fuzzy_match_stays_within_shared_matcher(&self) -> bool {
        true
    }

    /// Select the ordering policy supported by this backend.
    ///
    /// Backends must opt in explicitly before `version_order` can affect remote
    /// version listing or resolution. This keeps opaque version schemes
    /// source-ordered by default.
    fn version_order(&self, opts: &ToolVersionOptions) -> eyre::Result<VersionOrder> {
        if opts.opts.contains_key("version_order") {
            bail!("{} backend does not support version_order", self.get_type())
        }
        Ok(VersionOrder::Source)
    }

    /// Why the versions host cannot serve this backend's remote version list,
    /// or `None` when it can. Ignores `use_versions_host` and cache contexts,
    /// which callers check themselves.
    fn versions_host_skip_reason(&self) -> Option<String> {
        self.versions_host_tool().err()
    }

    /// The tool whose list on the versions host is this backend's remote
    /// version list, or why the versions host cannot serve it. Ignores
    /// `use_versions_host` and cache contexts, which callers check themselves.
    fn versions_host_tool(&self) -> std::result::Result<String, String> {
        let ba = self.ba();
        if mise_util::versions_host::backend_excluded(&ba.full_without_opts()) {
            return Err("it matches versions_host_exclude".to_string());
        }
        let tool;
        if let Some(plugin) = self.plugin()
            && let Ok(Some(remote_url)) = plugin.get_remote_url()
        {
            // Check if remote matches the registry default
            let normalized_remote =
                normalize_remote(&remote_url).unwrap_or_else(|_| "INVALID_URL".into());
            let shorthand_remote = REGISTRY
                .get(plugin.name())
                .and_then(|rt| rt.backends().first().map(|b| full_to_url(b)))
                .unwrap_or_default();
            if normalized_remote != normalize_remote(&shorthand_remote).unwrap_or_default() {
                return Err("it has a non-default remote".to_string());
            }
            tool = ba.short.clone();
        } else if let Some(registry_tool) = versions_host_tool(ba, true) {
            tool = registry_tool.to_string();
        } else if !REGISTRY.contains_key(ba.short.as_str()) {
            return Err(format!(
                "it is not in the registry, and {} is not the option-free preferred backend of exactly one registry tool",
                ba.full_without_opts()
            ));
        } else {
            // For non-plugin backends (e.g. github:, cargo:), check if the backend is the
            // registry's preferred one. When a user aliases a tool to a different backend
            // (e.g. `php = "github:verzly/php"`), or a `min_version` boundary routes an
            // older request to a later backend, the versions host would return the
            // preferred backend's versions, which do not describe the resolved backend.
            return Err(format!("backend {} is not the registry default", ba.full()));
        }
        if !versions_host::lists_versions_for(&tool) {
            return Err("the versions host does not list it".to_string());
        }
        Ok(tool)
    }

    /// The key of the remote-version cache entry these listing options select.
    async fn remote_version_cache_context_for(
        &self,
        config: &Arc<Config>,
        listing_opts: &ToolVersionOptions,
        has_local_version_listing_override: bool,
    ) -> eyre::Result<Option<String>> {
        // The listing-relevant options shape the cached list, so they belong in its key.
        // Only local overrides count: a registry-supplied value is identical for everyone, so
        // one entry is correct for it, and leaving it out keeps the shared versions host
        // available for the default case. The exception is a backend the registry lists once
        // per version range with different listing options: each range's list needs its own
        // entry.
        let ba = self.ba();
        let registry_options_vary = ba.registry_tool().is_some_and(|tool| {
            tool.options_vary_by_version(
                &ba.full_without_opts(),
                self.remote_version_listing_tool_option_keys(),
            )
        });
        let opt_context =
            (has_local_version_listing_override || registry_options_vary).then(|| {
                listing_option_digest(listing_opts, self.remote_version_listing_tool_option_keys())
            });
        let context = match (
            self.remote_version_cache_context(config).await?,
            opt_context,
        ) {
            (Some(backend_context), Some(opt_context)) => {
                Some(hash::hash_to_str(&(backend_context, opt_context)))
            }
            (Some(context), None) | (None, Some(context)) => Some(context),
            (None, None) => None,
        };
        // A list fetched from the versions host lags new releases, so turning
        // the host off must not reuse it. Only the off state changes the key,
        // which keeps existing cache entries valid, and only for listings the
        // host would otherwise serve: a context already bypasses the host, and
        // the other listings are always direct, so their one entry is correct.
        let excluded = mise_util::versions_host::backend_excluded(&self.ba().full_without_opts());
        if context.is_none()
            && ((!Settings::get().use_versions_host && self.versions_host_skip_reason().is_none())
                || excluded)
        {
            return Ok(Some("direct".to_string()));
        }
        Ok(context)
    }

    /// The remote-version cache entry these listing options select. A backend
    /// that overrides listing to consult a live policy still needs this, so
    /// that offline it serves the same entry the shared path would.
    async fn remote_version_cache_for(
        &self,
        config: &Arc<Config>,
        listing_opts: &ToolVersionOptions,
        has_local_version_listing_override: bool,
    ) -> eyre::Result<Arc<TokioMutex<VersionCacheManager>>> {
        let context = self
            .remote_version_cache_context_for(
                config,
                listing_opts,
                has_local_version_listing_override,
            )
            .await?;
        Ok(match context.as_deref() {
            Some(context) => self.get_remote_version_cache_with_context(Some(context)),
            None => self.get_remote_version_cache(),
        })
    }

    fn get_remote_version_cache(&self) -> Arc<TokioMutex<VersionCacheManager>> {
        self.get_remote_version_cache_with_context(None)
    }

    fn get_remote_version_cache_with_context(
        &self,
        context: Option<&str>,
    ) -> Arc<TokioMutex<VersionCacheManager>> {
        // use a mutex to prevent deadlocks that occurs due to reentrant cache access
        static REMOTE_VERSION_CACHE: Lazy<
            Mutex<HashMap<String, Arc<TokioMutex<VersionCacheManager>>>>,
        > = Lazy::new(Default::default);

        let map_key = match context {
            Some(context) => format!("{}\0{context}", self.ba().full()),
            None => self.ba().full(),
        };
        REMOTE_VERSION_CACHE
            .lock()
            .unwrap()
            .entry(map_key)
            .or_insert_with(|| {
                let mut cm = CacheManagerBuilder::new(
                    self.ba().cache_path().join("remote_versions.msgpack.z"),
                )
                .with_cache_key(self.ba().full())
                .with_fresh_duration(Settings::get().fetch_remote_versions_cache());
                if let Some(context) = context {
                    cm = cm.with_cache_key(context.to_string());
                }
                if let Some(plugin_path) = self.plugin().map(|p| p.path()) {
                    cm = cm
                        .with_fresh_file(plugin_path.clone())
                        .with_fresh_file(plugin_path.join("bin/list-all"))
                }

                TokioMutex::new(cm.build()).into()
            })
            .clone()
    }

    fn verify_checksum(
        &self,
        ctx: &InstallContext,
        tv: &mut ToolVersion,
        file: &Path,
    ) -> Result<()> {
        let settings = Settings::get();
        let filename = file.file_name().unwrap().to_string_lossy().to_string();
        let lockfile_enabled = settings.lockfile_enabled();

        // Get the platform key for this tool and platform
        let platform_key = self.get_platform_key_for(tv);

        // Get or create asset info for this platform
        let locked = tv
            .lock_platforms
            .entry(platform_key.clone())
            .or_default()
            .clone();

        if let Some(checksum) = &locked.checksum {
            ctx.pr.set_message(format!("checksum {filename}"));
            if let Some((algo, check)) = checksum.split_once(':') {
                hash::ensure_checksum(file, check, Some(ctx.pr.as_ref()), algo).wrap_err_with(
                    || {
                        // Name the lock entry the expectation came from: a mismatch
                        // usually means the entry describes a different artifact
                        // than the one this machine downloads (e.g. a Swift build
                        // for another Linux distro).
                        let entry = self.describe_lock_entry(tv, &platform_key);
                        match &locked.url {
                            Some(url) => format!("{entry} locks {url}"),
                            None => entry,
                        }
                    },
                )?;
            } else {
                bail!("Invalid checksum: {checksum}");
            }
            // An md5 or sha1 hash from the release, not from mise.lock, has
            // checked the download; the lockfile pins it by blake3 instead.
            // A version read from mise.lock gets the release's hash for a
            // platform the lockfile had no checksum for.
            if lockfile_enabled
                && static_helpers::is_weak_checksum(checksum)
                && !tv.checksum_is_from_lockfile(&platform_key, checksum)
            {
                let hash = hash::file_hash_blake3(file, Some(ctx.pr.as_ref()))?;
                tv.lock_platforms
                    .entry(platform_key.clone())
                    .or_default()
                    .checksum = Some(format!("blake3:{hash}"));
            }
        } else if lockfile_enabled {
            ctx.pr.set_message(format!("generate checksum {filename}"));
            let hash = hash::file_hash_blake3(file, Some(ctx.pr.as_ref()))?;
            tv.lock_platforms
                .entry(platform_key.clone())
                .or_default()
                .checksum = Some(format!("blake3:{hash}"));
        }

        // Handle size verification and generation
        if let Some(expected_size) = locked.size {
            ctx.pr.set_message(format!("verify size {filename}"));
            let actual_size = file.metadata()?.len();
            if actual_size != expected_size {
                bail!(
                    "Size mismatch for {}: expected {}, got {}",
                    filename,
                    expected_size,
                    actual_size
                );
            }
        } else if lockfile_enabled {
            tv.lock_platforms.entry(platform_key).or_default().size = Some(file.metadata()?.len());
        }
        Ok(())
    }

    /// Human-readable identity of the lock entry consulted for `tv` on
    /// `platform_key`, including the options that distinguish artifact variants.
    fn describe_lock_entry(&self, tv: &ToolVersion, platform_key: &str) -> String {
        let options = self
            .lockfile_options(&tv.request, &PlatformTarget::from_current())
            .unwrap_or_default();
        let entry = format!("lockfile entry for {} on {platform_key}", tv.style());
        if options.is_empty() {
            entry
        } else {
            let options = options.iter().map(|(k, v)| format!("{k}={v}")).join(", ");
            format!("{entry} [{options}]")
        }
    }

    async fn outdated_info(
        &self,
        _config: &Arc<Config>,
        _tv: &ToolVersion,
        _bump: bool,
        _opts: &ResolveOptions,
    ) -> Result<Option<OutdatedInfo>> {
        Ok(None)
    }

    /// Whether [`Backend::outdated_info`] fully replaces the generic outdated
    /// resolver rather than supplementing it.
    fn uses_custom_outdated_info(&self) -> bool {
        false
    }

    // ========== Lockfile Metadata Fetching Methods ==========

    /// Optional: Provide tarball URL for platform-specific tool installation
    /// Backends can implement this for simple tarball-based tools
    async fn get_tarball_url(
        &self,
        _tv: &ToolVersion,
        _target: &PlatformTarget,
    ) -> Result<Option<String>> {
        Ok(None) // Default: no tarball URL available
    }

    /// Optional: Provide GitHub/GitLab release info for platform-specific tool installation
    /// Backends can implement this for GitHub/GitLab release-based tools
    async fn get_github_release_info(
        &self,
        _tv: &ToolVersion,
        _target: &PlatformTarget,
    ) -> Result<Option<GitHubReleaseInfo>> {
        Ok(None) // Default: no GitHub release info available
    }

    /// Resolve platform-specific lock information without installation
    async fn resolve_lock_info(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
    ) -> Result<PlatformInfo> {
        // Try simple tarball approach first
        if let Some(tarball_url) = self.get_tarball_url(tv, target).await? {
            return self
                .resolve_lock_info_from_tarball(&tarball_url, tv, target)
                .await;
        }

        // Try GitHub/GitLab release approach second
        if let Some(release_info) = self.get_github_release_info(tv, target).await? {
            return self
                .resolve_lock_info_from_github_release(&release_info, tv, target)
                .await;
        }

        // Fall back to basic platform info without URLs/metadata
        self.resolve_lock_info_fallback(tv, target).await
    }

    /// Shared logic for processing tarball-based tools
    /// Downloads tarball headers, extracts size and URL info, and populates PlatformInfo
    async fn resolve_lock_info_from_tarball(
        &self,
        tarball_url: &str,
        _tv: &ToolVersion,
        _target: &PlatformTarget,
    ) -> Result<PlatformInfo> {
        // For now, just return basic info with the URL
        // In a full implementation, this would:
        // 1. Make HEAD request to get content-length
        // 2. Potentially download to get checksum
        // 3. Handle any URL-specific logic
        Ok(PlatformInfo {
            checksum: None, // TODO: Implement checksum fetching
            size: None,     // TODO: Implement size fetching via HEAD request
            url: Some(tarball_url.to_string()),
            url_api: None,
            conda_deps: None,
            ..Default::default()
        })
    }

    /// Shared logic for processing GitHub/GitLab release-based tools
    /// Queries release API, finds platform-specific assets, and populates PlatformInfo
    async fn resolve_lock_info_from_github_release(
        &self,
        release_info: &GitHubReleaseInfo,
        _tv: &ToolVersion,
        target: &PlatformTarget,
    ) -> Result<PlatformInfo> {
        // For now, just return basic info
        // In a full implementation, this would:
        // 1. Query GitHub/GitLab release API
        // 2. Find matching asset for the target platform
        // 3. Extract download URL, size, and checksums
        let asset_name = release_info.asset_pattern.as_ref().map(|pattern| {
            pattern
                .replace("{os}", target.os_name())
                .replace("{arch}", target.arch_name())
        });

        // Combine api_url (base URL) with asset_name to get full download URL
        let asset_url = match (&release_info.api_url, &asset_name) {
            (Some(base_url), Some(name)) => Some(format!("{}/{}", base_url, name)),
            _ => asset_name.clone(),
        };

        Ok(PlatformInfo {
            checksum: None, // TODO: Implement checksum fetching from releases
            size: None,     // TODO: Implement size fetching from GitHub API
            url: asset_url,
            url_api: None,
            conda_deps: None,
            ..Default::default()
        })
    }

    /// Fallback method when no specific metadata resolution is available
    /// Returns minimal PlatformInfo without external URLs
    async fn resolve_lock_info_fallback(
        &self,
        _tv: &ToolVersion,
        _target: &PlatformTarget,
    ) -> Result<PlatformInfo> {
        // This is the fallback - no external metadata available
        // The tool would need to be installed to generate platform info
        Ok(PlatformInfo {
            checksum: None,
            size: None,
            url: None,
            url_api: None,
            conda_deps: None,
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod latest_version_tests;

/// Derive the directory namespace from the configured tool spelling.
///
/// A tool named by a URL can carry credentials
/// (`cargo:https://user:token@host/repo.git`). They are left out of the name:
/// kebab-casing keeps them readable, no redaction recognizes them there, and
/// these paths reach logs, error messages and `PATH`. A spelling without
/// credentials, including `ssh://git@host` URLs, keeps the name it always had.
pub fn tool_directory_name(short: &str) -> String {
    use heck::ToKebabCase;
    crate::toolset::install_state::state_short(short).to_kebab_case()
}

pub(crate) fn canonical_backend_full(backend: &str) -> std::borrow::Cow<'_, str> {
    match backend.strip_prefix("pipx:") {
        Some(name) => format!("pypi:{name}").into(),
        None => backend.into(),
    }
}

pub use mise_config::tools::unalias_backend;

#[test]
fn test_unalias_backend() {
    assert_eq!(unalias_backend("pipx:black"), "pipx:black");
    assert_eq!(unalias_backend("pypi:black"), "pypi:black");
    assert_eq!(unalias_backend("node"), "node");
    assert_eq!(unalias_backend("nodejs"), "node");
    assert_eq!(unalias_backend("core:node"), "node");
    assert_eq!(unalias_backend("golang"), "go");
    assert_eq!(unalias_backend("dotnet-core"), "dotnet");
}

#[test]
fn test_tool_directory_name_omits_url_credentials() {
    assert_eq!(tool_directory_name("npm:@antfu/ni"), "npm-antfu-ni");
    assert_eq!(
        tool_directory_name("cargo:https://host/acme/tool.git"),
        "cargo-https-host-acme-tool-git"
    );
    // The user of an ssh URL is an account name, and the directory keeps it.
    assert_eq!(
        tool_directory_name("cargo:ssh://git@host/acme/tool.git"),
        "cargo-ssh-git-host-acme-tool-git"
    );
    for short in [
        "cargo:https://bot:t0ken@host/acme/tool.git",
        "cargo:https://t0ken@host/acme/tool.git",
        "cargo:https://bot:my t0ken@host/acme/tool.git",
        "cargo:https://host/acme/tool.git?token=t0ken",
        "cargo:https://host/acme/tool.git?private_token=t0ken",
    ] {
        assert_eq!(
            tool_directory_name(short),
            "cargo-https-host-acme-tool-git",
            "{short}"
        );
    }
}

impl Display for dyn Backend {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.id())
    }
}

impl Eq for dyn Backend {}

impl PartialEq for dyn Backend {
    fn eq(&self, other: &Self) -> bool {
        self.get_plugin_type() == other.get_plugin_type() && self.id() == other.id()
    }
}

impl Hash for dyn Backend {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.id().hash(state)
    }
}

impl PartialOrd for dyn Backend {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for dyn Backend {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.id().cmp(other.id())
    }
}
