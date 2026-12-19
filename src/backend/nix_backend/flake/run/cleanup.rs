//! Re-exec only for a reaped launcher with surviving workers. No persistent
//! cleanup instructions or PID guesses. Crashes leave the usual GC blocker.
use super::{
    runtime::{Lease, Running},
    workers,
};
use crate::backend::nix_backend::roots;
use eyre::{Result, ensure, eyre};
use nix::libc;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, PipeReader};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command};

const HELPER: &str = "[mise-flake-reaper]";

pub(super) fn pin(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

// Bind a handoff to this anonymous pipe and these two original paths.
// This is not a credential. A caller must already hold all three handles,
// including the private marker opened by the supervisor. Never consume this
// value as persisted deletion authority after the handles are gone.
fn binding(pipe: &Path, prefix: &Path, marker: &Path) -> [u8; 32] {
    let mut hash = Sha256::new();
    for part in [pipe, prefix, marker] {
        hash.update(part.as_os_str().as_encoded_bytes());
        hash.update([0]);
    }
    hash.finalize().into()
}

pub(super) fn defer(
    reader: PipeReader,
    prefix: File,
    path: &Path,
    running: &Running<'_>,
    root: &roots::NixRoot,
) -> io::Result<Child> {
    if path.parent() != Some(root.path()) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let locks = root.removal_locks()?;
    let (name, marker) = running.handoff()?;
    let pipe = fs::read_link(format!("/proc/self/fd/{}", reader.as_raw_fd()))?;
    marker.write_all_at(&binding(&pipe, path, name), 0)?;
    let mut cmd = Command::new("/proc/self/exe");
    cmd.arg0(HELPER)
        .env_clear()
        .current_dir("/")
        .stdin(reader)
        .stdout(prefix)
        .stderr(marker);
    // Keep neither the terminal nor other inherited pipes (e.g. a jobserver)
    // open. Mark, don't close, Rust's own exec error channel.
    // SAFETY: only raw Linux syscalls between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() == -1
                || libc::syscall(
                    libc::SYS_close_range,
                    3u32,
                    u32::MAX,
                    libc::CLOSE_RANGE_CLOEXEC,
                ) == -1
            {
                return Err(io::Error::last_os_error());
            }
            // Only this helper inherits the two locks. They stay open
            // through the worker wait and cleanup until process exit.
            for lock in &locks {
                if libc::fcntl(lock.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    cmd.spawn()
}

/// Internal Linux re-exec. Dispatch before CLI, configuration or runtime startup.
#[doc(hidden)]
pub fn maybe_reap_workers() -> Option<u8> {
    let mut args = std::env::args_os();
    let name = args.next()?;
    if name == super::supervisor::NAME {
        return Some(u8::from(super::supervisor::supervise(args).is_err()));
    }
    if name != HELPER {
        return None;
    }
    Some(u8::from(args.next().is_some() || reap().is_err()))
}

fn reap() -> Result<()> {
    ensure!(nix::unistd::getsid(None)? == nix::unistd::getpid());
    let pipe = fs::read_link("/proc/self/fd/0")?;
    ensure!(pipe.as_os_str().as_encoded_bytes().starts_with(b"pipe:["));
    let prefix = fs::read_link("/proc/self/fd/1")?;
    let marker = fs::read_link("/proc/self/fd/2")?;
    let file = File::from(io::stderr().as_fd().try_clone_to_owned()?);
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.len() == 32
            && meta.mode() & 0o077 == 0
            && meta.uid() == nix::unistd::geteuid().as_raw()
    );
    let mut receipt = [0; 32];
    file.read_exact_at(&mut receipt, 0)?;
    ensure!(receipt == binding(&pipe, &prefix, &marker));
    let root = prefix.parent().ok_or_else(|| eyre!("no prefix root"))?;
    ensure!(prefix.is_absolute());
    let (store, system) = leased_store(root, &marker)?;
    ensure!(
        prefix.file_name().is_some_and(|n| n.len() == roots::ID_LEN
            && n.as_encoded_bytes().iter().all(u8::is_ascii_alphanumeric))
    );
    ensure!(
        marker
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix(".mise-running-"))
            .is_some_and(|n| n.len() == 16 && n.as_bytes().iter().all(u8::is_ascii_alphanumeric))
    );
    ensure!(workers::closed(0, -1)?);
    workers::confirmed(io::stdin())?;
    roots::private(root)?;
    roots::private(&root.join("runtime"))?;
    roots::private(&root.join("runtime/store"))?;
    if system {
        // The run leased the user's own /nix/store. Wait for its workers
        // and finish its cleanup only while that store is still set up for
        // this user, never in a /nix/store someone else controls.
        mise_pkg_store::system::SystemStore::open().map_err(|refusal| eyre!("{refusal}"))?;
    }
    roots::private(&store)?;
    roots::private(&prefix)?;
    let lease = Lease::acquire(&store)?;
    let running = Running::resume(&lease, file, marker)?;
    let held = fs::metadata("/proc/self/fd/1")?;
    let check = || -> Result<()> {
        let current = prefix.symlink_metadata()?;
        ensure!(current.is_dir() && (current.dev(), current.ino()) == (held.dev(), held.ino()));
        Ok(())
    };
    check()?;
    // Anchor recursive deletion to the original directory even during a
    // concurrent rename. Only remove the now empty prefix by name. A worker
    // can leave a socket or FIFO here, which remove_all would skip.
    for entry in fs::read_dir("/proc/self/fd/1")? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            crate::file::remove_all(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    check()?;
    fs::remove_dir(prefix)?;
    running.finish()
}

/// The store whose lease the marker belongs to, and whether it is the
/// user's own /nix/store: the run's store is the managed root's private
/// store, or the system store with `nix.system_store` on. The marker sits
/// in that store, and the handoff binds its path.
fn leased_store(root: &Path, marker: &Path) -> Result<(std::path::PathBuf, bool)> {
    let private = root.join("runtime/store");
    let system = Path::new(mise_pkg_store::system::STORE);
    match marker.parent() {
        Some(parent) if parent == private => Ok((private, false)),
        Some(parent) if parent == system => Ok((system.to_path_buf(), true)),
        _ => Err(eyre!("the marker is in no store a run leases")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::nix_backend::flake::{output::Prefix, runtime::Runtime};
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};

    #[test]
    fn the_reaper_accepts_a_marker_in_either_store_a_run_leases() {
        let root = Path::new("/home/u/.local/share/mise/nix");
        let marker = ".mise-running-0123456789abcdef";
        let private = root.join("runtime/store");
        assert_eq!(
            leased_store(root, &private.join(marker)).unwrap(),
            (private, false)
        );
        let system = Path::new("/nix/store");
        assert_eq!(
            leased_store(root, &system.join(marker)).unwrap(),
            (system.to_path_buf(), true)
        );
        for other in ["/tmp", "/nix", "/home/u/.local/share/mise/nix/runtime"] {
            assert!(leased_store(root, &Path::new(other).join(marker)).is_err());
        }
    }

    #[test]
    fn deferred_workers_exclude_removal_until_cleanup_finishes() -> Result<()> {
        use std::fs::TryLockError;
        use std::io::Write;

        let home = tempfile::tempdir()?;
        let parent = home.path().canonicalize()?;
        let data = parent.join("data");
        let root = parent.join(".mpkg");
        fs::create_dir(&data)?;
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        fs::write(root.join(".mise-data"), data.as_os_str().as_encoded_bytes())?;
        let locks = roots::NixRoot::test_guard(&data, &root)?;
        let runtime = Runtime::open(&root, "test")?;
        let mut dir = Prefix::new(&root, &runtime.lease)?;
        let running = runtime.lease.before_launch()?;
        let marker = running.handoff()?.0.to_path_buf();
        let staged = dir.path.join("needed-later");
        fs::write(&staged, "input")?;
        dir.retained = true;
        let (reader, mut worker) = io::pipe()?;
        let mut helper = defer(reader, pin(&dir.path)?, &dir.path, &running, &locks)?;
        drop(running);
        drop((dir, runtime, locks));

        // Probe both locks taken by implode, with no caller guards left.
        let check_busy = || -> Result<()> {
            for path in [&data, &root] {
                assert!(
                    matches!(File::open(path)?.try_lock(), Err(TryLockError::WouldBlock)),
                    "removal could lock {}",
                    path.display()
                );
            }
            Ok(())
        };
        check_busy()?;
        assert_eq!(fs::read(&staged)?, b"input");
        assert!(marker.is_file());
        // Hold cleanup at the runtime lease after the last writer exits.
        let store = File::open(root.join("runtime/store"))?;
        store.try_lock()?;
        worker.write_all(&[super::super::supervisor::DONE])?;
        drop(worker);
        // Opening the runtime store proves the helper already consumed
        // the supervisor's confirmation. Our exclusive lock stops it there.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        let handles = format!("/proc/{}/fd", helper.id());
        let path = root.join("runtime/store");
        while !fs::read_dir(&handles)?.any(|entry| {
            entry.is_ok_and(|e| e.path().read_link().is_ok_and(|target| target == path))
        }) {
            assert!(helper.try_wait()?.is_none() && std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        check_busy()?;
        drop(store);
        assert!(helper.wait()?.success());
        assert!(!marker.exists() && !staged.exists());
        File::open(&data)?.try_lock()?;
        File::open(&root)?.try_lock()?;
        Ok(())
    }

    #[test]
    fn handoff_requires_last_writer_and_original_objects() -> Result<()> {
        for mode in ["normal", "lost", "crash", "prefix", "marker", "forged"] {
            let tmp = tempfile::Builder::new()
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir()?;
            // The helper binds the resolved paths it sees through /proc.
            // Resolve a symlinked TMPDIR once, as the lock handoff test does.
            let root = tmp.path().canonicalize()?;
            let runtime = Runtime::open(&root, "test")?;
            let mut dir = Prefix::new(&root, &runtime.lease)?;
            let running = runtime.lease.before_launch()?;
            let marker = running.handoff()?.0.to_path_buf();
            let path = dir.path.clone();
            let outside = root.as_path().join("untouched");
            fs::write(&outside, "test")?;
            fs::create_dir(path.join("r"))?;
            symlink(&outside, path.join("r/link"))?;
            fs::set_permissions(path.join("r"), fs::Permissions::from_mode(0o555))?;
            // Special files directly in the prefix need an unlink too.
            {
                use nix::sys::stat::{Mode, SFlag, mknod};
                for (name, kind) in [("fifo", SFlag::S_IFIFO), ("socket", SFlag::S_IFSOCK)] {
                    mknod(&path.join(name), kind, Mode::S_IRWXU, 0)?;
                }
            }
            dir.retained = true;
            let (reader, first) = io::pipe()?;
            let mut last = first.try_clone()?;
            let mut helper = if mode == "forged" {
                // Even an unrelated anonymous pipe plus both real handles
                // cannot retire a marker without the launcher's handoff.
                let mut command = Command::new("/proc/self/exe");
                command
                    .arg0(HELPER)
                    .env_clear()
                    .stdin(reader)
                    .stdout(pin(&path)?)
                    .stderr(running.handoff()?.1);
                // SAFETY: setsid is async-signal-safe.
                unsafe {
                    command.pre_exec(|| nix::unistd::setsid().map(|_| ()).map_err(Into::into));
                }
                command.spawn()?
            } else {
                let guard = roots::NixRoot::test_guard(root.as_path(), root.as_path())?;
                defer(reader, pin(&path)?, &path, &running, &guard)?
            };
            drop(running);
            drop((dir, runtime, first));
            if mode != "forged" {
                assert!(helper.try_wait()?.is_none());
            }
            assert!(marker.exists() && path.exists());
            match mode {
                "crash" => helper.kill()?,
                "prefix" => {
                    fs::rename(&path, root.as_path().join("original"))?;
                    fs::DirBuilder::new().mode(0o700).create(&path)?;
                    fs::write(path.join("replacement"), "test")?;
                }
                "marker" => {
                    fs::rename(&marker, root.as_path().join("original"))?;
                    fs::write(&marker, "replacement")?;
                }
                _ => {}
            }
            if matches!(mode, "normal" | "prefix" | "marker") {
                std::io::Write::write_all(&mut last, &[super::super::supervisor::DONE])?;
            }
            drop(last);
            assert_eq!(helper.wait()?.success(), mode == "normal", "{mode}");
            File::open(root.as_path())?.try_lock()?;
            assert_eq!(marker.exists(), mode != "normal");
            assert_eq!(path.exists(), mode != "normal");
            assert_eq!(fs::read(&outside)?, b"test");
            if mode == "prefix" {
                assert!(path.join("replacement").exists());
                assert!(root.as_path().join("original/r/link").exists());
            }
            if mode == "marker" {
                assert_eq!(fs::read(&marker)?, b"replacement");
            }
        }
        Ok(())
    }
}
