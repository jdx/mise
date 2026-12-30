use crate::cmd::cmd;
use crate::config::env_directive::SKIP_TOOLS_ENV_ENV;
use crate::config::{Config, Settings, SettingsExt, config_file};
use crate::env_diff::EnvMap;
use crate::shell::Shell;
use crate::toolset::{ResolveOptions, ToolVersion, Toolset};
use crate::{dirs, hook_env};
use indexmap::IndexSet;
use itertools::Itertools;
use jdx_err::Result;
use std::path::{Path, PathBuf};
use std::sync::LazyLock as Lazy;
use std::sync::Mutex;
use std::{iter::once, sync::Arc};
use tokio::sync::OnceCell;

/// Represents installed tool info for hooks
#[derive(Debug, Clone, serde::Serialize)]
pub struct InstalledToolInfo {
    pub name: String,
    pub version: String,
    /// The canonical form of the selector the tool was requested with, before
    /// resolution (e.g. `latest`, `prefix:1.2`, `ref:main`). Hooks cannot
    /// recover this from `version` alone, and the install is not yet visible
    /// to `mise ls`.
    pub requested_version: String,
    /// Canonical backend identifier used by the completed installation. Backend
    /// options are omitted because they may contain registry credentials.
    pub backend: String,
    /// Exact installation directory for this resolved version, never a floating
    /// runtime symlink such as `latest` or a version prefix.
    pub install_path: String,
}

impl From<&ToolVersion> for InstalledToolInfo {
    fn from(tv: &ToolVersion) -> Self {
        Self {
            name: tv.ba().short.clone(),
            version: tv.version.clone(),
            requested_version: tv.request.version(),
            backend: hook_backend_identifier(&tv.ba().full_without_opts()),
            install_path: tv.install_path().to_string_lossy().to_string(),
        }
    }
}

/// Represents a tool version that mise removes, for uninstall hooks
#[derive(Debug, Clone, serde::Serialize)]
pub struct UninstalledToolInfo {
    pub name: String,
    pub version: String,
    /// Canonical backend identifier, without options or URL credentials
    pub backend: String,
    /// The installation directory being removed
    pub install_path: String,
    /// `install_path` as the file system spells it, which a JSON string may not
    #[serde(skip)]
    path: PathBuf,
}

impl UninstalledToolInfo {
    /// Whether the installation was removed. An uninstall can fail after that, while
    /// cleaning up the download or cache, and a retry would find nothing to uninstall.
    pub fn is_removed(&self) -> bool {
        // Only a missing entry counts: one that cannot be inspected may still be there.
        matches!(
            std::fs::symlink_metadata(&self.path),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound
        )
    }
}

/// Collect this before removing: the install path cannot always be found afterwards.
impl From<&ToolVersion> for UninstalledToolInfo {
    fn from(tv: &ToolVersion) -> Self {
        let installed = InstalledToolInfo::from(tv);
        Self {
            name: installed.name,
            version: installed.version,
            backend: installed.backend,
            install_path: installed.install_path,
            path: tv.install_path(),
        }
    }
}

/// The tools an install or uninstall hook is told about
#[derive(Debug, Clone, Copy)]
pub enum HookTools<'a> {
    Installed(&'a [InstalledToolInfo]),
    Uninstalled(&'a [UninstalledToolInfo]),
}

impl HookTools<'_> {
    /// The variable that hands the list to a hook, as a JSON array
    fn env_var(self) -> Option<(&'static str, String)> {
        let (name, json) = match self {
            Self::Installed(tools) => ("MISE_INSTALLED_TOOLS", serde_json::to_string(tools)),
            Self::Uninstalled(tools) => ("MISE_UNINSTALLED_TOOLS", serde_json::to_string(tools)),
        };
        json.ok().map(|json| (name, json))
    }
}

/// Remove URL secrets and query options before exposing a backend to hooks.
fn hook_backend_identifier(full: &str) -> String {
    let Some((backend, value)) = full.split_once(':') else {
        return full.to_string();
    };
    let Ok(mut url) = url::Url::parse(value) else {
        return full.to_string();
    };
    if url.scheme() != "ssh" {
        let _ = url.set_username("");
    }
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    format!("{backend}:{url}")
}

pub use mise_config::hooks::Hooks;
pub(crate) use mise_config::hooks::{HookDef, HookDefItem};

/// The hooks a `[hooks]` entry declares for `hook_type`.
pub(crate) fn hooks_from_def(def: HookDef, hook_type: Hooks) -> Vec<Hook> {
    def.into_items()
        .into_iter()
        .map(|item| hook_from_item(item, hook_type))
        .collect()
}

fn hook_from_item(item: HookDefItem, hook_type: Hooks) -> Hook {
    match item {
        HookDefItem::RunString(script) => Hook {
            hook: hook_type,
            action: HookAction::Run {
                run: Some(script),
                run_windows: None,
                shell: None,
                legacy_script: false,
                ignored_shell: None,
            },
            global: false,
        },
        HookDefItem::Run(table) => Hook {
            hook: hook_type,
            action: HookAction::Run {
                run: table.run,
                run_windows: table.run_windows,
                shell: table.shell,
                legacy_script: false,
                ignored_shell: None,
            },
            global: false,
        },
        HookDefItem::ScriptTable { script, shell } => Hook {
            hook: hook_type,
            action: script_hook_action(hook_type, script.into_script(), shell, true),
            global: false,
        },
        HookDefItem::ScriptsTable { scripts, shell } => Hook {
            hook: hook_type,
            action: script_hook_action(hook_type, scripts.join("\n"), shell, true),
            global: false,
        },
        HookDefItem::TaskRef { task } => Hook {
            hook: hook_type,
            action: HookAction::Task { task_name: task },
            global: false,
        },
    }
}

fn script_hook_action(
    hook_type: Hooks,
    script: String,
    shell: Option<String>,
    legacy_script: bool,
) -> HookAction {
    match (hook_type, shell) {
        (Hooks::Enter | Hooks::Leave | Hooks::Cd, Some(shell)) => {
            HookAction::CurrentShell { script, shell }
        }
        (_, shell) => HookAction::Run {
            run: Some(script),
            run_windows: None,
            shell: None,
            legacy_script,
            ignored_shell: shell,
        },
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub struct Hook {
    pub hook: Hooks,
    pub action: HookAction,
    /// Whether this hook comes from a global config (skip directory matching)
    pub global: bool,
}

#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub enum HookAction {
    Run {
        run: Option<String>,
        run_windows: Option<String>,
        shell: Option<String>,
        legacy_script: bool,
        ignored_shell: Option<String>,
    },
    CurrentShell {
        script: String,
        shell: String,
    },
    Task {
        task_name: String,
    },
}

impl Hook {
    pub(crate) fn render_templates<F>(&mut self, mut render: F) -> Result<()>
    where
        F: FnMut(&str) -> Result<String>,
    {
        match &mut self.action {
            HookAction::Run {
                run,
                run_windows,
                shell,
                ignored_shell,
                ..
            } => {
                let run = if cfg!(windows) {
                    run_windows.as_mut().or(run.as_mut())
                } else {
                    run.as_mut()
                };
                if let Some(s) = run {
                    *s = render(s)?;
                    if let Some(s) = shell {
                        *s = render(s)?;
                    }
                    if let Some(s) = ignored_shell {
                        *s = render(s)?;
                    }
                }
            }
            HookAction::CurrentShell { script, shell } => {
                *script = render(script)?;
                *shell = render(shell)?;
            }
            HookAction::Task { task_name } => {
                *task_name = render(task_name)?;
            }
        }
        Ok(())
    }
}

impl HookAction {
    fn run_for_current_platform(&self) -> Option<&str> {
        let Self::Run {
            run, run_windows, ..
        } = self
        else {
            return None;
        };
        if cfg!(windows) {
            run_windows.as_deref().or(run.as_deref())
        } else {
            run.as_deref()
        }
    }
}

pub(crate) static SCHEDULED_HOOKS: Lazy<Mutex<IndexSet<Hooks>>> = Lazy::new(Default::default);

/// The first failed write of current-shell hook output. The hook runners cannot return an
/// error, so `hook-env` takes it afterwards and fails (or exits quietly on a closed pipe)
/// instead of exiting 0 with truncated shell code.
static OUTPUT_ERROR: Mutex<Option<std::io::Error>> = Mutex::new(None);

fn record_output_error(err: std::io::Error) {
    if err.kind() != std::io::ErrorKind::BrokenPipe {
        warn!("failed to write hook output: {err}");
    }
    OUTPUT_ERROR.lock().unwrap().get_or_insert(err);
}

pub fn take_output_error() -> std::io::Result<()> {
    match OUTPUT_ERROR.lock().unwrap().take() {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

pub(crate) fn schedule_hook(hook: Hooks) {
    let mut mu = SCHEDULED_HOOKS.lock().unwrap();
    mu.insert(hook);
}

pub async fn run_all_hooks(config: &Arc<Config>, ts: &Toolset, shell: &dyn Shell) {
    if Settings::no_hooks() || Settings::get().no_hooks.unwrap_or(false) || Settings::get().safe {
        return;
    }
    let hooks = {
        let mut mu = SCHEDULED_HOOKS.lock().unwrap();
        mu.drain(..).collect::<Vec<_>>()
    };
    for hook in hooks {
        run_one_hook(config, ts, hook, Some(shell), false).await;
    }
}

async fn all_hooks(config: &Arc<Config>) -> &'static Vec<(PathBuf, Option<PathBuf>, Hook)> {
    static ALL_HOOKS: OnceCell<Vec<(PathBuf, Option<PathBuf>, Hook)>> = OnceCell::const_new();
    ALL_HOOKS
        .get_or_init(async || {
            let mut hooks = config.hooks().await.cloned().unwrap_or_default();
            let cur_configs = config.config_files.keys().cloned().collect::<IndexSet<_>>();
            let prev_configs = &hook_env::PREV_SESSION.loaded_configs;
            let old_configs = prev_configs.difference(&cur_configs);
            for p in old_configs {
                if let Ok(cf) = config_file::parse(p).await
                    && let Ok(mut h) = cf.hooks()
                {
                    let project_root = cf.project_root();
                    let is_global = project_root.is_none();
                    if is_global {
                        for hook in &mut h {
                            hook.global = true;
                        }
                    }
                    let config_root = cf.config_root();
                    hooks.extend(
                        h.into_iter()
                            .map(|h| (config_root.clone(), project_root.clone(), h)),
                    );
                }
            }
            hooks
        })
        .await
}

#[async_backtrace::framed]
pub(crate) async fn run_one_hook(
    config: &Arc<Config>,
    ts: &Toolset,
    hook: Hooks,
    shell: Option<&dyn Shell>,
    dry_run: bool,
) {
    run_one_hook_with_context(config, ts, hook, shell, None, dry_run, false).await
}

/// Run the `preuninstall` or `postuninstall` hooks for the versions in `tools`. Does nothing
/// when the list is empty.
#[async_backtrace::framed]
pub async fn run_uninstall_hooks(
    config: &Arc<Config>,
    hook: Hooks,
    tools: &[UninstalledToolInfo],
    dry_run: bool,
) {
    if tools.is_empty() || Settings::no_hooks() || Settings::get().no_hooks.unwrap_or(false) {
        return;
    }
    // Most removals have no hook to run, and resolving a toolset for them would be wasted.
    if !has_hook(config, hook).await {
        return;
    }
    let ts = if dry_run {
        Toolset::default()
    } else {
        config_toolset_for_hooks(config, hook).await
    };
    run_one_hook_with_context(
        config,
        &ts,
        hook,
        None,
        Some(HookTools::Uninstalled(tools)),
        dry_run,
        false,
    )
    .await;
}

/// Whether a loaded config defines a `hook` hook. Hooks that fail to load are reported and
/// count as none.
async fn has_hook(config: &Arc<Config>, hook: Hooks) -> bool {
    match config.hooks().await {
        Ok(hooks) => hooks.iter().any(|(_, _, h)| h.hook == hook),
        Err(err) => {
            warn!("failed to load {hook} hooks: {err:#}");
            false
        }
    }
}

/// Whether [`run_one_hook_with_context`] has a `hook` hook to run. It goes by the
/// hooks this process first loaded, which a config read since may not define.
pub async fn may_run(config: &Arc<Config>, hook: Hooks) -> bool {
    let settings = Settings::get();
    let off = Settings::no_hooks() || settings.no_hooks.unwrap_or(false) || settings.safe;
    !off && all_hooks(config)
        .await
        .iter()
        .any(|(_, _, h)| h.hook == hook)
}

/// The tools of an install hook's environment: the ones the config selects, with the
/// versions in `batch` in place of theirs. `batch` holds only what the command installs, so
/// on its own `mise install caddy` would leave the project's other tools off the PATH of a
/// hook that calls them. `None` when no `hook` hook is defined, so that most installs do
/// not resolve a second toolset.
pub(crate) async fn toolset_for_install_hooks(
    config: &Arc<Config>,
    hook: Hooks,
    batch: &Toolset,
) -> Option<Toolset> {
    if Settings::no_hooks() || Settings::get().no_hooks.unwrap_or(false) || Settings::get().safe {
        return None;
    }
    if !has_hook(config, hook).await {
        return None;
    }
    let mut ts = config_toolset_for_hooks(config, hook).await;
    // Before the install the batch is not resolved yet. An entry with no versions would
    // replace the config's, taking a tool that is installed and being reinstalled, or one
    // that `mise install` lists among the missing ones, off the PATH.
    let mut batch = batch.clone();
    batch.versions.retain(|_, tvl| !tvl.versions.is_empty());
    ts.merge(batch);
    Some(ts)
}

/// The tools the config selects, for a hook's environment. Resolved here rather than through
/// `get_toolset`, which caches on the config a toolset that would still list the versions
/// being removed (or, before an install, the versions being replaced), and offline, since
/// installing or removing a tool should not wait on lookups for the others. A failure costs
/// the hook some of its environment, never its run.
async fn config_toolset_for_hooks(config: &Arc<Config>, hook: Hooks) -> Toolset {
    config_toolset(config, &hook.to_string()).await
}

/// [`config_toolset_for_hooks`] for a hook named by `hook`, which need not be in `[hooks]`.
pub(crate) async fn config_toolset(config: &Arc<Config>, hook: &str) -> Toolset {
    let mut ts = match config.get_tool_request_set().await {
        Ok(requests) => Toolset::from(requests.clone()),
        Err(err) => {
            warn!("failed to load tools for {hook} hooks: {err:#}");
            return Toolset::default();
        }
    };
    let opts = ResolveOptions {
        offline: true,
        ..ResolveOptions::without_lockfile_warnings()
    };
    if let Err(err) = ts.resolve_with_opts(config, &opts).await {
        warn!("failed to resolve tools for {hook} hooks: {err:#}");
    }
    ts
}

/// Run a hook with optional context about the tools being installed or removed
#[async_backtrace::framed]
pub async fn run_one_hook_with_context(
    config: &Arc<Config>,
    ts: &Toolset,
    hook: Hooks,
    shell: Option<&dyn Shell>,
    tools: Option<HookTools<'_>>,
    dry_run: bool,
    global_only: bool,
) {
    if Settings::no_hooks() || Settings::get().no_hooks.unwrap_or(false) {
        return;
    }
    // Hooks are suppressed rather than refused in safe mode (matching
    // --no-hooks semantics) because they fire ambiently from commands like
    // `mise env`/`hook-env` that safe-mode automation still needs to run —
    // erroring here would break every resolution command instead of blocking
    // just the hook.
    if Settings::get().safe {
        debug!("skipping hooks: safe mode (MISE_SAFE=1)");
        return;
    }
    let shell_name = shell.map(|s| s.to_string()).unwrap_or_default();
    for (config_root, hook_project_root, h) in all_hooks(config).await {
        if hook != h.hook || !matches_shell(h, &shell_name) {
            continue;
        }
        if global_only && !h.global {
            continue;
        }
        let root = hook_project_root.as_ref().unwrap_or(config_root);
        trace!("processing hook {hook} in {root:?}");
        // Global hooks skip directory matching — they fire for all projects
        if !h.global {
            match (hook, hook_env::dir_change()) {
                (Hooks::Enter, Some((old, new))) => {
                    if !new.starts_with(root) {
                        continue;
                    }
                    if old.as_ref().is_some_and(|old| old.starts_with(root)) {
                        continue;
                    }
                }
                (Hooks::Leave, Some((old, new))) => {
                    if new.starts_with(root) {
                        continue;
                    }
                    if old.as_ref().is_some_and(|old| !old.starts_with(root)) {
                        continue;
                    }
                }
                (Hooks::Cd, Some((_old, new))) if !new.starts_with(root) => {
                    continue;
                }
                // Install and uninstall hooks only run if CWD is under the config root
                (
                    Hooks::Preinstall
                    | Hooks::Postinstall
                    | Hooks::Preuninstall
                    | Hooks::Postuninstall,
                    _,
                ) => {
                    if let Some(cwd) = dirs::CWD.as_ref()
                        && !cwd.starts_with(root)
                    {
                        continue;
                    }
                }
                _ => {}
            }
        }
        let project_root = if h.global && !global_only {
            config.project_root.as_deref().unwrap_or(config_root)
        } else {
            root
        };
        run_matched_hook(
            config,
            ts,
            HookRoots {
                config: config_root,
                project: project_root,
            },
            h,
            shell,
            tools,
            dry_run,
        )
        .await;
    }
}

pub async fn run_enter_hooks_for_newly_loaded_configs(
    config: &Arc<Config>,
    ts: &Toolset,
    shell: &dyn Shell,
) {
    if Settings::no_hooks() || Settings::get().no_hooks.unwrap_or(false) || Settings::get().safe {
        return;
    }
    if hook_env::dir_change().is_some() {
        return;
    }
    let Some(cwd) = dirs::CWD.as_ref() else {
        return;
    };
    let newly_loaded_roots = config
        .config_files
        .iter()
        .filter(|(path, _)| !hook_env::PREV_SESSION.loaded_configs.contains(*path))
        .filter_map(|(_, cf)| cf.project_root())
        .filter(|root| cwd.starts_with(root))
        .collect::<IndexSet<_>>();
    if newly_loaded_roots.is_empty() {
        return;
    }
    let shell_name = shell.to_string();
    for (config_root, project_root, h) in config.hooks().await.cloned().unwrap_or_default() {
        let root = project_root.as_ref().unwrap_or(&config_root);
        if h.hook != Hooks::Enter || h.global || !cwd.starts_with(root) {
            continue;
        }
        if !matches_shell(&h, &shell_name) {
            continue;
        }
        if !newly_loaded_roots.contains(root.as_path()) {
            continue;
        }
        run_matched_hook(
            config,
            ts,
            HookRoots {
                config: &config_root,
                project: root,
            },
            &h,
            Some(shell),
            None,
            false,
        )
        .await;
    }
}

#[derive(Clone, Copy)]
struct HookRoots<'a> {
    config: &'a Path,
    project: &'a Path,
}

impl<'a> HookRoots<'a> {
    /// The directory a `{ task = ... }` hook runs `mise run` in. A global hook names a task of
    /// the user's own config, and runs it in the active project only once the user has trusted
    /// that project: the child `mise run` loads the project's config, and an untrusted project
    /// could define a task of the same name and have it run on `cd`. Elsewhere it runs in the
    /// root of the config that defines it.
    fn task_root(self, hook: &Hook) -> &'a Path {
        if hook.global && self.project != self.config && !project_is_trusted(self.project) {
            self.config
        } else {
            self.project
        }
    }
}

/// Whether every project config and default task directory the `mise run` of a task hook
/// would load from `root` up is trusted. `.tool-versions` files define no tasks, so they do
/// not need to be: the child installs no missing tool that an untrusted file lists. A task
/// directory counts too: the child requires trust for its files, so an untrusted one would fail
/// the whole hook rather than only the task that lives there.
fn project_is_trusted(root: &Path) -> bool {
    crate::config::load_config_paths_from(root, &crate::config::DEFAULT_CONFIG_FILENAMES, false)
        .iter()
        .filter(|path| !crate::config::is_global_config(path))
        .all(|path| {
            crate::config::is_tool_versions_file(path) || config_file::is_path_trusted(path)
        })
        && crate::config::default_task_dirs_trusted_from(root)
}

async fn run_matched_hook(
    config: &Arc<Config>,
    ts: &Toolset,
    roots: HookRoots<'_>,
    hook: &Hook,
    shell: Option<&dyn Shell>,
    tools: Option<HookTools<'_>>,
    dry_run: bool,
) {
    if dry_run {
        if let Err(e) = preview_matched_hook(roots, hook) {
            warn!(
                "failed to preview {} hook in {}: {e}",
                hook.hook,
                roots.project.display()
            );
        }
        return;
    }
    let hook_type = hook.hook;
    match &hook.action {
        HookAction::Task { task_name } => {
            if let Err(e) = execute_task(config, ts, roots, hook, task_name, tools).await {
                warn!(
                    "{hook_type} hook in {} failed: {e}",
                    roots.project.display()
                );
            }
        }
        HookAction::CurrentShell { script, .. } => {
            let mut out = String::new();
            if let Some(shell) = shell {
                // Set hook environment variables so shell hooks can access them
                out.push_str(&shell.set_env("MISE_PROJECT_ROOT", &roots.project.to_string_lossy()));
                out.push('\n');
                out.push_str(&shell.set_env("MISE_CONFIG_ROOT", &roots.config.to_string_lossy()));
                out.push('\n');
                if let Some(cwd) = dirs::CWD.as_ref() {
                    out.push_str(&shell.set_env("MISE_ORIGINAL_CWD", &cwd.to_string_lossy()));
                    out.push('\n');
                }
                if let Some((Some(old), _new)) = hook_env::dir_change() {
                    out.push_str(&shell.set_env("MISE_PREVIOUS_DIR", &old.to_string_lossy()));
                    out.push('\n');
                }
                if let Some((name, json)) = tools.and_then(HookTools::env_var) {
                    out.push_str(&shell.set_env(name, &json));
                    out.push('\n');
                }
            }
            let marker_free = std::env::var(crate::secrets::DENIED_MARKER)
                .map(|v| v.is_empty())
                .unwrap_or(true);
            out.push_str(&shell_hook_script(shell, script, marker_free));
            if let Err(err) = miseprint!("{out}") {
                record_output_error(err);
            }
        }
        HookAction::Run { .. } => {
            if let Err(e) = execute(config, ts, roots.config, roots.project, hook, tools).await {
                // Warn but continue running remaining hooks of this type
                warn!(
                    "{hook_type} hook in {} failed: {e}",
                    roots.project.display()
                );
            }
        }
    }
}

fn preview_matched_hook(roots: HookRoots<'_>, hook: &Hook) -> Result<()> {
    let root = roots.project;
    let action = match &hook.action {
        HookAction::Task { task_name } => {
            shell_words::join(once("mise".to_string()).chain(task_hook_args(
                roots.task_root(hook),
                hook.hook,
                task_name,
            )))
        }
        HookAction::CurrentShell { script, .. } => script.clone(),
        HookAction::Run { shell, .. } => {
            let Some(run) = hook.action.run_for_current_platform() else {
                return Ok(());
            };
            // Do not render the command again here: template functions such as
            // exec() may have side effects. Preview the command as currently loaded.
            let mut shell = shell
                .as_ref()
                .map(|shell| crate::path::split_shell_command(shell))
                .transpose()?
                .unwrap_or(Settings::get().default_inline_shell()?);
            Settings::get().maybe_no_profile(&mut shell);
            display_inline_command(&shell, run)
        }
    };
    miseprintln!(
        "Would run {} hook in {}: {action}",
        hook.hook.to_string().to_lowercase(),
        root.display()
    );
    Ok(())
}

fn display_inline_command(shell: &[String], run: &str) -> String {
    shell_words::join(shell.iter().cloned().chain(once(run.to_string())))
}

fn matches_shell(hook: &Hook, shell_name: &str) -> bool {
    if let HookAction::CurrentShell { shell, .. } = &hook.action {
        shell == shell_name
    } else {
        true
    }
}

/// The environment a hook starts from, before its own `MISE_*` variables.
async fn base_hook_env(config: &Arc<Config>, ts: &Toolset, hook: Hooks) -> Result<EnvMap> {
    let mut env = hook_config_env(config, ts, hook).await?;
    for (key, value) in crate::env::mise_env_for_child() {
        env.insert(key.to_string(), value);
    }
    crate::user_go::hand_on(&mut env, &Default::default());
    Ok(env)
}

/// The config's env and tools as a hook of this kind sees them.
async fn hook_config_env(config: &Arc<Config>, ts: &Toolset, hook: Hooks) -> Result<EnvMap> {
    match hook {
        // Preinstall hooks skip `tools=true` env directives since the tools
        // providing those env vars aren't installed yet (fixes #6162)
        Hooks::Preinstall => ts.full_env_without_tools(config).await,
        // Those directives can also need a version being removed. The cleanup must still
        // run, since there is no second chance at it.
        Hooks::Preuninstall | Hooks::Postuninstall => match ts.full_env(config).await {
            Ok(env) => Ok(env),
            Err(err) => {
                warn!("running {hook} hook without `tools = true` env: {err:#}");
                let mut env = ts.full_env_without_tools(config).await?;
                // A `mise` the hook starts, as a task hook does, would fail on them too.
                env.insert(SKIP_TOOLS_ENV_ENV.to_string(), "1".to_string());
                // The cache does not know about the entries left out.
                env.insert("MISE_ENV_CACHE".to_string(), "0".to_string());
                Ok(env)
            }
        },
        _ => ts.full_env(config).await,
    }
}

async fn execute(
    config: &Arc<Config>,
    ts: &Toolset,
    config_root: &Path,
    project_root: &Path,
    hook: &Hook,
    tools: Option<HookTools<'_>>,
) -> Result<()> {
    let HookAction::Run {
        shell,
        legacy_script,
        ignored_shell,
        ..
    } = &hook.action
    else {
        return Ok(());
    };
    if *legacy_script {
        deprecated_at!(
            "2026.9.0",
            "2027.3.0",
            "hook_script_table_spawned_run",
            "hook tables using `script` or `scripts` for spawned commands are deprecated. Use `run` instead."
        );
    }
    if ignored_shell.is_some() && !matches!(hook.hook, Hooks::Enter | Hooks::Leave | Hooks::Cd) {
        let hook_name = hook.hook.to_string().to_lowercase();
        warn!(
            "`shell` is ignored for {} hooks that use `script`/`scripts`; use `run = ...` with `shell = \"bash -c\"` to choose an inline shell command.",
            hook_name
        );
    }
    let Some(run) = hook.action.run_for_current_platform() else {
        return Ok(());
    };
    let direct_enabled = shell.is_none() && Settings::get().implicit_inline_shell();
    let mut shell = shell
        .as_ref()
        .map(|shell| crate::path::split_shell_command(shell))
        .transpose()?
        .unwrap_or(Settings::get().default_inline_shell()?);
    Settings::get().maybe_no_profile(&mut shell);

    let mut env = base_hook_env(config, ts, hook.hook).await?;

    // `run` was rendered once, when the hook was loaded from its config file.
    // Do not render it again: what that pass substituted (cwd, env values,
    // exec() output) is data, and template syntax in it must not be evaluated.
    let args = shell
        .iter()
        .skip(1)
        .map(|s| s.as_str())
        .chain(once(run))
        .collect_vec();
    if let Some(cwd) = dirs::CWD.as_ref() {
        env.insert(
            "MISE_ORIGINAL_CWD".to_string(),
            cwd.to_string_lossy().to_string(),
        );
    }
    env.insert(
        "MISE_PROJECT_ROOT".to_string(),
        project_root.to_string_lossy().to_string(),
    );
    if let Some((Some(old), _new)) = hook_env::dir_change() {
        env.insert(
            "MISE_PREVIOUS_DIR".to_string(),
            old.to_string_lossy().to_string(),
        );
    }
    if let Some((name, json)) = tools.and_then(HookTools::env_var) {
        env.insert(name.to_string(), json);
    }
    env.insert(
        "MISE_CONFIG_ROOT".to_string(),
        config_root.to_string_lossy().to_string(),
    );
    // Prevent recursive hook execution (e.g. hook runs `mise run` which spawns
    // a shell that activates mise and re-triggers hooks)
    env.insert("MISE_NO_HOOKS".to_string(), "1".to_string());
    env.insert(
        crate::secrets::DENIED_MARKER.to_string(),
        "hook".to_string(),
    );

    // On Windows, when the hook shell is cmd.exe, the rendered command must be
    // passed to cmd *verbatim*. Going through std/duct's MSVCRT-style quoting
    // would escape inner `"` as `\"`, which cmd.exe does not understand, so a
    // hook like `python -c "import x"` is mangled. Unlike tasks, hooks have no
    // `usage`/shebang/file-based escape hatch, so this is the only fix. duct
    // can't emit raw args, so spawn std Command directly with raw command-line
    // args (wrapped in one outer quote pair + `/s`), forwarding stdout to stderr
    // to match the duct path's `stdout_to_stderr()`. See discussion #9355.
    #[cfg(windows)]
    {
        let runs_command = shell
            .iter()
            .skip(1)
            .any(|f| f.eq_ignore_ascii_case("/c") || f.eq_ignore_ascii_case("/k"));
        if crate::path::is_cmd_shell_program(Path::new(&shell[0])) && runs_command {
            use std::os::windows::io::AsHandle;
            use std::os::windows::process::CommandExt;
            let cmd_args = crate::path::cmd_verbatim_args(&shell[1..], run, &[]);
            trace!("hook (cmd verbatim): {} {}", shell[0], cmd_args.join(" "));
            let mut c = std::process::Command::new(&shell[0]);
            for a in &cmd_args {
                c.raw_arg(a);
            }
            c.env_clear();
            c.envs(env.iter());
            if let Some(cwd) = hook_cwd(hook, project_root) {
                c.current_dir(cwd);
            }
            // Send the hook's stdout to mise's stderr (matching the duct
            // `stdout_to_stderr()` the non-cmd path uses) by handing the child a
            // clone of our stderr handle. Redirecting the descriptor directly —
            // rather than piping through a reader thread — means a hook that
            // spawns a background child holding the write end can't block us
            // waiting for pipe EOF, and stdout/stderr ordering is preserved.
            c.stdout(std::io::stderr().as_handle().try_clone_to_owned()?);
            let status = c.status()?;
            if !status.success() {
                jdx_err::bail!("hook command failed: {status}");
            }
            return Ok(());
        }
    }

    let cwd = hook_cwd(hook, project_root);
    let mut command = cmd(&shell[0], args).full_env(&env);
    if let Some(cwd) = cwd {
        command = command.dir(cwd);
    }
    crate::inline_command::optimize_expression(command, run, &env, cwd, direct_enabled)
        .stdout_to_stderr()
        .run()?;
    Ok(())
}

/// The working directory of a spawned hook. Install and uninstall hooks and a project's `enter` and `leave`
/// hooks run in the project root, so a relative path in the command names the project's own
/// file, not one in whichever directory the shell entered the project through or left it for.
/// `cd` hooks, which act on the directory just entered, and global hooks, which have no
/// project, keep the shell's directory.
fn hook_cwd<'a>(hook: &Hook, project_root: &'a Path) -> Option<&'a Path> {
    match hook.hook {
        Hooks::Preinstall | Hooks::Postinstall | Hooks::Preuninstall | Hooks::Postuninstall => {
            Some(project_root)
        }
        Hooks::Enter | Hooks::Leave if !hook.global => Some(project_root),
        _ => None,
    }
}

async fn execute_task(
    config: &Arc<Config>,
    ts: &Toolset,
    roots: HookRoots<'_>,
    hook: &Hook,
    task_name: &str,
    tools: Option<HookTools<'_>>,
) -> Result<()> {
    let HookRoots {
        config: config_root,
        project: project_root,
    } = roots;
    let mise_bin = crate::shims::running_mise_bin();

    let mut env = base_hook_env(config, ts, hook.hook).await?;
    if let Some(cwd) = dirs::CWD.as_ref() {
        env.insert(
            "MISE_ORIGINAL_CWD".to_string(),
            cwd.to_string_lossy().to_string(),
        );
    }
    env.insert(
        "MISE_PROJECT_ROOT".to_string(),
        project_root.to_string_lossy().to_string(),
    );
    env.insert(
        "MISE_CONFIG_ROOT".to_string(),
        config_root.to_string_lossy().to_string(),
    );
    if let Some((Some(old), _new)) = hook_env::dir_change() {
        env.insert(
            "MISE_PREVIOUS_DIR".to_string(),
            old.to_string_lossy().to_string(),
        );
    }
    if let Some((name, json)) = tools.and_then(HookTools::env_var) {
        env.insert(name.to_string(), json);
    }
    env.insert("MISE_NO_HOOKS".to_string(), "1".to_string());
    env.insert(
        crate::secrets::DENIED_MARKER.to_string(),
        "hook".to_string(),
    );
    // Nobody typed this `mise run`: it runs because of a `cd` or an install. Unlike a typed
    // one, it must not trust the config it loads, so untrusted config fails it instead.
    env.insert(
        config_file::REQUIRE_EXPLICIT_TRUST_ENV.to_string(),
        config_file::child_trust_marker().to_string(),
    );

    cmd(
        mise_bin,
        task_hook_args(roots.task_root(hook), hook.hook, task_name),
    )
    .stdout_to_stderr()
    .full_env(env)
    .run()?;
    Ok(())
}

fn task_hook_args(root: &Path, hook: Hooks, task_name: &str) -> Vec<String> {
    let mut args = vec![
        "--cd".to_string(),
        root.to_string_lossy().into_owned(),
        "run".to_string(),
    ];
    // Before an install the tools are not there yet, and around a removal installing the
    // missing ones would put back what is being removed.
    if matches!(
        hook,
        Hooks::Preinstall | Hooks::Preuninstall | Hooks::Postuninstall
    ) {
        args.push("--skip-tools".to_string());
    }
    args.push(task_name.to_string());
    args
}

/// The script of a `shell = ...` hook, marked for the length of its run so a `mise run`
/// inside it refuses task secrets. Nothing is added when another launcher's mark is already
/// set: a nested hook-env keeps the outer mark, and the outer unset still runs.
fn shell_hook_script(shell: Option<&dyn Shell>, script: &str, marker_free: bool) -> String {
    let mark = shell.filter(|_| marker_free);
    let mut out = String::new();
    if let Some(shell) = mark {
        out.push_str(&shell.set_env(
            crate::secrets::DENIED_MARKER,
            crate::secrets::SecretsDenied::ShellHook.marker(),
        ));
        out.push('\n');
    }
    out.push_str(script);
    out.push('\n');
    if let Some(shell) = mark {
        out.push_str(&shell.unset_env(crate::secrets::DENIED_MARKER));
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn shell_hook_script_marks_only_when_unmarked() {
        let bash = crate::shell::get_shell(Some(crate::shell::ShellType::Bash)).unwrap();
        let bash = &*bash;
        let marked = super::shell_hook_script(Some(bash), "echo hi", true);
        assert!(marked.contains("__MISE_SECRETS_DENIED"), "{marked}");
        assert!(marked.contains("shell_hook"), "{marked}");
        assert!(marked.contains("unset __MISE_SECRETS_DENIED"), "{marked}");
        assert_eq!(
            super::shell_hook_script(Some(bash), "echo hi", false),
            "echo hi\n"
        );
        assert_eq!(super::shell_hook_script(None, "echo hi", true), "echo hi\n");
    }

    use super::*;
    use crate::args::{BackendArg, BackendResolution};
    use crate::toolset::{ToolRequest, ToolSource};
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct TestHook {
        hook: HookDef,
    }

    fn opencodex_tool_version(version: &str, installs_path: &Path) -> ToolVersion {
        let mut backend = BackendArg::new_raw(
            "opencodex".into(),
            Some("npm:@bitkyc08/opencodex".into()),
            "@bitkyc08/opencodex".into(),
            None,
            BackendResolution::new(true),
        );
        backend.set_installs_path(installs_path.to_path_buf());
        let request = ToolRequest::new(Arc::new(backend), "latest", ToolSource::Argument).unwrap();
        ToolVersion::new(request, version.into())
    }

    #[test]
    fn installed_tool_info_serializes_opaque_versions_and_exact_paths() {
        let installs_path = Path::new("/tmp/data with spaces/installs/opencodex");
        let tool_version = opencodex_tool_version("preview/channel@build+7", installs_path);
        let info = InstalledToolInfo::from(&tool_version);
        let expected_install_path = installs_path
            .join("preview-channel@build+7")
            .to_string_lossy()
            .into_owned();

        assert_eq!(
            serde_json::to_value(info).unwrap(),
            serde_json::json!({
                "name": "opencodex",
                "version": "preview/channel@build+7",
                "requested_version": "latest",
                "backend": "npm:@bitkyc08/opencodex",
                "install_path": expected_install_path,
            })
        );
    }

    #[test]
    fn hook_backend_identifiers_remove_url_credentials() {
        assert_eq!(
            hook_backend_identifier(
                "http:https://build:secret@example.com/tools/archive.tgz?token=secret#bin"
            ),
            "http:https://example.com/tools/archive.tgz"
        );
        assert_eq!(
            hook_backend_identifier(
                "asdf:ssh://git:secret@gitlab.dev/org/plugin.git?token=secret#ref"
            ),
            "asdf:ssh://git@gitlab.dev/org/plugin.git"
        );
        assert_eq!(
            hook_backend_identifier("npm:@bitkyc08/opencodex"),
            "npm:@bitkyc08/opencodex"
        );
    }

    #[test]
    fn installed_tool_info_preserves_windows_path_spelling() {
        let install_path = PathBuf::from(r"C:\Data Root\mise\installs\opencodex\2.59.0");
        let mut tool_version = opencodex_tool_version("2.59.0", Path::new("unused"));
        tool_version.install_path = Some(install_path);
        let info = InstalledToolInfo::from(&tool_version);

        assert_eq!(
            serde_json::to_value(info).unwrap()["install_path"],
            r"C:\Data Root\mise\installs\opencodex\2.59.0"
        );
    }

    #[test]
    fn preinstall_task_skips_tool_installation() {
        assert_eq!(
            task_hook_args(Path::new("project"), Hooks::Preinstall, "credentials"),
            ["--cd", "project", "run", "--skip-tools", "credentials"]
        );
    }

    #[test]
    fn other_task_hooks_keep_normal_tool_handling() {
        for hook in [Hooks::Enter, Hooks::Leave, Hooks::Cd, Hooks::Postinstall] {
            assert_eq!(
                task_hook_args(Path::new("project"), hook, "setup"),
                ["--cd", "project", "run", "setup"]
            );
        }
    }

    #[test]
    fn run_table_supports_run_windows() {
        let parsed: TestHook = toml::from_str(
            r#"
            hook = { run = "echo unix", run_windows = "echo windows", shell = "bash -c" }
            "#,
        )
        .unwrap();
        let hooks = hooks_from_def(parsed.hook, Hooks::Postinstall);

        assert_eq!(hooks.len(), 1);
        match &hooks[0].action {
            HookAction::Run {
                run,
                run_windows,
                shell,
                ..
            } => {
                assert_eq!(run.as_deref(), Some("echo unix"));
                assert_eq!(run_windows.as_deref(), Some("echo windows"));
                assert_eq!(shell.as_deref(), Some("bash -c"));
            }
            action => panic!("expected run hook, got {action:?}"),
        }
    }

    #[test]
    fn three_string_array_is_parsed_as_three_hooks() {
        let parsed: TestHook = toml::from_str(
            r#"
            hook = ["echo ONE", "echo TWO", "echo THREE"]
            "#,
        )
        .unwrap();
        let hooks = hooks_from_def(parsed.hook, Hooks::Postinstall);

        assert_eq!(hooks.len(), 3);
        let runs = hooks
            .into_iter()
            .map(|hook| match hook.action {
                HookAction::Run { run, .. } => run,
                action => panic!("expected run hook, got {action:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            runs,
            [
                Some("echo ONE".into()),
                Some("echo TWO".into()),
                Some("echo THREE".into())
            ]
        );
    }

    #[test]
    fn hook_tables_reject_unknown_fields() {
        for input in [
            r#"hook = { script = "echo script", typo = true }"#,
            r#"hook = { scripts = ["echo scripts"], typo = true }"#,
            r#"hook = { task = "build", typo = true }"#,
        ] {
            assert!(
                toml::from_str::<TestHook>(input).is_err(),
                "unexpectedly accepted {input}"
            );
        }
    }

    #[test]
    fn hook_tables_reject_mixed_actions() {
        for input in [
            r#"hook = { run = "echo run", script = "echo script" }"#,
            r#"hook = { run = "echo run", task = "build" }"#,
            r#"hook = { script = "echo script", scripts = ["echo scripts"] }"#,
            r#"hook = { script = "echo script", task = "build" }"#,
            r#"hook = { scripts = ["echo scripts"], task = "build" }"#,
        ] {
            assert!(
                toml::from_str::<TestHook>(input).is_err(),
                "unexpectedly accepted {input}"
            );
        }
    }

    #[test]
    fn hook_arrays_reject_nested_arrays() {
        assert!(
            toml::from_str::<TestHook>(
                r#"hook = ["echo first", { task = "build" }, { run = "echo last" }]"#
            )
            .is_ok(),
            "flat mixed array should be accepted"
        );

        for input in [
            r#"hook = [["echo nested"]]"#,
            r#"hook = ["echo first", [{ task = "build" }]]"#,
        ] {
            assert!(
                toml::from_str::<TestHook>(input).is_err(),
                "unexpectedly accepted {input}"
            );
        }
    }

    #[test]
    fn scripts_tables_are_legacy_only_when_spawned() {
        let spawned = hooks_from_def(
            HookDef::One(HookDefItem::ScriptsTable {
                scripts: vec!["echo one".into(), "echo two".into()],
                shell: None,
            }),
            Hooks::Postinstall,
        );
        assert!(matches!(
            &spawned[0].action,
            HookAction::Run {
                legacy_script: true,
                ..
            }
        ));

        let current_shell = hooks_from_def(
            HookDef::One(HookDefItem::ScriptsTable {
                scripts: vec!["echo one".into(), "echo two".into()],
                shell: Some("bash".into()),
            }),
            Hooks::Enter,
        );
        assert!(matches!(
            &current_shell[0].action,
            HookAction::CurrentShell { .. }
        ));
    }

    #[test]
    fn inline_command_display_preserves_argv_boundaries() {
        let shell = vec!["/path with spaces/bash".to_string(), "-c".to_string()];
        let display = display_inline_command(&shell, "echo hello world");

        assert_eq!(
            shell_words::split(&display).unwrap(),
            vec![
                "/path with spaces/bash".to_string(),
                "-c".to_string(),
                "echo hello world".to_string(),
            ]
        );
    }
}
