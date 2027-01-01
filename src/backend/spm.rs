use crate::args::BackendArg;
use crate::backend::Backend;
use crate::backend::VersionInfo;
use crate::backend::backend_type::BackendType;
use crate::backend::options::{BackendOptions, is_falsey, is_truthy};
use crate::backend::platform_target::PlatformTarget;
use crate::backend::static_helpers::{
    ensure_plain_asset_name, ensure_plain_bin_name, lookup_platform_key, read_archive_metadata,
};
use crate::cmd::CmdLineRunner;
use crate::config::{Config, Settings, SettingsExt};
use crate::git::{CloneOptions, Git};
use crate::hash::hash_to_str;
use crate::http::HTTP;
use crate::install_context::InstallContext;
use crate::lockfile::PlatformInfo;
use crate::toolset::{ToolRequest, ToolVersion, ToolVersionOptions};
use crate::{dirs, file, github, gitlab};
use async_trait::async_trait;
use duct::Expression;
use jdx_err::{Result, WrapErr, bail};
use serde::Deserialize;
use serde::Deserializer;
use serde::de::{MapAccess, Visitor};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::{
    fmt::{self, Debug},
    sync::Arc,
};
use strum::{AsRefStr, EnumString, VariantNames};
use url::Url;
use xx::regex;

pub(crate) const EXPERIMENTAL: bool = false;

#[derive(Debug)]
pub(crate) struct SPMBackend {
    ba: Arc<BackendArg>,
}

#[derive(Debug, Clone, Copy)]
struct SpmOptions<'a> {
    values: BackendOptions<'a>,
}

impl<'a> SpmOptions<'a> {
    fn new(raw: &'a ToolVersionOptions) -> Self {
        Self {
            values: BackendOptions::new(raw),
        }
    }

    /// Resolves an SPM option for either install-time host use or lockfile target use.
    ///
    /// Lockfiles can be generated for platforms other than the current host, so callers
    /// that are building lock identity must not fall back to the host-specific option.
    fn option_string(&self, key: &str, target: Option<&PlatformTarget>) -> Option<String> {
        match target {
            Some(target) => self.values.platform_string_for_target(key, target),
            None => self.values.platform_string(key),
        }
    }

    fn provider(&self, target: Option<&PlatformTarget>) -> String {
        self.option_string("provider", target)
            .map(|provider| provider.to_lowercase())
            .unwrap_or_else(|| GitProviderKind::GitHub.as_ref().to_string())
    }

    fn api_url(&self, target: Option<&PlatformTarget>) -> Option<String> {
        self.option_string("api_url", target)
            .map(|api_url| api_url.trim_end_matches('/').to_string())
    }

    fn artifactbundle_asset(&self, target: Option<&PlatformTarget>) -> Option<String> {
        self.option_string("artifactbundle_asset", target)
    }

    fn artifactbundle_mode(
        &self,
        target: Option<&PlatformTarget>,
    ) -> jdx_err::Result<ArtifactBundleMode> {
        let Some(value) = self.option_string("artifactbundle", target) else {
            return Ok(ArtifactBundleMode::Auto);
        };
        if is_truthy(&value) {
            Ok(ArtifactBundleMode::Required)
        } else if is_falsey(&value) {
            Ok(ArtifactBundleMode::SourceOnly)
        } else {
            bail!("artifactbundle must be true, false, 1, or 0, got {value}");
        }
    }

    fn requires_artifactbundle(&self, mode: ArtifactBundleMode) -> bool {
        mode.requires_artifactbundle() || self.artifactbundle_asset(None).is_some()
    }

    fn lockfile_options(&self, target: &PlatformTarget) -> BTreeMap<String, String> {
        let mut opts = BTreeMap::new();
        let provider = self.provider(Some(target));
        if provider != GitProviderKind::GitHub.as_ref() {
            opts.insert("provider".to_string(), provider);
        }
        if let Some(api_url) = self.api_url(Some(target)) {
            opts.insert("api_url".to_string(), api_url);
        }
        match self.artifactbundle_mode(Some(target)) {
            Ok(ArtifactBundleMode::Required) => {
                opts.insert("artifactbundle".to_string(), "true".to_string());
            }
            Ok(ArtifactBundleMode::SourceOnly) => {
                opts.insert("artifactbundle".to_string(), "false".to_string());
            }
            Ok(ArtifactBundleMode::Auto) | Err(_) => {}
        }
        if let Some(asset) = self.artifactbundle_asset(Some(target)) {
            opts.insert("artifactbundle_asset".to_string(), asset);
        }
        opts
    }

    fn filter_bins(&self) -> Option<Vec<String>> {
        let value = self.values.raw().opts.get("filter_bins")?;
        let bins: Vec<String> = match value {
            toml::Value::Array(arr) => arr
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect(),
            toml::Value::String(s) => s
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            _ => return None,
        };
        if bins.is_empty() { None } else { Some(bins) }
    }

    fn install_command(&self) -> jdx_err::Result<Option<String>> {
        let Some(value) = self.values.raw().opts.get("install_command") else {
            return Ok(None);
        };
        let Some(command) = value.as_str() else {
            bail!("install_command must be a non-empty string");
        };
        let command = command.trim();
        if command.is_empty() {
            bail!("install_command must be a non-empty string");
        }
        Ok(Some(command.to_string()))
    }

    fn source_install_command(&self) -> jdx_err::Result<Option<String>> {
        let command = self.install_command()?;
        if command.is_some() && self.filter_bins().is_some() {
            bail!("install_command cannot be used with filter_bins");
        }
        Ok(command)
    }
}

#[async_trait]
impl Backend for SPMBackend {
    fn option_spec(&self) -> Option<crate::backend::OptionSpec> {
        Some(crate::backend::OptionSpec::with_platforms(
            &["tool_spm_options"],
            &["tool_spm_platforms"],
        ))
    }

    fn get_type(&self) -> BackendType {
        BackendType::Spm
    }

    fn ba(&self) -> &Arc<BackendArg> {
        &self.ba
    }

    fn get_dependencies(&self) -> jdx_err::Result<Vec<&str>> {
        Ok(vec!["swift"])
    }

    fn mark_prereleases_from_version_pattern(&self) -> bool {
        true
    }

    /// A release's artifact bundle is a single download for every platform, so
    /// `mise lock` records its URL and checksum. A package built from source has
    /// none; see [`Backend::requires_lockfile_url`].
    fn supports_lockfile_url(&self) -> bool {
        true
    }

    /// Only a release with an artifact bundle has a URL to lock. Whether it has one
    /// is not known offline, so locked mode asks for a URL only once the lockfile
    /// holds a URL or checksum for another platform; a lockfile without any belongs to a package
    /// built from source.
    fn requires_lockfile_url(&self, tv: &ToolVersion) -> bool {
        let raw_opts = tv.request.options().literal();
        let opts = SpmOptions::new(&raw_opts);
        // A platform that opts out of bundles builds from source and has no URL to lock
        // Install reads the options of the host it runs on, so this does too
        if matches!(
            opts.artifactbundle_mode(None),
            Ok(ArtifactBundleMode::SourceOnly)
        ) {
            return false;
        }
        asks_for_bundle(&opts, package_revision(tv).as_ref())
            || tv
                .lock_platforms
                .values()
                .any(|p| p.url.is_some() || p.checksum.is_some())
    }

    async fn resolve_lock_info(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
    ) -> Result<PlatformInfo> {
        let raw_opts = tv.request.options().literal();
        let opts = SpmOptions::new(&raw_opts);
        let mode = opts.artifactbundle_mode(Some(target))?;
        let revision =
            package_revision(tv).unwrap_or_else(|| PackageRevision::Release(tv.version.clone()));
        if revision.is_git_revision() || mode == ArtifactBundleMode::SourceOnly {
            return Ok(PlatformInfo::default());
        }
        let provider = GitProvider::from_ba_with_opts_for_target(&self.ba, &opts, Some(target))?;
        let repo = SwiftPackageRepo::new(&self.tool_name(), &provider)?;
        let Some(asset) =
            resolve_artifactbundle_asset(&provider, &repo, revision.as_str(), &opts, Some(target))
                .await?
        else {
            return Ok(PlatformInfo::default());
        };
        ensure_plain_asset_name(&asset.name)?;
        // A bundle with no binary for this target is not what gets installed there, and
        // a locked checksum would stop install from building it from source instead.
        let (bundle_url, bundle_headers) = artifactbundle_download(&provider, &asset).await?;
        let tmp = super::lock_scratch::download_dir()?;
        let download_path = tmp.path().join(&asset.name);
        HTTP.download_file_with_headers(&bundle_url, &download_path, &bundle_headers, None)
            .await?;
        let extract_dir = tmp.path().join("bundle");
        file::create_dir_all(&extract_dir)?;
        file::unzip(&download_path, &extract_dir, &Default::default())?;
        if !artifactbundle_supports_target(&extract_dir, target)? {
            return Ok(PlatformInfo::default());
        }
        // The downloaded file is what install is checked against, so its hash is the
        // checksum; a digest the release served must agree with it.
        let checksum = format!(
            "sha256:{}",
            crate::hash::file_hash_sha256(&download_path, None)?
        );
        if let Some(digest) = &asset.digest
            && digest != &checksum
        {
            bail!(
                "checksum mismatch for {}: the release lists {digest}, but the download is {checksum}",
                asset.name
            );
        }
        Ok(PlatformInfo {
            checksum: Some(checksum),
            url: Some(asset.url),
            url_api: asset.url_api,
            ..Default::default()
        })
    }

    fn remote_version_listing_tool_option_keys(&self) -> &'static [&'static str] {
        &["provider", "api_url", "artifactbundle_asset"]
    }

    /// The listing options set for this platform, as in
    /// `platforms.<os>-<arch>.api_url`. The shared cache key covers only the
    /// top-level keys, while listing reads the platform's value first, so a
    /// list from another host gets its own entry.
    async fn remote_version_cache_context(&self, config: &Arc<Config>) -> Result<Option<String>> {
        let raw_opts = config
            .get_tool_opts_with_overrides(&self.ba)
            .await?
            .literal();
        let platform_values: BTreeMap<&str, String> = self
            .remote_version_listing_tool_option_keys()
            .iter()
            .filter_map(|key| lookup_platform_key(&raw_opts, key).map(|value| (*key, value)))
            .collect();
        Ok((!platform_values.is_empty()).then(|| hash_to_str(&platform_values)))
    }

    fn resolve_lockfile_options(
        &self,
        request: &crate::toolset::ToolRequest,
        target: &PlatformTarget,
    ) -> Result<BTreeMap<String, String>> {
        let raw_opts = request.options().literal();
        Ok(SpmOptions::new(&raw_opts).lockfile_options(target))
    }

    async fn _list_remote_versions(
        &self,
        config: &Arc<Config>,
    ) -> jdx_err::Result<Vec<VersionInfo>> {
        let raw_opts = config
            .get_tool_opts_with_overrides(&self.ba)
            .await?
            .literal();
        let opts = SpmOptions::new(&raw_opts);
        let provider = GitProvider::from_ba_with_opts(&self.ba, &opts)?;
        let repo = SwiftPackageRepo::new(&self.tool_name(), &provider)?;
        let versions = match provider.kind {
            GitProviderKind::GitLab => {
                gitlab::list_releases_from_url(&provider.api_url, repo.shorthand.as_str())
                    .await?
                    .into_iter()
                    .map(|r| VersionInfo {
                        created_at: r.published_at().map(str::to_string),
                        version: r.tag_name,
                        ..Default::default()
                    })
                    .rev()
                    .collect()
            }
            _ => github::list_releases_from_url(&provider.api_url, repo.shorthand.as_str())
                .await?
                .into_iter()
                .map(|r| {
                    let created_at = Some(r.released_at().to_string());
                    VersionInfo {
                        version: r.tag_name,
                        created_at,
                        ..Default::default()
                    }
                })
                .rev()
                .collect(),
        };

        Ok(versions)
    }

    async fn install_version_(
        &self,
        ctx: &InstallContext,
        tv: ToolVersion,
    ) -> jdx_err::Result<ToolVersion> {
        // Check if swift is available
        self.warn_if_dependency_missing(
            &ctx.config,
            "swift",
            &["swift"],
            "To use Swift Package Manager (spm) tools with mise, you need to install Swift first:\n\
              mise use swift@latest\n\n\
            Or install Swift via https://swift.org/download/",
        )
        .await;
        let mut tv = tv;
        let raw_opts = tv.request.options().literal();
        let opts = SpmOptions::new(&raw_opts);
        let install_command = opts.source_install_command()?;
        let provider = GitProvider::from_ba_with_opts(&self.ba, &opts)?;
        let repo = SwiftPackageRepo::new(&self.tool_name(), &provider)?;
        let revision = match package_revision(&tv) {
            Some(revision) => revision,
            None if tv.version == "latest" => PackageRevision::Release(
                self.latest_version(&ctx.config, None, ctx.before_date)
                    .await?
                    .ok_or_else(|| jdx_err::err!("No stable versions found"))?,
            ),
            None => PackageRevision::Release(tv.version.clone()),
        };

        let artifactbundle_mode = opts.artifactbundle_mode(None)?;
        if should_try_artifactbundle(
            &revision,
            &opts,
            artifactbundle_mode,
            Settings::get().spm.artifactbundle_only,
            &tv.version,
        )? {
            let artifactbundle_required = opts.requires_artifactbundle(artifactbundle_mode);
            // Read before the attempt, which records the release's own digest in `tv`.
            let artifactbundle_locked = self.locked_artifactbundle_checksum(&tv).is_some();
            match self
                .try_install_artifactbundle(
                    ctx,
                    &mut tv,
                    &provider,
                    &repo,
                    revision.as_str(),
                    &opts,
                )
                .await
            {
                Ok(true) => return Ok(tv),
                Ok(false) if artifactbundle_required => {
                    bail!(
                        "No matching SwiftPM artifact bundle found for {}",
                        repo.shorthand
                    );
                }
                Ok(false) if Settings::get().spm.artifactbundle_only => {
                    bail!(
                        "No matching SwiftPM artifact bundle found for {}, but spm.artifactbundle_only is set",
                        repo.shorthand
                    );
                }
                // A source build has nothing to check the lockfile's checksum against,
                // so it must not stand in for a locked bundle that cannot be installed.
                Ok(false) if artifactbundle_locked => {
                    bail!(
                        "{} locks a SwiftPM artifact bundle of {}, but it has no binary for this Swift target, \
                         and a source build is not covered by mise.lock; set artifactbundle = false to build from source",
                        self.describe_lock_entry(&tv, &self.get_platform_key()),
                        repo.shorthand
                    );
                }
                Ok(false) => {}
                Err(err) if artifactbundle_required || artifactbundle_locked => return Err(err),
                Err(err) if Settings::get().spm.artifactbundle_only => return Err(err),
                Err(err) => {
                    debug!(
                        "SwiftPM artifact bundle install failed, falling back to source build: {err:?}"
                    );
                }
            }
        }

        self.install_from_source(ctx, &tv, &repo, &revision, install_command.as_deref())
            .await?;

        Ok(tv)
    }
}

pub(crate) fn install_time_option_keys() -> Vec<String> {
    vec![
        "provider".into(),
        "api_url".into(),
        "artifactbundle".into(),
        "artifactbundle_asset".into(),
        "filter_bins".into(),
        "install_command".into(),
    ]
}

impl SPMBackend {
    pub(crate) fn from_arg(ba: BackendArg) -> Self {
        Self { ba: Arc::new(ba) }
    }

    /// The checksum the lockfile holds for this platform. It is that of the
    /// release's artifact bundle; nothing is recorded about the source.
    fn locked_artifactbundle_checksum<'a>(&self, tv: &'a ToolVersion) -> Option<&'a str> {
        tv.lock_platforms
            .get(&self.get_platform_key())
            .and_then(|platform| platform.checksum.as_deref())
    }

    async fn install_from_source(
        &self,
        ctx: &InstallContext,
        tv: &ToolVersion,
        repo: &SwiftPackageRepo,
        revision: &PackageRevision,
        install_command: Option<&str>,
    ) -> jdx_err::Result<()> {
        let repo_dir = self.clone_package_repo(ctx, tv, repo, revision)?;

        if let Some(install_command) = install_command {
            self.run_install_command(ctx, tv, &repo_dir, install_command)
                .await?;
        } else {
            let executables = self.get_executable_names(ctx, &repo_dir, tv).await?;
            if executables.is_empty() {
                return Err(jdx_err::err!("No executables found in the package"));
            }
            let executables = self.apply_filter_bins(tv, executables)?;
            let bin_path = tv.install_path().join("bin");
            file::create_dir_all(&bin_path)?;
            for executable in executables {
                let exe_path = self
                    .build_executable(&executable, &repo_dir, ctx, tv)
                    .await?;
                file::make_symlink(&exe_path, &bin_path.join(executable))?;
            }
        }

        // delete (huge) intermediate artifacts
        file::remove_all(tv.install_path().join("repositories"))?;
        file::remove_all(tv.cache_path())?;

        Ok(())
    }

    async fn run_install_command(
        &self,
        ctx: &InstallContext,
        tv: &ToolVersion,
        repo_dir: &Path,
        install_command: &str,
    ) -> jdx_err::Result<()> {
        let shell = Settings::get().default_inline_shell()?;
        let (program, shell_args) = shell.split_first().ok_or_else(|| {
            jdx_err::err!(
                "default inline shell is empty; check unix_default_inline_shell_args / windows_default_inline_shell_args"
            )
        })?;

        CmdLineRunner::new(program)
            .current_dir(repo_dir)
            .with_pr(ctx.pr.as_ref())
            .cmd_body_args(shell_args, install_command)
            .env_values(tv.install_env())
            .env("PREFIX", tv.install_path())
            .env("MISE_TOOL_INSTALL_PATH", tv.install_path())
            .prepend_path(
                self.dependency_toolset(&ctx.config)
                    .await?
                    .list_paths(&ctx.config)
                    .await,
            )?
            .optimize_inline(
                install_command,
                &[],
                Settings::get().implicit_inline_shell(),
            )
            .execute()?;

        verify_install_command_output(install_command, &tv.install_path().join("bin"))
    }

    fn clone_package_repo(
        &self,
        ctx: &InstallContext,
        tv: &ToolVersion,
        package_repo: &SwiftPackageRepo,
        revision: &PackageRevision,
    ) -> Result<PathBuf, jdx_err::Error> {
        let repo = Git::new(tv.cache_path().join("repo"));
        // A cache cloned from another remote (for example from github.com
        // before api_url decided the clone host) must not be reused.
        if let Some(remote) = repo.get_remote_url()
            && remote.trim_end_matches('/') != package_repo.url.as_str().trim_end_matches('/')
        {
            debug!(
                "Swift package repo cache remote {remote} differs from {}, re-cloning",
                package_repo.url.as_str()
            );
            file::remove_all(&repo.dir)?;
        }
        if revision.is_git_revision() && repo.exists() {
            let requested = revision.as_str().to_ascii_lowercase();
            let matches = repo
                .current_sha()
                .map(|sha| sha.to_ascii_lowercase().starts_with(&requested))
                .unwrap_or(false);
            if !matches {
                file::remove_all(&repo.dir)?;
            }
        }
        if !repo.exists() {
            debug!(
                "Cloning swift package repo {} to {}",
                package_repo.url.as_str(),
                repo.dir.display(),
            );
            let mut clone_options = CloneOptions::default().pr(ctx.pr.as_ref());
            if revision.is_git_revision() {
                clone_options = clone_options.revision(revision.as_str());
            }
            repo.clone(package_repo.url.as_str(), clone_options)?;
        }
        if !revision.is_git_revision() {
            debug!("Checking out release tag: {}", revision.as_str());
            repo.update_tag(revision.as_str().to_string())?;
        }

        // Updates submodules ensuring they match the checked-out revision
        repo.update_submodules()?;

        Ok(repo.dir)
    }

    fn apply_filter_bins(
        &self,
        tv: &ToolVersion,
        executables: Vec<String>,
    ) -> jdx_err::Result<Vec<String>> {
        let raw_opts = tv.request.options().literal();
        let opts = SpmOptions::new(&raw_opts);
        filter_executables(&opts, executables)
    }

    async fn get_executable_names(
        &self,
        ctx: &InstallContext,
        repo_dir: &PathBuf,
        tv: &ToolVersion,
    ) -> Result<Vec<String>, jdx_err::Error> {
        let swift = self
            .spawn_program(&ctx.config, Some(&ctx.ts), "swift")
            .await;
        let package_json = with_install_env(
            cmd!(
                swift,
                "package",
                "dump-package",
                "--package-path",
                &repo_dir,
                "--scratch-path",
                tv.install_path(),
                "--cache-path",
                dirs::CACHE.join("spm"),
            )
            .full_env(self.dependency_env(&ctx.config).await?),
            tv,
        )
        .read()?;
        let executables = serde_json::from_str::<PackageDescription>(&package_json)
            .wrap_err("Failed to parse package description")?
            .products
            .iter()
            .filter(|p| p.r#type.is_executable())
            .map(|p| p.name.clone())
            .collect::<Vec<String>>();
        debug!("Found executables: {:?}", executables);
        Ok(executables)
    }

    async fn build_executable(
        &self,
        executable: &str,
        repo_dir: &PathBuf,
        ctx: &InstallContext,
        tv: &ToolVersion,
    ) -> Result<PathBuf, jdx_err::Error> {
        debug!("Building swift package");
        // Resolved once: both the build and the --show-bin-path query below use it.
        let swift = self
            .spawn_program(&ctx.config, Some(&ctx.ts), "swift")
            .await;
        CmdLineRunner::new(&swift)
            .arg("build")
            .arg("--configuration")
            .arg("release")
            .arg("--product")
            .arg(executable)
            .arg("--scratch-path")
            .arg(tv.install_path())
            .arg("--package-path")
            .arg(repo_dir)
            .arg("--cache-path")
            .arg(dirs::CACHE.join("spm"))
            .with_pr(ctx.pr.as_ref())
            .env_values(tv.install_env())
            .prepend_path(
                self.dependency_toolset(&ctx.config)
                    .await?
                    .list_paths(&ctx.config)
                    .await,
            )?
            .execute()?;

        let bin_path = with_install_env(
            cmd!(
                &swift,
                "build",
                "--configuration",
                "release",
                "--product",
                &executable,
                "--package-path",
                &repo_dir,
                "--scratch-path",
                tv.install_path(),
                "--cache-path",
                dirs::CACHE.join("spm"),
                "--show-bin-path"
            )
            .full_env(self.dependency_env(&ctx.config).await?),
            tv,
        )
        .read()?;
        Ok(PathBuf::from(bin_path.trim().to_string()).join(executable))
    }

    async fn try_install_artifactbundle(
        &self,
        ctx: &InstallContext,
        tv: &mut ToolVersion,
        provider: &GitProvider,
        repo: &SwiftPackageRepo,
        revision: &str,
        opts: &SpmOptions<'_>,
    ) -> jdx_err::Result<bool> {
        let Some(asset) =
            resolve_artifactbundle_asset(provider, repo, revision, opts, None).await?
        else {
            if let Some(checksum) = self.locked_artifactbundle_checksum(tv) {
                bail!(
                    "{} locks a SwiftPM artifact bundle ({checksum}), but the {revision} release of {} has none",
                    self.describe_lock_entry(tv, &self.get_platform_key()),
                    repo.shorthand
                );
            }
            return Ok(false);
        };

        ensure_plain_asset_name(&asset.name)?;
        let bundle_dir = tv.cache_path().join("artifactbundle");
        file::remove_all(&bundle_dir)?;
        file::create_dir_all(&bundle_dir)?;
        let download_path = tv.download_path().join(&asset.name);
        let (download_url, headers) = artifactbundle_download(provider, &asset).await?;
        ctx.pr.set_message(format!("download {}", asset.name));
        HTTP.download_file_with_headers(
            &download_url,
            &download_path,
            &headers,
            Some(ctx.pr.as_ref()),
        )
        .await?;

        let triples = swift_target_triples(ctx, self, tv).await?;
        let platform_key = self.get_platform_key();
        let installed = with_artifactbundle_lock_entry(tv, &platform_key, &asset, |tv| {
            self.verify_checksum(ctx, tv, &download_path)?;

            ctx.pr.set_message(format!("extract {}", asset.name));
            file::unzip(&download_path, &bundle_dir, &Default::default())?;

            let binaries = artifactbundle_binaries(&bundle_dir, &triples)?;
            let binaries = if binaries.is_empty() {
                binaries
            } else {
                filter_artifactbundle_binaries(opts, binaries)?
            };
            if binaries.is_empty() {
                return Ok(false);
            }
            install_artifactbundle_binaries(&tv.install_path(), binaries)?;
            Ok(true)
        })?;
        // The bundle is installed and its lock entry kept by now, so failing to
        // clear the cache must not send the caller to a source build that would
        // leave the bundle's URL and checksum in mise.lock.
        if let Err(err) = file::remove_all(tv.cache_path()) {
            warn!(
                "failed to remove {}: {err:#}",
                file::display_path(tv.cache_path())
            );
        }
        Ok(installed)
    }
}

/// Records `asset` as the lock entry of `platform_key` while `install` runs,
/// so the checksum check sees the bundle's URL and digest.
///
/// The entry stays only when `install` returns `Ok(true)`. On `Ok(false)` or an
/// error the bundle is not what gets installed, and the caller builds from
/// source or refuses. The entry from before, or no entry, is put back, so
/// mise.lock never pins a bundle mise did not install.
fn with_artifactbundle_lock_entry(
    tv: &mut ToolVersion,
    platform_key: &str,
    asset: &ArtifactBundleReleaseAsset,
    install: impl FnOnce(&mut ToolVersion) -> Result<bool>,
) -> Result<bool> {
    let previous_lock_entry = tv.lock_platforms.get(platform_key).cloned();
    let platform_info = tv
        .lock_platforms
        .entry(platform_key.to_string())
        .or_default();
    platform_info.url = Some(asset.url.clone());
    platform_info.url_api = asset.url_api.clone();
    if platform_info.checksum.is_none() {
        platform_info.checksum = asset.digest.clone();
    }
    let installed = install(tv);
    if !matches!(installed, Ok(true)) {
        match previous_lock_entry {
            Some(entry) => tv.lock_platforms.insert(platform_key.to_string(), entry),
            None => tv.lock_platforms.remove(platform_key),
        };
    }
    installed
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum PackageRevision {
    Release(String),
    Git(String),
}

impl PackageRevision {
    fn as_str(&self) -> &str {
        match self {
            Self::Release(revision) | Self::Git(revision) => revision,
        }
    }

    fn is_git_revision(&self) -> bool {
        matches!(self, Self::Git(_))
    }
}

fn package_revision(tv: &ToolVersion) -> Option<PackageRevision> {
    match &tv.request {
        ToolRequest::Ref { ref_, ref_type, .. } if matches!(ref_type.as_str(), "ref" | "rev") => {
            Some(PackageRevision::Git(ref_.clone()))
        }
        _ => None,
    }
}

fn should_try_artifactbundle(
    revision: &PackageRevision,
    opts: &SpmOptions<'_>,
    mode: ArtifactBundleMode,
    artifactbundle_only: bool,
    display_version: &str,
) -> jdx_err::Result<bool> {
    if mode == ArtifactBundleMode::SourceOnly && artifactbundle_only {
        bail!("artifactbundle = false conflicts with spm.artifactbundle_only");
    }
    if revision.is_git_revision() && (opts.requires_artifactbundle(mode) || artifactbundle_only) {
        bail!(
            "SwiftPM artifact bundles require a release version; {display_version} selects a Git revision and must be built from source"
        );
    }
    Ok(!revision.is_git_revision() && mode != ArtifactBundleMode::SourceOnly)
}

fn with_install_env(mut command: Expression, tv: &ToolVersion) -> Expression {
    for (key, value) in tv.install_env() {
        command = match value.into_string() {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        };
    }
    command
}

/// Restricts `executables` to those listed in `filter_bins`, preserving the
/// original declaration order from `Package.swift` rather than the order in
/// `filter_bins`. Returns an error if any name in `filter_bins` does not match
/// an available executable product.
fn filter_executables(
    opts: &SpmOptions<'_>,
    executables: Vec<String>,
) -> jdx_err::Result<Vec<String>> {
    let Some(filter) = opts.filter_bins() else {
        return Ok(executables);
    };
    // The package decides how many executables there are, so membership is
    // checked in sets; the lists keep the order and the error text.
    let available: HashSet<&str> = executables.iter().map(String::as_str).collect();
    let missing: Vec<&str> = filter
        .iter()
        .map(String::as_str)
        .filter(|b| !available.contains(b))
        .collect();
    if !missing.is_empty() {
        return Err(jdx_err::err!(
            "filter_bins references executable(s) not found in the package: {}. Available: {}",
            missing.join(", "),
            executables.join(", ")
        ));
    }
    let selected: HashSet<&str> = filter.iter().map(String::as_str).collect();
    Ok(executables
        .into_iter()
        .filter(|e| selected.contains(e.as_str()))
        .collect())
}

/// Verifies that `install_command` actually installed an executable into `bin/`.
///
/// A package's install script may exit 0 even when the underlying `swift build`
/// failed (for example when the script does not use `set -e`), which would
/// otherwise leave mise reporting a successful install for a directory that has
/// no runnable tool in it.
fn verify_install_command_output(install_command: &str, bin_path: &Path) -> jdx_err::Result<()> {
    if !file::ls(bin_path)?
        .iter()
        .any(|entry| entry.is_file() && file::is_executable(entry))
    {
        bail!(
            "install_command `{install_command}` exited successfully but installed no executable into {}; check that it installs into $MISE_TOOL_INSTALL_PATH and that it fails when the build fails",
            bin_path.display()
        );
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GitProvider {
    pub api_url: String,
    pub kind: GitProviderKind,
}

impl Default for GitProvider {
    fn default() -> Self {
        Self {
            api_url: github::API_URL.to_string(),
            kind: GitProviderKind::GitHub,
        }
    }
}

#[derive(AsRefStr, Clone, Debug, Eq, PartialEq, EnumString, VariantNames)]
pub(crate) enum GitProviderKind {
    #[strum(serialize = "github")]
    GitHub,
    #[strum(serialize = "gitlab")]
    GitLab,
}

impl GitProvider {
    #[cfg(test)]
    fn from_ba(ba: &BackendArg) -> Self {
        let raw_opts = ba.opts().literal();
        let opts = SpmOptions::new(&raw_opts);
        Self::for_mode(ba, &opts, false, None).unwrap()
    }

    fn from_ba_with_opts(ba: &BackendArg, opts: &SpmOptions<'_>) -> Result<Self> {
        Self::from_ba_with_opts_for_target(ba, opts, None)
    }

    /// The provider for a lockfile `target`, whose platform tables may name another
    /// forge than the host's; `None` is the host, as at install time.
    fn from_ba_with_opts_for_target(
        ba: &BackendArg,
        opts: &SpmOptions<'_>,
        target: Option<&PlatformTarget>,
    ) -> Result<Self> {
        Self::for_mode(ba, opts, Settings::safe_mode(), target)
    }

    fn for_mode(
        ba: &BackendArg,
        opts: &SpmOptions<'_>,
        safe_mode: bool,
        target: Option<&PlatformTarget>,
    ) -> Result<Self> {
        let provider = opts.provider(target);
        let kind = if Self::is_gitlab_com_url(&ba.tool_name) {
            GitProviderKind::GitLab
        } else {
            match provider.to_lowercase().as_str() {
                "gitlab" => GitProviderKind::GitLab,
                _ => GitProviderKind::GitHub,
            }
        };

        let api_url = match opts.api_url(target) {
            Some(api_url) => api_url,
            None => match Self::derive_api_url_from_tool_name(&ba.tool_name, &kind) {
                // The derived host gets the user's forge token. A config naming one
                // needs trust (`tool_key_selects_api_host`), and safe mode, which
                // waives trust, does not let a tool name pick it. Nor does it fall
                // back to the public API, whose `owner/repo` of the same name is
                // another project with other releases and artifact bundles.
                Some(_) if safe_mode => bail!(
                    "{} is on a self-hosted forge, whose API safe mode does not take from the tool name; set its api_url",
                    ba.tool_name
                ),
                Some(derived) => derived,
                None => match kind {
                    GitProviderKind::GitHub => github::API_URL.to_string(),
                    GitProviderKind::GitLab => gitlab::API_URL.to_string(),
                },
            },
        };

        Ok(Self { api_url, kind })
    }

    /// The web front end that repositories given as a slug are cloned from,
    /// derived from the API URL so a self-hosted instance (GitHub Enterprise,
    /// self-managed GitLab) clones from its own host rather than the public one.
    ///
    /// Only API URLs with a recognized shape are mapped. Anything else (for
    /// example a proxy or mirror of the public API) keeps cloning from the
    /// public host, since a clone URL that still carries an API path is not a
    /// git remote. A full repository URL as the tool name overrides this.
    fn web_url(&self) -> String {
        let (public_api_url, public_web_url) = match self.kind {
            GitProviderKind::GitHub => (github::API_URL, "https://github.com"),
            GitProviderKind::GitLab => (gitlab::API_URL, "https://gitlab.com"),
        };
        if self.api_url.trim_end_matches('/') == public_api_url {
            return public_web_url.to_string();
        }
        match self.self_hosted_web_url() {
            Some(url) => url.as_str().trim_end_matches('/').to_string(),
            None => {
                // api_url may carry credentials, so it is not logged here.
                debug!(
                    "spm: api_url is not a recognized self-hosted API URL, \
                     cloning slug packages from {public_web_url}"
                );
                public_web_url.to_string()
            }
        }
    }

    fn self_hosted_web_url(&self) -> Option<Url> {
        let api_path = match self.kind {
            GitProviderKind::GitHub => github::API_PATH,
            GitProviderKind::GitLab => gitlab::API_PATH,
        };
        let mut url = Url::parse(&self.api_url).ok()?;
        let path = url.path().trim_end_matches('/').to_string();
        if let Some(web_path) = path.strip_suffix(api_path) {
            url.set_path(web_path);
        } else if self.kind == GitProviderKind::GitHub && path.is_empty() {
            // GitHub Enterprise with subdomain isolation (and GHE.com) serves its
            // API from `api.<host>` at the root.
            let host = url.host_str()?.strip_prefix("api.")?.to_string();
            url.set_host(Some(&host)).ok()?;
        } else {
            return None;
        }
        url.set_query(None);
        url.set_fragment(None);
        // Credentials in api_url are for the API. Keep them out of the clone
        // URL, which is logged and written to the cached repo's git config.
        url.set_username("").ok()?;
        url.set_password(None).ok()?;
        Some(url)
    }

    /// Whether the tool name is the URL of a repository on gitlab.com. Only the
    /// host counts: a package on another forge can have `gitlab.com` in its
    /// owner or repository name, and is not the gitlab.com project of that name.
    fn is_gitlab_com_url(tool_name: &str) -> bool {
        let name = tool_name.strip_prefix("spm:").unwrap_or(tool_name);
        Url::parse(name).is_ok_and(|url| url.host_str() == Some("gitlab.com"))
    }

    /// When the tool name is a full URL pointing to a self-hosted instance,
    /// derive the API URL from the host instead of falling back to the public API.
    fn derive_api_url_from_tool_name(tool_name: &str, kind: &GitProviderKind) -> Option<String> {
        let name = tool_name.strip_prefix("spm:").unwrap_or(tool_name);
        let url = Url::parse(name).ok()?;
        let host = url.host_str()?;
        match host {
            "github.com" | "gitlab.com" => None,
            _ => {
                let api_path = match kind {
                    GitProviderKind::GitHub => github::API_PATH,
                    GitProviderKind::GitLab => gitlab::API_PATH,
                };
                let mut api_url = url.clone();
                api_url.set_path(api_path);
                Some(api_url.as_str().trim_end_matches('/').to_string())
            }
        }
    }
}

/// Whether an `spm:` tool key names a package by the URL of a host other than
/// github.com or gitlab.com. mise then derives that host's API from the name and
/// sends it the user's forge token, as it would for an `api_url` option, so a
/// config holding such a key needs trust like one with inline options.
pub(crate) fn tool_key_selects_api_host(tool: &str) -> bool {
    tool.trim().strip_prefix("spm:").is_some_and(|name| {
        GitProvider::derive_api_url_from_tool_name(name, &GitProviderKind::GitHub).is_some()
    })
}

#[derive(Debug)]
struct SwiftPackageRepo {
    /// https://github.com/owner/repo.git
    url: Url,
    /// owner/repo_name
    shorthand: String,
}

impl SwiftPackageRepo {
    /// Parse the slug or the full URL of a GitHub package repository.
    fn new(name: &str, provider: &GitProvider) -> Result<Self, jdx_err::Error> {
        let name = name.strip_prefix("spm:").unwrap_or(name);
        let shorthand_regex = regex!(r"^(?:[a-zA-Z0-9_-]+/)+[a-zA-Z0-9._-]+$");
        let shorthand_in_url_regex = regex!(
            r"^https://(?P<domain>[^/]+)/(?P<shorthand>(?:[a-zA-Z0-9_-]+/)+[a-zA-Z0-9._-]+)\.git"
        );

        let (shorthand, url) = if let Some(caps) = shorthand_in_url_regex.captures(name) {
            let shorthand = caps.name("shorthand").unwrap().as_str();
            let url = Url::parse(name)?;
            (shorthand, url)
        } else if shorthand_regex.is_match(name) {
            let url_str = format!("{}/{}.git", provider.web_url(), name);
            let url = Url::parse(&url_str)?;
            (name, url)
        } else {
            Err(jdx_err::err!(
                "Invalid Swift package repository: {}. The repository should either be a repository slug (owner/name), or the complete URL (e.g. https://github.com/owner/name.git).",
                name
            ))?
        };

        Ok(Self {
            url,
            shorthand: shorthand.to_string(),
        })
    }
}

async fn swift_target_triples(
    ctx: &InstallContext,
    backend: &SPMBackend,
    tv: &ToolVersion,
) -> jdx_err::Result<Vec<String>> {
    let swift = backend
        .spawn_program(&ctx.config, Some(&ctx.ts), "swift")
        .await;
    let target_info = with_install_env(
        cmd!(swift, "-print-target-info").full_env(backend.dependency_env(&ctx.config).await?),
        tv,
    )
    .read()?;
    parse_swift_target_triples(&target_info)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ArtifactBundleMode {
    Auto,
    Required,
    SourceOnly,
}

impl ArtifactBundleMode {
    fn requires_artifactbundle(self) -> bool {
        matches!(self, Self::Required)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ArtifactBundleReleaseAsset {
    name: String,
    url: String,
    url_api: Option<String>,
    digest: Option<String>,
}

/// Whether the request itself requires an artifact bundle, which a Git revision never has.
fn asks_for_bundle(opts: &SpmOptions<'_>, revision: Option<&PackageRevision>) -> bool {
    !revision.is_some_and(PackageRevision::is_git_revision)
        && opts.artifactbundle_mode(None).is_ok_and(|mode| {
            mode != ArtifactBundleMode::SourceOnly && opts.requires_artifactbundle(mode)
        })
}

/// Where to download a bundle from, and the headers that URL needs. A private GitHub
/// repository serves its assets only from the API endpoint.
async fn artifactbundle_download(
    provider: &GitProvider,
    asset: &ArtifactBundleReleaseAsset,
) -> jdx_err::Result<(String, reqwest::header::HeaderMap)> {
    let url = match (&asset.url_api, &provider.kind) {
        (Some(url_api), GitProviderKind::GitHub) => {
            github::pick_reachable_asset_url(&asset.url, url_api).await
        }
        _ => asset.url.clone(),
    };
    let headers = match provider.kind {
        GitProviderKind::GitLab => gitlab::get_headers(&url, &provider.api_url)?,
        GitProviderKind::GitHub => github::get_headers(&url, &provider.api_url)?,
    };
    Ok((url, headers))
}

async fn resolve_artifactbundle_asset(
    provider: &GitProvider,
    repo: &SwiftPackageRepo,
    revision: &str,
    opts: &SpmOptions<'_>,
    target: Option<&PlatformTarget>,
) -> jdx_err::Result<Option<ArtifactBundleReleaseAsset>> {
    let assets = match provider.kind {
        GitProviderKind::GitLab => {
            gitlab::list_releases_from_url(&provider.api_url, repo.shorthand.as_str())
                .await?
                .into_iter()
                .find(|r| r.tag_name == revision)
                .map(|r| {
                    r.assets
                        .links
                        .into_iter()
                        .map(|a| ArtifactBundleReleaseAsset {
                            name: a.name,
                            url: a.direct_asset_url,
                            url_api: Some(a.url),
                            digest: None,
                        })
                        .collect()
                })
        }
        GitProviderKind::GitHub => {
            github::list_releases_from_url(&provider.api_url, repo.shorthand.as_str())
                .await?
                .into_iter()
                .find(|r| r.tag_name == revision)
                .map(|r| {
                    r.assets
                        .into_iter()
                        .map(|a| ArtifactBundleReleaseAsset {
                            name: a.name,
                            url: a.browser_download_url,
                            url_api: Some(a.url),
                            digest: a.digest,
                        })
                        .collect()
                })
        }
    };
    let Some(assets) = assets else {
        return Ok(None);
    };
    select_artifactbundle_asset(assets, opts, target)
}

fn select_artifactbundle_asset(
    assets: Vec<ArtifactBundleReleaseAsset>,
    opts: &SpmOptions<'_>,
    target: Option<&PlatformTarget>,
) -> jdx_err::Result<Option<ArtifactBundleReleaseAsset>> {
    let artifactbundle_asset = opts.artifactbundle_asset(target);
    if let Some(name) = artifactbundle_asset {
        if !is_artifactbundle_zip(&name) {
            bail!("artifactbundle_asset must end with .artifactbundle.zip, got {name}");
        }
        return assets
            .into_iter()
            .find(|a| a.name == name)
            .map(Some)
            .ok_or_else(|| {
                jdx_err::err!("artifactbundle_asset not found in release assets: {name}")
            });
    }

    let candidates = assets
        .into_iter()
        .filter(|a| is_artifactbundle_zip(&a.name))
        .collect::<Vec<_>>();
    match candidates.len() {
        0 => Ok(None),
        1 => Ok(candidates.into_iter().next()),
        _ => bail!(
            "multiple SwiftPM artifact bundles found: {}. Set artifactbundle_asset to choose one",
            candidates
                .into_iter()
                .map(|a| a.name)
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn is_artifactbundle_zip(name: &str) -> bool {
    name.to_lowercase().ends_with(".artifactbundle.zip")
}

#[derive(Debug, Deserialize)]
struct SwiftTargetInfo {
    target: SwiftTarget,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SwiftTarget {
    triple: String,
    unversioned_triple: String,
    module_triple: String,
}

fn parse_swift_target_triples(json: &str) -> jdx_err::Result<Vec<String>> {
    let info = serde_json::from_str::<SwiftTargetInfo>(json)
        .wrap_err("Failed to parse swift target info")?;
    let mut seen = std::collections::HashSet::new();
    let triples = vec![
        info.target.unversioned_triple,
        info.target.triple,
        info.target.module_triple,
    ]
    .into_iter()
    .filter(|triple| seen.insert(triple.clone()))
    .collect();
    Ok(triples)
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ArtifactBundleBinary {
    name: String,
    path: PathBuf,
}

fn artifactbundle_binaries(
    extract_dir: &Path,
    target_triples: &[String],
) -> jdx_err::Result<Vec<ArtifactBundleBinary>> {
    let mut binaries = vec![];
    let root = extract_dir.canonicalize()?;
    for bundle in artifactbundle_dirs(extract_dir)? {
        let info = read_archive_metadata(&bundle.join("info.json"))?;
        let manifest = serde_json::from_str::<ArtifactBundleInfo>(&info)
            .wrap_err("Failed to parse artifact bundle info.json")?;
        for (name, artifact) in manifest.artifacts {
            if artifact.r#type != "executable" {
                continue;
            }
            // The name becomes the installed file's name under bin/.
            ensure_plain_bin_name("artifact bundle executable name", &name)?;
            for variant in artifact.variants {
                if variant
                    .supported_triples
                    .iter()
                    .any(|triple| target_triples.contains(triple))
                {
                    let path = bundle.join(&variant.path);
                    if !path.is_file() {
                        bail!(
                            "artifact bundle executable does not exist: {}",
                            path.display()
                        );
                    }
                    // The executable is copied into the install, so it must be
                    // part of the bundle, not reached through `..`, an absolute
                    // path or a symlink the bundle shipped.
                    if !path.canonicalize()?.starts_with(&root) {
                        bail!(
                            "artifact bundle executable {:?} is outside the bundle",
                            variant.path
                        );
                    }
                    binaries.push(ArtifactBundleBinary {
                        name: name.clone(),
                        path,
                    });
                    break;
                }
            }
        }
    }
    Ok(binaries)
}

/// Whether an extracted bundle has an executable for `target`'s OS and architecture.
/// The Swift triples of a platform other than the host are not known, so a variant's
/// triples are matched by OS and architecture name.
fn artifactbundle_supports_target(
    extract_dir: &Path,
    target: &PlatformTarget,
) -> jdx_err::Result<bool> {
    let (os_names, arch_names): (&[&str], &[&str]) = (
        match target.os_name() {
            "macos" => &["macos", "darwin"],
            "linux" => &["linux"],
            "windows" => &["windows"],
            _ => return Ok(false),
        },
        match target.arch_name() {
            "x64" => &["x86_64", "amd64"],
            "arm64" => &["arm64", "aarch64"],
            _ => return Ok(false),
        },
    );
    let musl = target.libc() == Some("musl");
    for bundle in artifactbundle_dirs(extract_dir)? {
        let info = read_archive_metadata(&bundle.join("info.json"))?;
        let manifest = serde_json::from_str::<ArtifactBundleInfo>(&info)
            .wrap_err("Failed to parse artifact bundle info.json")?;
        let supported = manifest
            .artifacts
            .values()
            .filter(|artifact| artifact.r#type == "executable")
            .flat_map(|artifact| &artifact.variants)
            .flat_map(|variant| &variant.supported_triples)
            .any(|triple| {
                let triple = triple.to_lowercase();
                // A musl target needs a musl variant, and a glibc one must not take it.
                (target.os_name() != "linux"
                    || (triple.contains("musl") == musl && !triple.contains("android")))
                    && os_names.iter().any(|os| triple.contains(os))
                    && arch_names.iter().any(|arch| triple.starts_with(arch))
            });
        if supported {
            return Ok(true);
        }
    }
    Ok(false)
}

fn artifactbundle_dirs(extract_dir: &Path) -> jdx_err::Result<Vec<PathBuf>> {
    let mut bundles = vec![];
    if extract_dir.join("info.json").is_file() {
        bundles.push(extract_dir.to_path_buf());
    }

    for entry in std::fs::read_dir(extract_dir)
        .wrap_err_with(|| format!("failed to read_dir: {}", extract_dir.display()))?
    {
        let path = entry?.path();
        if !path.is_dir() {
            continue;
        }
        if is_artifactbundle_dir(&path) {
            bundles.push(path);
        } else {
            bundles.extend(direct_artifactbundle_dirs(&path)?);
        }
    }
    bundles.sort();
    Ok(bundles)
}

fn direct_artifactbundle_dirs(dir: &Path) -> jdx_err::Result<Vec<PathBuf>> {
    let mut bundles = vec![];
    for entry in
        std::fs::read_dir(dir).wrap_err_with(|| format!("failed to read_dir: {}", dir.display()))?
    {
        let path = entry?.path();
        if path.is_dir() && is_artifactbundle_dir(&path) {
            bundles.push(path);
        }
    }
    bundles.sort();
    Ok(bundles)
}

fn is_artifactbundle_dir(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "artifactbundle") && path.join("info.json").is_file()
}

fn filter_artifactbundle_binaries(
    opts: &SpmOptions<'_>,
    binaries: Vec<ArtifactBundleBinary>,
) -> jdx_err::Result<Vec<ArtifactBundleBinary>> {
    let names = binaries.iter().map(|b| b.name.clone()).collect::<Vec<_>>();
    // Without `filter_bins` this is every name the bundle lists, so each
    // binary is looked up in a set, not in a scan of the list.
    let filtered = filter_executables(opts, names)?
        .into_iter()
        .collect::<HashSet<_>>();
    Ok(binaries
        .into_iter()
        .filter(|b| filtered.contains(&b.name))
        .collect())
}

/// https://developer.apple.com/documentation/packagedescription
#[derive(Deserialize)]
struct PackageDescription {
    products: Vec<PackageDescriptionProduct>,
}

#[derive(Deserialize)]
struct PackageDescriptionProduct {
    name: String,
    #[serde(deserialize_with = "PackageDescriptionProductType::deserialize_product_type_field")]
    r#type: PackageDescriptionProductType,
}

#[derive(Deserialize)]
enum PackageDescriptionProductType {
    Executable,
    Other,
}

impl PackageDescriptionProductType {
    fn is_executable(&self) -> bool {
        matches!(self, Self::Executable)
    }

    /// Swift determines the toolchain to use with a given package using a comment in the Package.swift file at the top.
    /// For example:
    ///   // swift-tools-version: 6.0
    ///
    /// The version of the toolchain can be older than the Swift version used to build the package. This versioning gives
    /// Apple the flexibility to introduce and flag breaking changes in the toolchain.
    ///
    /// How to determine the product type is something that might change across different versions of Swift.
    ///
    /// ## Swift 5.x
    ///
    /// Product type is a key in the map with an undocumented value that we are not interested in and can be easily skipped.
    ///
    /// Example:
    /// ```json
    /// "type" : {
    ///     "executable" : null
    /// }
    /// ```
    /// or
    /// ```json
    /// "type" : {
    ///     "library" : [
    ///       "automatic"
    ///     ]
    /// }
    /// ```
    ///
    /// ## Swift 6.x
    ///
    /// The product type is directly the value under the key "type"
    ///
    /// Example:
    ///
    /// ```json
    /// "type": "executable"
    /// ```
    ///
    fn deserialize_product_type_field<'de, D>(
        deserializer: D,
    ) -> Result<PackageDescriptionProductType, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct TypeFieldVisitor;

        impl<'de> Visitor<'de> for TypeFieldVisitor {
            type Value = PackageDescriptionProductType;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a map with a key 'executable' or other types")
            }

            fn visit_map<V>(self, mut map: V) -> Result<Self::Value, V::Error>
            where
                V: MapAccess<'de>,
            {
                if let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "type" => {
                            let value: String = map.next_value()?;
                            if value == "executable" {
                                Ok(PackageDescriptionProductType::Executable)
                            } else {
                                Ok(PackageDescriptionProductType::Other)
                            }
                        }
                        "executable" => {
                            // Skip the value by reading it into a dummy serde_json::Value
                            let _value: serde_json::Value = map.next_value()?;
                            Ok(PackageDescriptionProductType::Executable)
                        }
                        _ => {
                            let _value: serde_json::Value = map.next_value()?;
                            Ok(PackageDescriptionProductType::Other)
                        }
                    }
                } else {
                    Err(serde::de::Error::custom("missing key"))
                }
            }
        }

        deserializer.deserialize_map(TypeFieldVisitor)
    }
}

/// https://github.com/swiftlang/swift-evolution/blob/main/proposals/0305-swiftpm-binary-target-improvements.md
#[derive(Deserialize)]
struct ArtifactBundleInfo {
    artifacts: std::collections::BTreeMap<String, ArtifactBundleArtifact>,
}

#[derive(Deserialize)]
struct ArtifactBundleArtifact {
    r#type: String,
    variants: Vec<ArtifactBundleVariant>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ArtifactBundleVariant {
    path: String,
    supported_triples: Vec<String>,
}

/// Copies the bundle's executables into `artifactbundle/bin` and links each
/// name into `bin`.
///
/// info.json can list one file under any number of names. Each file is copied
/// once and its other names link to that copy, so the install takes no more
/// space than the unpacked bundle, which `extract_max_ratio` bounds.
fn install_artifactbundle_binaries(
    install_path: &Path,
    binaries: Vec<ArtifactBundleBinary>,
) -> Result<()> {
    let bin_path = install_path.join("bin");
    let artifact_bin_path = install_path.join("artifactbundle").join("bin");
    file::create_dir_all(&bin_path)?;
    file::create_dir_all(&artifact_bin_path)?;
    // A name that several bundles of the zip list goes to the last of them.
    let mut sources = BTreeMap::new();
    for binary in binaries {
        sources.insert(binary.name, binary.path.canonicalize()?);
    }
    let mut copies: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    for (name, source) in sources {
        let installed_binary = match copies.get(&source) {
            Some(copy) => copy.clone(),
            None => {
                let copy = artifact_bin_path.join(&name);
                file::copy(&source, &copy)?;
                file::make_executable(&copy)?;
                copies.insert(source, copy.clone());
                copy
            }
        };
        file::make_symlink(&installed_binary, &bin_path.join(&name))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::args::BackendResolution;
    use crate::{
        config::Config,
        toolset::{ToolSource, ToolVersionOptions},
    };

    use super::*;
    use indexmap::indexmap;
    use pretty_assertions::assert_str_eq;

    /// In safe mode a self-hosted package named by URL is refused rather than
    /// looked up on the public API, where the same `owner/repo` is another
    /// project with its own releases and artifact bundles.
    #[test]
    fn test_safe_mode_refuses_a_self_hosted_name() {
        let ba = |tool: &str, opts: Option<ToolVersionOptions>| {
            BackendArg::new_raw(
                "spm".to_string(),
                Some(tool.to_string()),
                tool.to_string(),
                opts,
                BackendResolution::new(true),
            )
        };
        let provider = |ba: &BackendArg| {
            let raw_opts = ba.opts();
            GitProvider::for_mode(ba, &SpmOptions::new(&raw_opts), true, None)
        };
        let err = provider(&ba("https://github.acme.com/org/Tool.git", None)).unwrap_err();
        assert!(err.to_string().contains("api_url"), "{err}");
        // github.com and an explicit api_url are unaffected.
        assert_eq!(
            provider(&ba("https://github.com/org/Tool.git", None))
                .unwrap()
                .api_url,
            github::API_URL
        );
        let opts = ToolVersionOptions {
            opts: indexmap! {
                "api_url".to_string() =>
                    toml::Value::String("https://github.acme.com/api/v3".to_string())
            }
            .into(),
            ..Default::default()
        };
        assert_eq!(
            provider(&ba("https://github.acme.com/org/Tool.git", Some(opts)))
                .unwrap()
                .api_url,
            "https://github.acme.com/api/v3"
        );
    }

    #[tokio::test]
    async fn test_git_provider_from_ba() {
        // Example of defining a capture (closure) in Rust:
        let get_ba = |tool: String, opts: Option<ToolVersionOptions>| {
            BackendArg::new_raw(
                "spm".to_string(),
                Some(tool.clone()),
                tool,
                opts,
                BackendResolution::new(true),
            )
        };

        assert_eq!(
            GitProvider::from_ba(&get_ba("tool".to_string(), None)),
            GitProvider {
                api_url: github::API_URL.to_string(),
                kind: GitProviderKind::GitHub
            }
        );

        assert_eq!(
            GitProvider::from_ba(&get_ba(
                "tool".to_string(),
                Some(ToolVersionOptions {
                    opts: indexmap![
                        "provider".to_string() => toml::Value::String("gitlab".to_string())
                    ]
                    .into(),
                    ..Default::default()
                })
            )),
            GitProvider {
                api_url: gitlab::API_URL.to_string(),
                kind: GitProviderKind::GitLab
            }
        );

        assert_eq!(
            GitProvider::from_ba(&get_ba(
                "tool".to_string(),
                Some(ToolVersionOptions {
                    opts: indexmap![
                        "api_url".to_string() => toml::Value::String("https://gitlab.acme.com/api/v4".to_string()),
                        "provider".to_string() => toml::Value::String("gitlab".to_string()),
                    ]
                    .into(),
                    ..Default::default()
                })
            )),
            GitProvider {
                api_url: "https://gitlab.acme.com/api/v4".to_string(),
                kind: GitProviderKind::GitLab
            }
        );

        // Self-hosted GitHub Enterprise URL without api_url -> should derive from host
        assert_eq!(
            GitProvider::from_ba(&get_ba(
                "https://github.acme.com/org/Tool.git".to_string(),
                None
            )),
            GitProvider {
                api_url: "https://github.acme.com/api/v3".to_string(),
                kind: GitProviderKind::GitHub
            }
        );

        // Self-hosted GitLab URL without api_url -> should derive from host
        assert_eq!(
            GitProvider::from_ba(&get_ba(
                "https://gitlab.acme.com/org/Tool.git".to_string(),
                Some(ToolVersionOptions {
                    opts: indexmap![
                        "provider".to_string() => toml::Value::String("gitlab".to_string())
                    ]
                    .into(),
                    ..Default::default()
                })
            )),
            GitProvider {
                api_url: "https://gitlab.acme.com/api/v4".to_string(),
                kind: GitProviderKind::GitLab
            }
        );

        // github.com URL without api_url -> should use default
        assert_eq!(
            GitProvider::from_ba(&get_ba("https://github.com/org/Tool.git".to_string(), None)),
            GitProvider {
                api_url: github::API_URL.to_string(),
                kind: GitProviderKind::GitHub
            }
        );

        // `gitlab.com` in an owner or repository name is not the host
        for tool in [
            "https://github.com/acme/gitlab.com-sync.git",
            "https://github.com/gitlab.com/Tool.git",
            "acme/gitlab.com-sync",
        ] {
            assert_eq!(
                GitProvider::from_ba(&get_ba(tool.to_string(), None)),
                GitProvider::default(),
                "{tool}"
            );
        }
        assert_eq!(
            GitProvider::from_ba(&get_ba(
                "https://github.acme.com/org/gitlab.com-sync.git".to_string(),
                None
            )),
            GitProvider {
                api_url: "https://github.acme.com/api/v3".to_string(),
                kind: GitProviderKind::GitHub
            }
        );

        // Explicit api_url should take precedence over derived URL
        assert_eq!(
            GitProvider::from_ba(&get_ba(
                "https://github.acme.com/org/Tool.git".to_string(),
                Some(ToolVersionOptions {
                    opts: indexmap![
                        "api_url".to_string() => toml::Value::String("https://custom-api.acme.com/v3".to_string())
                    ]
                    .into(),
                    ..Default::default()
                })
            )),
            GitProvider {
                api_url: "https://custom-api.acme.com/v3".to_string(),
                kind: GitProviderKind::GitHub
            }
        );
    }

    #[tokio::test]
    async fn test_spm_repo_init_by_shorthand() {
        let _config = Config::get().await.unwrap();
        let package_repo =
            SwiftPackageRepo::new("nicklockwood/SwiftFormat", &GitProvider::default()).unwrap();
        assert_str_eq!(
            package_repo.url.as_str(),
            "https://github.com/nicklockwood/SwiftFormat.git"
        );
        assert_str_eq!(package_repo.shorthand, "nicklockwood/SwiftFormat");

        let package_repo = SwiftPackageRepo::new(
            "acme/nicklockwood/SwiftFormat",
            &GitProvider {
                api_url: gitlab::API_URL.to_string(),
                kind: GitProviderKind::GitLab,
            },
        )
        .unwrap();
        assert_str_eq!(
            package_repo.url.as_str(),
            "https://gitlab.com/acme/nicklockwood/SwiftFormat.git"
        );
        assert_str_eq!(package_repo.shorthand, "acme/nicklockwood/SwiftFormat");
    }

    #[tokio::test]
    async fn test_spm_repo_init_name() {
        let _config = Config::get().await.unwrap();
        assert!(
            SwiftPackageRepo::new("owner/name.swift", &GitProvider::default()).is_ok(),
            "name part can contain ."
        );
        assert!(
            SwiftPackageRepo::new("owner/name_swift", &GitProvider::default()).is_ok(),
            "name part can contain _"
        );
        assert!(
            SwiftPackageRepo::new("owner/name-swift", &GitProvider::default()).is_ok(),
            "name part can contain -"
        );
        assert!(
            SwiftPackageRepo::new("owner/name$swift", &GitProvider::default()).is_err(),
            "name part cannot contain characters other than a-zA-Z0-9._-"
        );
    }

    #[tokio::test]
    async fn test_spm_repo_init_by_url() {
        let package_repo = SwiftPackageRepo::new(
            "https://github.com/nicklockwood/SwiftFormat.git",
            &GitProvider::default(),
        )
        .unwrap();
        assert_str_eq!(
            package_repo.url.as_str(),
            "https://github.com/nicklockwood/SwiftFormat.git"
        );
        assert_str_eq!(package_repo.shorthand, "nicklockwood/SwiftFormat");

        let package_repo = SwiftPackageRepo::new(
            "https://gitlab.acme.com/acme/someuser/SwiftTool.git",
            &GitProvider {
                api_url: "https://api.gitlab.acme.com/api/v4".to_string(),
                kind: GitProviderKind::GitLab,
            },
        )
        .unwrap();
        assert_str_eq!(
            package_repo.url.as_str(),
            "https://gitlab.acme.com/acme/someuser/SwiftTool.git"
        );
        assert_str_eq!(package_repo.shorthand, "acme/someuser/SwiftTool");
    }

    #[test]
    fn test_spm_repo_init_by_shorthand_uses_custom_api_url_host() {
        let cases = [
            (
                GitProviderKind::GitHub,
                "https://github.acme.com/api/v3",
                "https://github.acme.com/acme/SwiftTool.git",
            ),
            (
                GitProviderKind::GitHub,
                "https://github.acme.com/api/v3/",
                "https://github.acme.com/acme/SwiftTool.git",
            ),
            (
                GitProviderKind::GitHub,
                "https://api.acme.ghe.com",
                "https://acme.ghe.com/acme/SwiftTool.git",
            ),
            (
                GitProviderKind::GitHub,
                github::API_URL,
                "https://github.com/acme/SwiftTool.git",
            ),
            (
                GitProviderKind::GitLab,
                "https://gitlab.acme.com/api/v4",
                "https://gitlab.acme.com/acme/SwiftTool.git",
            ),
            (
                GitProviderKind::GitLab,
                "https://acme.com/gitlab/api/v4",
                "https://acme.com/gitlab/acme/SwiftTool.git",
            ),
            (
                GitProviderKind::GitLab,
                gitlab::API_URL,
                "https://gitlab.com/acme/SwiftTool.git",
            ),
            // Credentials in api_url never reach the clone URL.
            (
                GitProviderKind::GitHub,
                "https://user:token@github.acme.com/api/v3",
                "https://github.acme.com/acme/SwiftTool.git",
            ),
            (
                GitProviderKind::GitLab,
                "https://oauth2:token@gitlab.acme.com/api/v4?private=1",
                "https://gitlab.acme.com/acme/SwiftTool.git",
            ),
            // Unrecognized shapes (a proxy or mirror of the public API) keep
            // cloning from the public host instead of from the API path.
            (
                GitProviderKind::GitHub,
                "https://ghproxy.acme.com/api/github",
                "https://github.com/acme/SwiftTool.git",
            ),
            (
                GitProviderKind::GitHub,
                "https://ghproxy.acme.com",
                "https://github.com/acme/SwiftTool.git",
            ),
            (
                GitProviderKind::GitLab,
                "https://api.gitlab.acme.com",
                "https://gitlab.com/acme/SwiftTool.git",
            ),
            (
                GitProviderKind::GitHub,
                "not a url",
                "https://github.com/acme/SwiftTool.git",
            ),
        ];
        for (kind, api_url, expected) in cases {
            let provider = GitProvider {
                api_url: api_url.to_string(),
                kind,
            };
            let package_repo = SwiftPackageRepo::new("acme/SwiftTool", &provider).unwrap();
            assert_str_eq!(package_repo.url.as_str(), expected, "api_url: {api_url}");
            assert_str_eq!(package_repo.shorthand, "acme/SwiftTool");
        }
    }

    #[test]
    fn test_spm_requires_lockfile_urls_only_for_bundled_releases() {
        let backend = SPMBackend::from_arg(BackendArg::new_raw(
            "spm".to_string(),
            Some("spm:acme/SwiftTool".to_string()),
            "acme/SwiftTool".to_string(),
            None,
            BackendResolution::new(true),
        ));
        assert!(backend.supports_lockfile_url());

        let mut tv = tool_version("1.2.3");
        assert!(!backend.requires_lockfile_url(&tv));
        tv.lock_platforms.insert(
            "linux-x64".to_string(),
            PlatformInfo {
                url: Some("https://example.com/tool.artifactbundle.zip".to_string()),
                ..Default::default()
            },
        );
        assert!(backend.requires_lockfile_url(&tv));

        // A platform that opts out of bundles has no URL to lock, even when another does
        let current = crate::platform::Platform::current();
        let mut tv = tool_version("1.2.3");
        let mut own = toml::Table::new();
        own.insert("artifactbundle".to_string(), toml::Value::Boolean(false));
        let mut platforms = toml::Table::new();
        platforms.insert(current.to_key(), toml::Value::Table(own));
        let mut options = ToolVersionOptions::default();
        options
            .opts
            .insert("platforms".to_string(), toml::Value::Table(platforms));
        tv.request = ToolRequest::new_with_options(
            Arc::new(tv.ba().clone()),
            "1.2.3",
            options,
            ToolSource::Argument,
        )
        .unwrap();
        tv.lock_platforms.insert(
            "other-platform".to_string(),
            PlatformInfo {
                url: Some("https://example.com/tool.artifactbundle.zip".to_string()),
                ..Default::default()
            },
        );
        assert!(!backend.requires_lockfile_url(&tv));

        // A request for a bundle has one to lock, even before any entry exists
        let required = opts_with("artifactbundle", toml::Value::Boolean(true));
        assert!(asks_for_bundle(&SpmOptions::new(&required), None));
        let asset = opts_with(
            "artifactbundle_asset",
            toml::Value::String("tool.artifactbundle.zip".to_string()),
        );
        assert!(asks_for_bundle(&SpmOptions::new(&asset), None));
        let git = PackageRevision::Git("0123456789abcdef".to_string());
        assert!(!asks_for_bundle(&SpmOptions::new(&required), Some(&git)));
        let source_only = opts_with("artifactbundle", toml::Value::Boolean(false));
        assert!(!asks_for_bundle(&SpmOptions::new(&source_only), None));
        // A named asset does not override an explicit source-only request
        let source_only_asset = ToolVersionOptions {
            opts: indexmap![
                "artifactbundle".to_string() => toml::Value::Boolean(false),
                "artifactbundle_asset".to_string() => toml::Value::String("tool.artifactbundle.zip".to_string()),
            ]
            .into(),
            ..Default::default()
        };
        assert!(!asks_for_bundle(&SpmOptions::new(&source_only_asset), None));
        assert!(!asks_for_bundle(
            &SpmOptions::new(&ToolVersionOptions::default()),
            None
        ));

        // Safe mode drops lockfile URLs but keeps checksums, which also mark a bundle
        let mut tv = tool_version("1.2.3");
        tv.lock_platforms.insert(
            "linux-x64".to_string(),
            PlatformInfo {
                checksum: Some("sha256:abc".to_string()),
                ..Default::default()
            },
        );
        assert!(backend.requires_lockfile_url(&tv));
    }

    fn opts_with_filter_bins(value: toml::Value) -> ToolVersionOptions {
        ToolVersionOptions {
            opts: indexmap!["filter_bins".to_string() => value].into(),
            ..Default::default()
        }
    }

    fn opts_with(key: &str, value: toml::Value) -> ToolVersionOptions {
        ToolVersionOptions {
            opts: indexmap![key.to_string() => value].into(),
            ..Default::default()
        }
    }

    fn tool_version(version: &str) -> ToolVersion {
        let ba = Arc::new(BackendArg::new_raw(
            "spm:owner/repo".to_string(),
            Some("owner/repo".to_string()),
            "owner/repo".to_string(),
            None,
            BackendResolution::new(true),
        ));
        let request = ToolRequest::new(ba, version, ToolSource::Argument).unwrap();
        ToolVersion::new(request, version.to_string())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_inline_install_command_uses_install_environment() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("helpers");
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(bin.join("sh"), "#!/bin/sh\nexit 99\n").unwrap();
        std::fs::set_permissions(bin.join("sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        symlink("/bin/cp", bin.join("copy-probe")).unwrap();
        let mut tv = tool_version("1.2.3");
        let ba = Arc::new(tv.ba().clone());
        let mut options = ToolVersionOptions::default();
        options
            .core
            .install_env
            .insert("PATH".into(), bin.to_string_lossy().as_ref().into());
        tv.request =
            ToolRequest::new_with_options(ba.clone(), "1.2.3", options, ToolSource::Argument)
                .unwrap();
        tv.install_path = Some(dir.path().join("prefix"));
        std::fs::create_dir_all(tv.install_path().join("bin")).unwrap();
        let config = Config::get().await.unwrap();
        let ctx = InstallContext {
            config,
            ts: Arc::new(Default::default()),
            pr: crate::ui::multi_progress_report::MultiProgressReport::get()
                .add("inline install")
                .into(),
            force: false,
            dry_run: false,
            explicit_yes: false,
            locked: false,
            verify: false,
            before_date: None,
            keep_unless_replaced: false,
            dependency_override: None,
            named_tool_dirs: Default::default(),
            dependency_context: Default::default(),
        };
        SPMBackend { ba }
            .run_install_command(
                &ctx,
                &tv,
                dir.path(),
                "copy-probe /bin/cp prefix/bin/copied",
            )
            .await
            .unwrap();
        assert!(tv.install_path().join("bin/copied").is_file());
    }

    #[test]
    fn package_revision_distinguishes_releases_from_git_revisions() {
        assert_eq!(package_revision(&tool_version("1.2.3")), None);
        assert_eq!(
            package_revision(&tool_version("rev:0123456789abcdef")),
            Some(PackageRevision::Git("0123456789abcdef".to_string()))
        );
        assert_eq!(
            package_revision(&tool_version("ref:0123456789abcdef")),
            Some(PackageRevision::Git("0123456789abcdef".to_string()))
        );
        assert_eq!(package_revision(&tool_version("branch:main")), None);
    }

    #[test]
    fn git_revisions_skip_or_reject_artifact_bundles() {
        let revision = PackageRevision::Git("0123456789abcdef".to_string());
        let default_opts = ToolVersionOptions::default();
        let default_opts = SpmOptions::new(&default_opts);
        assert!(
            !should_try_artifactbundle(
                &revision,
                &default_opts,
                ArtifactBundleMode::Auto,
                false,
                "rev:0123456789abcdef"
            )
            .unwrap()
        );

        let required = opts_with("artifactbundle", toml::Value::Boolean(true));
        let required = SpmOptions::new(&required);
        let err = should_try_artifactbundle(
            &revision,
            &required,
            ArtifactBundleMode::Required,
            false,
            "rev:0123456789abcdef",
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("must be built from source"));

        let err = should_try_artifactbundle(
            &revision,
            &default_opts,
            ArtifactBundleMode::Auto,
            true,
            "ref:0123456789abcdef",
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("must be built from source"));
    }

    #[test]
    fn test_lockfile_options_include_artifact_inputs_not_filter_bins() {
        let mut opts = ToolVersionOptions::default();
        opts.opts.insert(
            "provider".to_string(),
            toml::Value::String("GitLab".to_string()),
        );
        opts.opts.insert(
            "api_url".to_string(),
            toml::Value::String("https://gitlab.example.com/api/v4/".to_string()),
        );
        opts.opts
            .insert("artifactbundle".to_string(), toml::Value::Boolean(true));
        opts.opts.insert(
            "artifactbundle_asset".to_string(),
            toml::Value::String("tool.artifactbundle.zip".to_string()),
        );
        opts.opts.insert(
            "filter_bins".to_string(),
            toml::Value::String("tool".to_string()),
        );

        assert_eq!(
            SpmOptions::new(&opts).lockfile_options(&PlatformTarget::from_current()),
            BTreeMap::from([
                (
                    "api_url".to_string(),
                    "https://gitlab.example.com/api/v4".to_string()
                ),
                ("artifactbundle".to_string(), "true".to_string()),
                (
                    "artifactbundle_asset".to_string(),
                    "tool.artifactbundle.zip".to_string()
                ),
                ("provider".to_string(), "gitlab".to_string()),
            ])
        );
    }

    #[test]
    fn test_lockfile_options_use_target_platform_artifact_inputs() {
        let mut opts = ToolVersionOptions::default();
        let mut platforms = toml::Table::new();
        let mut linux = toml::Table::new();
        let mut windows = toml::Table::new();
        linux.insert(
            "artifactbundle_asset".to_string(),
            toml::Value::String("linux.artifactbundle.zip".to_string()),
        );
        windows.insert(
            "artifactbundle_asset".to_string(),
            toml::Value::String("windows.artifactbundle.zip".to_string()),
        );
        platforms.insert("linux-x64".to_string(), toml::Value::Table(linux));
        platforms.insert("windows-x64".to_string(), toml::Value::Table(windows));
        opts.opts
            .insert("platforms".to_string(), toml::Value::Table(platforms));

        let linux = PlatformTarget::new(crate::platform::Platform::parse("linux-x64").unwrap());
        let windows = PlatformTarget::new(crate::platform::Platform::parse("windows-x64").unwrap());

        assert_eq!(
            SpmOptions::new(&opts).lockfile_options(&linux),
            BTreeMap::from([(
                "artifactbundle_asset".to_string(),
                "linux.artifactbundle.zip".to_string()
            )])
        );
        assert_eq!(
            SpmOptions::new(&opts).lockfile_options(&windows),
            BTreeMap::from([(
                "artifactbundle_asset".to_string(),
                "windows.artifactbundle.zip".to_string()
            )])
        );

        let mut current_host_only_opts = ToolVersionOptions::default();
        let mut platforms = toml::Table::new();
        let mut linux = toml::Table::new();
        linux.insert(
            "artifactbundle_asset".to_string(),
            toml::Value::String("linux.artifactbundle.zip".to_string()),
        );
        platforms.insert("linux-x64".to_string(), toml::Value::Table(linux));
        current_host_only_opts
            .opts
            .insert("platforms".to_string(), toml::Value::Table(platforms));

        assert!(
            SpmOptions::new(&current_host_only_opts)
                .lockfile_options(&windows)
                .is_empty()
        );
    }

    #[test]
    fn test_install_time_options_include_layout_and_artifact_inputs() {
        assert_eq!(
            install_time_option_keys(),
            vec![
                "provider".to_string(),
                "api_url".to_string(),
                "artifactbundle".to_string(),
                "artifactbundle_asset".to_string(),
                "filter_bins".to_string(),
                "install_command".to_string(),
            ]
        );
    }

    #[test]
    fn test_install_command() {
        let opts = ToolVersionOptions::default();
        assert_eq!(SpmOptions::new(&opts).install_command().unwrap(), None);

        let opts = opts_with(
            "install_command",
            toml::Value::String("  make install  ".to_string()),
        );
        assert_eq!(
            SpmOptions::new(&opts).install_command().unwrap(),
            Some("make install".to_string())
        );
    }

    #[test]
    fn test_install_command_rejects_empty_or_invalid_values() {
        for value in [
            toml::Value::String(" \t ".to_string()),
            toml::Value::Boolean(true),
            toml::Value::Array(vec![toml::Value::String("make install".to_string())]),
        ] {
            let opts = opts_with("install_command", value);
            assert_str_eq!(
                SpmOptions::new(&opts)
                    .install_command()
                    .unwrap_err()
                    .to_string(),
                "install_command must be a non-empty string"
            );
        }
    }

    #[test]
    fn test_install_command_conflicts_with_filter_bins() {
        let mut opts = ToolVersionOptions::default();
        opts.opts.insert(
            "install_command".to_string(),
            toml::Value::String("make install".to_string()),
        );
        opts.opts.insert(
            "filter_bins".to_string(),
            toml::Value::String("danger-swift".to_string()),
        );

        assert_str_eq!(
            SpmOptions::new(&opts)
                .source_install_command()
                .unwrap_err()
                .to_string(),
            "install_command cannot be used with filter_bins"
        );
    }

    #[test]
    fn test_verify_install_command_output() {
        let temp = tempfile::tempdir().unwrap();
        let bin_path = temp.path().join("bin");

        // missing bin/ or an empty bin/ means the command installed nothing
        let err = verify_install_command_output("make install", &bin_path)
            .unwrap_err()
            .to_string();
        assert!(err.contains("installed no executable into"), "{err}");
        std::fs::create_dir_all(&bin_path).unwrap();
        assert!(verify_install_command_output("make install", &bin_path).is_err());

        // a directory alone is not an installed executable
        std::fs::create_dir(bin_path.join("placeholder")).unwrap();
        assert!(verify_install_command_output("make install", &bin_path).is_err());

        let executable = bin_path.join(if cfg!(windows) {
            "danger-swift.exe"
        } else {
            "danger-swift"
        });
        std::fs::write(&executable, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            // a regular file that cannot be run is not an installed executable
            assert!(verify_install_command_output("make install", &bin_path).is_err());
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert!(verify_install_command_output("make install", &bin_path).is_ok());
    }

    fn release_asset(name: &str) -> ArtifactBundleReleaseAsset {
        ArtifactBundleReleaseAsset {
            name: name.to_string(),
            url: format!("https://example.com/{name}"),
            url_api: None,
            digest: None,
        }
    }

    fn filter_bins(raw: &ToolVersionOptions) -> Option<Vec<String>> {
        SpmOptions::new(raw).filter_bins()
    }

    fn filter_executables_with_raw(
        raw: &ToolVersionOptions,
        executables: Vec<String>,
    ) -> jdx_err::Result<Vec<String>> {
        let opts = SpmOptions::new(raw);
        filter_executables(&opts, executables)
    }

    #[test]
    fn test_resolve_artifactbundle_mode() {
        let default_opts = ToolVersionOptions::default();
        assert_eq!(
            SpmOptions::new(&default_opts)
                .artifactbundle_mode(None)
                .unwrap(),
            ArtifactBundleMode::Auto
        );
        let required_opts = opts_with("artifactbundle", toml::Value::Boolean(true));
        assert_eq!(
            SpmOptions::new(&required_opts)
                .artifactbundle_mode(None)
                .unwrap(),
            ArtifactBundleMode::Required
        );
        let source_only_opts = opts_with("artifactbundle", toml::Value::Boolean(false));
        assert_eq!(
            SpmOptions::new(&source_only_opts)
                .artifactbundle_mode(None)
                .unwrap(),
            ArtifactBundleMode::SourceOnly
        );
        let required_opts = opts_with("artifactbundle", toml::Value::String("TRUE".to_string()));
        assert_eq!(
            SpmOptions::new(&required_opts)
                .artifactbundle_mode(None)
                .unwrap(),
            ArtifactBundleMode::Required
        );
        let required_opts = opts_with("artifactbundle", toml::Value::String("1".to_string()));
        assert_eq!(
            SpmOptions::new(&required_opts)
                .artifactbundle_mode(None)
                .unwrap(),
            ArtifactBundleMode::Required
        );
        let source_only_opts =
            opts_with("artifactbundle", toml::Value::String("FALSE".to_string()));
        assert_eq!(
            SpmOptions::new(&source_only_opts)
                .artifactbundle_mode(None)
                .unwrap(),
            ArtifactBundleMode::SourceOnly
        );
        let source_only_opts = opts_with("artifactbundle", toml::Value::String("0".to_string()));
        assert_eq!(
            SpmOptions::new(&source_only_opts)
                .artifactbundle_mode(None)
                .unwrap(),
            ArtifactBundleMode::SourceOnly
        );
        let invalid_opts = opts_with("artifactbundle", toml::Value::String("00".to_string()));
        assert!(
            SpmOptions::new(&invalid_opts)
                .artifactbundle_mode(None)
                .is_err()
        );
        let invalid_opts = opts_with(
            "artifactbundle",
            toml::Value::String("sometimes".to_string()),
        );
        assert!(
            SpmOptions::new(&invalid_opts)
                .artifactbundle_mode(None)
                .is_err()
        );
    }

    #[test]
    fn test_requires_artifactbundle() {
        let default_opts = ToolVersionOptions::default();
        let opts = SpmOptions::new(&default_opts);
        assert!(!opts.requires_artifactbundle(ArtifactBundleMode::Auto));
        assert!(opts.requires_artifactbundle(ArtifactBundleMode::Required));

        let asset_opts = opts_with(
            "artifactbundle_asset",
            toml::Value::String("tool.artifactbundle.zip".to_string()),
        );
        let opts = SpmOptions::new(&asset_opts);
        assert!(opts.requires_artifactbundle(ArtifactBundleMode::Auto));
    }

    #[test]
    fn test_select_artifactbundle_asset() {
        let default_opts = ToolVersionOptions::default();
        let opts = SpmOptions::new(&default_opts);
        let selected = select_artifactbundle_asset(
            vec![release_asset("tool.artifactbundle.zip")],
            &opts,
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(selected.name, "tool.artifactbundle.zip");

        let selected_opts = opts_with(
            "artifactbundle_asset",
            toml::Value::String("tool.artifactbundle.zip".to_string()),
        );
        let opts = SpmOptions::new(&selected_opts);
        let selected = select_artifactbundle_asset(
            vec![
                release_asset("tool.artifactbundle.zip"),
                release_asset("tool.tar.gz"),
            ],
            &opts,
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(selected.name, "tool.artifactbundle.zip");

        let non_bundle_opts = opts_with(
            "artifactbundle_asset",
            toml::Value::String("tool.tar.gz".to_string()),
        );
        let opts = SpmOptions::new(&non_bundle_opts);
        assert!(
            select_artifactbundle_asset(vec![release_asset("tool.tar.gz")], &opts, None).is_err()
        );
        let missing_opts = opts_with(
            "artifactbundle_asset",
            toml::Value::String("missing.artifactbundle.zip".to_string()),
        );
        let opts = SpmOptions::new(&missing_opts);
        assert!(
            select_artifactbundle_asset(
                vec![release_asset("tool.artifactbundle.zip")],
                &opts,
                None
            )
            .is_err()
        );
        let opts = SpmOptions::new(&default_opts);
        assert!(
            select_artifactbundle_asset(
                vec![
                    release_asset("a.artifactbundle.zip"),
                    release_asset("b.artifactbundle.zip"),
                ],
                &opts,
                None,
            )
            .is_err()
        );
        assert!(
            select_artifactbundle_asset(vec![release_asset("tool.tar.gz")], &opts, None)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn test_parse_swift_target_triples() {
        let triples = parse_swift_target_triples(
            r#"{
              "target": {
                "triple": "arm64-apple-macosx26.0",
                "unversionedTriple": "arm64-apple-macosx",
                "moduleTriple": "arm64-apple-macos"
              }
            }"#,
        )
        .unwrap();
        assert_eq!(
            triples,
            vec![
                "arm64-apple-macosx".to_string(),
                "arm64-apple-macosx26.0".to_string(),
                "arm64-apple-macos".to_string(),
            ]
        );
    }

    #[test]
    fn test_parse_swift_target_triples_deduplicates_non_consecutive_values() {
        let triples = parse_swift_target_triples(
            r#"{
              "target": {
                "triple": "arm64-apple-macosx26.0",
                "unversionedTriple": "arm64-apple-macosx",
                "moduleTriple": "arm64-apple-macosx"
              }
            }"#,
        )
        .unwrap();
        assert_eq!(
            triples,
            vec![
                "arm64-apple-macosx".to_string(),
                "arm64-apple-macosx26.0".to_string(),
            ]
        );
    }

    #[test]
    fn test_artifactbundle_binaries() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = tmp.path().join("tool.artifactbundle");
        let bin = bundle.join("tool-1.0.0-macosx/bin");
        file::create_dir_all(&bin).unwrap();
        file::write(bin.join("tool"), "").unwrap();
        file::write(
            bundle.join("info.json"),
            r#"{
              "schemaVersion": "1.0",
              "artifacts": {
                "tool": {
                  "version": "1.0.0",
                  "type": "executable",
                  "variants": [
                    {
                      "path": "tool-1.0.0-macosx/bin/tool",
                      "supportedTriples": ["arm64-apple-macosx"]
                    }
                  ]
                },
                "library": {
                  "version": "1.0.0",
                  "type": "library",
                  "variants": [
                    {
                      "path": "lib",
                      "supportedTriples": ["arm64-apple-macosx"]
                    }
                  ]
                }
              }
            }"#,
        )
        .unwrap();

        let binaries =
            artifactbundle_binaries(tmp.path(), &["arm64-apple-macosx".to_string()]).unwrap();
        assert_eq!(binaries.len(), 1);
        assert_eq!(binaries[0].name, "tool");
        assert_eq!(binaries[0].path, bin.join("tool"));

        let binaries =
            artifactbundle_binaries(tmp.path(), &["x86_64-unknown-linux-gnu".to_string()]).unwrap();
        assert!(binaries.is_empty());
    }

    #[test]
    fn artifactbundle_info_json_is_read_up_to_a_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = tmp.path().join("tool.artifactbundle");
        file::create_dir_all(bundle.join("bin")).unwrap();
        file::write(bundle.join("bin/tool"), "").unwrap();
        let info = r#"{"schemaVersion": "1.0", "artifacts": {"tool": {"version": "1.0.0",
            "type": "executable", "variants": [{"path": "bin/tool",
            "supportedTriples": ["arm64-apple-macosx"]}]}}}"#;
        let limit = crate::backend::static_helpers::ARCHIVE_METADATA_LIMIT as usize;
        let triples = ["arm64-apple-macosx".to_string()];

        file::write(
            bundle.join("info.json"),
            format!("{info}{}", " ".repeat(limit - info.len())),
        )
        .unwrap();
        assert_eq!(
            artifactbundle_binaries(tmp.path(), &triples).unwrap().len(),
            1
        );

        file::write(
            bundle.join("info.json"),
            format!("{info}{}", " ".repeat(limit + 1 - info.len())),
        )
        .unwrap();
        let err = artifactbundle_binaries(tmp.path(), &triples).unwrap_err();
        assert!(
            format!("{err:#}").contains("larger than 1 MiB"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn artifactbundle_lock_entry_stays_only_for_an_installed_bundle() {
        let asset = ArtifactBundleReleaseAsset {
            name: "tool.artifactbundle.zip".to_string(),
            url: "https://example.com/tool.artifactbundle.zip".to_string(),
            url_api: None,
            digest: Some("sha256:bundle".to_string()),
        };
        let earlier = PlatformInfo {
            url: Some("https://example.com/earlier.artifactbundle.zip".to_string()),
            checksum: Some("sha256:earlier".to_string()),
            ..Default::default()
        };
        // An info.json over the metadata limit is one of the errors the caller
        // answers with a source build.
        let tmp = tempfile::tempdir().unwrap();
        let bundle = tmp.path().join("tool.artifactbundle");
        file::create_dir_all(&bundle).unwrap();
        let limit = crate::backend::static_helpers::ARCHIVE_METADATA_LIMIT as usize;
        file::write(bundle.join("info.json"), " ".repeat(limit + 1)).unwrap();
        let oversized =
            || artifactbundle_binaries(tmp.path(), &["x86_64-unknown-linux-gnu".to_string()]);

        type Outcome<'a> = Box<dyn Fn() -> Result<bool> + 'a>;
        let cases: Vec<(
            &str,
            Option<PlatformInfo>,
            Outcome<'_>,
            Option<PlatformInfo>,
        )> = vec![
            (
                "error keeps the earlier entry",
                Some(earlier.clone()),
                Box::new(|| oversized().map(|_| true)),
                Some(earlier.clone()),
            ),
            (
                "error leaves no entry",
                None,
                Box::new(|| oversized().map(|_| true)),
                None,
            ),
            (
                "no binary keeps the earlier entry",
                Some(earlier.clone()),
                Box::new(|| Ok(false)),
                Some(earlier.clone()),
            ),
            (
                "installed bundle is recorded",
                None,
                Box::new(|| Ok(true)),
                Some(PlatformInfo {
                    url: Some(asset.url.clone()),
                    checksum: asset.digest.clone(),
                    ..Default::default()
                }),
            ),
        ];
        for (name, before, outcome, after) in cases {
            let mut tv = tool_version("1.2.3");
            if let Some(before) = before {
                tv.lock_platforms.insert("linux-x64".to_string(), before);
            }
            let _ = with_artifactbundle_lock_entry(&mut tv, "linux-x64", &asset, |_| outcome());
            assert_eq!(tv.lock_platforms.get("linux-x64"), after.as_ref(), "{name}");
        }
    }

    fn executable_bundle_info(name: &str, path: &str) -> String {
        serde_json::json!({
            "schemaVersion": "1.0",
            "artifacts": {
                name: {
                    "version": "1.0.0",
                    "type": "executable",
                    "variants": [
                        { "path": path, "supportedTriples": ["x86_64-unknown-linux-gnu"] }
                    ]
                }
            }
        })
        .to_string()
    }

    #[test]
    fn artifactbundle_supports_target_matches_os_and_arch() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = tmp.path().join("tool.artifactbundle");
        file::create_dir_all(&bundle).unwrap();
        file::write(
            bundle.join("info.json"),
            serde_json::json!({
                "schemaVersion": "1.0",
                "artifacts": {"tool": {"type": "executable", "version": "1", "variants": [
                    {"path": "bin/tool", "supportedTriples": ["x86_64-unknown-linux-gnu", "arm64-apple-macosx"]}
                ]}}
            })
            .to_string(),
        )
        .unwrap();
        let target =
            |key: &str| PlatformTarget::new(crate::platform::Platform::parse(key).unwrap());
        assert!(artifactbundle_supports_target(tmp.path(), &target("linux-x64")).unwrap());
        assert!(artifactbundle_supports_target(tmp.path(), &target("macos-arm64")).unwrap());
        assert!(!artifactbundle_supports_target(tmp.path(), &target("linux-arm64")).unwrap());
        assert!(!artifactbundle_supports_target(tmp.path(), &target("macos-x64")).unwrap());
        assert!(!artifactbundle_supports_target(tmp.path(), &target("windows-x64")).unwrap());
        // Android is not Linux for Swift's purposes
        let android = tempfile::tempdir().unwrap();
        let bundle = android.path().join("tool.artifactbundle");
        file::create_dir_all(&bundle).unwrap();
        file::write(
            bundle.join("info.json"),
            serde_json::json!({
                "schemaVersion": "1.0",
                "artifacts": {"tool": {"type": "executable", "version": "1", "variants": [
                    {"path": "bin/tool", "supportedTriples": ["x86_64-unknown-linux-android"]}
                ]}}
            })
            .to_string(),
        )
        .unwrap();
        assert!(!artifactbundle_supports_target(android.path(), &target("linux-x64")).unwrap());
        // The first bundle is glibc-only
        assert!(!artifactbundle_supports_target(tmp.path(), &target("linux-x64-musl")).unwrap());
    }

    #[test]
    fn test_artifactbundle_binaries_rejects_names_and_paths_outside_the_bundle() {
        let triples = ["x86_64-unknown-linux-gnu".to_string()];
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("secret");
        file::write(&outside, "secret").unwrap();
        let extract = tmp.path().join("extract");
        let bundle = extract.join("tool.artifactbundle");
        file::create_dir_all(bundle.join("bin")).unwrap();
        file::write(bundle.join("bin/tool"), "").unwrap();

        // The executable's name becomes a file under the install's bin/.
        for name in [
            "../../../../.bashrc",
            "/tmp/tool",
            "sub/tool",
            "..",
            "..\\tool",
        ] {
            file::write(
                bundle.join("info.json"),
                executable_bundle_info(name, "bin/tool"),
            )
            .unwrap();
            let err = artifactbundle_binaries(&extract, &triples).unwrap_err();
            assert!(err.to_string().contains("plain file name"), "{name}: {err}");
        }

        // The variant path is the copy's source and must stay in the bundle.
        for path in ["../../secret", outside.to_str().unwrap()] {
            file::write(
                bundle.join("info.json"),
                executable_bundle_info("tool", path),
            )
            .unwrap();
            let err = artifactbundle_binaries(&extract, &triples).unwrap_err();
            assert!(
                err.to_string().contains("outside the bundle"),
                "{path}: {err}"
            );
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, bundle.join("bin/linked")).unwrap();
            file::write(
                bundle.join("info.json"),
                executable_bundle_info("tool", "bin/linked"),
            )
            .unwrap();
            let err = artifactbundle_binaries(&extract, &triples).unwrap_err();
            assert!(err.to_string().contains("outside the bundle"), "{err}");
        }

        // A path spelled with `./` still names a file in the bundle.
        file::write(
            bundle.join("info.json"),
            executable_bundle_info("tool", "./bin/tool"),
        )
        .unwrap();
        let binaries = artifactbundle_binaries(&extract, &triples).unwrap();
        assert_eq!(binaries.len(), 1);
        assert_eq!(binaries[0].name, "tool");
    }

    /// One file listed under many names is installed once, so the names in
    /// info.json cannot multiply the space the unpacked bundle takes.
    #[cfg(unix)]
    #[test]
    fn test_install_artifactbundle_binaries_copies_each_file_once() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = tmp.path().join("extract/tool.artifactbundle");
        file::create_dir_all(bundle.join("bin")).unwrap();
        file::write(bundle.join("bin/tool"), "tool").unwrap();
        file::write(bundle.join("bin/other"), "other").unwrap();
        let binary = |name: &str, path: &str| ArtifactBundleBinary {
            name: name.to_string(),
            path: bundle.join(path),
        };
        let install = tmp.path().join("install");

        install_artifactbundle_binaries(
            &install,
            vec![
                binary("tool", "bin/tool"),
                binary("alias", "bin/tool"),
                binary("respelled", "bin/../bin/tool"),
                binary("other", "bin/other"),
                // a name that a later bundle lists again is that bundle's
                binary("alias", "bin/other"),
            ],
        )
        .unwrap();

        let copies = std::fs::read_dir(install.join("artifactbundle/bin")).unwrap();
        assert_eq!(copies.count(), 2);
        for (name, content) in [
            ("tool", "tool"),
            ("respelled", "tool"),
            ("alias", "other"),
            ("other", "other"),
        ] {
            let link = install.join("bin").join(name);
            assert!(link.is_symlink(), "{name}");
            assert_eq!(file::read_to_string(&link).unwrap(), content, "{name}");
            assert!(file::is_executable(&link), "{name}");
        }
    }

    #[test]
    fn test_artifactbundle_binaries_uses_first_matching_variant() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = tmp.path().join("tool.artifactbundle");
        let first_bin = bundle.join("tool-1.0.0-macosx/bin");
        let second_bin = bundle.join("tool-1.0.0-macos/bin");
        file::create_dir_all(&first_bin).unwrap();
        file::create_dir_all(&second_bin).unwrap();
        file::write(first_bin.join("tool"), "").unwrap();
        file::write(second_bin.join("tool"), "").unwrap();
        file::write(
            bundle.join("info.json"),
            r#"{
              "schemaVersion": "1.0",
              "artifacts": {
                "tool": {
                  "version": "1.0.0",
                  "type": "executable",
                  "variants": [
                    {
                      "path": "tool-1.0.0-macosx/bin/tool",
                      "supportedTriples": ["arm64-apple-macosx"]
                    },
                    {
                      "path": "tool-1.0.0-macos/bin/tool",
                      "supportedTriples": ["arm64-apple-macos"]
                    }
                  ]
                }
              }
            }"#,
        )
        .unwrap();

        let binaries = artifactbundle_binaries(
            tmp.path(),
            &[
                "arm64-apple-macosx".to_string(),
                "arm64-apple-macos".to_string(),
            ],
        )
        .unwrap();
        assert_eq!(binaries.len(), 1);
        assert_eq!(binaries[0].path, first_bin.join("tool"));
    }

    #[test]
    fn test_artifactbundle_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        file::write(tmp.path().join("info.json"), "{}").unwrap();

        let direct = tmp.path().join("direct.artifactbundle");
        file::create_dir_all(&direct).unwrap();
        file::write(direct.join("info.json"), "{}").unwrap();

        let wrapped = tmp.path().join("wrapper").join("wrapped.artifactbundle");
        file::create_dir_all(&wrapped).unwrap();
        file::write(wrapped.join("info.json"), "{}").unwrap();

        let deeper = tmp
            .path()
            .join("wrapper")
            .join("too-deep")
            .join("deep.artifactbundle");
        file::create_dir_all(&deeper).unwrap();
        file::write(deeper.join("info.json"), "{}").unwrap();

        let dirs = artifactbundle_dirs(tmp.path()).unwrap();
        assert_eq!(
            dirs,
            vec![tmp.path().to_path_buf(), direct, wrapped],
            "search should be limited to the bundle root, direct children, and one wrapper directory"
        );
    }

    #[test]
    fn test_filter_artifactbundle_binaries() {
        let binaries = vec![
            ArtifactBundleBinary {
                name: "a".to_string(),
                path: PathBuf::from("/tmp/a"),
            },
            ArtifactBundleBinary {
                name: "b".to_string(),
                path: PathBuf::from("/tmp/b"),
            },
        ];
        let opts = opts_with_filter_bins(toml::Value::String("b".to_string()));
        let opts = SpmOptions::new(&opts);
        let filtered = filter_artifactbundle_binaries(&opts, binaries).unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].name, "b");
    }

    #[test]
    fn test_filter_artifactbundle_binaries_keeps_all_without_filter_bins() {
        let binaries = ["b", "a", "b"]
            .into_iter()
            .map(|name| ArtifactBundleBinary {
                name: name.to_string(),
                path: PathBuf::from("/tmp").join(name),
            })
            .collect::<Vec<_>>();
        let opts = ToolVersionOptions::default();
        let opts = SpmOptions::new(&opts);
        let filtered = filter_artifactbundle_binaries(&opts, binaries.clone()).unwrap();
        assert_eq!(filtered, binaries);
    }

    #[test]
    fn test_parse_filter_bins() {
        assert_eq!(filter_bins(&ToolVersionOptions::default()), None);

        assert_eq!(
            filter_bins(&opts_with_filter_bins(toml::Value::String(
                "swiftly".to_string()
            ))),
            Some(vec!["swiftly".to_string()])
        );

        assert_eq!(
            filter_bins(&opts_with_filter_bins(toml::Value::String(
                " foo , bar , ".to_string()
            ))),
            Some(vec!["foo".to_string(), "bar".to_string()])
        );

        assert_eq!(
            filter_bins(&opts_with_filter_bins(toml::Value::Array(vec![
                toml::Value::String("foo".to_string()),
                toml::Value::String(" bar".to_string()),
                toml::Value::String("".to_string()),
            ]))),
            Some(vec!["foo".to_string(), "bar".to_string()])
        );

        assert_eq!(
            filter_bins(&opts_with_filter_bins(toml::Value::String(
                " , ".to_string()
            ))),
            None,
            "whitespace-only entries should yield None"
        );
    }

    #[test]
    fn test_filter_executables_passthrough_when_unset() {
        let executables = vec!["a".to_string(), "b".to_string()];
        let result =
            filter_executables_with_raw(&ToolVersionOptions::default(), executables.clone())
                .unwrap();
        assert_eq!(result, executables);
    }

    #[test]
    fn test_filter_executables_restricts_and_preserves_order() {
        let executables = vec![
            "swiftly".to_string(),
            "test-swiftly".to_string(),
            "helper".to_string(),
        ];
        let opts = opts_with_filter_bins(toml::Value::Array(vec![
            toml::Value::String("helper".to_string()),
            toml::Value::String("swiftly".to_string()),
        ]));
        let result = filter_executables_with_raw(&opts, executables).unwrap();
        assert_eq!(result, vec!["swiftly".to_string(), "helper".to_string()]);
    }

    #[test]
    fn test_filter_executables_errors_on_missing_name() {
        let executables = vec!["swiftly".to_string(), "test-swiftly".to_string()];
        let opts = opts_with_filter_bins(toml::Value::String("does-not-exist".to_string()));
        let err = filter_executables_with_raw(&opts, executables).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("does-not-exist"), "got: {msg}");
        assert!(msg.contains("swiftly"), "got: {msg}");
    }

    /// A per-platform listing option selects its own cache entry, since
    /// listing reads it before the top-level value the shared key covers.
    #[tokio::test]
    async fn per_platform_listing_options_key_the_version_cache() {
        let config = Config::get().await.unwrap();
        let (os, arch) = crate::backend::static_helpers::platform_aliases().remove(0);
        let backend = |opts: Option<ToolVersionOptions>| {
            SPMBackend::from_arg(BackendArg::new_raw(
                "spm".to_string(),
                Some("acme/tool".to_string()),
                "acme/tool".to_string(),
                opts,
                BackendResolution::new(true),
            ))
        };
        let nested = |api_url: &str| {
            let mut platform = toml::Table::new();
            platform.insert("api_url".into(), api_url.into());
            let mut platforms = toml::Table::new();
            platforms.insert(format!("{os}-{arch}"), platform.into());
            opts_with("platforms", platforms.into())
        };
        let context = async |opts| {
            backend(opts)
                .remote_version_cache_context(&config)
                .await
                .unwrap()
        };

        assert_eq!(context(None).await, None);
        let acme = context(Some(nested("https://github.acme.com/api/v3"))).await;
        let other = context(Some(nested("https://github.other.com/api/v3"))).await;
        assert!(acme.is_some());
        assert_ne!(acme, other);
        let flat = context(Some(opts_with(
            &format!("platforms_{os}_{arch}_api_url"),
            "https://github.acme.com/api/v3".into(),
        )))
        .await;
        assert_eq!(flat, acme);
    }
}
