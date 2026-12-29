//! Host-visible inputs for flake shell layers. Commands run on the host with
//! a captured environment that names these inputs, so each relocation stays
//! in place, unchanged, for as long as any command may use it.
//!
//! Each slot is a relocated input tree with a lock and an identity file.
//! Users hold the lock shared for as long as their command runs, and their
//! commands inherit it. A slot is only emptied and filled again under the
//! exclusive lock, so never while a command may use it. Beyond [KEEP]
//! filled slots, idle ones are emptied, those filled or replaced longest ago first, so that
//! a burst of concurrent shells does not keep its trees. A slot that a prepared
//! shell's record names (see super::prepared) does not count among those: the
//! user's shells use it without a lock.
use jdix_nix_build::BuildError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

#[cfg(test)]
use crate::backend::nix_backend::roots::slots::lock_all;
pub(super) use crate::backend::nix_backend::roots::slots::open_lock;
use crate::backend::nix_backend::roots::slots::{SLOTS, slots};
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
pub struct Hold {
    lock: File,
    inputs: PathBuf,
}

impl Hold {
    pub(crate) fn inputs(&self) -> &Path {
        &self.inputs
    }

    /// The slot's number.
    pub(super) fn slot(&self) -> usize {
        let name = self.inputs.file_name().and_then(|name| name.to_str());
        name.and_then(|name| name.parse().ok()).unwrap_or_default()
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

/// Names the inputs that a [Hold] keeps in place, for a process that runs the
/// same command again.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct Inputs {
    root: PathBuf,
    slot: usize,
    identity: String,
}

impl Inputs {
    pub(super) fn new(root: &Path, hold: &Hold, identity: &str) -> Self {
        Self {
            root: root.to_path_buf(),
            slot: hold.slot(),
            identity: identity.to_string(),
        }
    }

    /// Hold them for this process and the programs it starts, unless the slot
    /// has other inputs now.
    pub fn share_with_children(&self) -> Option<Hold> {
        let hold = hold(&self.root, self.slot, &self.identity)?;
        hold.inherit().ok().map(|()| hold)
    }
}

fn digest(identity: &str) -> String {
    hex::encode(Sha256::digest(identity))
}

/// Whether slot `n` has the inputs of `identity`, without a promise that it
/// keeps them.
pub(super) fn is_filled(root: &Path, n: usize, identity: &str) -> bool {
    let slot = Slot::new(&root.join(SLOTS), n);
    slot.id().as_deref() == Some(digest(identity).as_str()) && slot.inputs.is_dir()
}

/// Count slot `n` of `identity` as filled now: its record names another slot
/// from here on, but open terminals use these inputs until their next prompt.
pub(super) fn note_replaced(runtime: &Path, n: usize, identity: &str) {
    let Some(root) = runtime.parent() else {
        return;
    };
    if is_filled(root, n, identity) {
        let id = Slot::new(&root.join(SLOTS), n).id;
        let touched = File::options()
            .write(true)
            .open(id)
            .and_then(|file| file.set_modified(std::time::SystemTime::now()));
        if let Err(err) = touched {
            debug!("could not note that flake shell inputs {n:02} were replaced: {err}");
        }
    }
}

/// Hold slot `n` as [acquire] left it for `identity`, unless it has other
/// inputs now or is being filled.
pub(super) fn hold(root: &Path, n: usize, identity: &str) -> Option<Hold> {
    if !is_filled(root, n, identity) {
        return None;
    }
    let slot = Slot::new(&root.join(SLOTS), n);
    let lock = open_lock(&slot.lock).ok()?;
    lock.try_lock_shared().ok()?;
    is_filled(root, n, identity).then(|| slot.hold(lock))
}

/// How to provide a slot's inputs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Fill {
    /// Relocate them into an empty directory or verify a populated one, as
    /// `DevShellPlan::capture_env_reused` does.
    Reusable,
    /// Relocate them into an empty directory without asking whether they can be
    /// verified later, as `DevShellPlan::capture_env_relocated` does.
    Unverified,
}

fn unsupported(err: &BuildError) -> bool {
    matches!(err, BuildError::Io(err) if err.kind() == io::ErrorKind::Unsupported)
}

/// Use a slot with these inputs, or fill a free one. `fill` provides them and
/// returns what the command needs. A populated slot that fails verification is
/// filled again. Where no slot can be verified, such as in a terminal whose
/// files macOS labels, each call fills another one.
pub(super) fn acquire<T>(
    root: &Path,
    identity: &str,
    mut fill: impl FnMut(&Path, Fill) -> Result<T, BuildError>,
) -> jdx_err::Result<(Hold, T)> {
    let dir = root.join(SLOTS);
    super::super::runtime::private_dir(&root.join("runtime"))?;
    super::super::runtime::private_dir(&dir)?;
    let id = digest(identity);
    // Another process can take a slot between filling it and sharing it.
    for _ in 0..3 {
        let existing = slots(&dir)?;
        let mut stale = None;
        let mut old = false;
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
            // Not `stale`: open terminals may use it without a lock, and all
            // but that program works.
            if has_old_fhs_start(&slot.inputs) {
                debug!(
                    "setting up the flake shell inputs in {} again: an earlier version made \
                     its buildFHSEnv program, which needs a store in /nix",
                    slot.inputs.display()
                );
                old = true;
                continue;
            }
            match fill(&slot.inputs, Fill::Reusable) {
                Ok(value) => {
                    trim(&dir, n);
                    return Ok((slot.hold(lock), value));
                }
                // Nobody can tell whether they changed. Not `stale`: open
                // terminals can use them without a lock, also for a while after
                // a record named another slot. So they wait their turn, which
                // for recorded ones only comes when all [MAX] slots are taken.
                Err(err) if unsupported(&err) => {
                    debug!("not using flake shell inputs {n:02} again: {err}");
                }
                // An interrupted fill, or inputs that changed on disk.
                Err(BuildError::Io(err)) => {
                    debug!("filling flake shell inputs again: {err}");
                    stale = Some(n);
                }
                Err(err) => return Err(err.into()),
            }
        }
        let recorded = kept(&dir);
        for n in candidates(&dir, &existing, &recorded, stale, old) {
            let slot = Slot::new(&dir, n);
            let lock = open_lock(&slot.lock)?;
            if lock.try_lock().is_err() {
                continue;
            }
            // Its last user can have recorded it before letting it go.
            if !recorded.contains(&n) && kept(&dir).contains(&n) {
                continue;
            }
            // Remove the identity first and write it last, so an
            // interrupted fill is never taken for these inputs.
            remove_if_present(&slot.id)?;
            reset(&slot.inputs)?;
            let value = match fill(&slot.inputs, Fill::Reusable) {
                Err(err) if unsupported(&err) => {
                    debug!("later commands cannot verify these flake shell inputs: {err}");
                    reset(&slot.inputs)?;
                    fill(&slot.inputs, Fill::Unverified)?
                }
                result => result?,
            };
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
    jdx_err::bail!(
        "could not keep flake shell inputs in {}: every slot is in use",
        dir.display()
    )
}

/// Whether `inputs` has a start script of nixpkgs' `buildFHSEnv` as jdix 1.8.1
/// and earlier relocated them. Verification accepts it, because it only
/// notices what changed since, but the program needs a store in `/nix`.
fn has_old_fhs_start(inputs: &Path) -> bool {
    // By then, no shell that is still in use was set up by such a version.
    // Remove this check and what calls it.
    remove_by!("2027.12.0", "old-fhs-start-scripts");
    let entries = inputs.read_dir().into_iter().flatten().flatten();
    let objects: BTreeSet<PathBuf> = entries.map(|entry| entry.path()).collect();
    let is_object = |path: &str| {
        let object = objects.get(Path::new(path));
        object.is_some_and(|object| object.as_os_str() == path)
    };
    objects.iter().any(|path| {
        // nixpkgs names them so since 23.05.
        path.as_os_str().as_encoded_bytes().ends_with(b"-bwrap")
            && jdix_relocate::is_old_fhs_start(path, &is_object)
    })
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

/// Slots to fill, in order of preference: the one that failed verification,
/// then any never filled, then a new one while fewer than [KEEP] exist, then
/// the least recently filled, then new ones up to [MAX] when every kept slot
/// is in use. The ones that records of prepared shells keep come last, and not
/// at all if this shell has `old` inputs, which work but for one program.
fn candidates(
    dir: &Path,
    existing: &[usize],
    recorded: &BTreeSet<usize>,
    stale: Option<usize>,
    old: bool,
) -> Vec<usize> {
    let mut kept: Vec<(Option<std::time::SystemTime>, usize)> = existing
        .iter()
        .filter(|n| Some(**n) != stale && !recorded.contains(n))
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
    let few = kept.len() + usize::from(stale.is_some()) < KEEP;
    let mut fresh = (0..MAX).filter(|n| !existing.contains(n));
    let mut order: Vec<usize> = stale.into_iter().collect();
    order.extend(empty.iter().map(|(_, n)| n));
    if few {
        order.extend(fresh.next());
    }
    order.extend(filled.iter().map(|(_, n)| n));
    order.extend(fresh);
    if !old {
        order.extend(recorded.iter().filter(|n| Some(**n) != stale));
    }
    order
}

/// The filled slots that records of prepared shells name.
fn kept(dir: &Path) -> BTreeSet<usize> {
    let Some(runtime) = dir.parent() else {
        return BTreeSet::new();
    };
    super::prepared::kept_slots(runtime)
        .into_iter()
        .filter(|(n, drv)| Slot::new(dir, *n).id().as_deref() == Some(digest(drv).as_str()))
        .map(|(n, _)| n)
        .collect()
}

/// Empty idle filled slots other than `ours` beyond [KEEP], least recently
/// filled first, each under its exclusive lock. A slot in use is skipped.
/// The lock file stays, so a process that opened it keeps a valid lock; the
/// emptied slot is the first one filled again.
fn trim(dir: &Path, ours: usize) {
    let Ok(existing) = slots(dir) else {
        return;
    };
    let recorded = kept(dir);
    let mut filled: Vec<(std::time::SystemTime, usize)> = existing
        .iter()
        .filter(|&&n| n != ours && !recorded.contains(&n))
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
        // Its last user can have recorded it before letting it go.
        if lock.try_lock().is_err() || kept(dir).contains(&n) {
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
    fn shell(closure: &'static str) -> impl FnMut(&Path, Fill) -> Result<PathBuf, BuildError> {
        move |inputs, _| {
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
    fn a_shell_reuses_its_slot_and_others_never_replace_one_in_use() -> jdx_err::Result<()> {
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

    /// As in a terminal whose files macOS labels.
    #[test]
    fn a_shell_whose_inputs_can_not_be_verified_gets_new_ones() -> jdx_err::Result<()> {
        let root = root();
        let mut calls = Vec::new();
        let mut open = || {
            calls.clear();
            let found = acquire(root.path(), "a", |inputs, how| {
                let empty = inputs.read_dir()?.next().is_none();
                calls.push((how, empty));
                match how {
                    Fill::Reusable => Err(io::Error::from(io::ErrorKind::Unsupported).into()),
                    Fill::Unverified => Ok(fs::write(inputs.join("closure"), "a")?),
                }
            });
            found.map(|(hold, ())| (hold, calls.clone()))
        };
        let new = [(Fill::Reusable, true), (Fill::Unverified, true)];
        let (first, calls) = open()?;
        assert_eq!(calls, new);
        // One in use stays as it is.
        let (second, calls) = open()?;
        assert_eq!(calls[0], (Fill::Reusable, false));
        assert_eq!(calls[1..], new);
        assert_ne!(first.inputs(), second.inputs());
        assert!(first.inputs().join("closure").is_file());
        // An idle one too: a terminal may use it until its next prompt, also if
        // the record that named it has another by now.
        let idle = second.inputs().to_owned();
        drop(second);
        let (third, calls) = open()?;
        assert_eq!(calls[calls.len() - 2..], new);
        assert_ne!(third.inputs(), idle);
        assert!(idle.join("closure").is_file());
        // It is filled again after the others.
        let (fourth, _) = open()?;
        assert_ne!(fourth.inputs(), idle);
        let (fifth, _) = open()?;
        assert_eq!(fifth.inputs(), idle);
        // Any other error still counts.
        drop((first, third, fourth, fifth));
        let failed = acquire(root.path(), "b", |_, _| -> Result<(), _> {
            Err(io::Error::from(io::ErrorKind::PermissionDenied).into())
        });
        assert!(failed.is_err());
        Ok(())
    }

    #[test]
    fn slots_are_replaced_least_recently_filled_first_beyond_the_kept_number() -> jdx_err::Result<()>
    {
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
    fn a_slot_whose_record_was_replaced_counts_as_filled_then() -> jdx_err::Result<()> {
        let root = root();
        let mut used = Vec::new();
        for name in ["a", "b", "c", "d"] {
            let (hold, inputs) = acquire(root.path(), name, shell(name))?;
            used.push((hold.slot(), inputs));
        }
        let runtime = root.path().join("runtime");
        note_replaced(&runtime, used[0].0, "a");
        // Filled for another shell since.
        note_replaced(&runtime, used[1].0, "a");
        for (name, slot) in [("e", 1), ("f", 2), ("g", 3), ("h", 0)] {
            let (_, inputs) = acquire(root.path(), name, shell(name))?;
            assert_eq!(inputs, used[slot].1);
        }
        Ok(())
    }

    #[test]
    fn idle_slots_beyond_the_kept_number_are_emptied() -> jdx_err::Result<()> {
        let root = root();
        let dir = root.path().join(SLOTS);
        // Six shells at once need six slots.
        let holds = ["a", "b", "c", "d", "e", "f"]
            .into_iter()
            .map(|name| acquire(root.path(), name, shell(name)))
            .collect::<jdx_err::Result<Vec<_>>>()?;
        let filled = |dir: &Path| -> jdx_err::Result<usize> {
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
    fn a_slot_that_a_record_names_stays_until_no_other_is_left() -> jdx_err::Result<()> {
        let root = root();
        let dir = root.path().join(SLOTS);
        for name in ["a", "b", "c", "d"] {
            acquire(root.path(), name, shell(name))?;
        }
        let existing = slots(&dir)?;
        let recorded = [0, 1].into();
        let order = candidates(&dir, &existing, &recorded, None, false);
        // Two others are filled, so there is room for new ones first.
        assert_eq!(order[..4], [4, 2, 3, 5]);
        assert_eq!(order[MAX - 2..], [0, 1]);
        assert_eq!(order.len(), MAX);
        // Terminals may have those open, which old inputs are no reason to break.
        let order = candidates(&dir, &existing, &recorded, None, true);
        assert_eq!(order[..4], [4, 2, 3, 5]);
        assert_eq!(order.len(), MAX - 2);
        assert!(!order.contains(&0) && !order.contains(&1));
        Ok(())
    }

    #[test]
    fn a_filled_slot_is_held_for_its_own_inputs_only() -> jdx_err::Result<()> {
        let root = root();
        let (first, inputs) = acquire(root.path(), "a", shell("a"))?;
        let n = first.slot();
        drop(first);
        assert!(hold(root.path(), n, "b").is_none());
        let held = hold(root.path(), n, "a").unwrap();
        assert_eq!(held.inputs(), inputs);
        assert!(
            open_lock(&Slot::new(&root.path().join(SLOTS), n).lock)?
                .try_lock()
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn removing_the_root_waits_for_no_slot_in_use() -> jdx_err::Result<()> {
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
    fn a_slot_in_use_is_never_emptied() -> jdx_err::Result<()> {
        let root = root();
        let dir = root.path().join(SLOTS);
        let holds = ["a", "b", "c", "d", "e"]
            .into_iter()
            .map(|name| acquire(root.path(), name, shell(name)))
            .collect::<jdx_err::Result<Vec<_>>>()?;
        let (_f, _) = acquire(root.path(), "f", shell("f"))?;
        for (_, inputs) in &holds {
            assert!(inputs.join("closure").exists());
        }
        assert_eq!(slots(&dir)?.len(), 6);
        Ok(())
    }

    #[test]
    fn inputs_that_fail_verification_are_filled_again() -> jdx_err::Result<()> {
        let root = root();
        let (hold, inputs) = acquire(root.path(), "a", shell("a"))?;
        drop(hold);
        fs::write(inputs.join("closure"), "changed")?;
        let (_, again) = acquire(root.path(), "a", shell("a"))?;
        assert_eq!(again, inputs);
        assert_eq!(fs::read_to_string(again.join("closure"))?, "a");
        Ok(())
    }

    /// The start script that nixpkgs 25.11 makes, with one object in place of
    /// all packages. Taken from jdix's tests, and the text itself from
    /// `build-fhsenv-bubblewrap` of nixpkgs (MIT).
    const FHS_START: &str = include_str!("fhs-start.txt");

    #[test]
    fn a_shell_with_an_old_fhs_program_gets_another_slot_once() -> jdx_err::Result<()> {
        let root = root();
        let path = root.path().canonicalize()?;
        let mut fills = 0;
        let mut relocate = |adapted: bool| {
            acquire(&path, "a", |inputs: &Path, _| {
                let start = inputs.join("1-demo-bwrap");
                if !start.exists() {
                    fills += 1;
                    let libc = inputs.join("0-glibc-1");
                    fs::create_dir(&libc)?;
                    let mut text = FHS_START.replace("@libc@", libc.to_str().unwrap());
                    if adapted {
                        text = text
                            .replace("\n  \"${auto_mounts[@]}\"\n", "\n")
                            .replace("  --bind /nix", "\"${auto_mounts[@]}\" --bind-try /nix");
                    }
                    fs::write(&start, text)?;
                }
                Ok(())
            })
        };
        let (old, ()) = relocate(false)?;
        let (new, ()) = relocate(true)?;
        assert_ne!(old.slot(), new.slot());
        // Open terminals can still use it.
        assert!(is_filled(&path, old.slot(), "a"));
        drop(old);
        let kept = new.slot();
        drop(new);
        assert_eq!(relocate(true)?.0.slot(), kept);
        assert_eq!(fills, 2);
        Ok(())
    }

    #[test]
    fn an_interrupted_fill_is_never_used() -> jdx_err::Result<()> {
        let root = root();
        let failed = acquire(root.path(), "a", |inputs: &Path, _| {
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
