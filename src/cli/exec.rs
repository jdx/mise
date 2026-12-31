use std::collections::BTreeMap;
use std::ffi::OsString;
use std::sync::Arc;

use duct::IntoExecutablePath;
use itertools::Itertools;
#[cfg(not(any(test, windows)))]
use jdx_err::{Result, bail};
#[cfg(any(test, windows))]
use jdx_err::{Result, err};

use crate::args::ToolArg;
use crate::cli::flake_args::{self, FlakeArgs, FlakeLayer};
#[cfg(test)]
use crate::cmd;
#[cfg(all(windows, not(test)))]
use crate::config::SettingsExt;
use crate::config::{Config, Settings};
use crate::deps::{DepsEngine, DepsOptions};
use crate::env;
use crate::env_diff::EnvDiff;
use crate::sandbox::SandboxConfig;
use crate::toolset::env_cache::CachedEnv;
use crate::toolset::{InstallOptions, ResolveOptions, ToolVersion, Toolset, ToolsetBuilder};

/// Run a command with mise's tools and environment
///
/// Run `mise exec -- node --version` in a project that declares Node to
/// print its selected version. The command gets the project's tools and
/// `[env]` values even if you haven't activated mise. Your shell keeps
/// its current environment.
///
/// TOOL@VERSION arguments add tools or override the configured version of that
/// tool only: with `node = "24"` in mise.toml, `mise exec python@3.13 -- python -V`
/// still has node 24 on PATH.
///
/// Put the command after `--`, or pass a shell command string with `-c`. Missing
/// tools are installed first unless the `exec_auto_install` or `auto_install`
/// setting is off; when you name tools, only those are installed. The --allow-* and
/// --deny-* flags sandbox the command; see https://mise.jdx.dev/sandboxing.html.
///
/// By default, `PATH` entries that come before mise's shims directory stay ahead of mise's
/// tool directories in the command's environment. `mise exec -- node` looks the
/// program up with mise's tools first, but a child that searches `PATH` itself,
/// such as `/usr/bin/env node` or a `-c` command, finds those entries first. Set
/// `activate_aggressive` to put mise's tool directories first for that run.
#[derive(Debug, usage_rs::Args)]
#[usage(
    visible_alias = "x",
    verbatim_doc_comment,
    example("mise exec node@24 -- node ./app.js", help = "Run app.js with node 24"),
    example(
        r###"mise x node@24 python@3.13 -c "node -v && python -V""###,
        help = "Run a shell command string"
    ),
    example(
        "mise x -C ~/work/api -- npm test",
        help = "Run in another project's directory"
    ),
    example(
        "mise x --deny-net -- npm run build",
        help = "Run without network access"
    ),
    example(
        "mise x --secrets GH_TOKEN -- gh release list",
        help = "[experimental] Pass one secret from the project's secrets source"
    )
)]
pub(crate) struct Exec {
    /// Tools to add or override, such as `node@24 python@3.13`
    #[usage(value_name = "TOOL@VERSION")]
    pub tool: Vec<ToolArg>,

    /// Executable and arguments to run directly, after `--`
    #[usage(conflicts = "c", required_unless = "c", double_dash = "required")]
    pub command: Option<Vec<String>>,

    /// Command string to run through a shell (supports pipes and redirection)
    #[usage(short, long = "command", value_hint = usage_rs::ValueHint::CommandString, conflicts = "command")]
    pub c: Option<String>,

    /// How many tools to install in parallel; defaults to the `jobs` setting
    ///
    /// Values below 1 are treated as 1.
    #[usage(long, short, env = "MISE_JOBS", verbatim_doc_comment)]
    pub jobs: Option<usize>,

    /// Pass only VAR through from the environment (implies --deny-env)
    ///
    /// Supports wildcards, such as --allow-env='MYAPP_*'.
    #[usage(long, value_name = "VAR", verbatim_doc_comment)]
    pub allow_env: Vec<String>,

    /// Allow network access only to HOST (not supported on any platform)
    ///
    /// Per-host filtering does not work: Linux and macOS exit with an error,
    /// and Windows runs the command without network restrictions. See
    /// https://mise.jdx.dev/sandboxing.html#access-to-particular-hosts
    #[usage(long, value_name = "HOST", verbatim_doc_comment)]
    pub allow_net: Vec<String>,

    /// Allow outbound TCP connections to PORT on any IP address (Linux 6.7 or later)
    ///
    /// Blocks TCP connections to other ports and creation of other IP sockets.
    /// Repeat to allow multiple ports. Conflicts with --deny-net and --deny-all.
    #[usage(long, value_name = "PORT", verbatim_doc_comment)]
    pub allow_connect_port: Vec<std::num::NonZeroU16>,

    /// Allow reads from PATH (implies --deny-read for everything else)
    #[usage(long, value_name = "PATH", verbatim_doc_comment)]
    pub allow_read: Vec<std::path::PathBuf>,

    /// Allow writes to PATH (implies --deny-write for everything else)
    #[usage(long, value_name = "PATH", verbatim_doc_comment)]
    pub allow_write: Vec<std::path::PathBuf>,

    /// Allow connections to the Unix socket at PATH, or to every socket under it if PATH is a directory (implies --deny-unix for every other socket)
    ///
    /// Abstract sockets created inside the sandbox stay reachable. Linux 7.1 or later only.
    #[usage(long, value_name = "PATH", verbatim_doc_comment)]
    pub allow_unix: Vec<std::path::PathBuf>,

    /// Block reads, writes, network, and env vars
    #[usage(long, verbatim_doc_comment)]
    pub deny_all: bool,

    /// Block env var inheritance except PATH, HOME, USER, SHELL, TERM, COLORTERM, LANG
    ///
    /// On Windows it also keeps the variables programs need to start, such as
    /// SystemRoot and TEMP.
    #[usage(long, verbatim_doc_comment)]
    pub deny_env: bool,

    /// Block all network access
    #[usage(long, verbatim_doc_comment)]
    pub deny_net: bool,

    /// Block filesystem reads (system libs and tool dirs still accessible)
    #[usage(long, verbatim_doc_comment)]
    pub deny_read: bool,

    /// Block filesystem writes except temporary and device paths (/tmp, /dev)
    #[usage(long, verbatim_doc_comment)]
    pub deny_write: bool,

    /// Block connections to Unix sockets outside the sandbox (Linux 7.1 or later)
    #[usage(long, verbatim_doc_comment)]
    pub deny_unix: bool,

    /// Bypass the environment cache and recompute the environment
    #[usage(long)]
    pub fresh_env: bool,

    /// Skip automatic dependency preparation
    #[usage(long)]
    pub no_deps: bool,

    /// Connect install commands directly to the terminal; implies --jobs=1
    #[usage(long, overrides = "jobs")]
    pub raw: bool,

    /// [experimental] Give the command these secrets (comma-separated); by default it gets none
    #[usage(long, value_name = "SECRET", delimiter = ',', verbatim_doc_comment)]
    pub secrets: Vec<String>,

    /// [experimental] Give the command every secret the project can inject, except file secrets
    #[usage(long, conflicts = "secrets", verbatim_doc_comment)]
    pub secrets_all: bool,

    #[usage(flatten)]
    pub flake: FlakeArgs,

    /// A native shim is completing a word, which installs nothing. Set before a
    /// command wrapper rewrites `command`, which moves the completion arguments.
    #[usage(skip)]
    pub native_shim_completion: bool,
}

impl Exec {
    #[async_backtrace::framed]
    pub async fn run(mut self) -> jdx_err::Result<()> {
        self.flake.check_next_word()?;

        // Temporarily unset cache key to force fresh env computation
        if self.fresh_env {
            env::reset_env_cache_key();
        }

        let mut config = Config::get().await?;

        // Check if any tool arg explicitly specified @latest
        // If so, resolve to the actual latest version from the registry (not just latest installed).
        // Configured tools still resolve from installed versions and the lockfile.
        let has_explicit_latest = self
            .tool
            .iter()
            .any(|t| t.tvr.as_ref().is_some_and(|tvr| tvr.version() == "latest"));

        let resolve_options = if has_explicit_latest {
            ResolveOptions {
                latest_versions: true,
                latest_versions_for_arguments_only: true,
                use_locked_version: false,
                // `require_lock_entries` reports what the lockfile lacks.
                ..ResolveOptions::without_lockfile_warnings()
            }
        } else {
            ResolveOptions::without_lockfile_warnings()
        };

        // A native Windows shim runs `mise x -- <name>` in place of `handle_shim`, which also
        // resolves the tools of the task that ran it, such as a task-only command wrapper.
        let shim_task_tools =
            if self.tool.is_empty() && env::MISE_SHIM_PATH.read().unwrap().is_some() {
                crate::shims::task_tool_args_from_env()?
            } else {
                vec![]
            };
        let tool_args = if shim_task_tools.is_empty() {
            &self.tool
        } else {
            &shim_task_tools
        };
        // A named tool the config scopes to another platform with `os` must not reach the backend.
        // Read the config files, not the merged set: an env var version replaces the entry.
        for ta in tool_args {
            let configured = config
                .config_files
                .values()
                .find_map(|cf| {
                    cf.to_tool_request_set()
                        .ok()?
                        .tools
                        .get(ta.ba.as_ref())
                        .cloned()
                })
                .unwrap_or_default();
            super::install::check_named_os(ta, configured)?;
        }
        let build = async |config: &Arc<Config>| {
            ToolsetBuilder::new()
                .with_args(tool_args)
                .with_default_to_latest(true)
                .with_resolve_options(resolve_options.clone())
                .with_deferred_lazy_resolution()
                .with_enclosing_task_tools()
                .build(config)
                .await
        };
        let mut ts = measure!("toolset", { build(&config).await? });
        // A due `auto_update` upgrades the command's tool before it runs, so
        // resolve again to launch the new version.
        if let Some(program) = self.update_target()
            && super::tool_update::update_before_launch(&config, &ts, program).await
        {
            config = Config::reset().await?;
            ts = build(&config).await?;
        }
        if env::MISE_SHIM_PATH.read().unwrap().is_some() {
            if let Some(command) = &self.command
                && !super::shim::is_native_shim_completion(command)
                && let Some(program) = command.first()
            {
                let name = crate::shims::command_name_without_exe_suffix(program);
                super::shim::require_lock_entries_for_command(&config, &ts, name).await?;
            }
        } else {
            // With tools on the command line, `mise x` installs only those, and so it
            // requires only those.
            ts.require_lock_entries(&config, |ba| {
                self.tool.is_empty() || self.tool.iter().any(|arg| arg.ba.as_ref() == ba)
            })?;
        }

        // The hook would run before the command with everything the command
        // gets, so it would receive the secrets granted to the command alone.
        jdx_err::ensure!(
            !(self.flake.hook && (self.secrets_all || !self.secrets.is_empty())),
            "--hook cannot be combined with --secrets or --secrets-all: the flake shell's hook \
             would receive the command's secrets"
        );
        // The sandbox does not grant the flake shell's inputs yet. Refused
        // before the flake asks for trust or approval, or stages anything.
        jdx_err::ensure!(
            !(self.sandbox_config().is_active() && self.flake.explicit(&config)),
            "--flake and MISE_FLAKE cannot be combined with sandbox restrictions yet"
        );
        if self.sandbox_config().is_active() && !self.flake.no_flake {
            if let Some(selection) = crate::flake::selection(&config) {
                crate::flake::left_out_of_sandbox("the command", &selection);
            }
            self.flake.no_flake = true;
        }
        // An explicit flake shell is the top layer of the environment, and the
        // project's is below its tools.
        let may_prepare = crate::flake::may_prepare(Settings::get().exec_auto_install);
        let layer = Box::pin(self.flake.prepare(&config, may_prepare)).await?;
        if let Some(layer) = &layer {
            flake_args::apply(layer, &mut ts);
        }

        self.native_shim_completion = self
            .command
            .as_deref()
            .is_some_and(super::shim::is_native_shim_completion);
        // A native Windows shim runs `mise x -- <name>` rather than mise as `<name>`, so its
        // command wrapper is applied here instead of by `handle_shim`.
        if self.tool.is_empty()
            && let Some(command) = self.command.as_mut()
            && let Some(wrapper_env) =
                super::shim::apply_native_shim_command_wrapper(&mut config, &mut ts, command)
                    .await?
        {
            return self
                .run_with_command_wrapper(config, ts, wrapper_env, layer)
                .await;
        }
        // A native shim gets what `which_shim` gives a shim that is mise itself: the tool that
        // provides the command. The user typed the tool's name, not `mise exec`, so
        // `run_with_context` leaves the config's other missing tools alone.
        if self.tool.is_empty()
            && let Some(command) = &self.command
        {
            super::shim::install_native_shim_command(&mut config, &mut ts, command).await?;
        }

        self.run_with_context(
            config,
            ts,
            resolve_options,
            has_explicit_latest,
            BTreeMap::new(),
            layer,
        )
        .await
    }

    /// Applies `shims.untrusted_config` when a shim runs this `mise x`. Called before any
    /// config loads.
    pub(crate) fn apply_native_shim_untrusted_config(&self) -> jdx_err::Result<()> {
        if env::MISE_SHIM_PATH.read().unwrap().is_none() {
            return Ok(());
        }
        let Some(command) = self.command.as_deref() else {
            return Ok(());
        };
        let Some(program) = command.first() else {
            return Ok(());
        };
        super::shim::apply_untrusted_config_setting(
            crate::shims::command_name_without_exe_suffix(program),
            command,
        )
    }

    /// The bare command name `mise x -- <cmd>` launches, which `auto_update`
    /// looks up to find the tool to update. Shell bodies and paths have none.
    fn update_target(&self) -> Option<&str> {
        if self.c.is_some() {
            return None;
        }
        let command = self.command.as_ref()?;
        let program = command.first()?;
        // A native Windows shim runs `mise x -- usage complete-word` for tab completion.
        let name = crate::shims::command_name_without_exe_suffix(program);
        (!program.contains(['/', '\\']) && !super::shim::is_offline_completion(name, command))
            .then_some(program.as_str())
    }

    /// Execute with a toolset that the shim path has already resolved while
    /// locating the delegated binary.
    pub(crate) async fn run_with_toolset(
        self,
        config: Arc<Config>,
        ts: Toolset,
        layer: Option<FlakeLayer>,
    ) -> jdx_err::Result<()> {
        self.run_with_context(
            config,
            ts,
            ResolveOptions::default(),
            false,
            BTreeMap::new(),
            layer,
        )
        .await
    }

    /// The sandbox from settings and CLI flags, before the environment.
    fn sandbox_config(&self) -> SandboxConfig {
        SandboxConfig::from_settings_and_cli(
            &Settings::get().sandbox,
            self.deny_all,
            SandboxConfig {
                deny_read: self.deny_read,
                deny_write: self.deny_write,
                deny_net: self.deny_net,
                deny_unix: self.deny_unix,
                deny_env: self.deny_env,
                deny_process: false,
                deny_temp_write: false,
                deny_temp_read: false,
                allow_read: self.allow_read.clone(),
                allow_write: self.allow_write.clone(),
                allow_list_dirs: vec![],
                allow_net: self.allow_net.clone(),
                allow_connect_port: self.allow_connect_port.clone(),
                allow_unix: self.allow_unix.clone(),
                allow_env: self.allow_env.clone(),
                pass_through_env: vec![],
                cache_env: vec![],
                symlinked_allow_paths: vec![],
            },
        )
    }

    pub(crate) async fn run_with_command_wrapper(
        self,
        config: Arc<Config>,
        ts: Toolset,
        wrapper_env: BTreeMap<String, String>,
        layer: Option<FlakeLayer>,
    ) -> jdx_err::Result<()> {
        self.run_with_context(
            config,
            ts,
            ResolveOptions::default(),
            false,
            wrapper_env,
            layer,
        )
        .await
    }

    async fn run_with_context(
        self,
        mut config: Arc<Config>,
        mut ts: Toolset,
        resolve_options: ResolveOptions,
        has_explicit_latest: bool,
        wrapper_env: BTreeMap<String, String>,
        layer: Option<FlakeLayer>,
    ) -> jdx_err::Result<()> {
        let opts = InstallOptions {
            force: false,
            jobs: self.jobs,
            raw: self.raw,
            // prevent installing things in shims by checking for tty
            // also don't autoinstall if at least 1 tool is specified
            // in that case the user probably just wants that one tool
            // a shim that is not mise itself runs `mise x -- <tool>` with only
            // `__MISE_SHIM_PATH` set: the user typed the tool's name, not `mise exec`
            missing_args_only: !self.tool.is_empty()
                || !Settings::get().exec_auto_install
                || *env::__MISE_SHIM
                || env::MISE_SHIM_PATH.read().unwrap().is_some(),
            skip_auto_install: !Settings::get().exec_auto_install || !Settings::get().auto_install,
            resolve_options,
            // Running a tool doesn't need the other missing lazy tools resolved after an install.
            after_install_resolve: ResolveOptions {
                defer_missing_lazy_tools: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let (_, mut missing) = measure!("install_arg_versions", {
            ts.install_missing_versions(&mut config, &opts).await?
        });

        // If we installed new versions for explicit @latest, re-resolve to pick up the installed versions
        if has_explicit_latest {
            ts.resolve_with_opts(&config, &opts.resolve_options).await?;
        }

        let (mut program, mut args) = parse_command(&env::SHELL, &self.command, &self.c);
        // Pitchfork leaves a daemon command it cannot render for us to finish.
        let pitchfork_context = std::env::var(PITCHFORK_TEMPLATE_CONTEXT_ENV).ok();
        if let Some(context) = &pitchfork_context {
            let ctx = pitchfork_tera_ctx(&config, &ts, context).await?;
            // On Windows pitchfork runs the command with `cmd /C`, which does not
            // read `quote`'s POSIX quoting.
            let mut tera = if crate::path::is_cmd_shell_program(std::path::Path::new(&program)) {
                crate::tera::get_tera_for_cmd(crate::dirs::CWD.as_deref())
            } else {
                crate::tera::get_tera(crate::dirs::CWD.as_deref())
            };
            for arg in std::iter::once(&mut program).chain(args.iter_mut()) {
                if arg.contains("{{") || arg.contains("{%") || arg.contains("{#") {
                    *arg = crate::tera::render_str(&mut tera, arg, &ctx)
                        .map_err(|err| jdx_err::err!("failed to render daemon command: {err:#}"))?;
                }
            }
        }

        // Running a lazy tool's command is what installs it, and `mise x -- <cmd>`
        // names that command directly. Install its provider here: program resolution
        // below deliberately looks past shim directories, so the bootstrap shim that
        // would otherwise do this never gets the chance.
        if ts.has_lazy_declarations()
            && !program.contains(['/', '\\'])
            && !self.native_shim_completion
            && ts.has_missing_lazy_bin_provider(&config, &program).await?
        {
            ts.install_missing_lazy_bin(&mut config, &program).await?;
            // The original list was computed before the command's lazy provider
            // was installed. Refresh it so a successful install is not reported
            // as missing below.
            missing = ts.list_missing_versions_for_install(&config).await;
        }
        if !opts.dry_run {
            crate::shims::ensure_static_shims(&config).await;
        }
        if ts.has_lazy_declarations()
            && !opts.dry_run
            && let Err(err) = crate::shims::ensure_lazy_shims(&missing).await
        {
            // Commands started by the child (a shell, a script) reach lazy tools
            // through their bootstrap shims, which a hand-edited declaration lacks.
            warn!("failed to create shims for lazy tools: {err:#}");
        }

        // A replay of this dispatch would not repeat the warning about a missing tool. A
        // missing lazy tool is the intended state until one of its commands runs.
        #[cfg(unix)]
        if missing
            .iter()
            .any(|tv| tv.request.options().lazy != Some(true))
        {
            super::shim::replay::disarm("a tool version is missing");
        }
        let warned = warn_if_command_falls_back(&config, &ts, &opts, &missing, &program).await?;
        // Those were just named; the generic notice below would repeat them.
        missing.retain(|tv| !warned.contains(tv));

        measure!("notify_if_versions_missing", {
            ts.notify_missing_versions(missing);
        });

        crate::shims::ensure_command_wrapper_shims(&config, &ts)?;

        // `configured_paths` is every directory mise puts ahead of the inherited PATH: `_.path`
        // entries, the uv venv, tool-added paths and tool bins. The caller's PATH may hold one
        // without mise's activation state (a scrubbed child of an activated shell), and it must
        // still beat another tool's bundled binary, such as the npm tool over Node's npm.
        let (mut env, env_remove, configured_paths) = measure!("env_with_path", {
            ts.env_before_certificates(&config).await?
        });
        env.extend(wrapper_env);
        // Only this command is for the supervisor's context. A `mise x` the daemon
        // runs itself must not render its arguments with it.
        let mut env_remove = env_remove;
        if pitchfork_context.is_some() {
            env.remove(PITCHFORK_TEMPLATE_CONTEXT_ENV);
            env_remove.insert(PITCHFORK_TEMPLATE_CONTEXT_ENV.to_string());
        }
        if !self.tool.is_empty() {
            // A dispatched shim reloads config in a new process. Preserve both
            // enclosing task overrides and these explicit exec overrides.
            let mut tools = crate::shims::task_tool_args_from_env()?;
            tools.retain(|tool| !self.tool.iter().any(|explicit| explicit.ba == tool.ba));
            tools.extend(self.tool.iter().cloned());
            if let Some(value) = crate::shims::task_tool_args_env(&tools)? {
                env.insert(crate::shims::TASK_TOOL_ARGS_ENV.into(), value);
            }
        }
        // Run auto-enabled deps steps (unless --no-deps or deps.auto = false)
        let mut fallbacks = ts.nixpkgs_fallbacks(&config);
        if !self.no_deps && Settings::get().deps.auto {
            let (mut env, mut env_remove) = (env.clone(), env_remove.clone());
            { fallbacks }.decide(&mut env, &mut env_remove);
            let engine = DepsEngine::new(&config)?;
            engine
                .run(DepsOptions {
                    auto_only: true, // Only run providers with auto=true
                    env,
                    env_remove,
                    ..Default::default()
                })
                .await?;
        }

        // A shim forwards a command in its caller's scope. Reapplying the
        // project group there would replace a task's own package selection.
        if !*env::IS_RUNNING_AS_SHIM && env::MISE_SHIM_PATH.read().unwrap().is_none() {
            crate::packages::activation::exec(&config, &mut env, &mut env_remove)?;
        } else {
            crate::packages::activation::forward(&mut env, &env_remove);
        }
        // An explicit flake shell is the top layer, above the package
        // discovery paths composed just now too.
        if let Some(layer) = ts.explicit_flake() {
            layer.apply_variables(&mut env, &mut env_remove)?;
            layer.mark(&mut env, &mut env_remove);
        }

        // Ensure MISE_ENV is set in the spawned shell if it was specified via -E flag
        let child_mise_env = env::mise_env_for_child();
        for (key, value) in &child_mise_env {
            env.insert(key.to_string(), value.clone());
        }

        // Ensure cache key is propagated to subprocesses for env caching
        if Settings::get().env_cache && !self.fresh_env {
            let key = CachedEnv::ensure_encryption_key();
            env.insert("__MISE_ENV_CACHE_KEY".to_string(), key);
        }

        // Embed __MISE_DIFF so a nested mise invocation can recover the pristine
        // env (and pristine PATH) instead of stacking our tool dirs on top of its
        // own. Without this, `mise -C <new> exec -- ...` invoked from inside our
        // child process would inherit our tool dirs as user-pre-PATH and they
        // would outrank the inner toolset's resolved tool. See discussion #9754.
        // Computed after all env modifications so the diff fully describes what
        // mise added (matches task_executor.rs).
        // Keep the environments active if the child shell sources `mise activate`.
        let removed_mise_env: Vec<_> = child_mise_env
            .iter()
            .filter_map(|(key, _)| env.remove_entry(*key))
            .collect();
        env.remove("__MISE_DIFF");
        fallbacks.decide(&mut env, &mut env_remove);
        // Not mise-managed env: a hook-env in the child would revert it from the diff and the
        // child's descendants would apply the running wrapper again.
        let active_wrappers_marker = env.remove(crate::shims::ACTIVE_WRAPPERS_ENV);
        #[cfg(unix)]
        super::shim::replay::note_child_env(&env, &env_remove);
        // A nested mise cannot compose an explicit flake shell again, so it
        // inherits the shell's values rather than undoing them.
        let pristine = match ts.explicit_flake() {
            Some(layer) => {
                let mut pristine = layer.over(&env::PRISTINE_ENV)?;
                fallbacks.pass_on(layer, &mut pristine);
                std::borrow::Cow::Owned(pristine)
            }
            None => std::borrow::Cow::Borrowed(&*env::PRISTINE_ENV),
        };
        let serialized = child_env_diff(&pristine, &env_remove, &env);
        env.extend(removed_mise_env);
        if let Some(marker) = active_wrappers_marker {
            env.insert(crate::shims::ACTIVE_WRAPPERS_ENV.to_string(), marker);
        }
        if let Ok(serialized) = serialized {
            env.insert("__MISE_DIFF".to_string(), serialized);
        }

        // Build sandbox config from settings and CLI flags.
        let mut sandbox = self.sandbox_config();
        // The sandbox does not grant the flake shell's inputs yet.
        jdx_err::ensure!(
            layer.is_none() || !sandbox.is_active(),
            "--flake and MISE_FLAKE cannot be combined with sandbox restrictions yet"
        );
        let project_roots: Vec<&std::path::Path> =
            config.project_root.as_deref().into_iter().collect();
        sandbox.validate_connect_ports()?;
        sandbox.resolve_paths(&project_roots)?;

        // Only when asked: `mise x` hands the command nothing by default, and fnox never
        // runs. This sees the unfiltered env, which G11 compares against; G13 and the
        // `--secrets-all` skip already guarantee the granted keys pass the sandbox filter.
        let secrets = crate::secrets::prepare_exec_secrets(
            &config,
            crate::secrets::ExecSecretsRequest {
                keys: &self.secrets,
                all: self.secrets_all,
                base_env: &fallbacks.without(&env),
                sandbox: &sandbox,
            },
        )
        .await?;

        #[cfg(unix)]
        if sandbox.is_active() || secrets.is_some() {
            super::shim::replay::disarm("the command runs sandboxed or with secrets");
        }
        // A sandbox that denies env would drop the marker that makes a wrapper's command skip
        // that wrapper, so its descendants would reach the wrapper again. A wrapper dispatch sets
        // it; a command that skipped its wrapper only inherits it.
        let active_wrappers = env
            .get(crate::shims::ACTIVE_WRAPPERS_ENV)
            .cloned()
            .or_else(|| env::var(crate::shims::ACTIVE_WRAPPERS_ENV).ok());
        if sandbox.is_active() {
            env = sandbox.filter_env(&env);
            if let Some(active_wrappers) = &active_wrappers {
                env.insert(
                    crate::shims::ACTIVE_WRAPPERS_ENV.into(),
                    active_wrappers.clone(),
                );
            }
            // Or its shims would repeat the messages about the flake shell.
            if let Ok(shown) = env::var(crate::flake::SHOWN_ENV) {
                env.insert(crate::flake::SHOWN_ENV.into(), shown);
            }
        }
        // The grants go in after the sandbox filter: under deny-env it copies allow_env names
        // back in from mise's own environment, which would undo a key fnox asked to remove.
        // The values are also added after `__MISE_DIFF` was computed, so they are in no cache
        // or diff. `mise x` keeps its inherited environment, so the marker names what this
        // command was handed and what it already held.
        let mut scrub_on_failure: Vec<String> = vec![];
        fallbacks.retract(&mut env, &mut env_remove, sandbox.effective_deny_env());
        if let Some(secrets) = &secrets {
            secrets.apply(&mut env, &mut env_remove);
            env.insert(
                mise_util::env::SECRET_KEYS_MARKER.to_string(),
                secrets.marker_value_with_inherited(),
            );
            scrub_on_failure = secrets.scrub_keys();
        }
        fallbacks.decide(&mut env, &mut env_remove);

        // With --hook, fish starts after the hook, which may set what is
        // re-applied below: each value it leaves is copied into the
        // temporary variable after it runs, see [fish_after_hook].
        #[cfg(nix_store)]
        let hook_mode = self.flake.hook && layer.as_ref().is_some_and(|layer| layer.hook.is_some());
        #[cfg(not(nix_store))]
        let hook_mode = false;
        let mut fish_copies: Vec<(String, String)> = vec![];
        // After sandbox filtering, so a variable the sandbox removed is not put back.
        if program.rsplit('/').next() == Some("fish") {
            let mut cmd = vec![];
            // fish's config files run before `-C` and may overwrite what it inherited, so
            // the values are re-applied from `-C`. They travel in temporary variables
            // rather than in the script: argv is readable by every local user through
            // `ps` and /proc, the environment only by the process's owner.
            let reapplied = env
                .iter()
                .filter(|(k, _)| *k != "PATH")
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect_vec();
            let granted = secrets.as_ref().map(|s| s.scrub_keys()).unwrap_or_default();
            for (i, (k, v)) in reapplied.into_iter().enumerate() {
                let tmp = fish_copy_name(i, &k, &granted, &env::INHERITED_SECRET_KEYS);
                if tmp.starts_with(mise_util::env::FISH_SECRET_PREFIX) {
                    scrub_on_failure.push(tmp.clone());
                }
                let name = crate::shell::fish_escape(k.as_str().into());
                if hook_mode && is_shell_identifier(&k) {
                    // The hook can set or unset it, so fish gets what it leaves.
                    cmd.push(format!(
                        "if set -q {tmp}; set -gx {name} \"${tmp}\"; else; set -e {name}; end; set -e {tmp}"
                    ));
                    fish_copies.push((k.clone(), tmp.clone()));
                } else {
                    cmd.push(format!("set -gx {name} \"${tmp}\"; set -e {tmp}"));
                }
                env.insert(tmp, v);
            }
            if hook_mode {
                // The PATH the hook leaves, which starts with the shell's
                // entries and mise's, goes ahead of what fish's config adds.
                fish_copies.push(("PATH".into(), FISH_HOOK_PATH.into()));
                cmd.push(format!(
                    "fish_add_path -gm (string split : -- \"${FISH_HOOK_PATH}\"); set -e {FISH_HOOK_PATH}"
                ));
                // Also restore variables newly exported by the hook so
                // config.fish cannot overwrite them.
                cmd.push(format!(
                    "if set -q {FISH_HOOK_NEW_KEYS}; for __mise_k in (string split ' ' -- \"${FISH_HOOK_NEW_KEYS}\"); set -l __mise_tmp \"{FISH_HOOK_NEW_PREFIX}$__mise_k\"; if set -q $__mise_tmp; set -gx $__mise_k \"$$__mise_tmp\"; set -e $__mise_tmp; end; end; set -e {FISH_HOOK_NEW_KEYS}; end"
                ));
            }
            // TODO: env is being calculated twice with final_env and env_with_path
            let (_, env_results) = ts.final_env(&config).await?;
            let paths = if hook_mode {
                vec![]
            } else {
                ts.list_final_paths(&config, env_results).await?
            };
            if !paths.is_empty() {
                // One call with every path, not one call per path. fish's own
                // config.fish installs an `--on-variable fish_user_paths` handler
                // (`__fish_reconstruct_path`) that rebuilds PATH with a linear
                // scan, so N separate calls cost O(N^2) — over a second of shell
                // startup for a large toolset. Batching also preserves precedence:
                // each call prepends, so sequential calls reversed the order
                // `list_final_paths` returns, pushing `env._.path` entries and
                // command wrappers behind every tool directory.
                // fish's own quoting, not POSIX: in fish `\'` inside single quotes is an
                // escaped quote, so a directory name holding one ended the string early.
                let paths = paths
                    .iter()
                    .map(|p| crate::shell::fish_escape(p.to_string_lossy()))
                    .join(" ");
                cmd.push(format!("fish_add_path -gm {paths}"));
            }
            args.insert(0, cmd.join("\n"));
            args.insert(0, "-C".into());
        }

        // The shim of a wrapper this config does not have is another project's. Looking the
        // program up without it finds what `mise x` runs when that shim was never written.
        // A wrapper that is already running would skip itself, after searching again without
        // the project's directories, so a wrapper naming itself looks past its own shim.
        let is_running = active_wrappers.as_deref().is_some_and(|active| {
            crate::shims::lists_command_wrapper(
                active,
                crate::shims::command_name_without_exe_suffix(&program),
            )
        });
        let skip_wrapper_dirs = is_running || !config_wraps_command(&config, &ts, &program)?;
        #[cfg(nix_store)]
        if let Some(layer) = &layer {
            if self.flake.hook
                && let Some(hook) = layer.hook.as_deref()
            {
                // mise waits for the command instead of becoming it, and
                // removes the hook's file after. The hook is the top layer:
                // Bash looks the command up after it, on the PATH it leaves.
                let mut full: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
                for key in &env_remove {
                    full.remove(std::ffi::OsStr::new(key));
                }
                full.extend(env.iter().map(|(k, v)| (k.into(), v.into())));
                // `__MISE_DIFF` was computed before the hook ran; drop it so a
                // nested mise treats the post-hook environment as pristine
                // instead of undoing variables or PATH changes the hook made.
                full.remove(std::ffi::OsStr::new("__MISE_DIFF"));
                let argv = fish_after_hook(&fish_copies)
                    .into_iter()
                    .chain(std::iter::once(program.into()))
                    .chain(env::args_as_given(
                        args.into_iter().map(Into::into).collect(),
                    ))
                    .collect();
                return flake_args::run_with_hook(layer, hook, argv, full, skip_wrapper_dirs).await;
            }
            // mise supervises the command, keeping the inputs for as long as
            // it runs, and the command inherits their lock in case mise
            // exits first.
            layer.share_with_children()?;
        }
        time!("exec");
        // The project's shell is one of the layers mise composed, and the
        // command keeps its lock when mise becomes the command. One that
        // closes the lock still has the record that keeps the inputs. mise
        // does not wait for it instead: it would be between every command of
        // the project and the signals sent to it.
        let flake_paths = ts.explicit_flake().map(|flake| flake.path());
        #[cfg(all(nix_store, target_os = "macos"))]
        if let Some(flake) = &ts.flake
            && !*env::IS_RUNNING_AS_SHIM
            && env::MISE_SHIM_PATH.read().unwrap().is_none()
            && crate::toolset::apple_git::may_hint(flake)
        {
            let path = env.get("PATH").or_else(|| env::PRISTINE_ENV.get("PATH"));
            let path = path.map(std::env::split_paths).into_iter().flatten();
            crate::toolset::apple_git::hint(
                flake,
                flake_paths.iter().flatten().cloned().chain(path),
                env.get("DEVELOPER_DIR").map(String::as_str),
            );
        }
        // shell_body_mode: true only for the `-c`/`--command` path, where
        // parse_command synthesized `shell + [flags.., body]`. A positional
        // command must not be reinterpreted as a shell body.
        exec_program(
            program,
            args,
            env,
            env_remove,
            &sandbox,
            self.c.is_some(),
            &ExecExtras {
                scrub_on_failure: &scrub_on_failure,
                configured_paths: &configured_paths,
                skip_wrapper_dirs,
                supervise: flake_paths.is_some(),
                flake_paths: flake_paths.as_deref().unwrap_or_default(),
            },
        )
        .await
    }
}

/// The `__MISE_DIFF` for a command whose environment is `pristine` without `env_remove` and
/// with `env` set: what a mise the command starts takes back out to get `pristine` again.
pub(crate) fn child_env_diff(
    pristine: &BTreeMap<String, String>,
    env_remove: &std::collections::BTreeSet<String>,
    env: &BTreeMap<String, String>,
) -> Result<String> {
    let mut final_env = pristine.clone();
    for key in env_remove {
        final_env.remove(key);
    }
    final_env.extend(env.clone());
    let mut diff = EnvDiff::from_final_env(pristine, &final_env);
    mise_util::user_go::note_removed(&mut diff, pristine, env_remove);
    diff.serialize()
}

/// The temporary variable that carries `key`'s value to fish. A key that is granted now, or was
/// already marked secret by a parent mise (a sandbox may restore it from the live environment),
/// gets the name a nested mise treats as a secret; plain values get the ordinary name.
/// Where the PATH a flake shell's hook leaves travels to fish.
const FISH_HOOK_PATH: &str = "__MISE_FISH_HOOK_PATH";
/// Space-separated names of variables newly exported by a flake shell's hook.
const FISH_HOOK_NEW_KEYS: &str = "__MISE_FISH_HOOK_NEW_KEYS";
/// Prefix for temporary variables carrying newly exported hook values to fish.
const FISH_HOOK_NEW_PREFIX: &str = "__MISE_FISH_HOOK_NEW_";

/// Whether `name` can be a POSIX shell variable, as every variable a hook
/// can export is.
fn is_shell_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The start of the command a flake shell's hook runs before fish: a
/// `/bin/sh` step that copies each `(name, temporary)` value the hook left
/// into its temporary variable, or removes the temporary one when the hook
/// unset the name, then becomes fish. Empty when nothing is copied.
#[cfg(nix_store)]
fn fish_after_hook(copies: &[(String, String)]) -> Vec<OsString> {
    if copies.is_empty() {
        return vec![];
    }
    let mut script = String::new();
    let mut known_keys = String::new();
    for (name, tmp) in copies {
        script.push_str(&format!(
            "if [ -n \"${{{name}+x}}\" ]; then {tmp}=${name}; export {tmp}; else unset {tmp}; fi\n"
        ));
        if !known_keys.is_empty() {
            known_keys.push(' ');
        }
        known_keys.push_str(name);
    }
    script.push_str(&format!(
        "__mise_new=\"\"\n\
         for __mise_k in $(awk 'BEGIN {{ for (k in ENVIRON) print k }}' 2>/dev/null); do\n\
           case \"$__mise_k\" in\n\
             ''|*[!A-Za-z0-9_]*|[0-9]*|PATH|PWD|OLDPWD|SHLVL|_|__MISE_FISH_*|__MISE_SECRET_*) continue ;;\n\
           esac\n\
           case \" {known_keys} \" in\n\
             *\" $__mise_k \"*) continue ;;\n\
           esac\n\
           eval \"{FISH_HOOK_NEW_PREFIX}${{__mise_k}}=\\$${{__mise_k}}\"\n\
           eval \"export {FISH_HOOK_NEW_PREFIX}${{__mise_k}}\"\n\
           __mise_new=\"${{__mise_new:+$__mise_new }}$__mise_k\"\n\
         done\n\
         if [ -n \"$__mise_new\" ]; then\n\
           {FISH_HOOK_NEW_KEYS}=\"$__mise_new\"\n\
           export {FISH_HOOK_NEW_KEYS}\n\
         fi\n\
         unset __mise_k __mise_new\n\
         exec \"$@\""
    ));
    ["/bin/sh", "-c", &script, "mise-fish"]
        .into_iter()
        .map(OsString::from)
        .collect()
}

fn fish_copy_name(
    i: usize,
    key: &str,
    granted: &[String],
    inherited: &std::collections::BTreeSet<String>,
) -> String {
    let secret = granted
        .iter()
        .chain(inherited.iter())
        .any(|g| mise_util::env::env_key_eq(g, key));
    if secret {
        format!("{}{i}", mise_util::env::FISH_SECRET_PREFIX)
    } else {
        format!("__MISE_FISH_ENV_{i}")
    }
}

/// Set by pitchfork when it passes a daemon command through unrendered because it
/// uses variables only mise knows. Its value is pitchfork's template context as
/// JSON.
pub(crate) const PITCHFORK_TEMPLATE_CONTEXT_ENV: &str = "PITCHFORK_TEMPLATE_CONTEXT";

/// The template context for a daemon command: mise's own, with pitchfork's
/// variables added. `env` is both: a value the daemon declares wins, as it does
/// in the process pitchfork starts.
async fn pitchfork_tera_ctx(
    config: &Arc<Config>,
    ts: &Toolset,
    pitchfork: &str,
) -> Result<tera::Context> {
    let mut ctx = ts.tera_ctx(config).await?.clone();
    let serde_json::Value::Object(variables) = serde_json::from_str(pitchfork)
        .map_err(|err| jdx_err::err!("invalid {PITCHFORK_TEMPLATE_CONTEXT_ENV}: {err}"))?
    else {
        return Err(jdx_err::err!(
            "invalid {PITCHFORK_TEMPLATE_CONTEXT_ENV}: expected an object"
        ));
    };
    for (key, value) in variables {
        if key == "env"
            && let serde_json::Value::Object(daemon_env) = &value
        {
            let mut merged = match ctx.get("env").and_then(|env| env.as_map()) {
                Some(map) => serde_json::to_value(map)?,
                None => serde_json::json!({}),
            };
            if let Some(merged) = merged.as_object_mut() {
                merged.extend(daemon_env.clone());
            }
            ctx.insert("env", &merged);
        } else {
            ctx.insert(key, &value);
        }
    }
    Ok(ctx)
}

/// With auto-install off, warn when the command belongs to a missing tool. The PATH lookup in
/// `exec_program` then runs whatever same-named binary it finds, which is not the version the
/// toolset pins, and the generic missing-tools notice is hidden by default when no other version
/// of the tool is installed (#13649). Returns the tools it warned about.
async fn warn_if_command_falls_back(
    config: &Arc<Config>,
    ts: &Toolset,
    opts: &InstallOptions,
    missing: &[ToolVersion],
    program: &str,
) -> Result<Vec<ToolVersion>> {
    // A path names its binary directly; there is no lookup to fall through.
    if program.contains(['/', '\\']) {
        return Ok(vec![]);
    }
    let skipped = missing
        .iter()
        // A lazy provider of this command was already installed above, whatever the
        // auto-install settings say.
        .filter(|tv| tv.request.options().lazy != Some(true))
        .filter(|tv| {
            opts.skip_auto_install
                || opts
                    .auto_install_disable_tools
                    .as_ref()
                    .is_some_and(|tools| tools.contains(&tv.ba().short))
        })
        .cloned()
        .collect_vec();
    if skipped.is_empty() {
        return Ok(vec![]);
    }
    let providers = ts.missing_bin_providers(config, skipped, program).await;
    if providers.is_empty() {
        return Ok(vec![]);
    }
    // A command wrapper configured for this command runs in place of any tool's binary. Its
    // shim may not exist yet, so read the configuration. The wrapper of a command that is
    // already running does not apply: that command runs the real tool.
    if !crate::shims::is_active_command_wrapper(crate::shims::command_name_without_exe_suffix(
        program,
    )) && config_wraps_command(config, ts, program)?
    {
        return Ok(vec![]);
    }
    // A `_.path` entry is searched ahead of every tool path, even when the inherited PATH already
    // has it, so it supplies the command whether or not the tool is installed. Entries declared
    // with `tools = true` resolve only with the full tool environment and are not consulted here.
    let path_dirs = config
        .path_dirs()
        .await?
        .iter()
        .filter(|dir| {
            !crate::file::is_mise_shims_dir(dir) && !crate::file::is_command_wrapper_dir(dir)
        })
        .collect_vec();
    if !path_dirs.is_empty()
        && let Ok(path_dirs) = std::env::join_paths(path_dirs)
    {
        let cwd = crate::dirs::CWD.clone().unwrap_or_default();
        if which::which_in(program, Some(path_dirs), cwd).is_ok() {
            return Ok(vec![]);
        }
    }
    // Another configured version of the same tool may supply the command, as with
    // `node = ["22", "20"]` when only 20 is installed. Another tool's executable may not: a
    // pinned tool overrides one bundled with a different tool, such as npm over Node's.
    let mut uncovered = vec![];
    for tv in providers {
        if !ts.configured_version_ships_bin(config, &tv, program).await {
            uncovered.push(tv);
        }
    }
    if uncovered.is_empty() {
        return Ok(vec![]);
    }
    let versions = uncovered
        .iter()
        .map(|tv| format!("{}@{}", tv.ba().short, tv.version))
        .join(" ");
    let many = uncovered.len() > 1;
    warn!(
        "{versions} {} not installed and auto-install is disabled, so mise looks for {program} on PATH instead. Install {} with: mise install {versions}",
        if many { "are" } else { "is" },
        if many { "them" } else { "it" },
    );
    Ok(uncovered)
}

/// Removes `keys` from mise's own environment. `exec_program` writes the whole child
/// environment into the process before it execs, and mise keeps running when that fails
/// (it builds a toolset for the error hint, which can spawn processes).
/// Whether the config has a command wrapper for `program`.
fn config_wraps_command(config: &Config, ts: &Toolset, program: &str) -> Result<bool> {
    let name = crate::shims::command_name_without_exe_suffix(program);
    let wrappers = crate::config::load_command_wrappers(
        &config.config_files,
        ts.versions.values().flat_map(|versions| &versions.requests),
    )?;
    Ok(wrappers
        .keys()
        .any(|wrapper| crate::shims::same_command_name(wrapper, name)))
}

fn scrub_env(keys: &[String]) {
    for key in keys {
        env::remove_var(key);
    }
}

/// Scrubs `keys` from mise's environment when dropped.
#[cfg(all(windows, not(test)))]
struct ScrubOnDrop<'a>(&'a [String]);

#[cfg(all(windows, not(test)))]
impl Drop for ScrubOnDrop<'_> {
    fn drop(&mut self) {
        scrub_env(self.0);
    }
}

/// Takes mise's shim out of the `PATH` this process hands to `proxy` when the proxy would run it in
/// place of a component its toolchain lacks.
#[cfg(not(test))]
fn hide_shim_from_rust_analyzer_proxy(proxy: &std::path::Path, args: &[OsString], sandboxed: bool) {
    if let Some(path) = std::env::var_os(&*env::PATH_KEY)
        && let Some(path) = crate::shims::rust_analyzer_proxy_path(proxy, args, sandboxed, &path)
    {
        env::set_var(&*env::PATH_KEY, path);
    }
}

/// What `exec_program` needs besides the command and its environment.
#[derive(Default, Clone, Copy)]
pub(crate) struct ExecExtras<'a> {
    /// Variable names to take back out of mise's own environment when the exec fails.
    pub scrub_on_failure: &'a [String],
    /// Every directory mise puts ahead of the inherited PATH: `_.path` entries, the uv venv,
    /// tool-added paths and tool bins. The caller's PATH may already hold them, but they still
    /// rank as mise-added when the program is resolved.
    pub configured_paths: &'a [std::path::PathBuf],
    /// Leave the command-wrapper directories out of the program lookup: the config has no
    /// wrapper for the program, so a shim there was left by another project.
    pub skip_wrapper_dirs: bool,
    /// Wait for the program instead of becoming it, and exit with its status: mise holds
    /// something the program needs for as long as it runs, such as a flake shell's inputs,
    /// which a program that closes its inherited descriptors would otherwise let go.
    pub supervise: bool,
    /// An explicit flake shell's `PATH` entries, the top layer: the program is looked up in
    /// them first, ahead of command wrappers, as the child's `PATH` has them.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub flake_paths: &'a [std::path::PathBuf],
}

#[cfg(all(not(test), unix))]
pub(crate) async fn exec_program<T, U>(
    program: T,
    args: U,
    env: BTreeMap<String, String>,
    env_remove: std::collections::BTreeSet<String>,
    sandbox: &SandboxConfig,
    _shell_body_mode: bool,
    extras: &ExecExtras<'_>,
) -> Result<()>
where
    T: IntoExecutablePath,
    U: IntoIterator,
    U::Item: Into<OsString>,
{
    let ExecExtras {
        scrub_on_failure,
        configured_paths,
        skip_wrapper_dirs,
        supervise,
        flake_paths,
    } = *extras;
    // Capture the marker before deny-env removes variables from the process.
    // The lazy state must retain the dispatching shim for candidate filtering.
    drop(env::MISE_SHIM_PATH.read().unwrap());
    for key in env_remove {
        env::remove_var(key);
    }
    if sandbox.effective_deny_env() {
        // When env is sandboxed, clear all vars and only set the filtered ones.
        //
        // Deliberately iterates vars_os() rather than env::vars_safe(): vars_safe()
        // drops a pair when *either* the key or the value is not valid UTF-8, so a
        // variable with a non-UTF-8 value (e.g. SECRET=<binary>) would never be
        // visited here and would survive --deny-env into the sandboxed child.
        // A key that is not valid UTF-8 can never be present in `env` (a
        // BTreeMap<String, String>), so treating it as "not allowed" is correct.
        for (k, _) in std::env::vars_os() {
            if !k.to_str().is_some_and(|key| env.contains_key(key)) {
                env::remove_var(&k);
            }
        }
    }
    for (k, v) in env.iter() {
        env::set_var(k, v);
    }
    // What came from mise's own command line is a lossy copy: the program gets the originals.
    let args = env::args_as_given(args.into_iter().map(Into::into).collect());
    let program = program.to_executable();
    // Captured before `program` is shadowed by the resolved path, so a failed
    // exec can still name what the user asked for.
    let program_name = program.to_string_lossy().into_owned();
    // Set when PATH resolution failed and we fell back to the bare name. The
    // exec below is then expected to fail, and discussion #4407's hint applies.
    let mut resolution_failed = false;
    let program = if program.to_string_lossy().contains('/') {
        // Already a path, no need to resolve
        program
    } else {
        let cwd = crate::dirs::CWD.clone().unwrap_or_default();
        let lookup_path = env.get(&*env::PATH_KEY).map(|path_val| {
            // For program resolution, reorder PATH so that paths added by mise
            // (tool bins, _.path entries) come before paths from the original
            // system PATH. This prevents wrapper scripts in the system PATH
            // (e.g. .devcontainer/bin/tool) from being found before the real
            // tool binary, which would cause infinite recursion and E2BIG.
            //
            // User-configured paths (_.path/venv) maintain their position
            // relative to tool paths since both are "mise-added". That holds
            // even when the caller's PATH already had the directory: the config
            // put it at the front of the child's PATH, so lookup must too.
            // The child process still inherits the full unmodified PATH.
            let pristine: std::collections::HashSet<_> = crate::env::PATH
                .iter()
                .filter(|p| !configured_paths.contains(p))
                .collect();
            // Each entry is sorted once: telling a wrapper or shims directory apart resolves
            // the entry, and asking again for each of the three lists did that five times.
            let shims = crate::file::ShimsDirs::current();
            // An explicit flake shell's entries first, as the child's PATH has them.
            let mut flake = vec![];
            let mut wrappers = vec![];
            // Mise-added paths first (preserving relative order)
            let mut mise_added = vec![];
            // Then original system paths (minus shims)
            let mut original = vec![];
            let all_paths: Vec<_> = std::env::split_paths(&OsString::from(path_val)).collect();
            for p in &all_paths {
                if flake_paths.contains(p) {
                    flake.push(p);
                } else if crate::file::is_command_wrapper_dir(p) {
                    if !skip_wrapper_dirs {
                        wrappers.push(p);
                    }
                } else if shims.contains(p) {
                    // never searched
                } else if pristine.contains(&p) {
                    original.push(p);
                } else {
                    mise_added.push(p);
                }
            }
            std::env::join_paths(
                flake
                    .iter()
                    .chain(wrappers.iter())
                    .chain(mise_added.iter())
                    .chain(original.iter()),
            )
            .unwrap()
        });
        let is_shim_dispatch = env::MISE_SHIM_PATH.read().unwrap().is_some();
        match which::which_in_all(&program, lookup_path, cwd) {
            Ok(mut candidates) => {
                match candidates.find(|candidate| !crate::file::is_active_mise_shim(candidate)) {
                    Some(resolved) => resolved.into_os_string(),
                    // When invoked as a shim (`__MISE_SHIM_PATH` set), give the
                    // actionable `which_shim`-style error rather than the opaque
                    // `cannot find binary path` (discussion #11183).
                    None if is_shim_dispatch => {
                        scrub_env(scrub_on_failure);
                        return Err(crate::shims::err_shim_not_found(&program_name).await);
                    }
                    None => {
                        // Fall back to original if resolution fails
                        resolution_failed = true;
                        program
                    }
                }
            }
            Err(which::Error::CannotFindBinaryPath) if is_shim_dispatch => {
                scrub_env(scrub_on_failure);
                return Err(crate::shims::err_shim_not_found(&program_name).await);
            }
            Err(err) if is_shim_dispatch => {
                scrub_env(scrub_on_failure);
                return Err(err.into());
            }
            Err(_) => {
                // Fall back to original if resolution fails
                resolution_failed = true;
                program
            }
        }
    };
    if crate::file::is_active_mise_shim(std::path::Path::new(&program)) {
        scrub_env(scrub_on_failure);
        return Err(jdx_err::err!(
            "recursive shim invocation detected: {}",
            program.to_string_lossy()
        ));
    }
    let program_path = std::path::Path::new(&program);
    if crate::shims::is_rust_analyzer_proxy(program_path) {
        // A replay would not notice the component being added to the toolchain or removed.
        super::shim::replay::disarm("the rust-analyzer proxy depends on the toolchain");
        hide_shim_from_rust_analyzer_proxy(program_path, &args, sandbox.is_active());
    }
    env::remove_var(env::MISE_SHIM_PATH_ENV);
    // `exec()` runs no destructors, so the guard in `main` would never delete them. Before
    // the sandbox, which can take away mise's own write access to the cache.
    crate::http::release_invocation_downloads();
    // Apply sandbox (Landlock/seccomp on Linux, sandbox-exec on macOS)
    let args_str: Vec<String> = args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let sandboxed = match sandbox.apply(&program.to_string_lossy(), &args_str).await {
        Ok(sandboxed) => sandboxed,
        Err(err) => {
            scrub_env(scrub_on_failure);
            return Err(err);
        }
    };
    if let Some(sandboxed) = sandboxed {
        // macOS: exec through sandbox-exec
        let err = exec::Command::new(&sandboxed.program)
            .args(&sandboxed.args)
            .exec();
        // mise keeps running after a failed exec, so the secrets must not stay in its
        // environment for whatever it spawns next.
        scrub_env(scrub_on_failure);
        bail!("{} {err}", sandboxed.program);
    }

    // The process now holds the environment the command gets. A name that was not found is
    // not something to run again: the exec below fails, and a replay would look it up on a
    // `PATH` mise did not order.
    if !resolution_failed {
        super::shim::replay::save(&program);
    }
    let err = if supervise {
        match supervised(&program, &args)? {
            None => return Ok(()),
            Some(err) => err,
        }
    } else {
        exec::Command::new(program.clone())
            .args(&args)
            .exec()
            .to_string()
    };
    scrub_env(scrub_on_failure);
    let mut msg = format!("{:?} {err}", program.to_string_lossy());
    // The bin never resolved on PATH. If an installed-but-unconfigured tool
    // would have provided it, say so instead of leaving the user with a bare
    // ENOENT (discussion #4407).
    if resolution_failed && let Some(hint) = crate::shims::exec_resolution_hint(&program_name).await
    {
        msg.push_str("\n\n");
        msg.push_str(&hint);
    }
    bail!("{msg}")
}

/// The opaque `cannot find binary path`, plus an explanation when an
/// installed-but-unconfigured tool would have provided the bin. `mise install`
/// writes to no config file, so its tool dirs never join the PATH `mise exec`
/// builds (discussion #4407).
#[cfg(all(windows, not(test)))]
async fn err_cannot_find_binary_path(program_name: &str) -> jdx_err::Report {
    let base: jdx_err::Report = which::Error::CannotFindBinaryPath.into();
    match crate::shims::exec_resolution_hint(program_name).await {
        Some(hint) => err!("{base}\n\n{hint}"),
        None => base,
    }
}

/// Run `program` as a child and wait for it, as [super::nix::supervise]
/// does. A failure exits mise with the program's status. Returns the error
/// if the program cannot be started.
#[cfg(all(not(test), unix))]
fn supervised(program: &OsString, args: &[OsString]) -> Result<Option<String>> {
    #[cfg(nix_store)]
    {
        match super::nix::supervise(std::process::Command::new(program).args(args))? {
            Ok(status) => super::nix::exit_status(status).map(|()| None),
            Err(err) => Ok(Some(err.to_string())),
        }
    }
    #[cfg(not(nix_store))]
    {
        let _ = (program, args);
        unreachable!("only a flake shell's inputs are supervised")
    }
}

#[cfg(all(windows, not(test)))]
pub(crate) async fn exec_program<T, U>(
    program: T,
    args: U,
    env: BTreeMap<String, String>,
    env_remove: std::collections::BTreeSet<String>,
    sandbox: &SandboxConfig,
    shell_body_mode: bool,
    extras: &ExecExtras<'_>,
) -> Result<()>
where
    T: IntoExecutablePath,
    U: IntoIterator,
    U::Item: Into<OsString>,
{
    if sandbox.restricts_more_than_env() {
        warn!(
            "sandbox file, network and process restrictions are not supported on Windows, running without them"
        );
    }
    let ExecExtras {
        scrub_on_failure,
        configured_paths,
        skip_wrapper_dirs,
        supervise,
        flake_paths: _,
    } = *extras;
    // No flake shell runs on Windows, so nothing is supervised.
    debug_assert!(!supervise);
    // Capture the marker before deny-env removes variables from the process.
    // The lazy state must retain the dispatching shim for candidate filtering.
    drop(env::MISE_SHIM_PATH.read().unwrap());
    for key in env_remove {
        env::remove_var(key);
    }
    if sandbox.effective_deny_env() {
        // The child inherits mise's environment, so, as on unix, everything `env` does not
        // name leaves it. `env` already holds what a Windows process needs to start
        // (`SystemRoot`, `ComSpec`, `PATHEXT`, `TEMP`, ...; see `SandboxConfig::filter_env`).
        // Names are case-insensitive here, so `Path` in mise's environment is `PATH` in `env`.
        // The hidden `=C:`-style entries hold cmd's per-drive current directories, not
        // variables, and `remove_var` panics on a name containing `=`, so they stay.
        for (k, _) in std::env::vars_os() {
            let keep = k.to_string_lossy().starts_with('=')
                || k.to_str()
                    .is_some_and(|key| env.keys().any(|name| name.eq_ignore_ascii_case(key)));
            if !keep {
                env::remove_var(&k);
            }
        }
    }
    for (k, v) in env.iter() {
        env::set_var(k, v);
    }
    // Windows runs the command as a child and returns, so every return from here on, error or
    // exit code, takes the granted values back out of mise's own environment. The child has
    // already inherited them.
    let _scrub = ScrubOnDrop(scrub_on_failure);
    let cwd = crate::dirs::CWD.clone().unwrap_or_default();
    let program = program.to_executable();
    // Reorder PATH for program resolution: mise-added paths first, then
    // original system paths (minus shims). See Unix version for full rationale.
    let mut mise_dirs = vec![];
    let lookup_path = env.get(&*env::PATH_KEY).map(|path_val| {
        let normalize = |p: &std::path::Path| {
            crate::file::replace_path(p)
                .to_string_lossy()
                .to_lowercase()
                .replace('/', "\\")
        };
        let configured: std::collections::HashSet<_> =
            configured_paths.iter().map(|p| normalize(p)).collect();
        let pristine: std::collections::HashSet<_> = crate::env::PATH
            .iter()
            .map(|p| normalize(p))
            .filter(|p| !configured.contains(p))
            .collect();
        let all_paths: Vec<_> = std::env::split_paths(&OsString::from(path_val)).collect();
        let wrappers: Vec<_> = all_paths
            .iter()
            .filter(|p| !skip_wrapper_dirs && crate::file::is_command_wrapper_dir(p))
            .cloned()
            .collect();
        let mise_added: Vec<_> = all_paths
            .iter()
            .filter(|p| {
                let normalized = crate::file::replace_path(p)
                    .to_string_lossy()
                    .to_lowercase()
                    .replace('/', "\\");
                !pristine.contains(&normalized)
                    && !crate::file::is_mise_shims_dir(p)
                    && !crate::file::is_command_wrapper_dir(p)
            })
            .cloned()
            .collect();
        let original: Vec<_> = all_paths
            .iter()
            .filter(|p| {
                let normalized = crate::file::replace_path(p)
                    .to_string_lossy()
                    .to_lowercase()
                    .replace('/', "\\");
                pristine.contains(&normalized)
                    && !crate::file::is_mise_shims_dir(p)
                    && !crate::file::is_command_wrapper_dir(p)
            })
            .cloned()
            .collect();
        mise_dirs = wrappers.into_iter().chain(mise_added).collect();
        std::env::join_paths(mise_dirs.iter().chain(original.iter())).unwrap()
    });
    // Capture the requested program name before `which_in_all` consumes it, so
    // a resolution failure while dispatching a shim can name the tool.
    let program_name = program.to_string_lossy().into_owned();
    let is_shim_dispatch = env::MISE_SHIM_PATH.read().unwrap().is_some();
    let find_in = |path: Option<&std::ffi::OsStr>| {
        which::which_in_all(&program, path, &cwd).map(|mut candidates| {
            candidates.find(|candidate| !crate::file::is_active_mise_shim(candidate))
        })
    };
    // Every shim but a symlink or hardlink asks for its tool by bare name, and a tool may provide
    // it as a `.ps1`, which `PATHEXT` leaves out. Going directory by directory keeps a program
    // later on `PATH` from running in its place. Only the directories mise adds are searched for
    // scripts: in the user's own, a `.ps1` is no command outside PowerShell.
    let in_mise_dirs = mise_dirs.into_iter().find_map(|dir| {
        let path = std::env::join_paths([&dir]).ok()?;
        find_in(Some(&path))
            .ok()
            .flatten()
            .or_else(|| mise_util::shells::find_script(std::path::Path::new(&program), &dir))
    });
    let resolved = match in_mise_dirs {
        Some(program) => Some(program),
        None => match find_in(lookup_path.as_deref()) {
            Ok(program) => program,
            Err(which::Error::CannotFindBinaryPath) => None,
            Err(err) => {
                scrub_env(scrub_on_failure);
                return Err(err.into());
            }
        },
    };
    // The program as the caller named it. It is never longer on a command line the caller
    // started mise with than it was there, which the resolved path below can be.
    let requested = program;
    let program = match resolved {
        Some(program) => program,
        // When invoked as a shim (`__MISE_SHIM_PATH` set), give the actionable
        // `which_shim`-style error instead of the opaque `cannot find binary
        // path` (discussion #11183).
        None if is_shim_dispatch => {
            scrub_env(scrub_on_failure);
            return Err(crate::shims::err_shim_not_found(&program_name).await);
        }
        None => {
            // `err_cannot_find_binary_path` builds a toolset and can spawn processes
            scrub_env(scrub_on_failure);
            return Err(err_cannot_find_binary_path(&program_name).await);
        }
    };
    // A `.mise-bins` entry is a copy on Windows. Run the file it was copied from, so the program
    // finds the DLLs and data beside it.
    let program = crate::backend::mise_bins::source_of(&program).unwrap_or(program);
    env::remove_var(env::MISE_SHIM_PATH_ENV);
    if is_shim_dispatch {
        // A native shim that finds its own path here was picked instead of the tool.
        env::set_var(env::MISE_SHIM_TARGET_ENV, &program);
    }
    // What came from mise's own command line is a lossy copy: the program gets the originals.
    let args = env::args_as_given(args.into_iter().map(Into::into).collect());
    if crate::shims::is_rust_analyzer_proxy(&program) {
        hide_shim_from_rust_analyzer_proxy(&program, &args, sandbox.is_active());
    }
    let (program, requested, args) = match script_command(&program, lookup_path.as_deref(), &cwd)? {
        Some((interpreter, name, mut script_args)) => {
            script_args.extend(args);
            (interpreter, name, script_args)
        }
        None => (program, requested, args),
    };

    // The child can run for as long as it likes, and mise is only waiting for it now.
    crate::http::release_invocation_downloads();

    // Windows does not support exec in the same way as Unix,
    // so we emulate it instead by not handling Ctrl-C and letting
    // the child process deal with it instead.
    win_exec::set_ctrlc_handler()?;

    // `mise exec -c "<cmd>"` spawns the configured shell as `cmd /c <cmd>`. For
    // cmd, pass the command verbatim so inner double quotes survive (#9355).
    // Gated on `shell_body_mode` (the `-c`/`--command` path) so a positional
    // `mise exec -- cmd /c "echo one" two` is not reinterpreted as a shell body.
    // cwd is intentionally inherited from the process here, matching the duct
    // fallback below; the resolved `cwd` above governs program lookup only.
    if shell_body_mode && let (Some(prog), [.., last]) = (program.to_str(), args.as_slice()) {
        let flags: Vec<String> = args[..args.len() - 1]
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let body = last.to_string_lossy();
        if let Some(mut c) = crate::path::cmd_verbatim_command(prog, &flags, &body) {
            mise_util::windows_process::disinherit_std_handles();
            match c.status()?.code() {
                Some(code) => return Err(crate::request_exit(code)),
                None => return Err(err!("command failed: terminated by signal")),
            }
        }
    }
    // A positional `cmd /c <command>`, which is how pitchfork runs a `mise = true`
    // daemon, also needs its command verbatim once it contains a `"`.
    if !shell_body_mode
        && let Some(prog) = program.to_str()
        && let Some(args) = args
            .iter()
            .map(|a| a.to_str().map(str::to_string))
            .collect::<Option<Vec<_>>>()
        && let Some((switches, command)) = crate::path::positional_cmd_command(&args)
        && let Some(mut c) = crate::path::cmd_verbatim_command(prog, switches, command)
    {
        mise_util::windows_process::disinherit_std_handles();
        match c.status()?.code() {
            Some(code) => return Err(crate::request_exit(code)),
            None => return Err(err!("command failed: terminated by signal")),
        }
    }

    // libuv adds a CRT table for every Node child. Only an IPC child has both the Node channel
    // marker and a matching pipe descriptor, so keep the normal duct path for all other commands
    // (including .cmd and .bat tools) and retain startup data only for the selected node.exe.
    if program
        .file_stem()
        .is_some_and(|stem| stem.eq_ignore_ascii_case("node"))
        && program
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
        && mise_util::windows_process::has_inherited_node_ipc()
    {
        use mise_util::windows_process::{
            is_command_line_too_long, status_with_inherited_node_ipc,
        };
        let status =
            match status_with_inherited_node_ipc(program.as_os_str(), program.as_os_str(), &args) {
                Err(err) if is_command_line_too_long(&err) => {
                    debug!("command line too long, retrying as {}", requested.display());
                    status_with_inherited_node_ipc(program.as_os_str(), &requested, &args)?
                }
                status => status?,
            };
        return match status.code() {
            Some(code) => Err(crate::request_exit(code)),
            None => Err(err!("command failed: terminated by signal")),
        };
    }

    // Not `duct`: it keeps its own inheritable copies of mise's standard handles while the child
    // starts, and the child passes them on to any process it detaches, which then holds the
    // caller's pipe open until it exits (#15582).
    debug!("$ {} {}", program.display(), args.len());
    mise_util::windows_process::disinherit_std_handles();
    let mut command = std::process::Command::new(&program);
    command.args(&args);
    let status = match command.status() {
        // The line that reached mise fit, and this one starts with the resolved path where
        // that one named the program. A caller that fills the line (cargo, with a mise shim
        // as its `rustc-wrapper`) is cut off by exactly that difference, so start the same
        // file under the name it was asked for. Only once the normal launch is refused: the
        // tool then sees that name as `argv[0]`, as it does when cmd.exe finds it on PATH.
        // A batch file runs through `cmd.exe`, where `Command` has to do the escaping.
        Err(err)
            if mise_util::windows_process::is_command_line_too_long(&err)
                && !is_batch_file(&program) =>
        {
            debug!("command line too long, retrying as {}", requested.display());
            mise_util::windows_process::status_as(program.as_os_str(), &requested, &args)?
        }
        status => status.map_err(|err| crate::cmd::explain_spawn_error(&command, err))?,
    };
    match status.code() {
        Some(code) => Err(crate::request_exit(code)),
        None => Err(err!("command failed: terminated by signal")),
    }
}

/// How to start `script` when the OS cannot start it itself, as with a `.ps1` or `.vbs`: the
/// interpreter's path, the name it was looked up by, and its arguments up to and including the
/// script. `None` for a program the OS starts.
///
/// `powershell`, which is part of Windows, stands in for a `pwsh` that is not installed. With no
/// interpreter at all this fails, as launching a bare name would leave the search to Windows,
/// which looks in places this lookup does not.
#[cfg(all(windows, not(test)))]
fn script_command(
    script: &std::path::Path,
    lookup_path: Option<&std::ffi::OsStr>,
    cwd: &std::path::Path,
) -> Result<Option<(std::path::PathBuf, OsString, Vec<OsString>)>> {
    let Some(mut shell) = mise_util::shells::shell_from_extension(script) else {
        return Ok(None);
    };
    Settings::get().maybe_no_profile(&mut shell);
    let args = shell
        .split_off(1)
        .into_iter()
        .map(OsString::from)
        .chain(std::iter::once(script.as_os_str().to_owned()))
        .collect();
    if shell[0] == "pwsh" {
        shell.push("powershell".to_string());
    }
    let inherited_path = std::env::var_os(&*env::PATH_KEY);
    let path = lookup_path.or(inherited_path.as_deref());
    let find = |name: &str| {
        which::which_in_all(name, path, cwd)
            .ok()?
            .find(|candidate| !crate::file::is_active_mise_shim(candidate))
    };
    let (interpreter, name) = shell
        .iter()
        .find_map(|name| Some((find(name)?, name)))
        .ok_or_else(|| {
            err!(
                "cannot run {}: {} not found on PATH",
                crate::file::display_path(script),
                shell.join(" or ")
            )
        })?;
    Ok(Some((interpreter, name.into(), args)))
}

#[cfg(all(windows, not(test)))]
fn is_batch_file(program: &std::path::Path) -> bool {
    program.extension().is_some_and(|extension| {
        extension.eq_ignore_ascii_case("bat") || extension.eq_ignore_ascii_case("cmd")
    })
}

#[cfg(test)]
pub(crate) async fn exec_program<T, U>(
    program: T,
    args: U,
    env: BTreeMap<String, String>,
    env_remove: std::collections::BTreeSet<String>,
    _sandbox: &SandboxConfig,
    _shell_body_mode: bool,
    extras: &ExecExtras<'_>,
) -> Result<()>
where
    T: IntoExecutablePath,
    U: IntoIterator,
    U::Item: Into<OsString>,
{
    let ExecExtras {
        scrub_on_failure,
        configured_paths,
        skip_wrapper_dirs,
        supervise,
        flake_paths,
    } = *extras;
    trace!(
        "exec extras: scrub {scrub_on_failure:?}, configured paths {configured_paths:?}, skip wrapper dirs {skip_wrapper_dirs}, supervise {supervise}, flake paths {flake_paths:?}"
    );
    let mut cmd = cmd::cmd(program, args);
    for (k, v) in env.iter() {
        cmd = cmd.env(k, v);
    }
    for key in env_remove {
        cmd = cmd.env_remove(key);
    }
    let res = cmd.unchecked().run()?;
    match res.status.code() {
        Some(0) => Ok(()),
        Some(code) => Err(err!("command failed: exit code {}", code)),
        None => Err(err!("command failed: terminated by signal")),
    }
}

#[cfg(all(windows, not(test)))]
mod win_exec {
    use jdx_err::{Result, err};
    use winapi::shared::minwindef::{BOOL, DWORD, FALSE, TRUE};
    use winapi::um::consoleapi::SetConsoleCtrlHandler;
    // Windows way of creating a process is to just go ahead and pop a new process
    // with given program and args into existence. But in unix-land, it instead happens
    // in a two-step process where you first fork the process and then exec the new program,
    // essentially replacing the current process with the new one.
    // We use Windows API to set a Ctrl-C handler that does nothing, essentially attempting
    // to emulate the ctrl-c behavior by not handling it ourselves, and propagating it to
    // the child process to handle it instead.
    // This is the same way cargo does it in cargo run.
    unsafe extern "system" fn ctrlc_handler(_: DWORD) -> BOOL {
        // This is a no-op handler to prevent Ctrl-C from terminating the process.
        // It allows the child process to handle Ctrl-C instead.
        TRUE
    }

    pub(super) fn set_ctrlc_handler() -> Result<()> {
        if unsafe { SetConsoleCtrlHandler(Some(ctrlc_handler), TRUE) } == FALSE {
            Err(err!("Could not set Ctrl-C handler."))
        } else {
            Ok(())
        }
    }
}

fn parse_command(
    shell: &str,
    command: &Option<Vec<String>>,
    c: &Option<String>,
) -> (String, Vec<String>) {
    match (&command, &c) {
        (Some(command), _) => {
            let (program, args) = command.split_first().unwrap();
            (program.clone(), args.into())
        }
        _ => (
            shell.into(),
            vec![env::SHELL_COMMAND_FLAG.into(), c.clone().unwrap()],
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(nix_store)]
    #[test]
    fn fish_gets_the_values_a_hook_leaves() {
        let copies = [
            ("SET".to_string(), "__MISE_FISH_ENV_0".to_string()),
            ("GONE".to_string(), "__MISE_FISH_ENV_1".to_string()),
        ];
        let mut argv = fish_after_hook(&copies);
        argv.extend(
            [
                "/bin/sh",
                "-c",
                "echo \"${__MISE_FISH_ENV_0}|${__MISE_FISH_ENV_1-unset}\"",
            ]
            .map(OsString::from),
        );
        let output = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .env_clear()
            .env("SET", "from hook")
            .env("__MISE_FISH_ENV_0", "before")
            .env("__MISE_FISH_ENV_1", "before")
            .output()
            .unwrap();
        assert_eq!(output.stdout, b"from hook|unset\n", "{output:?}");
        assert!(is_shell_identifier("_A1"));
        assert!(!is_shell_identifier("1A"));
        assert!(!is_shell_identifier("A-B"));
    }

    #[test]
    fn fish_copies_of_granted_or_inherited_secrets_get_the_secret_name() {
        let granted = vec!["DEPLOY_KEY".to_string()];
        let inherited = std::collections::BTreeSet::from(["OLD_KEY".to_string()]);
        assert_eq!(
            fish_copy_name(0, "DEPLOY_KEY", &granted, &inherited),
            "__MISE_FISH_SECRET_0"
        );
        // restored by --allow-env from the live env, granted by a parent
        assert_eq!(
            fish_copy_name(1, "OLD_KEY", &[], &inherited),
            "__MISE_FISH_SECRET_1"
        );
        assert_eq!(
            fish_copy_name(2, "FLAG", &granted, &inherited),
            "__MISE_FISH_ENV_2"
        );
    }

    #[test]
    fn scrub_removes_the_listed_vars_from_the_process_env() {
        let keys = vec![
            "__MISE_TEST_SCRUB_SECRET".to_string(),
            "__MISE_TEST_SCRUB_FISH_0".to_string(),
        ];
        for key in &keys {
            env::set_var(key, "s3cr3t");
        }
        env::set_var("__MISE_TEST_SCRUB_KEEP", "kept");
        scrub_env(&keys);
        for key in &keys {
            assert!(std::env::var_os(key).is_none(), "{key} survived the scrub");
        }
        assert_eq!(
            std::env::var("__MISE_TEST_SCRUB_KEEP").as_deref(),
            Ok("kept")
        );
        scrub_env(&[]);
    }
}
