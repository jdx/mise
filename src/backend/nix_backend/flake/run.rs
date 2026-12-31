use super::super::{roots, status};
use super::build;
#[cfg(target_os = "linux")]
use super::build::sandbox_program;
use super::output::{self, Prefix};
use super::runtime;
use super::{Config, Settings, SettingsExt, Target};
#[cfg(test)]
use crate::cmd::RunningPidGuard;
use jdix_lib::nix::Client;
use jdix_nix_build::{AppProgram, ResolvedInstallable};
use jdx_err::{Result, WrapErr};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::Arc;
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
    options: build::BuildOptions,
) -> Result<ExitStatus> {
    jdx_err::ensure!(
        !sandbox || cfg!(target_os = "linux"),
        "sandboxed Nix apps require Linux"
    );
    build::with_selection(
        config,
        request,
        Target::App,
        options,
        move |resolved, guard, local| {
            let root = guard.path();
            let preparing = status::phase("preparing the app");
            #[cfg(target_os = "linux")]
            if sandbox {
                let offline = Settings::get().offline();
                if !offline {
                    super::sandbox::check()?;
                }
                let (program, lease) = sandbox_program(
                    resolved,
                    root,
                    &Client::default(),
                    offline,
                    local,
                    runtime::transport(),
                )?;
                super::sandbox::check()?;
                preparing.finish();
                return launch_sandboxed(program, lease, args);
            }
            // Dropped after the app's files, so that an interrupted mise also removes them.
            let _program;
            let mut app = stage(
                resolved,
                root,
                &Client::default(),
                Settings::get().offline(),
                local,
                runtime::transport(),
            )?;
            preparing.finish();
            super::super::certificates::update();
            // Whoever waits for the app passes SIGTERM and SIGHUP on to it.
            _program = mise_util::wind_down::program();
            run_app(app.command(args), &mut app.dir, guard).wrap_err("running verified flake app")
        },
    )
    .await
}

#[cfg(target_os = "linux")]
pub(super) fn launch_sandboxed(
    program: jdix_nix_build::SandboxedProgram,
    lease: Arc<runtime::Lease>,
    args: Vec<String>,
) -> Result<ExitStatus> {
    sandbox::run(&lease, || Ok(program.spawn_trusted(&args)?))
        .wrap_err("running sandboxed flake app")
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
            if mise_util::wind_down::requested() {
                return Err(io::Error::from_raw_os_error(libc::ECANCELED));
            }
            Ok(())
        });
    }
}

/// How long an interrupted app and its workers have to exit. A test that
/// expects them to finish sets a longer one in its disposable process, so a
/// loaded runner cannot use up the time first.
#[cfg(test)]
static TEST_INTERRUPT_GRACE: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();

fn interrupt_grace() -> Duration {
    #[cfg(test)]
    if let Some(&grace) = TEST_INTERRUPT_GRACE.get() {
        return grace;
    }
    Duration::from_millis(500)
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
    // It no longer waits for an app then.
    if mise_util::wind_down::ending() {
        return Err(crate::request_exit(130));
    }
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
    let (status, deadline) = watch.wait(&mut child, interrupt_grace())?;
    #[cfg(not(target_os = "macos"))]
    let (status, deadline) = workers.wait(&mut child).wrap_err_with(|| {
        let _ = child.try_wait();
        format!(
            "Lost flake app supervision, keeping {} and its running marker",
            dir.path.display()
        )
    })?;
    // A process that closed what it inherited, as the ones that Python starts do, doesn't show
    // in the pipe of `workers`. The program can have left one when the signal ended it.
    #[cfg(target_os = "macos")]
    if mise_util::wind_down::termination_signal().is_some() {
        warn!(
            "mise can't check on macOS whether everything that this program started has ended. \
             So its files stay in {}, and mise doesn't clean up the Nix store as long as the \
             file below exists. Once nothing of the program runs any more, delete it, or restart \
             the computer:\n  rm {}",
            dir.path.display(),
            shell_words::quote(&running.path().to_string_lossy())
        );
        return launched(status);
    }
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
        // The app gets mise's own environment, without that of the config.
        let packages = crate::backend::nix_backend::packages_in(self.dir.path.join("r"));
        crate::toolset::nixpkgs_env::Fallbacks::apply_to(&mut command, packages);
        command
    }
}

fn stage<R: Read>(
    resolved: &ResolvedInstallable,
    root: &Path,
    client: &Client,
    offline: bool,
    local: Option<build::Local<'_>>,
    fetch: impl Fn(&str) -> io::Result<R> + Sync,
) -> Result<Staged> {
    let app = AppProgram::new(resolved)?;
    let (dir, program) = build::stage(
        resolved,
        output::Purpose::Run(&app),
        root,
        client,
        offline,
        local,
        fetch,
    )?;
    Ok(Staged { dir, program })
}

#[cfg(test)]
mod tests;
