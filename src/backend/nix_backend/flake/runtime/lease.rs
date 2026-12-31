//! Flake substitution and development use the *verbatim* store, including
//! local source trees. The regular store registry cannot verify this layout.
//! Keep a shared lock on the same directory as the mise-pkg installer. Any
//! future collector must take it exclusively and reject unfinished workloads.
use super::super::super::gc;
use jdx_err::{Result, bail, ensure};
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Left in the user's own /nix/store by `mise nix store teardown`, under the
/// store's exclusive lock, once no workload holds or marks it. Every later
/// lease there refuses, so nothing starts on a store being deleted.
/// `mise nix store setup` removes it.
const TEARDOWN: &str = ".mise-teardown";

const TEARDOWN_PENDING: &str = "/nix/store is being removed by `mise nix store teardown`. \
     Run it again to finish, or run `mise nix store setup` to keep the store";

/// Before `mise nix store teardown` deletes the user's own /nix/store: fail
/// while any Nix command holds its lease or an unfinished workload marks it,
/// then leave [TEARDOWN] so that no later command starts there. The lock is
/// released before the store goes, as removing it on macOS unmounts the
/// volume, which an open descriptor would keep busy.
pub fn close_system_store() -> Result<()> {
    close(Path::new(jdix_store::system::STORE))
}

/// Fail with `refusal` if a workload marks `store`. Whether it still runs is not provable
/// here, so only a person can clear a marker that a killed mise left behind,
/// unless the computer has restarted since. `lock` is the exclusive lock on `store`, if the
/// caller holds it. Without it, markers from before a restart count too. Removes none, as this
/// is also for dry runs. See [remove_ended] for that.
pub(in super::super::super) fn check_no_markers(
    store: &Path,
    lock: Option<&File>,
    refusal: &str,
) -> Result<()> {
    let mut markers = markers(store)?;
    if let Some(lock) = lock {
        let (held, current) = (lock.metadata()?, store.symlink_metadata()?);
        ensure!(
            (held.dev(), held.ino()) == (current.dev(), current.ino()),
            "Nix runtime store changed while it was locked"
        );
        markers.retain(|path| !is_ended(path));
    }
    ensure!(
        markers.is_empty(),
        "{refusal}: {LEFT}. {}",
        advice(markers, ", and try again")
    );
    Ok(())
}

const LEFT: &str = "mise was stopped while a Nix build, program or shell ran, and parts of it \
     may still be running";

/// What to do about `markers`. `then` follows in the sentence that says to delete them.
fn advice(markers: Vec<PathBuf>, then: &str) -> String {
    let ends = |path: &PathBuf| {
        let marker = open_own(path).ok().flatten();
        marker.is_some_and(|marker| super::boot::ends_with_restart(&marker))
    };
    let close =
        "every program that mise started from the Nix store and let other mise commands finish";
    let what = if markers.iter().all(ends) {
        format!(
            "Restart the computer, and mise goes on by itself. Or close {close}, and delete what \
             marks it{then}"
        )
    } else {
        format!("Restart the computer, or close {close}. After either, delete what marks it{then}")
    };
    format!("{what}:\n  rm {}", quoted(markers))
}

fn markers(store: &Path) -> io::Result<Vec<PathBuf>> {
    let mut markers = Vec::new();
    for entry in fs::read_dir(store)? {
        let path = entry?.path();
        if path
            .file_name()
            .is_some_and(|name| name.as_encoded_bytes().starts_with(b".mise-running-"))
        {
            markers.push(path);
        }
    }
    markers.sort();
    Ok(markers)
}

/// Whether `path` is a marker from before a restart of the computer. If that isn't certain, it
/// counts. Only under the exclusive lock of the store: a command makes its marker under a
/// shared one, so none can appear meanwhile.
fn is_ended(path: &Path) -> bool {
    match open_own(path) {
        Ok(marker) => marker.is_some_and(|marker| super::boot::restarted_since(&marker)),
        Err(err) => {
            debug!("can't check {}: {err}", path.display());
            false
        }
    }
}

/// The marker at `path`, if it is a file that only this user's mise can have made. mise removes no
/// other, also not one with a second hard link, such as from a backup.
fn open_own(path: &Path) -> io::Result<Option<File>> {
    let marker = File::options()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)?;
    let (held, current) = (marker.metadata()?, path.symlink_metadata()?);
    let is_own = held.is_file()
        && held.nlink() == 1
        && held.uid() == nix::unistd::geteuid().as_raw()
        && (held.dev(), held.ino()) == (current.dev(), current.ino());
    Ok(is_own.then_some(marker))
}

/// The exclusive lock of `store`. `None` if there is no such store or a command uses it.
fn try_lock(store: &Path) -> io::Result<Option<File>> {
    let directory = File::options()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
        .open(store);
    match directory {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Ok(directory) => Ok(directory.try_lock().is_ok().then_some(directory)),
        Err(err) => Err(err),
    }
}

/// Remove the markers in `store` from before a restart of the computer, unless a command uses
/// it. With `dry_run` only return them.
pub(in super::super) fn remove_ended(store: &Path, dry_run: bool) -> Result<Vec<PathBuf>> {
    let Some(_lock) = try_lock(store)? else {
        return Ok(Vec::new());
    };
    let mut ended = markers(store)?;
    ended.retain(|path| is_ended(path));
    if !dry_run && !ended.is_empty() {
        for path in &ended {
            fs::remove_file(path)?;
        }
        gc::sync_dir(store)?;
    }
    Ok(ended)
}

fn quoted(markers: Vec<PathBuf>) -> String {
    let quote = |path: PathBuf| shell_words::quote(&path.to_string_lossy()).into_owned();
    markers.into_iter().map(quote).collect::<Vec<_>>().join(" ")
}

/// How old a marker is before [old_markers] tells about it, and how often it does.
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// In the directory that is said for the stores. Its time says when [old_markers] last looked.
const TOLD: &str = ".last-marker-check";

/// What to tell the user if the automatic cleanup can do nothing since more than a day, as
/// markers in `store` stop it. At most once a day, for which it leaves a file in `dir`. `None`
/// while a command uses the store, as its marker is one of them.
pub(in super::super) fn old_markers(
    dir: &Path,
    store: &Path,
    now: SystemTime,
) -> Result<Option<String>> {
    let old = |path: &Path| -> io::Result<bool> {
        let modified = path.symlink_metadata()?.modified()?;
        Ok(now.duration_since(modified).is_ok_and(|age| age >= DAY))
    };
    let told = dir.join(TOLD);
    let is_due = || match old(&told) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(true),
        is_old => is_old,
    };
    if !is_due()? {
        return Ok(None);
    }
    let mut found = Vec::new();
    let Some(_lock) = try_lock(store)? else {
        return Ok(None);
    };
    // Another command can have looked right before.
    if !is_due()? {
        return Ok(None);
    }
    for marker in markers(store)? {
        if old(&marker)? && !is_ended(&marker) {
            found.push(marker);
        }
    }
    File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(&told)?
        .set_modified(now)?;
    Ok((!found.is_empty()).then(|| {
        format!(
            "mise no longer cleans up the Nix store: {LEFT}. {}",
            advice(found, "")
        )
    }))
}

fn close(store: &Path) -> Result<()> {
    let directory = match File::options()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
        .open(store)
    {
        Ok(directory) => directory,
        // No store directory, so no command can be using one.
        Err(err)
            if err.kind() == io::ErrorKind::NotFound
                || matches!(
                    err.raw_os_error(),
                    Some(nix::libc::ENOTDIR | nix::libc::ELOOP)
                ) =>
        {
            return Ok(());
        }
        Err(err) => return Err(err.into()),
    };
    match directory.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => bail!(
            "a Nix command is using /nix/store. Let it finish, then run `mise nix store teardown` again"
        ),
        Err(fs::TryLockError::Error(err)) => return Err(err.into()),
    }
    check_no_markers(store, Some(&directory), "/nix/store can't be removed")?;
    File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(store.join(TEARDOWN))?
        .sync_all()?;
    gc::sync_dir(store)?;
    Ok(())
}

/// After `mise nix store setup`: let commands use the user's own /nix/store
/// again, if an unfinished teardown closed it.
pub fn reopen_system_store() -> Result<()> {
    reopen(Path::new(jdix_store::system::STORE))
}

fn reopen(store: &Path) -> Result<()> {
    match fs::remove_file(store.join(TEARDOWN)) {
        Ok(()) => gc::sync_dir(store),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// Whether an unfinished teardown closed the user's own /nix/store, so
/// that setup would reopen it.
pub fn system_store_closed() -> Result<bool> {
    closed(Path::new(jdix_store::system::STORE))
}

fn closed(store: &Path) -> Result<bool> {
    match store.join(TEARDOWN).symlink_metadata() {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn check_open(store: &Path) -> Result<()> {
    if closed(store)? {
        bail!(TEARDOWN_PENDING);
    }
    Ok(())
}

/// Held from before receipt lookup through publication or command completion.
/// Each reader has its own descriptor. The runtime writer lock stays separate.
pub(in super::super) struct Lease {
    store: PathBuf,
    directory: File,
}

impl Lease {
    pub(in super::super) fn acquire(store: &Path) -> Result<Self> {
        let directory = File::options()
            .read(true)
            .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
            .open(store)?;
        directory.lock_shared()?;
        let current = store.symlink_metadata()?;
        let held = directory.metadata()?;
        ensure!(
            current.is_dir() && current.dev() == held.dev() && current.ino() == held.ino(),
            "Nix runtime store changed during lease acquisition"
        );
        // Teardown leaves its marker under the exclusive lock, so a lease
        // taken after it sees the marker.
        if jdix_store::system::is_system_store(store) {
            check_open(store)?;
        }
        Ok(Self {
            store: store.to_owned(),
            directory,
        })
    }

    // A supervisor can die while its child still has live mounts. Publish a
    // blocker before spawn. Never clear it on Drop, PID reuse or elapsed time.
    // This is deliberately outside the installer's stage namespace.
    pub(in super::super) fn before_launch(&self) -> Result<Running<'_>> {
        let pending = tempfile::Builder::new()
            .prefix(".mise-running-")
            .rand_bytes(16)
            .tempfile_in(&self.store)?;
        super::boot::save(pending.as_file());
        pending.as_file().sync_all()?;
        gc::sync_dir(&self.store)?;
        let (file, path) = pending.keep()?;
        Ok(Running {
            lease: self,
            file,
            path,
        })
    }
}

#[must_use]
pub(in super::super) struct Running<'a> {
    lease: &'a Lease,
    file: File,
    path: PathBuf,
}

impl Running<'_> {
    #[cfg(target_os = "linux")]
    pub(in super::super) fn handoff(&self) -> std::io::Result<(&Path, File)> {
        Ok((&self.path, self.file.try_clone()?))
    }

    #[cfg(target_os = "linux")]
    pub(in super::super) fn resume(
        lease: &Lease,
        file: File,
        path: PathBuf,
    ) -> Result<Running<'_>> {
        let running = Running { lease, file, path };
        running.check()?;
        Ok(running)
    }

    #[cfg(target_os = "macos")]
    pub(in super::super) fn path(&self) -> &Path {
        &self.path
    }

    // Only after confirmed exit or a definite spawn failure. Refuse to
    // remove a different invocation's marker after a path substitution.
    pub(in super::super) fn finish(self) -> Result<()> {
        self.check()?;
        fs::remove_file(self.path)?;
        self.lease.directory.sync_all()?;
        Ok(())
    }

    /// Clear the marker when a build succeeded or failed with an error that
    /// confirms execution has ended. Wait/IO failures remain ambiguous and keep
    /// the marker in place. Returns `true` when the marker was cleared.
    pub(in super::super) fn finish_if_stopped<T>(
        self,
        result: &std::result::Result<T, jdix_nix_build::BuildError>,
    ) -> Result<bool> {
        if result.is_ok() || result.as_ref().is_err_and(nothing_left) {
            self.finish()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Clear the marker when a development command failed before launch or a
    /// cleanup error confirms the command already exited. Errors that may have
    /// started the command without confirming exit keep the marker in place.
    pub(in super::super) fn finish_if_never_launched(self, err: &jdix_nix_build::BuildError) {
        if (!err.may_have_launched() || cleanup_confirms_exit(err))
            && let Err(cleanup) = self.finish()
        {
            warn!(
                "could not remove the running marker of a command that is not running: {cleanup}"
            );
        }
    }

    fn check(&self) -> Result<()> {
        let held = self.file.metadata()?;
        let current = self.path.symlink_metadata()?;
        ensure!(
            current.is_file()
                && current.nlink() == 1
                && current.dev() == held.dev()
                && current.ino() == held.ino(),
            "Nix runtime lease marker changed"
        );
        Ok(())
    }
}

/// Whether the program that `status` is of may still run, in part. As for a build, a signal
/// can end the process that jdix waits for before the sandbox behind it is gone.
#[cfg(target_os = "linux")]
pub(in super::super) fn program_left(status: std::process::ExitStatus) -> bool {
    use std::os::unix::process::ExitStatusExt;
    if status.signal().is_none() && !mise_util::wind_down::requested() {
        return false;
    }
    super::interrupt::confirm_gone()
        .inspect_err(|err| {
            warn!("could not confirm that a stopped Nix program is gone: {err}. Cleanup of the Nix store waits until you say so")
        })
        .is_err()
}

/// A signal can end the process that jdix waits for before the sandbox behind it is gone.
/// So look for the sandbox itself then. Without that proof the marker stays.
#[cfg(target_os = "linux")]
fn nothing_left(err: &jdix_nix_build::BuildError) -> bool {
    use std::os::unix::process::ExitStatusExt;
    if !super::confirms_stopped(err) {
        return false;
    }
    let killed = matches!(
        err,
        jdix_nix_build::BuildError::Failed(status) if status.signal().is_some()
    );
    if !killed && !mise_util::wind_down::requested() {
        return true;
    }
    super::interrupt::confirm_gone()
        .inspect_err(|err| warn!("could not confirm that a stopped Nix build is gone: {err}"))
        .is_ok()
}

/// A process can have left the group that jdix kills. So if mise ended the build, look for
/// what is left, whatever the error is. Without that proof the marker stays.
#[cfg(target_os = "macos")]
fn nothing_left(err: &jdix_nix_build::BuildError) -> bool {
    if !mise_util::wind_down::ending() {
        return super::confirms_stopped(err);
    }
    super::interrupt::confirm_gone()
        .inspect_err(|err| warn!("could not confirm that a stopped Nix build is gone: {err}"))
        .is_ok()
}

fn cleanup_confirms_exit(err: &jdix_nix_build::BuildError) -> bool {
    #[cfg(target_os = "macos")]
    {
        matches!(
            err,
            jdix_nix_build::BuildError::DevShellCleanup(cleanup) if cleanup.outcome.is_ok()
        )
    }
    #[cfg(target_os = "linux")]
    {
        err.snapshot_cleanup()
            .is_some_and(|cleanup| cleanup.outcome.is_ok())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = err;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::nix_backend::flake::runtime::Runtime;
    use std::fs::TryLockError;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn teardown_waits_for_every_workload_then_closes_the_store() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let store = tmp.path().join("store");
        fs::create_dir(&store)?;
        // A command holding the lease keeps teardown out.
        let lease = Lease::acquire(&store)?;
        let error = close(&store).unwrap_err().to_string();
        assert!(error.contains("is using /nix/store"), "{error}");
        // So does a workload a killed launcher left running.
        let running = lease.before_launch()?;
        let path = running.path.clone();
        std::mem::forget(running);
        drop(lease);
        let error = close(&store).unwrap_err().to_string();
        assert!(error.contains("may still be running"), "{error}");
        assert!(!store.join(TEARDOWN).exists());
        fs::remove_file(path)?;
        assert!(!closed(&store)?);
        // Then it closes the store, and no later lease starts there.
        close(&store)?;
        assert!(closed(&store)?);
        let error = check_open(&store).unwrap_err().to_string();
        assert!(error.contains("being removed"), "{error}");
        // An interrupted teardown runs again, and setup reopens the store.
        close(&store)?;
        reopen(&store)?;
        assert!(!closed(&store)?);
        check_open(&store)?;
        // With no store directory, nothing can be using it.
        close(&tmp.path().join("missing"))
    }

    #[test]
    fn a_marker_from_before_a_restart_stops_nothing_under_the_lock() -> Result<()> {
        use rustix::fs::{XattrFlags, fgetxattr, fsetxattr};
        const NAME: &str = "user.mise.boot";
        let root = tempfile::tempdir()?;
        let runtime = Runtime::open(root.path(), "shell:test")?;
        let store = runtime.store.clone();
        let left = || -> Result<(File, PathBuf)> {
            let running = runtime.lease.before_launch()?;
            let left = (running.file.try_clone()?, running.path.clone());
            std::mem::forget(running);
            Ok(left)
        };
        let (current, current_path) = left()?;
        let (earlier, earlier_path) = left()?;
        let (old_mise, old_mise_path) = left()?;
        let mut saved = [0; 256];
        let Ok(length) = fgetxattr(&earlier, NAME, &mut saved[..]) else {
            // Not certain here, for example in a container or on tmpfs.
            return Ok(());
        };
        let saved = std::str::from_utf8(&saved[..length])?;
        let mut fields: Vec<_> = saved.split(' ').collect();
        fields[1] = "2f0c8d1e-6a51-4d0b-9c3e-0a7be4d15f62";
        fsetxattr(
            &earlier,
            NAME,
            fields.join(" ").as_bytes(),
            XattrFlags::REPLACE,
        )?;
        rustix::fs::fremovexattr(&old_mise, NAME)?;
        // A link to one from before the restart isn't one.
        let link = store.join(".mise-running-link");
        let outside = root.path().join("outside");
        fs::copy(&earlier_path, &outside)?;
        std::os::unix::fs::symlink(&outside, &link)?;
        drop(runtime);

        let said = check_no_markers(&store, None, "no")
            .unwrap_err()
            .to_string();
        assert!(said.contains(&*earlier_path.to_string_lossy()), "{said}");
        let lock = File::open(&store)?;
        lock.try_lock()?;
        let said = check_no_markers(&store, Some(&lock), "no")
            .unwrap_err()
            .to_string();
        assert!(!said.contains(&*earlier_path.to_string_lossy()));
        assert!(
            remove_ended(&store, false)?.is_empty(),
            "removed without the lock"
        );
        drop(lock);
        assert_eq!(
            remove_ended(&store, true)?,
            std::slice::from_ref(&earlier_path)
        );
        assert!(earlier_path.exists(), "a check or dry run removed it");
        assert_eq!(
            remove_ended(&store, false)?,
            std::slice::from_ref(&earlier_path)
        );
        assert!(!earlier_path.exists());
        // Only a marker that this removes after a restart needs nothing else.
        let goes_on = || advice(vec![current_path.clone()], "").contains("goes on by itself");
        assert!(goes_on());
        let backup = root.path().join("backup");
        fs::hard_link(&current_path, &backup)?;
        assert!(!goes_on());
        fs::remove_file(backup)?;
        let lock = File::open(&store)?;
        lock.try_lock()?;
        for path in [&current_path, &old_mise_path, &link] {
            assert!(path.symlink_metadata().is_ok());
            assert!(said.contains(&*path.to_string_lossy()), "{said}");
            fs::remove_file(path)?;
        }
        check_no_markers(&store, Some(&lock), "no")?;
        // Not the lock of this store.
        assert!(check_no_markers(root.path(), Some(&lock), "no").is_err());
        drop(current);
        Ok(())
    }

    #[test]
    fn tells_once_a_day_about_an_old_marker_that_nobody_holds() -> Result<()> {
        let root = tempfile::tempdir()?;
        let runtime = Runtime::open(root.path(), "shell:test")?;
        let store = runtime.store.clone();
        let running = runtime.lease.before_launch()?;
        let marker = running.path.clone();
        let look = |days: u32| {
            let now = SystemTime::now() + DAY * days;
            old_markers(&root.path().join("runtime"), &store, now)
        };
        // Its command still runs.
        assert!(look(2)?.is_none());
        std::mem::forget(running);
        drop(runtime);
        // It is new. That was today's look.
        assert!(look(0)?.is_none());
        assert!(look(0)?.is_none());
        let said = look(2)?.unwrap();
        assert!(said.contains(&format!("rm {}", marker.display())), "{said}");
        assert!(look(2)?.is_none());
        assert!(look(3)?.is_some());
        fs::remove_file(marker)?;
        assert!(look(5)?.is_none());
        Ok(())
    }

    #[test]
    fn running_workloads_release_the_writer_but_exclude_collection() -> Result<()> {
        let root = tempfile::tempdir()?;
        let runtime = Runtime::open(root.path(), "shell:test")?;
        let store = File::open(&runtime.store)?;
        assert!(matches!(store.try_lock(), Err(TryLockError::WouldBlock)));
        let cache = File::open(root.path().join("runtime"))?;
        let lease = runtime.lease.clone();
        drop(runtime);
        cache.try_lock()?;
        drop(cache);
        let first = lease.before_launch()?;
        let second = lease.before_launch()?;
        assert_ne!(first.path, second.path);
        first.finish()?;
        assert!(second.path.exists());
        assert!(matches!(store.try_lock(), Err(TryLockError::WouldBlock)));
        let other = Runtime::open(root.path(), "output:test")?;
        second.finish()?;
        drop(lease);
        assert!(matches!(store.try_lock(), Err(TryLockError::WouldBlock)));
        drop(other);
        store.try_lock()?;
        Ok(())
    }

    #[test]
    fn uncertain_exit_and_swapped_markers_keep_their_protection() -> Result<()> {
        let root = tempfile::tempdir()?;
        let runtime = Runtime::open(root.path(), "shell:test")?;
        let first = runtime.lease.before_launch()?;
        let abandoned = first.path.clone();
        drop(first);
        drop(runtime);
        let next = Runtime::open(root.path(), "shell:test")?;
        let second = next.lease.before_launch()?;
        let moved = second.path.clone();
        fs::rename(&abandoned, &moved)?;
        assert!(second.finish().is_err());
        assert!(moved.exists());
        assert_eq!(moved.metadata()?.permissions().mode() & 0o077, 0);
        Ok(())
    }

    #[test]
    fn finish_if_stopped_clears_confirmed_failures_and_keeps_ambiguous_ones() -> Result<()> {
        use jdix_nix_build::BuildError;

        let tmp = tempfile::tempdir()?;
        let store = tmp.path().join("store");
        fs::create_dir(&store)?;

        let lease = Lease::acquire(&store)?;
        let running = lease.before_launch()?;
        let marker = running.path.clone();
        let failed: std::result::Result<(), BuildError> = Err(BuildError::Failed(
            std::os::unix::process::ExitStatusExt::from_raw(1 << 8),
        ));
        assert!(running.finish_if_stopped(&failed)?);
        assert!(!marker.exists());
        drop(lease);
        // Confirmed build failure cleared its marker, so store cleanup proceeds.
        close(&store)?;
        reopen(&store)?;

        let lease = Lease::acquire(&store)?;
        let running = lease.before_launch()?;
        let marker = running.path.clone();
        let ambiguous: std::result::Result<(), BuildError> =
            Err(BuildError::Io(std::io::Error::other("waitpid failed")));
        assert!(!running.finish_if_stopped(&ambiguous)?);
        assert!(marker.exists());
        drop(lease);
        // Ambiguous wait/IO error kept its marker, blocking store cleanup.
        let error = close(&store).unwrap_err().to_string();
        assert!(error.contains("may still be running"), "{error}");
        fs::remove_file(marker)?;
        close(&store)?;
        Ok(())
    }

    #[test]
    fn finish_if_never_launched_clears_prelaunch_errors_and_keeps_started_ones() -> Result<()> {
        use jdix_nix_build::{BuildError, SandboxError};

        let tmp = tempfile::tempdir()?;
        let store = tmp.path().join("store");
        fs::create_dir(&store)?;

        let lease = Lease::acquire(&store)?;
        let running = lease.before_launch()?;
        let marker = running.path.clone();
        running.finish_if_never_launched(&BuildError::Invalid("setup failed".into()));
        assert!(!marker.exists());
        drop(lease);
        close(&store)?;
        reopen(&store)?;

        let lease = Lease::acquire(&store)?;
        let running = lease.before_launch()?;
        let marker = running.path.clone();
        running.finish_if_never_launched(&BuildError::Sandbox(SandboxError::Command(
            std::io::Error::other("wait failed"),
        )));
        assert!(marker.exists());
        drop(lease);
        let error = close(&store).unwrap_err().to_string();
        assert!(error.contains("may still be running"), "{error}");
        fs::remove_file(marker)?;
        close(&store)?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn finish_if_never_launched_handles_snapshot_cleanup_outcomes() -> Result<()> {
        use jdix_nix_build::{BuildError, SnapshotCleanup};
        use std::os::unix::process::ExitStatusExt;

        let tmp = tempfile::tempdir()?;
        let store = tmp.path().join("store");
        fs::create_dir(&store)?;

        // Never-launched snapshot cleanup failure clears the marker.
        let lease = Lease::acquire(&store)?;
        let running = lease.before_launch()?;
        let marker = running.path.clone();
        let err = BuildError::from(SnapshotCleanup {
            directory: tmp.path().join("snap"),
            started: false,
            outcome: Err(io::Error::other("spawn failed")),
            source: io::Error::other("rmdir failed"),
        });
        running.finish_if_never_launched(&err);
        assert!(!marker.exists());
        drop(lease);
        close(&store)?;
        reopen(&store)?;

        // Started snapshot cleanup failure with confirmed exit status clears the marker.
        let lease = Lease::acquire(&store)?;
        let running = lease.before_launch()?;
        let marker = running.path.clone();
        let err = BuildError::from(SnapshotCleanup {
            directory: tmp.path().join("snap"),
            started: true,
            outcome: Ok(std::process::ExitStatus::from_raw(0)),
            source: io::Error::other("rmdir failed"),
        });
        running.finish_if_never_launched(&err);
        assert!(!marker.exists());
        drop(lease);
        close(&store)?;
        reopen(&store)?;

        // Started snapshot cleanup failure with ambiguous outcome keeps the marker.
        let lease = Lease::acquire(&store)?;
        let running = lease.before_launch()?;
        let marker = running.path.clone();
        let err = BuildError::from(SnapshotCleanup {
            directory: tmp.path().join("snap"),
            started: true,
            outcome: Err(io::Error::other("wait failed")),
            source: io::Error::other("rmdir failed"),
        });
        running.finish_if_never_launched(&err);
        assert!(marker.exists());
        drop(lease);
        let error = close(&store).unwrap_err().to_string();
        assert!(error.contains("may still be running"), "{error}");
        fs::remove_file(marker)?;
        close(&store)?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn finish_if_never_launched_handles_dev_shell_cleanup_outcomes() -> Result<()> {
        use jdix_nix_build::{BuildError, DevShellCleanup};
        use std::os::unix::process::ExitStatusExt;
        use std::process::{ExitStatus, Output};

        let tmp = tempfile::tempdir()?;
        let store = tmp.path().join("store");
        fs::create_dir(&store)?;

        // DevShellCleanup with Ok(Output) confirms the child exited and clears the marker.
        let lease = Lease::acquire(&store)?;
        let running = lease.before_launch()?;
        let marker = running.path.clone();
        let err = BuildError::DevShellCleanup(Box::new(DevShellCleanup {
            directory: tmp.path().join("scratch"),
            outcome: Ok(Output {
                status: ExitStatus::from_raw(0),
                stdout: Vec::new(),
                stderr: Vec::new(),
            }),
            source: io::Error::other("rmdir failed"),
        }));
        running.finish_if_never_launched(&err);
        assert!(!marker.exists());
        drop(lease);
        close(&store)?;
        reopen(&store)?;

        // DevShellCleanup with Err outcome is ambiguous and keeps the marker.
        let lease = Lease::acquire(&store)?;
        let running = lease.before_launch()?;
        let marker = running.path.clone();
        let err = BuildError::DevShellCleanup(Box::new(DevShellCleanup {
            directory: tmp.path().join("scratch"),
            outcome: Err(io::Error::other("wait failed")),
            source: io::Error::other("rmdir failed"),
        }));
        running.finish_if_never_launched(&err);
        assert!(marker.exists());
        drop(lease);
        let error = close(&store).unwrap_err().to_string();
        assert!(error.contains("may still be running"), "{error}");
        fs::remove_file(marker)?;
        close(&store)?;
        Ok(())
    }
}
