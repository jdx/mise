//! Create and update a local flake's `flake.lock`. Only `mise nix lock` and
//! `mise nix update` come here: every other flake command reads the lock and
//! leaves the checkout alone. `mise.lock` plays no part.

use super::super::{roots, status};
use super::{
    advice, cache::keep_free, ensure_enabled, fetches, inputs::no_files, open_project,
    project::Project, quoted,
};
use crate::config::{Config, Settings, SettingsExt};
use crate::dirs;
use crate::file::display_path;
use jdix_nix_build::{
    BuildError, ClosureProfile, FlakeLocker, LocalFlake, LockChange, LockOutcome, LockTarget,
    printable_text,
};
use jdix_store::source::Spool;
use jdx_err::{Result, WrapErr, bail, ensure, err};
use std::cell::Cell;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

/// jdix evaluates no flake with a larger `flake.lock`.
const MAX_LOCK_BYTES: u64 = 4 << 20;

pub struct LockRequest {
    pub reference: String,
    /// `None` keeps every input that still matches its declaration. An empty
    /// list resolves all of them again, and names only those.
    pub update: Option<Vec<String>>,
    pub mode: LockMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockMode {
    Write,
    /// Resolve the inputs and say what would change.
    Preview,
    /// Fail if `Write` would change the lock. Never uses the network: only a
    /// lock that lacks something needs a download.
    Check,
}

/// Resolve the inputs of a trusted local flake and write its `flake.lock`.
/// Nothing is evaluated beyond the declarations of inputs, and nothing is built.
pub async fn lock(config: Arc<Config>, request: LockRequest) -> Result<()> {
    ensure_enabled()?;
    status::spawn(move || {
        let (project, output) = open_project(&config, &request.reference, false)?;
        ensure!(
            output.is_empty(),
            "expected a flake directory without #{output}: a lock is for the whole flake"
        );
        lock_project(&project, &request)
    })
    .await?
}

/// What an update of a lock would change, for a caller that writes it.
pub struct Relock {
    /// The text of `flake.nix`, which the new lock is for.
    pub declared: String,
    pub before: String,
    pub after: String,
    pub changes: Vec<InputChange>,
}

/// An input, by its path such as `dep` or `dep/nixpkgs`, and where the lock has
/// it before and after. `None` where it has none.
pub struct InputChange {
    pub input: String,
    pub from: Option<LockedAt>,
    pub to: Option<LockedAt>,
}

/// Where a lock has an input.
pub struct LockedAt {
    /// Its address with its pins, without secrets, or the input it follows.
    pub address: String,
    pub last_modified: Option<u64>,
}

impl LockedAt {
    fn new(target: &LockTarget) -> Self {
        match target {
            LockTarget::Locked { url, last_modified } => Self {
                address: printable_text(&jdix_core::redact::url(url)),
                last_modified: *last_modified,
            },
            other => Self {
                address: shown(&other.to_string()),
                last_modified: None,
            },
        }
    }
}

/// Resolve `inputs` of the trusted flake in the current directory again, or
/// all of them without any, and write nothing. The flake needs a lock.
pub async fn relock(config: Arc<Config>, inputs: Vec<String>) -> Result<Relock> {
    ensure_enabled()?;
    status::spawn(move || {
        let (project, _) = open_project(&config, "", false)?;
        let dir = project.root.join(&project.flake_dir);
        let path = dir.join("flake.lock");
        let Some(before) = read(&path)? else {
            bail!(outdated(&project, &dir, false));
        };
        warn_untracked(&project, &dir)?;
        let source = project.snapshot(ClosureProfile::Nixpkgs)?;
        let declared = flake_nix(&project, &source)?;
        let locker = FlakeLocker::new(&declared, Some(&before)).update_inputs(&inputs);
        let outcome = resolve(&locker, spool(&project)?, &source, LockMode::Preview)
            .wrap_err_with(|| cannot_lock(&dir))?
            .ok_or_else(|| err!(outdated(&project, &dir, true)))?;
        for warning in outcome.warnings() {
            warn!("{}", shown(warning));
        }
        let after = sorted(outcome.lock())?;
        // Another order of the keys is no update.
        let unchanged = sorted(&before).is_ok_and(|before| before == after);
        if unchanged || !outcome.should_write() {
            return Ok(Relock {
                declared,
                after: before.clone(),
                before,
                changes: vec![],
            });
        }
        let changes = outcome.changes().iter().filter_map(input_change);
        Ok(Relock {
            declared,
            before,
            after,
            changes: changes.collect(),
        })
    })
    .await?
}

fn input_change(change: &LockChange) -> Option<InputChange> {
    let (input, from, to) = match change {
        LockChange::Added { input, to } => (input, None, Some(to)),
        LockChange::Updated { input, from, to } => (input, Some(from), Some(to)),
        LockChange::Removed { input } => (input, None, None),
        // The enum can grow.
        _ => return None,
    };
    Some(InputChange {
        input: printable_text(input),
        from: from.map(LockedAt::new),
        to: to.map(LockedAt::new),
    })
}

fn cannot_lock(dir: &Path) -> String {
    format!(
        "cannot lock the inputs of the flake in {}",
        display_path(dir)
    )
}

/// Where large inputs are unpacked instead of in memory. Nowhere if mise's cache is in the
/// project, whose files must not change while its inputs are locked.
fn spool(project: &Project) -> Result<Option<Spool>> {
    let dir = dirs::CACHE.join("nix-inputs");
    let outside = roots::outside_project(&project.root, &dir)?;
    Ok(outside.then(|| keep_free(Spool::made_on_use(dir))))
}

fn lock_project(project: &Project, request: &LockRequest) -> Result<()> {
    // Collected again, since joining an empty directory adds a slash.
    let dir: PathBuf = project.root.join(&project.flake_dir).components().collect();
    let path = dir.join("flake.lock");
    let name = display_path(&path);
    // Held until the new lock is in place, so a second update waits for this
    // one and starts from its result.
    let guard = match request.mode {
        LockMode::Write => Some(hold(&dir)?),
        LockMode::Preview | LockMode::Check => None,
    };
    let old = read(&path)?;
    // Locking evaluates no outputs, so there is no limit for the user to raise.
    let source = project.snapshot(ClosureProfile::Nixpkgs)?;
    let declared = flake_nix(project, &source)?;
    let mut locker = FlakeLocker::new(&declared, old.as_deref());
    if let Some(inputs) = &request.update {
        locker = locker.update_inputs(inputs);
    }
    let Some(outcome) = resolve(&locker, spool(project)?, &source, request.mode)
        .wrap_err_with(|| cannot_lock(&dir))?
    else {
        bail!(outdated(project, &dir, old.is_some()));
    };
    for warning in outcome.warnings() {
        warn!("{}", shown(warning));
    }
    let new = sorted(outcome.lock())?;
    let unchanged = !outcome.should_write()
        || old
            .as_deref()
            .is_some_and(|old| sorted(old).is_ok_and(|old| old == new));
    let verb = match (request.mode, outcome.created()) {
        _ if unchanged => {
            info!("{name} is up to date");
            return warn_untracked(project, &dir);
        }
        (LockMode::Check, _) => bail!(outdated(project, &dir, old.is_some())),
        (LockMode::Preview, true) => "Would create",
        (LockMode::Preview, false) => "Would update",
        (LockMode::Write, true) => "Created",
        (LockMode::Write, false) => "Updated",
    };
    if let Some(guard) = &guard {
        let current = || {
            // The snapshot accepts a link to a file of the project here.
            let text = read_with(&dir.join("flake.nix"), rustix::fs::OFlags::empty())?;
            ensure!(
                text.as_deref() == Some(&*declared),
                "flake.nix changed while its inputs were resolved. Run the command again"
            );
            Ok(())
        };
        publish(guard, &path, old.as_deref(), &new, current)
            .wrap_err_with(|| format!("writing {name}"))?;
    }
    let mut message = format!("{verb} {name}");
    for line in outcome.changes().iter().flat_map(|change| {
        let change = change.to_string();
        change.lines().map(shown).collect::<Vec<_>>()
    }) {
        message.push('\n');
        message.push_str(&line);
    }
    info!("{message}");
    // The lock is in place, so nothing from here on is a failure to write it.
    if guard.is_some()
        && let Err(error) = warn_untracked(project, &dir)
    {
        warn!("cannot tell whether Git tracks {name}: {error:#}");
    }
    Ok(())
}

/// Compute the new lock. `None` if [LockMode::Check] found that this needs a
/// download, which an up-to-date lock never does. Large inputs go through files in
/// `spool`, or through memory if that fails.
fn resolve(
    locker: &FlakeLocker,
    spool: Option<Spool>,
    source: &LocalFlake,
    mode: LockMode,
) -> Result<Option<LockOutcome>> {
    let offline = Settings::get().offline();
    let refused = Cell::new(false);
    let mut send = fetches::unlocked();
    let resolving = status::phase("looking up flake inputs");
    let mut run = |locker: &FlakeLocker| {
        locker.resolve_with_source(source, |request| {
            if mode == LockMode::Check {
                refused.set(true);
                return Err(io::Error::other("--check downloads nothing"));
            }
            if offline {
                return Err(io::Error::other(
                    "this input is not locked yet, and offline mode prevents its download",
                ));
            }
            send(request)
        })
    };
    let mut in_memory = None;
    let in_files = spool.map(|spool| run(&locker.clone().with_spool(spool)));
    let result = match in_files {
        Some(Err(BuildError::Io(err))) if !refused.get() => {
            debug!("resolving flake inputs again in memory: {err}");
            in_memory = Some(no_files(&err));
            run(locker)
        }
        Some(result) => result,
        None => run(locker),
    };
    resolving.finish();
    match result {
        Err(_) if refused.get() => Ok(None),
        Err(error) => {
            // With every cause, since a failed request names its URL there.
            let text = format!("{:#}", jdx_err::Report::from(error));
            let short = advice::unlockable(&text);
            let err = err!(short.unwrap_or_else(|| shown(reason(&text))));
            // Nothing is in the cache now that wasn't before, so a repeat is no help.
            Err(match in_memory {
                Some(why) => err.wrap_err(why),
                None => err,
            })
        }
        Ok(outcome) => Ok(Some(outcome)),
    }
}

/// A jdix error without the words for a derivation or build input, which some
/// releases put before every reason. Any other text stays whole.
fn reason(text: &str) -> &str {
    ["unsupported derivation: ", "invalid build input: "]
        .iter()
        .find_map(|prefix| text.strip_prefix(prefix))
        .unwrap_or(text)
}

/// `text` that can quote a flake, without the secrets in its URLs and without
/// characters that would change what the terminal shows.
pub(in super::super) fn shown(text: &str) -> String {
    printable_text(&jdix_core::redact::text(text))
}

/// The lock with its keys sorted, as Nix writes them. jdix leaves that to
/// serde_json, which keeps the order of insertion with the `preserve_order`
/// feature that mise enables. Order alone is no reason to write a lock either.
fn sorted(lock: &str) -> Result<String> {
    let mut lock: serde_json::Value = serde_json::from_str(lock)?;
    lock.sort_all_objects();
    Ok(serde_json::to_string_pretty(&lock)? + "\n")
}

fn outdated(project: &Project, dir: &Path, exists: bool) -> String {
    let name = display_path(dir.join("flake.lock"));
    let write = command(project, dir);
    if exists {
        format!("{name} does not match the inputs in flake.nix. Run {write} to complete it")
    } else {
        format!("{name} is missing. Run {write} to create it")
    }
}

/// The command that updates `input` of the flake of `project` in `dir`, from
/// any directory. `input` needs no quotes.
pub(super) fn update_command(project: &Project, dir: &Path, input: &str) -> String {
    let dir = dir.to_string_lossy();
    let scheme = if project.explicit_path { "path:" } else { "" };
    // A flake reference ends its path at either.
    if dir.contains(['#', '?']) {
        let here = if project.explicit_path {
            " --flake path:."
        } else {
            ""
        };
        return format!("`cd {} && mise nix update {input}{here}`", quoted(&dir));
    }
    let flake = format!("{scheme}{dir}");
    format!("`mise nix update {input} --flake {}`", quoted(&flake))
}

/// The command that locks the flake of `project` in `dir`, from any directory.
pub(super) fn command(project: &Project, dir: &Path) -> String {
    let dir = dir.to_string_lossy();
    let scheme = if project.explicit_path { "path:" } else { "" };
    // A flake reference ends its path at either.
    if dir.contains(['#', '?']) {
        let here = if project.explicit_path { " path:." } else { "" };
        return format!("`cd {} && mise nix lock{here}`", quoted(&dir));
    }
    format!("`mise nix lock {}`", quoted(&format!("{scheme}{dir}")))
}

/// A flake in Git sees only files in the index. mise leaves the index alone.
fn warn_untracked(project: &Project, dir: &Path) -> Result<()> {
    if project.is_untracked(&project.flake_dir.join("flake.lock"))? {
        warn!("{}", untracked(dir));
    }
    Ok(())
}

/// What to do about the lock in `dir` that the Git index lacks. Some projects
/// ignore flake.lock, which `git add` refuses without -f.
pub(super) fn untracked(dir: &Path) -> String {
    let lock = dir.join("flake.lock");
    let force = if is_lock_ignored(dir) { "-f " } else { "" };
    format!(
        "{} is not in the Git index, so the flake cannot use it. Run `git -C {} add {force}flake.lock`",
        display_path(&lock),
        quoted(&dir.to_string_lossy())
    )
}

/// Whether `git add` refuses the lock in `dir` without -f. Without an answer from Git, no: it
/// names the option itself when it refuses.
fn is_lock_ignored(dir: &Path) -> bool {
    let mut command = Command::new("git");
    mise_util::git::sanitize_git_command(&mut command);
    command
        // The project's config can name a program for each of these: one that watches files, and
        // one that fetches a `.gitignore` that a partial clone lacks.
        .args(["-c", "core.fsmonitor=false"])
        .env("GIT_NO_LAZY_FETCH", "1")
        // Older versions of Git don't know that variable.
        .env("GIT_ALLOW_PROTOCOL", "")
        .arg("-C")
        .arg(dir)
        .args(["check-ignore", "-q", "flake.lock"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// The text of `flake.nix` in the snapshot that relative inputs come from.
fn flake_nix(project: &Project, source: &LocalFlake) -> Result<String> {
    let path = project.flake_dir.join("flake.nix");
    let path = path
        .to_str()
        .ok_or_else(|| err!("the flake directory must be valid UTF-8"))?;
    let tree = source.source()?;
    let text = std::str::from_utf8(tree.file(path)?).wrap_err("flake.nix is not valid UTF-8")?;
    Ok(text.to_owned())
}

/// Read the lock, which has to be a regular file: a link can lead out of the
/// project, and opening or reading a pipe would wait for its other end.
fn read(path: &Path) -> Result<Option<String>> {
    read_with(path, rustix::fs::OFlags::NOFOLLOW)
}

/// [read] with `flags`. Without `NOFOLLOW`, a link to a regular file will do.
fn read_with(path: &Path, flags: rustix::fs::OFlags) -> Result<Option<String>> {
    let Some(mut file) = open_regular(path, flags)? else {
        return Ok(None);
    };
    let mut text = String::new();
    file.read_to_string(&mut text)
        .wrap_err_with(|| format!("reading {}", display_path(path)))?;
    Ok(Some(text))
}

/// What the lock at `path` holds, for the prompt: a link to one will do, and
/// anything that could keep the prompt waiting is an error. `None` if it is
/// missing.
pub(super) fn contents(path: &Path) -> Result<Option<Vec<u8>>> {
    let Some(file) = open_regular(path, rustix::fs::OFlags::empty())? else {
        return Ok(None);
    };
    let mut contents = Vec::new();
    file.take(MAX_LOCK_BYTES + 1)
        .read_to_end(&mut contents)
        .wrap_err_with(|| format!("reading {}", display_path(path)))?;
    ensure!(
        contents.len() as u64 <= MAX_LOCK_BYTES,
        "{} is too large",
        display_path(path)
    );
    Ok(Some(contents))
}

/// Open the regular file at `path` with `flags`, without waiting for the other
/// end of a pipe. `None` if there is nothing.
pub(super) fn open_regular(path: &Path, flags: rustix::fs::OFlags) -> Result<Option<File>> {
    use rustix::{
        fs::{Mode, OFlags, open},
        io::Errno,
    };
    let context = || format!("reading {}", display_path(path));
    let flags = flags | OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = match open(path, flags, Mode::empty()) {
        Ok(file) => File::from(file),
        Err(Errno::NOENT) => return Ok(None),
        Err(Errno::LOOP) => bail!("{} is not a regular file", display_path(path)),
        Err(error) => return Err(io::Error::from(error)).wrap_err_with(context),
    };
    ensure!(
        file.metadata().wrap_err_with(context)?.is_file(),
        "{} is not a regular file",
        display_path(path)
    );
    Ok(Some(file))
}

/// Open `dir` and lock it against other updates until the file is dropped, as
/// `jdix lock` does. Where the filesystem has no such locks, only the check in
/// [publish] is left.
fn hold(dir: &Path) -> Result<File> {
    use rustix::{
        fs::{FlockOperation, flock},
        io::Errno,
    };
    let context = || format!("locking {}", display_path(dir));
    let file = File::open(dir).wrap_err_with(context)?;
    let lock = |operation| {
        loop {
            match flock(&file, operation) {
                Err(Errno::INTR) => {}
                result => return result,
            }
        }
    };
    let locked = match lock(FlockOperation::NonBlockingLockExclusive) {
        Err(Errno::WOULDBLOCK) => {
            status::waiting_for_other_mise(|| lock(FlockOperation::LockExclusive))
        }
        locked => locked,
    };
    match locked {
        Ok(()) | Err(Errno::NOLCK | Errno::OPNOTSUPP) => Ok(file),
        Err(error) => Err(io::Error::from(error)).wrap_err_with(context),
    }
}

/// Replace the lock at `path` with `text`, unless it no longer holds `old`. The
/// new file is complete before it gets the name, so a failure keeps the old
/// one. `dir` is the open directory of `path`, and `current` fails if `text` is
/// out of date.
fn publish(
    dir: &File,
    path: &Path,
    old: Option<&str>,
    text: &str,
    current: impl FnOnce() -> Result<()>,
) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let mode = match path.symlink_metadata() {
        Ok(meta) if meta.is_file() => Some(meta.permissions()),
        Ok(_) => bail!("it is not a regular file"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    ensure!(read(path)?.as_deref() == old, CHANGED);
    let parent = path.parent().ok_or_else(|| err!("it has no directory"))?;
    let mut temp = tempfile::Builder::new()
        .prefix(".flake.lock.")
        // Less the umask, as for any new file.
        .permissions(fs::Permissions::from_mode(0o666))
        .tempfile_in(parent)?;
    if let Some(mode) = mode {
        temp.as_file().set_permissions(mode)?;
    }
    temp.write_all(text.as_bytes())?;
    temp.as_file().sync_all()?;
    // As late as possible, since writing the file takes a while.
    current()?;
    let (held, named) = (dir.metadata()?, parent.metadata()?);
    ensure!(
        (held.dev(), held.ino()) == (named.dev(), named.ino()),
        "its directory was replaced while the inputs were resolved. Run the command again"
    );
    match old {
        Some(old) => replace(temp.into_temp_path(), path, old, text)?,
        None => {
            if let Err(error) = temp.persist_noclobber(path) {
                ensure!(error.error.kind() != io::ErrorKind::AlreadyExists, CHANGED);
                return Err(error.error.into());
            }
        }
    }
    // The new lock is in place, whether or not a crash now could undo that.
    if let Err(error) = dir.sync_all() {
        debug!("syncing the directory of {}: {error}", display_path(path));
    }
    Ok(())
}

const CHANGED: &str = "it changed while the inputs were resolved. Run the command again";

/// Put `new`, which holds `text`, in the place of the lock at `path`, which held
/// `old`. An editor or Git does not take the lock of [hold], so the two files
/// trade places, and what was at `path` is looked at before it is dropped.
///
/// This keeps a file that somebody else put at `path`. It cannot see a write
/// that a program makes later through a descriptor of the old file.
fn replace(new: tempfile::TempPath, path: &Path, old: &str, text: &str) -> Result<()> {
    use rustix::{
        fs::{CWD, RenameFlags, renameat_with},
        io::Errno,
    };
    let swap = || renameat_with(CWD, &*new, CWD, path, RenameFlags::EXCHANGE);
    match swap() {
        Ok(()) => {}
        Err(Errno::NOENT) => bail!(CHANGED),
        Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => {
            return replace_unswapped(new, path, old);
        }
        Err(error) => return Err(io::Error::from(error).into()),
    }
    if holds(&new, old) {
        return Ok(());
    }
    // Somebody else's change goes back to its place.
    if let Err(error) = swap() {
        let kept = display_path(&new);
        new.keep()?;
        bail!(
            "it changed while the inputs were resolved, and that change could not be put back: {}. It is in {kept}, and flake.lock may hold the new lock",
            io::Error::from(error)
        );
    }
    // There can be another change by now, which the swap took out.
    if !holds(&new, text) {
        let kept = display_path(&new);
        new.keep()?;
        bail!(
            "it changed twice while the inputs were resolved. It holds the first change, and the second is in {kept}"
        );
    }
    bail!(CHANGED)
}

/// [replace] on a filesystem where files cannot trade places. A change between
/// the look and the rename is lost. Moving the old lock away first would keep
/// it, but a crash or failure could then leave the project without a lock.
fn replace_unswapped(new: tempfile::TempPath, path: &Path, old: &str) -> Result<()> {
    ensure!(holds(path, old), CHANGED);
    new.persist(path)?;
    Ok(())
}

fn holds(path: &Path, text: &str) -> bool {
    read(path).is_ok_and(|found| found.as_deref() == Some(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lock_is_replaced_without_a_swap() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("flake.lock");
        let put = |old: &str| -> Result<()> {
            let mut new = tempfile::NamedTempFile::new_in(temp.path())?;
            new.write_all(b"new")?;
            replace_unswapped(new.into_temp_path(), &path, old)
        };
        assert!(put("old").is_err());
        assert!(!path.exists());
        fs::write(&path, "edit")?;
        assert!(put("old").is_err());
        assert_eq!(fs::read_to_string(&path)?, "edit");
        put("edit")?;
        assert_eq!(fs::read_to_string(&path)?, "new");
        assert_eq!(fs::read_dir(temp.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn only_the_known_prefixes_leave_an_error() {
        let own = "input 'dep': flake registry lookups";
        assert_eq!(reason(own), own);
        assert_eq!(reason(&format!("unsupported derivation: {own}")), own);
        assert_eq!(reason(&format!("invalid build input: {own}")), own);
    }

    #[test]
    fn a_lock_has_sorted_keys() -> Result<()> {
        let lock = r#"{"version":7,"nodes":{"root":{"inputs":{"b":"b","a":"a"}}},"root":"root"}"#;
        let expected = r#"{
  "nodes": {
    "root": {
      "inputs": {
        "a": "a",
        "b": "b"
      }
    }
  },
  "root": "root",
  "version": 7
}
"#;
        assert_eq!(sorted(lock)?, expected);
        Ok(())
    }

    #[test]
    fn publish_replaces_only_the_lock_it_started_from() -> Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("flake.lock");
        let dir = hold(temp.path())?;
        publish(&dir, &path, None, "one", || Ok(()))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640))?;
        publish(&dir, &path, Some("one"), "two", || Ok(()))?;
        assert_eq!(fs::read_to_string(&path)?, "two");
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o640);
        for old in [None, Some("one")] {
            let error = publish(&dir, &path, old, "three", || Ok(())).unwrap_err();
            assert!(error.to_string().contains("changed"), "{error}");
        }
        assert_eq!(fs::read_to_string(&path)?, "two");

        // A change after the first look, here an edit and a link, stays.
        let swap = |old: &str| -> Result<()> {
            let mut temp = tempfile::NamedTempFile::new_in(temp.path())?;
            temp.write_all(b"three")?;
            replace(temp.into_temp_path(), &path, old, "three")
        };
        assert!(swap("one").is_err());
        assert_eq!(fs::read_to_string(&path)?, "two");
        assert_eq!(fs::read_dir(temp.path())?.count(), 1);

        // A link can lead out of the project, so it is neither followed nor
        // replaced.
        let target = temp.path().join("target");
        fs::rename(&path, &target)?;
        symlink(&target, &path)?;
        assert!(publish(&dir, &path, Some("two"), "three", || Ok(())).is_err());
        assert!(swap("two").is_err());
        assert_eq!(fs::read_link(&path)?, target);
        assert_eq!(fs::read_to_string(&target)?, "two");
        assert_eq!(fs::read_dir(temp.path())?.count(), 2);

        // Nor does a pipe without a writer, or a link to one, block.
        let pipe = temp.path().join("pipe");
        nix::unistd::mkfifo(&pipe, nix::sys::stat::Mode::S_IRWXU)?;
        fs::remove_file(&path)?;
        symlink(&pipe, &path)?;
        for path in [&pipe, &path] {
            let error = read(path).unwrap_err();
            assert!(error.to_string().contains("not a regular file"), "{error}");
        }
        Ok(())
    }
}
