//! Register and remove the pull task without invoking a shell.

use std::path::PathBuf;

use jdx_err::{Result, bail};

use super::{Paths, Pin, pull, run_bounded};

/// Request HRESULTs so a missing task is distinguishable from access
/// denied or an unavailable scheduler, regardless of the display language.
fn schtasks(args: &[&str]) -> Result<bool> {
    const FILE_NOT_FOUND: i32 = 0x80070002u32 as i32;
    let program = pull::windows::schtasks()?;
    let mut args = args.to_vec();
    args.push("/HRESULT");
    let finished = run_bounded(&program.to_string_lossy(), &args)?;
    match finished.status.code() {
        Some(0) => Ok(true),
        Some(FILE_NOT_FOUND) if args[0] == "/Query" => Ok(false),
        _ => bail!(
            "schtasks {} failed ({}): {}",
            args.join(" "),
            finished.status,
            finished.output.trim()
        ),
    }
}

pub(super) fn installed(paths: &Paths) -> Result<Vec<PathBuf>> {
    let name = pull::windows_task_name(paths);
    Ok(if schtasks(&["/Query", "/TN", &name])? {
        vec![name.into()]
    } else {
        vec![]
    })
}

pub(super) fn install(pin: &Pin, paths: &Paths) -> Result<()> {
    let name = pull::windows_task_name(paths);
    let xml = pull::windows_task_xml(pin, paths)?;
    let file = pull::windows::definition(&paths.dir, &xml)?;
    schtasks(&[
        "/Create",
        "/TN",
        &name,
        "/XML",
        &file.path().to_string_lossy(),
        "/F",
    ])?;
    schtasks(&["/Run", "/TN", &name])?;
    info!("bootstrap pull: registered and started {name}");
    Ok(())
}

pub(super) fn uninstall(paths: &Paths) -> Result<()> {
    if pull::is_privileged()? {
        pull::windows::check_existing(paths)?;
    }
    if installed(paths)?.is_empty() {
        info!("bootstrap pull: no scheduled task is installed");
        return Ok(());
    }
    if !pull::is_privileged()? {
        bail!("removing the pull task requires an administrator terminal");
    }
    // Delete prevents new launches. The caller waits on the run lock so
    // an in-progress bootstrap can finish before --purge removes its files.
    let name = pull::windows_task_name(paths);
    schtasks(&["/Delete", "/TN", &name, "/F"])?;
    info!("bootstrap pull: removed {name}");
    Ok(())
}
