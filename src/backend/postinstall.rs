//! Running a tool's `postinstall` hook, and the state its runs share.

use std::path::Path;
use std::sync::{
    Arc, LazyLock,
    atomic::{AtomicU64, Ordering},
};
use tokio::sync::Mutex as TokioMutex;

use super::Backend;
use super::path_entries::retain_path_entries;
use super::static_helpers::install_tera;
use crate::cmd::CmdLineRunner;
use crate::config::config_file::config_root;
use crate::config::{Config, Settings, SettingsExt, global_config_path};
use crate::env;
use crate::install_context::InstallContext;
use crate::path_env::PathEnv;
use crate::tera::{contains_template_syntax, render_str};
use crate::toolset::{ResolveOptions, ToolVersion, ToolsetBuilder, install_state};
use indexmap::IndexMap;
use jdx_err::{Result, err};

/// Whether this mise was started by a postinstall hook, which is told the
/// installation it belongs to. Read once: mise sets the variable on the hook's
/// process, never on its own, and the installed check asks several times per
/// tool.
pub(super) static IN_POSTINSTALL_HOOK: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os("MISE_TOOL_INSTALL_PATH").is_some());

/// A postinstall hook may invoke mise for the exact installation it is
/// finishing. That process is entitled to use the path supplied by its parent,
/// even though the generic incomplete marker remains in place until the hook
/// succeeds. Other processes never receive this environment, so they keep
/// treating the install as incomplete. The hook's token must also still be the
/// current one: a process the hook left running inherits the environment, but
/// once that hook ends (or another install retries the version), the half-done
/// version is not its to use.
pub(crate) fn is_active_postinstall_install(tv: &ToolVersion, install_path: &Path) -> bool {
    std::env::var_os("MISE_TOOL_INSTALL_PATH")
        .as_deref()
        .is_some_and(|path| Path::new(path) == install_path)
        && std::env::var("MISE_TOOL_NAME").ok().as_deref() == Some(tv.ba().short.as_str())
        && std::env::var(env::MISE_TOOL_VERSION_ENV_VAR)
            .ok()
            .as_deref()
            == Some(tv.version.as_str())
        && std::env::var(POSTINSTALL_TOKEN_ENV).is_ok_and(|token| {
            install_state::PostinstallToken::matches(tv.ba(), &tv.state_key(), &token)
        })
}

/// The token a tool-level postinstall hook receives; see
/// [`install_state::PostinstallToken`].
const POSTINSTALL_TOKEN_ENV: &str = "MISE_TOOL_INSTALL_TOKEN";

/// The config `[env]` a tool's `postinstall` hook runs with.
///
/// A hook has to see an env input that a hook before it changed, which rules out
/// the process-wide memo behind [`Config::env`]. Resolving unconditionally for
/// every hook goes too far the other way: it re-runs each executable directive —
/// an `_.source` script, an `exec()` value — once per hook, and with parallel
/// installs runs them against each other at the same time.
///
/// So one resolution is shared by every hook that starts without a hook having
/// completed in between, and two never resolve at once. A completed hook is the
/// only thing during an install that can change an env input, so this is as few
/// resolutions as freshness allows.
struct SharedHookEnv {
    /// What [`POSTINSTALL_ENV_GENERATION`] read when this was resolved. A hook
    /// completing since then makes it stale.
    generation: u64,
    env: IndexMap<String, String>,
}

static POSTINSTALL_ENV: LazyLock<TokioMutex<Option<SharedHookEnv>>> =
    LazyLock::new(Default::default);
static POSTINSTALL_ENV_GENERATION: AtomicU64 = AtomicU64::new(0);

async fn postinstall_config_env(config: &Arc<Config>) -> Result<IndexMap<String, String>> {
    let mut shared = POSTINSTALL_ENV.lock().await;
    let generation = POSTINSTALL_ENV_GENERATION.load(Ordering::SeqCst);
    if let Some(shared) = shared.as_ref()
        && shared.generation == generation
    {
        return Ok(shared.env.clone());
    }
    let env = config.env_uncached().await?;
    *shared = Some(SharedHookEnv {
        generation,
        env: env.clone(),
    });
    Ok(env)
}

/// The config of another project that the hooks taken from its file run with, its env resolved
/// since the last hook completed. Shared as [`SharedHookEnv`] is, and for the same reasons.
struct SharedHookProject {
    generation: u64,
    /// What `config` was made from: [`crate::toolset::Toolset::hook_view`].
    view: Arc<Config>,
    config: Arc<Config>,
}

static POSTINSTALL_PROJECT: LazyLock<TokioMutex<Option<SharedHookProject>>> =
    LazyLock::new(Default::default);

/// `ctx` as it is when the hook's own project installs the tool: with the config, tools and
/// install dependencies of that project. `mise use --path` can take a hook from the file of a
/// project other than the current directory's, whose env and tools are not for that hook.
async fn project_context(ctx: &InstallContext, view: &Arc<Config>) -> Result<Box<InstallContext>> {
    let config = {
        let mut shared = POSTINSTALL_PROJECT.lock().await;
        let generation = POSTINSTALL_ENV_GENERATION.load(Ordering::SeqCst);
        match shared.as_ref() {
            Some(shared) if shared.generation == generation && Arc::ptr_eq(&shared.view, view) => {
                shared.config.clone()
            }
            _ => {
                // From the config of the last hook, whose env stands if it no longer resolves.
                let last = shared
                    .as_ref()
                    .filter(|shared| Arc::ptr_eq(&shared.view, view))
                    .map_or(view, |shared| &shared.config);
                let config = last.for_hook().await?;
                *shared = Some(SharedHookProject {
                    generation,
                    view: view.clone(),
                    config: config.clone(),
                });
                config
            }
        }
    };
    // Offline, as install dependencies resolve: a tool that is not installed has no path to
    // give the hook anyway.
    let ts = ToolsetBuilder::new()
        .with_resolve_options(ResolveOptions {
            offline: true,
            ..Default::default()
        })
        .skipping_unrenderable()
        .build(&config)
        .await?;
    Ok(Box::new(InstallContext {
        config,
        ts: Arc::new(ts),
        pr: ctx.pr.clone(),
        force: ctx.force,
        dry_run: ctx.dry_run,
        explicit_yes: ctx.explicit_yes,
        locked: ctx.locked,
        verify: ctx.verify,
        before_date: ctx.before_date,
        keep_unless_replaced: ctx.keep_unless_replaced,
        dependency_override: ctx.dependency_override.clone(),
        named_tool_dirs: Default::default(),
        dependency_context: Default::default(),
    }))
}

/// Drop the shared resolution. Called after every hook, which may have changed a
/// file or command output an `[env]` value reads, and on [`reset`], where the
/// config it was resolved from is gone.
pub(super) fn invalidate_postinstall_env() {
    POSTINSTALL_ENV_GENERATION.fetch_add(1, Ordering::SeqCst);
}

/// The default [`Backend::run_postinstall_hook`]: runs a tool's `postinstall` script
/// against the version just installed.
pub(super) async fn run_postinstall_hook<B: Backend + ?Sized>(
    backend: &B,
    ctx: &InstallContext,
    tv: &ToolVersion,
    script: &str,
) -> jdx_err::Result<()> {
    // Resolve the hook against the exact version just installed (locked) rather
    // than the request's runtime symlink: for a fuzzy request (e.g. `version = "3"`)
    // the runtime symlink (installs/python/3) still points at the previous version
    // until all installs finish and symlinks are rebuilt. Without this, both the
    // hook's env (exec_env, e.g. a backend deriving PYTHONHOME/JAVA_HOME from
    // runtime_path()) and its PATH (list_bin_paths, e.g. `pip`) would resolve to a
    // stale install (#10347).
    let tv_exact = tv.clone().with_locked();
    let project_ctx = match ctx.ts.hook_view(tv.ba()) {
        Some(view) => Some(Box::pin(project_context(ctx, view)).await?),
        None => None,
    };
    let ctx = project_ctx.as_deref().unwrap_or(ctx);

    // Get pre-tools environment variables from config
    let mut env_vars = backend.exec_env(&ctx.config, &ctx.ts, &tv_exact).await?;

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
    let config_env = match &project_ctx {
        Some(ctx) => ctx.config.env().await,
        None => postinstall_config_env(&ctx.config).await,
    };
    match config_env {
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

    // A nested mise keeps the environments selected here, whatever `[env]` says.
    // `install_env` names this tool, so it still wins.
    let install_env = tv.install_env();
    for (key, value) in env::mise_env_for_child() {
        if !install_env.contains_key(key) {
            env_vars.insert(key.to_string(), value);
        }
    }

    // Use the backend's list_bin_paths to get the correct binary directories
    // instead of hardcoding install_path/bin, which may not match the actual
    // binary location for backends like aqua.
    let mut bin_paths = backend.list_bin_paths(&ctx.config, &tv_exact).await?;
    retain_path_entries(&tv_exact, &mut bin_paths);
    // A later install's hook finds a command it adds at the root: the links in
    // mise's generated `.mise-bins` are made after it runs.
    // Only for a directory mise made: the marker alone could come from the artifact.
    let install_path = tv_exact.install_path();
    if crate::install_tree::generated_bins_in(&install_path) {
        bin_paths.insert(0, tv_exact.runtime_path());
    }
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
        let mut tera = install_tera(dir);
        render_str(&mut tera, script, tera_ctx)?
    } else {
        script.to_string()
    };

    let shell = Settings::get().default_inline_shell()?;
    let (program, shell_args) = shell.split_first().ok_or_else(|| {
        err!(
            "default inline shell is empty; check unix_default_inline_shell_args / windows_default_inline_shell_args"
        )
    })?;

    let token = install_state::PostinstallToken::start(tv.ba(), &tv.state_key())?;
    let mut runner = CmdLineRunner::new(program);
    if project_ctx.is_some() {
        // An activated shell has set the env of the current directory's config in this process.
        let base_env = ctx.config.base_env();
        for (key, _) in env::vars_safe() {
            if !base_env.contains_key(&key) {
                runner = runner.env_remove(key);
            }
        }
        runner = runner.envs(base_env);
    }
    let mut runner = runner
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
