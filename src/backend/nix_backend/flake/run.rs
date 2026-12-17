use super::super::roots;
use super::runtime::{self, Runtime, private_dir};
use super::{Config, Settings, SettingsExt, Target, evaluate};
use eyre::{Result, WrapErr, ensure, eyre};
use mise_pkg::nix::Client;
use mise_pkg_nix_build::{AppProgram, ClosurePlan, ResolvedInstallable, SubstitutionReceipt};
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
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

// Own the short prefix before any materialization. TempDir alone can
// leave read-only directories behind on a failed verification or exit.
struct Prefix(PathBuf);

impl Drop for Prefix {
    fn drop(&mut self) {
        if let Err(err) = crate::file::remove_all(&self.0) {
            warn!("failed to remove flake app prefix: {err}");
        }
    }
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
    let closure = &resolved.closure;
    let output = app.output();
    let cache = Runtime::open(root, &format!("app:{}", closure.outputs()[output]))?;
    let store = &cache.store;
    let dir = tempfile::Builder::new()
        .prefix("")
        .rand_bytes(roots::ID_LEN)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(root)?;
    let dir = Prefix(dir.keep());
    let prefix = dir.0.join("r");
    private_dir(&prefix)?;
    let (report, pending) = match cache.read::<SubstitutionReceipt>()? {
        Some(receipt) => (
            receipt.replay(closure, output, client, store, &prefix, &prefix)?,
            None,
        ),
        None => {
            ensure!(!offline, "missing signed flake app receipt in offline mode");
            let (report, receipt) = ClosurePlan::substitute_recorded(
                closure, output, client, store, &prefix, &prefix, fetch,
            )?
            .ok_or_else(|| eyre!("flake app output is missing from the signed Nix cache"))?;
            (report, Some(receipt))
        }
    };
    let program = app.path(&report, &prefix)?;
    if let Some(receipt) = pending {
        cache.publish(&receipt)?;
    }
    Ok(Staged { _dir: dir, program })
}

#[cfg(test)]
mod tests;
