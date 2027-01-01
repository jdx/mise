use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use jdx_err::{Result, WrapErr};
use serde::{Deserialize, Serialize};
use versions::Versioning;

use crate::args::BackendArg;
use crate::backend::Backend;
use crate::backend::options::BackendOptions;
use crate::backend::{VersionInfo, platform_target::PlatformTarget};
use crate::cache::{CacheManager, CacheManagerBuilder};
use crate::cmd::CmdLineRunner;
use crate::config::settings::SettingsExt;
use crate::config::{Config, Settings};
use crate::http::{HTTP, HTTP_FETCH};
use crate::install_context::InstallContext;
use crate::parallel;
use crate::runtime_symlinks::is_runtime_symlink;
use crate::toolset::install_state;
use crate::toolset::{ToolRequest, ToolVersion, ToolVersionOptions, Toolset};
use crate::ui::progress_report::SingleReport;
use crate::{dirs, env, file, plugins};

#[cfg(target_os = "macos")]
mod stage;

#[derive(Debug)]
pub(super) struct DotnetPlugin {
    ba: Arc<BackendArg>,
}

#[derive(Debug, Clone, Copy)]
struct DotnetOptions<'a> {
    values: BackendOptions<'a>,
}

impl<'a> DotnetOptions<'a> {
    fn new(raw: &'a ToolVersionOptions) -> Self {
        Self {
            values: BackendOptions::new(raw),
        }
    }

    fn runtime(&self) -> Option<&'a str> {
        self.values.str("runtime")
    }

    fn runtime_framework_name(&self) -> Option<&'static str> {
        self.runtime().and_then(runtime_framework_name)
    }

    fn lockfile_options(&self) -> BTreeMap<String, String> {
        let mut opts = BTreeMap::new();
        if let Some(runtime) = self.runtime() {
            opts.insert("runtime".to_string(), runtime.to_string());
        }
        opts
    }
}

impl DotnetPlugin {
    pub(super) fn new() -> Self {
        Self {
            ba: plugins::core::new_backend_arg("dotnet").into(),
        }
    }

    fn is_isolated() -> bool {
        Settings::get().dotnet.isolated
    }

    fn execution_root(tv: &ToolVersion) -> PathBuf {
        let install_path = tv.install_path();
        if Self::is_isolated() {
            return install_path;
        }
        let shared_root = dotnet_root();
        if matches!(
            link_origin(&install_path, &shared_root),
            Some(LinkOrigin::User | LinkOrigin::Unrecorded)
        ) {
            return install_path;
        }
        shared_root
    }

    fn link_shared_install(install_dir: &Path, install_path: &Path) -> Result<()> {
        file::create_dir_all(install_dir.join(SHARED_ROOT_MARKER))?;
        // Link install_path to DOTNET_ROOT so mise can track the installation.
        file::remove_all(install_path)?;
        file::make_symlink(install_dir, install_path)?;
        if let Some(marker) = user_link_marker(install_path) {
            file::remove_all(marker)?;
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn track_staged_shared_install(
        staged: stage::StagedRoot,
        install_dir: &Path,
        install_path: &Path,
    ) -> Result<()> {
        // The checked shared state is useful even if a per-mise tracking
        // link cannot be written; a later invocation can adopt it.
        staged.commit();
        Self::link_shared_install(install_dir, install_path).wrap_err_with(|| {
            format!(
                ".NET is ready in {}, but mise could not record the install link at {}",
                file::display_path(install_dir),
                file::display_path(install_path)
            )
        })
    }

    async fn test_dotnet(
        &self,
        ctx: &InstallContext,
        tv: &ToolVersion,
        root: &Path,
        check_runtime: bool,
    ) -> Result<()> {
        let raw_opts = tv.request.options().literal();
        let opts = DotnetOptions::new(&raw_opts);
        let framework = opts.runtime_framework_name();
        let list = if opts.runtime().is_some() {
            // Only shared macOS installs need a launch check for runtime-only
            // packages, before replacing the previous working host.
            if !check_runtime {
                return Ok(());
            }
            "--list-runtimes"
        } else {
            "--list-sdks"
        };
        ctx.pr.set_message(format!("dotnet {list}"));
        // Run the candidate host by absolute path, not an unrelated SDK already
        // on PATH or the old shared root while installing into staging.
        let versions = CmdLineRunner::new(root.join(DOTNET_BIN))
            .with_pr(ctx.pr.as_ref())
            .arg(list)
            .env_values(tv.install_env())
            .envs(self.exec_env(&ctx.config, &ctx.ts, tv).await?)
            .env("DOTNET_ROOT", root)
            .prepend_path(vec![root.to_path_buf()])?
            .read()
            .await?
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>();

        if let Some(framework) = framework {
            if versions.iter().any(|line| {
                let mut fields = line.split_whitespace();
                fields.next() == Some(framework) && fields.next() == Some(tv.version.as_str())
            }) {
                return Ok(());
            }
            jdx_err::bail!(
                "dotnet runtime {framework} {} was not found in `dotnet {list}` output:\n{}",
                tv.version,
                sdk_list_display(&versions)
            );
        }

        if sdk_list_contains_version(&versions, &tv.version) {
            Ok(())
        } else {
            jdx_err::bail!(
                "dotnet SDK {} was not found in `dotnet --list-sdks` output:\n{}",
                tv.version,
                sdk_list_display(&versions)
            )
        }
    }
}

#[async_trait]
impl Backend for DotnetPlugin {
    fn ba(&self) -> &Arc<BackendArg> {
        &self.ba
    }

    fn option_spec(&self) -> Option<crate::backend::OptionSpec> {
        Some(crate::backend::OptionSpec::warn_only(&[
            "tool_core_dotnet_options",
        ]))
    }

    fn supports_lockfile_url(&self) -> bool {
        false
    }

    fn resolve_lockfile_options(
        &self,
        request: &ToolRequest,
        _target: &PlatformTarget,
    ) -> Result<BTreeMap<String, String>> {
        let raw_opts = request.options().literal();
        Ok(DotnetOptions::new(&raw_opts).lockfile_options())
    }

    async fn remote_version_cache_context(&self, _config: &Arc<Config>) -> Result<Option<String>> {
        // A mirror can carry a subset of releases. Skip the public versions host.
        Ok(mirror_url()?.map(|url| crate::hash::hash_to_str(&url)))
    }

    async fn _list_remote_versions(&self, _config: &Arc<Config>) -> Result<Vec<VersionInfo>> {
        let mirror = mirror_url()?;
        let index = release_index(mirror.as_deref()).await?;

        // Fetch all channel release data in parallel
        let urls: Vec<String> = index
            .releases_index
            .iter()
            .filter_map(|ch| ch.metadata_url(mirror.as_deref()))
            .collect();

        let channels: Vec<ChannelReleases> =
            parallel::parallel(urls, |url| async move { HTTP_FETCH.json(&url).await }).await?;

        Ok(sdk_versions(&channels))
    }

    async fn resolve_dynamic_alias(&self, version: &str) -> Result<Option<String>> {
        let release_type = match version {
            "lts" => "lts",
            "sts" => "sts",
            _ => return Ok(None),
        };
        let mirror = mirror_url()?;
        let mut builder =
            CacheManagerBuilder::new(dirs::CACHE.join("dotnet").join("channels.msgpack.z"));
        if let Some(url) = &mirror {
            builder = builder.with_cache_key(url.clone());
        }
        let cache: CacheManager<Vec<Channel>> = builder
            .with_fresh_duration(Settings::get().fetch_remote_versions_cache())
            .build();
        // Offline, an expired cache still answers: the channel list changes a few times
        // a year, and refusing here would break `latest --installed dotnet@lts`. Without a
        // cache there is nothing to answer from, and the fetch is not tried.
        let stale;
        let channels = if Settings::get().offline() {
            stale = cache.get_cached().map_err(|_| {
                jdx_err::err!("offline mode is enabled and no .NET channel list is cached")
            })?;
            &stale
        } else {
            cache
                .get_or_try_init_async(async || {
                    let index = release_index(mirror.as_deref()).await?;
                    Ok(index
                        .releases_index
                        .into_iter()
                        .filter_map(|ch| {
                            Some(Channel {
                                version: ch.channel_version?,
                                release_type: ch.release_type?,
                                support_phase: ch.support_phase?,
                            })
                        })
                        .collect())
                })
                .await?
        };
        select_channel(channels, release_type)
            .map(|channel| Some(channel.version.clone()))
            .ok_or_else(|| jdx_err::err!("no supported .NET {release_type} channel found"))
    }

    async fn _parse_idiomatic_file(&self, path: &Path) -> Result<Vec<String>> {
        let content = file::read_to_string(path)?;
        // the .NET host accepts comments in global.json, but not trailing commas
        let global_json: GlobalJson =
            mise_util::structured_merge::from_json_with_comments_str(&content)?;
        let sdk = global_json
            .sdk
            .ok_or_else(|| jdx_err::err!("no sdk.version found in {}", path.display()))?;
        if sdk.version.is_empty() {
            return Ok(vec![]);
        }
        Ok(vec![sdk.version])
    }

    fn is_version_installed(
        &self,
        _config: &Arc<Config>,
        tv: &ToolVersion,
        check_symlink: bool,
    ) -> bool {
        if matches!(tv.request, ToolRequest::System { .. }) {
            return true;
        }
        let install_path = tv.install_path();
        if (check_symlink && is_runtime_symlink(&install_path))
            || (install_state::is_incomplete(tv.ba(), &tv.state_key())
                && !crate::backend::is_active_postinstall_install(tv, &install_path))
        {
            return false;
        }
        // An explicit path is user-managed and carries no concrete SDK version.
        if matches!(tv.request, ToolRequest::Path { .. }) {
            return install_path.exists();
        }
        if !install_path.join(DOTNET_BIN).is_file() {
            return false;
        }

        let shared_root = dotnet_root();
        let matches_mode = match link_origin(&install_path, &shared_root) {
            None => Self::is_isolated(),
            Some(LinkOrigin::Managed) => {
                !Self::is_isolated() && file::same_file(&install_path, &shared_root)
            }
            Some(LinkOrigin::User) => return true,
            Some(LinkOrigin::Unrecorded) => true,
        };
        if !matches_mode {
            return false;
        }

        let raw_opts = tv.request.options().literal();
        let opts = DotnetOptions::new(&raw_opts);
        let runtime_exists = |framework| {
            install_path
                .join("shared")
                .join(framework)
                .join(&tv.version)
                .is_dir()
        };
        if opts.runtime().is_some() {
            return opts.runtime_framework_name().is_some_and(runtime_exists);
        }
        install_path.join("sdk").join(&tv.version).is_dir()
            // Directory listings reconstruct requests without the original runtime option.
            || (tv.request.source().is_unknown()
                && RUNTIME_FRAMEWORKS.iter().any(|(_, framework)| runtime_exists(framework)))
    }

    async fn is_install_satisfied(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
        check_symlink: bool,
    ) -> Result<bool> {
        Ok(!has_unrecorded_link(tv) && self.is_version_installed(config, tv, check_symlink))
    }

    async fn prepare_install_version(
        &self,
        ctx: &InstallContext,
        tv: ToolVersion,
    ) -> Result<ToolVersion> {
        if !ctx.force && has_unrecorded_link(&tv) {
            jdx_err::bail!(
                "{tv} points to an unrecorded .NET root. Run `mise link {tv}` with its current target to keep the link, or `mise install --force {tv}` to reinstall in the active mode."
            );
        }
        Ok(tv)
    }

    fn record_user_link(&self, link: &Path) -> Result<()> {
        if let Some(marker) = user_link_marker(link) {
            file::create_dir_all(marker)?;
        }
        Ok(())
    }

    async fn install_version_(&self, ctx: &InstallContext, tv: ToolVersion) -> Result<ToolVersion> {
        let mirror = mirror_url()?;
        let isolated = Self::is_isolated();
        let install_dir = if isolated {
            let install_dir = tv.install_path();
            file::create_dir_all(&install_dir)?;
            install_dir
        } else {
            let (shared_root, source) = dotnet_root_with_source();
            file::create_dir_all(&shared_root)
                .wrap_err_with(|| format!("cannot create the shared .NET root set by {source}"))?;
            shared_root
        };

        // Read and validate runtime options
        let raw_opts = tv.request.options().literal();
        let opts = DotnetOptions::new(&raw_opts);
        let runtime = opts.runtime().map(str::to_string);
        if let Some(ref rt) = runtime
            && opts.runtime_framework_name().is_none()
        {
            return Err(jdx_err::err!(
                "Invalid runtime option '{}'. Valid options: dotnet, aspnetcore, windowsdesktop",
                rt
            ));
        }

        #[cfg(target_os = "macos")]
        let _shared_lock = if isolated {
            None
        } else {
            Some(stage::lock(&install_dir, ctx.pr.as_ref()).await?)
        };
        #[cfg(target_os = "macos")]
        if !isolated {
            let version_dir = opts.runtime_framework_name().map_or_else(
                || install_dir.join("sdk"),
                |framework| install_dir.join("shared").join(framework),
            );
            // Another mise data directory may already have populated the
            // configured shared root. Reuse it without downloading again.
            let version_dir = version_dir.join(&tv.version);
            stage::check_version(&version_dir, opts.runtime_framework_name())?;
            if !ctx.force
                && version_dir.is_dir()
                && self.test_dotnet(ctx, &tv, &install_dir, true).await.is_ok()
            {
                Self::link_shared_install(&install_dir, &tv.install_path())?;
                return Ok(tv);
            }
            stage::check_layout(&install_dir, &version_dir, runtime.is_some())?;
        }
        #[cfg(target_os = "macos")]
        let mut staged = (!isolated)
            .then(|| stage::StagedRoot::new(&install_dir))
            .transpose()?;
        #[cfg(target_os = "macos")]
        let script_install_dir = staged
            .as_ref()
            .map_or(install_dir.as_path(), stage::StagedRoot::path);
        #[cfg(not(target_os = "macos"))]
        let script_install_dir = install_dir.as_path();

        // Refresh the upstream script. Each install needs its own copy: installs
        // run in parallel, and a shared path could be replaced by one between
        // another's `chmod` and `exec`. Shared macOS installs keep it beside
        // their staged payload, on the .NET root's filesystem.
        let script_dir;
        #[cfg(target_os = "macos")]
        let script_path = match &staged {
            Some(staged) => staged.path().with_file_name(INSTALL_SCRIPT_NAME),
            None => {
                script_dir = install_script_dir()?;
                script_dir.path().join(INSTALL_SCRIPT_NAME)
            }
        };
        #[cfg(not(target_os = "macos"))]
        let script_path = {
            script_dir = install_script_dir()?;
            script_dir.path().join(INSTALL_SCRIPT_NAME)
        };
        ctx.pr
            .set_message("Downloading dotnet-install script".into());
        HTTP.download_file(install_script_url(), &script_path, Some(ctx.pr.as_ref()))
            .await?;
        #[cfg(unix)]
        file::make_executable(&script_path)?;

        // Run install script
        let install_type = if runtime.is_some() { "Runtime" } else { "SDK" };
        ctx.pr
            .set_message(format!("Installing .NET {} {}", install_type, tv.version));
        install_cmd(
            &script_path,
            script_install_dir,
            &tv.version,
            runtime.as_deref(),
            mirror.as_deref(),
        )
        .with_pr(ctx.pr.as_ref())
        .env_values(tv.install_env())
        .envs(self.exec_env(&ctx.config, &ctx.ts, &tv).await?)
        .env("DOTNET_ROOT", script_install_dir)
        .execute()?;

        #[cfg(target_os = "macos")]
        if let Some(staged) = staged.as_mut() {
            self.test_dotnet(ctx, &tv, staged.path(), true).await?;
            staged.publish(&install_dir)?;
        }

        let check_runtime = cfg!(target_os = "macos") && !isolated;
        self.test_dotnet(ctx, &tv, &install_dir, check_runtime)
            .await?;
        #[cfg(target_os = "macos")]
        if let Some(staged) = staged {
            Self::track_staged_shared_install(staged, &install_dir, &tv.install_path())?;
        }
        #[cfg(not(target_os = "macos"))]
        if !isolated {
            Self::link_shared_install(&install_dir, &tv.install_path())?;
        }

        Ok(tv)
    }

    async fn can_restore_install(&self, _config: &Arc<Config>, _tv: &ToolVersion) -> bool {
        // Uninstalling removes the SDK from the root that every version shares.
        Self::is_isolated()
    }

    async fn uninstall_version_impl(
        &self,
        _config: &Arc<Config>,
        pr: &dyn SingleReport,
        tv: &ToolVersion,
    ) -> Result<()> {
        let shared_root = dotnet_root();
        let install_path = tv.install_path();
        #[cfg(not(target_os = "macos"))]
        let _ = pr;
        if !Self::is_isolated()
            && link_origin(&install_path, &shared_root) == Some(LinkOrigin::Managed)
            && file::same_file(&install_path, &shared_root)
        {
            #[cfg(target_os = "macos")]
            let _shared_lock = stage::lock(&shared_root, pr).await?;
            let raw_opts = tv.request.options().literal();
            let opts = DotnetOptions::new(&raw_opts);
            if opts.runtime().is_some() {
                // Runtime: remove the shared runtime directory for this version
                let Some(framework) = opts.runtime_framework_name() else {
                    return Ok(());
                };
                let runtime_dir = shared_root.join("shared").join(framework).join(&tv.version);
                if runtime_dir.exists() {
                    file::remove_all(&runtime_dir)?;
                }
            } else {
                // SDK: only remove this SDK version from the shared root
                let sdk_dir = shared_root.join("sdk").join(&tv.version);
                if sdk_dir.exists() {
                    file::remove_all(&sdk_dir)?;
                }
            }
        }
        Ok(())
    }

    async fn list_bin_paths(
        &self,
        _config: &Arc<Config>,
        tv: &ToolVersion,
    ) -> Result<Vec<PathBuf>> {
        Ok(vec![Self::execution_root(tv)])
    }

    async fn exec_env(
        &self,
        _config: &Arc<Config>,
        _ts: &Toolset,
        tv: &ToolVersion,
    ) -> Result<BTreeMap<String, String>> {
        let root = Self::execution_root(tv);
        let mut env = BTreeMap::from([
            (
                "DOTNET_ROOT".to_string(),
                root.to_string_lossy().to_string(),
            ),
            ("DOTNET_MULTILEVEL_LOOKUP".to_string(), "0".to_string()),
        ]);
        if let Some(optout) = Settings::get().dotnet.cli_telemetry_optout {
            env.insert(
                "DOTNET_CLI_TELEMETRY_OPTOUT".to_string(),
                if optout { "1" } else { "0" }.to_string(),
            );
        }
        Ok(env)
    }
}

const RUNTIME_FRAMEWORKS: &[(&str, &str)] = &[
    ("dotnet", "Microsoft.NETCore.App"),
    ("aspnetcore", "Microsoft.AspNetCore.App"),
    ("windowsdesktop", "Microsoft.WindowsDesktop.App"),
];

fn runtime_framework_name(runtime: &str) -> Option<&'static str> {
    RUNTIME_FRAMEWORKS
        .iter()
        .find_map(|&(name, framework)| (name == runtime).then_some(framework))
}

fn sdk_list_contains_version(lines: &[String], version: &str) -> bool {
    lines
        .iter()
        .any(|line| line.split_whitespace().next() == Some(version))
}

fn sdk_list_display(lines: &[String]) -> String {
    if lines.is_empty() {
        "(no SDKs listed)".to_string()
    } else {
        lines.join("\n")
    }
}

const SHARED_ROOT_MARKER: &str = ".mise-dotnet-shared";

#[derive(PartialEq, Eq)]
enum LinkOrigin {
    Managed,
    User,
    Unrecorded,
}

fn link_origin(install_path: &Path, shared_root: &Path) -> Option<LinkOrigin> {
    if !file::is_symlink_or_junction(install_path) {
        return None;
    }
    if user_link_marker(install_path).is_some_and(|marker| marker.is_dir()) {
        return Some(LinkOrigin::User);
    }
    // Older installs have no marker. Recognize the configured and default roots.
    if install_path.join(SHARED_ROOT_MARKER).is_dir()
        || file::same_file(install_path, shared_root)
        || file::same_file(install_path, &default_dotnet_root())
    {
        return Some(LinkOrigin::Managed);
    }
    Some(LinkOrigin::Unrecorded)
}

fn user_link_marker(link: &Path) -> Option<PathBuf> {
    let target = file::resolve_symlink(link).ok().flatten()?;
    let key = crate::hash::hash_to_str(&(link, target));
    Some(dirs::STATE.join("dotnet-user-links").join(key))
}

fn has_unrecorded_link(tv: &ToolVersion) -> bool {
    !matches!(
        tv.request,
        ToolRequest::System { .. } | ToolRequest::Path { .. }
    ) && link_origin(&tv.install_path(), &dotnet_root()) == Some(LinkOrigin::Unrecorded)
}

fn default_dotnet_root() -> PathBuf {
    dirs::DATA.join("dotnet-root")
}

fn dotnet_root() -> PathBuf {
    dotnet_root_with_source().0
}

/// The shared root, and what chose it, for error messages.
fn dotnet_root_with_source() -> (PathBuf, &'static str) {
    if let Some(root) = Settings::get().dotnet.dotnet_root.clone() {
        (root, "the dotnet.dotnet_root setting or MISE_DOTNET_ROOT")
    } else if let Some(root) = env::var_path("DOTNET_ROOT") {
        (root, "the DOTNET_ROOT environment variable")
    } else {
        (default_dotnet_root(), "mise's default")
    }
}

/// A private directory for one install's copy of the script, removed on drop.
fn install_script_dir() -> Result<tempfile::TempDir> {
    let cache = dirs::CACHE.join("dotnet");
    file::create_dir_all(&cache)?;
    Ok(tempfile::Builder::new()
        .prefix("install-script-")
        .tempdir_in(cache)?)
}

#[cfg(unix)]
const DOTNET_BIN: &str = "dotnet";

#[cfg(windows)]
const DOTNET_BIN: &str = "dotnet.exe";

#[cfg(unix)]
const INSTALL_SCRIPT_NAME: &str = "dotnet-install.sh";

#[cfg(windows)]
const INSTALL_SCRIPT_NAME: &str = "dotnet-install.ps1";

#[cfg(unix)]
fn install_script_url() -> &'static str {
    "https://dot.net/v1/dotnet-install.sh"
}

#[cfg(windows)]
fn install_script_url() -> &'static str {
    "https://dot.net/v1/dotnet-install.ps1"
}

#[cfg(unix)]
fn install_cmd<'a>(
    script_path: &Path,
    install_dir: &Path,
    version: &str,
    runtime: Option<&str>,
    mirror: Option<&str>,
) -> CmdLineRunner<'a> {
    let mut cmd = CmdLineRunner::new(script_path)
        .arg("--install-dir")
        .arg(install_dir)
        .arg("--version")
        .arg(version)
        .arg("--no-path");
    if let Some(rt) = runtime {
        cmd = cmd.arg("--runtime").arg(rt);
    }
    if let Some(url) = mirror {
        cmd = cmd
            .arg("--azure-feed")
            .arg(url)
            .arg("--uncached-feed")
            .arg(url);
    }
    cmd
}

#[cfg(windows)]
fn install_cmd<'a>(
    script_path: &Path,
    install_dir: &Path,
    version: &str,
    runtime: Option<&str>,
    mirror: Option<&str>,
) -> CmdLineRunner<'a> {
    let mut cmd = CmdLineRunner::new("powershell")
        .arg("-ExecutionPolicy")
        .arg("Bypass")
        .arg("-File")
        .arg(script_path)
        .arg("-InstallDir")
        .arg(install_dir)
        .arg("-Version")
        .arg(version)
        .arg("-NoPath");
    if let Some(rt) = runtime {
        cmd = cmd.arg("-Runtime").arg(rt);
    }
    if let Some(url) = mirror {
        cmd = cmd.arg("-AzureFeed").arg(url).arg("-UncachedFeed").arg(url);
    }
    cmd
}

// --- Microsoft releases API types ---

fn mirror_url() -> Result<Option<String>> {
    let Some(value) = &Settings::get().dotnet.mirror_url else {
        return Ok(None);
    };
    // Both installers treat an empty feed as permission to use public feeds.
    let url = url::Url::parse(value).ok().filter(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.username().is_empty() && url.password().is_none()
            && url.query().is_none() && url.fragment().is_none()
    }).ok_or_else(|| jdx_err::err!("dotnet.mirror_url must be an HTTP(S) base URL without credentials, query or fragment"))?;
    Ok(Some(url.as_str().trim_end_matches('/').to_owned()))
}

async fn release_index(mirror: Option<&str>) -> Result<ReleasesIndex> {
    let base = mirror.unwrap_or("https://builds.dotnet.microsoft.com/dotnet");
    HTTP_FETCH
        .json(&format!("{base}/release-metadata/releases-index.json"))
        .await
}

impl ChannelEntry {
    fn metadata_url(&self, mirror: Option<&str>) -> Option<String> {
        // An unmodified Microsoft index points back to public hosts.
        if let Some(base) = mirror {
            let channel = self.channel_version.as_deref()?;
            let (major, minor) = channel.split_once('.')?;
            major.parse::<u32>().ok()?;
            minor.parse::<u32>().ok()?;
            Some(format!("{base}/release-metadata/{channel}/releases.json"))
        } else {
            self.releases_json.clone().filter(|url| !url.is_empty())
        }
    }
}

/// A .NET release channel such as `10.0`, as the releases index describes it.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Channel {
    version: String,
    release_type: String,
    support_phase: String,
}

/// The newest channel of a release type that Microsoft supports for production.
///
/// `preview` and `go-live` channels are not stable yet, and `eol` ones are out of
/// support, so `lts` and `sts` skip them, matching `dotnet-install --channel`.
/// Channel versions are always `major.minor`, so they are compared numerically.
fn select_channel<'a>(channels: &'a [Channel], release_type: &str) -> Option<&'a Channel> {
    let key = |ch: &Channel| -> Option<(u32, u32)> {
        let (major, minor) = ch.version.split_once('.')?;
        Some((major.parse().ok()?, minor.parse().ok()?))
    };
    channels
        .iter()
        .filter(|ch| ch.release_type.eq_ignore_ascii_case(release_type))
        .filter(|ch| matches!(ch.support_phase.as_str(), "active" | "maintenance"))
        .filter_map(|ch| Some((key(ch)?, ch)))
        .max_by_key(|(key, _)| *key)
        .map(|(_, ch)| ch)
}

#[derive(Deserialize)]
struct ReleasesIndex {
    #[serde(rename = "releases-index")]
    releases_index: Vec<ChannelEntry>,
}

#[derive(Deserialize)]
struct ChannelEntry {
    #[serde(rename = "releases.json")]
    releases_json: Option<String>,
    #[serde(rename = "channel-version")]
    channel_version: Option<String>,
    #[serde(rename = "release-type")]
    release_type: Option<String>,
    #[serde(rename = "support-phase")]
    support_phase: Option<String>,
}

#[derive(Deserialize)]
struct ChannelReleases {
    releases: Vec<Release>,
}

#[derive(Deserialize)]
struct Release {
    #[serde(rename = "release-date")]
    release_date: Option<String>,
    sdk: Option<Sdk>,
    sdks: Option<Vec<Sdk>>,
}

#[derive(Deserialize)]
struct Sdk {
    version: Option<String>,
}

/// Every SDK version the channels list, oldest first, dated with the release
/// that first shipped it. Runtime-only releases repeat the SDKs of earlier
/// ones, so a version keeps the earliest `release-date` it appears under.
fn sdk_versions(channels: &[ChannelReleases]) -> Vec<VersionInfo> {
    let mut versions: std::collections::BTreeMap<SortedVersion, Option<String>> =
        Default::default();
    for release in channels.iter().flat_map(|c| &c.releases) {
        let date = release.release_date.as_ref().filter(|d| !d.is_empty());
        let sdks = release.sdk.iter().chain(release.sdks.iter().flatten());
        for version in sdks.filter_map(|sdk| sdk.version.clone()) {
            let entry = versions.entry(SortedVersion(version)).or_default();
            // ISO dates order lexically, so this is not a version comparison.
            if let Some(date) = date
                && entry.as_ref().is_none_or(|known| date < known)
            {
                *entry = Some(date.clone());
            }
        }
    }
    versions
        .into_iter()
        .map(|(v, created_at)| VersionInfo {
            version: v.0,
            created_at,
            ..Default::default()
        })
        .collect()
}

// --- global.json ---

#[derive(Deserialize)]
struct GlobalJson {
    sdk: Option<GlobalJsonSdk>,
}

#[derive(Deserialize)]
struct GlobalJsonSdk {
    version: String,
}

// --- semver-sorted wrapper for BTreeSet dedup + ordering ---

#[derive(Eq, PartialEq)]
struct SortedVersion(String);

impl Ord for SortedVersion {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let a = Versioning::new(&self.0);
        let b = Versioning::new(&other.0);
        a.cmp(&b).then_with(|| self.0.cmp(&other.0))
    }
}

impl PartialOrd for SortedVersion {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::duration::parse_into_timestamp;
    use crate::toolset::ToolSource;

    #[cfg(windows)]
    #[test]
    fn powershell_installer_receives_both_mirror_feeds() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join(INSTALL_SCRIPT_NAME);
        let root = dir.path().join("install root");
        std::fs::write(
            &script,
            r#"
param([string]$InstallDir, [string]$Version, [switch]$NoPath,
      [string]$Runtime, [string]$AzureFeed, [string]$UncachedFeed)
$ErrorActionPreference = 'Stop'
if ($args.Count -or !$NoPath -or $Runtime -ne 'dotnet') { throw 'unexpected arguments' }
if ($AzureFeed -ne 'https://mirror.example/dotnet' -or $UncachedFeed -ne $AzureFeed) {
    throw 'wrong mirror feeds'
}
New-Item -ItemType Directory -Force "$InstallDir/shared/Microsoft.NETCore.App/$Version" | Out-Null
"#,
        )
        .unwrap();
        install_cmd(
            &script,
            &root,
            "9.0.1",
            Some("dotnet"),
            Some("https://mirror.example/dotnet"),
        )
        .execute()
        .unwrap();
        assert!(root.join("shared/Microsoft.NETCore.App/9.0.1").is_dir());
    }

    fn opts_with_runtime(runtime: &str) -> ToolVersionOptions {
        let mut opts = ToolVersionOptions::default();
        opts.opts.insert(
            "runtime".to_string(),
            toml::Value::String(runtime.to_string()),
        );
        opts
    }

    #[test]
    fn dotnet_options_reads_runtime() {
        let opts = opts_with_runtime("aspnetcore");
        let parsed = DotnetOptions::new(&opts);

        assert_eq!(parsed.runtime(), Some("aspnetcore"));
        assert_eq!(
            parsed.runtime_framework_name(),
            Some("Microsoft.AspNetCore.App")
        );
    }

    #[test]
    fn dotnet_lockfile_options_include_runtime() {
        let opts = opts_with_runtime("dotnet");
        assert_eq!(
            DotnetOptions::new(&opts).lockfile_options(),
            BTreeMap::from([("runtime".to_string(), "dotnet".to_string())])
        );
        assert!(
            DotnetOptions::new(&ToolVersionOptions::default())
                .lockfile_options()
                .is_empty()
        );
    }

    #[test]
    fn resolve_lockfile_options_include_runtime() {
        let backend = DotnetPlugin::new();
        let request = ToolRequest::new_with_options(
            backend.ba().clone(),
            "8.0.14",
            opts_with_runtime("aspnetcore"),
            ToolSource::Unknown,
        )
        .unwrap();

        assert_eq!(
            backend
                .resolve_lockfile_options(&request, &PlatformTarget::from_current())
                .unwrap(),
            BTreeMap::from([("runtime".to_string(), "aspnetcore".to_string())])
        );

        let request_no_runtime = ToolRequest::new_with_options(
            backend.ba().clone(),
            "8.0.14",
            ToolVersionOptions::default(),
            ToolSource::Unknown,
        )
        .unwrap();
        assert!(
            backend
                .resolve_lockfile_options(&request_no_runtime, &PlatformTarget::from_current())
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn parses_global_json_with_comments() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("global.json");
        std::fs::write(
            &path,
            "{\n  // pin the SDK\n  \"sdk\": { \"version\": \"8.0.100\", /* roll forward */ \"rollForward\": \"latestFeature\" }\n}\n",
        )
        .unwrap();
        let backend = DotnetPlugin::new();
        assert_eq!(
            backend._parse_idiomatic_file(&path).await.unwrap(),
            vec!["8.0.100".to_string()]
        );
    }

    #[tokio::test]
    async fn rejects_global_json_with_trailing_comma() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("global.json");
        std::fs::write(&path, "{\"sdk\": {\"version\": \"8.0.100\",}}").unwrap();
        assert!(
            DotnetPlugin::new()
                ._parse_idiomatic_file(&path)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn rejects_global_json_with_duplicate_or_odd_whitespace() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("global.json");
        for contents in [
            r#"{"sdk": {"version": "8.0.100", "version": "9.0.100"}}"#,
            "{\"sdk\":\u{a0}{\"version\": \"8.0.100\"}}",
        ] {
            std::fs::write(&path, contents).unwrap();
            assert!(
                DotnetPlugin::new()
                    ._parse_idiomatic_file(&path)
                    .await
                    .is_err()
            );
        }
        // whitespace inside a string or comment is not a token separator
        std::fs::write(&path, "{\"sdk\": {\"version\": \"8.0.100\"}} // a\u{a0}b").unwrap();
        assert_eq!(
            DotnetPlugin::new()
                ._parse_idiomatic_file(&path)
                .await
                .unwrap(),
            vec!["8.0.100".to_string()]
        );
    }

    fn channel_releases(json: &str) -> ChannelReleases {
        serde_json::from_str(json).unwrap()
    }

    const CHANNEL_JSON: &str = r#"{"releases": [
        {"release-date": "2024-02-13", "sdk": {"version": "8.0.200"},
         "sdks": [{"version": "8.0.200"}, {"version": "8.0.101"}]},
        {"release-date": "2024-01-09", "sdk": {"version": "8.0.101"}},
        {"release-date": "2024-03-12", "sdk": {"version": "8.0.201"}},
        {"release-date": "", "sdk": {"version": "8.0.300-preview.1"}}
    ]}"#;

    #[test]
    fn sdk_versions_carry_the_earliest_release_date() {
        let versions = sdk_versions(&[channel_releases(CHANNEL_JSON)]);
        let dated: Vec<_> = versions
            .iter()
            .map(|v| (v.version.as_str(), v.created_at.as_deref()))
            .collect();
        assert_eq!(
            dated,
            [
                ("8.0.101", Some("2024-01-09")),
                ("8.0.200", Some("2024-02-13")),
                ("8.0.201", Some("2024-03-12")),
                ("8.0.300-preview.1", None),
            ]
        );
    }

    #[test]
    fn sdk_versions_released_after_the_cutoff_are_hidden() {
        let versions = sdk_versions(&[channel_releases(CHANNEL_JSON)]);
        let cutoff = parse_into_timestamp("2024-02-20T00:00:00Z").unwrap();
        let kept: Vec<_> = VersionInfo::filter_by_date(versions, cutoff)
            .into_iter()
            .map(|v| v.version)
            .collect();
        assert_eq!(kept, ["8.0.101", "8.0.200", "8.0.300-preview.1"]);
    }

    fn channel(version: &str, release_type: &str, support_phase: &str) -> Channel {
        Channel {
            version: version.to_string(),
            release_type: release_type.to_string(),
            support_phase: support_phase.to_string(),
        }
    }

    fn channels() -> Vec<Channel> {
        vec![
            channel("11.0", "sts", "go-live"),
            channel("10.0", "lts", "active"),
            channel("9.0", "sts", "maintenance"),
            channel("8.0", "lts", "maintenance"),
            channel("7.0", "sts", "eol"),
            channel("6.0", "lts", "eol"),
        ]
    }

    #[test]
    fn select_channel_picks_newest_supported_lts() {
        let channels = channels();
        assert_eq!(select_channel(&channels, "lts").unwrap().version, "10.0");
    }

    #[test]
    fn select_channel_skips_go_live_and_eol_sts() {
        let channels = channels();
        assert_eq!(select_channel(&channels, "sts").unwrap().version, "9.0");
    }

    #[test]
    fn select_channel_compares_versions_numerically() {
        let channels = vec![
            channel("9.0", "lts", "active"),
            channel("10.0", "lts", "active"),
        ];
        assert_eq!(select_channel(&channels, "lts").unwrap().version, "10.0");
    }

    #[test]
    fn select_channel_is_none_without_a_supported_match() {
        let channels = vec![
            channel("7.0", "sts", "eol"),
            channel("11.0", "sts", "preview"),
        ];
        assert!(select_channel(&channels, "sts").is_none());
    }

    #[test]
    fn sdk_list_contains_exact_installed_version() {
        let lines = vec![
            "8.0.128 [/Users/test/.local/share/mise/dotnet-root/sdk]".to_string(),
            "10.0.301 [/opt/homebrew/Cellar/dotnet/10.0.301/libexec/sdk]".to_string(),
        ];

        assert!(sdk_list_contains_version(&lines, "8.0.128"));
    }

    #[test]
    fn sdk_list_does_not_match_prefix_or_path_only() {
        let lines = vec![
            "8.0.1280 [/Users/test/.local/share/mise/dotnet-root/sdk]".to_string(),
            "10.0.301 [/tmp/8.0.128/sdk]".to_string(),
        ];

        assert!(!sdk_list_contains_version(&lines, "8.0.128"));
    }

    #[test]
    fn sdk_list_display_explains_empty_output() {
        assert_eq!(sdk_list_display(&[]), "(no SDKs listed)");
    }

    #[test]
    fn sdk_list_display_joins_lines() {
        let lines = vec![
            "8.0.128 [/path]".to_string(),
            "10.0.301 [/path2]".to_string(),
        ];

        assert_eq!(
            sdk_list_display(&lines),
            "8.0.128 [/path]\n10.0.301 [/path2]"
        );
    }
}
