use super::super::runtime;
use jdix_nix_build::{BuildError, DevShellPlan};
use jdix_store::source::LargeSource;
use jdx_err::{Result, WrapErr};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{ExitStatus, Output};

pub(super) fn run(
    plan: &DevShellPlan,
    root: &Path,
    args: &[String],
    snapshot: Option<(&LargeSource<'_>, &Path)>,
    system_store_lease: Option<&runtime::Lease>,
) -> Result<ExitStatus> {
    let output = with_scratch(root, |scratch| {
        // In the user's /nix/store the inputs are already at their original
        // paths: nothing to relocate, re-sign or reuse. Publish the running
        // marker only after scratch setup succeeds so setup failures never
        // leave a stale blocker behind.
        if let Some(lease) = system_store_lease {
            let running = lease.before_launch()?;
            let result = match snapshot {
                Some((source, cwd)) => {
                    plan.run_in_system_store_trusted_in_snapshot(scratch, args, source, cwd)
                }
                None => plan.run_in_system_store_trusted(scratch, args),
            };
            let output = match result {
                Ok(output) => output,
                Err(BuildError::DevShellCleanup(cleanup)) if cleanup.outcome.is_ok() => {
                    // The command already finished. Deliver its result even if
                    // the private inputs need manual cleanup.
                    warn!("{cleanup}");
                    cleanup.outcome?
                }
                Err(err) => {
                    running.finish_if_never_launched(&err);
                    return match err {
                        BuildError::DevShellCleanup(cleanup) => {
                            warn!("{cleanup}");
                            let Err(err) = cleanup.outcome else {
                                unreachable!("Ok outcome handled above");
                            };
                            Err(err.into())
                        }
                        err => Err(err.into()),
                    };
                }
            };
            running.finish()?;
            Ok(output)
        } else {
            let result = super::reuse::reusing(root, |inputs| match (inputs, snapshot) {
                (Some(inputs), Some((source, cwd))) => {
                    plan.run_reused_trusted_in_snapshot(inputs, scratch, args, source, cwd)
                }
                (Some(inputs), None) => plan.run_reused_trusted(inputs, scratch, args),
                (None, Some((source, cwd))) => {
                    plan.run_relocated_trusted_in_snapshot(scratch, args, source, cwd)
                }
                (None, None) => plan.run_relocated_trusted(scratch, args),
            });
            match result {
                Ok(output) => Ok(output),
                Err(BuildError::DevShellCleanup(cleanup)) => {
                    // The command may already have finished. Deliver its result
                    // even if the private inputs need manual cleanup.
                    warn!("{cleanup}");
                    Ok(cleanup.outcome?)
                }
                Err(err) => Err(err.into()),
            }
        }
    })?;
    Ok(forward(output, io::stdout().lock(), io::stderr().lock()))
}

fn forward(output: Output, stdout: impl Write, stderr: impl Write) -> ExitStatus {
    fn send(mut stream: impl Write, bytes: &[u8]) -> io::Result<()> {
        stream.write_all(bytes)?;
        stream.flush()
    }

    // The child has finished. Try both streams and release their locks
    // before logging any delivery errors, keeping the child's status.
    let err = send(stderr, &output.stderr);
    let out = send(stdout, &output.stdout);
    for (name, result) in [("stderr", err), ("stdout", out)] {
        if let Err(error) = result
            && error.kind() != io::ErrorKind::BrokenPipe
        {
            warn!("failed to forward development command {name}: {error}");
        }
    }
    output.status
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
    info!("development shell scratch: {}", scratch.display());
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
                let messages = crate::output::tests::STDERR.lock().unwrap();
                for path in [live, other] {
                    let notice = format!("development shell scratch: {}", path.display());
                    assert!(messages.iter().any(|line| line.ends_with(&notice)));
                }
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
    fn forwards_bytes_and_nonzero_status() {
        let output = Output {
            status: ExitStatus::from_raw(42 << 8),
            stdout: vec![0, 255],
            stderr: b"diagnostic".to_vec(),
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let status = forward(output, &mut out, &mut err);
        assert_eq!(out, [0, 255]);
        assert_eq!(err, b"diagnostic");
        assert_eq!(status.code(), Some(42));
    }

    #[test]
    fn closed_pipe_preserves_status_and_the_other_stream() -> Result<()> {
        let output = Output {
            status: ExitStatus::from_raw(42 << 8),
            stdout: b"result".to_vec(),
            stderr: b"diagnostic".to_vec(),
        };
        let (reader, writer) = io::pipe()?;
        drop(reader);
        let mut out = Vec::new();
        let status = forward(output.clone(), &mut out, &writer);
        assert_eq!(status.code(), Some(42));
        assert_eq!(out, b"result");

        let mut err = Vec::new();
        let status = forward(output, writer, &mut err);
        assert_eq!(status.code(), Some(42));
        assert_eq!(err, b"diagnostic");
        Ok(())
    }
}
