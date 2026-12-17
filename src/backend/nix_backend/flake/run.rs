use super::super::roots;
use super::output::{self, Prefix};
use super::runtime;
use super::{Config, Settings, SettingsExt, Target, evaluate};
use crate::cmd::{RunningPidGuard, prepare_task_child, signal_child_tree};
use eyre::{Result, WrapErr, eyre};
use mise_pkg::nix::Client;
use mise_pkg_nix_build::{AppProgram, ResolvedInstallable};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::Arc;

/// Run an explicitly selected app. Resolve and discovery never call this function.
pub async fn run(
    config: Arc<Config>,
    reference: String,
    args: Vec<String>,
    sandbox: bool,
) -> Result<ExitStatus> {
    eyre::ensure!(
        !sandbox || cfg!(target_os = "linux"),
        "sandboxed Nix apps require Linux"
    );
    evaluate(
        config,
        reference,
        Target::App,
        move |resolved, _, project, _| {
            let root = roots::NixRoot::for_project(&project.root)?;
            #[cfg(target_os = "linux")]
            if sandbox {
                let program = sandbox_program(
                    &resolved,
                    root.path(),
                    &Client::default(),
                    Settings::get().offline(),
                    runtime::transport(),
                )?;
                return program
                    .status_trusted(&args)
                    .wrap_err("running sandboxed flake app");
            }
            let app = stage(
                &resolved,
                root.path(),
                &Client::default(),
                Settings::get().offline(),
                runtime::transport(),
            )?;
            run_app(app.command(args)).wrap_err("running verified flake app")
        },
    )
    .await
}

// Keep the app visible to mise's Ctrl-C handler even if only the parent
// receives the signal. Dropping the async caller cannot cancel this wait.
fn run_app(mut command: Command) -> io::Result<ExitStatus> {
    if mise_util::cancel::is_cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    prepare_task_child(&mut command);
    let mut child = command.spawn()?;
    let _guard = RunningPidGuard::new(Some(child.id()));
    // An interrupt during spawn may have missed the new PID.
    if mise_util::cancel::is_cancelled() {
        signal_child_tree(child.id(), nix::sys::signal::SIGTERM);
    }
    child.wait()
}

struct Staged {
    _dir: Prefix,
    program: PathBuf,
}

impl Staged {
    fn command(&self, args: Vec<String>) -> Command {
        let mut command = Command::new(&self.program);
        command.args(args);
        command
    }
}

fn stage<R: Read>(
    resolved: &ResolvedInstallable,
    root: &Path,
    client: &Client,
    offline: bool,
    fetch: impl FnMut(&str) -> io::Result<R>,
) -> Result<Staged> {
    let app = AppProgram::new(resolved)?;
    let (dir, program) = output::stage(
        resolved,
        app.output(),
        root,
        client,
        offline,
        fetch,
        |report, prefix| Ok(app.path(report, prefix)?),
    )?
    .ok_or_else(|| {
        eyre!(
            "{} is missing from the signed Nix cache",
            resolved.closure.outputs()[app.output()]
        )
    })?;
    Ok(Staged { _dir: dir, program })
}

// Keep the authenticated store bytes in common with host runs, but require
// a receipt for the verbatim closure. Never retry a sandbox failure on host.
#[cfg(target_os = "linux")]
fn sandbox_program<R: Read>(
    resolved: &ResolvedInstallable,
    root: &Path,
    client: &Client,
    offline: bool,
    mut fetch: impl FnMut(&str) -> io::Result<R>,
) -> Result<mise_pkg_nix_build::CachedProgram> {
    use mise_pkg_nix_build::{CachedProgram, CachedProgramReceipt};
    let app = AppProgram::new(resolved)?;
    let path = app.store_path();
    let executable = app.relative_executable();
    let cache = runtime::Runtime::open(root, &format!("sandbox:{path}"))?;
    if let Some(receipt) = cache.read::<CachedProgramReceipt>()? {
        return Ok(receipt.replay(path, executable, &cache.store, &[client])?);
    }
    eyre::ensure!(
        !offline,
        "missing signed sandboxed app receipt for {path} in offline mode"
    );
    let (program, receipt) =
        CachedProgram::stage_recorded(path, executable, &cache.store, &[client], |_, key| {
            fetch(key).map_err(|err| output::cache_error(key, err))
        })?
        .ok_or_else(|| eyre::eyre!("{path} is missing from the signed Nix cache"))?;
    cache.publish(&receipt)?;
    Ok(program)
}

#[cfg(test)]
mod tests;
