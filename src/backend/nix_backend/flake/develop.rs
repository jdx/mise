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

/// Run argv in the selected pure shell. Only Linux mounts the checkout.
pub async fn develop(
    config: Arc<Config>,
    reference: String,
    args: Vec<String>,
    shell_hook: bool,
) -> Result<ExitStatus> {
    ensure!(
        !shell_hook || cfg!(target_os = "linux"),
        "--shell-hook requires Linux"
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
                shell_hook,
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
    shell_hook: bool,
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
        let running = lease.before_launch()?;
        #[cfg(target_os = "linux")]
        let result = if self.shell_hook {
            plan.status_trusted_in_with_hook(args, &self.project.root, relative)
        } else {
            plan.status_trusted_in(args, &self.project.root, relative)
        };
        #[cfg(target_os = "macos")]
        let result = darwin::run(&plan, self.root, args);
        let status = result.wrap_err("running the trusted development command")?;
        running.finish()?;
        Ok(status)
    }
}

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
mod tests;
