//! Explicit, trusted development commands on Linux and macOS. Discovery and resolution
//! only evaluate the selected derivation and never invoke stdenv.
use super::super::roots::NixRoot;
use super::runtime::{self, Runtime};
use super::{Config, Settings, SettingsExt, Target, evaluate};
use eyre::{Result, WrapErr, ensure};
use mise_pkg::nix::Client;
use mise_pkg_nix_build::{DevShellReceipt, check_sandbox};
use std::process::ExitStatus;
use std::sync::Arc;

#[cfg(target_os = "macos")]
mod darwin;

/// Run argv in the selected pure shell. Only Linux mounts the checkout.
pub async fn develop(
    config: Arc<Config>,
    reference: String,
    args: Vec<String>,
) -> Result<ExitStatus> {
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
            let closure = &resolved.closure;
            #[cfg(target_os = "linux")]
            let cwd = std::env::current_dir()?.canonicalize()?;
            #[cfg(target_os = "linux")]
            let relative = cwd
                .strip_prefix(&project.root)
                .unwrap_or(&project.flake_dir);
            let root = NixRoot::for_project(&project.root)?;
            let client = Client::default();
            let plan = {
                let cache = Runtime::open(root.path(), &format!("shell:{}", closure.drv_path))?;
                if let Some(receipt) = cache.read::<DevShellReceipt>()? {
                    receipt.replay(snapshot, closure, &client, &cache.store)?
                } else {
                    ensure!(
                        !Settings::get().offline(),
                        "missing signed development shell receipt in offline mode"
                    );
                    check_sandbox().wrap_err("checking development shell sandbox")?;
                    let (plan, receipt) = snapshot.dev_shell_recorded(
                        closure,
                        &client,
                        &cache.store,
                        runtime::transport(),
                    )?;
                    cache.publish(&receipt)?;
                    plan
                }
            };
            #[cfg(target_os = "linux")]
            {
                plan.status_trusted_in(&args, &project.root, relative)
                    .wrap_err("running the trusted development command")
            }
            #[cfg(target_os = "macos")]
            {
                darwin::run(&plan, root.path(), &args)
                    .wrap_err("running the trusted development command")
            }
        },
    )
    .await
}
