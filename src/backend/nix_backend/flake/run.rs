use super::super::roots;
use super::output::{self, Prefix};
use super::runtime;
use super::{Config, Settings, SettingsExt, Target, evaluate};
#[cfg(test)]
use crate::cmd::RunningPidGuard;
use eyre::{Result, WrapErr, eyre};
use mise_pkg::nix::Client;
use mise_pkg_nix_build::{AppProgram, ResolvedInstallable};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::Arc;
#[cfg(any(test, target_os = "macos"))]
use std::time::Duration;

#[cfg(target_os = "linux")]
pub(super) mod cleanup;
#[cfg(target_os = "linux")]
mod sandbox;
#[cfg(target_os = "linux")]
mod supervisor;
mod workers;

/// Run an explicitly selected app. Resolve and discovery never call this function.
pub async fn run(
    config: Arc<Config>,
    request: super::Request,
    args: Vec<String>,
    sandbox: bool,
) -> Result<ExitStatus> {
    eyre::ensure!(
        !sandbox || cfg!(target_os = "linux"),
        "sandboxed Nix apps require Linux"
    );
    evaluate(
        config,
        request,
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
                return sandbox::run(&lease, || Ok(program.spawn_trusted(&args)?))
                    .wrap_err("running sandboxed flake app");
            }
            let mut app = stage(
                &resolved,
                root.path(),
                &Client::default(),
                Settings::get().offline(),
                runtime::transport(),
            )?;
            run_app(app.command(args), &mut app.dir, &root).wrap_err("running verified flake app")
        },
    )
    .await
}

// Keep the app visible to mise's Ctrl-C handler even if only the parent
// receives the signal. Dropping the async caller cannot cancel this wait.
fn run_app(command: Command, dir: &mut Prefix, root: &roots::NixRoot) -> Result<ExitStatus> {
    let result = run_foreground(command, dir, root);
    // The blocking result can win the race with the async Ctrl-C handler.
    if mise_util::cancel::is_cancelled() {
        return Err(crate::request_exit(130));
    }
    result
}

// A terminal interrupt between the parent's last check and fork only
// reached mise. Do not start an app that the waiter thinks saw Ctrl-C.
fn guard_foreground_exec(command: &mut Command) {
    use nix::libc;
    use std::os::unix::process::CommandExt;

    // SAFETY: in the child, only reset SIGINT, read the cancellation
    // atomics inherited at fork and construct errors from errno values.
    unsafe {
        command.pre_exec(|| {
            // Stop mise's handler swallowing a later Ctrl-C before exec.
            if libc::signal(libc::SIGINT, libc::SIG_DFL) == libc::SIG_ERR {
                return Err(io::Error::last_os_error());
            }
            if mise_util::cancel::is_cancelled() {
                return Err(io::Error::from_raw_os_error(libc::ECANCELED));
            }
            Ok(())
        });
    }
}

fn run_foreground(
    mut command: Command,
    dir: &mut Prefix,
    _root: &roots::NixRoot,
) -> Result<ExitStatus> {
    // Inherit the foreground process group and controlling terminal. Even
    // with redirected stdin, an app can still prompt through /dev/tty.
    #[cfg(target_os = "linux")]
    let prefix = cleanup::pin(&dir.path);
    guard_foreground_exec(&mut command);
    let workers = workers::Workers::track(&mut command)?;
    #[cfg(target_os = "macos")]
    let watch = crate::cmd::ForegroundWatch::arm();
    let running = dir.lease.before_launch()?;
    if mise_util::cancel::is_cancelled() {
        running.finish()?;
        return Err(crate::request_exit(130));
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            running.finish()?;
            return Err(err.into());
        }
    };
    drop(command);
    // Preserve both the prefix and marker if the child might still be live.
    dir.retained = true;
    // Leave time for reaping and prefix cleanup inside main's one-second
    // runtime shutdown window, including when the async caller was dropped.
    #[cfg(target_os = "macos")]
    let (status, deadline) = watch.wait(&mut child, Duration::from_millis(500))?;
    #[cfg(not(target_os = "macos"))]
    let (status, deadline) = workers.wait(&mut child).wrap_err_with(|| {
        let _ = child.try_wait();
        format!(
            "Lost flake app supervision, keeping {} and its running marker",
            dir.path.display()
        )
    })?;
    if let Err(err) = workers.finish(deadline) {
        #[cfg(target_os = "linux")]
        if deadline.is_none()
            && err.kind() == io::ErrorKind::TimedOut
            && !mise_util::cancel::is_cancelled()
        {
            match prefix
                .and_then(|fd| cleanup::defer(workers.reader, fd, &dir.path, &running, _root))
            {
                Ok(_) => {
                    warn!(
                        "Deferring cleanup of {} until the last flake worker exits",
                        dir.path.display()
                    );
                    return launched(status);
                }
                Err(error) => warn!("Could not start flake cleanup helper: {error}"),
            }
        }
        warn!(
            "Could not confirm flake worker exit ({err}), keeping {} and its running marker",
            dir.path.display()
        );
        // The supervisor can report a failed spawn and then die before its
        // completion byte. That keeps the files, but the error still applies.
        return launched(status);
    }
    dir.retained = false;
    running.finish()?;
    #[cfg(target_os = "linux")]
    child.wait()?;
    launched(status)
}

// On Linux the supervisor reports a failed spawn as a negative errno in
// place of the app's wait status, which is never negative.
fn launched(status: ExitStatus) -> Result<ExitStatus> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::ExitStatusExt;
        if status.into_raw() < 0 {
            return Err(io::Error::from_raw_os_error(-status.into_raw()).into());
        }
    }
    Ok(status)
}

struct Staged {
    dir: Prefix,
    program: PathBuf,
}

impl Staged {
    fn command(&self, args: Vec<String>) -> Command {
        let mut command = workers::command(&self.program);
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
    use mise_pkg_nix_build::{CachedProgramReceipt, SubstitutionReceipt};
    let app = AppProgram::new(resolved)?;
    let path = app.store_path();
    let cache = output::signed_output(root, path)?;
    if let Some(saved) = cache.read::<output::SignedOutput>()? {
        return Ok((
            app.replay(
                &CachedProgramReceipt::from(saved.receipt),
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
    let (program, receipt) = app
        .stage_recorded(&cache.store, &[client], |_, key| {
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
