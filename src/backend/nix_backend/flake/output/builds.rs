//! Automatic cleanup of `mise nix build` outputs nothing has used lately.
//!
//! Only a prefix recorded here when it was created is ever a candidate, so
//! outputs built before this record existed, whose links mise never saw, stay.
use super::super::develop;
use super::super::generation::{self, TRANSFORM};
use super::retained::MARKER;
use crate::backend::nix_backend::install::installs_of;
use crate::backend::nix_backend::{BUILT_LINK, gc, roots};
use crate::daemons::prune::{dir_size, human_size};
use jdx_err::{Result, WrapErr, ensure, err};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

mod generations;
mod originals;

const GRACE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
/// Trees deleted per pass, so that a build never pauses for long.
const BATCH: usize = 8;
/// Links followed before giving up, as the kernel does.
const MAX_HOPS: usize = 40;
const STAMP: &str = ".last-gc";
/// When the automatic cleanup last looked for unused flake shells, in the folder above.
const SHELLS_STAMP: &str = ".last-shells-gc";
/// How long the automatic cleanup deletes flake shells and packages, which can be thousands of
/// large trees. It looks at the time after each, and a pass on another day goes on.
const LIMIT: Duration = Duration::from_millis(200);
const REMOVING: &str = ".removing-";

#[derive(Clone, Copy, PartialEq)]
enum Pass {
    /// Does a little, says nothing, and nothing at all while something uses the root.
    Automatic,
    /// Does everything and lists it, with `now` without waiting for [GRACE]. The locks and
    /// markers tell what is in use.
    OnDemand { dry_run: bool, now: bool },
}

impl Pass {
    fn is_dry_run(self) -> bool {
        matches!(self, Pass::OnDemand { dry_run: true, .. })
    }

    /// How long nothing must have used something before it goes.
    fn grace(self) -> Duration {
        match self {
            Self::OnDemand { now: true, .. } => Duration::ZERO,
            _ => GRACE,
        }
    }

    /// Lock `root` for a cleanup. Every build, and every program that `mise nix run` starts,
    /// holds it shared until it is done, so nothing is being written or reused meanwhile.
    /// `None` if that is so now, and a later pass can do it.
    fn lock(self, root: &Path, data: &Path) -> Result<Option<File>> {
        let guard = open_dir(root)?;
        if guard.try_lock().is_err() {
            ensure!(
                self == Pass::Automatic,
                "another mise command uses them. Try again when it is done"
            );
            return Ok(None);
        }
        roots::check_locked_directory(&guard, root)?;
        // The path may by now be another installation's root, whose pins are not
        // in `data`.
        ensure!(roots::owned_by_mise(root, data), "unowned Nix root");
        if self != Pass::Automatic {
            // For its error, which is about cleanup.
            drop(roots::lock_runtime(root)?);
        }
        Ok(Some(guard))
    }

    /// How many trees it deletes at most.
    fn batch(self) -> usize {
        match self {
            Pass::Automatic => BATCH,
            Pass::OnDemand { .. } => usize::MAX,
        }
    }

    /// Say what is removed from `root`, if someone asked for this pass.
    fn log(self, root: &Path, what: impl std::fmt::Display) {
        if let Pass::OnDemand { dry_run, .. } = self {
            let done = if dry_run { "[dryrun]" } else { "removing" };
            info!("{} {done} {what}", root.display());
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Record {
    logical: String,
    /// The prefix directory, as ids are short and get reused. Only older versions of mise
    /// compare `dev`, which Btrfs, ZFS and others change each time they are mounted.
    dev: u64,
    ino: u64,
    /// `--out-link` paths. The output stays while any still points into it.
    links: Vec<OsString>,
    /// The folders of installed tools that some of the links are in, with their disks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    installs: Vec<(OsString, Option<u64>)>,
}

impl Record {
    /// Whether a link still leads to `prefix`, or may do so once its disk is back.
    fn is_linked(&self, prefix: &Path) -> bool {
        self.is_linked_with(prefix, installs_of)
    }

    /// As [Self::is_linked]. `installs_of` finds the folder of installed tools that one is in.
    fn is_linked_with(
        &self,
        prefix: &Path,
        installs_of: impl Fn(&Path) -> Result<PathBuf>,
    ) -> bool {
        let away = |link: &Path| {
            let of = |(dir, _): &&(OsString, _)| link.starts_with(dir);
            let mut installs = self.installs.iter().filter(of).peekable();
            // A tool whose folder was not recorded, or another one was.
            if installs.peek().is_none() && link.ends_with(BUILT_LINK) {
                let dir = link.parent().map(&installs_of);
                return !dir
                    .is_some_and(|dir| dir.is_ok_and(|dir| generation::is_there(&dir, None)));
            }
            installs.any(|(dir, device)| !generation::is_there(Path::new(dir), *device))
        };
        // Twice, as a failed reinstall can move a tool back meanwhile, from a link that was not
        // looked at yet to one that was. It is not moved away again before this ends, as that
        // needs the lock of the records first.
        (0..2).any(|_| {
            let mut links = self.links.iter().map(Path::new);
            links.any(|link| points_into(link, prefix) || away(link))
        })
    }
}

/// What failed for single builds or outputs, which must not keep the others.
#[derive(Default)]
struct Errors(Vec<String>);

impl Errors {
    /// The value of `result`, or `None` after noting its error, which is about `path`.
    fn note<T>(&mut self, path: &Path, result: Result<T>) -> Option<T> {
        result
            .map_err(|err| self.0.push(format!("{}: {err:#}", path.display())))
            .ok()
    }

    /// `value`, if nothing failed.
    fn result<T>(self, value: T) -> Result<T> {
        ensure!(self.0.is_empty(), "{}", self.0.join("\n"));
        Ok(value)
    }
}

/// The record directory, locked against other writers of records.
struct Records {
    dir: PathBuf,
    _lock: File,
}

impl Records {
    fn open(root: &Path) -> Result<Self> {
        let runtime = root.join("runtime");
        super::private_dir(&runtime)?;
        let dir = runtime.join("builds");
        super::private_dir(&dir)?;
        let lock = open_dir(&dir)?;
        lock.lock()?;
        Ok(Self { dir, _lock: lock })
    }

    /// As [Self::open], but creates nothing.
    fn existing(root: &Path) -> Result<Option<Self>> {
        match root.join("runtime/builds").symlink_metadata() {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            _ => Self::open(root).map(Some),
        }
    }

    /// `None` if there is no record. A damaged one is an error.
    fn read(&self, id: &str) -> Result<Option<Record>> {
        let record = self.parse(id)?.transpose();
        record.wrap_err_with(|| {
            let root = self.dir.ancestors().nth(2).unwrap_or(&self.dir);
            format!(
                "the record of an output is damaged, so the output stays. Once nothing uses {}, \
                 delete it and this file",
                root.join(id).display()
            )
        })
    }

    fn parse(&self, id: &str) -> Result<Option<serde_json::Result<Record>>> {
        match fs::read(self.dir.join(id)) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes))),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    // Replacing the file also marks the output as used now.
    fn write(&self, id: &str, record: &Record) -> Result<()> {
        let temp = tempfile::NamedTempFile::new_in(&self.dir)?;
        serde_json::to_writer(&temp, record)?;
        temp.as_file().sync_all()?;
        temp.persist(self.dir.join(id))?;
        gc::sync_dir(&self.dir)
    }
}

fn open_dir(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
        .open(path)
}

fn prefix_id(prefix: &Path) -> Option<&str> {
    prefix
        .file_name()?
        .to_str()
        .filter(|id| id.len() == roots::ID_LEN && id.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// Start tracking a newly built prefix.
pub(super) fn enroll(prefix: &Path, logical: &str) -> Result<()> {
    let (Some(root), Some(id)) = (prefix.parent(), prefix_id(prefix)) else {
        return Ok(());
    };
    let meta = prefix.symlink_metadata()?;
    Records::open(root)?.write(
        id,
        &Record {
            logical: logical.to_owned(),
            dev: meta.dev(),
            ino: meta.ino(),
            links: Vec::new(),
            installs: Vec::new(),
        },
    )
}

/// Note that a build reused `prefix`, and that `link` is about to point into
/// it. A prefix without a record is left without one.
pub(in super::super) fn keep(prefix: &Path, link: Option<&Path>) -> Result<()> {
    keep_in(prefix, link, None)
}

/// [keep] for an installed tool. If the folder `installs` with all of them is missing, that
/// doesn't mean that this one was uninstalled.
pub(in super::super) fn keep_in(
    prefix: &Path,
    link: Option<&Path>,
    installs: Option<&Path>,
) -> Result<()> {
    let (Some(root), Some(id)) = (prefix.parent(), prefix_id(prefix)) else {
        return Ok(());
    };
    let records = Records::open(root)?;
    // Cleanup may have run since the build let go of the root.
    ensure!(
        link.is_none() || prefix.is_dir(),
        "{} was removed; build it again",
        prefix.display()
    );
    // Without one that says something, the output is never removed, so it needs no link.
    let Some(Ok(mut record)) = records.parse(id)? else {
        return Ok(());
    };
    if let Some(link) = link {
        let link = std::path::absolute(link)?;
        // An OsString, unlike a path, is stored even when it is not UTF-8.
        let link = link.into_os_string();
        if !record.links.contains(&link) {
            record.links.push(link);
        }
    }
    if let Some(installs) = installs {
        let device = installs.metadata()?.dev();
        record.installs.retain(|(dir, _)| dir != installs);
        record.installs.push((installs.into(), Some(device)));
    }
    records.write(id, &record)
}

/// Keep cleanup out of `root` until the returned handle is dropped, so that a
/// finished build cannot lose its output, or its id, before it is linked.
pub(in super::super) fn hold(root: &Path) -> io::Result<File> {
    let guard = open_dir(root)?;
    guard.lock_shared()?;
    Ok(guard)
}

/// Where a link at `path` is really made. The caller records and creates it at
/// this one location, as a parent that is itself a link may later, or between
/// those two steps, point elsewhere. A parent that cannot be resolved is an
/// error, as it could appear as a link before this one is created.
pub(in super::super) fn link_location(path: &Path) -> io::Result<PathBuf> {
    let path = std::path::absolute(path)?;
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => Ok(parent.canonicalize()?.join(name)),
        // Nothing can be linked at `/` or a path ending in `..`.
        _ => Ok(path),
    }
}

/// [clean], if mise manages `root`. Never turns a finished build into a failure.
pub(in super::super) fn auto_collect(root: &Path) {
    if roots::automatic::manages(root) {
        clean(None);
    }
}

/// Remove unused outputs, local builds that nobody needs any more, what killed ones left, and
/// what only building a tool needed. Runs after everything that installs, removes or builds,
/// and before a flake's shell or app starts: afterwards mise may be gone, or the command keeps
/// the root in use for days. When nothing is due it only looks at a few files. An error only
/// means that a later pass does it.
///
/// `using` is the hash of the sources that the caller is about to use a build of.
pub(in super::super::super) fn clean(using: Option<&str>) {
    if !roots::automatic::enabled() {
        return;
    }
    let now = SystemTime::now();
    let (data, roots) = match roots::with_builds() {
        Ok(found) => found,
        Err(err) => return debug!("Skipping cleanup of Nix builds: {err:#}"),
    };
    for root in &roots {
        if let Err(err) = remove_ended_markers(root, Pass::Automatic) {
            debug!("Can't remove markers for {}: {err:#}", root.display());
        }
    }
    for message in old_markers(&data, &roots, system_store(), now) {
        warn!("{message}");
    }
    for root in roots {
        if let Some(message) = develop::record_warning(&root, now) {
            warn!("{message}");
        }
        let mut errors = match remove_unfinished(&root, false) {
            Ok((_, errors)) => errors,
            Err(err) => vec![err],
        };
        errors.extend(remove_finished(&root, &data, now, using, Pass::Automatic).1);
        for err in errors {
            debug!(
                "Skipping cleanup of Nix builds at {}: {err:#}",
                root.display()
            );
        }
    }
}

/// Where a command that uses `root` leaves its marker.
fn marked_stores(root: &Path) -> Vec<PathBuf> {
    let mut stores = vec![root.join("runtime/store")];
    stores.extend(system_store().map(Path::to_path_buf));
    stores
}

/// The user's own `/nix/store`, which all roots share.
fn system_store() -> Option<&'static Path> {
    let status = jdix_store::system::status();
    matches!(status, jdix_store::system::Status::Healthy)
        .then_some(Path::new(jdix_store::system::STORE))
}

/// Remove the markers from before a restart of the computer, which stop nothing any more.
fn remove_ended_markers(root: &Path, pass: Pass) -> Result<()> {
    for store in marked_stores(root) {
        for path in super::super::runtime::remove_ended(&store, pass.is_dry_run())? {
            let path = path.display();
            pass.log(root, format!("{path}, which is from before a restart"));
        }
    }
    Ok(())
}

/// What to tell the user if something stops the automatic cleanup that only they can remove.
/// For the store `system`, the data directory says when that was, as `roots` can change.
fn old_markers(
    data: &Path,
    roots: &[PathBuf],
    system: Option<&Path>,
    now: SystemTime,
) -> Vec<String> {
    let of_root = |root: &PathBuf| (root.join("runtime"), root.join("runtime/store"));
    let mut stores: Vec<_> = roots.iter().map(of_root).collect();
    if !roots.is_empty() {
        stores.extend(system.map(|store| (data.into(), store.into())));
    }
    let look = |(dir, store): (PathBuf, PathBuf)| {
        super::super::runtime::old_markers(&dir, &store, now)
            .inspect_err(|err| debug!("Can't look for markers in {}: {err:#}", store.display()))
            .ok()?
    };
    stores.into_iter().filter_map(look).collect()
}

/// All cleanups of `root` but [remove_unfinished]. If one of them fails, the others still run.
/// Returns what went, and the errors.
fn remove_finished(
    root: &Path,
    data: &Path,
    now: SystemTime,
    using: Option<&str>,
    pass: Pass,
) -> (Finished, Vec<jdx_err::Report>) {
    let inputs = remove_inputs(root, data, pass);
    let outputs = collect(root, data, now, pass);
    let builds = generations::collect((root, data), now, using, pass);
    // After the others, as what they removed needs no packages any more.
    let until = (pass == Pass::Automatic).then(|| Instant::now() + LIMIT);
    let shells = remove_shells(root, now, pass, until);
    let packages = originals::collect((root, data), now, pass, until);
    let mut finished = Finished {
        builds: *builds.as_ref().unwrap_or(&0),
        ..Default::default()
    };
    let shells = shells.map(|(count, size)| (finished.shells, finished.size) = (count, size));
    let packages = packages.map(|removed| {
        finished.packages = removed.packages;
        finished.size += removed.size;
    });
    let errors = [inputs.map(drop), outputs.map(drop), builds.map(drop)].into_iter();
    let errors = errors.chain([shells, packages]);
    (finished, errors.filter_map(Result::err).collect())
}

/// How many went, or would go.
#[derive(Default)]
struct Finished {
    builds: usize,
    shells: usize,
    packages: usize,
    /// Of the shells and packages. The automatic cleanup doesn't look.
    size: u64,
}

/// Remove flake shells that no project uses any more. Each has a lock of its own, so this
/// works while others are in use. Returns how many, and their size.
fn remove_shells(
    root: &Path,
    now: SystemTime,
    pass: Pass,
    until: Option<Instant>,
) -> Result<(usize, u64)> {
    let mut size = 0;
    if pass == Pass::Automatic {
        let stamp = root.join("runtime").join(SHELLS_STAMP);
        if is_missing(&root.join("runtime/l")) || !is_stamp_due(&stamp, now)? {
            return Ok((0, 0));
        }
        File::create(stamp)?.set_modified(now)?;
    } else {
        // Before anything goes.
        let unused = develop::remove_unused_shells(root, now, pass.grace(), true, None)?;
        for (slot, is_gone) in &unused.slots {
            let why = match (is_gone, pass.grace()) {
                (true, _) => "as its flake is gone",
                (_, Duration::ZERO) => {
                    "as no project has prepared it, and nothing used it for a day"
                }
                _ => "as nothing used it for 7 days",
            };
            pass.log(
                root,
                format!("the flake shell in {}, {why}", slot.display()),
            );
        }
        if unused.slots.is_empty() && !unused.shared.is_empty() {
            let count = unused.shared.len();
            pass.log(
                root,
                format!("{count} shared packages that no flake shell uses any more"),
            );
        }
        if unused.recent > 0 {
            info!(
                "{} {} flake shells without a project stay until a day after their last use, as open terminals may use them",
                root.display(),
                unused.recent
            );
        }
        let slots = unused.slots.iter().map(|(slot, _)| slot);
        size = slots.chain(&unused.shared).map(|path| dir_size(path)).sum();
        if pass.is_dry_run() {
            return Ok((unused.slots.len(), size));
        }
    }
    let unused = develop::remove_unused_shells(root, now, pass.grace(), false, until)?;
    Ok((unused.slots.len(), size))
}

/// What `mise nix store gc --now` does with the builds in `root`.
#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
pub(in super::super) fn remove_finished_now(root: &Path, data: &Path) -> Result<usize> {
    let pass = Pass::OnDemand {
        dry_run: false,
        now: true,
    };
    let (finished, errors) = remove_finished(root, data, SystemTime::now(), None, pass);
    all_done(errors).map(|()| finished.builds)
}

/// `Ok` without errors, otherwise one with all of them, as warnings are not shown with --quiet.
/// Those that say the same, as if a program uses the root, count once.
fn all_done(mut errors: Vec<jdx_err::Report>) -> Result<()> {
    if errors.len() < 2 {
        return errors.pop().map_or(Ok(()), Err);
    }
    let unique: BTreeSet<_> = errors.iter().map(|err| format!("{err:#}")).collect();
    Err(err!("{}", Vec::from_iter(unique).join("\n")))
}

/// Do on demand all that [clean] would do over time, or with `dry_run` only list it. Returns
/// whether there is a root with builds. An error comes after everything else was done. With
/// `now`, what was used lately goes too.
pub(in super::super::super) fn collect_local_builds(dry_run: bool, now: bool) -> Result<bool> {
    let (data, roots) = roots::with_builds()?;
    let mut errors = Vec::new();
    let failed = |root: &Path, err: jdx_err::Report| {
        err.wrap_err(format!(
            "cannot clean up local Nix builds at {}",
            root.display()
        ))
    };
    let done = if dry_run { "[dryrun]" } else { "removed" };
    // First, as this works while other builds run, which stop the rest.
    for root in &roots {
        if let Err(err) = remove_ended_markers(root, Pass::OnDemand { dry_run, now }) {
            errors.push(failed(root, err));
        }
        match remove_unfinished(root, dry_run) {
            Ok((count, errs)) => {
                if count > 0 {
                    info!("{} {done} unfinished builds: {count}", root.display());
                }
                errors.extend(errs.into_iter().map(|err| failed(root, err)));
            }
            Err(err) => errors.push(failed(root, err)),
        }
    }
    let mut found = false;
    for root in &roots {
        let has = |name| root.join("runtime").join(name).is_dir();
        if !["local", "builds", "l", "store"].into_iter().any(has) {
            continue;
        }
        found = true;
        let pass = Pass::OnDemand { dry_run, now };
        let (went, errs) = remove_finished(root, &data, SystemTime::now(), None, pass);
        if errs.is_empty() || went.builds > 0 {
            info!("{} {done} {} old local builds", root.display(), went.builds);
        }
        if went.shells + went.packages > 0 || went.size > 0 {
            info!(
                "{} {done} {} flake shells and {} packages that only flakes used, up to {}",
                root.display(),
                went.shells,
                went.packages,
                human_size(went.size)
            );
        }
        errors.extend(errs.into_iter().map(|err| failed(root, err)));
    }
    all_done(errors)?;
    Ok(found)
}

fn older(path: &Path, now: SystemTime, age: Duration) -> Result<bool> {
    Ok(is_older(path.symlink_metadata()?.modified()?, now, age))
}

fn is_older(time: SystemTime, now: SystemTime, age: Duration) -> bool {
    now.duration_since(time).is_ok_and(|elapsed| elapsed >= age)
}

fn is_not_found(err: &jdx_err::Report) -> bool {
    (err.downcast_ref::<io::Error>()).is_some_and(|err| err.kind() == io::ErrorKind::NotFound)
}

/// Remove what killed builds left in `root`, which [roots::with_builds] checked.
fn remove_unfinished(root: &Path, dry_run: bool) -> Result<(usize, Vec<jdx_err::Report>)> {
    let local = root.join("runtime/local");
    if !local.is_dir() {
        return Ok(Default::default());
    }
    // Not through a link, which could lead to files of the user.
    roots::private(&local)?;
    generation::remove_unfinished(&local, dry_run)
}

/// Remove the inputs of builds whose tool works. Returns of how many.
fn remove_inputs(root: &Path, data: &Path, pass: Pass) -> Result<usize> {
    let local = root.join("runtime/local");
    let spent = || -> io::Result<Vec<PathBuf>> {
        // [generations::collect] lists this too, and reports what can't be listed.
        let entries = generation::entries(&local)?.flatten();
        let mut dirs = entries.map(|entry| entry.path()).collect::<Vec<_>>();
        dirs.retain(|dir| generation::is_spent(dir));
        Ok(dirs)
    };
    match spent() {
        Ok(dirs) if dirs.is_empty() => return Ok(0),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        other => other?,
    };
    let Some(guard) = pass.lock(root, data)? else {
        return Ok(0);
    };
    let dirs = spent()?;
    for dir in &dirs {
        let origin = generation::Origin::read(dir).ok().flatten();
        let built = origin.and_then(|(origin, _)| origin.output);
        let built = built.unwrap_or_else(|| dir.display().to_string());
        pass.log(root, format!("what only the build of {built} needed"));
    }
    if pass.is_dry_run() {
        return Ok(dirs.len());
    }
    let records = Records::open(root)?;
    let mut doomed = Vec::new();
    let mut errors = Errors::default();
    for dir in &dirs {
        let taken = generation::take_inputs(data, dir, (&records.dir, REMOVING));
        doomed.extend(errors.note(dir, taken).unwrap_or_default());
    }
    drop(records);
    delete(&guard, doomed, usize::MAX, &mut errors)?;
    errors.result(dirs.len())
}

/// Delete trees that no build can reach any more. That is slow and needs neither lock. The
/// root stays held shared, which lets builds run but not the root be removed. A later pass
/// takes over if not, and what is more than `limit`. Those that fail don't count, or they would
/// keep the others forever.
fn delete(guard: &File, doomed: Vec<PathBuf>, limit: usize, errors: &mut Errors) -> Result<()> {
    delete_until(guard, doomed, (limit, None), errors)
}

/// [delete], but also stop at a time, if there is one, once one tree is gone.
fn delete_until(
    guard: &File,
    doomed: Vec<PathBuf>,
    (limit, until): (usize, Option<Instant>),
    errors: &mut Errors,
) -> Result<()> {
    guard.unlock()?;
    if guard.try_lock_shared().is_ok() {
        let is_late = || until.is_some_and(|until| Instant::now() >= until);
        let mut trees = doomed.iter();
        let removed = trees
            .by_ref()
            .filter_map(|path| errors.note(path, remove_tree(path)));
        removed
            .take(limit)
            .take_while(|_| !is_late())
            .for_each(drop);
    }
    Ok(())
}

fn remove_tree(path: &Path) -> Result<()> {
    // Nothing that a test can make stops the real removal.
    #[cfg(test)]
    ensure!(!path.join("undeletable").exists(), "undeletable");
    crate::file::remove_all(path)
}

/// Whether [collect] did not run for [INTERVAL].
fn is_due(root: &Path, now: SystemTime) -> Result<bool> {
    let records = root.join("runtime/builds");
    if !records.is_dir() {
        return Ok(false);
    }
    is_stamp_due(&records.join(STAMP), now)
}

/// Whether the file `stamp` was not written for [INTERVAL].
fn is_stamp_due(stamp: &Path, now: SystemTime) -> Result<bool> {
    match older(stamp, now, INTERVAL) {
        Err(err) if is_not_found(&err) => Ok(true),
        due => due,
    }
}

/// Remove outputs that nothing used for the time that `pass` waits, and what an interrupted removal left.
/// Returns how many outputs.
fn collect(root: &Path, data: &Path, now: SystemTime, pass: Pass) -> Result<usize> {
    let is_due = || match pass {
        Pass::Automatic => is_due(root, now),
        Pass::OnDemand { .. } => Ok(match Records::existing(root)? {
            Some(records) => {
                let mut errors = Errors::default();
                let (outputs, stale) = unused(root, &records, now, pass.grace(), &mut errors)?;
                !generations::interrupted(&records.dir)?.is_empty()
                    || !outputs.is_empty()
                    || (!pass.is_dry_run() && !stale.is_empty())
                    // The pass reports them.
                    || !errors.0.is_empty()
            }
            None => false,
        }),
    };
    if !is_due()? {
        return Ok(0);
    }
    let Some(guard) = pass.lock(root, data)? else {
        return Ok(0);
    };
    // Another one may have done it since.
    if !is_due()? {
        return Ok(0);
    }
    let records = Records::open(root)?;
    let mut doomed = generations::interrupted(&records.dir)?;
    let mut errors = Errors::default();
    let (outputs, stale) = unused(root, &records, now, pass.grace(), &mut errors)?;
    if pass == Pass::Automatic {
        File::create(records.dir.join(STAMP))?.set_modified(now)?;
    }
    if !doomed.is_empty() {
        let count = doomed.len();
        pass.log(
            root,
            format!("folders that an interrupted cleanup left: {count}"),
        );
    }
    if !pass.is_dry_run() {
        for path in stale {
            errors.note(&path, fs::remove_file(&path).map_err(Into::into));
        }
    }
    let mut removed = 0;
    for (id, record) in &outputs {
        // Without those that can't be removed, or they would keep the others forever.
        if removed >= pass.batch() {
            break;
        }
        let why = match pass.grace() {
            Duration::ZERO => "as no --out-link or installed tool needs it",
            _ => "as nothing used it for 7 days",
        };
        pass.log(root, format!("{}, {why}", record.logical));
        let prefix = root.join(id);
        let mut remove = || -> Result<()> {
            forget(root, data, id, &record.logical)?;
            // Ids get reused, so the inode keeps leftovers from colliding.
            let removing = records.dir.join(format!("{REMOVING}{id}-{}", record.ino));
            fs::rename(&prefix, &removing)?;
            doomed.push(removing);
            Ok(fs::remove_file(records.dir.join(id))?)
        };
        if pass.is_dry_run() || errors.note(&prefix, remove()).is_some() {
            removed += 1;
        }
    }
    if !pass.is_dry_run() {
        drop(records);
        delete(&guard, doomed, pass.batch(), &mut errors)?;
    }
    errors.result(removed)
}

/// An output and its id.
type Output = (String, Record);

/// The outputs that nothing used for `grace`, and the records of those that are gone. One that
/// can't be read stays, and adds to `errors`.
fn unused(
    root: &Path,
    records: &Records,
    now: SystemTime,
    grace: Duration,
    errors: &mut Errors,
) -> Result<(Vec<Output>, Vec<PathBuf>)> {
    let (mut outputs, mut stale) = (Vec::new(), Vec::new());
    for entry in generation::entries(&records.dir)? {
        let Some(entry) = errors.note(&records.dir, entry.map_err(Into::into)) else {
            continue;
        };
        let path = entry.path();
        let Some(id) = prefix_id(&path) else {
            continue;
        };
        let prefix = root.join(id);
        // The record, or `None` in it if that says nothing about what is there now.
        let read = || -> Result<Option<Option<Record>>> {
            if !older(&path, now, grace)? {
                return Ok(None);
            }
            if is_missing(&prefix) {
                return Ok(Some(None));
            }
            let Some(record) = records.read(id)? else {
                return Ok(None);
            };
            let same = same_build(&prefix, &record)?;
            Ok(Some(same.then_some(record)))
        };
        match errors.note(&path, read()).flatten() {
            Some(None) => stale.push(path),
            Some(Some(record)) if !record.is_linked(&prefix) => {
                outputs.push((id.to_owned(), record));
            }
            _ => {}
        }
    }
    Ok((outputs, stale))
}

fn is_missing(path: &Path) -> bool {
    (path.symlink_metadata()).is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
}

fn same_build(prefix: &Path, record: &Record) -> Result<bool> {
    let meta = match prefix.symlink_metadata() {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    if !meta.is_dir() || meta.ino() != record.ino {
        return Ok(false);
    }
    match fs::read(prefix.join(MARKER)) {
        Ok(bytes) => Ok(bytes == record.logical.as_bytes()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        // The record goes if it is about another one, and with it the links it knows.
        Err(err) => Err(err).wrap_err_with(|| format!("reading {}", prefix.join(MARKER).display())),
    }
}

/// Whether following `link` passes through `prefix`, which covers relative and
/// chained links, targets that are missing, and a link within the output that
/// leads back out. A path that cannot be read may still be in use, so it counts.
fn points_into(link: &Path, prefix: &Path) -> bool {
    // Compared by identity, as a filesystem may accept several spellings.
    let Ok(output) = prefix.symlink_metadata() else {
        return true;
    };
    let mut pending = components(link);
    let mut path = PathBuf::new();
    let mut hops = 0;
    while let Some(part) = pending.pop_front() {
        if part == ".." {
            path.pop();
            continue;
        }
        // Pushing the root directory replaces the path.
        path.push(&part);
        if path
            .symlink_metadata()
            .is_ok_and(|meta| meta.dev() == output.dev() && meta.ino() == output.ino())
        {
            return true;
        }
        match fs::read_link(&path) {
            Ok(target) => {
                hops += 1;
                if hops > MAX_HOPS {
                    return true;
                }
                path.pop();
                let mut next = components(&target);
                next.append(&mut pending);
                pending = next;
            }
            // Not a link, or nothing there: the name stands as written.
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::InvalidInput
                        | io::ErrorKind::NotFound
                        | io::ErrorKind::NotADirectory
                ) => {}
            Err(_) => return true,
        }
    }
    false
}

fn components(path: &Path) -> VecDeque<OsString> {
    path.components()
        // Kept only at the start of a relative path, where `..` would pop it
        // in place of the directory holding the link.
        .filter(|part| *part != Component::CurDir)
        .map(|part| part.as_os_str().to_owned())
        .collect()
}

/// Drop what would reuse `id`, before the prefix goes: a later build of the
/// same output must start afresh, and the id may by then hold another.
fn forget(root: &Path, data: &Path, id: &str, logical: &str) -> Result<()> {
    let runtime = root.join("runtime");
    let key = format!("output:{logical}");
    for key in [format!("system-store:{key}"), key] {
        let path = super::runtime::receipt_file(&runtime, &key);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        let receipt = serde_json::from_slice(&bytes);
        let mut receipt: serde_json::Value =
            receipt.wrap_err_with(|| format!("invalid {}", path.display()))?;
        let Some(fields) = receipt.as_object_mut() else {
            continue;
        };
        if fields.get("build_id").and_then(|v| v.as_str()) != Some(id) {
            continue;
        }
        fields.remove("build_id");
        let temp = tempfile::NamedTempFile::new_in(&runtime)?;
        serde_json::to_writer(&temp, &receipt)?;
        temp.as_file().sync_all()?;
        temp.persist(&path)?;
        gc::sync_dir(&runtime)?;
    }
    // Local builds name their prefix in a `<key>.build` pin: the id, then a
    // digest. Every root shares these, while ids are only unique within one,
    // so only keys this root has built for are its own.
    let pins = data.join("nix-local-pins");
    let entries = match fs::read_dir(&pins) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    for entry in entries {
        let path = entry?.path();
        let Some(key) = path.file_stem() else {
            continue;
        };
        if path.extension().is_none_or(|ext| ext != "build")
            || !runtime.join("local").join(key).try_exists()?
        {
            continue;
        }
        let meta = path.symlink_metadata()?;
        ensure!(meta.is_file(), "invalid local Nix build prefix pin");
        if fs::read(&path)?.starts_with(id.as_bytes()) {
            // This was all that was left of it. First, as the next pass finds the rest by `path`
            // if this is interrupted.
            let local = runtime.join("local").join(key);
            let emptied = generation::forget_emptied(&path.with_extension(""), &local)?;
            fs::remove_file(&path)?;
            // Without the pin it says nothing.
            let _ = fs::remove_file(path.with_extension(TRANSFORM));
            gc::sync_dir(&pins)?;
            if emptied {
                // Only the record of what it was built from.
                crate::file::remove_all(&local)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::Prefix;
    use super::super::runtime::{Runtime, receipt_file};
    use super::*;
    use crate::backend::nix_backend::install::one_of;
    use std::os::unix::fs::{PermissionsExt, symlink};

    const LOGICAL: &str = "/nix/store/11111111111111111111111111111111-pkg";

    struct Fixture {
        _temp: tempfile::TempDir,
        root: PathBuf,
        data: PathBuf,
    }

    impl Fixture {
        fn new() -> Result<Self> {
            let temp = tempfile::tempdir()?;
            let base = temp.path().canonicalize()?;
            let (root, data) = (base.join("root"), base.join("data"));
            for dir in [&root, &data] {
                fs::create_dir(dir)?;
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
            }
            fs::write(root.join(".mise-data"), data.as_os_str().as_encoded_bytes())?;
            Ok(Self {
                _temp: temp,
                root,
                data,
            })
        }

        fn build(&self) -> Result<PathBuf> {
            self.build_of(LOGICAL)
        }

        fn build_of(&self, logical: &str) -> Result<PathBuf> {
            let cache = Runtime::open(&self.root, "output:test")?;
            let mut prefix = Prefix::new(&self.root, &cache.lease)?;
            prefix.retain(logical)?;
            Ok(prefix.path.clone())
        }

        fn record(&self, prefix: &Path) -> PathBuf {
            let records = self.root.join("runtime/builds");
            records.join(prefix_id(prefix).unwrap())
        }

        fn collect_after(&self, age: Duration) -> Result<usize> {
            let now = SystemTime::now() + age;
            collect(&self.root, &self.data, now, Pass::Automatic)
        }
    }

    const LATER: Duration = Duration::from_secs(8 * 24 * 60 * 60);

    #[test]
    fn tells_once_a_day_about_a_store_that_roots_share() -> Result<()> {
        const DAY: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
        let fixture = Fixture::new()?;
        let base = fixture.data.parent().unwrap();
        let roots = [fixture.root.clone(), base.join("later")];
        let system = base.join("system");
        for dir in [&roots[0], &roots[1]] {
            fs::create_dir_all(dir.join("runtime/store"))?;
        }
        fs::create_dir(&system)?;
        let marker = ".mise-running-0123456789abcdef";
        fs::write(system.join(marker), "")?;
        let look = |roots: &[PathBuf], days: u32| {
            let now = SystemTime::now() + DAY * days;
            old_markers(&fixture.data, roots, Some(&system), now)
        };
        assert_eq!(look(&[], 2).len(), 0);
        let said = look(&roots[..1], 2);
        assert!(said.len() == 1 && said[0].contains(marker), "{said:?}");
        // Another root comes first now, or is the only one.
        let turned = [roots[1].clone(), roots[0].clone()];
        assert_eq!(look(&turned, 2).len(), 0);
        assert_eq!(look(&turned[..1], 2).len(), 0);
        assert_eq!(look(&turned, 3).len(), 1);
        // A root tells about its own.
        fs::write(roots[1].join("runtime/store").join(marker), "")?;
        assert_eq!(look(&turned, 5).len(), 2);
        Ok(())
    }

    #[test]
    fn removes_only_outputs_unused_past_the_grace_period() -> Result<()> {
        let fixture = Fixture::new()?;
        let prefix = fixture.build()?;
        assert_eq!(fixture.collect_after(Duration::ZERO)?, 0);
        assert!(prefix.exists());
        assert_eq!(fixture.collect_after(LATER)?, 1);
        assert!(!prefix.exists());
        Ok(())
    }

    #[test]
    fn a_missing_file_is_told_from_other_errors_behind_contexts() {
        let error = |kind| jdx_err::Report::from(io::Error::from(kind));
        let missing = error(io::ErrorKind::NotFound);
        assert!(is_not_found(&missing));
        assert!(is_not_found(
            &missing.wrap_err("reading").wrap_err("a build")
        ));
        assert!(!is_not_found(
            &error(io::ErrorKind::PermissionDenied).wrap_err("a build")
        ));
        assert!(!is_not_found(&jdx_err::err!("not found")));
    }

    #[test]
    fn a_new_device_number_after_a_restart_does_not_matter() -> Result<()> {
        let fixture = Fixture::new()?;
        let build = |dev: u64, ino: u64| -> Result<PathBuf> {
            let prefix = fixture.build()?;
            let records = Records::open(&fixture.root)?;
            let id = prefix_id(&prefix).unwrap();
            let mut record = records.read(id)?.unwrap();
            record.dev += dev;
            record.ino += ino;
            records.write(id, &record)?;
            Ok(prefix)
        };
        let (renumbered, replaced) = (build(1, 0)?, build(0, 1)?);
        assert_eq!(fixture.collect_after(LATER)?, 1);
        assert!(!renumbered.exists());
        assert!(replaced.exists());
        Ok(())
    }

    #[test]
    fn an_out_link_keeps_its_output() -> Result<()> {
        let fixture = Fixture::new()?;
        let prefix = fixture.build()?;
        let link = fixture.data.join("result");
        keep(&prefix, Some(&link))?;
        symlink(prefix.join("r/pkg"), &link)?;
        assert_eq!(fixture.collect_after(LATER)?, 0);
        assert!(prefix.exists());
        fs::remove_file(&link)?;
        assert_eq!(fixture.collect_after(LATER * 2)?, 1);
        assert!(!prefix.exists());
        Ok(())
    }

    #[test]
    fn a_tool_whose_installs_folder_is_away_keeps_its_output() -> Result<()> {
        let fixture = Fixture::new()?;
        let prefix = fixture.build()?;
        let installs = fixture.data.join("disk/installs");
        let tool = installs.join("nix-sample/1.0");
        fs::create_dir_all(&tool)?;
        let link = tool.join(".mise-nix-build");
        keep_in(&prefix, Some(&link), Some(&installs))?;
        symlink(&prefix, &link)?;
        // The disk is not mounted, and then its mount point is empty. The test can't mount
        // one, so change the number of the recorded disk.
        let away = fixture.data.join("away");
        fs::rename(&installs, &away)?;
        assert_eq!(fixture.collect_after(LATER)?, 0);
        let path = fixture.root.join("runtime/builds");
        let path = path.join(prefix_id(&prefix).unwrap());
        let mut record: Record = serde_json::from_slice(&fs::read(&path)?)?;
        record.installs[0].1 = record.installs[0].1.map(|device| device + 1);
        fs::write(&path, serde_json::to_vec(&record)?)?;
        fs::create_dir(&installs)?;
        assert_eq!(fixture.collect_after(LATER * 2)?, 0);
        assert!(prefix.exists());
        // It is back, without this tool.
        fs::remove_dir(&installs)?;
        fs::rename(&away, &installs)?;
        assert_eq!(fixture.collect_after(LATER * 3)?, 0);
        fs::remove_dir_all(&tool)?;
        assert_eq!(fixture.collect_after(LATER * 4)?, 1);
        assert!(!prefix.exists());
        Ok(())
    }

    #[test]
    fn leaves_another_installations_root_alone() -> Result<()> {
        let fixture = Fixture::new()?;
        let prefix = fixture.build()?;
        fs::write(fixture.root.join(".mise-data"), "/elsewhere")?;
        assert!(fixture.collect_after(LATER).is_err());
        assert!(prefix.exists());
        Ok(())
    }

    #[test]
    fn a_relative_or_indirect_link_keeps_its_output() -> Result<()> {
        let fixture = Fixture::new()?;
        let prefix = fixture.build()?;
        let target = Path::new("../root")
            .join(prefix_id(&prefix).unwrap())
            .join("r");
        fs::create_dir_all(prefix.join("r"))?;
        let link = fixture.data.join("result");
        keep(&prefix, Some(&link))?;
        symlink(&target, &link)?;
        assert_eq!(fixture.collect_after(LATER)?, 0);
        let other = fixture.data.join("other");
        symlink(&target, &other)?;
        fs::remove_file(&link)?;
        symlink(&other, &link)?;
        assert_eq!(fixture.collect_after(LATER * 2)?, 0);
        assert!(prefix.exists());
        Ok(())
    }

    #[test]
    fn links_with_missing_targets_or_leading_back_out_keep_their_output() -> Result<()> {
        let fixture = Fixture::new()?;
        let prefix = fixture.build()?;
        let inside = Path::new("../root")
            .join(prefix_id(&prefix).unwrap())
            .join("r/pkg");
        let link = fixture.data.join("result");
        keep(&prefix, Some(&link))?;
        symlink(&inside, &link)?;
        assert_eq!(fixture.collect_after(LATER)?, 0);
        fs::create_dir_all(prefix.join("r"))?;
        symlink(&fixture.data, prefix.join("r/pkg"))?;
        assert_eq!(fixture.collect_after(LATER * 2)?, 0);
        assert!(prefix.exists());
        Ok(())
    }

    #[test]
    fn a_link_made_through_a_parent_that_moves_on_keeps_its_output() -> Result<()> {
        let fixture = Fixture::new()?;
        let prefix = fixture.build()?;
        let (first, second) = (fixture.data.join("first"), fixture.data.join("second"));
        fs::create_dir(&first)?;
        fs::create_dir(&second)?;
        let alias = fixture.data.join("alias");
        symlink(&first, &alias)?;
        let link = link_location(&alias.join("result"))?;
        keep(&prefix, Some(&link))?;
        symlink(&prefix, &link)?;
        fs::remove_file(&alias)?;
        symlink(&second, &alias)?;
        // The link is made at the location resolved before the parent moved.
        assert!(link.starts_with(first.canonicalize()?));
        assert_eq!(fixture.collect_after(LATER)?, 0);
        assert!(prefix.exists());
        Ok(())
    }

    #[test]
    fn a_removed_output_cannot_be_linked() -> Result<()> {
        let fixture = Fixture::new()?;
        let prefix = fixture.build()?;
        assert_eq!(fixture.collect_after(LATER)?, 1);
        let link = fixture.data.join("result");
        assert!(keep(&prefix, Some(&link)).is_err());
        Ok(())
    }

    #[test]
    fn a_link_in_a_missing_directory_has_no_location() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let err = link_location(&temp.path().join("absent/result")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        Ok(())
    }

    #[test]
    fn a_held_root_is_not_cleaned() -> Result<()> {
        let fixture = Fixture::new()?;
        let prefix = fixture.build()?;
        let held = hold(&fixture.root)?;
        assert_eq!(fixture.collect_after(LATER)?, 0);
        assert!(prefix.exists());
        drop(held);
        assert_eq!(fixture.collect_after(LATER)?, 1);
        Ok(())
    }

    #[test]
    fn a_link_target_starting_with_a_dot_keeps_its_output() -> Result<()> {
        let fixture = Fixture::new()?;
        let prefix = fixture.build()?;
        let inside = Path::new("./../root")
            .join(prefix_id(&prefix).unwrap())
            .join("r");
        let link = fixture.data.join("result");
        keep(&prefix, Some(&link))?;
        symlink(&inside, &link)?;
        assert_eq!(fixture.collect_after(LATER)?, 0);
        assert!(prefix.exists());
        Ok(())
    }

    // Other filesystems refuse to create such a name.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_link_that_is_not_utf8_keeps_its_output() -> Result<()> {
        use std::os::unix::ffi::OsStrExt;
        let fixture = Fixture::new()?;
        let prefix = fixture.build()?;
        let name = std::ffi::OsStr::from_bytes(b"result-\xff");
        let link = fixture.data.join(name);
        keep(&prefix, Some(&link))?;
        symlink(&prefix, &link)?;
        assert_eq!(fixture.collect_after(LATER)?, 0);
        assert!(prefix.exists());
        fs::remove_file(&link)?;
        assert_eq!(fixture.collect_after(LATER * 2)?, 1);
        Ok(())
    }

    #[test]
    fn leftovers_count_against_the_batch() -> Result<()> {
        let fixture = Fixture::new()?;
        let prefix = fixture.build()?;
        let records = fixture.root.join("runtime/builds");
        for n in 0..BATCH + 1 {
            fs::create_dir(records.join(format!("{REMOVING}{n}")))?;
        }
        let leftovers = || -> Result<usize> {
            let mut count = 0;
            for entry in fs::read_dir(&records)? {
                let name = entry?.file_name();
                count += usize::from(name.to_string_lossy().starts_with(REMOVING));
            }
            Ok(count)
        };
        fixture.collect_after(LATER)?;
        // Whatever order the entries came in, only a batch was deleted.
        assert_eq!(leftovers()? + usize::from(prefix.exists()), 2);
        Ok(())
    }

    #[test]
    fn leaves_unrecorded_outputs_and_busy_roots_alone() -> Result<()> {
        let fixture = Fixture::new()?;
        let old = fixture.build()?;
        fs::remove_file(
            fixture
                .root
                .join("runtime/builds")
                .join(prefix_id(&old).unwrap()),
        )?;
        keep(&old, None)?;
        let new = fixture.build()?;
        let busy = open_dir(&fixture.root)?;
        busy.lock_shared()?;
        assert_eq!(fixture.collect_after(LATER)?, 0);
        drop(busy);
        assert_eq!(fixture.collect_after(LATER)?, 1);
        assert!(old.exists());
        assert!(!new.exists());
        Ok(())
    }

    #[test]
    fn forgets_what_would_reuse_a_removed_output() -> Result<()> {
        let fixture = Fixture::new()?;
        let prefix = fixture.build()?;
        let id = prefix_id(&prefix).unwrap();
        let receipt = receipt_file(&fixture.root.join("runtime"), &format!("output:{LOGICAL}"));
        fs::write(&receipt, format!(r#"{{"build_id":"{id}","other":1}}"#))?;
        let pins = fixture.data.join("nix-local-pins");
        fs::create_dir(&pins)?;
        fs::write(pins.join("key"), "kept")?;
        fs::write(pins.join("key.build"), format!("{id}digest"))?;
        fs::write(pins.join("key.transform"), "digest")?;
        fs::write(pins.join("elsewhere.build"), format!("{id}digest"))?;
        fs::create_dir_all(fixture.root.join("runtime/local/key"))?;
        assert_eq!(fixture.collect_after(LATER)?, 1);
        assert_eq!(fs::read_to_string(&receipt)?, r#"{"other":1}"#);
        assert!(!pins.join("key.build").exists());
        assert!(!pins.join("key.transform").exists());
        assert!(pins.join("key").exists());
        // Another root's build, whose prefix happens to have the same id.
        assert!(pins.join("elsewhere.build").exists());
        Ok(())
    }

    /// All that is in `root`, with the times that say when it was used.
    fn list(root: &Path) -> Vec<(PathBuf, SystemTime)> {
        let entries = walkdir::WalkDir::new(root).sort_by_file_name().into_iter();
        let entry = |entry: walkdir::DirEntry| {
            let modified = entry.metadata().unwrap().modified().unwrap();
            (entry.into_path(), modified)
        };
        entries.map(|found| entry(found.unwrap())).collect()
    }

    #[test]
    fn on_demand_removes_all_unused_outputs_and_a_dry_run_nothing() -> Result<()> {
        let fixture = Fixture::new()?;
        let run = |now, dry_run| {
            let pass = Pass::OnDemand {
                dry_run,
                now: false,
            };
            collect(&fixture.root, &fixture.data, now, pass)
        };
        let now = SystemTime::now();
        // Nothing to do creates nothing.
        assert_eq!(run(now, false)?, 0);
        assert!(!fixture.root.join("runtime").exists());
        let outputs = (0..=BATCH).map(|_| fixture.build());
        let outputs = outputs.collect::<Result<Vec<_>>>()?;
        // The automatic one ran today.
        assert_eq!(fixture.collect_after(Duration::ZERO)?, 0);
        assert_eq!(run(now, false)?, 0);
        let before = list(&fixture.root);
        assert_eq!(run(now + LATER, true)?, BATCH + 1);
        assert_eq!(list(&fixture.root), before);
        // Something uses them. Whoever asked has to know.
        let held = hold(&fixture.root)?;
        assert!(run(now + LATER, false).is_err());
        drop(held);
        assert_eq!(run(now + LATER, false)?, BATCH + 1);
        assert!(!outputs.iter().any(|output| output.exists()));
        Ok(())
    }

    /// Clean up with one output in `bad` that fails, several others and an interrupted removal.
    fn only_the_bad_one_stays(fixture: &Fixture, bad: &Path, name: &Path) -> Result<()> {
        let left = fixture.root.join("runtime/builds/.removing-a-store");
        for pass in [
            Pass::OnDemand {
                dry_run: false,
                now: false,
            },
            Pass::Automatic,
        ] {
            let good = (0..3).map(|_| fixture.build());
            let good = good.collect::<Result<Vec<_>>>()?;
            fs::create_dir(&left)?;
            let now = SystemTime::now() + LATER;
            let err = collect(&fixture.root, &fixture.data, now, pass).unwrap_err();
            assert!(err.to_string().contains(name.to_str().unwrap()), "{err}");
            assert!(!good.iter().any(|output| output.exists()));
            assert!(!left.exists() && bad.exists());
        }
        Ok(())
    }

    #[test]
    fn an_unreadable_record_does_not_keep_the_other_outputs() -> Result<()> {
        let fixture = Fixture::new()?;
        let bad = fixture.build()?;
        let record = fixture.record(&bad);
        fs::remove_file(&record)?;
        fs::create_dir(&record)?;
        only_the_bad_one_stays(&fixture, &bad, &record)?;
        // Also if there is nothing else to do.
        let pass = Pass::OnDemand {
            dry_run: true,
            now: false,
        };
        assert!(
            collect(
                &fixture.root,
                &fixture.data,
                SystemTime::now() + LATER,
                pass
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn an_output_that_cannot_be_forgotten_does_not_keep_the_others() -> Result<()> {
        let fixture = Fixture::new()?;
        let logical = LOGICAL.replace('1', "2");
        let bad = fixture.build_of(&logical)?;
        let receipt = receipt_file(&fixture.root.join("runtime"), &format!("output:{logical}"));
        fs::write(&receipt, "damaged")?;
        only_the_bad_one_stays(&fixture, &bad, &receipt)
    }

    #[test]
    fn outputs_that_fail_do_not_fill_the_batch() -> Result<()> {
        let fixture = Fixture::new()?;
        let logical = LOGICAL.replace('1', "2");
        let receipt = receipt_file(&fixture.root.join("runtime"), &format!("output:{logical}"));
        let bad = (0..BATCH * 4).map(|_| fixture.build_of(&logical));
        let bad = bad.collect::<Result<Vec<_>>>()?;
        fs::write(&receipt, "damaged")?;
        let good = fixture.build()?;
        assert!(fixture.collect_after(LATER).is_err());
        assert!(!good.exists());
        assert!(bad.iter().all(|output| output.exists()));
        Ok(())
    }

    #[test]
    fn leftovers_that_cannot_be_deleted_do_not_fill_the_batch() -> Result<()> {
        let fixture = Fixture::new()?;
        let good = fixture.build()?;
        let records = fixture.root.join("runtime/builds");
        for n in 0..BATCH {
            let bad = records.join(format!("{REMOVING}{n}"));
            fs::create_dir_all(bad.join("undeletable"))?;
        }
        assert!(fixture.collect_after(LATER).is_err());
        assert!(!good.exists());
        let left = fs::read_dir(&records)?.map(|entry| Ok(entry?.file_name()));
        let left = left.collect::<io::Result<Vec<_>>>()?;
        let is_leftover = |name: &&OsString| name.to_string_lossy().starts_with(REMOVING);
        assert_eq!(left.iter().filter(is_leftover).count(), BATCH, "{left:?}");
        Ok(())
    }

    #[test]
    fn a_missing_store_inside_a_shared_folder_keeps_its_outputs() -> Result<()> {
        let fixture = Fixture::new()?;
        let prefix = fixture.build()?;
        let shared = fixture.data.join("shared");
        let store = shared.join("disk/i");
        let link = store.join("sample-abcdefgh").join(BUILT_LINK);
        fs::create_dir_all(link.parent().unwrap())?;
        fs::create_dir_all(shared.join("other"))?;
        // As the first versions with built tools recorded it.
        keep_in(&prefix, Some(&link), None)?;
        symlink(&prefix, &link)?;
        let records = Records::open(&fixture.root)?;
        let record = records.read(prefix_id(&prefix).unwrap())?.unwrap();
        assert!(record.installs.is_empty());
        let is_linked = || {
            record.is_linked_with(&prefix, |slot| {
                one_of([shared.clone(), store.clone()].into_iter(), slot)
            })
        };
        assert!(is_linked());
        fs::rename(shared.join("disk"), fixture.data.join("away"))?;
        assert!(is_linked());
        // It is back, but without this tool.
        fs::rename(fixture.data.join("away"), shared.join("disk"))?;
        fs::create_dir(store.join("other-abcdefgh"))?;
        fs::remove_dir_all(link.parent().unwrap())?;
        assert!(!is_linked());
        Ok(())
    }

    #[test]
    fn a_tool_that_a_failed_reinstall_moves_back_meanwhile_keeps_its_build() -> Result<()> {
        let fixture = Fixture::new()?;
        let prefix = fixture.build()?;
        let tool = fixture.data.join("installs/sample");
        let (slot, aside) = (tool.join("1.0"), tool.join(".1.0.mise-previous"));
        fs::create_dir_all(&aside)?;
        // An empty folder could be a disk that is away.
        fs::create_dir(tool.join("2.0"))?;
        for dir in [&slot, &aside] {
            keep_in(&prefix, Some(&dir.join(BUILT_LINK)), None)?;
        }
        symlink(&prefix, aside.join(BUILT_LINK))?;
        let records = Records::open(&fixture.root)?;
        let record = records.read(prefix_id(&prefix).unwrap())?.unwrap();
        // This is asked after the slot was looked at, and before the folder aside is.
        let is_linked = || {
            record.is_linked_with(&prefix, |link| {
                if link == slot {
                    let _ = fs::rename(&aside, &slot);
                }
                Ok(tool.clone())
            })
        };
        assert!(is_linked());
        assert!(slot.exists() && !aside.exists());
        fs::remove_dir_all(&slot)?;
        assert!(!is_linked());
        Ok(())
    }

    #[test]
    fn what_cannot_be_read_or_listed_does_not_keep_the_other_outputs() -> Result<()> {
        let fixture = Fixture::new()?;
        let damaged = fixture.build()?;
        let good = fixture.build()?;
        let records = fixture.root.join("runtime/builds");
        let record = records.join(prefix_id(&damaged).unwrap());
        fs::write(&record, "{")?;
        fs::write(records.join("unlistable"), "")?;
        // A new use of it goes on as before.
        keep(&damaged, None)?;
        let err = fixture.collect_after(LATER).unwrap_err().to_string();
        assert!(
            err.contains(&format!("{}: the record", record.display())),
            "{err}"
        );
        assert!(
            err.contains(&format!("{}: unlistable", records.display())),
            "{err}"
        );
        assert!(damaged.exists() && !good.exists());
        // Following the message helps, also if it's only half done.
        fs::remove_dir_all(&damaged)?;
        fs::remove_file(records.join("unlistable"))?;
        assert_eq!(fixture.collect_after(LATER * 2)?, 0);
        assert!(!record.exists());
        Ok(())
    }

    #[test]
    fn a_tool_outside_its_recorded_installs_folder_keeps_its_output() -> Result<()> {
        let fixture = Fixture::new()?;
        let prefix = fixture.build()?;
        let (installs, store) = (fixture.data.join("installs"), fixture.data.join("disk/i"));
        let tool = store.join("nix-sample-abcdefgh");
        fs::create_dir_all(installs.join("nix-sample"))?;
        fs::create_dir_all(&tool)?;
        let link = tool.join(BUILT_LINK);
        keep_in(&prefix, Some(&link), Some(&installs))?;
        symlink(&prefix, &link)?;
        // Its disk is not mounted, or only its empty mount point is there.
        let away = fixture.data.join("away");
        fs::rename(&store, &away)?;
        assert_eq!(fixture.collect_after(LATER)?, 0);
        fs::create_dir(&store)?;
        assert_eq!(fixture.collect_after(LATER * 2)?, 0);
        assert!(prefix.exists());
        // It is back, with another tool but without this one.
        fs::remove_dir(&store)?;
        fs::rename(&away, &store)?;
        fs::create_dir(store.join("nix-other-abcdefgh"))?;
        assert_eq!(fixture.collect_after(LATER * 3)?, 0);
        fs::remove_dir_all(&tool)?;
        assert_eq!(fixture.collect_after(LATER * 4)?, 1);
        assert!(!prefix.exists());
        Ok(())
    }

    #[test]
    fn all_errors_are_in_the_one_that_is_returned() {
        let err = |text: &str| err!("{text}").wrap_err("cannot clean up");
        let errors = vec![err("first"), err("second"), err("first")];
        let text = all_done(errors).unwrap_err().to_string();
        assert_eq!(text, "cannot clean up: first\ncannot clean up: second");
    }

    #[test]
    fn an_output_whose_mark_cannot_be_read_keeps_its_record() -> Result<()> {
        let fixture = Fixture::new()?;
        let output = fixture.build()?;
        let (mark, record) = (output.join(MARKER), fixture.record(&output));
        fs::remove_file(&mark)?;
        // Reading a folder fails, also for root.
        fs::create_dir(&mark)?;
        let err = fixture.collect_after(LATER).unwrap_err().to_string();
        assert!(err.contains(mark.to_str().unwrap()), "{err}");
        assert!(output.exists() && record.exists());
        fs::remove_dir(&mark)?;
        assert_eq!(fixture.collect_after(LATER * 2)?, 0);
        assert!(output.exists() && !record.exists());
        Ok(())
    }

    #[test]
    fn on_demand_finishes_an_interrupted_removal() -> Result<()> {
        let fixture = Fixture::new()?;
        let output = fixture.build()?;
        let left = fixture.root.join("runtime/builds/.removing-a-store");
        fs::create_dir(&left)?;
        let run = |dry_run| {
            let pass = Pass::OnDemand {
                dry_run,
                now: false,
            };
            collect(&fixture.root, &fixture.data, SystemTime::now(), pass)
        };
        assert_eq!(run(true)?, 0);
        assert!(left.exists());
        assert_eq!(run(false)?, 0);
        assert!(!left.exists() && output.exists());
        // Only the record of an output that is gone.
        let record = fixture.root.join("runtime/builds");
        let record = record.join(prefix_id(&output).unwrap());
        fs::remove_dir_all(&output)?;
        File::open(&record)?.set_modified(SystemTime::now() - GRACE * 2)?;
        assert_eq!(run(true)?, 0);
        assert!(record.exists());
        assert_eq!(run(false)?, 0);
        assert!(!record.exists());
        Ok(())
    }
}
