//! Running mise as a shim: find which tool the shim stands for and hand off to `mise exec`.

use crate::cli::exec::{Exec, ExecExtras, exec_program};
use crate::config::{
    CommandWrapper, CommandWrapperOptions, Config, Settings, WrapperDaemonCondition,
    WrapperDaemons, command_wrapper_source, insert_config_file_template_vars,
    load_command_wrappers,
};
use crate::file::display_path;
use crate::flake::FlakeLayer;
use crate::request_exit;
use crate::sandbox::SandboxConfig;
use crate::shims::*;
use crate::task::TaskDaemons;
use crate::toolset::{ResolveOptions, ToolVersion, Toolset, ToolsetBuilder};
use crate::{env, file};
use itertools::Itertools;
use jdx_err::{Result, bail};
#[cfg(windows)]
use path_absolutize::Absolutize;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

#[cfg(unix)]
mod fallback;
#[cfg(unix)]
pub(crate) mod replay;

enum ShimCommand {
    Tool(PathBuf),
    Wrapper(Box<CommandWrapper>, Option<RequiredDaemons>),
    SystemFallback(PathBuf),
    /// What a `PATH` lookup finds behind a wrapper-directory shim this project has no wrapper for.
    PathLookup(PathBuf),
}

/// The daemons a call of a command wrapper needs, with every template rendered.
struct RequiredDaemons {
    wrapper: String,
    daemons: TaskDaemons,
}

impl RequiredDaemons {
    async fn start(self, config: &Arc<Config>) -> Result<()> {
        // Boxed: this future is large, and most calls have no daemons.
        Box::pin(crate::daemons::tasks::start_for_wrapper(
            config,
            &self.wrapper,
            self.daemons,
        ))
        .await
    }
}

pub(crate) async fn handle_shim() -> Result<()> {
    // TODO: instead, check if bin is in shims dir
    let bin_name = *env::MISE_BIN_NAME;
    if env::is_mise_binary(bin_name) || cfg!(test) {
        return Ok(());
    }
    #[cfg(windows)]
    {
        let shim_path = invoked_shim_path();
        if env::var_path(env::MISE_SHIM_PATH_ENV)
            .as_ref()
            .is_some_and(|previous| {
                file::paths_eq(
                    &file::canonicalize_or_self(previous),
                    &file::canonicalize_or_self(&shim_path),
                )
            })
        {
            bail!(
                "recursive shim invocation detected for {bin_name}: {}",
                display_path(&shim_path)
            );
        }
        *env::MISE_SHIM_PATH.write().unwrap() = Some(shim_path.clone());
        env::set_var(env::MISE_SHIM_PATH_ENV, &shim_path);
    }
    #[cfg(unix)]
    let fallback_chain = fallback::Chain::take_inherited();
    let mut args = env::ARGS.read().unwrap().clone();
    apply_untrusted_config_setting(command_name_without_exe_suffix(bin_name), &args)?;
    let mut config = Config::get().await?;
    env::PREFER_OFFLINE.store(true, Ordering::Relaxed);
    trace!("shim[{bin_name}] args: {}", args.join(" "));
    // A fallback this process already handed the command to, and that sent it back here.
    #[cfg(unix)]
    let handed_off = |bin: &Path| fallback_chain.handed_off_to(bin_name, bin);
    #[cfg(not(unix))]
    let handed_off = |_: &Path| false;
    let completing =
        is_offline_completion(command_name_without_exe_suffix(&env::MISE_BIN_NAME), &args);
    // Completion gets no shell: a message about it would land on the line being typed.
    #[cfg(nix_store)]
    let layer = match completing {
        true => None,
        false => {
            let sandboxed = SandboxConfig::from_settings_and_cli(
                &Settings::get().sandbox,
                false,
                SandboxConfig::default(),
            )
            .is_active();
            crate::flake::shim_layer(&config, bin_name, sandboxed).await
        }
    };
    #[cfg(not(nix_store))]
    let layer: Option<FlakeLayer> = None;
    let (mut command, mut ts) = which_shim(
        &mut config,
        &env::MISE_BIN_NAME,
        &args,
        layer.as_ref(),
        &handed_off,
    )
    .await?;
    // A due `auto_update` upgrades this shim's tool before it runs, so look
    // the binary up again to launch the new version. Never while completing.
    // Nor for a shim that only passes the command on: the binary it runs is not this shim's tool.
    let shim_name = command_name_without_exe_suffix(&env::MISE_BIN_NAME);
    if !matches!(command, ShimCommand::PathLookup(_))
        && !completing
        && super::tool_update::update_before_launch(&config, &ts, shim_name).await
    {
        config = Config::reset().await?;
        (command, ts) = which_shim(
            &mut config,
            &env::MISE_BIN_NAME,
            &args,
            layer.as_ref(),
            &handed_off,
        )
        .await?;
    }
    let (bin, wrapper) = match command {
        ShimCommand::Tool(bin) => (bin, None),
        ShimCommand::Wrapper(wrapper, daemons) => {
            // Completing a word must not start anything.
            if let Some(daemons) = daemons
                && !completing
            {
                daemons.start(&config).await?;
            }
            (PathBuf::from(wrapper.command()), Some(wrapper))
        }
        ShimCommand::SystemFallback(bin) => {
            #[cfg(unix)]
            fallback_chain.record(bin_name, &file::canonicalize_or_self(&bin))?;
            (bin, None)
        }
        ShimCommand::PathLookup(bin) => {
            #[cfg(unix)]
            fallback_chain.record(bin_name, &file::canonicalize_or_self(&bin))?;
            return pass_on(bin, args).await;
        }
    };
    args[0] = bin.to_string_lossy().to_string();
    if let Some(wrapper) = &wrapper {
        args.splice(1..1, wrapper.args().iter().cloned());
    }
    env::set_var("__MISE_SHIM", "1");
    let exec = Exec {
        tool: vec![],
        c: None,
        command: Some(args),
        jobs: None,
        raw: false,
        no_deps: true, // Skip deps for shims to avoid performance impact
        fresh_env: false,
        deny_all: false,
        deny_read: false,
        deny_write: false,
        deny_net: false,
        deny_unix: false,
        deny_env: false,
        allow_read: vec![],
        allow_write: vec![],
        allow_net: vec![],
        allow_connect_port: vec![],
        allow_unix: vec![],
        allow_env: vec![],
        secrets: vec![],
        secrets_all: false,
        flake: Default::default(),
        native_shim_completion: false,
    };
    time!("shim exec");
    if let Some(wrapper) = wrapper {
        #[cfg(unix)]
        replay::arm(&config, &ts, shim_name, &wrapper, completing);
        // A terminal that inherited this one's session has not seen the warning.
        #[cfg(nix_store)]
        if layer.as_ref().is_some_and(|layer| layer.needs_warning) {
            replay::disarm("the flake shell needs a warning");
        }
        exec.run_with_command_wrapper(
            config,
            ts,
            with_active_command_wrapper(
                shim_name,
                wrapper.command(),
                wrapper
                    .env()
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
            ),
            layer,
        )
        .await?;
    } else {
        exec.run_with_toolset(config, ts, layer).await?;
    }
    Err(request_exit(0))
}

/// Makes config loading leave untrusted files out when `shims.untrusted_config` is `skip`.
/// Called before a shim loads any config, with the command it was run as. Completion gets no
/// warning, which would land on the line being typed.
pub(crate) fn apply_untrusted_config_setting(shim_name: &str, args: &[String]) -> Result<()> {
    if Settings::try_get()?.shims.untrusted_config == "skip" {
        crate::config::skip_untrusted_configs_for_shim(!is_offline_completion(shim_name, args));
    }
    Ok(())
}

/// Runs what a wrapper-directory shim passes its command on to as if the shim were not there:
/// with the arguments and the environment the shim was given. That environment is the caller's,
/// so it holds a task's `_.path` and env or the tools of a `mise x tool@version`; the one mise
/// would build for this directory holds neither.
async fn pass_on(bin: PathBuf, args: Vec<String>) -> Result<()> {
    time!("shim pass on");
    exec_program(
        bin,
        args.into_iter().skip(1),
        BTreeMap::new(),
        BTreeSet::new(),
        &SandboxConfig::default(),
        false,
        &ExecExtras::default(),
    )
    .await?;
    Err(request_exit(0))
}

#[cfg(windows)]
fn invoked_shim_path() -> PathBuf {
    let argv0 = PathBuf::from(&*env::ARGV0);
    if argv0.is_absolute() {
        return argv0;
    }
    if argv0.components().count() > 1 {
        return argv0
            .absolutize()
            .map(|path| path.into_owned())
            .unwrap_or(argv0);
    }
    // A bare name does not say which file was started. `CreateProcess` appends only `.exe` and
    // Node's `execFile` passes the name on unchanged, while a `PATH` lookup also tries the other
    // `PATHEXT` extensions and finds a tool's own `npx.cmd` ahead of the `npx.exe` shim. Ask the
    // OS which file is running instead.
    std::env::current_exe().unwrap_or(argv0)
}

/// Fails when a tool that may provide `name` has no entry in the lockfile it must come from.
///
/// A shim runs one tool, so another tool without an entry only gets a warning: package managers
/// that mise runs for an install start shims too.
pub(crate) async fn require_lock_entries_for_command(
    config: &Arc<Config>,
    ts: &Toolset,
    name: &str,
) -> Result<()> {
    if !ts.lacks_lock_entries() {
        return Ok(());
    }
    let installed_with_command = ts.list_rtvs_with_bin(config, name).await?;
    ts.require_lock_entries(config, |ba| {
        ba.matches_bin_name(name)
            || crate::registry::REGISTRY
                .get(&ba.short)
                .is_some_and(|tool| tool.provides_bin(name))
            || installed_with_command.iter().any(|tv| tv.ba() == ba)
    })
}

/// Whether a selected but uninstalled tool version may provide `shim_name`: it is named after the
/// command, the registry lists the command as one of its bins, or another installed version of
/// the same tool provides it. Only a version that `counts` is looked at. Lookup errors count as
/// "no" so a leftover wrapper still falls through.
async fn missing_version_may_provide(
    config: &Arc<Config>,
    ts: &Toolset,
    shim_name: &str,
    bin_name: &str,
    counts: impl Fn(&ToolVersion) -> bool,
) -> bool {
    let mut missing = ts.list_missing_versions(config).await;
    missing.retain(counts);
    if missing.is_empty() {
        return false;
    }
    let installed = ts.list_installed_versions(config).await.unwrap_or_default();
    for tv in &missing {
        if tv.ba().matches_bin_name(shim_name)
            || crate::registry::REGISTRY
                .get(&tv.ba().short)
                .is_some_and(|tool| tool.provides_bin(shim_name))
        {
            return true;
        }
        for (p, installed_tv) in installed.iter().filter(|(p, _)| **p.ba() == *tv.ba()) {
            for name in [shim_name, bin_name].into_iter().unique() {
                if matches!(p.which(config, installed_tv, name).await, Ok(Some(_))) {
                    return true;
                }
            }
        }
    }
    false
}

/// Whether the flake shell in `ts` has the command, and no tool above that shell still has to be
/// installed for it. Then the command is looked up on the `PATH` that mise composes, as
/// `mise x -- <name>` does: that knows which tools go above the shell and which below, and
/// looks past the shims.
async fn flake_shell_provides(
    config: &Arc<Config>,
    ts: &Toolset,
    shim_name: &str,
    bin_name: &str,
) -> bool {
    let Some(flake) = &ts.flake else {
        return false;
    };
    first_on_path(shim_name, flake.path().iter()).is_some()
        && !missing_version_may_provide(config, ts, shim_name, bin_name, |tv| {
            !flake.is_above(tv.request.source())
        })
        .await
}

/// Whether this process was started through a shim in the command-wrappers dir: by its path when
/// it has one, otherwise the first entry of `path` that holds `bin_name`.
fn invoked_from_wrapper_dir(bin_name: &str, path: &[PathBuf]) -> bool {
    let argv0 = Path::new(&*env::ARGV0);
    if let Some(dir) = argv0.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        return file::is_command_wrapper_dir(dir);
    }
    first_on_path(bin_name, path.iter())
        .is_some_and(|bin| bin.parent().is_some_and(file::is_command_wrapper_dir))
}

/// The first `bin_name` a lookup on `dirs` finds, looked up as the platform does it. On Windows
/// that is with the `PATHEXT` extensions: a shim run as `cargo` is the file `cargo.exe`, and a
/// file named `cargo` with no extension is not a command.
fn first_on_path<'a>(bin_name: &str, dirs: impl Iterator<Item = &'a PathBuf>) -> Option<PathBuf> {
    let path = std::env::join_paths(dirs).ok()?;
    let cwd = crate::dirs::CWD.clone().unwrap_or_default();
    which::which_in_all(bin_name, Some(path), cwd).ok()?.next()
}

/// The first `bin_name` on this process's `PATH` outside the command-wrappers directories: what a
/// `PATH` lookup finds when a shim in those directories is not there. Only asked for a command
/// this project does not wrap.
///
/// Every project shares the wrapper directory, and it leads the `PATH` mise gives a project with
/// wrappers. A shim another project left there must not decide what runs here, so it passes the
/// command on to whatever comes next: a directory the user lists before the shims, a task's
/// `_.path`, a tool's own directory.
///
/// The lookup repeats the one that reached the shim, see [`looked_up_name`].
///
/// None when that is one of mise's shims, or nothing: the command then resolves as it does
/// through mise's ordinary shim.
fn bin_behind_wrapper_dirs(bin_name: &str) -> Option<PathBuf> {
    // `env::PATH` is this `PATH` without what a parent mise added, the wrapper directory and
    // the tool directories included, so it is not what the lookup ran on.
    program_on(
        bin_name,
        env::PATH_NON_PRISTINE
            .iter()
            .filter(|dir| !file::is_command_wrapper_dir(dir)),
    )
}

/// The first `bin_name` on `dirs`, unless it is one of mise's shims.
fn program_on<'a>(bin_name: &str, dirs: impl Iterator<Item = &'a PathBuf>) -> Option<PathBuf> {
    let bin = first_on_path(looked_up_name(bin_name), dirs)?;
    let mise_bin = file::canonicalize_or_self(&env::MISE_BIN);
    let is_mise_shim = is_shim_file(&bin)
        || file::is_active_mise_shim(&bin)
        || file::canonicalize_cached(&bin).is_some_and(|bin| bin == mise_bin);
    (!is_mise_shim).then_some(bin)
}

/// The name the lookup that reached this shim was for, where `bin_name` is the shim's file name
/// as it was started. It only differs from `bin_name` on Windows, where `cargo` and `cargo.exe`
/// are two lookups: `cargo` runs the first `cargo.exe`, `cargo.cmd` and so on that `PATH` holds,
/// directory by directory, and `cargo.exe` runs the first file of that name.
///
/// A shim started by a bare name was started by the name its caller looked up, which `cmd` and
/// a program that spawns `cargo` pass on as they got it. A shim started by its path was not:
/// PowerShell passes the path of the file it found for either name. That is taken for a lookup
/// of `cargo`, the usual one, so a `cargo.exe` typed in PowerShell runs what `cargo` does.
fn looked_up_name(bin_name: &str) -> &str {
    let started_by_path = Path::new(&*env::ARGV0)
        .parent()
        .is_some_and(|dir| !dir.as_os_str().is_empty());
    if started_by_path {
        command_name_without_exe_suffix(bin_name)
    } else {
        bin_name
    }
}

/// Apply the command wrapper for `mise x -- <name>` run by a native Windows shim.
///
/// `exe`- and `file`-mode shims on Windows are not mise itself: they run `mise x -- <name>` with
/// `__MISE_SHIM_PATH` naming themselves, so `handle_shim` never sees them. Left to `mise x`, the
/// wrapper is lost: the PATH lookup reaches the wrapper's own shim, skips it as the active shim,
/// and runs the real tool (#13671). When a wrapper applies, `command` is rewritten to run it and
/// the wrapper's environment is returned.
pub(crate) async fn apply_native_shim_command_wrapper(
    config: &mut Arc<Config>,
    ts: &mut Toolset,
    command: &mut Vec<String>,
) -> Result<Option<BTreeMap<String, String>>> {
    let Some(shim_path) = env::MISE_SHIM_PATH.read().unwrap().clone() else {
        return Ok(None);
    };
    let Some(program) = command.first() else {
        return Ok(None);
    };
    // A shim dispatches under its own name. The wrapper to apply is the one for that name, which
    // on Windows can differ from the typed command only in case.
    let Some(shim_name) = shim_path.file_stem().and_then(|stem| stem.to_str()) else {
        return Ok(None);
    };
    if !same_command_name(shim_name, program) {
        return Ok(None);
    }
    let install_command = !is_native_shim_completion(command);
    let Some((wrapper, daemons)) =
        command_wrapper_for(config, ts, shim_name, &command[1..], install_command).await?
    else {
        return Ok(None);
    };
    // Completing a word must not start anything.
    if let Some(daemons) = daemons
        && install_command
    {
        daemons.start(config).await?;
    }
    trace!("shim[{shim_name}] WRAPPER command: {}", wrapper.command());
    command[0] = wrapper.command().to_string();
    command.splice(1..1, wrapper.args().iter().cloned());
    Ok(Some(with_active_command_wrapper(
        shim_name,
        wrapper.command(),
        wrapper
            .env()
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    )))
}

/// Install the tool that provides `mise x -- <name>` run by a native shim.
///
/// `which_shim` never runs for such a shim, and `mise x` on its own installs every missing tool
/// the config lists. A config that only lists tools loads without trust, so this installs no
/// more than `which_shim` does: the configured tool that provides the command, and nothing
/// while completing.
pub(crate) async fn install_native_shim_command(
    config: &mut Arc<Config>,
    ts: &mut Toolset,
    command: &[String],
) -> Result<()> {
    if env::MISE_SHIM_PATH.read().unwrap().is_none() || is_native_shim_completion(command) {
        return Ok(());
    }
    let Some(program) = command.first() else {
        return Ok(());
    };
    install_missing_wrapper_command(config, ts, command_name_without_exe_suffix(program)).await
}

/// Whether `mise x -- <command>` is a native shim completing a word, which installs nothing,
/// as [`is_offline_completion`] keeps a shim that is mise itself from installing.
pub(crate) fn is_native_shim_completion(command: &[String]) -> bool {
    env::MISE_SHIM_PATH.read().unwrap().is_some()
        && command.first().is_some_and(|program| {
            is_offline_completion(command_name_without_exe_suffix(program), command)
        })
}

/// The command wrapper configured for `shim_name`, with its command installed first when
/// `install_command` is set and a tool provides it, and the daemons this call needs, which are
/// left to the caller to start. None while that wrapper's own command is
/// running, so the command finds the real tool instead of the wrapper again.
async fn command_wrapper_for(
    config: &mut Arc<Config>,
    ts: &mut Toolset,
    shim_name: &str,
    call_args: &[String],
    install_command: bool,
) -> Result<Option<(CommandWrapper, Option<RequiredDaemons>)>> {
    if is_active_command_wrapper(shim_name) {
        return Ok(None);
    }
    let wrappers = load_command_wrappers(
        &config.config_files,
        ts.versions.values().flat_map(|versions| &versions.requests),
    )?;
    validate_wrapper_names(wrappers.keys())?;
    // An exact match wins. macOS collisions are rejected above; Windows ones cannot both be shims.
    let wrapper = wrappers.get_key_value(shim_name).or_else(|| {
        wrappers
            .iter()
            .find(|(name, _)| same_command_name(name, shim_name))
    });
    let Some((name, wrapper)) = wrapper else {
        return Ok(None);
    };
    let (source, dir) = wrapper_source(config, name)?;
    let command = render_wrapper_command(config, wrapper, source.as_deref(), &dir)?;
    if command.trim().is_empty() {
        bail!(
            "command wrapper command rendered blank: {:?}",
            wrapper.command()
        );
    }
    // Naming itself is how a wrapper only adds `args`, `env` or `daemons`: the wrapper is skipped while its
    // command runs, so the name finds the real program. With none, the entry does nothing.
    if is_self_command(&command, shim_name)
        && wrapper.args().is_empty()
        && wrapper.env().is_empty()
        && wrapper.daemons().is_none()
    {
        bail!("command wrapper for {shim_name} cannot delegate to itself");
    }
    if install_command {
        install_missing_wrapper_command(config, ts, &command).await?;
    }
    let templated = wrapper
        .args()
        .iter()
        .chain(wrapper.env().values())
        .chain(wrapper.daemons().into_iter().flat_map(daemon_templates))
        .any(|value| crate::tera::contains_template_syntax(value));
    let required = |daemons| {
        Some(RequiredDaemons {
            wrapper: name.clone(),
            daemons: daemons?,
        })
    };
    if !templated {
        let daemons = wrapper
            .daemons()
            .map(|daemons| render_daemons(name, daemons, |value| Ok(value.to_string())))
            .transpose()?;
        return Ok(Some((
            CommandWrapper::Detailed(CommandWrapperOptions {
                command,
                args: wrapper.args().to_vec(),
                env: wrapper.env().clone(),
                daemons: None,
            }),
            required(daemons),
        )));
    }
    // The toolset context carries the resolved project `[env]`, which `config.tera_ctx` lacks.
    let mut ctx = with_source(ts.tera_ctx(config).await?.clone(), source.as_deref());
    // What the user typed after the command name, for everything but `command`.
    ctx.insert("argv", call_args);
    let args = wrapper
        .args()
        .iter()
        .map(|arg| render_template(arg, &ctx, &dir, source.as_deref()))
        .collect::<Result<Vec<_>>>()?;
    let env = wrapper
        .env()
        .iter()
        .map(|(key, value)| {
            Ok((
                key.clone(),
                render_template(value, &ctx, &dir, source.as_deref())?,
            ))
        })
        .collect::<Result<_>>()?;
    let daemons = wrapper
        .daemons()
        .map(|daemons| {
            render_daemons(name, daemons, |value| {
                render_template(value, &ctx, &dir, source.as_deref())
            })
        })
        .transpose()?;
    Ok(Some((
        CommandWrapper::Detailed(CommandWrapperOptions {
            command,
            args,
            env,
            daemons: None,
        }),
        required(daemons),
    )))
}

/// The values of a wrapper's `daemons` that can be templates.
fn daemon_templates(daemons: &WrapperDaemons) -> Vec<&String> {
    match daemons {
        WrapperDaemons::All(_) => vec![],
        WrapperDaemons::One(name) => vec![name],
        WrapperDaemons::Many(names) => names.iter().collect(),
        WrapperDaemons::When(conditions) => conditions
            .values()
            .filter_map(|condition| match condition {
                WrapperDaemonCondition::Always(_) => None,
                WrapperDaemonCondition::Template(template) => Some(template),
            })
            .collect(),
    }
}

/// The daemons this call of the wrapper for `wrapper` requires, in the form a task gives them.
fn render_daemons(
    wrapper: &str,
    daemons: &WrapperDaemons,
    render: impl Fn(&str) -> Result<String>,
) -> Result<TaskDaemons> {
    let mut names = vec![];
    match daemons {
        WrapperDaemons::All(all) => return Ok(TaskDaemons::All(*all)),
        WrapperDaemons::One(name) => names.push(render(name)?.as_str().into()),
        WrapperDaemons::Many(all) => {
            for name in all {
                names.push(render(name)?.as_str().into());
            }
        }
        WrapperDaemons::When(conditions) => {
            for (name, condition) in conditions {
                let required = match condition {
                    WrapperDaemonCondition::Always(required) => *required,
                    WrapperDaemonCondition::Template(template) => {
                        let rendered = render(template)?;
                        match rendered.trim() {
                            "true" => true,
                            // An `{% if %}` that does not match renders nothing.
                            "false" | "" => false,
                            _ => bail!(
                                "command wrapper for {wrapper}: daemons.{name} must be true or false, got {rendered:?}"
                            ),
                        }
                    }
                };
                if required {
                    names.push(name.as_str().into());
                }
            }
        }
    }
    Ok(TaskDaemons::Names(names))
}

/// The file that declares the wrapper for `name`, and the directory its values render from.
/// Like the file's other values, a wrapper renders with its file's `config_root` and resolves
/// relative paths from the file's directory.
fn wrapper_source(config: &Config, name: &str) -> Result<(Option<PathBuf>, PathBuf)> {
    let source = command_wrapper_source(&config.config_files, name)?;
    let dir = match source.as_deref().and_then(Path::parent) {
        Some(dir) => dir.to_path_buf(),
        None => env::current_dir()?,
    };
    Ok((source, dir))
}

/// `ctx` with the variables of the file that declares the wrapper.
fn with_source(mut ctx: tera::Context, source: Option<&Path>) -> tera::Context {
    if let Some(source) = source {
        insert_config_file_template_vars(&mut ctx, source);
    }
    ctx
}

/// `command` renders from `vars` and the process environment only: the full toolset context
/// needs the project's tools installed, and the command may be what installs them.
fn render_wrapper_command(
    config: &Config,
    wrapper: &CommandWrapper,
    source: Option<&Path>,
    dir: &Path,
) -> Result<String> {
    render_template(
        wrapper.command(),
        &with_source(config.tera_ctx.clone(), source),
        dir,
        source,
    )
}

/// Render a wrapper value as a template, so a wrapper can use `vars` and the path functions
/// like a task. Values without template syntax are left untouched. `source` is the file that
/// declares the wrapper; one from global or system config keeps `env` in safe mode.
fn render_template(
    input: &str,
    ctx: &tera::Context,
    dir: &Path,
    source: Option<&Path>,
) -> Result<String> {
    if !crate::tera::contains_template_syntax(input) {
        return Ok(input.to_string());
    }
    let mut tera = crate::tera::get_tera(Some(dir));
    Ok(match source {
        Some(source) => crate::tera::render_config_str(&mut tera, input, ctx, source)?,
        None => crate::tera::render_str(&mut tera, input, ctx)?,
    })
}

/// What `exec_program` compares two `PATH` entries by.
fn lookup_key(dir: &Path) -> PathBuf {
    if cfg!(windows) {
        let dir = file::replace_path(dir).to_string_lossy().to_lowercase();
        PathBuf::from(dir.replace('/', "\\"))
    } else {
        dir.to_path_buf()
    }
}

/// The program a wrapper naming itself ran, for what it starts under its own name: looked up as
/// `mise x` looks it up, with the directories mise adds ahead of the inherited ones.
async fn self_wrapped_program(
    config: &Arc<Config>,
    ts: &Toolset,
    bin_name: &str,
) -> Result<Option<PathBuf>> {
    let (_, _, configured) = ts.env_with_path_removals_and_paths(config).await?;
    let configured: HashSet<_> = configured.iter().map(|dir| lookup_key(dir)).collect();
    let pristine: HashSet<_> = env::PATH
        .iter()
        .map(|dir| lookup_key(dir))
        .filter(|dir| !configured.contains(dir))
        .collect();
    let shims = file::ShimsDirs::current();
    let (added, inherited): (Vec<_>, Vec<_>) = env::PATH_NON_PRISTINE
        .iter()
        .filter(|dir| !file::is_command_wrapper_dir(dir) && !shims.contains(dir))
        .partition(|dir| !pristine.contains(&lookup_key(dir)));
    // Look past what `exec_program` looks past, and no more: only the shim that is running.
    let path = std::env::join_paths(added.into_iter().chain(inherited))?;
    let cwd = crate::dirs::CWD.clone().unwrap_or_default();
    let found = which::which_in_all(looked_up_name(bin_name), Some(path), cwd)
        .ok()
        .and_then(|mut bins| bins.find(|bin| !file::is_active_mise_shim(bin)));
    Ok(found)
}

/// Shell completion invokes `usage complete-word` through the `usage` shim, and a usage-rs
/// tool's generated script invokes `<tool> __complete_word__` through that tool's shim. Either
/// should use the installed CLI or fail locally, never resolve a floating tool version,
/// auto-install, or update over the network while the user is pressing tab. `shim_name` has
/// the Windows executable suffix stripped.
pub(crate) fn is_offline_completion(shim_name: &str, args: &[String]) -> bool {
    let is_usage = if cfg!(windows) {
        shim_name.eq_ignore_ascii_case("usage")
    } else {
        shim_name == "usage"
    };
    (is_usage && args.get(1).is_some_and(|arg| arg == "complete-word"))
        || args.get(1).is_some_and(|arg| arg == "__complete_word__")
}

async fn which_shim(
    config: &mut Arc<Config>,
    bin_name: &str,
    args: &[String],
    layer: Option<&FlakeLayer>,
    handed_off: &(dyn Fn(&Path) -> bool + Sync),
) -> Result<(ShimCommand, Toolset)> {
    let shim_name = command_name_without_exe_suffix(bin_name);
    let completion_offline = is_offline_completion(shim_name, args);
    let resolve_options = if completion_offline {
        ResolveOptions {
            offline: true,
            ..Default::default()
        }
    } else {
        ResolveOptions::without_lockfile_warnings()
    };
    let task_tools = task_tool_args_from_env()?;
    let mut ts = ToolsetBuilder::new()
        .with_args(&task_tools)
        .with_resolve_options(resolve_options)
        .with_deferred_lazy_resolution()
        .build(config)
        .await?;
    if !completion_offline {
        require_lock_entries_for_command(config, &ts, shim_name).await?;
    }
    if let Some(layer) = layer {
        super::flake_args::apply(layer, &mut ts);
    }
    if let Some((wrapper, daemons)) =
        command_wrapper_for(config, &mut ts, shim_name, &args[1..], !completion_offline).await?
    {
        trace!("shim[{bin_name}] WRAPPER command: {}", wrapper.command());
        return Ok((ShimCommand::Wrapper(Box::new(wrapper), daemons), ts));
    }
    // No wrapper here, so a shim in the wrapper directory is another project's: pass the command
    // on. `mise x -- <name>` never picks such a shim, so this is a lookup on `PATH`.
    // What a wrapper naming itself starts under its own name gets the program the wrapper ran,
    // which may be in a `_.path` or venv directory.
    if invoked_from_wrapper_dir(bin_name, &env::PATH_NON_PRISTINE) {
        let bin = if !is_active_command_wrapper(shim_name) {
            bin_behind_wrapper_dirs(bin_name)
        } else if is_active_self_wrapper(shim_name) {
            self_wrapped_program(config, &ts, bin_name).await?
        } else {
            None
        };
        if let Some(bin) = bin {
            trace!("shim[{bin_name}] PATH {bin}", bin = display_path(&bin));
            return Ok((ShimCommand::PathLookup(bin), ts));
        }
    }
    if flake_shell_provides(config, &ts, shim_name, bin_name).await {
        trace!("shim[{bin_name}] looked up as mise x does: the flake shell has one");
        return Ok((ShimCommand::Tool(PathBuf::from(shim_name)), ts));
    }
    // A configured tool may intentionally override an executable bundled by another installed
    // tool (for example, a pinned npm overrides Node's npm). Install a missing provider declared
    // by the registry before resolving an incidental installed provider.
    if !completion_offline
        && Settings::get().not_found_auto_install
        && ts
            .should_install_missing_registry_bin_provider(config, shim_name)
            .await?
    {
        for tv in ts
            .install_missing_bin(config, shim_name, true)
            .await?
            .unwrap_or_default()
        {
            let p = tv.backend()?;
            if let Some(bin) =
                backend_which_shim(p.as_ref(), config, &tv, shim_name, bin_name).await?
            {
                trace!(
                    "shim[{bin_name}] REGISTRY ToolVersion: {tv} bin: {bin}",
                    bin = display_path(&bin)
                );
                return Ok((ShimCommand::Tool(bin), ts));
            }
        }
    }
    for lookup_name in [shim_name, bin_name].into_iter().unique() {
        if let Some((p, tv)) = ts.which(config, lookup_name).await
            && let Some(bin) = p.which(config, &tv, lookup_name).await?
        {
            trace!(
                "shim[{bin_name}] ToolVersion: {tv} bin: {bin}",
                bin = display_path(&bin)
            );
            return Ok((ShimCommand::Tool(bin), ts));
        }
    }
    // Lazy tools are explicit fallback providers. They install on first shim use even when
    // general not-found auto-install is disabled, but only after configured/project providers
    // and already-installed tools have had a chance to win.
    if !completion_offline && ts.has_missing_lazy_bin_provider(config, shim_name).await? {
        for tv in ts
            .install_missing_lazy_bin(config, shim_name)
            .await?
            .unwrap_or_default()
        {
            let backend = tv.backend()?;
            if let Some(bin) =
                backend_which_shim(backend.as_ref(), config, &tv, shim_name, bin_name).await?
            {
                trace!(
                    "shim[{bin_name}] LAZY ToolVersion: {tv} bin: {bin}",
                    bin = display_path(&bin)
                );
                return Ok((ShimCommand::Tool(bin), ts));
            }
        }
    }
    // Auto-installing here would download a tool over the network; skip it for
    // offline completion so `usage complete-word` fails locally instead.
    if !completion_offline && Settings::get().not_found_auto_install {
        for tv in ts
            .install_missing_bin(config, shim_name, true)
            .await?
            .unwrap_or_default()
        {
            let p = tv.backend()?;
            if let Some(bin) =
                backend_which_shim(p.as_ref(), config, &tv, shim_name, bin_name).await?
            {
                trace!(
                    "shim[{bin_name}] NOT_FOUND ToolVersion: {tv} bin: {bin}",
                    bin = display_path(&bin)
                );
                return Ok((ShimCommand::Tool(bin), ts));
            }
        }
    }
    // fallback for "system"
    // A wrapper shim left by another project must not turn a plain command into an error.
    // Only when no missing tool version could provide this command: that must still fail.
    // Installed tools were tried above.
    let inactive_wrapper = invoked_from_wrapper_dir(bin_name, &env::PATH)
        && !missing_version_may_provide(config, &ts, shim_name, bin_name, |_| true).await;
    if (Settings::get().not_found_system_fallback || inactive_wrapper)
        && let Some(bin) = system_fallback_bin(bin_name, handed_off)
    {
        trace!("shim[{bin_name}] SYSTEM {bin}", bin = display_path(&bin));
        return Ok((ShimCommand::SystemFallback(bin), ts));
    }
    let mut tvs = ts.list_rtvs_with_bin(config, shim_name).await?;
    if tvs.is_empty() && shim_name != bin_name {
        tvs = ts.list_rtvs_with_bin(config, bin_name).await?;
    }
    // A configured tool with a missing version that may provide this command keeps its own error:
    // another installed tool shipping the same executable must not stand in for a pinned one.
    if !missing_version_may_provide(config, &ts, shim_name, bin_name, |_| true).await
        && let Some(bin) =
            crate::shims::installed_fallback_bin(config, &mut ts, &tvs, shim_name, bin_name).await?
    {
        return Ok((ShimCommand::Tool(bin), ts));
    }
    match err_no_version_set(config, ts, shim_name, tvs).await {
        Ok(_) => unreachable!("err_no_version_set always returns an error"),
        Err(err) => Err(err),
    }
}

/// The program a shim passes the command on to when no tool provides it: an executable of the
/// same name on `PATH` that does not lead back to mise.
///
/// A shim run by name runs because nothing earlier on `PATH` took the command. A shim run by its
/// path was handed the command by something, often a program earlier on `PATH` that found the shim
/// with `command -v` and execs it. Either way the next program is one after mise's shim on the
/// `PATH` the command was looked up on: one before it would be handed the command it has just
/// passed on, and the two would pass it back and forth. That is this process's `PATH`, which
/// `mise x` and tasks reorder (the command wrapper directory goes first), while the programs are
/// searched for on the inherited one, which may also hold directories this `PATH` dropped. A
/// program in neither place after the shim is still better than an error, so it is the last
/// resort.
///
/// Which program before the shim handed the command on cannot be told from `PATH` alone, so a
/// program this process already handed the command to, and that sent it back, goes last unless
/// it comes after the shim: a program there may exec itself again on purpose, as
/// `bash -c 'bash ...'` does.
fn system_fallback_bin(bin_name: &str, handed_off: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let mise_bin = file::canonicalize_or_self(&env::MISE_BIN);
    let shims = file::ShimsDirs::current();
    let is_mise_dir = |dir: &Path| shims.contains(dir) || file::is_command_wrapper_dir(dir);
    let is_mise_shim = |bin: &Path| {
        file::is_active_mise_shim(bin)
            // A symlink to the mise binary is a shim, whichever directory it is in.
            || file::canonicalize_cached(bin).is_some_and(|bin| bin == mise_bin)
    };
    let cwd = crate::dirs::CWD.clone().unwrap_or_default();
    let shim_on_path = MiseShimOnPath::find(bin_name, &cwd, |bin| {
        bin.parent().is_some_and(is_mise_dir) || is_mise_shim(bin)
    });
    let programs = env::PATH.iter().filter_map(|dir| {
        if is_mise_dir(dir) {
            return None;
        }
        let bin = dir.join(bin_name);
        if !bin.is_file() || !file::is_executable(&bin) || is_mise_shim(&bin) {
            return None;
        }
        let place = match shim_on_path.place(dir, &cwd) {
            Place::AfterShim => Place::AfterShim,
            _ if handed_off(&file::canonicalize_or_self(&bin)) => Place::HandedOffBefore,
            place => place,
        };
        Some((bin, place))
    });
    next_program(programs)
}

/// Where the first mise shim is that a lookup of `bin_name` on this process's `PATH` finds, as the
/// platform looks it up (on Windows with the `PATHEXT` extensions).
///
/// Each entry is looked up on its own, so a relative entry needs no comparison with the absolute
/// path a lookup returns.
struct MiseShimOnPath {
    /// The entries before the shim, by the directory they name: another spelling of one of them
    /// later on `PATH`, such as a symlink or a path with `..`, is still a directory the lookup
    /// passed.
    passed: HashSet<PathBuf>,
    /// The entries after the shim, by [`path_entry_key`]. Empty when the lookup finds no shim, as
    /// for a shim run by its path from a directory not on `PATH`.
    after: HashSet<PathBuf>,
}

impl MiseShimOnPath {
    fn find(bin_name: &str, cwd: &Path, leads_to_mise: impl Fn(&Path) -> bool) -> Self {
        let name = looked_up_name(bin_name);
        let mut dirs = env::PATH_NON_PRISTINE.iter();
        let mut passed = HashSet::new();
        for dir in dirs.by_ref() {
            if which::which_in(name, Some(dir), cwd).is_ok_and(|bin| leads_to_mise(&bin)) {
                let after = dirs.map(|dir| path_entry_key(dir, cwd)).collect();
                return Self { passed, after };
            }
            passed.insert(dir_identity(dir, cwd));
        }
        Self {
            passed,
            after: HashSet::new(),
        }
    }

    fn place(&self, dir: &Path, cwd: &Path) -> Place {
        if !self.after.contains(&path_entry_key(dir, cwd)) {
            Place::Elsewhere
        } else if self.passed.contains(&dir_identity(dir, cwd)) {
            Place::AgainAfterShim
        } else {
            Place::AfterShim
        }
    }
}

/// Where a program's directory is on the `PATH` the command was looked up on.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Place {
    /// After mise's shim, and not passed on the way to it.
    AfterShim,
    /// After mise's shim, but also passed on the way to it, under this or another name: the same
    /// directory as one before the shim, which may hold the program that handed the command on,
    /// or may hold the real program under an alias such as `/bin` for `/usr/bin`.
    AgainAfterShim,
    /// Before mise's shim only, or not on that `PATH`.
    Elsewhere,
    /// Not after mise's shim, and this process already handed the command to it.
    HandedOffBefore,
}

/// A `PATH` entry as a lookup from `cwd` uses it: a relative entry names a directory under `cwd`.
fn path_entry_key(dir: &Path, cwd: &Path) -> PathBuf {
    lookup_key(&cwd.join(dir))
}

/// The directory a `PATH` entry names, whatever its spelling.
fn dir_identity(dir: &Path, cwd: &Path) -> PathBuf {
    lookup_key(&file::canonicalize_path_entry_or_self(&cwd.join(dir)))
}

/// The first program after mise's shim in a directory not passed on the way to it, else the first
/// one after the shim in a directory that was, else the first other program, else the first one
/// this process already handed the command to. Programs are looked at in order and no further than
/// the one chosen: a `PATH` entry can be a slow mount.
fn next_program(programs: impl IntoIterator<Item = (PathBuf, Place)>) -> Option<PathBuf> {
    let mut again_after_shim = None;
    let mut elsewhere = None;
    let mut handed_off_before = None;
    for (bin, place) in programs {
        match place {
            Place::AfterShim => return Some(bin),
            Place::AgainAfterShim => again_after_shim.get_or_insert(bin),
            Place::Elsewhere => elsewhere.get_or_insert(bin),
            Place::HandedOffBefore => handed_off_before.get_or_insert(bin),
        };
    }
    again_after_shim.or(elsewhere).or(handed_off_before)
}

#[cfg(test)]
mod fallback_order_tests {
    use super::Place::{self, AfterShim, AgainAfterShim, Elsewhere, HandedOffBefore};
    use super::next_program;
    use std::path::PathBuf;

    fn program(dir: &str, place: Place) -> (PathBuf, Place) {
        (PathBuf::from(dir), place)
    }

    #[test]
    fn a_program_after_the_shim_wins_over_one_before_it() {
        let programs = [
            program("/wrapper", Elsewhere),
            program("/usr/bin", AfterShim),
        ];
        assert_eq!(next_program(programs), Some(PathBuf::from("/usr/bin")));
    }

    #[test]
    fn a_program_ahead_of_the_shim_is_the_last_resort() {
        let programs = [program("/wrapper", Elsewhere), program("/other", Elsewhere)];
        assert_eq!(next_program(programs), Some(PathBuf::from("/wrapper")));
    }

    #[test]
    fn a_directory_listed_again_after_the_shim_loses_to_a_new_one() {
        // PATH=/wrapper:shims:/wrapper:/usr/bin
        let programs = [
            program("/wrapper", AgainAfterShim),
            program("/usr/bin", AfterShim),
        ];
        assert_eq!(next_program(programs), Some(PathBuf::from("/usr/bin")));
    }

    #[test]
    fn a_directory_listed_again_after_the_shim_wins_over_one_only_before_it() {
        // PATH=/wrapper:/bin:shims:/usr/bin with /bin a symlink to /usr/bin
        let programs = [
            program("/wrapper", Elsewhere),
            program("/bin", AgainAfterShim),
            program("/usr/bin", AgainAfterShim),
        ];
        assert_eq!(next_program(programs), Some(PathBuf::from("/bin")));
    }

    #[test]
    fn a_program_that_sent_the_command_back_goes_last() {
        // PATH=/real:/wrapper:shims:/wrapper, after the wrapper sent the command back once.
        let programs = [
            program("/real", Elsewhere),
            program("/wrapper", HandedOffBefore),
            program("/wrapper", HandedOffBefore),
        ];
        assert_eq!(next_program(programs), Some(PathBuf::from("/real")));
        let programs = [program("/wrapper", HandedOffBefore)];
        assert_eq!(next_program(programs), Some(PathBuf::from("/wrapper")));
    }

    #[test]
    fn inherited_order_holds_among_programs_after_the_shim() {
        // `mise x` puts the command wrapper directory first, so `~/.cargo/bin`, which the
        // inherited PATH lists ahead of the shims directory, comes after the shim mise reached.
        let programs = [
            program("/home/me/.cargo/bin", AfterShim),
            program("/usr/bin", AfterShim),
        ];
        assert_eq!(
            next_program(programs),
            Some(PathBuf::from("/home/me/.cargo/bin"))
        );
    }

    #[test]
    fn programs_after_the_chosen_one_are_not_looked_at() {
        let programs = [program("/usr/bin", AfterShim)]
            .into_iter()
            .chain(std::iter::from_fn(|| {
                panic!("looked past the chosen program")
            }));
        assert_eq!(next_program(programs), Some(PathBuf::from("/usr/bin")));
    }

    #[test]
    fn nothing_to_run() {
        assert_eq!(next_program([]), None);
    }
}

#[cfg(test)]
mod daemon_tests {
    use super::*;

    fn render(daemons: &str) -> Result<TaskDaemons> {
        #[derive(serde::Deserialize)]
        struct Wrapper {
            daemons: WrapperDaemons,
        }
        let wrapper: Wrapper = toml::from_str(daemons).unwrap();
        let mut ctx = tera::Context::new();
        ctx.insert("argv", &["chat", "hi"]);
        render_daemons("mycli", &wrapper.daemons, |value| {
            render_template(value, &ctx, Path::new("/"), None)
        })
    }

    fn names(names: &[&str]) -> TaskDaemons {
        TaskDaemons::Names(names.iter().map(|name| (*name).into()).collect())
    }

    #[test]
    fn unconditional_forms_match_a_task() {
        assert_eq!(render("daemons = true").unwrap(), TaskDaemons::All(true));
        assert_eq!(render("daemons = 'db'").unwrap(), names(&["db"]));
        assert_eq!(
            render("daemons = ['db', '{{ argv[1] }}']").unwrap(),
            names(&["db", "hi"])
        );
    }

    #[test]
    fn conditions_pick_the_daemons_of_a_call() {
        let daemons = r#"
[daemons]
ollama = "{{ argv[0] == 'chat' }}"
db = "{{ argv[0] == 'migrate' }}"
queue = "{% if argv[0] == 'work' %}true{% endif %}"
cache = true
search = false
"#;
        assert_eq!(render(daemons).unwrap(), names(&["ollama", "cache"]));
    }

    #[test]
    fn a_condition_is_true_or_false() {
        let err = render("daemons = { name = 'api', stop = 'after' }").unwrap_err();
        assert_eq!(
            err.to_string(),
            "command wrapper for mycli: daemons.name must be true or false, got \"api\""
        );
    }
}

#[cfg(test)]
mod completion_tests {
    use super::is_offline_completion;

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    #[test]
    fn usage_complete_word_is_offline() {
        assert!(is_offline_completion(
            "usage",
            &args(&["usage", "complete-word"])
        ));
    }

    #[test]
    fn a_forwarded_usage_rs_request_is_offline_for_any_shim() {
        assert!(is_offline_completion(
            "aube",
            &args(&["aube", "__complete_word__"])
        ));
    }

    #[test]
    fn ordinary_shim_invocations_are_not_offline() {
        assert!(!is_offline_completion("aube", &args(&["aube", "install"])));
        assert!(!is_offline_completion(
            "node",
            &args(&["node", "complete-word"])
        ));
    }
}
