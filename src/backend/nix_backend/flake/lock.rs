//! Create and update a local flake's `flake.lock`. Only `mise nix lock` and
//! `mise nix update` come here: every other flake command reads the lock and
//! leaves the checkout alone. `mise.lock` plays no part.

use super::{ensure_enabled, fetches, open_project, project::Project, quoted};
use crate::config::{Config, Settings, SettingsExt};
use crate::file::display_path;
use eyre::{Result, WrapErr, bail, ensure, eyre};
use jdix_nix_build::{ClosureProfile, FlakeLocker, LocalFlake, LockOutcome, printable_text};
use std::cell::Cell;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub struct LockRequest {
    pub reference: String,
    /// `None` keeps every input that still matches its declaration. An empty
    /// list resolves all of them again, and names only those.
    pub update: Option<Vec<String>>,
    /// Input paths, each with the reference to use instead of its declaration.
    pub overrides: Vec<(String, String)>,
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
    tokio::task::spawn_blocking(move || {
        let (project, output) = open_project(&config, &request.reference, false)?;
        ensure!(
            output.is_empty(),
            "expected a flake directory without #{output}: a lock is for the whole flake"
        );
        lock_project(&project, &request)
    })
    .await?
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
    for (input, reference) in &request.overrides {
        locker = locker.override_input(input, reference);
    }
    let Some(outcome) = resolve(&locker, &source, request.mode).wrap_err_with(|| {
        format!(
            "cannot lock the inputs of the flake in {}",
            display_path(&dir)
        )
    })?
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
        ensure!(
            read(&dir.join("flake.nix"))?.as_deref() == Some(&*declared),
            "flake.nix changed while its inputs were resolved. Run the command again"
        );
        publish(guard, &path, old.as_deref(), &new).wrap_err_with(|| format!("writing {name}"))?;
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
/// download, which an up-to-date lock never does.
fn resolve(
    locker: &FlakeLocker,
    source: &LocalFlake,
    mode: LockMode,
) -> Result<Option<LockOutcome>> {
    let offline = Settings::get().offline();
    let refused = Cell::new(false);
    let mut send = fetches::unlocked();
    let result = locker.resolve_with_source(source, |request| {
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
    });
    match result {
        Err(_) if refused.get() => Ok(None),
        Err(error) => {
            // With every cause, since a failed request names its URL there.
            let text = format!("{:#}", eyre::Report::from(error));
            Err(eyre!(shown(reason(&text))))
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
fn shown(text: &str) -> String {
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
        warn!(
            "{} is not in the Git index, so the flake cannot use it. Run `git -C {} add flake.lock`",
            display_path(dir.join("flake.lock")),
            quoted(&dir.to_string_lossy())
        );
    }
    Ok(())
}

/// The text of `flake.nix` in the snapshot that relative inputs come from.
fn flake_nix(project: &Project, source: &LocalFlake) -> Result<String> {
    let path = project.flake_dir.join("flake.nix");
    let path = path
        .to_str()
        .ok_or_else(|| eyre!("the flake directory must be valid UTF-8"))?;
    let tree = source.source()?;
    let text = std::str::from_utf8(tree.file(path)?).wrap_err("flake.nix is not valid UTF-8")?;
    Ok(text.to_owned())
}

/// Read the lock, which has to be a regular file: a link can lead out of the
/// project, and opening or reading a pipe would wait for its other end.
fn read(path: &Path) -> Result<Option<String>> {
    use rustix::{
        fs::{Mode, OFlags, open},
        io::Errno,
    };
    let context = || format!("reading {}", display_path(path));
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let mut file = match open(path, flags, Mode::empty()) {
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
    let mut text = String::new();
    file.read_to_string(&mut text).wrap_err_with(context)?;
    Ok(Some(text))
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
    loop {
        match flock(&file, FlockOperation::LockExclusive) {
            Ok(()) | Err(Errno::NOLCK | Errno::OPNOTSUPP) => return Ok(file),
            Err(Errno::INTR) => continue,
            Err(error) => return Err(io::Error::from(error)).wrap_err_with(context),
        }
    }
}

/// Replace the lock at `path` with `text`, unless it no longer holds `old`. The
/// new file is complete before it gets the name, so a failure keeps the old
/// one. `dir` is the open directory of `path`.
fn publish(dir: &File, path: &Path, old: Option<&str>, text: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = match path.symlink_metadata() {
        Ok(meta) if meta.is_file() => Some(meta.permissions()),
        Ok(_) => bail!("it is not a regular file"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    ensure!(read(path)?.as_deref() == old, CHANGED);
    let parent = path.parent().ok_or_else(|| eyre!("it has no directory"))?;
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
fn replace(new: tempfile::TempPath, path: &Path, old: &str, text: &str) -> Result<()> {
    use rustix::{
        fs::{CWD, RenameFlags, renameat_with},
        io::Errno,
    };
    let swap = || renameat_with(CWD, &*new, CWD, path, RenameFlags::EXCHANGE);
    match swap() {
        Ok(()) => {}
        Err(Errno::NOENT) => bail!(CHANGED),
        // Not every filesystem can swap.
        Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => {
            return replace_in_steps(new, path, old);
        }
        Err(error) => return Err(io::Error::from(error).into()),
    }
    if holds(&new, old) {
        return Ok(());
    }
    // Somebody else's change goes back to its place.
    if let Err(error) = swap() {
        return Err(keep(new, io::Error::from(error)));
    }
    // There can be another change by now, which the swap took out.
    if !holds(&new, text) {
        return Err(keep(new, "it changed again"));
    }
    bail!(CHANGED)
}

/// [replace] where files cannot trade places. There is no lock for a moment, but
/// no step can overwrite a file that is not known.
fn replace_in_steps(new: tempfile::TempPath, path: &Path, old: &str) -> Result<()> {
    let parent = path.parent().ok_or_else(|| eyre!("it has no directory"))?;
    let aside = tempfile::Builder::new()
        .prefix(".flake.lock.")
        .tempfile_in(parent)?
        .into_temp_path();
    if let Err(error) = fs::rename(path, &aside) {
        ensure!(error.kind() != io::ErrorKind::NotFound, CHANGED);
        return Err(error.into());
    }
    let failure = if holds(&aside, old) {
        match new.persist_noclobber(path) {
            Ok(()) => return Ok(()),
            // Only the lock mise started from is dropped here.
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => bail!(CHANGED),
            Err(error) => error.error.into(),
        }
    } else {
        eyre!(CHANGED)
    };
    match aside.persist_noclobber(path) {
        Ok(()) => Err(failure),
        Err(error) => Err(keep(error.path, error.error)),
    }
}

fn holds(path: &Path, text: &str) -> bool {
    read(path).is_ok_and(|found| found.as_deref() == Some(text))
}

/// Leave a file that could not go back to its place, and say where it is.
fn keep(file: tempfile::TempPath, reason: impl std::fmt::Display) -> eyre::Report {
    let path = file.to_path_buf();
    if let Err(error) = file.keep() {
        return error.into();
    }
    eyre!(
        "it changed while the inputs were resolved. What was there is now in {}: {reason}",
        display_path(path)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_in_steps_overwrites_no_other_file() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("flake.lock");
        let steps = |old: &str| -> Result<()> {
            let mut new = tempfile::NamedTempFile::new_in(temp.path())?;
            new.write_all(b"new")?;
            replace_in_steps(new.into_temp_path(), &path, old)
        };
        assert!(steps("old").is_err());
        assert!(!path.exists());
        fs::write(&path, "edit")?;
        assert!(steps("old").is_err());
        assert_eq!(fs::read_to_string(&path)?, "edit");
        steps("edit")?;
        assert_eq!(fs::read_to_string(&path)?, "new");
        // No other file is left behind, except one that has no place to go.
        assert_eq!(fs::read_dir(temp.path())?.count(), 1);
        let mut other = tempfile::NamedTempFile::new_in(temp.path())?;
        other.write_all(b"other")?;
        let other = other.into_temp_path();
        let kept = other.to_path_buf();
        let error = keep(other, "reason").to_string();
        assert!(error.contains(&display_path(&kept)), "{error}");
        assert_eq!(fs::read_to_string(&kept)?, "other");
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
        publish(&dir, &path, None, "one")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640))?;
        publish(&dir, &path, Some("one"), "two")?;
        assert_eq!(fs::read_to_string(&path)?, "two");
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o640);
        for old in [None, Some("one")] {
            let error = publish(&dir, &path, old, "three").unwrap_err();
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
        assert!(publish(&dir, &path, Some("two"), "three").is_err());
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
