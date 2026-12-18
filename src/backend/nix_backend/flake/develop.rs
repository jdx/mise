//! Explicit, trusted development commands on Linux and macOS. Discovery and resolution
//! only evaluate the selected derivation and never invoke stdenv.
use super::super::roots::NixRoot;
#[cfg(target_os = "linux")]
use super::project::Project;
use super::runtime::{self, Runtime};
use super::{Config, Settings, SettingsExt, Target, evaluate};
use eyre::{Result, WrapErr, ensure};
use mise_pkg::nix::Client;
use mise_pkg_nix_build::{DevShellReceipt, LocalFlake, ResolvedInstallable, check_sandbox};
use std::io::{self, Read};
use std::path::Path;
use std::process::ExitStatus;
use std::sync::Arc;

#[cfg(target_os = "macos")]
mod darwin;

/// Per-invocation opt-ins. Neither is persisted in the shell receipt.
#[derive(Clone, Copy, Default)]
pub struct DevelopOptions {
    pub shell_hook: bool,
    pub snapshot: bool,
}

/// Run argv in the selected pure shell. Only Linux mounts the checkout.
pub async fn develop(
    config: Arc<Config>,
    reference: String,
    args: Vec<String>,
    options: DevelopOptions,
) -> Result<ExitStatus> {
    ensure!(
        !options.shell_hook || cfg!(target_os = "linux"),
        "--shell-hook requires Linux"
    );
    ensure!(
        !options.snapshot || cfg!(target_os = "linux"),
        "--snapshot requires Linux"
    );
    ensure!(
        args.first()
            .is_some_and(|cmd| !cmd.is_empty() && !cmd.starts_with('-')),
        "expected a development command after --"
    );
    #[cfg(target_os = "macos")]
    ensure!(
        !args[0].contains('/'),
        "use an executable name on the development shell PATH on macOS"
    );
    evaluate(
        config,
        reference,
        Target::DevShell,
        move |resolved, _, project, snapshot| {
            #[cfg(target_os = "linux")]
            let cwd = std::env::current_dir()?.canonicalize()?;
            let root = NixRoot::for_project(&project.root)?;
            Session {
                resolved: &resolved,
                #[cfg(target_os = "linux")]
                project,
                snapshot,
                root: root.path(),
                #[cfg(target_os = "linux")]
                cwd: &cwd,
                #[cfg(target_os = "linux")]
                options,
            }
            .run(
                &args,
                &Client::default(),
                Settings::get().offline(),
                runtime::transport(),
            )
        },
    )
    .await
}

struct Session<'a> {
    resolved: &'a ResolvedInstallable,
    #[cfg(target_os = "linux")]
    project: &'a Project,
    snapshot: &'a LocalFlake,
    root: &'a Path,
    #[cfg(target_os = "linux")]
    cwd: &'a Path,
    #[cfg(target_os = "linux")]
    options: DevelopOptions,
}

#[cfg(target_os = "linux")]
fn check_snapshot_size(source: &mise_pkg_store::source::LargeSource<'_>) -> Result<()> {
    let limit = mise_pkg_nix_build::DevShellPlan::MAX_SNAPSHOT_ENTRIES;
    // The archive starts with the root directory. Only its contents are copied.
    let mut copied = source.entries().skip(1);
    ensure!(
        copied.nth(limit).is_none(),
        "--snapshot supports at most {limit} files, directories and links combined"
    );
    Ok(())
}

impl Session<'_> {
    fn run<R: Read>(
        &self,
        args: &[String],
        client: &Client,
        offline: bool,
        fetch: impl FnMut(&str) -> io::Result<R>,
    ) -> Result<ExitStatus> {
        let closure = &self.resolved.closure;
        #[cfg(target_os = "linux")]
        let relative = self
            .cwd
            .strip_prefix(&self.project.root)
            .unwrap_or(&self.project.flake_dir);
        #[cfg(target_os = "linux")]
        let workspace = if self.options.snapshot {
            // Reuse exactly the evaluated files. Reject predictable errors before
            // staging inputs or publishing a persistent running marker.
            let source = self.snapshot.source()?;
            check_snapshot_size(&source)?;
            ensure!(
                source.entries().any(|(path, entry)| {
                    path == relative.as_os_str().as_encoded_bytes()
                        && matches!(entry, mise_pkg_store::source::Entry::Directory)
                }),
                "working directory is missing from the flake snapshot. Run from a directory included in the flake source"
            );
            Some(source)
        } else {
            None
        };
        let (plan, lease) = {
            let cache = Runtime::open(self.root, &format!("shell:{}", closure.drv_path))?;
            let plan = if let Some(receipt) = cache.read::<DevShellReceipt>()? {
                receipt.replay(self.snapshot, closure, client, &cache.store)?
            } else {
                ensure!(
                    !offline,
                    "missing signed development shell receipt in offline mode"
                );
                check_sandbox().wrap_err("checking development shell sandbox")?;
                let (plan, receipt) =
                    self.snapshot
                        .dev_shell_recorded(closure, client, &cache.store, fetch)?;
                cache.publish(&receipt)?;
                plan
            };
            (plan, cache.lease)
        };
        // Linux children mount the verbatim store and can outlive mise.
        // Darwin runs only from its own relocated scratch tree. Keep the
        // shared lease during staging without leaving a persistent marker.
        #[cfg(target_os = "linux")]
        let running = lease.before_launch()?;
        #[cfg(target_os = "linux")]
        let result = match (&workspace, self.options.shell_hook) {
            (Some(source), true) => {
                plan.status_trusted_in_snapshot_with_hook(args, source, relative)
            }
            (Some(source), false) => plan.status_trusted_in_snapshot(args, source, relative),
            (None, true) => plan.status_trusted_in_with_hook(args, &self.project.root, relative),
            (None, false) => plan.status_trusted_in(args, &self.project.root, relative),
        };
        #[cfg(target_os = "macos")]
        let result = darwin::run(&plan, self.root, args);
        #[cfg(target_os = "linux")]
        let result = result.or_else(|err| {
            if let Some(cleanup) = err.snapshot_cleanup()
                && let Ok(status) = cleanup.outcome
            {
                warn!(
                    "Could not remove development snapshot {} after command exit: {}",
                    cleanup.directory.display(),
                    cleanup.source
                );
                Ok(status)
            } else {
                Err(err)
            }
        });
        let status = result.wrap_err("running the trusted development command")?;
        #[cfg(target_os = "linux")]
        running.finish()?;
        #[cfg(target_os = "macos")]
        drop(lease);
        Ok(status)
    }
}

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
mod tests;
