use std::cmp::Ordering;
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::time::Duration;

use mlua::chunk::AsChunk;
use mlua::{FromLuaMulti, IntoLua, Lua, Table, Value};
use once_cell::sync::OnceCell;
use url::Url;

use crate::config::Config;
use crate::context::Context;
use crate::embedded_plugins::{self, EmbeddedPlugin};
use crate::error::Result;
use crate::hook_dependencies::HookDependencyRecorder;
use crate::http::HttpHeadersResolver;
use crate::metadata::Metadata;
use crate::runtime::Runtime;
use crate::sdk_info::SdkInfo;
use crate::vfox::{TerminalLock, UrlRewriter};
use crate::{VfoxError, config, error, lua_mod};

#[derive(Debug)]
pub(crate) enum PluginSource {
    Filesystem(PathBuf),
    Embedded(&'static EmbeddedPlugin),
}

#[derive(Debug)]
pub struct Plugin {
    pub name: String,
    pub dir: PathBuf,
    pub runtime_env_type: Option<String>,
    /// Persistent directory exposed to hooks as `RUNTIME.cacheDirPath`
    pub cache_dir_path: Option<PathBuf>,
    source: PluginSource,
    lua: Lua,
    metadata: OnceCell<Metadata>,
}

impl Plugin {
    /// The cache directory to expose to hooks, created on demand. `None` when it can't
    /// be created, so a hook never writes into a directory mise promised but doesn't have.
    pub(crate) fn usable_cache_dir_path(&self) -> Option<PathBuf> {
        self.cache_dir_path.clone().filter(|dir| {
            std::fs::create_dir_all(dir)
                .inspect_err(|err| debug!("[vfox:{}] no cache dir {dir:?}: {err}", self.name))
                .is_ok()
        })
    }

    pub fn from_dir(dir: &Path) -> Result<Self> {
        if !dir.exists() {
            error!("Plugin directory not found: {:?}", dir);
        }
        let lua = Lua::new();
        lua.set_named_registry_value("plugin_dir", dir.to_path_buf())?;
        let name = dir.file_name().unwrap().to_string_lossy().to_string();
        lua.set_named_registry_value("plugin_name", name.clone())?;
        Ok(Self {
            name,
            dir: dir.to_path_buf(),
            runtime_env_type: None,
            cache_dir_path: None,
            source: PluginSource::Filesystem(dir.to_path_buf()),
            lua,
            metadata: OnceCell::new(),
        })
    }

    pub fn from_embedded(name: &str, embedded: &'static EmbeddedPlugin) -> Result<Self> {
        let lua = Lua::new();
        // Use a dummy path for embedded plugins
        let dummy_dir = PathBuf::from(format!("embedded:{}", name));
        lua.set_named_registry_value("plugin_dir", dummy_dir.clone())?;
        lua.set_named_registry_value("embedded_plugin", true)?;
        lua.set_named_registry_value("plugin_name", name.to_string())?;
        Ok(Self {
            name: name.to_string(),
            dir: dummy_dir,
            runtime_env_type: None,
            cache_dir_path: None,
            source: PluginSource::Embedded(embedded),
            lua,
            metadata: OnceCell::new(),
        })
    }

    pub fn from_name(name: &str) -> Result<Self> {
        // Check filesystem first - allows user to override embedded plugins
        let dir = Config::get().plugin_dir.join(name);
        if dir.exists() {
            return Self::from_dir(&dir);
        }
        // Fall back to embedded plugin if available
        if let Some(embedded) = embedded_plugins::get_embedded_plugin(name) {
            return Self::from_embedded(name, embedded);
        }
        Self::from_dir(&dir)
    }

    pub fn from_name_or_dir(name: &str, dir: &Path) -> Result<Self> {
        // Check filesystem first - allows user to override embedded plugins
        if dir.exists() {
            return Self::from_dir(dir);
        }
        // Fall back to embedded plugin if available
        if let Some(embedded) = embedded_plugins::get_embedded_plugin(name) {
            return Self::from_embedded(name, embedded);
        }
        Self::from_dir(dir)
    }

    pub fn is_embedded(&self) -> bool {
        matches!(self.source, PluginSource::Embedded(_))
    }

    /// Store an environment map in the Lua registry for use by cmd.exec().
    /// This allows env module hooks to run commands that find mise-managed tools on PATH.
    pub fn set_cmd_env(&self, env: &indexmap::IndexMap<String, String>) -> Result<()> {
        let table = self.lua.create_table()?;
        for (k, v) in env {
            table.set(k.as_str(), v.as_str())?;
        }
        self.lua.set_named_registry_value("mise_env", table)?;
        Ok(())
    }

    /// Store the shell command used by cmd.exec().
    pub fn set_cmd_shell(&self, shell: &[String]) -> Result<()> {
        let table = self.lua.create_table()?;
        for (idx, arg) in shell.iter().enumerate() {
            table.set(idx + 1, arg.as_str())?;
        }
        self.lua.set_named_registry_value("mise_cmd_shell", table)?;
        Ok(())
    }

    /// Store whether child stdio may be connected to the terminal (the `raw`
    /// setting). Controls stdin for `cmd.exec` and `os.execute`; see `stdin_for`
    /// in `lua_mod::cmd`.
    pub(crate) fn set_raw_stdio(&self, raw: bool) -> Result<()> {
        self.lua.set_named_registry_value("mise_raw_stdio", raw)?;
        Ok(())
    }

    /// Start the children of this plugin's hooks (`os.execute`, `io.popen`,
    /// `cmd.exec`, `cmd.stream`) in the user's home directory, or the filesystem
    /// root when there is none, instead of mise's working directory, and without
    /// the variables that select a git repository. For hooks that have nothing to
    /// do with the project mise runs in, such as listing versions or installing:
    /// that directory may be a project the user has not trusted, and a `git` run
    /// there obeys the repository config it finds (`core.sshCommand` is a shell
    /// command). A hook's own `cwd` option still applies.
    pub(crate) fn detach_cmds_from_cwd(&self) -> Result<()> {
        let home = homedir::my_home().ok().flatten();
        let dir = match home {
            Some(home) if home.is_absolute() && home.is_dir() => home,
            _ => PathBuf::from(std::path::MAIN_SEPARATOR_STR),
        };
        self.lua
            .set_named_registry_value("mise_cmd_cwd", dir.to_string_lossy().to_string())?;
        Ok(())
    }

    /// Register the terminal lock used by Lua `cmd.stream` and `os.execute`.
    ///
    /// mise supplies a runner that takes the lock `--raw` uses — exclusively for
    /// `cmd.stream`, which also pauses the progress renderer, and shared for
    /// `os.execute`, whose output streams to the terminal. The runner is handed a
    /// callback rather than a command so its guards are scoped to the child and
    /// released when it exits. (#13254)
    pub(crate) fn set_terminal_lock(&self, runner: TerminalLock) -> Result<()> {
        let func =
            self.lua
                .create_function(move |_, (exclusive, body): (bool, mlua::Function)| {
                    let mut call = || body.call::<i64>(()).map_err(|e| e.to_string());
                    runner(exclusive, &mut call).map_err(mlua::Error::RuntimeError)
                })?;
        self.lua
            .set_named_registry_value("mise_terminal_lock", func)?;
        Ok(())
    }

    /// Stop the commands of this plugin's hooks once `limit` has passed from now.
    pub(crate) fn set_cmd_time_limit(&self, limit: Duration) {
        self.lua
            .set_app_data(lua_mod::CmdTimeLimit::from_now(limit));
    }

    /// Record what the hooks run on this plugin depend on into `recorder`;
    /// see [`crate::HookDependencies`].
    pub(crate) fn set_hook_dependencies(&self, recorder: HookDependencyRecorder) {
        self.lua.set_app_data(recorder);
    }

    /// Store a GitHub token for the Lua http module.
    pub fn set_github_token(&self, token: &str) -> Result<()> {
        self.lua.set_named_registry_value("github_token", token)?;
        Ok(())
    }

    /// Register a lazy resolver for the GitHub token. The resolver is only
    /// invoked when a Lua plugin actually makes an HTTP request to a GitHub
    /// API URL — keeping `mise hook-env`, completion, etc. from running e.g.
    /// `github.credential_command` when no token is needed. It is given the
    /// host of that request.
    pub fn set_github_token_resolver(&self, resolver: crate::GithubTokenResolver) -> Result<()> {
        let func = self
            .lua
            .create_function(move |_, host: String| Ok(resolver(&host).unwrap_or_default()))?;
        self.lua.set_named_registry_value("github_token_fn", func)?;
        Ok(())
    }

    pub(crate) fn set_tool_lookup(&self, lookup: crate::vfox::ToolLookup) -> Result<()> {
        use mlua::LuaSerdeExt;
        let module = self.lua.create_table()?;
        let versions = self.lua.create_async_function(move |lua, name: String| {
            let result = lookup(name);
            async move {
                let versions = result.await.map_err(mlua::Error::runtime)?;
                lua.to_value(&versions)
            }
        })?;
        module.set("versions", versions)?;
        let loaded: Table = get_package(&self.lua)?.get("loaded")?;
        loaded.set("mise.tools", module)?;
        Ok(())
    }

    /// Register the URL rewriter used by the Lua http module.
    pub(crate) fn set_url_rewriter(&self, rewriter: UrlRewriter) -> Result<()> {
        let func = self
            .lua
            .create_function(move |_, value: String| Ok(rewrite_url(value, &rewriter)))?;
        self.lua
            .set_named_registry_value(crate::http::URL_REWRITER_REGISTRY_KEY, func)?;
        Ok(())
    }

    /// Register the default HTTP headers resolver used by artifact downloads
    /// and the Lua HTTP module.
    pub(crate) fn set_http_headers_resolver(&self, resolver: HttpHeadersResolver) -> Result<()> {
        let func = self
            .lua
            .create_function(move |lua, (value, named): (String, String)| {
                let table = lua.create_table()?;
                let Ok(url) = Url::parse(&value) else {
                    return Ok(table);
                };
                let named = Url::parse(&named).unwrap_or_else(|_| url.clone());
                for (name, value) in resolver(&url, &named).iter() {
                    if let Ok(value) = value.to_str() {
                        table.set(name.as_str(), value)?;
                    }
                }
                Ok(table)
            })?;
        self.lua
            .set_named_registry_value(crate::http::HTTP_HEADERS_RESOLVER_REGISTRY_KEY, func)?;
        Ok(())
    }

    pub fn list() -> Result<Vec<String>> {
        let config = Config::get();
        if !config.plugin_dir.exists() {
            return Ok(vec![]);
        }
        let plugins = xx::file::ls(&config.plugin_dir)?;
        let plugins = plugins
            .iter()
            .filter_map(|p| {
                p.file_name()
                    .and_then(|f| f.to_str())
                    .map(|s| s.to_string())
            })
            .collect();
        Ok(plugins)
    }

    pub fn get_metadata(&self) -> Result<Metadata> {
        Ok(self.load()?.clone())
    }

    pub fn sdk_info(&self, version: String, install_dir: PathBuf) -> Result<SdkInfo> {
        Ok(SdkInfo::new(
            self.get_metadata()?.name.clone(),
            version,
            install_dir,
        ))
    }

    #[cfg(test)]
    pub(crate) fn test(name: &str) -> Self {
        let dir = PathBuf::from("plugins").join(name);
        Self::from_dir(&dir).unwrap()
    }

    pub(crate) fn context(
        &self,
        version: Option<String>,
        options: indexmap::IndexMap<String, toml::Value>,
    ) -> Result<Context> {
        let ctx = Context {
            args: vec![],
            version,
            options,
            // version: "1.0.0".to_string(),
            // runtime_version: "xxx".to_string(),
        };
        Ok(ctx)
    }

    /// Fails unless the plugin ships `hooks/<hook>.lua`. A backend hook is only
    /// called on a plugin used as `<plugin>:<tool>`, and a tool plugin used that
    /// way has none, so this turns a Lua `require` failure into an error that
    /// names the plugin and the hook.
    /// Refuses a plugin that does not ship `hooks/<hook>.lua`, by looking at its files,
    /// so none of its Lua (metadata or other hooks) runs for a hook it does not define.
    pub(crate) fn ensure_backend_hook(&self, hook: &str) -> Result<()> {
        let ships_hook = match &self.source {
            PluginSource::Filesystem(dir) => {
                dir.join("hooks").join(format!("{hook}.lua")).is_file()
            }
            PluginSource::Embedded(embedded) => {
                embedded.hooks.iter().any(|(name, _)| *name == hook)
            }
        };
        if !ships_hook {
            error!(
                "vfox plugin {} has no hooks/{hook}.lua, so it is not a backend plugin and cannot be used as {}:<tool>",
                self.name, self.name
            );
        }
        Ok(())
    }

    pub(crate) async fn exec_async(&self, chunk: impl AsChunk) -> Result<()> {
        self.load()?;
        let chunk = self.lua.load(chunk);
        chunk
            .exec_async()
            .await
            .map_err(|err| self.lua_error(err))?;
        Ok(())
    }

    pub(crate) async fn eval_async<R>(&self, chunk: impl AsChunk) -> Result<R>
    where
        R: FromLuaMulti,
    {
        self.load()?;
        let chunk = self.lua.load(chunk);
        let result = chunk
            .eval_async()
            .await
            .map_err(|err| self.lua_error(err))?;
        Ok(result)
    }

    /// Converts an error from running the plugin's Lua. One it raised with
    /// `error(message, 0)` is only its message, as in a plain Lua program; the
    /// stack trace goes to the debug log.
    fn lua_error(&self, err: mlua::Error) -> VfoxError {
        match lua_mod::deliberate_message(&self.lua, &err) {
            Some(message) => {
                debug!("[{self}] {err}");
                VfoxError::PluginError(message)
            }
            None => err.into(),
        }
    }

    // Backend plugin methods
    fn load(&self) -> Result<&Metadata> {
        let metadata = self.metadata.get_or_try_init(|| {
            debug!("[vfox] Getting metadata for {self}");

            // Replace Lua's default search paths for every plugin: the defaults start
            // with "./?.lua" and "./?.so", so a `require` of a module the plugin does not
            // ship would load it from the current directory. A filesystem plugin searches
            // its own directory; an embedded plugin searches nothing, because its lib
            // modules are in `package.preload` and its hooks in `package.loaded`.
            let paths = match &self.source {
                PluginSource::Filesystem(dir) => vec![
                    dir.join("?.lua"),
                    dir.join("hooks/?.lua"),
                    dir.join("lib/?.lua"),
                ],
                PluginSource::Embedded(_) => vec![],
            };
            set_paths(&self.lua, &paths)?;

            // `error`, and a `pcall` that plugins can wrap async calls such as http.get in
            lua_mod::error(&self.lua)?;

            // Load standard Lua modules (http, json, etc.) FIRST
            // These must be available before loading embedded lib files
            lua_mod::archiver(&self.lua)?;
            lua_mod::cache(&self.lua)?;
            lua_mod::checksum(&self.lua)?;
            lua_mod::cmd(&self.lua)?;
            lua_mod::file(&self.lua)?;
            lua_mod::html(&self.lua)?;
            lua_mod::http(&self.lua)?;
            lua_mod::json(&self.lua)?;
            lua_mod::semver(&self.lua)?;
            lua_mod::strings(&self.lua)?;
            lua_mod::env(&self.lua)?;
            lua_mod::log(&self.lua)?;

            // For embedded plugins, load lib modules AFTER standard modules
            // (lib files may require http, json, etc.)
            if let PluginSource::Embedded(embedded) = &self.source {
                self.load_embedded_libs(embedded)?;
            }

            let metadata = self.load_metadata()?;
            self.set_global("PLUGIN", metadata.clone())?;
            self.set_global(
                "RUNTIME",
                Runtime::get(
                    self.dir.clone(),
                    self.usable_cache_dir_path(),
                    self.runtime_env_type.as_deref(),
                ),
            )?;
            self.set_global("OS_TYPE", config::os())?;
            self.set_global("ARCH_TYPE", config::arch())?;

            let mut metadata: Metadata = metadata.try_into()?;

            metadata.hooks = match &self.source {
                PluginSource::Filesystem(dir) => lua_mod::hooks(&self.lua, dir)?,
                PluginSource::Embedded(embedded) => lua_mod::hooks_embedded(&self.lua, embedded)?,
            };

            Ok(metadata)
        });
        metadata.map_err(|err| match err {
            VfoxError::LuaError(err) => self.lua_error(err),
            err => err,
        })
    }

    fn load_embedded_libs(&self, embedded: &EmbeddedPlugin) -> Result<()> {
        let package: Table = self.lua.globals().get("package")?;
        let preload: Table = package.get("preload")?;

        // Register lib modules in package.preload so require() works regardless of load order
        // This allows lib files to require each other without alphabetical ordering issues
        for (name, code) in embedded.lib {
            let lua = self.lua.clone();
            let code = *code;
            let loader = lua.create_function(move |lua, _: ()| {
                let module: Value = lua.load(code).eval()?;
                Ok(module)
            })?;
            preload.set(*name, loader)?;
        }

        Ok(())
    }

    fn set_global<V>(&self, name: &str, value: V) -> Result<()>
    where
        V: IntoLua,
    {
        self.lua.globals().set(name, value)?;
        Ok(())
    }

    fn load_metadata(&self) -> Result<Table> {
        match &self.source {
            PluginSource::Filesystem(_) => {
                let metadata = self
                    .lua
                    .load(
                        r#"
                        require "metadata"
                        return PLUGIN
                    "#,
                    )
                    .eval()?;
                Ok(metadata)
            }
            PluginSource::Embedded(embedded) => {
                // Load metadata from embedded string
                self.lua.load(embedded.metadata).exec()?;
                let metadata = self.lua.globals().get("PLUGIN")?;
                Ok(metadata)
            }
        }
    }
}

fn rewrite_url(value: String, rewriter: &UrlRewriter) -> String {
    let Ok(mut url) = Url::parse(&value) else {
        return value;
    };
    rewriter(&mut url);
    url.to_string()
}

fn get_package(lua: &Lua) -> Result<Table> {
    let package = lua.globals().get::<Table>("package")?;
    Ok(package)
}

fn set_paths(lua: &Lua, paths: &[PathBuf]) -> Result<()> {
    let paths = paths
        .iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect::<Vec<String>>()
        .join(";");

    let package = get_package(lua)?;
    package.set("path", paths)?;
    // Plugins are Lua only; no native module is ever loaded from any directory.
    package.set("cpath", "")?;

    Ok(())
}

impl Display for Plugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.name)
    }
}

impl PartialEq<Self> for Plugin {
    fn eq(&self, other: &Self) -> bool {
        self.dir == other.dir
    }
}

impl Eq for Plugin {}

impl PartialOrd for Plugin {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Plugin {
    fn cmp(&self, other: &Self) -> Ordering {
        self.name.cmp(&other.name)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn url_rewriter_preserves_invalid_urls() {
        let rewriter: UrlRewriter = Arc::new(|url| {
            url.set_host(Some("mirror.example")).unwrap();
        });

        assert_eq!(rewrite_url("not a url".to_string(), &rewriter), "not a url");
    }

    #[tokio::test]
    async fn embedded_plugin_requires_nothing_from_the_filesystem() {
        let embedded = embedded_plugins::get_embedded_plugin("oci").unwrap();
        let plugin = Plugin::from_embedded("oci", embedded).unwrap();

        let (path, cpath): (String, String) = plugin
            .eval_async("return package.path, package.cpath")
            .await
            .unwrap();
        assert_eq!(path, "");
        assert_eq!(cpath, "");

        // a hook the plugin does not ship is an error, not a file lookup in ./
        let err = plugin
            .exec_async(r#"require "hooks/backend_list_versions""#)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("not found"), "{err}");
        assert!(!err.contains("./hooks"), "{err}");
    }

    #[tokio::test]
    async fn a_tool_plugin_used_as_a_backend_runs_no_backend_hook() {
        let embedded = embedded_plugins::get_embedded_plugin("oci").unwrap();
        let plugin = Plugin::from_embedded("oci", embedded).unwrap();
        let ctx = crate::hooks::backend_exec_env::BackendExecEnvContext {
            tool: "demo".to_string(),
            version: "1.0.0".to_string(),
            install_path: PathBuf::from("/nonexistent"),
            options: Default::default(),
        };
        let err = plugin.backend_exec_env(ctx).await.unwrap_err().to_string();
        assert!(
            err.contains("vfox plugin oci has no hooks/backend_exec_env.lua"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn filesystem_plugin_searches_only_its_own_directory() {
        let dir = tempfile::tempdir().unwrap();
        let plugin_dir = dir.path().join("demo");
        std::fs::create_dir_all(plugin_dir.join("hooks")).unwrap();
        std::fs::write(
            plugin_dir.join("metadata.lua"),
            r#"PLUGIN = { name = "demo", version = "1.0.0" }"#,
        )
        .unwrap();
        let plugin = Plugin::from_dir(&plugin_dir).unwrap();

        let (path, cpath): (String, String) = plugin
            .eval_async("return package.path, package.cpath")
            .await
            .unwrap();
        for entry in path.split(';') {
            assert!(
                Path::new(entry).starts_with(&plugin_dir),
                "{entry} is outside {plugin_dir:?}"
            );
        }
        assert_eq!(cpath, "");
    }

    #[tokio::test]
    async fn a_missing_backend_hook_is_refused_before_any_plugin_code_runs() {
        let dir = tempfile::tempdir().unwrap();
        let plugin_dir = dir.path().join("demo");
        std::fs::create_dir_all(plugin_dir.join("hooks")).unwrap();
        std::fs::write(plugin_dir.join("metadata.lua"), r#"error("metadata ran")"#).unwrap();
        std::fs::write(
            plugin_dir.join("hooks/available.lua"),
            r#"error("available ran")"#,
        )
        .unwrap();
        let plugin = Plugin::from_dir(&plugin_dir).unwrap();
        let ctx = crate::hooks::backend_list_versions::BackendListVersionsContext {
            tool: "demo".to_string(),
            options: Default::default(),
        };
        let err = plugin
            .backend_list_versions(ctx)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("vfox plugin demo has no hooks/backend_list_versions.lua"),
            "{err}"
        );
    }
}
