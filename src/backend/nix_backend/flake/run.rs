use super::super::roots;
use super::output::{self, Prefix};
use super::runtime;
use super::{Config, Settings, SettingsExt, Target, evaluate};
use eyre::{Result, WrapErr};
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
            app.command(args)
                .status()
                .wrap_err("running verified flake app")
        },
    )
    .await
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
    )?;
    Ok(Staged { _dir: dir, program })
}

#[cfg(test)]
mod tests;
