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
pub async fn run(config: Arc<Config>, reference: String, args: Vec<String>) -> Result<ExitStatus> {
    evaluate(
        config,
        reference,
        Target::App,
        move |resolved, _, project, _| {
            let root = roots::NixRoot::for_project(&project.root)?;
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

#[cfg(test)]
mod tests;
