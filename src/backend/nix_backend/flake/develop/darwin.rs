use eyre::{Result, WrapErr};
use mise_pkg_nix_build::{BuildError, DevShellPlan};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{ExitStatus, Output};

pub(super) fn run(plan: &DevShellPlan, root: &Path, args: &[String]) -> Result<ExitStatus> {
    let output = with_scratch(root, |scratch| {
        match plan.run_relocated_trusted(scratch, args) {
            Ok(output) => Ok(output),
            Err(BuildError::DevShellCleanup(cleanup)) => {
                // The command may already have finished. Deliver its result
                // even if the private inputs need manual cleanup.
                warn!("{cleanup}");
                Ok(cleanup.outcome?)
            }
            Err(err) => Err(err.into()),
        }
    })?;
    forward(output, io::stdout().lock(), io::stderr().lock())
}

fn forward(output: Output, mut stdout: impl Write, mut stderr: impl Write) -> Result<ExitStatus> {
    stderr.write_all(&output.stderr)?;
    stderr.flush()?;
    stdout.write_all(&output.stdout)?;
    stdout.flush()?;
    Ok(output.status)
}

// NixRoot keeps the private parent locked against retirement. A killed
// launcher can leave children running, so neither a PID nor a released
// parent lock proves it is safe to reclaim a previous command's tree.
fn with_scratch<T>(root: &Path, run: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
    let scratch = tempfile::Builder::new()
        // Each byte counts against every embedded store path. Keep this
        // reservation fixed in length even when the launcher's PID grows.
        .prefix(".d")
        .rand_bytes(4)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(root)?
        .keep();
    debug!("development shell scratch: {}", scratch.display());
    let result = run(&scratch);
    // The runner removes its own tree. Never recurse into leftovers.
    if let Err(err) = fs::remove_dir(&scratch) {
        warn!(
            "development shell scratch remains at {}: {err}",
            scratch.display()
        );
    }
    result.wrap_err_with(|| format!("development shell in {}", scratch.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn scratch_is_exclusive_and_never_sweeps_other_runs() -> Result<()> {
        let root = tempfile::tempdir()?;
        let root = root.path().canonicalize()?;
        let previous = with_scratch(&root, |live| {
            assert_eq!(live.metadata()?.permissions().mode() & 0o777, 0o700);
            assert_eq!(live.file_name().unwrap().len(), 6);
            let other = with_scratch(&root, |other| {
                assert_ne!(live, other);
                Ok(other.to_owned())
            })?;
            assert!(live.is_dir() && !other.exists());
            fs::write(live.join("leftover"), b"keep")?;
            Ok(live.to_owned())
        })?;
        with_scratch(&root, |_| Ok(()))?;
        assert_eq!(fs::read(previous.join("leftover"))?, b"keep");
        Ok(())
    }

    #[test]
    fn forwards_bytes_and_nonzero_status() -> Result<()> {
        let output = Output {
            status: ExitStatus::from_raw(42 << 8),
            stdout: vec![0, 255],
            stderr: b"diagnostic".to_vec(),
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let status = forward(output, &mut out, &mut err)?;
        assert_eq!(out, [0, 255]);
        assert_eq!(err, b"diagnostic");
        assert_eq!(status.code(), Some(42));
        Ok(())
    }
}
