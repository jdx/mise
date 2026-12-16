//! Where `mise lock` puts the release artifacts it downloads only to hash or verify, with
//! their checksum, provenance and signature files: aqua, the git forges, spm, the `http:`
//! and core-plugin downloads in `lockfile::generate`, and the check of a locked download all
//! use [`download_dir`].

use std::path::{Path, PathBuf};

use eyre::Result;

use crate::dirs;

/// `MISE_CACHE_DIR/lock-provenance`, which holds the directories [`download_dir`] makes.
fn root() -> PathBuf {
    dirs::CACHE.join("lock-provenance")
}

/// A scratch directory for one lock-time download, under `MISE_CACHE_DIR/lock-provenance`.
///
/// Deliberately not `TEMP`. A lockfile is a committed artifact, so its contents must not
/// depend on where a machine happens to point `TEMP` — and they did: on Windows a `TEMP`
/// deep enough to push this download past `MAX_PATH` made the download fail, which drops
/// `provenance` for the current platform from the generated lockfile. On Linux `/tmp` is
/// often a small tmpfs, and `mise lock` verifies every target platform's artifact, several
/// at once: for a few large tools that is gigabytes, which filled it (#16968).
///
/// Deliberately not `MISE_DOWNLOADS_DIR` either, though that is where install puts the same
/// artifact. This copy is verified and thrown away, never reused, and cleanup on drop is
/// best-effort: a crash or a failed delete strands a randomly named directory. At the root of
/// the persistent downloads directory nothing would ever collect it — not `mise cache clear`,
/// not the per-tool download cleanup. Under a named directory in the cache, ordinary cache
/// pruning sweeps it up once its process is gone (see [`LockScratch`]).
pub(crate) fn download_dir() -> Result<LockScratch> {
    LockScratch::claim(&root())
}

/// A lock-time scratch directory `<name>`, held through a lock on `<name>.lock` beside it.
///
/// Cache pruning leaves a directory alone while its lock is held, however old its files
/// look: a stalled download or a long provenance check reads and writes nothing for as long
/// as it takes. The OS drops the lock when the process ends, however it ends, so a directory
/// a crash left behind ages and is pruned like any other cache entry. The directory and its
/// lock file are deleted on drop.
pub(crate) struct LockScratch {
    dir: PathBuf,
    lock_path: PathBuf,
    lock: Option<fslock::LockFile>,
}

impl LockScratch {
    fn claim(root: &Path) -> Result<Self> {
        // Cache pruning may remove `root` once it is empty and old, between its creation
        // and the lock file's, or an abandoned folder may still sit under the name a new
        // lock file was given. Both are a race with a sweep, which a fresh name settles.
        const ATTEMPTS: usize = 3;
        for attempt in 1.. {
            match Self::try_claim(root) {
                Err(err) if attempt < ATTEMPTS && is_a_lost_race(&err) => continue,
                result => return result,
            }
        }
        unreachable!()
    }

    fn try_claim(root: &Path) -> Result<Self> {
        // `<root>.lock`, held while the folder is made. Cache pruning takes it from its
        // last look at `root` to the removal of `root`, so a folder made here is either
        // seen by that look or made after `root` is gone and created again.
        let mut root_lock_name = root
            .file_name()
            .ok_or_else(|| eyre::eyre!("no folder name in {}", root.display()))?
            .to_os_string();
        root_lock_name.push(".lock");
        let root_lock_path = root.with_file_name(root_lock_name);
        if let Some(parent) = root.parent() {
            crate::file::create_dir_all(parent)?;
        }
        let _root_lock = lock_at(&root_lock_path)?;
        crate::file::create_dir_all(root)?;
        let lock_path = tempfile::Builder::new()
            .prefix(".tmp")
            .suffix(".lock")
            .tempfile_in(root)?
            .into_temp_path()
            .keep()?;
        let mut lock = fslock::LockFile::open(&lock_path)?;
        eyre::ensure!(
            lock.try_lock()?,
            "could not lock {}",
            crate::file::display_path(&lock_path)
        );
        // The lock is held before the directory exists, so pruning never sees it unheld.
        let dir = lock_path.with_extension("");
        if let Err(err) = std::fs::create_dir(&dir) {
            drop(lock);
            let _ = std::fs::remove_file(&lock_path);
            return Err(err.into());
        }
        Ok(Self {
            dir,
            lock_path,
            lock: Some(lock),
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for LockScratch {
    fn drop(&mut self) {
        let removed = match std::fs::remove_dir_all(&self.dir) {
            Ok(()) => true,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
            Err(err) => {
                debug!(
                    "failed to remove {}: {err}",
                    crate::file::display_path(&self.dir)
                );
                false
            }
        };
        // Windows cannot delete a file another handle has open, so unlock first.
        drop(self.lock.take());
        // A directory that could not be removed keeps its now unheld lock file, and the
        // two are pruned together once they are old enough.
        if removed {
            let _ = std::fs::remove_file(&self.lock_path);
        }
    }
}

/// The file at `path`, created if missing, locked by this process.
///
/// Cache pruning deletes a lock file with its lock held. A process that opened the file
/// just before gets the lock only once the file is gone from `path`, and a lock on it then
/// guards nothing anyone else can find, so it opens `path` again. Opened without
/// truncating, so taking the lock does not make the file look freshly written.
fn lock_at(path: &Path) -> Result<std::fs::File> {
    const ATTEMPTS: usize = 10;
    for _ in 0..ATTEMPTS {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        file.lock()?;
        let locked = same_file::Handle::from_file(file.try_clone()?)?;
        if same_file::Handle::from_path(path).is_ok_and(|at_path| at_path == locked) {
            return Ok(file);
        }
    }
    eyre::bail!(
        "could not lock {}: it kept being removed",
        crate::file::display_path(path)
    )
}

/// Whether `err` is a sweep removing `root` or a lock file under a claim, or leaving a
/// folder where the claim's new name points.
fn is_a_lost_race(err: &eyre::Report) -> bool {
    err.chain()
        .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
        .any(|err| {
            // Windows refuses to open a file that is being deleted.
            matches!(
                err.kind(),
                std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::AlreadyExists
                    | std::io::ErrorKind::PermissionDenied
            )
        })
}

/// A note about the scratch directory's length, appended when lock-time verification fails.
///
/// Moving the scratch out of `TEMP` removed one environment variable from the answer, not the
/// arithmetic: `MISE_CACHE_DIR` is configurable too, and past `MAX_PATH` the download comes back
/// as a bare `os error 3` while the lockfile quietly loses `provenance` for this platform.
/// Measured on 2026.8.6: with the cache at 200 characters `mise install` and `mise lock` both
/// still exit 0, so nothing else fails at that depth to suggest why.
///
/// This deliberately annotates the *failure* rather than predicting it. Several files land in
/// that directory — the artifact and its `.mise-part.json` sidecar, a checksum file, a
/// provenance or signature file — with names taken from URLs, and a check on any one of them
/// passes while a later one is longer. Reporting after the fact covers all of them.
pub(crate) fn length_hint() -> String {
    length_hint_for(&root())
}

/// Split out from [`length_hint`] so it can be tested without depending on wherever the
/// machine running the tests happens to keep its cache.
fn length_hint_for(root: &Path) -> String {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;

        // The scratch adds `\.tmpXXXXXX` and then a downloaded name; 64 is a modest allowance
        // for both, so this fires while a real name could still have fitted. That is the right
        // side to err on for a note that is only printed once something has already failed.
        const ALLOWANCE: usize = 64;

        let len = root.as_os_str().encode_wide().count();
        if len + ALLOWANCE >= crate::file::MAX_PATH {
            return format!(
                "\nthe download directory is {len} characters ({}) and Windows stops at {}, \
                 which may be the reason — point MISE_CACHE_DIR at a shorter directory",
                crate::file::display_path(root),
                crate::file::MAX_PATH,
            );
        }
    }
    #[cfg(not(windows))]
    let _ = root;
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lock_time_download_lands_in_a_sweepable_cache_directory() {
        // Two things at once. A lockfile is a committed artifact, so what `mise lock` writes
        // must not depend on where the machine points TEMP — and the scratch has to sit
        // somewhere ordinary cache clearing reaches, because `TempDir` cleanup is best-effort
        // and an orphan under the persistent downloads directory would never be collected.
        let expected = dirs::CACHE.join("lock-provenance");
        let dir = download_dir().unwrap();
        assert!(
            dir.path().starts_with(&expected),
            "expected {} to be under {}",
            dir.path().display(),
            expected.display()
        );
    }

    #[test]
    fn the_scratch_is_held_while_in_use_and_removed_with_its_lock_on_drop() {
        let cache = tempfile::tempdir().unwrap();
        let root = cache.path().join("lock-provenance");
        let scratch = LockScratch::claim(&root).unwrap();
        // The lock beside the root is only held while a folder is being made.
        let root_lock = std::fs::File::open(cache.path().join("lock-provenance.lock")).unwrap();
        assert!(
            root_lock.try_lock().is_ok(),
            "the root lock outlived the claim"
        );
        drop(root_lock);
        let dir = scratch.path().to_path_buf();
        let lock_path = scratch.lock_path.clone();
        assert!(dir.is_dir());
        // What cache pruning checks: another handle cannot take the lock.
        let other = std::fs::File::open(&lock_path).unwrap();
        assert!(other.try_lock().is_err(), "the scratch lock is not held");
        drop(other);

        drop(scratch);

        assert!(!dir.exists(), "the scratch directory was left behind");
        assert!(!lock_path.exists(), "the scratch lock file was left behind");
    }

    #[test]
    fn lock_at_locks_the_file_at_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock-provenance.lock");
        // A handle to a file that is then removed, as prune does, is not what
        // `lock_at` hands back.
        let stale = std::fs::File::create(&path).unwrap();
        std::fs::remove_file(&path).unwrap();

        let locked = lock_at(&path).unwrap();

        assert!(
            same_file::Handle::from_path(&path).unwrap()
                == same_file::Handle::from_file(locked.try_clone().unwrap()).unwrap()
        );
        let other = std::fs::File::open(&path).unwrap();
        assert!(other.try_lock().is_err(), "the lock is not held");
        drop(stale);
    }

    #[test]
    fn an_ordinary_cache_path_gets_no_length_note() {
        // The note is only worth printing when length is a plausible explanation, so on a
        // normal machine it must stay out of the way. On unix it never appears at all.
        let root = PathBuf::from(r"C:\Users\u\AppData\Local\Temp\mise\lock-provenance");
        assert_eq!(length_hint_for(&root), "");
    }

    #[test]
    #[cfg(windows)]
    fn a_deep_cache_path_says_which_variable_to_change() {
        // Measured: at a 200-character cache, `mise install` and `mise lock` both still exit
        // 0, so a failure here comes with no other signal about why.
        let root = PathBuf::from(format!(r"C:\{}", "d".repeat(200)));
        let hint = length_hint_for(&root);
        assert!(hint.contains("MISE_CACHE_DIR"), "{hint}");
        assert!(hint.contains("260"), "{hint}");
    }
}
