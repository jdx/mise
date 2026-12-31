use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use jdx_err::{Result, bail};

use crate::args::ToolArg;
use crate::config::{Config, Settings, SettingsExt};
use crate::tool_update::{self, Tick, Updater};
use crate::toolset::{ConfigScope, ResolveOptions, Toolset, ToolsetBuilder};
use crate::{dirs, env};

/// A service pass that takes longer than this (a hook waiting on input, a
/// hung download) is stopped, so the next pass can update the other tools.
const TICK_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Update globally configured tools for `auto_update`.
///
/// With a tool, upgrade it within its global config request. A shim or
/// `mise x` runs this before launching a tool whose check is due. Updates run
/// one at a time.
///
/// With `--watch`, run as the `tool-update` service: check every opted-in tool
/// once an hour and update the ones that are due. Declare the service with:
///
///     [bootstrap.services.mise-tool-update]
///     builtin = "tool-update"
#[derive(Debug, usage_rs::Args)]
#[usage(hide = true, verbatim_doc_comment)]
pub(crate) struct ToolUpdate {
    #[usage(value_name = "TOOL")]
    tool: Option<ToolArg>,

    /// Run until stopped, updating due tools once an hour
    #[usage(long, conflicts = "tool")]
    watch: bool,

    /// Update every opted-in tool that is due, once (one `--watch` pass)
    #[usage(long, hide = true, conflicts = "tool")]
    due: bool,

    /// The tool id the launch claimed the check under; the result is recorded
    /// there, so `mise doctor` finds it under the same id
    #[usage(long, hide = true)]
    id: Option<String>,

    /// Started detached from a shell prompt: stop the update if it runs longer
    /// than a service pass may
    #[usage(long, hide = true, conflicts = "watch", conflicts = "due")]
    background: bool,
}

/// At a prompt, start a detached update of each opted-in tool in `ts` whose
/// check is due, so activated shells, where tools run straight from `PATH`,
/// stay current without the `tool-update` service. The prompt never waits: the
/// update runs on its own, and the new version is picked up once the shell
/// re-resolves its environment. Output is discarded; a failure is recorded for
/// `mise doctor`.
pub(crate) fn update_in_background(config: &Arc<Config>, ts: &Toolset) {
    if tool_update::any_opted_in(ts) {
        start_due_updates(ts);
    }
    // Prompts that change nothing exit before loading config, so they go
    // through the full path again only once a check is due.
    tool_update::record_prompt_check(config);
}

fn start_due_updates(ts: &Toolset) {
    // Versions of one tool share a check marker. Movable ones go first, so a
    // pin beside them does not claim the check and leave them waiting.
    let mut versions = ts.list_current_versions();
    versions.sort_by_key(|(_, tv)| !tool_update::updatable(tv));
    for (backend, tv) in versions {
        // An update moves an installed tool forward. A missing one, lazy or not,
        // is left to the install paths: like the rest of hook-env, a prompt
        // never installs. Skipped before the claim, so no process or lookup starts.
        if backend.list_installed_versions().is_empty() {
            continue;
        }
        if !tool_update::is_due(&tv.request, Updater::Launch) {
            continue;
        }
        let Some(tool_id) = tool_update::claim_due_request(&tv.request, Updater::Launch) else {
            continue;
        };
        // An exact pin is checked all the same, so it does not stay due and
        // send every hour's prompt through the full path.
        if !tool_update::updatable(&tv) {
            continue;
        }
        if let Err(err) = spawn_detached(&tv.ba().short, &tool_id) {
            // The claim stays, so a failure that persists (resource limits, a
            // moved executable) warns once per interval, not at every prompt.
            warn!("could not start an update of {tool_id}: {err}");
            tool_update::record_result(&tool_id, &Err(jdx_err::err!("could not start it: {err}")));
        }
    }
}

/// Start `mise __tool-update` in its own process group (a detached process on
/// Windows) with no output, so the shell neither lists it as a job nor waits
/// for it.
fn spawn_detached(tool: &str, tool_id: &str) -> std::io::Result<()> {
    let mut command = update_command(&[tool, "--id", tool_id, "--background"]);
    command.stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS | CREATE_NO_WINDOW);
    }
    command.spawn().map(drop)
}

impl ToolUpdate {
    /// The watcher, which runs as a service and has no terminal reading it.
    pub(crate) fn is_watch(&self) -> bool {
        self.watch
    }

    pub(crate) async fn run(self) -> Result<()> {
        if self.watch {
            return watch().await;
        }
        if self.due {
            return update_due_tools().await;
        }
        let Some(tool) = self.tool else {
            bail!("pass a tool or --watch");
        };
        let tool_id = self.id.unwrap_or_else(|| tool.ba.full_without_opts());
        if self.background {
            return update_in_background_process(tool, tool_id).await;
        }
        update_tool(tool, tool_id, false).await
    }
}

/// The detached process a prompt started. Nothing else supervises the update,
/// and it holds the update lock every launch's update waits on, so this process
/// runs the update as a child the way a service pass does: in its own process
/// group (a job object on Windows), stopped with everything it started, hooks
/// and downloads too, after the time a pass gets. That releases the lock and
/// records the failure for `mise doctor`; blocking waits inside the child can't
/// outlast it.
async fn update_in_background_process(tool: ToolArg, tool_id: String) -> Result<()> {
    // One at a time, and the clock starts after the wait: every due tool gets a
    // process, and they would otherwise spend each other's time.
    let _queue = tool_update::lock_background_update()?;
    // The update below runs in a new process, which is the new mise when this
    // one replaced it. A failure is also recorded for the tool, so `mise
    // doctor` shows why it did not update.
    if let Err(err) = super::self_update::update_before_tools().await {
        tool_update::record_result(&tool_id, &Err(jdx_err::err!("{err:#}")));
        return Err(err);
    }
    let started = std::time::Instant::now();
    let mut update =
        Tick::start(update_command(&[&tool.ba.short, "--id", &tool_id])).inspect_err(|err| {
            tool_update::record_result(&tool_id, &Err(jdx_err::err!("could not start it: {err:#}")))
        })?;
    let result = update.wait(TICK_TIMEOUT).await;
    // The child records its own failures; only a stop it could not report is
    // recorded here.
    if let Err(err) = &result
        && started.elapsed() >= TICK_TIMEOUT
    {
        tool_update::record_result(&tool_id, &Err(jdx_err::err!("{err:#}")));
    }
    result
}

async fn update_tool(tool: ToolArg, tool_id: String, in_pass: bool) -> Result<()> {
    if Settings::get().locked {
        debug!("tool-update: skipped, `locked` is set");
        return Ok(());
    }
    let result = async {
        let _lock = tool_update::lock_for_update()?;
        // Another update may have changed the global lockfile while this waited.
        Config::reset().await?;
        if in_pass {
            // Replaced by the real result below; left in place if the pass is
            // stopped first (timed out, service stopped).
            tool_update::record_result(
                &tool_id,
                &Err(jdx_err::err!(
                    "the update did not finish: it was stopped after {TICK_TIMEOUT:?} or the service stopped"
                )),
            );
        }
        super::upgrade::upgrade_global_tool(tool).await
    }
    .await;
    tool_update::record_result(&tool_id, &result);
    result
}

/// The `tool-update` service loop. Launches leave updates to it while it holds
/// the service lock. Each pass runs in a child started like a launch's update,
/// so the service's working directory and environment never reach it.
async fn watch() -> Result<()> {
    let _service = tool_update::lock_service()?;
    info!("tool-update: checking opted-in tools every hour");
    let mut stop = std::pin::pin!(stop_signal());
    loop {
        // A pass that can't even start (the mise executable moved, say) won't
        // start next hour either: exit, so the lock is released and launches
        // update again, and let the service manager decide about restarting.
        let mut tick = Tick::start(update_command(&["--due"]))?;
        let finished = tokio::select! {
            result = tick.wait(TICK_TIMEOUT) => Some(result),
            _ = &mut stop => None,
        };
        match finished {
            Some(Ok(())) => {}
            Some(Err(err)) => warn!("tool-update: {err:#}"),
            None => {
                tick.kill();
                return Ok(());
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(tool_update::MIN_CHECK_DURATION) => {}
            _ = &mut stop => return Ok(()),
        }
    }
}

/// Resolves when the service manager asks the service to stop.
async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = terminate.recv() => {}
                    _ = tokio::signal::ctrl_c() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        // Stopping the service ends this process, and with it the job that
        // holds the pass's process tree.
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// One service pass: update each opted-in global tool whose check is due.
/// Each opted-in request resolves on its own, so a tool whose versions can't
/// be looked up doesn't stop the others; requests overridden by the
/// environment (`MISE_*_VERSION`) still count.
async fn update_due_tools() -> Result<()> {
    // Before claiming anything, so the tools are checked as soon as it's off.
    if Settings::get().locked {
        debug!("tool-update: skipped, `locked` is set");
        return Ok(());
    }
    // Tools update with the new mise, or not at all this time. This process
    // still runs the old code, so a pass that updated mise continues in a
    // new one. The failure of a mise update is recorded for `mise doctor`.
    if super::self_update::update_before_tools().await? {
        // Not a `Tick`: that starts its own process group, which the watcher
        // could no longer stop. This child stays in this pass's group (and job
        // on Windows), so a timeout or shutdown of the pass reaches it too.
        let mut command = update_command(&["--due"]);
        command.env("MISE_TASK_PGID_MANAGED", "1");
        let status = tokio::process::Command::from(command).status().await?;
        if !status.success() {
            bail!("updating due tools with the new mise failed ({status})");
        }
        return Ok(());
    }
    let config = Config::get().await?;
    let global = ToolsetBuilder::new()
        .with_scope(ConfigScope::GlobalOnly)
        .without_runtime_env()
        .build_unresolved(&config)?;
    // One check per tool: the upgrade covers every opted-in version of it,
    // and they all share the tool's check marker.
    for (ba, versions) in global.versions.iter() {
        let requests = versions
            .requests
            .iter()
            .filter(|request| request.is_os_supported() && tool_update::enabled(request))
            .collect::<Vec<_>>();
        // The tool is checked as often as its most frequent version asks.
        let Some(first) = requests
            .iter()
            .copied()
            .min_by_key(|request| tool_update::interval(request))
        else {
            continue;
        };
        // Resolving can mean a remote lookup; only do it when due.
        if !tool_update::is_due(first, Updater::Service) {
            continue;
        }
        let mut floating = false;
        let mut lookup_error = None;
        for request in &requests {
            match request.resolve(&config, &ResolveOptions::default()).await {
                Ok(tv) => floating |= tool_update::updatable(&tv),
                Err(err) => {
                    warn!("tool-update: could not resolve {ba}: {err:#}");
                    lookup_error.get_or_insert(err);
                }
            }
        }
        let Some(tool_id) = tool_update::claim_due_request(first, Updater::Service) else {
            continue;
        };
        if !floating {
            // Only exact pins (now marked checked until the interval is up),
            // or versions that couldn't be looked up: say why in `mise doctor`.
            if let Some(err) = lookup_error {
                tool_update::record_result(&tool_id, &Err(err));
            }
            continue;
        }
        info!("tool-update: updating {tool_id}");
        let tool: ToolArg = match ba.short.parse() {
            Ok(tool) => tool,
            Err(err) => {
                warn!("tool-update: could not update {tool_id}: {err:#}");
                tool_update::record_result(&tool_id, &Err(err));
                continue;
            }
        };
        if let Err(err) = update_tool(tool, tool_id.clone(), true).await {
            warn!("tool-update: could not update {tool_id}: {err:#}");
        }
    }
    Ok(())
}

/// Set in the environment of a command [`global_scope_command`] started, so
/// a `--global` command run that way doesn't start itself again.
const GLOBAL_SCOPE_ENV: &str = "__MISE_GLOBAL_SCOPE";

/// `mise <args>` with the environment mise's activation started from, run from
/// the filesystem root so no project config (not even one in $HOME) is above
/// it: it loads only global and system config, so a project's config,
/// lockfile, and `[env]` (PATH included) can't steer or be rewritten by it.
/// The current environments (`-E`) carry over, since they choose which global
/// files apply.
fn global_scope_command<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> Command {
    // A bare name is left for PATH lookup: making it absolute would resolve it
    // against the current directory. A relative path with a directory part is
    // resolved here, before the child starts from the filesystem root.
    let has_dir = env::MISE_BIN
        .parent()
        .is_some_and(|dir| !dir.as_os_str().is_empty());
    let bin = if has_dir {
        std::path::absolute(&*env::MISE_BIN).unwrap_or_else(|_| env::MISE_BIN.clone())
    } else {
        env::MISE_BIN.clone()
    };
    let mut command = Command::new(bin);
    command
        .args(args)
        .env_clear()
        .envs(env::PRISTINE_ENV.iter().filter(|(key, _)| {
            !key.starts_with("__MISE_") || *key == mise_util::user_go::HANDED_ON
        }))
        // `MISE_CD`, like `--cd`, would put it back in the directory it left.
        .env_remove("MISE_CD")
        .env(GLOBAL_SCOPE_ENV, "1")
        .current_dir(dirs::HOME.ancestors().last().unwrap_or(*dirs::HOME));
    command.envs(env::mise_env_for_child());
    // `--no-hooks` on the command applies to the one it starts too.
    if Settings::no_hooks() || Settings::get().no_hooks.unwrap_or(false) {
        command.env("MISE_NO_HOOKS", "1");
    }
    command
}

/// `mise __tool-update <args>` in the global scope. Launches inside its hooks
/// skip their own updates.
fn update_command(args: &[&str]) -> Command {
    let mut command = global_scope_command(&[&["__tool-update"], args].concat());
    command
        .env(tool_update::UPDATING_ENV, "1")
        .stdin(Stdio::null());
    command
}

/// Whether a `--global` command has to start itself again in the global
/// scope, which it does unless it is that command.
pub(super) fn needs_global_scope() -> bool {
    !*IN_GLOBAL_SCOPE
}

/// Whether this process is the command [`rerun_in_global_scope`] started. The
/// marker is removed once read, so a command its hooks run starts in the
/// global scope itself rather than running where the hook did.
static IN_GLOBAL_SCOPE: LazyLock<bool> = LazyLock::new(|| {
    let set = std::env::var_os(GLOBAL_SCOPE_ENV).is_some();
    env::remove_var(GLOBAL_SCOPE_ENV);
    set
});

/// Whether this command runs inside a mise update (`auto_update`, the
/// `tool-update` service, or `mise upgrade --global`), which holds the update
/// lock until this command, one of its hooks, finishes.
pub(super) fn inside_update() -> bool {
    std::env::var_os(tool_update::UPDATING_ENV).is_some()
}

/// Run this mise command again in the global scope, with the same arguments
/// except `--cd`, and exit as it does. `mise upgrade --global` and
/// `mise outdated --global` work this way, like an `auto_update` upgrade.
pub(super) fn rerun_in_global_scope() -> Result<()> {
    let args = without_cd(env::ARGS.read().unwrap().iter().skip(1).cloned());
    // A global upgrade holds the update lock, so launches inside its hooks
    // skip their own updates, as they do inside an `auto_update` one.
    let status = global_scope_command(&args)
        .env(tool_update::UPDATING_ENV, "1")
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(crate::exit::request(status.code().unwrap_or(1)))
    }
}

/// `args` without `-C`/`--cd`, which would put the command back in the
/// directory it left.
fn without_cd(args: impl Iterator<Item = String>) -> Vec<String> {
    without_cd_with(args, &value_shorts())
}

/// The short flags of `upgrade`, `outdated` and the root that take a value.
fn value_shorts() -> Vec<char> {
    let spec = super::usage::spec();
    let mut flags: Vec<&usage::SpecFlag> = spec.cmd.flags.iter().collect();
    for name in ["upgrade", "outdated"] {
        if let Some(cmd) = spec.cmd.find_subcommand(name) {
            flags.extend(cmd.flags.iter());
        }
    }
    flags
        .into_iter()
        .filter(|f| f.arg.is_some())
        .flat_map(|f| f.short.iter().copied())
        .collect()
}

/// `without_cd`, given which short flags take a value, so a bundle such as
/// `-gCdir` or `-bC dir` is split where its `C` is a flag and not a value.
fn without_cd_with(args: impl Iterator<Item = String>, value_shorts: &[char]) -> Vec<String> {
    let mut kept = vec![];
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        if arg == "--" {
            kept.push(arg);
            kept.extend(args);
            break;
        }
        if arg == "--cd" {
            args.next();
            continue;
        }
        if arg.starts_with("--cd=") {
            continue;
        }
        if arg.starts_with('-') && !arg.starts_with("--") {
            let mut end = None;
            for (i, c) in arg.char_indices().skip(1) {
                if c == 'C' {
                    end = Some(i);
                    break;
                }
                if value_shorts.contains(&c) {
                    break;
                }
            }
            if let Some(i) = end {
                if i + 1 == arg.len() {
                    args.next();
                }
                if i > 1 {
                    kept.push(arg[..i].to_string());
                }
                continue;
            }
        }
        kept.push(arg);
    }
    kept
}

/// The config's spelling selects the request to upgrade; `tool_id`, the id
/// the check was claimed under, is where the result is recorded.
fn run_update(tool: &str, tool_id: &str) -> std::io::Result<ExitStatus> {
    update_command(&[tool, "--id", tool_id])
        .stdout(std::io::stderr())
        .status()
}

/// If the tool that provides `bin` opted into `auto_update` in global config
/// and its check is due, upgrade it now so this launch runs the new version.
/// Returns true when it was upgraded, so the caller resolves its toolset again.
/// A failed or offline update warns and leaves the installed version to run.
pub(crate) async fn update_before_launch(config: &Arc<Config>, ts: &Toolset, bin: &str) -> bool {
    if !tool_update::any_opted_in(ts) {
        return false;
    }
    let Some((_, tv)) = ts.which(config, bin).await else {
        return false;
    };
    let Some(tool_id) = tool_update::claim_due(&tv, Updater::Launch) else {
        return false;
    };
    // Its progress goes to stderr; stdout stays the launched tool's alone.
    match run_update(&tv.ba().short, &tool_id) {
        Ok(status) if status.success() => true,
        Ok(status) => {
            warn!("could not update {tool_id} ({status}), running the installed version");
            false
        }
        Err(err) => {
            warn!("could not update {tool_id}, running the installed version: {err}");
            false
        }
    }
}

#[cfg(test)]
mod without_cd_tests {
    use super::{value_shorts, without_cd_with};

    fn run(args: &[&str], shorts: &[char]) -> Vec<String> {
        without_cd_with(args.iter().map(|s| s.to_string()), shorts)
    }

    #[test]
    fn strips_cd_from_short_bundles() {
        let shorts = value_shorts();
        assert_eq!(run(&["-gCproj", "tool"], &shorts), ["-g", "tool"]);
        assert_eq!(run(&["-gC", "proj", "tool"], &shorts), ["-g", "tool"]);
        assert_eq!(run(&["-bC", "proj", "-g"], &shorts), ["-b", "-g"]);
        assert_eq!(run(&["-C", "proj", "-g"], &shorts), ["-g"]);
        assert_eq!(run(&["-Cproj", "-g"], &shorts), ["-g"]);
        assert_eq!(run(&["-g", "--", "-gCx"], &shorts), ["-g", "--", "-gCx"]);
    }

    #[test]
    fn keeps_values_and_positionals() {
        let shorts = value_shorts();
        assert_eq!(
            run(&["-E", "stagingCI", "tool"], &shorts),
            ["-E", "stagingCI", "tool"]
        );
        assert_eq!(
            run(&["-EstagingCI", "tool"], &shorts),
            ["-EstagingCI", "tool"]
        );
        assert_eq!(run(&["tool@Cx", "-g"], &shorts), ["tool@Cx", "-g"]);
    }
}
