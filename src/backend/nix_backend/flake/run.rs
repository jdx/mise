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
                let (program, lease) = sandbox_program(
                    &resolved,
                    root.path(),
                    &Client::default(),
                    Settings::get().offline(),
                    runtime::transport(),
                )?;
                let running = lease.before_launch()?;
                let status = program
                    .status_trusted(&args)
                    .wrap_err("running sandboxed flake app")?;
                running.finish()?;
                return Ok(status);
            }
            let mut app = stage(
                &resolved,
                root.path(),
                &Client::default(),
                Settings::get().offline(),
                runtime::transport(),
            )?;
            run_app(app.command(args), &mut app.dir).wrap_err("running verified flake app")
        },
    )
    .await
}

// Keep the app visible to mise's Ctrl-C handler even if only the parent
// receives the signal. Dropping the async caller cannot cancel this wait.
fn run_app(mut command: Command, dir: &mut Prefix) -> Result<ExitStatus> {
    if mise_util::cancel::is_cancelled() {
        return Err(io::Error::from(io::ErrorKind::Interrupted).into());
    }
    prepare_task_child(&mut command);
    let running = dir.lease.before_launch()?;
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            running.finish()?;
            return Err(err.into());
        }
    };
    // Preserve both the prefix and marker if the child might still be live.
    dir.retained = true;
    let guard = RunningPidGuard::new(Some(child.id()));
    // An interrupt during spawn may have missed the new PID.
    if mise_util::cancel::is_cancelled() {
        signal_child_tree(child.id(), nix::sys::signal::SIGTERM);
    }
    let status = child.wait()?;
    drop(guard);
    dir.retained = false;
    running.finish()?;
    Ok(status)
}

struct Staged {
    dir: Prefix,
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
        output::Purpose::Run(&app),
        root,
        client,
        output::Lookup::signed(offline),
        fetch,
    )?;
    let program = program.ok_or_else(|| {
        eyre!(
            "{} is missing from the signed Nix cache",
            resolved.closure.outputs()[app.output()]
        )
    })?;
    Ok(Staged { dir, program })
}

// Share only the signed output with host runs. Recheck the selected program
// against the verbatim closure and never retry a sandbox failure on host.
#[cfg(target_os = "linux")]
fn sandbox_program<R: Read>(
    resolved: &ResolvedInstallable,
    root: &Path,
    client: &Client,
    offline: bool,
    mut fetch: impl FnMut(&str) -> io::Result<R>,
) -> Result<(mise_pkg_nix_build::CachedProgram, Arc<runtime::Lease>)> {
    use mise_pkg_nix_build::{CachedProgram, CachedProgramReceipt, SubstitutionReceipt};
    let app = AppProgram::new(resolved)?;
    let path = app.store_path();
    let executable = app.relative_executable();
    let cache = output::signed_output(root, path)?;
    if let Some(saved) = cache.read::<output::SignedOutput>()? {
        return Ok((
            CachedProgramReceipt::from(saved.receipt).replay(
                path,
                executable,
                &cache.store,
                &[client],
            )?,
            cache.lease,
        ));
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
    cache.publish(&output::SignedOutput::from(SubstitutionReceipt::try_from(
        receipt,
    )?))?;
    Ok((program, cache.lease))
}

#[cfg(test)]
mod tests;
