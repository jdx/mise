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
//!
//! Many edits, such as of a variable, change a shell but none of its inputs.
//! The new shell then uses the same slot, and nothing is written there: see
//! [claim].
//!
//! Most of a shell's inputs are not in the slot itself but in a directory for all
//! projects, and the slot has a list of them: see [super::shared].
use jdix_nix_build::BuildError;
use jdix_relocate::TRANSFORM_VERSION;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use super::prepared::KeptFor;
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
/// How long terminals may use a slot without a lock and a record: until their next prompt after
/// its record named another one, or after `mise env --flake`. [remove_unused] waits for that
/// even if nothing else has to.
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// A shell and what it needs in a slot.
#[derive(Clone, Copy, Debug)]
pub(super) struct Wanted<'a> {
    /// The shell's derivation.
    pub(super) identity: &'a str,
    /// [inputs_digest] of its inputs.
    pub(super) inputs: &'a str,
    /// The record that will name the slot, if any.
    pub(super) record: Option<&'a Path>,
    /// Whether the slot lists shared inputs. The identity and the digest have to say so
    /// too: see [shared_identity].
    pub(super) shared: bool,
}

/// The identity of the shell `drv` in a slot that lists shared inputs, which is also the
/// derivation in its record. An older mise verifies slots with the derivation alone as
/// their identity, and would fill this one again. But it keeps a slot that a record names,
/// whatever the derivation in there is called.
///
/// The names of the shared inputs change with [TRANSFORM_VERSION]. A slot for the last
/// version is then idle, and leaves with its list and the inputs that only it names.
pub(super) fn shared_identity(drv: &str) -> String {
    format!("{drv} shared {TRANSFORM_VERSION}")
}

/// The [Wanted::inputs] of a slot that lists shared inputs, from their [inputs_digest].
pub(super) fn shared_digest(digest: &str) -> String {
    format!("{digest} shared {TRANSFORM_VERSION}")
}

/// Tells shells with other inputs apart, by the store path and contents of each.
pub(super) fn inputs_digest<'a>(objects: impl Iterator<Item = (&'a str, &'a str)>) -> String {
    let mut sha = Sha256::new();
    for (path, hash) in objects.collect::<BTreeSet<_>>() {
        for text in [path, hash] {
            sha.update(text);
            sha.update([0]);
        }
    }
    hex::encode(sha.finalize())
}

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

/// The derivation of the shell that a slot of `identity` is for: see [shared_identity].
pub(super) fn drv_path(identity: &str) -> &str {
    identity.split_once(' ').map_or(identity, |(drv, _)| drv)
}

fn digest(identity: &str) -> String {
    hex::encode(Sha256::digest(identity))
}

/// Where the inputs of slot `n` are.
pub(super) fn inputs(root: &Path, n: usize) -> PathBuf {
    Slot::new(&root.join(SLOTS), n).inputs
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
    super::super::runtime::note_shell(runtime, drv_path(identity), SystemTime::now());
    let slot = Slot::new(&root.join(SLOTS), n);
    if is_filled(root, n, identity)
        && let Err(err) = touch(&slot.id)
    {
        debug!("could not note that flake shell inputs {n:02} were replaced: {err}");
    }
}

/// Note that slot `n` was used for `identity` at `used`, if nothing newer is known. Its record,
/// which said so, is about to go.
pub(super) fn note_use(runtime: &Path, n: usize, identity: &str, used: SystemTime) {
    let Some(root) = runtime.parent() else {
        return;
    };
    // If the clock was set back since, a time in the future would keep it until then.
    let used = used.min(SystemTime::now());
    super::super::runtime::note_shell(runtime, drv_path(identity), used);
    let id = Slot::new(&root.join(SLOTS), n).id;
    let note = || -> io::Result<()> {
        if is_filled(root, n, identity) && id.metadata()?.modified()? < used {
            File::options().write(true).open(&id)?.set_modified(used)?;
        }
        Ok(())
    };
    if let Err(err) = note() {
        debug!("could not note the use of flake shell inputs {n:02}: {err}");
    }
}

fn touch(path: &Path) -> io::Result<()> {
    let file = File::options().write(true).open(path)?;
    file.set_modified(SystemTime::now())
}

/// [touch], but at most once an hour, as open terminals watch the file. Returns whether it did.
fn touch_hourly(path: &Path) -> io::Result<bool> {
    let age = path.metadata()?.modified()?.elapsed();
    let is_due = age.is_ok_and(|age| age > DAY / 24);
    if is_due {
        touch(path)?;
    }
    Ok(is_due)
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

/// [hold] for a command whose record of the shell can go at any time, and says only by the day when
/// it was used. So the slot says it too, as terminals can use these inputs without a lock later.
///
/// The note comes under the shared lock. A cleanup looks at it once it has the lock exclusively:
/// either it sees the note, or this finds the slot empty or being emptied. If the note can't be
/// written, such as in a folder that is read-only, only the record says it.
pub(super) fn reuse(root: &Path, n: usize, identity: &str) -> Option<Hold> {
    let hold = hold(root, n, identity)?;
    let id = Slot::new(&root.join(SLOTS), n).id;
    match touch_hourly(&id) {
        Ok(false) => {}
        Ok(true) => {
            let runtime = root.join("runtime");
            super::super::runtime::note_shell(&runtime, drv_path(identity), SystemTime::now());
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return None,
        Err(err) => debug!("could not note the use of flake shell inputs {n:02}: {err}"),
    }
    Some(hold)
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

/// Whether the shell `wanted` can use slot `n`, which has the same inputs for
/// another shell. The slot has one identity, so a record can't name it while
/// the record of another shell does.
fn is_shareable(dir: &Path, n: usize, wanted: &Wanted) -> bool {
    let slot = Slot::new(dir, n);
    let Some(id) = slot.id() else {
        return false;
    };
    slot.inputs_of(&id).as_deref() == Some(wanted.inputs)
        && wanted.record.is_none_or(|record| {
            let runtime = dir.parent().unwrap_or(dir);
            let can_be = !slot.is_proven(super::prepared::records(runtime, false).proof());
            !super::prepared::is_named_by_another(record, n, |drv| digest(drv) == id, can_be)
        })
}

/// Make the slot of `hold` that of the shell `wanted`, which [acquire] found
/// it to have the inputs of. Call it with the records locked, right before the
/// record that names it is saved. False if another shell's record names it by now.
///
/// Nothing in the slot changes, so whoever uses it for the last shell can go on.
pub(super) fn claim(hold: &Hold, wanted: &Wanted) -> io::Result<bool> {
    let (dir, id) = (hold.inputs.parent().unwrap(), digest(wanted.identity));
    let slot = Slot::new(dir, hold.slot());
    if slot.id().as_deref() == Some(id.as_str()) {
        return Ok(true);
    }
    if !is_shareable(dir, hold.slot(), wanted) {
        return Ok(false);
    }
    let proof = slot.proof();
    // In this order, an interruption leaves a slot whose inputs nobody shares.
    slot.write_inputs(&id, wanted.inputs)?;
    write_id(&slot.id, &id)?;
    if let Some(proof) = proof {
        slot.write_proof(&id, &proof)?;
    }
    Ok(true)
}

/// Use a slot with these inputs, or fill a free one. `fill` provides them and
/// returns what the command needs. A populated slot that fails verification is
/// filled again. Where no slot can be verified, such as in a terminal whose
/// files macOS labels, each call fills another one.
///
/// The slot can be one that another shell with the same inputs filled, which
/// [claim] then makes this shell's. It is verified the same way.
pub(super) fn acquire<T>(
    root: &Path,
    wanted: Wanted,
    mut fill: impl FnMut(&Path, Fill) -> Result<T, BuildError>,
) -> jdx_err::Result<(Hold, T)> {
    let dir = root.join(SLOTS);
    super::super::runtime::private_dir(&root.join("runtime"))?;
    super::super::runtime::private_dir(&dir)?;
    let id = digest(wanted.identity);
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
                    // An older mise doesn't note them.
                    slot.note_inputs(&id, wanted.inputs);
                    if let Err(err) = touch_hourly(&slot.id) {
                        debug!("could not note the use of flake shell inputs {n:02}: {err}");
                    }
                    clean(root, &dir, n, false);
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
                // Not `stale` if they are shared: the slot's own ones can still be fine
                // for an open terminal.
                Err(BuildError::Io(err)) if wanted.shared => {
                    debug!("not using flake shell inputs {n:02} again: {err}");
                }
                Err(BuildError::Io(err)) => {
                    debug!("filling flake shell inputs again: {err}");
                    stale = Some(n);
                }
                Err(err) => return Err(err.into()),
            }
        }
        for &n in &existing {
            let slot = Slot::new(&dir, n);
            if !is_shareable(&dir, n, &wanted) {
                continue;
            }
            let lock = open_lock(&slot.lock)?;
            // Emptied or filled for another shell in the meantime.
            if lock.try_lock_shared().is_err()
                || !is_shareable(&dir, n, &wanted)
                || !slot.is_populated()
                || has_old_fhs_start(&slot.inputs)
            {
                continue;
            }
            match fill(&slot.inputs, Fill::Reusable) {
                Ok(value) => {
                    // It counts as filled now, also if no record will name it.
                    if let Err(err) = touch(&slot.id) {
                        debug!("could not note the use of flake shell inputs {n:02}: {err}");
                    }
                    clean(root, &dir, n, false);
                    return Ok((slot.hold(lock), value));
                }
                // Not `stale`: it is the other shell's, which can be open.
                Err(BuildError::Io(err)) => {
                    debug!("not sharing flake shell inputs {n:02}: {err}");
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
            if kept(&dir).get(&n) > recorded.get(&n) {
                continue;
            }
            // Remove the identity first and write it last, so an
            // interrupted fill is never taken for these inputs.
            remove_if_present(&slot.id)?;
            remove_if_present(&slot.same)?;
            remove_if_present(&slot.proof)?;
            // While the slot is empty, as from here on no older record can name it.
            let runtime = root.join("runtime");
            let proof = super::prepared::records(&runtime, false);
            let proof = proof.proof();
            reset(&slot.inputs)?;
            let value = match fill(&slot.inputs, Fill::Reusable) {
                Err(err) if unsupported(&err) => {
                    debug!("later commands cannot verify these flake shell inputs: {err}");
                    reset(&slot.inputs)?;
                    fill(&slot.inputs, Fill::Unverified)?
                }
                // Its list would keep them for nobody.
                Err(err) if wanted.shared => {
                    reset(&slot.inputs)?;
                    return Err(err.into());
                }
                result => {
                    let value = result?;
                    slot.note_inputs(&id, wanted.inputs);
                    value
                }
            };
            if let Some(proof) = proof {
                slot.write_proof(&id, proof)?;
            }
            write_id(&slot.id, &id)?;
            // Not atomic: another process may fill the slot in between.
            // Its identity then differs, and this run starts over.
            lock.lock_shared()?;
            if slot.id().as_deref() == Some(id.as_str()) {
                clean(root, &dir, n, true);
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
    /// The identity and the [inputs_digest] of the shell that the slot is for.
    /// An older mise doesn't know this file and leaves it, so it only counts
    /// with the same identity as in `id`.
    same: PathBuf,
    /// The identity, and the records that couldn't be read when the slot was filled. As long as
    /// they are unchanged, they are not for this slot. See [super::prepared::Records::proof].
    proof: PathBuf,
}

impl Slot {
    fn new(dir: &Path, n: usize) -> Self {
        let name = format!("{n:02}");
        Self {
            inputs: dir.join(&name),
            lock: dir.join(format!("{name}.lock")),
            id: dir.join(format!("{name}.id")),
            same: dir.join(format!("{name}.inputs")),
            proof: dir.join(format!("{name}.others")),
        }
    }

    /// The [inputs_digest] of the shell `id`, if the slot is for it.
    fn inputs_of(&self, id: &str) -> Option<String> {
        let text = fs::read_to_string(&self.same).ok()?;
        let (of, inputs) = text.split_once('\n')?;
        (of == id).then(|| inputs.to_string())
    }

    fn write_inputs(&self, id: &str, inputs: &str) -> io::Result<()> {
        write_id(&self.same, &format!("{id}\n{inputs}"))
    }

    /// Let other shells with the same inputs use the slot. It works without.
    fn note_inputs(&self, id: &str, inputs: &str) {
        if self.inputs_of(id).as_deref() != Some(inputs)
            && let Err(err) = self.write_inputs(id, inputs)
        {
            debug!(
                "other flake shells won't share {}: {err}",
                self.inputs.display()
            );
        }
    }

    fn proof(&self) -> Option<BTreeSet<String>> {
        let text = fs::read_to_string(&self.proof).ok()?;
        let (of, records) = text.split_once('\n')?;
        (Some(of) == self.id().as_deref()).then(|| records.lines().map(str::to_owned).collect())
    }

    fn write_proof(&self, id: &str, records: &BTreeSet<String>) -> io::Result<()> {
        let records = Vec::from_iter(records.iter().map(String::as_str)).join("\n");
        write_id(&self.proof, &format!("{id}\n{records}"))
    }

    /// Whether none of the `unreadable` records is for this slot.
    fn is_proven(&self, unreadable: Option<&BTreeSet<String>>) -> bool {
        let proof = unreadable.zip(self.proof());
        proof.is_some_and(|(unreadable, proof)| unreadable.is_subset(&proof))
    }

    fn is_populated(&self) -> bool {
        let entries = self.inputs.read_dir();
        entries.is_ok_and(|mut entries| entries.next().is_some())
    }

    fn id(&self) -> Option<String> {
        fs::read_to_string(&self.id).ok()
    }

    /// Remove what is in it. The lock file stays, so a process that opened it keeps a valid
    /// lock, which the caller holds exclusively.
    fn empty(&self) -> io::Result<()> {
        for file in [&self.id, &self.same, &self.proof] {
            remove_if_present(file)?;
        }
        // jdix makes it beside the inputs, a few megabytes for a large shell.
        if let (Some(dir), Some(name)) = (self.inputs.parent(), self.inputs.file_name()) {
            let name = name.to_string_lossy();
            jdix_relocate::forget_fingerprint(&dir.join(format!(".mise-pkg-fingerprint-{name}")));
        }
        reset(&self.inputs)?;
        fs::remove_dir(&self.inputs)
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
/// is in use. The ones that records of prepared shells keep come last, those of a
/// project after those of `--flake`, and not at all if this shell has `old` inputs, which work but for one program.
fn candidates(
    dir: &Path,
    existing: &[usize],
    recorded: &BTreeMap<usize, KeptFor>,
    stale: Option<usize>,
    old: bool,
) -> Vec<usize> {
    let mut kept: Vec<(Option<SystemTime>, usize)> = existing
        .iter()
        .filter(|n| Some(**n) != stale && !recorded.contains_key(n))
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
        let mut recorded: Vec<_> = recorded.iter().map(|(n, kept_for)| (kept_for, n)).collect();
        recorded.sort();
        order.extend(
            recorded
                .iter()
                .map(|(_, n)| *n)
                .filter(|n| Some(**n) != stale),
        );
    }
    order
}

/// The filled slots that records of prepared shells name, or may name: if one can't be read,
/// that is each slot that was filled before the record was in that state.
fn kept(dir: &Path) -> BTreeMap<usize, KeptFor> {
    let Some(runtime) = dir.parent() else {
        return BTreeMap::new();
    };
    let mut records = super::prepared::records(runtime, true);
    let mut kept = filled(dir, std::mem::take(&mut records.kept));
    if records.is_incomplete() {
        let may_be_named = |n: &usize| {
            let slot = Slot::new(dir, *n);
            slot.id().is_some() && !slot.is_proven(records.proof())
        };
        let all = slots(dir).unwrap_or_default().into_iter();
        // A project's, as far as anybody knows.
        kept.extend(all.filter(may_be_named).map(|n| (n, KeptFor::Project)));
    }
    kept
}

/// The slots `n` with these derivations that still have their inputs.
fn filled(dir: &Path, named: BTreeMap<(usize, String), KeptFor>) -> BTreeMap<usize, KeptFor> {
    named
        .into_iter()
        .filter(|((n, drv), _)| Slot::new(dir, *n).id().as_deref() == Some(digest(drv).as_str()))
        .map(|((n, _), kept_for)| (n, kept_for))
        .collect()
}

/// What [remove_unused] removes, or would.
#[derive(Debug, Default, PartialEq)]
pub(in super::super) struct Unused {
    /// The directories of the slots, with whether the flake of each was deleted.
    pub(in super::super) slots: Vec<(PathBuf, bool)>,
    /// The shared inputs that only those list.
    pub(in super::super) shared: Vec<PathBuf>,
    /// How many slots stay as open terminals can still use them.
    pub(in super::super) recent: usize,
}

/// Empty the slots that no record names and that nothing used for `grace`, each under its
/// exclusive lock, and remove the shared inputs that no other slot lists. With `dry_run`, only
/// say which. After `until` it stops, but not before one slot is empty, and the next call goes
/// on. An error if a record can't be read.
pub(in super::super) fn remove_unused(
    root: &Path,
    now: SystemTime,
    grace: Duration,
    dry_run: bool,
    until: Option<Instant>,
) -> io::Result<Unused> {
    let mut unused = Unused::default();
    let dir = root.join(SLOTS);
    let existing = match slots(&dir) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(unused),
        existing => existing?,
    };
    // When it was used last, unless it is empty.
    let used = |slot: &Slot| -> io::Result<Option<SystemTime>> {
        for path in [&slot.id, &slot.inputs] {
            match path.symlink_metadata() {
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                meta => return meta?.modified().map(Some),
            }
        }
        Ok(None)
    };
    // Without a time to wait for, one in the future is no reason to wait either.
    let is_older = |used: SystemTime, age: Duration| {
        age.is_zero() || now.duration_since(used).is_ok_and(|past| past >= age)
    };
    let mut idle = Vec::new();
    for n in existing {
        let slot = Slot::new(&dir, n);
        if used(&slot)?.is_some_and(|used| is_older(used, grace)) {
            idle.push(n);
        }
    }
    // An interrupted cleanup can have left shared inputs, also of the last slot that was filled.
    let has_left = || -> io::Result<bool> {
        Ok(!dry_run && super::shared::has_removed(root) || super::shared::has_unlisted(root)?)
    };
    if idle.is_empty() && !has_left()? {
        return Ok(unused);
    }
    let records = super::prepared::records(&root.join("runtime"), !dry_run).complete()?;
    let recorded = filled(&dir, records.kept);
    let is_gone = |n, slot: &Slot| {
        let mut gone = records.gone.iter().filter(|(of, _)| *of == n);
        gone.any(|(_, drv)| slot.id().as_deref() == Some(digest(drv).as_str()))
    };
    let mut emptied = BTreeSet::new();
    for n in idle {
        if recorded.contains_key(&n) {
            continue;
        }
        if !unused.slots.is_empty() && until.is_some_and(|until| Instant::now() >= until) {
            break;
        }
        let slot = Slot::new(&dir, n);
        let lock = open_lock(&slot.lock)?;
        if lock.try_lock().is_err() {
            continue;
        }
        // Another command can have used or recorded it since. First the records, then the time:
        // whoever drops a record notes its last use in the slot before, and needs no lock for it.
        let now = super::prepared::records(&root.join("runtime"), false).complete()?;
        if filled(&dir, now.kept).contains_key(&n) {
            continue;
        }
        let mut used = used(&slot)?;
        if dry_run {
            // Without a dry run, the slot has these times by now.
            let noted = now.last_used.into_iter();
            let noted = noted.filter(|((of, drv), _)| *of == n && is_filled(root, n, drv));
            used = used.map(|used| noted.map(|(_, time)| time).fold(used, SystemTime::max));
        }
        let Some(used) = used.filter(|used| is_older(*used, grace)) else {
            continue;
        };
        let is_gone = is_gone(n, &slot);
        if !is_gone && !is_older(used, DAY) {
            unused.recent += 1;
            continue;
        }
        if dry_run {
            emptied.insert(n);
        } else {
            slot.empty()?;
        }
        unused.slots.push((slot.inputs, is_gone));
    }
    if dry_run {
        unused.shared = super::shared::unused(root, &emptied)?;
    } else {
        unused.shared = super::shared::collect(root, until)?;
    }
    Ok(unused)
}

/// Empty idle filled slots other than `ours` beyond [KEEP], least recently
/// used first, each under its exclusive lock. A slot in use is skipped. An
/// emptied slot is the first one filled again.
///
/// Returns whether it emptied one.
fn trim(dir: &Path, ours: usize) -> bool {
    let Ok(existing) = slots(dir) else {
        return false;
    };
    let recorded = kept(dir);
    let mut filled: Vec<(SystemTime, usize)> = existing
        .iter()
        .filter(|&&n| n != ours && !recorded.contains_key(&n))
        .filter_map(|&n| {
            let modified = Slot::new(dir, n).id.metadata().and_then(|m| m.modified());
            modified.ok().map(|time| (time, n))
        })
        .collect();
    // Our own slot is one of the kept ones.
    let Some(mut excess) = (filled.len() + 1).checked_sub(KEEP).filter(|&n| n > 0) else {
        return false;
    };
    let mut any = false;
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
        if lock.try_lock().is_err() || kept(dir).contains_key(&n) {
            continue;
        }
        match slot.empty() {
            Ok(()) => {
                any = true;
                excess -= 1;
            }
            Err(err) => debug!("could not empty flake shell inputs {n:02}: {err}"),
        }
    }
    any
}

/// [trim], and remove the shared inputs that were only in slots that this or `emptied`
/// emptied.
fn clean(root: &Path, dir: &Path, ours: usize, emptied: bool) {
    if (trim(dir, ours) || emptied)
        && let Err(err) = super::shared::collect(root, None)
    {
        debug!("could not remove unused flake shell inputs: {err}");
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

    fn wanted(name: &str) -> Wanted<'_> {
        Wanted {
            identity: name,
            inputs: name,
            record: None,
            shared: false,
        }
    }

    /// The shell `name` with the inputs of `a`, for the record `record`.
    fn edited<'a>(name: &'a str, record: &'a Path) -> Wanted<'a> {
        Wanted {
            identity: name,
            inputs: "a",
            record: Some(record),
            shared: false,
        }
    }

    fn sharing(name: &str) -> Wanted<'_> {
        Wanted {
            shared: true,
            ..wanted(name)
        }
    }

    fn id_of(slot: usize, root: &Path) -> Option<String> {
        Slot::new(&root.join(SLOTS), slot).id()
    }

    /// Write a record at `path` that names `slot` for the shell `name`.
    fn save(path: &Path, slot: usize, name: &str) {
        let flake = path.with_extension("d");
        fs::create_dir_all(&flake).unwrap();
        fs::write(flake.join("flake.nix"), "{ }").unwrap();
        let record = serde_json::json!({
            "format": 1, "mise": "0", "drv": name, "attribute": "default", "dir": flake,
            "root": flake, "slot": slot, "variables": {}, "reads": [], "index": null, "more": false,
            "device": path.parent().unwrap().metadata().unwrap().dev(),
        });
        fs::write(path, record.to_string()).unwrap();
    }

    fn records(root: &Path) -> PathBuf {
        let dir = root.join("runtime/shells");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .unwrap();
        dir
    }

    #[test]
    fn an_edit_that_keeps_the_inputs_writes_no_new_ones() -> jdx_err::Result<()> {
        let root = root();
        let root = root.path();
        let record = records(root).join("ours.json");
        let (open, inputs) = acquire(root, edited("a", &record), shell("a"))?;
        let n = open.slot();
        save(&record, n, "a");
        let before = inputs.join("closure").metadata()?;
        for name in ["b", "c"] {
            // As in a terminal and a command that are still open.
            let (hold, again) = acquire(root, edited(name, &record), |inputs, how| {
                assert!(inputs.join("closure").exists() && how == Fill::Reusable);
                shell("a")(inputs, how)
            })?;
            assert_eq!(again, inputs);
            // The last shell is there until the new one is recorded.
            assert!(is_filled(root, n, if name == "b" { "a" } else { "b" }));
            assert!(claim(&hold, &edited(name, &record))?);
            save(&record, n, name);
            assert!(is_filled(root, n, name) && kept(&root.join(SLOTS)).contains_key(&n));
        }
        let after = inputs.join("closure").metadata()?;
        assert_eq!(
            (before.ino(), before.ctime_nsec()),
            (after.ino(), after.ctime_nsec())
        );
        assert_eq!(slots(&root.join(SLOTS))?.len(), 1);
        // Back to the first one, and to one that nobody records.
        assert_eq!(acquire(root, edited("a", &record), shell("a"))?.1, inputs);
        assert_eq!(
            acquire(
                root,
                Wanted {
                    record: None,
                    ..edited("d", &record)
                },
                shell("a")
            )?
            .1,
            inputs
        );
        // Cleanup spares it for the record, and for the command that is still open.
        drop(open);
        for name in ["e", "f", "g", "h", "i", "j"] {
            acquire(root, wanted(name), shell(name))?;
        }
        assert!(is_filled(root, n, "c") && inputs.join("closure").exists());
        Ok(())
    }

    #[test]
    fn a_command_that_uses_the_inputs_of_another_shell_keeps_them() -> jdx_err::Result<()> {
        let root = root();
        let root = root.path();
        let (first, inputs) = acquire(root, wanted("a"), shell("a"))?;
        drop(first);
        let record = records(root).join("ours.json");
        let (open, again) = acquire(root, edited("b", &record), shell("a"))?;
        assert_eq!(again, inputs);
        for name in ["e", "f", "g", "h", "i", "j"] {
            acquire(root, wanted(name), shell(name))?;
        }
        assert!(inputs.join("closure").exists());
        assert!(lock_all(root).is_err());
        drop(open);
        Ok(())
    }

    #[test]
    fn a_slot_that_another_record_names_stays_with_its_shell() -> jdx_err::Result<()> {
        let root = root();
        let root = root.path();
        let dir = records(root);
        let (ours, theirs) = (dir.join("ours.json"), dir.join("theirs.json"));
        let (hold, inputs) = acquire(root, edited("a", &theirs), shell("a"))?;
        let n = hold.slot();
        // Their record is only saved after our shell found the inputs.
        let (late, again) = acquire(root, edited("b", &ours), shell("a"))?;
        assert_eq!(again, inputs);
        save(&theirs, n, "a");
        assert!(!claim(&late, &edited("b", &ours))?);
        assert_eq!(id_of(n, root), Some(digest("a")));
        // Then it gets some of its own.
        let (own, other) = acquire(root, edited("b", &ours), shell("a"))?;
        assert_ne!(other, inputs);
        assert!(claim(&own, &edited("b", &ours))?);
        assert!(is_filled(root, n, "a") && is_filled(root, own.slot(), "b"));
        Ok(())
    }

    /// Neither is it filled again: it is another shell's, which can be open.
    #[test]
    fn damaged_inputs_of_another_shell_are_not_used() -> jdx_err::Result<()> {
        let root = root();
        let root = root.path();
        let record = records(root).join("ours.json");
        let (hold, inputs) = acquire(root, edited("a", &record), shell("a"))?;
        save(&record, hold.slot(), "a");
        drop(hold);
        for (name, damage) in [("b", "changed"), ("d", "")] {
            fs::write(inputs.join("closure"), damage)?;
            let (_, other) = acquire(root, edited(name, &record), shell("a"))?;
            assert_ne!(other, inputs);
            assert_eq!(fs::read_to_string(other.join("closure"))?, "a");
            assert_eq!(fs::read_to_string(inputs.join("closure"))?, damage);
        }
        // Emptied by hand: it is not filled for the other shell's sake either.
        fs::remove_file(inputs.join("closure"))?;
        let (_, other) = acquire(root, edited("c", &record), shell("a"))?;
        assert_ne!(other, inputs);
        assert!(!inputs.join("closure").exists());
        Ok(())
    }

    #[test]
    fn an_interrupted_or_older_mise_leaves_no_inputs_to_share_by_mistake() -> jdx_err::Result<()> {
        let root = root();
        let root = root.path();
        let dir = root.join(SLOTS);
        let record = records(root).join("ours.json");
        let (hold, inputs) = acquire(root, wanted("a"), shell("a"))?;
        let slot = Slot::new(&dir, hold.slot());
        drop(hold);
        let shares = || is_shareable(&dir, 0, &edited("b", &record));
        assert!(shares());
        // Power is lost while the slot is filled: the files are there, but no identity.
        let id = slot.id().unwrap();
        fs::remove_file(&slot.id)?;
        fs::write(inputs.join("closure"), "par")?;
        assert!(!shares());
        assert!(!is_filled(root, 0, "a"));
        let (hold, again) = acquire(root, edited("b", &record), shell("a"))?;
        assert_eq!(
            (&again, fs::read_to_string(again.join("closure"))?),
            (&inputs, "a".into())
        );
        drop(hold);
        // Or between the two steps of a claim: the shell before still has it.
        slot.write_inputs(&id, "a")?;
        assert!(!is_shareable(&dir, 0, &edited("c", &record)));
        assert!(is_filled(root, 0, "b"));
        // Its next use notes them again.
        acquire(root, edited("b", &record), shell("a"))?;
        assert!(is_shareable(&dir, 0, &edited("c", &record)));
        // An older mise fills the slot for a shell with other inputs, and leaves the note.
        fs::write(inputs.join("closure"), "z")?;
        write_id(&slot.id, &digest("z"))?;
        assert!(!is_shareable(&dir, 0, &edited("c", &record)));
        // A cut-off note says nothing.
        write_id(&slot.id, &id)?;
        fs::write(&slot.same, &id)?;
        assert!(!shares());
        Ok(())
    }

    #[test]
    fn a_digest_tells_shells_with_other_inputs_apart() {
        let of = |objects: &[(&str, &str)]| inputs_digest(objects.iter().copied());
        let both = of(&[("/nix/store/a", "1"), ("/nix/store/b", "2")]);
        assert_eq!(both, of(&[("/nix/store/b", "2"), ("/nix/store/a", "1")]));
        for other in [
            &[("/nix/store/a", "1")][..],
            &[("/nix/store/a", "1"), ("/nix/store/b", "3")],
            &[("/nix/store/a", "1"), ("/nix/store/c", "2")],
            &[("/nix/store/a", "1/nix/store/b"), ("2", "")],
        ] {
            assert_ne!(both, of(other));
        }
    }

    #[test]
    fn a_shell_reuses_its_slot_and_others_never_replace_one_in_use() -> jdx_err::Result<()> {
        let root = root();
        let (a, first) = acquire(root.path(), wanted("a"), shell("a"))?;
        drop(a);
        let (a, again) = acquire(root.path(), wanted("a"), shell("a"))?;
        assert_eq!(first, again);
        // `a` is in use, so `b` gets another slot.
        let (_b, other) = acquire(root.path(), wanted("b"), shell("b"))?;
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
            let found = acquire(root.path(), wanted("a"), |inputs, how| {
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
        let failed = acquire(root.path(), wanted("b"), |_, _| -> Result<(), _> {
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
            let (_, inputs) = acquire(root.path(), wanted(name), shell(name))?;
            used.push(inputs);
        }
        let (_, e) = acquire(root.path(), wanted("e"), shell("e"))?;
        assert_eq!(e, used[0]);
        assert_eq!(slots(&root.path().join(SLOTS))?.len(), KEEP);
        Ok(())
    }

    #[test]
    fn a_slot_whose_record_was_replaced_counts_as_filled_then() -> jdx_err::Result<()> {
        let root = root();
        let mut used = Vec::new();
        for name in ["a", "b", "c", "d"] {
            let (hold, inputs) = acquire(root.path(), wanted(name), shell(name))?;
            used.push((hold.slot(), inputs));
        }
        let runtime = root.path().join("runtime");
        note_replaced(&runtime, used[0].0, "a");
        // Filled for another shell since.
        note_replaced(&runtime, used[1].0, "a");
        for (name, slot) in [("e", 1), ("f", 2), ("g", 3), ("h", 0)] {
            let (_, inputs) = acquire(root.path(), wanted(name), shell(name))?;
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
            .map(|name| acquire(root.path(), wanted(name), shell(name)))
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
        let (_a, again) = acquire(root.path(), wanted("a"), shell("a"))?;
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
            acquire(root.path(), wanted(name), shell(name))?;
        }
        let existing = slots(&dir)?;
        let recorded = [(0, KeptFor::Project), (1, KeptFor::Project)].into();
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
        // Those of `--flake` give way before the ones of a project.
        let recorded = [(0, KeptFor::Project), (3, KeptFor::Command)].into();
        let order = candidates(&dir, &existing, &recorded, None, false);
        assert_eq!(order[..4], [4, 1, 2, 5]);
        assert_eq!(order[MAX - 2..], [3, 0]);
        Ok(())
    }

    #[test]
    fn a_filled_slot_is_held_for_its_own_inputs_only() -> jdx_err::Result<()> {
        let root = root();
        let (first, inputs) = acquire(root.path(), wanted("a"), shell("a"))?;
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
        let (held, inputs) = acquire(root.path(), wanted("a"), shell("a"))?;
        let err = lock_all(root.path()).unwrap_err();
        assert!(
            err.to_string().contains(&inputs.display().to_string()),
            "{err}"
        );
        drop(held);
        let locks = lock_all(root.path())?;
        assert_eq!(locks.len(), 1);
        // Held for the removal: a command meanwhile gets another slot.
        let (_other, other) = acquire(root.path(), wanted("a"), shell("a"))?;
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
            .map(|name| acquire(root.path(), wanted(name), shell(name)))
            .collect::<jdx_err::Result<Vec<_>>>()?;
        let (_f, _) = acquire(root.path(), wanted("f"), shell("f"))?;
        for (_, inputs) in &holds {
            assert!(inputs.join("closure").exists());
        }
        assert_eq!(slots(&dir)?.len(), 6);
        Ok(())
    }

    #[test]
    fn slots_that_no_project_uses_are_removed() -> jdx_err::Result<()> {
        let root = root();
        let records = records(root.path());
        let (mut slots, mut holds) = (Vec::new(), Vec::new());
        for name in ["recorded", "gone", "replaced", "idle", "used"] {
            let (hold, inputs) = acquire(root.path(), wanted(name), shell(name))?;
            slots.push((hold.slot(), inputs));
            holds.push(hold);
        }
        let used = holds.pop();
        drop(holds);
        save(&records.join("recorded.json"), slots[0].0, "recorded");
        save(&records.join("gone.json"), slots[1].0, "gone");
        fs::remove_file(records.join("gone.d/flake.nix"))?;
        note_replaced(&root.path().join("runtime"), slots[2].0, "replaced");
        let left = || slots.iter().map(|slot| slot.1.exists()).collect::<Vec<_>>();
        let now = SystemTime::now();
        let run = |days: u32, grace: Duration, dry_run| {
            remove_unused(root.path(), now + DAY * days, grace, dry_run, None)
        };

        // The time since the last use counts, also for a deleted flake.
        assert_eq!(run(6, DAY * 7, false)?, Unused::default());
        // Its record still says why its slot can go, also after other commands looked at it.
        assert_eq!(
            kept(&root.path().join(SLOTS)),
            [(slots[0].0, KeptFor::Project)].into()
        );
        assert!(records.join("gone.json").exists());
        let unused = run(0, Duration::ZERO, true)?;
        assert_eq!(unused.slots, [(slots[1].1.clone(), true)]);
        // Open terminals can use the one that was replaced and the one without a record.
        assert_eq!(unused.recent, 2);
        assert_eq!(left(), [true; 5]);
        assert!(records.join("gone.json").exists());

        assert_eq!(run(0, Duration::ZERO, false)?, unused);
        assert_eq!(left(), [true, false, true, true, true]);
        super::super::prepared::records(&root.path().join("runtime"), true);
        assert!(!records.join("gone.json").exists());
        // They have moved on after a day.
        assert_eq!(run(1, Duration::ZERO, false)?.slots.len(), 2);
        assert_eq!(left(), [true, false, false, false, true]);
        drop(used);
        assert_eq!(run(8, DAY * 7, false)?.slots.len(), 1);
        assert_eq!(left(), [true, false, false, false, false]);
        Ok(())
    }

    /// `mise install` removes such a record, which notes a use only once a day.
    #[test]
    fn a_shell_that_a_command_uses_again_stays_without_its_record() -> jdx_err::Result<()> {
        // A bit less than a day ago, so that the record doesn't note the use, or more.
        for age in [DAY - DAY / 24, DAY * 3] {
            // Whether the record goes before the command can note the use there.
            for is_removed_first in [false, true] {
                let root = root();
                let record = records(root.path()).join("a.command.json");
                let (hold, inputs) = acquire(root.path(), wanted("a"), shell("a"))?;
                let n = hold.slot();
                drop(hold);
                save(&record, n, "a");
                let id = root.path().join(SLOTS).join(format!("{n:02}.id"));
                let used = SystemTime::now() - age;
                for path in [&record, &id] {
                    File::options().write(true).open(path)?.set_modified(used)?;
                }
                let install = || {
                    let project = record.with_extension("d");
                    super::super::prepared::forget_commands(root.path(), &project);
                    assert!(!record.exists());
                };
                // As in [super::super::layer::last_command_layer].
                let hold = reuse(root.path(), n, "a").unwrap();
                if is_removed_first {
                    install();
                }
                super::super::prepared::note_use(&record);
                if !is_removed_first {
                    install();
                }
                drop(hold);
                // `mise nix store gc --now`, when the record would have been a day old.
                let gc = |now| remove_unused(root.path(), now, Duration::ZERO, false, None);
                let later = SystemTime::now() + DAY / 12;
                assert_eq!(gc(later)?.recent, 1, "{age:?} {is_removed_first}");
                assert!(inputs.exists());
                assert_eq!(gc(later + DAY)?.slots.len(), 1);
                assert!(reuse(root.path(), n, "a").is_none());
            }
        }
        Ok(())
    }

    #[test]
    fn a_command_uses_a_slot_whose_use_it_can_not_note() -> jdx_err::Result<()> {
        let root = root();
        let (hold, _) = acquire(root.path(), wanted("a"), shell("a"))?;
        let n = hold.slot();
        drop(hold);
        let id = root.path().join(SLOTS).join(format!("{n:02}.id"));
        let old = SystemTime::now() - DAY;
        File::options().write(true).open(&id)?.set_modified(old)?;
        fs::set_permissions(&id, fs::Permissions::from_mode(0o400))?;
        assert!(reuse(root.path(), n, "a").is_some());
        // A cleanup has it.
        let lock = open_lock(&root.path().join(SLOTS).join(format!("{n:02}.lock")))?;
        lock.lock()?;
        assert!(reuse(root.path(), n, "a").is_none());
        Ok(())
    }

    /// `mise install` notes the use in the slot, then removes the record, without the slot's lock.
    #[test]
    fn a_use_noted_while_a_cleanup_reads_the_records_counts() -> jdx_err::Result<()> {
        let root = root();
        let runtime = root.path().join("runtime");
        let (hold, inputs) = acquire(root.path(), wanted("a"), shell("a"))?;
        let n = hold.slot();
        drop(hold);
        let dir = root.path().join(SLOTS);
        let id = File::options()
            .write(true)
            .open(dir.join(format!("{n:02}.id")))?;
        id.set_modified(SystemTime::now() - DAY * 3)?;
        // The record of another project is a pipe, so this knows when the cleanup reads it.
        let record = records(root.path()).join("b.json");
        save(&record, n + 1, "b");
        let text = fs::read(&record)?;
        let pipe = |path: &Path| nix::unistd::mkfifo(path, nix::sys::stat::Mode::S_IRWXU);
        let next = record.with_extension("next");
        fs::remove_file(&record)?;
        pipe(&record)?;
        pipe(&next)?;
        let unused = std::thread::scope(|scope| {
            scope.spawn(|| {
                // Before it has the slot's lock.
                let mut first = File::options().write(true).open(&record).unwrap();
                fs::rename(&next, &record).unwrap();
                io::Write::write_all(&mut first, &text).unwrap();
                drop(first);
                // With the lock.
                let mut second = File::options().write(true).open(&record).unwrap();
                let lock = open_lock(&dir.join(format!("{n:02}.lock"))).unwrap();
                assert!(lock.try_lock_shared().is_err());
                note_use(&runtime, n, "a", SystemTime::now());
                io::Write::write_all(&mut second, &text).unwrap();
            });
            remove_unused(root.path(), SystemTime::now(), Duration::ZERO, false, None)
        })?;
        assert_eq!((unused.slots.len(), unused.recent), (0, 1));
        assert!(inputs.exists());
        Ok(())
    }

    #[test]
    fn a_dry_run_counts_the_last_use_that_only_a_record_knows() -> jdx_err::Result<()> {
        let root = root();
        let record = records(root.path()).join("a.json");
        let (hold, inputs) = acquire(root.path(), wanted("a"), shell("a"))?;
        let n = hold.slot();
        drop(hold);
        save(&record, n, "a");
        fs::remove_file(record.with_extension("d").join("flake.nix"))?;
        let id = root.path().join(SLOTS).join(format!("{n:02}.id"));
        let now = SystemTime::now();
        for (path, days) in [(&id, 10), (&record, 1)] {
            let file = File::options().write(true).open(path)?;
            file.set_modified(now - DAY * days)?;
        }
        let noted = id.metadata()?.modified()?;
        let run = |now, dry_run| remove_unused(root.path(), now, DAY * 7, dry_run, None);
        // Before the real one, which notes that use in the slot.
        assert_eq!(run(now, true)?, Unused::default());
        assert_eq!(run(now + DAY * 6, true)?.slots, [(inputs.clone(), true)]);
        assert_eq!(id.metadata()?.modified()?, noted);
        assert_eq!(run(now, false)?, Unused::default());
        assert!(id.metadata()?.modified()? > noted && inputs.exists());
        assert_eq!(run(now + DAY * 6, false)?.slots, [(inputs, true)]);
        Ok(())
    }

    #[test]
    fn a_use_in_the_future_counts_as_now() -> jdx_err::Result<()> {
        let root = root();
        let (hold, _) = acquire(root.path(), wanted("a"), shell("a"))?;
        let n = hold.slot();
        drop(hold);
        let runtime = root.path().join("runtime");
        note_use(&runtime, n, "a", SystemTime::now() + DAY * 365);
        let later = SystemTime::now() + DAY;
        let unused = remove_unused(root.path(), later, Duration::ZERO, false, None)?;
        assert_eq!(unused.slots.len(), 1);
        Ok(())
    }

    #[test]
    fn no_slot_that_an_unreadable_record_may_name_goes_and_others_do() -> jdx_err::Result<()> {
        let root = root();
        let dir = root.path().join(SLOTS);
        let fill = |name: &str| -> jdx_err::Result<usize> {
            let (hold, _) = acquire(root.path(), wanted(name), |inputs, _| {
                Ok(fs::write(inputs.join("closure"), "")?)
            })?;
            Ok(hold.slot())
        };
        let record = records(root.path()).join("a.json");
        let before = ["a", "b", "c"].map(|name| fill(name).unwrap());
        fs::write(&record, "damaged")?;
        for n in 0..20 {
            fill(&format!("edit {n}"))?;
        }
        // Those that were filled since aren't for that record, so they make room for each other.
        assert_eq!(kept(&dir), before.map(|n| (n, KeptFor::Project)).into());
        let filled = || {
            slots(&dir).map(|all| {
                all.into_iter()
                    .filter(|n| dir.join(format!("{n:02}.id")).exists())
                    .count()
            })
        };
        assert_eq!(filled()?, before.len() + KEEP);
        let later = SystemTime::now() + DAY * 30;
        for dry_run in [true, false] {
            let err = remove_unused(root.path(), later, Duration::ZERO, dry_run, None);
            let err = err.unwrap_err().to_string();
            assert!(err.contains(record.to_str().unwrap()), "{err}");
        }
        // It can name any of them again after a change.
        fs::write(&record, "damaged in another way")?;
        assert_eq!(kept(&dir).len(), before.len() + KEEP);
        fs::remove_file(record)?;
        assert_eq!(kept(&dir), BTreeMap::new());
        let unused = remove_unused(root.path(), later, Duration::ZERO, false, None)?;
        assert_eq!(unused.slots.len(), before.len() + KEEP);
        Ok(())
    }

    #[test]
    fn an_edit_shares_the_inputs_of_a_slot_that_no_unreadable_record_names() -> jdx_err::Result<()>
    {
        let root = root();
        let record = records(root.path()).join("ours.json");
        let share = |of: &str, to: &str| -> jdx_err::Result<bool> {
            let (hold, _) = acquire(root.path(), edited(of, &record), shell("same"))?;
            let slot = hold.slot();
            let (hold, _) = acquire(root.path(), edited(to, &record), shell("same"))?;
            Ok(claim(&hold, &edited(to, &record))? && hold.slot() == slot)
        };
        acquire(root.path(), edited("a", &record), shell("same"))?;
        fs::write(record.with_file_name("damaged.json"), "damaged")?;
        // The slot of `a` can be that of the damaged one, but not those from here on.
        assert!(!share("a", "b")?);
        assert!(share("b", "c")? && share("c", "d")?);
        Ok(())
    }

    #[test]
    fn shared_inputs_that_an_interrupted_cleanup_left_go_without_an_idle_slot()
    -> jdx_err::Result<()> {
        let root = root();
        let dir = root.path().join(SLOTS);
        let place = |name: &str| root.path().join("runtime/i").join(name);
        // A shell whose only shared input is `name`.
        let fill = |name: &'static str| -> jdx_err::Result<Slot> {
            let (hold, inputs) = acquire(root.path(), wanted(name), shell(name))?;
            fs::write(inputs.join("shared"), format!("{name}\n"))?;
            for name in [".jdix", name] {
                fs::create_dir_all(place(name))?;
            }
            Ok(Slot::new(&dir, hold.slot()))
        };
        let now = SystemTime::now();
        let run = |dry_run| remove_unused(root.path(), now, DAY * 7, dry_run, None);
        let shared = |name| Unused {
            shared: vec![place(name)],
            ..Default::default()
        };

        // It stopped before it removed what only this slot had.
        fill("a")?.empty()?;
        assert_eq!(run(true)?, shared("a"));
        assert!(place("a").exists());
        assert_eq!(run(false)?, shared("a"));
        assert!(!place("a").exists());
        for dry_run in [true, false] {
            assert_eq!(run(dry_run)?, Unused::default());
        }

        // The same with a shell that is in use, whose list can't be read at first.
        let (last, used) = (fill("a")?, fill("b")?);
        last.empty()?;
        let list = used.inputs.join("shared");
        fs::rename(&list, list.with_extension("moved"))?;
        fs::create_dir(&list)?;
        for dry_run in [true, false] {
            assert!(run(dry_run).is_err());
        }
        assert!(place("a").exists() && place("b").exists());
        fs::remove_dir(&list)?;
        fs::rename(list.with_extension("moved"), &list)?;
        for dry_run in [true, false] {
            assert_eq!(run(dry_run)?, shared("a"));
        }
        assert!(!place("a").exists() && place("b").exists());
        Ok(())
    }

    #[test]
    fn a_cleanup_without_time_left_empties_one_slot() -> jdx_err::Result<()> {
        let root = root();
        for name in ["a", "b", "c"] {
            acquire(root.path(), wanted(name), shell(name))?;
        }
        let now = SystemTime::now() + DAY * 30;
        let run = |until| remove_unused(root.path(), now, DAY * 7, false, until);
        assert_eq!(run(Some(Instant::now()))?.slots.len(), 1);
        assert_eq!(run(None)?.slots.len(), 2);
        Ok(())
    }

    #[test]
    fn a_command_notes_the_use_of_a_slot_within_the_day_that_it_stays() -> jdx_err::Result<()> {
        let root = root();
        let (hold, _) = acquire(root.path(), wanted("a"), shell("a"))?;
        let id = Slot::new(&root.path().join(SLOTS), hold.slot()).id;
        let hours = |n: u64| Duration::from_secs(n * 60 * 60);
        let file = File::options().write(true).open(&id)?;
        file.set_modified(SystemTime::now() - hours(20))?;
        acquire(root.path(), wanted("a"), shell("a"))?;
        assert!(id.metadata()?.modified()?.elapsed().unwrap() < hours(1));
        Ok(())
    }

    #[test]
    fn inputs_that_fail_verification_are_filled_again() -> jdx_err::Result<()> {
        let root = root();
        let (hold, inputs) = acquire(root.path(), wanted("a"), shell("a"))?;
        drop(hold);
        fs::write(inputs.join("closure"), "changed")?;
        let (_, again) = acquire(root.path(), wanted("a"), shell("a"))?;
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
            acquire(&path, wanted("a"), |inputs: &Path, _| {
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
        let failed = acquire(root.path(), wanted("a"), |inputs: &Path, _| {
            fs::write(inputs.join("partial"), "")?;
            Err::<(), _>(BuildError::Invalid("stopped".into()))
        });
        assert!(failed.is_err());
        let (_, inputs) = acquire(root.path(), wanted("a"), shell("a"))?;
        assert_eq!(inputs, root.path().join(SLOTS).join("00"));
        assert!(!inputs.join("partial").exists());
        Ok(())
    }

    #[test]
    fn a_slot_whose_shared_inputs_changed_is_left_alone() {
        let root = root();
        let mut fill = shell("a");
        let (hold, inputs) = acquire(root.path(), sharing("a"), &mut fill).unwrap();
        let slot = hold.slot();
        // A terminal uses it without a lock.
        drop(hold);
        fs::write(inputs.join("closure"), "changed").unwrap();
        let (hold, again) = acquire(root.path(), sharing("a"), &mut fill).unwrap();
        assert_ne!(hold.slot(), slot);
        assert_ne!(again, inputs);
        assert_eq!(
            fs::read_to_string(inputs.join("closure")).unwrap(),
            "changed"
        );
        assert_eq!(id_of(slot, root.path()), Some(digest("a")));
    }

    #[test]
    fn a_slot_that_could_not_be_filled_lists_no_shared_inputs() {
        let root = root();
        let mut used = None;
        let failed = acquire(root.path(), sharing("a"), |inputs, _| {
            fs::write(inputs.join("shared"), "1-lib\n")?;
            used = Some(inputs.to_owned());
            Err::<(), _>(io::Error::other("the shared lib changed").into())
        });
        assert!(failed.is_err());
        assert!(!used.unwrap().join("shared").exists());
        let (hold, _) = acquire(root.path(), wanted("a"), shell("a")).unwrap();
        assert_eq!(hold.slot(), 0);
    }

    #[test]
    fn a_record_of_a_shell_with_shared_inputs_keeps_its_slot() {
        let root = root();
        let drv = "/nix/store/a.drv";
        let identity = shared_identity(drv);
        let (hold, _) = acquire(root.path(), sharing(&identity), shell("a")).unwrap();
        save(&records(root.path()).join("a.json"), hold.slot(), &identity);
        assert_eq!(
            kept(&root.path().join(SLOTS)),
            BTreeMap::from([(hold.slot(), KeptFor::Project)])
        );
        // One with the last transform version has other shared inputs.
        let last = format!("{drv} shared {}", TRANSFORM_VERSION - 1);
        assert_ne!(identity, last);
        let last_digest = shared_digest("d").replace(
            &TRANSFORM_VERSION.to_string(),
            &(TRANSFORM_VERSION - 1).to_string(),
        );
        let before = Wanted {
            inputs: &last_digest,
            ..sharing(&last)
        };
        let (before, _) = acquire(root.path(), before, shell("a")).unwrap();
        assert_ne!(before.slot(), hold.slot());
        let now = Wanted {
            inputs: &shared_digest("d"),
            ..sharing(&identity)
        };
        assert!(!is_shareable(&root.path().join(SLOTS), before.slot(), &now));
        // An older mise looks for the derivation alone, and fills another one.
        let (old, _) = acquire(root.path(), wanted(drv), shell("a")).unwrap();
        assert_ne!(old.slot(), hold.slot());
    }
}
