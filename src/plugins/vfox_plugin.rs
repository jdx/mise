use crate::config::{Config, Settings, SettingsExt};
use crate::errors::Error::PluginNotInstalled;
use crate::git::Git;
use crate::http::HTTP;
use crate::plugins::lock_plugin;
use crate::plugins::packslip;
use crate::plugins::warn_if_env_plugin_shadows_registry;
use crate::plugins::{
    Plugin, PluginSource, PluginType, install_git_plugin_source, install_local_plugin_source,
    local_plugin_source_path, managed_git_plugin_repo_path, remove_failed_plugin_install,
    remove_git_plugin_source, validate_local_plugin_source,
};
use crate::result::Result;
use crate::toolset::install_state;
use crate::ui::multi_progress_report::MultiProgressReport;
use crate::ui::progress_report::SingleReport;
use crate::ui::prompt;
use crate::{backend, dirs, file, lock_file, registry};
use async_trait::async_trait;
use console::style;
use contracts::requires;
use indexmap::{IndexMap, indexmap};
use jdx_err::{Context, bail, err};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use url::Url;
use vfox::Vfox;
use vfox::embedded_plugins;

/// Result from a mise_env call with cache metadata
#[derive(Debug, Default)]
pub(crate) struct MiseEnvResponse {
    /// Environment variables to set
    pub env: IndexMap<String, String>,
    /// Whether this module's output can be cached
    pub cacheable: bool,
    /// Files to watch for cache invalidation
    pub watch_files: Vec<PathBuf>,
    /// Whether the plugin wants its env vars to be redacted
    pub redact: bool,
}
use xx::regex;

#[derive(Debug)]
pub struct VfoxPlugin {
    pub name: String,
    pub full: Option<String>,
    pub plugin_path: PathBuf,
    pub repo: Mutex<Git>,
    repo_url: Mutex<Option<String>>,
}

impl VfoxPlugin {
    #[requires(!name.is_empty())]
    pub fn new(name: String, plugin_path: PathBuf) -> Self {
        let repo = Git::new(&plugin_path);
        Self {
            name,
            full: None,
            repo_url: Mutex::new(None),
            repo: Mutex::new(repo),
            plugin_path,
        }
    }

    fn repo(&self) -> MutexGuard<'_, Git> {
        self.repo.lock().unwrap()
    }

    fn get_repo_url(&self, config: &Config) -> jdx_err::Result<String> {
        if let Some(url) = self.repo_url.lock().unwrap().clone() {
            return Ok(url);
        }
        if let Some(installed) = packslip::installed(&self.plugin_path)? {
            return Ok(installed.source.url());
        }
        if let Some(url) = self.repo().get_remote_url() {
            return Ok(url);
        }
        if let Some(url) = config.get_repo_url(&self.name) {
            return Ok(url);
        }
        let url = self
            .full
            .as_ref()
            .unwrap_or(&self.name)
            .split_once(':')
            .map(|f| f.1)
            .unwrap_or(&self.name);
        if url.starts_with("packslip:") {
            return Ok(url.to_string());
        }
        Ok(vfox_to_url(url)?.to_string())
    }

    /// Why this plugin cannot be installed, when it is not installed and mise
    /// has nowhere to install it from: no registry entry, `[plugins]` entry,
    /// owner/repo, or URL. `None` when it is installed or has a source, even
    /// one that may fail to install. A `[plugins]` entry counts even when its
    /// URL is malformed, so installing it reports the mistake.
    pub(crate) fn missing_source(&self, config: &Config) -> Option<jdx_err::Report> {
        let suffix = format!(":{}", self.name);
        if self.is_installed()
            || config
                .repo_urls
                .keys()
                .any(|k| *k == self.name || k.ends_with(&suffix))
        {
            return None;
        }
        self.get_repo_url(config).err()
    }

    pub(crate) async fn mise_env(
        &self,
        opts: &toml::Value,
        env: &IndexMap<String, String>,
        config_root: Option<&Path>,
    ) -> Result<Option<MiseEnvResponse>> {
        let (vfox, _) = self.vfox();
        let result = vfox
            .mise_env(&self.name, opts, env, config_root.and_then(|p| p.to_str()))
            .await?;
        let mut result_env = indexmap!();
        for ek in result.env {
            result_env.insert(ek.key, ek.value);
        }
        Ok(Some(MiseEnvResponse {
            env: result_env,
            cacheable: result.cacheable,
            watch_files: result.watch_files,
            redact: result.redact,
        }))
    }

    pub(crate) async fn mise_path(
        &self,
        opts: &toml::Value,
        env: &IndexMap<String, String>,
        config_root: Option<&Path>,
    ) -> Result<Option<Vec<String>>> {
        let (vfox, _) = self.vfox();
        let mut out = vec![];
        let results = vfox
            .mise_path(&self.name, opts, env, config_root.and_then(|p| p.to_str()))
            .await?;
        for entry in results {
            out.push(entry);
        }
        Ok(Some(out))
    }

    pub(crate) fn vfox(&self) -> (Vfox, mpsc::Receiver<String>) {
        let settings = Settings::get();
        let env_type = if settings.os() == "linux" {
            settings
                .libc()
                .map(str::to_string)
                .or_else(|| crate::platform::detect_libc().map(str::to_string))
        } else {
            None
        };
        let mut vfox = Vfox::new();
        vfox.runtime_env_type = env_type;
        vfox.plugin_dir = dirs::PLUGINS.to_path_buf();
        vfox.cache_dir = dirs::CACHE.to_path_buf();
        vfox.download_dir = dirs::DOWNLOADS.to_path_buf();
        vfox.install_dir = dirs::INSTALLS.to_path_buf();
        // `raw` is the documented opt-in for connecting stdio to children. Without
        // it, hook children get `/dev/null` on stdin: installs run in parallel, so
        // an inherited stdin would be shared by racing siblings. (#13254)
        vfox.raw_stdio = settings.raw;
        // `cmd.stream` runs a child that owns the terminal: pause the progress
        // renderer and take the exclusive side of the lock `--raw` uses, both for
        // the child's whole lifetime, so nothing else writes to the terminal or
        // reads stdin while it runs. Mirrors `crate::system::sudo`. `os.execute`
        // takes the shared side, which keeps its streamed output from landing on
        // top of an exclusive child. (#13254)
        vfox.terminal_lock = Some(Arc::new(|exclusive, body| {
            if exclusive {
                let _progress_pause =
                    crate::ui::multi_progress_report::MultiProgressReport::try_get()
                        .map(|report| report.pause_progress());
                let _write_lock = crate::cmd::raw_write_lock_blocking();
                body()
            } else {
                let _read_lock = crate::cmd::raw_read_lock_blocking();
                body()
            }
        }));
        // Resolve the GitHub token lazily — only when a Lua plugin actually
        // makes an HTTP request to a GitHub API URL. This avoids spawning
        // `github.credential_command` (or hitting other token sources) for
        // operations that never need a token, like `mise hook-env` or shell
        // completion. `resolve_token` itself caches results per-process.
        // The token is resolved for the host the plugin's request goes to
        // (`api.github.com`, or `api.<tenant>.ghe.com`), so a token for one
        // GitHub host is not sent to another.
        vfox.github_token_resolver = Some(Arc::new(|host: &str| {
            crate::github::resolve_token(host).map(|(token, _)| token)
        }));
        vfox.set_url_rewriter(crate::http::apply_url_replacements);
        // A mirror an operator's URL replacement chose keeps its netrc login
        // in safe mode, as `mise lock` and the default download path do.
        vfox.set_http_headers_resolver(crate::http::rewritten_request_netrc_headers);
        let rx = vfox.log_subscribe();
        (vfox, rx)
    }

    pub(crate) async fn backend_search_tools(
        &self,
        query: String,
    ) -> Result<Option<Vec<vfox::BackendTool>>> {
        let (vfox, _log_rx) = self.vfox();
        vfox.backend_search_tools(&self.name, query)
            .await
            .map_err(Into::into)
    }

    pub(crate) async fn backend_list_tools(&self) -> Result<Option<Vec<vfox::BackendTool>>> {
        let (vfox, _log_rx) = self.vfox();
        vfox.backend_list_tools(&self.name)
            .await
            .map_err(Into::into)
    }

    async fn install_from_source(
        &self,
        source: PluginSource,
        pr: &dyn SingleReport,
    ) -> jdx_err::Result<()> {
        match source {
            PluginSource::Zip { url } => {
                self.install_from_zip(&url, pr).await?;
                pr.finish_with_message(url.to_string());
                Ok(())
            }
            PluginSource::Git {
                url: repo_url,
                git_ref,
                subdir,
            } => {
                let git = install_git_plugin_source(
                    &self.name,
                    &self.plugin_path,
                    &repo_url,
                    git_ref.as_deref(),
                    subdir.as_deref(),
                    pr,
                )?;

                let sha = git.current_sha_short()?;
                pr.finish_with_message(format!(
                    "{repo_url}#{}",
                    style(&sha).bright().yellow().for_stderr(),
                ));
                Ok(())
            }
        }
    }

    async fn install_from_zip(&self, url: &str, pr: &dyn SingleReport) -> jdx_err::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let temp_archive = temp_dir.path().join("archive.zip");
        HTTP.download_file(url, &temp_archive, Some(pr)).await?;

        pr.set_message("extracting zip file".to_string());

        let strip_components =
            file::should_strip_components(&temp_archive, file::ExtractionFormat::Zip)?;

        file::unzip(
            &temp_archive,
            &self.plugin_path,
            &file::ExtractOptions {
                strip_components: if strip_components { 1 } else { 0 },
                ..Default::default()
            },
        )?;
        Ok(())
    }

    pub(crate) fn is_embedded(&self) -> bool {
        embedded_plugins::get_embedded_plugin(&self.name).is_some()
    }

    pub(crate) fn has_repo_url_override(&self) -> bool {
        self.repo_url.lock().unwrap().is_some()
            || self
                .full
                .as_deref()
                .is_some_and(|full| full.starts_with("vfox:packslip:"))
    }
}

#[async_trait]
impl Plugin for VfoxPlugin {
    fn name(&self) -> &str {
        &self.name
    }

    fn path(&self) -> PathBuf {
        self.plugin_path.clone()
    }

    fn get_remote_url(&self) -> jdx_err::Result<Option<String>> {
        if let Some(installed) = packslip::installed(&self.plugin_path)? {
            return Ok(Some(installed.source.url()));
        }
        let url = self.repo().get_remote_url();
        Ok(url.or(self.repo_url.lock().unwrap().clone()))
    }

    fn set_remote_url(&self, url: String) {
        *self.repo_url.lock().unwrap() = Some(url);
    }

    fn current_abbrev_ref(&self) -> jdx_err::Result<Option<String>> {
        if let Some(installed) = packslip::installed(&self.plugin_path)? {
            return Ok(Some(installed.version));
        }
        // No git ref for embedded plugins or if plugin_path doesn't exist
        if !self.plugin_path.exists() {
            return Ok(None);
        }
        self.repo().current_abbrev_ref().map(Some)
    }

    fn current_sha_short(&self) -> jdx_err::Result<Option<String>> {
        if packslip::installed(&self.plugin_path)?.is_some() {
            return Ok(None);
        }
        // No git sha for embedded plugins or if plugin_path doesn't exist
        if !self.plugin_path.exists() {
            return Ok(None);
        }
        self.repo().current_sha_short().map(Some)
    }

    fn remote_sha(&self) -> jdx_err::Result<Option<String>> {
        if packslip::installed(&self.plugin_path)?.is_some() {
            return Ok(None);
        }
        if !self.plugin_path.exists() {
            return Ok(None);
        }
        let branch = self.repo().current_branch()?;
        self.repo().remote_sha(&branch)
    }

    fn is_installed(&self) -> bool {
        // Embedded plugins are installed unless an explicit URL is being installed
        // as a filesystem override.
        (self.is_embedded() && !self.has_repo_url_override()) || self.plugin_path.exists()
    }

    fn is_installed_err(&self) -> jdx_err::Result<()> {
        if self.is_installed() {
            return Ok(());
        }
        Err(err!("asdf plugin {} is not installed", self.name())
            .wrap_err("run with --yes to install plugin automatically"))
    }

    async fn ensure_installed(
        &self,
        config: &Arc<Config>,
        mpr: &MultiProgressReport,
        force: bool,
        dry_run: bool,
    ) -> Result<()> {
        // Skip installation for embedded plugins unless an explicit URL is being
        // installed as a filesystem override.
        if self.is_embedded() && !self.has_repo_url_override() {
            return Ok(());
        }

        let settings = Settings::try_get()?;
        if !force {
            if self.is_installed() {
                return Ok(());
            }
            if !settings.yes && self.repo_url.lock().unwrap().is_none() {
                let url = self.get_repo_url(config)?;
                let url_string = url.to_string();
                if !registry::is_trusted_plugin(self.name(), &url_string) {
                    warn!(
                        "⚠️ {} is a community-developed plugin – {}",
                        style(&self.name).blue(),
                        style(&url_string.trim_end_matches(".git")).yellow()
                    );
                    if settings.paranoid.plugins() {
                        bail!(
                            "Paranoid mode is enabled, refusing to install community-developed plugin"
                        );
                    }
                    if !prompt::confirm_with_all(format!(
                        "Would you like to install {}?",
                        self.name
                    ))?
                    .is_yes()
                    {
                        Err(PluginNotInstalled(self.name.clone()))?
                    }
                }
            }
        }

        let prefix = format!("plugin:{}", style(&self.name).blue().for_stderr());
        let pr = mpr.add_with_options(&prefix, dry_run);
        if !dry_run {
            // Forced reinstalls wait too: they replace the same destination.
            let _lock = lock_plugin(&self.plugin_path).await?;
            // Another process may have installed the plugin while this one waited
            // for the lock, and be using it by now, so only --force replaces it.
            let install = force || !self.is_installed();
            if install {
                self.install(config, pr.as_ref()).await?;
            } else {
                pr.finish_with_message("already installed".into());
            }
            let discovered_type =
                PluginType::from_plugin_path(&self.plugin_path).unwrap_or(PluginType::Vfox);
            // Only unprefixed declarations let the clone choose the backend.
            let plugin_type = config
                .get_configured_plugin_type(&self.name)
                .unwrap_or(discovered_type);
            // A built-in manager's name is reserved whether package support
            // came from discovery or from the explicit configuration.
            if (plugin_type == PluginType::Package || discovered_type == PluginType::Package)
                && crate::system::packages::is_builtin_manager_name(&self.name)
            {
                // Leave a checkout this process didn't make: its owner may have
                // configured the plugin differently and be using it.
                if install {
                    file::remove_all(&self.plugin_path)?;
                }
                bail!(
                    "package plugin '{}' collides with a built-in package manager",
                    self.name
                );
            }
            install_state::add_plugin(&self.name, plugin_type).await?;
            backend::remove(&self.name);
            warn_if_env_plugin_shadows_registry(&self.name, &self.plugin_path);
        }
        Ok(())
    }

    async fn update(&self, pr: &dyn SingleReport, gitref: Option<String>) -> Result<()> {
        if let Some(installed) = packslip::installed(&self.plugin_path)? {
            if self.plugin_path.is_symlink() {
                warn!("plugin:{} is a symlink, not updating", self.name);
                return Ok(());
            }
            let _lock = lock_file::get(&self.plugin_path, false)?;
            return packslip::install(
                &Config::get().await?,
                installed.source.with_version(gitref),
                &self.plugin_path,
                pr,
            )
            .await;
        }
        // If only embedded (no filesystem plugin), warn that it can't be updated
        if self.is_embedded() && !self.plugin_path.exists() {
            warn!(
                "plugin:{} is embedded in mise, not updating",
                style(&self.name).blue().for_stderr()
            );
            pr.finish_with_message("embedded plugin".into());
            return Ok(());
        }

        let plugin_path = self.plugin_path.to_path_buf();
        let git_path =
            if let Some(repo_path) = managed_git_plugin_repo_path(&self.name, &plugin_path)? {
                repo_path
            } else if plugin_path.is_symlink() {
                warn!(
                    "plugin:{} is a symlink, not updating",
                    style(&self.name).blue().for_stderr()
                );
                return Ok(());
            } else {
                plugin_path
            };
        let git = Git::new(git_path);
        if !git.is_repo() {
            warn!(
                "plugin:{} is not a git repository, not updating",
                style(&self.name).blue().for_stderr()
            );
            return Ok(());
        }
        pr.set_message("update git repo".into());
        git.update(gitref)?;
        let sha = git.current_sha_short()?;
        let repo_url = self.get_remote_url()?.unwrap_or_default();
        pr.finish_with_message(format!(
            "{repo_url}#{}",
            style(&sha).bright().yellow().for_stderr(),
        ));
        Ok(())
    }

    async fn uninstall(&self, pr: &dyn SingleReport) -> Result<()> {
        if !self.is_installed() {
            return Ok(());
        }
        // If only embedded (no filesystem plugin), warn that it can't be uninstalled
        if self.is_embedded() && !self.plugin_path.exists() {
            warn!(
                "plugin:{} is embedded in mise, cannot uninstall",
                style(&self.name).blue().for_stderr()
            );
            pr.finish_with_message("embedded plugin".into());
            return Ok(());
        }
        pr.set_message("uninstall".into());

        remove_git_plugin_source(&self.name, &self.plugin_path, pr)?;

        Ok(())
    }

    async fn install(&self, config: &Arc<Config>, pr: &dyn SingleReport) -> jdx_err::Result<()> {
        Settings::ensure_not_safe("installing plugins")?;
        let repository = self.get_repo_url(config)?;
        if let Some(source) = packslip::Source::parse(&repository)? {
            // Stage and verify the replacement before touching a working plugin.
            return packslip::install(config, source, &self.plugin_path, pr).await;
        }
        let local_source = local_plugin_source_path(&repository);
        if let Some(source) = &local_source {
            validate_local_plugin_source(source, &self.plugin_path)?;
        }
        let source = PluginSource::parse(repository.as_str());
        debug!("vfox_plugin[{}]:install {:?}", self.name, repository);

        if self.is_installed() {
            self.uninstall(pr).await?;
        }

        if let Some(source) = local_source {
            install_local_plugin_source(&self.plugin_path, &source, pr)?;
            pr.finish_with_message(format!("linked {}", file::display_path(source)));
            return Ok(());
        }

        let result = self.install_from_source(source, pr).await;
        if result.is_err() {
            remove_failed_plugin_install(&self.name, &self.plugin_path, pr);
        }
        result
    }
}

fn vfox_to_url(name: &str) -> jdx_err::Result<Url> {
    let name = name.strip_prefix("vfox:").unwrap_or(name);
    if let Some(rt) = registry::REGISTRY.get(name.trim_start_matches("vfox-")) {
        // bun -> version-fox/vfox-bun
        if let Some((_, tool_name)) = rt.backends.iter().find_map(|f| f.full.split_once("vfox:")) {
            return vfox_to_url(tool_name);
        }
    }
    let res = if let Some(caps) = regex!(r#"^([^/]+)/([^/]+)$"#).captures(name) {
        let user = caps.get(1).unwrap().as_str();
        let repo = caps.get(2).unwrap().as_str();
        format!("https://github.com/{user}/{repo}").parse()
    } else {
        name.to_string().parse()
    };
    res.wrap_err_with(|| {
        format!("no plugin source for {name}: expected a registry name, owner/repo, or URL")
    })
}
