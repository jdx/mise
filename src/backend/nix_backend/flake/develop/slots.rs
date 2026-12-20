//! Host-visible inputs for flake shell layers. Commands run on the host with
//! a captured environment that names these inputs, so each relocation stays
//! in place, unchanged, for as long as any command may use it.
//!
//! Each slot is a relocated input tree with a lock and an identity file.
//! Users hold the lock shared for as long as their command runs, and their
//! commands inherit it. A slot is only emptied and filled again under the
//! exclusive lock, so never while a command may use it. Beyond [KEEP]
//! filled slots, idle ones are emptied, least recently filled first, so that
//! a burst of concurrent shells does not keep its trees.
use mise_pkg_nix_build::BuildError;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const SLOTS: &str = "runtime/l";
// Each byte counts against every embedded store path, as for the kept
// development shell inputs (see super::reuse).
const _: () = assert!("/runtime/l/00".len() <= "/.dXXXX/dYYYYYY/s".len());
/// Slots kept for later commands when none of them is in use.
const KEEP: usize = 4;
/// Slots in use at once, by concurrent commands of different shells.
const MAX: usize = 100;

/// Keeps a slot's inputs in place until dropped and, after [Self::inherit],
/// until every child that inherited the lock has exited or closed it.
#[derive(Debug)]
pub(crate) struct Hold {
    lock: File,
    inputs: PathBuf,
}

impl Hold {
    pub(crate) fn inputs(&self) -> &Path {
        &self.inputs
    }

    /// Let the programs this process starts, and their children, keep the
    /// inputs too: the shared lock stays open across `exec`.
    pub(crate) fn inherit(&self) -> io::Result<()> {
        use nix::fcntl::{FcntlArg, FdFlag, fcntl};
        fcntl(&self.lock, FcntlArg::F_SETFD(FdFlag::empty()))
            .map(drop)
            .map_err(io::Error::from)?;
        debug!(
            "flake shell inputs {} stay locked on fd {} until the command exits",
            self.inputs.display(),
            self.lock.as_raw_fd()
        );
        Ok(())
    }
}

/// Use a slot with these inputs, or fill a free one. `fill` relocates the
/// inputs into an empty directory or verifies a populated one, as
/// `DevShellPlan::capture_env_reused` does, and returns what the command
/// needs. A populated slot that fails verification is filled again.
pub(super) fn acquire<T>(
    root: &Path,
    identity: &str,
    mut fill: impl FnMut(&Path) -> Result<T, BuildError>,
) -> eyre::Result<(Hold, T)> {
    let dir = root.join(SLOTS);
    super::super::runtime::private_dir(&root.join("runtime"))?;
    super::super::runtime::private_dir(&dir)?;
    let id = hex::encode(Sha256::digest(identity));
    // Another process can take a slot between filling it and sharing it.
    for _ in 0..3 {
        let existing = slots(&dir)?;
        let mut stale = None;
        for &n in &existing {
            let slot = Slot::new(&dir, n);
            if slot.id().as_deref() != Some(id.as_str()) {
                continue;
            }
            let lock = open_lock(&slot.lock)?;
            // Being filled for another shell.
            if lock.try_lock_shared().is_err() {
                continue;
            }
            if slot.id().as_deref() != Some(id.as_str()) {
                continue;
            }
            match fill(&slot.inputs) {
                Ok(value) => {
                    trim(&dir, n);
                    return Ok((slot.hold(lock), value));
                }
                // An interrupted fill, or inputs that changed on disk.
                Err(BuildError::Io(err)) if err.kind() != io::ErrorKind::Unsupported => {
                    debug!("filling flake shell inputs again: {err}");
                    stale = Some(n);
                }
                Err(err) => return Err(err.into()),
            }
        }
        for n in candidates(&dir, &existing, stale) {
            let slot = Slot::new(&dir, n);
            let lock = open_lock(&slot.lock)?;
            if lock.try_lock().is_err() {
                continue;
            }
            // Remove the identity first and write it last, so an
            // interrupted fill is never taken for these inputs.
            remove_if_present(&slot.id)?;
            reset(&slot.inputs)?;
            let value = fill(&slot.inputs)?;
            write_id(&slot.id, &id)?;
            // Not atomic: another process may fill the slot in between.
            // Its identity then differs, and this run starts over.
            lock.lock_shared()?;
            if slot.id().as_deref() == Some(id.as_str()) {
                trim(&dir, n);
                return Ok((slot.hold(lock), value));
            }
            break;
        }
    }
    eyre::bail!(
        "could not keep flake shell inputs in {}: every slot is in use",
        dir.display()
    )
}

struct Slot {
    inputs: PathBuf,
    lock: PathBuf,
    id: PathBuf,
}

impl Slot {
    fn new(dir: &Path, n: usize) -> Self {
        let name = format!("{n:02}");
        Self {
            inputs: dir.join(&name),
            lock: dir.join(format!("{name}.lock")),
            id: dir.join(format!("{name}.id")),
        }
    }

    fn id(&self) -> Option<String> {
        fs::read_to_string(&self.id).ok()
    }

    fn hold(self, lock: File) -> Hold {
        Hold {
            lock,
            inputs: self.inputs,
        }
    }
}

/// Lock every slot under the Nix root `root` exclusively, for removing the
/// root, and keep them locked until the returned locks are dropped. A slot
/// that a command, or a command it started, still holds is an error: its
/// inputs must stay in place for as long as that command runs.
pub(crate) fn lock_all(root: &Path) -> eyre::Result<Vec<File>> {
    let dir = root.join(SLOTS);
    let numbers = match slots(&dir) {
        Ok(numbers) => numbers,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let mut locks = Vec::new();
    for n in numbers {
        let slot = Slot::new(&dir, n);
        let lock = open_lock(&slot.lock)?;
        eyre::ensure!(
            lock.try_lock().is_ok(),
            "a command started with a flake shell still uses {}. Stop it, then retry",
            slot.inputs.display()
        );
        locks.push(lock);
    }
    Ok(locks)
}

/// The slots that exist, in order.
fn slots(dir: &Path) -> io::Result<Vec<usize>> {
    let mut slots = Vec::new();
    for entry in dir.read_dir()? {
        let name = entry?.file_name();
        if let Some(n) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".lock"))
            .filter(|n| n.len() == 2)
            .and_then(|n| n.parse::<usize>().ok())
        {
            slots.push(n);
        }
    }
    slots.sort_unstable();
    Ok(slots)
}

/// Slots to fill, in order of preference: the one that failed verification,
/// then any never filled, then a new one while fewer than [KEEP] exist, then
/// the least recently filled, then new ones up to [MAX] when every kept slot
/// is in use.
fn candidates(dir: &Path, existing: &[usize], stale: Option<usize>) -> Vec<usize> {
    let mut kept: Vec<(Option<std::time::SystemTime>, usize)> = existing
        .iter()
        .filter(|n| Some(**n) != stale)
        .map(|&n| {
            let filled = Slot::new(dir, n)
                .id
                .metadata()
                .and_then(|meta| meta.modified())
                .ok();
            (filled, n)
        })
        .collect();
    // Never filled (None) sorts first.
    kept.sort();
    let filled = kept.iter().position(|(time, _)| time.is_some());
    let (empty, filled) = kept.split_at(filled.unwrap_or(kept.len()));
    let mut fresh = (0..MAX).filter(|n| !existing.contains(n));
    let mut order: Vec<usize> = stale.into_iter().collect();
    order.extend(empty.iter().map(|(_, n)| n));
    if existing.len() < KEEP {
        order.extend(fresh.next());
    }
    order.extend(filled.iter().map(|(_, n)| n));
    order.extend(fresh);
    order
}

/// Empty idle filled slots other than `ours` beyond [KEEP], least recently
/// filled first, each under its exclusive lock. A slot in use is skipped.
/// The lock file stays, so a process that opened it keeps a valid lock; the
/// emptied slot is the first one filled again.
fn trim(dir: &Path, ours: usize) {
    let Ok(existing) = slots(dir) else {
        return;
    };
    let mut filled: Vec<(std::time::SystemTime, usize)> = existing
        .iter()
        .filter(|&&n| n != ours)
        .filter_map(|&n| {
            let modified = Slot::new(dir, n).id.metadata().and_then(|m| m.modified());
            modified.ok().map(|time| (time, n))
        })
        .collect();
    // Our own slot is one of the kept ones.
    let Some(mut excess) = (filled.len() + 1).checked_sub(KEEP).filter(|&n| n > 0) else {
        return;
    };
    filled.sort();
    for (_, n) in filled {
        if excess == 0 {
            break;
        }
        let slot = Slot::new(dir, n);
        let Ok(lock) = open_lock(&slot.lock) else {
            continue;
        };
        if lock.try_lock().is_err() {
            continue;
        }
        let emptied = remove_if_present(&slot.id)
            .and_then(|()| reset(&slot.inputs))
            .and_then(|()| fs::remove_dir(&slot.inputs));
        match emptied {
            Ok(()) => excess -= 1,
            Err(err) => debug!("could not empty flake shell inputs {n:02}: {err}"),
        }
    }
}

fn write_id(path: &Path, id: &str) -> io::Result<()> {
    let temp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    fs::write(temp.path(), id)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

/// Replace whatever is at `inputs` with an empty private directory. Only
/// call with the inputs' lock held exclusively.
pub(super) fn reset(inputs: &Path) -> io::Result<()> {
    match inputs.symlink_metadata() {
        Ok(meta) if meta.is_dir() && meta.uid() == nix::unistd::geteuid().as_raw() => {
            crate::file::remove_all(inputs).map_err(io::Error::other)?;
        }
        Ok(_) => {
            return Err(io::Error::other(format!(
                "{} is not a private directory",
                inputs.display()
            )));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    fs::DirBuilder::new().mode(0o700).create(inputs)
}

/// Open or create a private lock file, refusing links and shared files.
pub(super) fn open_lock(path: &Path) -> io::Result<File> {
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)?;
    let meta = lock.metadata()?;
    if !(meta.is_file()
        && meta.nlink() == 1
        && meta.mode() & 0o077 == 0
        && meta.uid() == nix::unistd::geteuid().as_raw())
    {
        return Err(io::Error::other(format!(
            "invalid flake shell inputs lock {}",
            path.display()
        )));
    }
    Ok(lock)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn root() -> tempfile::TempDir {
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap()
    }

    // Stand in for mise-pkg: fill empty inputs, and verify populated ones
    // against `closure`.
    fn shell(closure: &'static str) -> impl FnMut(&Path) -> Result<PathBuf, BuildError> {
        move |inputs| {
            let marker = inputs.join("closure");
            if inputs.read_dir()?.next().is_some() {
                if fs::read_to_string(&marker)? != closure {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "mismatch").into());
                }
            } else {
                fs::write(marker, closure)?;
            }
            Ok(inputs.to_owned())
        }
    }

    #[test]
    fn a_shell_reuses_its_slot_and_others_never_replace_one_in_use() -> eyre::Result<()> {
        let root = root();
        let (a, first) = acquire(root.path(), "a", shell("a"))?;
        drop(a);
        let (a, again) = acquire(root.path(), "a", shell("a"))?;
        assert_eq!(first, again);
        // `a` is in use, so `b` gets another slot.
        let (_b, other) = acquire(root.path(), "b", shell("b"))?;
        assert_ne!(other, again);
        assert_eq!(fs::read_to_string(again.join("closure"))?, "a");
        assert_eq!(a.inputs(), again);
        Ok(())
    }

    #[test]
    fn slots_are_replaced_least_recently_filled_first_beyond_the_kept_number() -> eyre::Result<()> {
        let root = root();
        let mut used = Vec::new();
        for name in ["a", "b", "c", "d"] {
            let (_, inputs) = acquire(root.path(), name, shell(name))?;
            used.push(inputs);
        }
        let (_, e) = acquire(root.path(), "e", shell("e"))?;
        assert_eq!(e, used[0]);
        assert_eq!(slots(&root.path().join(SLOTS))?.len(), KEEP);
        Ok(())
    }

    #[test]
    fn idle_slots_beyond_the_kept_number_are_emptied() -> eyre::Result<()> {
        let root = root();
        let dir = root.path().join(SLOTS);
        // Six shells at once need six slots.
        let holds = ["a", "b", "c", "d", "e", "f"]
            .into_iter()
            .map(|name| acquire(root.path(), name, shell(name)))
            .collect::<eyre::Result<Vec<_>>>()?;
        let filled = |dir: &Path| -> eyre::Result<usize> {
            Ok(slots(dir)?
                .into_iter()
                .filter(|&n| Slot::new(dir, n).id.exists())
                .count())
        };
        assert_eq!(filled(&dir)?, 6);
        let kept_inputs = holds[0].1.clone();
        drop(holds);
        // The next shell keeps what fits: its own slot and three others.
        let (_a, again) = acquire(root.path(), "a", shell("a"))?;
        assert_eq!(again, kept_inputs);
        assert_eq!(filled(&dir)?, KEEP);
        let trees = slots(&dir)?
            .into_iter()
            .filter(|&n| Slot::new(&dir, n).inputs.exists())
            .count();
        assert_eq!(trees, KEEP);
        Ok(())
    }

    #[test]
    fn removing_the_root_waits_for_no_slot_in_use() -> eyre::Result<()> {
        let root = root();
        assert!(lock_all(root.path())?.is_empty());
        let (held, inputs) = acquire(root.path(), "a", shell("a"))?;
        let err = lock_all(root.path()).unwrap_err();
        assert!(
            err.to_string().contains(&inputs.display().to_string()),
            "{err}"
        );
        drop(held);
        let locks = lock_all(root.path())?;
        assert_eq!(locks.len(), 1);
        // Held for the removal: a command meanwhile gets another slot.
        let (_other, other) = acquire(root.path(), "a", shell("a"))?;
        assert_ne!(other, inputs);
        drop(locks);
        Ok(())
    }

    #[test]
    fn a_slot_in_use_is_never_emptied() -> eyre::Result<()> {
        let root = root();
        let dir = root.path().join(SLOTS);
        let holds = ["a", "b", "c", "d", "e"]
            .into_iter()
            .map(|name| acquire(root.path(), name, shell(name)))
            .collect::<eyre::Result<Vec<_>>>()?;
        let (_f, _) = acquire(root.path(), "f", shell("f"))?;
        for (_, inputs) in &holds {
            assert!(inputs.join("closure").exists());
        }
        assert_eq!(slots(&dir)?.len(), 6);
        Ok(())
    }

    #[test]
    fn inputs_that_fail_verification_are_filled_again() -> eyre::Result<()> {
        let root = root();
        let (hold, inputs) = acquire(root.path(), "a", shell("a"))?;
        drop(hold);
        fs::write(inputs.join("closure"), "changed")?;
        let (_, again) = acquire(root.path(), "a", shell("a"))?;
        assert_eq!(again, inputs);
        assert_eq!(fs::read_to_string(again.join("closure"))?, "a");
        Ok(())
    }

    #[test]
    fn an_interrupted_fill_is_never_used() -> eyre::Result<()> {
        let root = root();
        let failed = acquire(root.path(), "a", |inputs: &Path| {
            fs::write(inputs.join("partial"), "")?;
            Err::<(), _>(BuildError::Invalid("stopped".into()))
        });
        assert!(failed.is_err());
        let (_, inputs) = acquire(root.path(), "a", shell("a"))?;
        assert_eq!(inputs, root.path().join(SLOTS).join("00"));
        assert!(!inputs.join("partial").exists());
        Ok(())
    }
}
