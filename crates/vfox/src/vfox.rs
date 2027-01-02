use indexmap::IndexMap;
use itertools::Itertools;
use reqwest::Url;
use reqwest::header::HeaderMap;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, mpsc};
use std::time::Duration;
use tempfile::TempDir;
use xx::file;

use crate::error::Result;
use crate::hook_dependencies::HookDependencyRecorder;
use crate::hooks::available::AvailableVersion;
use crate::hooks::backend_exec_env::BackendExecEnvContext;
use crate::hooks::backend_install::BackendInstallContext;
use crate::hooks::backend_list_tools::BackendListToolsContext;
use crate::hooks::backend_list_versions::{
    BackendListVersionsContext, BackendListVersionsResponse, BackendVersion,
};
use crate::hooks::backend_search_tools::BackendSearchToolsContext;
use crate::hooks::backend_tools::BackendTool;
use crate::hooks::backend_uninstall::BackendUninstallContext;
use crate::hooks::bootstrap_settings::{
    SettingsReadContext, SettingsReadResponse, SettingsWriteContext, SettingsWriteResponse,
};
use crate::hooks::env_keys::{EnvKey, EnvKeysContext};
use crate::hooks::mise_env::{MiseEnvContext, MiseEnvResult};
use crate::hooks::mise_install_satisfied::{
    MiseInstallSatisfiedContext, MiseInstallSatisfiedResult,
};
use crate::hooks::mise_path::MisePathContext;
use crate::hooks::package::{
    PackageActionContext, PackageActionResponse, PackageInstalledContext, PackageInstalledResponse,
    PackageOutdatedContext, PackageOutdatedResponse, PackageUninstallContext,
};
use crate::hooks::parse_legacy_file::ParseLegacyFileResponse;
use crate::hooks::post_install::PostInstallContext;
use crate::hooks::pre_install::{PreInstall, PreInstallAttestation, VerifiedAttestation};
use crate::hooks::pre_uninstall::PreUninstallContext;
use crate::hooks::service::{ServiceActionContext, ServiceStatusContext, ServiceStatusResponse};
use crate::http::{
    DownloadProgress, HttpHeadersResolver, client, download_to_file, no_redirect_client,
};
use crate::metadata::Metadata;
use crate::plugin::Plugin;
use crate::registry;
use crate::sdk_info::SdkInfo;

/// Install result containing optional checksum used for verification
#[derive(Debug, Default)]
pub struct InstallResult {
    /// The SHA256 checksum if one was provided and verified
    pub sha256: Option<String>,
    /// The type of attestation that was successfully verified (if any)
    pub verified_attestation: Option<VerifiedAttestation>,
    /// Whether a checksum (sha256/sha512) was verified during install
    pub checksum_verified: bool,
}

/// A download URL recorded in the caller's lockfile.
#[derive(Debug, Clone)]
pub struct LockedUrl {
    pub url: String,
    /// Whether the recorded URL (first) names the artifact at the URL a plugin
    /// returned (second). The caller decides, since it may record a URL without
    /// the login the plugin's has.
    pub same_artifact: fn(&str, &str) -> bool,
}

pub struct Vfox {
    pub runtime_version: String,
    pub install_dir: PathBuf,
    pub plugin_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub download_dir: PathBuf,
    /// When true, skip attestation verification during install if the plugin also provides
    /// a sha256/sha512 checksum (so checksum integrity still applies). If the plugin has
    /// no checksums, attestation always runs regardless of this flag.
    /// Set by the caller when the lockfile already has a provenance entry from a prior install.
    pub skip_verification: bool,
    /// A checksum the downloaded artifact must match, as `algo:hex` (`sha256` or
    /// `sha512`). Set by the caller in locked mode from the lockfile, so an artifact
    /// that differs from the locked one fails even when the plugin supplies no checksum.
    pub locked_checksum: Option<String>,
    /// The URL the lockfile records for the artifact `locked_checksum` pins.
    /// When `PreInstall` names another artifact now, as a rolling channel does
    /// once it moves, this one is installed instead. Without a
    /// `locked_checksum` it is not used, since nothing would check the download.
    pub locked_url: Option<LockedUrl>,
    /// Set by the caller in locked mode when the lockfile records no URL for this
    /// platform. A plugin whose PreInstall returns no URL then installs as usual
    /// (the locked version is all there is to pin), but one that returns a URL
    /// fails, since the lockfile does not pin that download.
    pub locked_without_url: bool,
    /// Optional environment to set on plugins before executing backend hooks.
    /// When set, `plugin.set_cmd_env()` is called so Lua `cmd.exec()` uses this env
    /// instead of inheriting the process environment. This allows dependency tools'
    /// bin paths to be on PATH during version resolution and installation.
    pub cmd_env: Option<IndexMap<String, String>>,
    /// When set, hooks run with `cmd_env` record here what their result
    /// depends on: the variables Lua `os.getenv` reads, and what they declare
    /// through `mise.cache` or the `cacheable` and `watch_files` fields of
    /// their result. A caller that caches the result uses it to tell when the
    /// result no longer applies.
    pub hook_dependencies: Option<HookDependencyRecorder>,
    /// Start the commands of every hook, environment hooks such as `EnvKeys`
    /// included, outside mise's working directory; see
    /// [`Plugin::detach_cmds_from_cwd`]. mise sets it when the user has not
    /// trusted that directory, so a hook cannot find the project there.
    pub detach_cmds: bool,
    /// How long the commands of a hook run with `cmd_env` may take together. Lua
    /// `cmd.exec()`, `cmd.stream()` and `os.execute()` stop the one that is running
    /// then, whatever its own `timeout` is, and start none after that. A Lua call
    /// blocks its thread, so a timeout around the hook's future cannot do this.
    pub cmd_time_limit: Option<Duration>,
    /// Shell command used by Lua `cmd.exec()`, `cmd.stream()` and `os.execute()`.
    /// `None` uses `sh -c` on Unix and `cmd /C` on Windows. mise leaves it unset so
    /// a plugin gets the same shell whatever the user's task shell is.
    pub default_inline_shell: Option<Vec<String>>,
    /// Whether the user asked for child stdio to be connected (mise's `raw`
    /// setting). When false, hook children spawned by `cmd.exec`/`os.execute`
    /// get `/dev/null` on stdin so a parallel install cannot race for it.
    pub raw_stdio: bool,
    /// Serializes children that write to the terminal, used by Lua `cmd.stream`
    /// and `os.execute`. Set by mise; when absent those commands run directly,
    /// which is what standalone `vfox-cli` wants.
    pub terminal_lock: Option<TerminalLock>,
    /// Optional GitHub token for Lua http requests to GitHub API endpoints.
    pub github_token: Option<String>,
    /// Optional lazy resolver for the GitHub token. When set, the token is only
    /// resolved if a Lua plugin actually makes an HTTP request to a GitHub API
    /// URL — avoiding e.g. spawning `github.credential_command` for innocuous
    /// commands like `mise hook-env` that never need a token. Takes precedence
    /// over `github_token` when both are set.
    ///
    /// It is given the host of the request (`api.github.com`, or
    /// `api.<tenant>.ghe.com`), so a token that belongs to one GitHub host is
    /// not sent to another.
    pub github_token_resolver: Option<GithubTokenResolver>,
    /// Optional runtime env type (`gnu` or `musl`) exposed to plugin hooks.
    pub runtime_env_type: Option<String>,
    tool_lookup: Option<ToolLookup>,
    url_rewriter: Option<UrlRewriter>,
    http_headers_resolver: Option<HttpHeadersResolver>,
    download_progress: Option<Arc<DownloadProgress>>,
    log_tx: Option<mpsc::Sender<String>>,
    log_handler: Option<Arc<dyn Fn(String) + Send + Sync>>,
}

/// A configured version as seen by a bootstrap hook.
#[derive(serde::Serialize)]
pub struct BootstrapTool {
    pub requested_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install_path: Option<String>,
}

type ToolLookupResult = std::result::Result<Vec<BootstrapTool>, String>;
type ToolLookupFuture = std::pin::Pin<Box<dyn Future<Output = ToolLookupResult> + Send>>;
pub(crate) type ToolLookup = Arc<dyn Fn(String) -> ToolLookupFuture + Send + Sync>;

/// Resolves the GitHub token for a request to the host it is given; see
/// [`Vfox::github_token_resolver`].
pub type GithubTokenResolver = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Runs a child that writes to the terminal, under mise's terminal lock.
///
/// Called with `exclusive = true` by `cmd.stream`, which needs the terminal to
/// itself, and `exclusive = false` by `os.execute`, whose output streams to the
/// terminal and so must not overlap an exclusive child.
///
/// Takes the work to run rather than a command so the implementation can hold its
/// guards across the child's whole lifetime and release them when it returns.
/// Returns the child's exit status. (#13254)
pub type TerminalLock = Arc<
    dyn Fn(
            bool,
            &mut dyn FnMut() -> std::result::Result<i64, String>,
        ) -> std::result::Result<i64, String>
        + Send
        + Sync,
>;

pub(crate) type UrlRewriter = Arc<dyn Fn(&mut Url) + Send + Sync>;

impl std::fmt::Debug for Vfox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vfox")
            .field("runtime_version", &self.runtime_version)
            .field("install_dir", &self.install_dir)
            .field("plugin_dir", &self.plugin_dir)
            .field("cache_dir", &self.cache_dir)
            .field("download_dir", &self.download_dir)
            .field("skip_verification", &self.skip_verification)
            .field("locked_checksum", &self.locked_checksum)
            .field("locked_url", &self.locked_url)
            .field("locked_without_url", &self.locked_without_url)
            .field("cmd_env", &self.cmd_env)
            .field("hook_dependencies", &self.hook_dependencies)
            .field("github_token", &self.github_token.as_deref().map(|_| "***"))
            .field(
                "github_token_resolver",
                &self.github_token_resolver.as_ref().map(|_| "<closure>"),
            )
            .field("runtime_env_type", &self.runtime_env_type)
            .field(
                "url_rewriter",
                &self.url_rewriter.as_ref().map(|_| "<closure>"),
            )
            .field(
                "http_headers_resolver",
                &self.http_headers_resolver.as_ref().map(|_| "<closure>"),
            )
            .field(
                "download_progress",
                &self.download_progress.as_ref().map(|_| "<closure>"),
            )
            .field(
                "log_handler",
                &self.log_handler.as_ref().map(|_| "<closure>"),
            )
            .finish_non_exhaustive()
    }
}

impl Vfox {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn log_subscribe(&mut self) -> mpsc::Receiver<String> {
        let (tx, rx) = mpsc::channel();
        self.log_tx = Some(tx);
        rx
    }

    pub fn set_log_handler<F>(&mut self, handler: F)
    where
        F: Fn(String) + Send + Sync + 'static,
    {
        self.log_handler = Some(Arc::new(handler));
    }

    /// Enable the Lua mise.tools module for bootstrap package and settings hooks.
    pub fn set_tool_lookup<F, Fut>(&mut self, lookup: F)
    where
        F: Fn(String) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ToolLookupResult> + Send + 'static,
    {
        self.tool_lookup = Some(Arc::new(move |name| Box::pin(lookup(name))));
    }

    pub fn set_url_rewriter<F>(&mut self, rewriter: F)
    where
        F: Fn(&mut Url) + Send + Sync + 'static,
    {
        self.url_rewriter = Some(Arc::new(rewriter));
    }

    /// Set the default headers of plugin requests. The resolver gets the URL requested and the
    /// URL the plugin named before the URL rewriter ran, so it can tell a mirror the rewriter
    /// chose from a host the plugin asked for.
    pub fn set_http_headers_resolver<F>(&mut self, resolver: F)
    where
        F: Fn(&Url, &Url) -> HeaderMap + Send + Sync + 'static,
    {
        self.http_headers_resolver = Some(Arc::new(resolver));
    }

    /// Report the progress of the download an install does for a `PreInstall`
    /// `url`: bytes written so far and the total, when the server sent one.
    pub fn set_download_progress<F>(&mut self, handler: F)
    where
        F: Fn(u64, Option<u64>) + Send + Sync + 'static,
    {
        self.download_progress = Some(Arc::new(handler));
    }

    fn rewrite_url(&self, url: &mut Url) {
        if let Some(rewriter) = &self.url_rewriter {
            rewriter(url);
        }
    }

    fn log_emit(&self, msg: String) {
        if let Some(tx) = &self.log_tx {
            let _ = tx.send(msg.clone());
        }
        if let Some(handler) = &self.log_handler {
            handler(msg);
        }
    }

    pub fn list_available_sdks() -> &'static BTreeMap<String, Url> {
        registry::list_sdks()
    }

    pub async fn list_available_versions(&self, sdk: &str) -> Result<Vec<AvailableVersion>> {
        let sdk = self.get_sdk_detached(sdk)?;
        sdk.available_async().await
    }

    pub fn list_installed_versions(&self, sdk: &str) -> Result<Vec<SdkInfo>> {
        let path = self.install_dir.join(sdk);
        if !path.exists() {
            return Ok(Default::default());
        }
        let sdk = self.get_sdk(sdk)?;
        let versions = xx::file::ls(&path)?;
        versions
            .into_iter()
            .filter_map(|p| {
                p.file_name()
                    .and_then(|f| f.to_str())
                    .map(|s| s.to_string())
            })
            .sorted()
            .map(|version| {
                let path = path.join(&version);
                sdk.sdk_info(version, path)
            })
            .collect::<Result<_>>()
    }
    pub fn list_sdks(&self) -> Result<Vec<Plugin>> {
        if !self.plugin_dir.exists() {
            return Ok(Default::default());
        }
        let plugins = xx::file::ls(&self.plugin_dir)?;
        plugins
            .into_iter()
            .filter_map(|p| {
                p.file_name()
                    .and_then(|f| f.to_str())
                    .map(|s| s.to_string())
            })
            .sorted()
            .map(|name| self.get_sdk(&name))
            .collect()
    }

    /// Applies the settings every plugin gets: libc type and its own cache directory
    fn configure_plugin(&self, plugin: &mut Plugin) {
        plugin.runtime_env_type = self.runtime_env_type.clone();
        // A path-like name such as `..` must not point the cache outside plugins/, and an
        // unset cache root must not turn into a path relative to the working directory
        let mut parts = Path::new(&plugin.name).components();
        plugin.cache_dir_path = match (parts.next(), parts.next()) {
            (Some(Component::Normal(name)), None) if !self.cache_dir.as_os_str().is_empty() => {
                Some(self.cache_dir.join("plugins").join(name))
            }
            _ => None,
        };
    }

    pub fn get_sdk(&self, name: &str) -> Result<Plugin> {
        let mut plugin = Plugin::from_name_or_dir(name, &self.plugin_dir.join(name))?;
        self.configure_plugin(&mut plugin);
        self.set_cmd_shell(&plugin)?;
        plugin.set_raw_stdio(self.raw_stdio)?;
        if let Some(runner) = &self.terminal_lock {
            plugin.set_terminal_lock(runner.clone())?;
        }
        if let Some(lookup) = &self.tool_lookup {
            plugin.set_tool_lookup(lookup.clone())?;
        }
        if let Some(rewriter) = &self.url_rewriter {
            plugin.set_url_rewriter(rewriter.clone())?;
        }
        if let Some(resolver) = &self.http_headers_resolver {
            plugin.set_http_headers_resolver(resolver.clone())?;
        }
        Ok(plugin)
    }

    fn get_sdk_with_env(&self, name: &str) -> Result<Plugin> {
        let plugin = self.get_sdk(name)?;
        if let Some(env) = &self.cmd_env {
            plugin.set_cmd_env(env)?;
        }
        if let Some(recorder) = &self.hook_dependencies {
            plugin.set_hook_dependencies(recorder.clone());
        }
        if self.detach_cmds {
            plugin.detach_cmds_from_cwd()?;
        }
        if let Some(limit) = self.cmd_time_limit {
            plugin.set_cmd_time_limit(limit);
        }
        self.set_github_token(&plugin)?;
        Ok(plugin)
    }

    /// [`Self::get_sdk_with_env`] for a hook that has nothing to do with the
    /// project mise runs in (listing versions, installing, uninstalling): its
    /// children start outside mise's working directory; see
    /// [`Plugin::detach_cmds_from_cwd`].
    fn get_sdk_detached(&self, name: &str) -> Result<Plugin> {
        let plugin = self.get_sdk_with_env(name)?;
        plugin.detach_cmds_from_cwd()?;
        Ok(plugin)
    }

    fn set_cmd_shell(&self, plugin: &Plugin) -> Result<()> {
        if let Some(shell) = &self.default_inline_shell {
            plugin.set_cmd_shell(shell)?;
        }
        Ok(())
    }

    fn set_github_token(&self, plugin: &Plugin) -> Result<()> {
        // Both are registered when both are set; the Lua-side `github_token()`
        // tries the resolver first and falls back to the string. That matches
        // the documented precedence on `github_token_resolver`.
        if let Some(token) = &self.github_token {
            plugin.set_github_token(token)?;
        }
        if let Some(resolver) = &self.github_token_resolver {
            plugin.set_github_token_resolver(resolver.clone())?;
        }
        Ok(())
    }

    pub fn install_plugin(&self, sdk: &str) -> Result<Plugin> {
        // Check filesystem first - allows user to override embedded plugins
        let plugin_dir = self.plugin_dir.join(sdk);
        if plugin_dir.exists() {
            let mut plugin = Plugin::from_dir(&plugin_dir)?;
            self.configure_plugin(&mut plugin);
            return Ok(plugin);
        }

        // Fall back to embedded plugin if available
        if let Some(embedded) = crate::embedded_plugins::get_embedded_plugin(sdk) {
            let mut plugin = Plugin::from_embedded(sdk, embedded)?;
            self.configure_plugin(&mut plugin);
            return Ok(plugin);
        }

        // Otherwise install from registry
        let url = registry::sdk_url(sdk).ok_or_else(|| format!("Unknown SDK: {sdk}"))?;
        self.install_plugin_from_url(url)
    }

    pub fn install_plugin_from_url(&self, url: &Url) -> Result<Plugin> {
        let sdk = url
            .path_segments()
            .and_then(|mut s| {
                let filename = s.next_back().unwrap();
                filename
                    .strip_prefix("vfox-")
                    .map(|s| s.to_string())
                    .or_else(|| Some(filename.to_string()))
            })
            .ok_or("No filename in URL")?;
        let plugin_dir = self.plugin_dir.join(&sdk);
        if !plugin_dir.exists() {
            debug!("Installing plugin {sdk}");
            xx::git::clone(url.as_ref(), &plugin_dir, &Default::default())?;
        }
        let mut plugin = Plugin::from_dir(&plugin_dir)?;
        self.configure_plugin(&mut plugin);
        Ok(plugin)
    }

    pub fn uninstall_plugin(&self, sdk: &str) -> Result<()> {
        let plugin_dir = self.plugin_dir.join(sdk);
        if plugin_dir.exists() {
            file::remove_dir_all(&plugin_dir)?;
        }
        Ok(())
    }
}

mod backend;
mod hooks;
mod install;

pub(crate) use install::ensure_symlinks_stay_within;

/// Convert a `PreInstallAttestation` to the highest-priority `VerifiedAttestation` variant
/// declared by the plugin. Priority: GitHub > SLSA > Cosign.
///
/// This is used by `pre_install_provenance_for_platform` to report what *type* of attestation
/// the plugin declares, without actually performing sigstore verification.
fn attestation_to_verified(att: PreInstallAttestation) -> Option<VerifiedAttestation> {
    // GitHub attestations have the highest priority
    if let Some(owner) = att.github_owner
        && let Some(repo) = att.github_repo
    {
        return Some(VerifiedAttestation::GithubAttestations {
            owner,
            repo,
            signer_workflow: att.github_signer_workflow,
        });
    }
    // SLSA is second priority
    if let Some(provenance_path) = att.slsa_provenance_path
        && att.slsa_signer_identity.is_some()
        && att.slsa_signer_issuer.is_some()
    {
        return Some(VerifiedAttestation::Slsa { provenance_path });
    }
    // Cosign is third priority
    if let Some(sig_or_bundle_path) = att.cosign_sig_or_bundle_path {
        return Some(VerifiedAttestation::Cosign {
            sig_or_bundle_path,
            public_key_path: att.cosign_public_key_path,
        });
    }
    None
}

impl Default for Vfox {
    fn default() -> Self {
        Self {
            runtime_version: "1.0.0".to_string(),
            plugin_dir: home().join(".version-fox/plugin"),
            cache_dir: home().join(".version-fox/cache"),
            download_dir: home().join(".version-fox/downloads"),
            install_dir: home().join(".version-fox/installs"),
            skip_verification: false,
            locked_checksum: None,
            locked_url: None,
            locked_without_url: false,
            cmd_env: None,
            hook_dependencies: None,
            detach_cmds: false,
            cmd_time_limit: None,
            default_inline_shell: None,
            raw_stdio: false,
            terminal_lock: None,
            github_token: None,
            github_token_resolver: None,
            runtime_env_type: None,
            tool_lookup: None,
            url_rewriter: None,
            http_headers_resolver: None,
            download_progress: None,
            log_tx: None,
            log_handler: None,
        }
    }
}

fn home() -> PathBuf {
    homedir::my_home()
        .ok()
        .flatten()
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Compare a checksum a plugin supplied against one computed from the downloaded file.
///
/// `xx::hash` ships `ensure_checksum_*` for sha256/sha512 only, so sha1 and md5 compare here.
/// The expected value is lowercased because upstream checksum files are inconsistent about case
/// while `xx::hash` always returns lowercase hex — the same normalisation mise's own
/// `hash::ensure_checksum` applies, whose message this reuses.
fn ensure_checksum(file: &Path, algo: &str, expected: &str, actual: &str) -> Result<()> {
    let expected = expected.to_lowercase();
    if actual != expected {
        return Err(format!(
            "Checksum mismatch for file {}:\nExpected: {algo}:{expected}\nActual:   {algo}:{actual}",
            file.display()
        )
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
