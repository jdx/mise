//! Receipts and original build objects are untrusted cache data. Only an
//! independent pin published by this installation authorizes local replay.
use super::super::{gc, roots};
use super::runtime;
use jdix_nix_build::{EarlierBuilds, FinishedBuilds, LocalBuildReceipt};
use jdx_err::{Result, WrapErr, ensure};
use serde::{Deserialize, Serialize};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const ID: usize = 16;
/// The longest file name that supported filesystems allow.
const NAME_MAX: usize = 255;
/// The extension of the record of which version relocated a retained build.
pub(super) const TRANSFORM: &str = "transform";
/// The extension of the record of which mise made a finished build.
pub(super) const MAKER: &str = "mise";
/// Beside the builds of a root, after the [Origin::selection] of a package or shell that was
/// built again on request. Its builds of mise 2026.12.23 and older are not used any more. They
/// have no [Maker] to remove, and those before 2026.12.22 don't say what they are of.
const REBUILT: &str = "rebuilt";
/// Beside the builds of a root, after [Origin::flake_key]: a random ID that each
/// `mise install --force` in the flake replaces. See [Entry::forced].
const FORCED: &str = "forced";
/// How many finished builds [Entry::finished_before] looks at, as each edit makes one: so many
/// of the same package or shell, and as many others of the project.
const MAX_EARLIER: usize = 8;
/// The folder below mise's data with the flakes that mise writes to build tools.
pub(super) const TOOLS: &str = "nix-tools";
/// Beside the generations of a build: only its result is needed, so [take_inputs] may take the inputs.
const SPENT: &str = ".spent";
/// Beside them once that began. What is left cannot make the build again.
const EMPTIED: &str = ".emptied";
pub(super) const OFFLINE_MISS: &str =
    "missing signed flake build receipt and no independent local build pin in offline mode";

/// How to get rid of a finished build that `pin` refers to, unless `err` says
/// that the system refused to read or write. Then nothing is known to be wrong
/// with that build, and a new one needs the same access. The new one can take what is
/// undamaged from the project's other builds.
pub(super) fn replace_hint(pin: &Path, err: &jdx_err::Report) -> String {
    use nix::errno::Errno::*;
    let refused = err
        .chain()
        .filter_map(|cause| cause.downcast_ref::<io::Error>())
        .filter_map(|cause| cause.raw_os_error().map(nix::errno::Errno::from_raw))
        .any(|errno| {
            matches!(
                errno,
                EACCES | EPERM | EIO | ENOSPC | EDQUOT | EROFS | EMFILE | ENFILE | ENOMEM
            )
        });
    if refused {
        return String::new();
    }
    format!(
        ". To replace it, delete {} and run this again with network access",
        pin.display()
    )
}

// Open the host pin without following links or blocking on special files.
// It names one immutable generation and authenticates the entire receipt.
fn read_pin(path: &Path) -> Result<Option<(String, [u8; 32])>> {
    try_read_pin(path).map_err(|err| {
        let hint = replace_hint(path, &err);
        err.wrap_err(format!(
            "cannot read the record of a finished local build in {}{hint}",
            path.display()
        ))
    })
}

fn try_read_pin(path: &Path) -> Result<Option<(String, [u8; 32])>> {
    let mut file = match File::options()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
    {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.nlink() == 1
            && meta.uid() == nix::unistd::geteuid().as_raw()
            && meta.mode() & 0o077 == 0
            && meta.len() == (ID + 32) as u64,
        "invalid local Nix build pin"
    );
    let mut generation = [0; ID];
    let mut pin = [0; 32];
    file.read_exact(&mut generation)?;
    file.read_exact(&mut pin)?;
    ensure!(
        generation.iter().all(u8::is_ascii_alphanumeric),
        "invalid local Nix generation"
    );
    Ok(Some((String::from_utf8(generation.to_vec())?, pin)))
}

/// Beside the pin of a finished build: which mise made it, and the last sources that it was
/// used for. Older versions don't write it, and would refuse a pin with anything more in it.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Maker {
    /// The build. With another one in the pin, this says nothing.
    id: String,
    version: String,
    source: String,
    /// [Entry::forced]. A mise that knew no such ID left it out.
    #[serde(default)]
    forced: Option<String>,
}

impl Maker {
    fn read(pin: &Path, id: &str) -> Option<Self> {
        let file = File::options()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(pin.with_extension(MAKER));
        let mut bytes = Vec::new();
        file.ok()?.take(4096).read_to_end(&mut bytes).ok()?;
        let maker: Self = serde_json::from_slice(&bytes).ok()?;
        (maker.id == id).then_some(maker)
    }

    fn is_ours(&self) -> bool {
        self.version == env!("CARGO_PKG_VERSION")
    }

    fn write(&self, pin: &Path) -> Result<()> {
        let mut pending = tempfile::NamedTempFile::new_in(pin.parent().unwrap())?;
        serde_json::to_writer(&mut pending, self)?;
        pending.as_file().sync_all()?;
        pending.persist(pin.with_extension(MAKER))?;
        Ok(())
    }
}

/// Note that nothing needs the inputs of the finished build in `generations` any more. The
/// caller still holds the root.
pub(super) fn mark_spent(generations: &Path) -> Result<()> {
    if generations.try_exists()? {
        File::create(generations.join(SPENT))?;
    }
    Ok(())
}

pub(super) fn is_spent(generations: &Path) -> bool {
    generations.join(SPENT).exists()
}

/// Move the compilers, sources and intermediate results of a [spent](mark_spent) build into
/// `trash` under names that start with `prefix`. The caller holds the root exclusively, so
/// no build reads them. What an unfinished build left is not touched.
pub(super) fn take_inputs(
    data: &Path,
    generations: &Path,
    (trash, prefix): (&Path, &str),
) -> Result<Vec<PathBuf>> {
    let key = generations.file_name().unwrap_or_default();
    let mut taken = Vec::new();
    if let Some((id, _)) = read_pin(&data.join("nix-local-pins").join(key))? {
        let work = generations.join(&id);
        roots::private(&work)?;
        // First: from here on this is no longer complete.
        File::create(generations.join(EMPTIED))?;
        gc::sync_dir(generations)?;
        for name in ["store", "builds"] {
            let source = work.join(name);
            let meta = match source.symlink_metadata() {
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                other => other?,
            };
            // Another install makes these folders again. The inode tells them from what an
            // interrupted removal left.
            let target = trash.join(format!("{prefix}{id}-{name}-{}", meta.ino()));
            fs::rename(source, &target)?;
            taken.push(target);
        }
    }
    fs::remove_file(generations.join(SPENT))?;
    Ok(taken)
}

/// What is in `dir`. One that can't be listed is an error of its own, so that the caller can go
/// on with the others.
pub(super) fn entries(dir: &Path) -> io::Result<impl Iterator<Item = io::Result<fs::DirEntry>>> {
    let entries = fs::read_dir(dir)?;
    // Nothing that a test can make causes the real error.
    #[cfg(test)]
    let entries = entries.map(|entry| match entry {
        Ok(entry) if entry.file_name() == "unlistable" => Err(io::Error::other("unlistable")),
        other => other,
    });
    Ok(entries)
}

/// Remove what builds in `local` left behind because mise was killed, which can be gigabytes,
/// and return how many there were, and what failed. The lock of [Entry] shows which builds still have a mise.
/// The caller has checked that `local` itself is a private folder and no link.
pub(super) fn remove_unfinished(
    local: &Path,
    dry_run: bool,
) -> Result<(usize, Vec<jdx_err::Report>)> {
    let (mut count, mut errors) = (0, Vec::new());
    let entries = match entries(local) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok((count, errors)),
        other => other?,
    };
    for entry in entries {
        let found = entry.and_then(|entry| {
            let is_build = entry.file_type()?.is_dir() && is_key(&entry.file_name());
            Ok(is_build.then(|| entry.path()))
        });
        let generations = match found {
            Ok(Some(generations)) => generations,
            Ok(None) => continue,
            Err(err) => {
                errors.push(jdx_err::Report::from(err).wrap_err(format!(
                    "failed to look for unfinished local Nix builds in {}",
                    local.display()
                )));
                continue;
            }
        };
        // One bad folder must not keep the others, or the rest of a cleanup.
        let removed = open_generations(&generations)
            .map_err(jdx_err::Report::from)
            .and_then(|lock| match lock.try_lock() {
                Ok(()) => remove_unfinished_of(&generations, dry_run, &mut errors),
                Err(_) => Ok(0),
            });
        match removed {
            Ok(removed) => count += removed,
            Err(err) => errors.push(err.wrap_err(format!(
                "failed to look for unfinished local Nix builds in {}",
                generations.display()
            ))),
        }
    }
    Ok((count, errors))
}

/// Whether [Entry] gives the folder of a build such a name, which is a SHA-256 in hex.
fn is_key(name: &std::ffi::OsStr) -> bool {
    let name = name.as_encoded_bytes();
    name.len() == 64 && name.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The same for the generations of one build, whose lock the caller holds. One without a
/// receipt never finished, so nothing was ever started from it, and nobody publishes what is in
/// it. On Linux its sandbox ends with mise. On macOS its builder runs on. That works in folders
/// of its own in `/tmp`, which this leaves alone, and only mise would have copied the result here.
fn remove_unfinished_of(
    generations: &Path,
    dry_run: bool,
    errors: &mut Vec<jdx_err::Report>,
) -> Result<usize> {
    let mut count = 0;
    for entry in entries(generations)? {
        let found = entry.and_then(|entry| {
            let name = entry.file_name();
            let name = name.as_encoded_bytes();
            let receipt = entry.path().join("receipt").symlink_metadata();
            let is_unfinished = name.len() == ID
                && name.iter().all(u8::is_ascii_alphanumeric)
                && entry.file_type()?.is_dir()
                && receipt.is_err_and(|err| err.kind() == io::ErrorKind::NotFound);
            Ok(is_unfinished.then(|| entry.path()))
        });
        let build = match found {
            Ok(Some(build)) => build,
            Ok(None) => continue,
            Err(err) => {
                errors.push(jdx_err::Report::from(err).wrap_err(format!(
                    "failed to look for unfinished local Nix builds in {}",
                    generations.display()
                )));
                continue;
            }
        };
        if !dry_run && let Err(err) = crate::file::remove_all(&build) {
            errors.push(err.wrap_err(format!(
                "failed to remove the unfinished local Nix build {}",
                build.display()
            )));
            continue;
        }
        count += 1;
    }
    Ok(count)
}

fn open_generations(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
        .open(path)
}

/// Whether nothing is left, or will be after the next cleanup, that can make the finished
/// build in `generations` again.
pub(super) fn is_only_result(generations: &Path) -> io::Result<bool> {
    Ok(generations.join(SPENT).try_exists()? || generations.join(EMPTIED).try_exists()?)
}

/// Forget a finished build whose inputs are gone, so that the next one starts from scratch.
/// Returns whether it was one.
pub(super) fn forget_emptied(pin: &Path, generations: &Path) -> Result<bool> {
    if !generations.join(EMPTIED).try_exists()? {
        return Ok(false);
    }
    // The pin first, so that it never names a build that is gone. The mark goes
    // last: if this is interrupted, the next one deletes the rest.
    if read_pin(pin)?.is_some() {
        fs::remove_file(pin)?;
        // Without the pin it says nothing.
        let _ = fs::remove_file(pin.with_extension(MAKER));
        gc::sync_dir(pin.parent().unwrap())?;
    }
    for entry in fs::read_dir(generations)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.as_encoded_bytes();
        if name.len() == ID
            && name.iter().all(u8::is_ascii_alphanumeric)
            && entry.file_type()?.is_dir()
        {
            crate::file::remove_all(entry.path())?;
        }
    }
    fs::remove_file(generations.join(EMPTIED))?;
    Ok(true)
}

// TempDir alone may leave read-only Nix store trees behind on failure.
pub(super) struct Staged {
    path: PathBuf,
    keep: bool,
}

impl Staged {
    pub(super) fn disable_cleanup(&mut self, disable: bool) {
        self.keep = disable;
    }

    pub(super) fn keep(mut self) -> PathBuf {
        self.keep = true;
        std::mem::take(&mut self.path)
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if self.keep || self.path.as_os_str().is_empty() {
            return;
        }
        if let Err(err) = crate::file::remove_all(&self.path) {
            warn!(
                "failed to remove staged local Nix generation {}: {err}",
                self.path.display()
            );
        }
    }
}

/// Whether `name` is one of a generation.
pub(super) fn is_id(name: &str) -> bool {
    name.len() == ID && name.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// The generation that `pin` names, if there is a pin.
pub(super) fn pinned_generation(pin: &Path) -> Result<Option<String>> {
    Ok(read_pin(pin)?.map(|(id, _)| id))
}

/// Whether the folder `dir`, which was on the disk `device`, is there, so that what is missing
/// in it was deleted. Without its disk it is gone too, or an empty mount point. The number of a
/// disk can change with a restart, so another number alone says nothing.
pub(super) fn is_there(dir: &Path, device: Option<u64>) -> bool {
    dir.metadata().is_ok_and(|meta| {
        meta.is_dir()
            && (Some(meta.dev()) == device
                || fs::read_dir(dir).is_ok_and(|mut entries| matches!(entries.next(), Some(Ok(_)))))
    })
}

/// Whether `path`, which was on the disk `device`, was certainly deleted, moved or renamed. Its
/// disk may only be missing for now, unless what is left of the folders around it is on it. The
/// number of a disk can change with a restart. Then this can't be told, as with any error. An
/// equal number is no full proof either: what was missing can be a folder of the same disk that
/// was mounted there, or two disks can have swapped their numbers. What goes can be made again.
pub(super) fn is_deleted(path: &Path, device: Option<u64>) -> bool {
    let is_not_found = |err: &io::Error| err.kind() == io::ErrorKind::NotFound;
    let is_missing = || path.symlink_metadata().is_err_and(|err| is_not_found(&err));
    if device.is_none() || !path.is_absolute() || !is_missing() {
        return false;
    }
    let mut around = path.ancestors().skip(1).map(Path::metadata);
    match around.find(|meta| !meta.as_ref().is_err_and(is_not_found)) {
        // Again, as the disk can have come back in between.
        Some(Ok(left)) => Some(left.dev()) == device && is_missing(),
        _ => false,
    }
}

/// What a local build was made from, for its cleanup only. The time of the file is that of
/// the last use. See [super::output::builds]. It has a path of this computer, so nothing
/// else may take it over, such as a lock or a receipt.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Origin {
    /// The same for every build of one package or shell in one project.
    pub(super) selection: String,
    /// The project's sources, of which every edit makes others.
    pub(super) source: String,
    /// The folder of the project. An OsString, unlike a path, is stored even if not UTF-8.
    project: OsString,
    /// The disk it is on, if known.
    device: Option<u64>,
    /// The folder of the flake below `project`.
    flake: OsString,
    /// What people call this package or shell.
    name: String,
    /// The store path that a package builds, of which its outputs are copies.
    pub(super) output: Option<String>,
}

impl Origin {
    pub(super) const FILE: &str = ".origin.json";

    /// `selection` tells this package or shell from others of the flake in the folder
    /// `flake_dir` of `project`. `name` is its part that people know.
    pub(super) fn new(
        (project, flake_dir): (&Path, &[u8]),
        source: &str,
        name: &str,
        selection: impl Serialize,
    ) -> Result<Self> {
        use sha2::{Digest, Sha256};
        let path = project.as_os_str().as_encoded_bytes();
        let selection = Sha256::digest(serde_json::to_vec(&(path, flake_dir, name, selection))?);
        Ok(Self {
            selection: hex::encode(selection),
            source: source.to_owned(),
            project: project.as_os_str().to_owned(),
            device: project.metadata().ok().map(|meta| meta.dev()),
            flake: OsStr::from_bytes(flake_dir).to_owned(),
            name: name.to_owned(),
            output: None,
        })
    }

    /// Where [REBUILT] is, with `local` as the folder of all builds.
    fn rebuilt(&self, local: &Path) -> PathBuf {
        local.join(&self.selection).with_extension(REBUILT)
    }

    /// Whether [Entry::retire_others] was called for this package or shell in `root`.
    pub(super) fn is_rebuilt(&self, root: &Path) -> io::Result<bool> {
        self.rebuilt(&root.join("runtime/local")).try_exists()
    }

    pub(super) fn with_output(mut self, output: String) -> Self {
        self.output = Some(output);
        self
    }

    /// The same for all packages and shells of one flake in one project.
    fn flake_key(&self) -> String {
        use sha2::{Digest, Sha256};
        let project = self.project.as_encoded_bytes();
        let mut hash = Sha256::new_with_prefix((project.len() as u64).to_le_bytes());
        hash.update(project);
        hash.update(self.flake.as_encoded_bytes());
        hex::encode(hash.finalize())
    }

    /// Where [FORCED] is, with `local` as the folder of all builds.
    fn forced(&self, local: &Path) -> PathBuf {
        local.join(self.flake_key()).with_extension(FORCED)
    }

    /// Whether mise built this for a `nix:` tool, with a flake that nobody else uses.
    pub(super) fn is_tool(&self, data: &Path) -> bool {
        Path::new(&self.project).parent() == Some(&data.join(TOOLS))
    }

    /// Whether the project's folder was deleted, moved or renamed. If its disk may only be
    /// missing for now, it is not.
    pub(super) fn is_gone(&self) -> bool {
        is_deleted(Path::new(&self.project), self.device)
    }

    /// Whether the project's folder isn't there, for whatever reason.
    pub(super) fn is_missing(&self) -> bool {
        let meta = Path::new(&self.project).symlink_metadata();
        meta.is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
    }

    /// `None` without a record, as mise 2026.12.21 and older made none. A damaged one is an error.
    pub(super) fn read(generations: &Path) -> Result<Option<(Self, SystemTime)>> {
        let path = generations.join(Self::FILE);
        Self::try_read(&path).wrap_err_with(|| {
            format!(
                "can't read what a local build was made from in {}, so the build stays. If the \
                 file is damaged, delete it. The next use of the build writes it again",
                path.display()
            )
        })
    }

    fn try_read(path: &Path) -> Result<Option<(Self, SystemTime)>> {
        let mut file = match File::options()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(path)
        {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        let meta = file.metadata()?;
        ensure!(meta.is_file(), "not a file");
        let mut bytes = Vec::new();
        (&mut file).take(64 * 1024).read_to_end(&mut bytes)?;
        Ok(Some((serde_json::from_slice(&bytes)?, meta.modified()?)))
    }

    /// Note that the build in `generations` is used, without opening it. Only once a day,
    /// as this can be before every command.
    pub(super) fn note_use(generations: &Path) -> io::Result<()> {
        let file = File::options()
            .write(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(generations.join(Self::FILE))?;
        let meta = file.metadata()?;
        // The age of a time in the future is an error. Such a build stays anyway.
        let is_old = (meta.modified()?.elapsed())
            .is_ok_and(|age| age > std::time::Duration::from_secs(24 * 60 * 60));
        if meta.is_file() && is_old {
            file.set_modified(SystemTime::now())?;
        }
        Ok(())
    }

    // Replacing the file also notes the use.
    pub(super) fn write(&self, generations: &Path) -> Result<()> {
        let temp = tempfile::NamedTempFile::new_in(generations)?;
        serde_json::to_writer(&temp, self)?;
        temp.persist(generations.join(Self::FILE))?;
        Ok(())
    }
}

impl std::fmt::Display for Origin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let flake = Path::new(&self.project).join(&self.flake);
        // Without the slash that joining an empty path adds.
        let flake = flake.components().collect::<PathBuf>();
        write!(f, "{}#{}", flake.display(), self.name)
    }
}

pub(super) struct Entry {
    _lock: File,
    generations: PathBuf,
    pin: PathBuf,
    origin: Option<Origin>,
    /// The ID of the last `mise install --force` in the flake when this build began, or `None`
    /// if there was none. Builds are only taken from others with the same one: with another,
    /// a build is older, or ran at the same time and can have taken from an older one.
    forced: Option<String>,
}

/// What is in [FORCED] at `path`. If that can't be read, an ID that no other build has.
fn read_forced(path: &Path) -> Option<String> {
    let read = || -> Result<Option<String>> {
        let file = match File::options()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(path)
        {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        let mut id = String::new();
        file.take(ID as u64 + 1).read_to_string(&mut id)?;
        ensure!(is_id(&id), "not an ID");
        Ok(Some(id))
    };
    read().unwrap_or_else(|err| {
        debug!(
            "sharing no builds, as {} is damaged: {err:#}",
            path.display()
        );
        Some(crate::rand::random_string(ID))
    })
}

/// What a new build can take from finished ones instead of downloading or building it.
#[derive(Default)]
pub(super) struct Reusable {
    /// Every byte is compared with the pinned hash.
    pub(super) downloads: EarlierBuilds,
    /// Every byte is compared with the hash in the authenticated receipt. Only builds that this
    /// version of mise made since the last `mise install --force`.
    pub(super) finished: FinishedBuilds,
}

/// A finished build of the same project, maybe of other derivations.
pub(super) struct Earlier {
    /// Authenticated by its pin. It has the hash of every output.
    pub(super) receipt: LocalBuildReceipt,
    /// Where the outputs are. They have to be checked against the receipt.
    pub(super) builds: PathBuf,
    /// Whether this version of mise made it, and since the last `mise install --force`.
    pub(super) is_ours: bool,
}

/// A build prefix kept for reuse by later builds of the same output.
#[derive(Debug, PartialEq)]
pub(super) struct RetainedBuild {
    pub(super) id: String,
    pub(super) digest: [u8; 32],
    /// The output's name in the prefix, when relocation had to shorten it.
    /// Otherwise it has its store name.
    pub(super) alias: Option<String>,
    /// The [jdix_relocate::TRANSFORM_VERSION] that made the prefix. `None` if
    /// a mise that did not record it did.
    pub(super) transform: Option<u32>,
}

fn is_alias(name: &str) -> bool {
    (1..=NAME_MAX).contains(&name.len())
        && !matches!(name, "." | "..")
        && !name.bytes().any(|b| b == b'/' || b == 0)
}

impl Entry {
    pub(super) fn lock(
        data: &Path,
        project: &Path,
        root: &Path,
        digest: [u8; 32],
        offline_miss: Option<&str>,
    ) -> Result<Self> {
        let data = data.canonicalize()?;
        let pins = data.join("nix-local-pins");
        if let Some(message) = offline_miss
            && pins
                .symlink_metadata()
                .is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
        {
            jdx_err::bail!("{message}");
        }
        let meta = data.metadata()?;
        ensure!(
            meta.uid() == nix::unistd::geteuid().as_raw() && meta.mode() & 0o022 == 0,
            "insecure mise data directory for local build pins"
        );
        ensure!(
            !pins.starts_with(root)
                && !root.starts_with(&pins)
                && !pins.starts_with(project)
                && !project.starts_with(&pins),
            "local build pins must be outside the project and Nix root"
        );
        runtime::private_dir(&pins)?;
        // Retry these syncs even when a previous writer left visible directories.
        // Establish both independent parent chains before publishing a pin.
        gc::sync_dir(&data)?;
        let key = hex::encode(digest);
        let local = root.join("runtime/local");
        runtime::private_dir(&local)?;
        let generations = local.join(&key);
        runtime::private_dir(&generations)?;
        gc::sync_dir(&local)?;
        gc::sync_dir(&root.join("runtime"))?;
        gc::sync_dir(root)?;
        // The shared runtime lease covers the complete operation. Serialize
        // this selection only, without holding the signed cache writer lock.
        let lock = open_generations(&generations)?;
        lock.lock()?;
        Ok(Entry {
            _lock: lock,
            generations,
            pin: pins.join(key),
            origin: None,
            forced: None,
        })
    }

    /// Let cleanup remove this build once one from other sources replaced it, and other builds
    /// of the project take from it.
    pub(super) fn with_origin(mut self, origin: Origin) -> Self {
        // Now, before anything looks for earlier builds.
        let local = self.generations.parent();
        self.forced = local.and_then(|local| read_forced(&origin.forced(local)));
        self.origin = Some(origin);
        self
    }

    /// Whether the finished build can be used for the project's sources `source`, which its
    /// derivations don't depend on. An edit takes only what this version of mise built, so
    /// that a new one builds with its own sandbox again. Without a record of that, as after a
    /// kill in [Self::publish], the build is not used. The build itself still has to be
    /// checked.
    pub(super) fn is_for(&self, source: &str) -> Result<bool> {
        let Some((id, _)) = read_pin(&self.pin)? else {
            return Ok(false);
        };
        let maker = Maker::read(&self.pin, &id);
        Ok(maker.is_some_and(|maker| maker.is_ours() || maker.source == source))
    }

    /// Note that the finished build, which [Self::is_for] these sources, was right for them.
    /// So a later version of mise can use it until the next edit.
    pub(super) fn note_source(&self, source: &str) -> Result<()> {
        let Some((id, _)) = read_pin(&self.pin)? else {
            return Ok(());
        };
        match Maker::read(&self.pin, &id) {
            Some(maker) if maker.source != source => Maker {
                source: source.to_owned(),
                ..maker
            }
            .write(&self.pin),
            _ => Ok(()),
        }
    }

    /// The folders of all builds in this root that `is_wanted` for the origin of this one, and
    /// their origins, the last used first. One whose record can't be read is left out.
    fn builds_where(&self, is_wanted: impl Fn(&Origin, &Origin) -> bool) -> Vec<(Origin, PathBuf)> {
        let (Some(origin), Some(local)) = (&self.origin, self.generations.parent()) else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for entry in entries(local).into_iter().flatten().flatten() {
            let dir = entry.path();
            if !is_key(&entry.file_name()) {
                continue;
            }
            match Origin::read(&dir) {
                Ok(Some((other, used))) if is_wanted(origin, &other) => {
                    found.push((used, dir, other));
                }
                Ok(_) => {}
                Err(err) => debug!("not looking at a finished build: {err:#}"),
            }
        }
        found.sort_by(|a, b| (b.0, &b.1).cmp(&(a.0, &a.1)));
        found
            .into_iter()
            .map(|(_, dir, origin)| (origin, dir))
            .collect()
    }

    /// Everything of this shell is built again, so let the project's other states, such as the
    /// one before an edit, not use what was built for them before. This removes only the record
    /// that [Self::is_for] needs, and makes the mark for builds without one. The builds stay
    /// for whatever runs from them, and an install that is running has read the record, or
    /// makes a new one.
    ///
    /// Nor may anything of the flake take from builds that began before now, which
    /// [Self::forced] shows. The other packages and shells keep their own finished builds.
    pub(super) fn retire_others(&mut self) -> Result<()> {
        if let (Some(origin), Some(local)) = (&self.origin, self.generations.parent()) {
            let id = crate::rand::random_string(ID);
            let forced = origin.forced(local);
            let write = || -> Result<()> {
                let mut pending = tempfile::NamedTempFile::new_in(local)?;
                pending.write_all(id.as_bytes())?;
                pending.as_file().sync_all()?;
                pending.persist(&forced)?;
                Ok(())
            };
            write().wrap_err_with(|| format!("could not write {}", forced.display()))?;
            self.forced = Some(id);
            let mark = origin.rebuilt(local);
            File::create(&mark)
                .map_err(jdx_err::Report::from)
                .and_then(|_| gc::sync_dir(local))
                .wrap_err_with(|| format!("could not write {}", mark.display()))?;
        }
        for (_, dir) in self.builds_where(|own, other| own.selection == other.selection) {
            if dir == self.generations {
                continue;
            }
            let pin = self.pin.with_file_name(dir.file_name().unwrap_or_default());
            let maker = pin.with_extension(MAKER);
            match fs::remove_file(&maker) {
                Err(err) if err.kind() != io::ErrorKind::NotFound => {
                    return Err(err).wrap_err_with(|| {
                        format!(
                            "could not delete {}, a record of an earlier build",
                            maker.display()
                        )
                    });
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// What the project's finished builds have. The caller holds the root, so that no cleanup
    /// removes them.
    pub(super) fn reusable(&self) -> Reusable {
        let earlier = self.finished_before();
        let places = || earlier.iter().map(|earlier| earlier.builds.clone());
        let mut finished = FinishedBuilds::default();
        for earlier in earlier.iter().filter(|earlier| earlier.is_ours) {
            finished.add(&earlier.receipt, &earlier.builds);
        }
        Reusable {
            downloads: EarlierBuilds::new(places()).with_finished(places()),
            finished,
        }
    }

    /// The finished builds of the same package or shell in this root, the last used first, and
    /// then those of the project's other packages and shells, which can have derivations in
    /// common with it. Never those of another project, as only the hash of a download would then
    /// decide who gets it. One that can't be read is left out: then more has to be built.
    fn finished_before(&self) -> Vec<Earlier> {
        let own = self.builds_where(|own, other| own.selection == other.selection);
        let others = self.builds_where(|own, other| {
            own.selection != other.selection && own.flake_key() == other.flake_key()
        });
        // The newest of each before an older one of any.
        let mut seen = std::collections::BTreeMap::<String, usize>::new();
        let mut ranked = Vec::new();
        for build in others {
            let rank = seen.entry(build.0.selection.clone()).or_default();
            ranked.push((*rank, build));
            *rank += 1;
        }
        ranked.sort_by_key(|(rank, _)| *rank);
        let others = ranked.into_iter().map(|(_, build)| build).collect();
        let read = |dir: PathBuf| match self.read_earlier(&dir) {
            Ok(earlier) => earlier,
            Err(err) => {
                debug!(
                    "not reusing the finished build in {}: {err:#}",
                    dir.display()
                );
                None
            }
        };
        let read_all = |found: Vec<(Origin, PathBuf)>| {
            let builds = found.into_iter().filter_map(|(_, dir)| read(dir));
            builds.take(MAX_EARLIER).collect::<Vec<_>>()
        };
        let mut earlier = read_all(own);
        earlier.extend(read_all(others));
        earlier
    }

    fn read_earlier(&self, generations: &Path) -> Result<Option<Earlier>> {
        roots::private(generations)?;
        let key = generations.file_name().unwrap_or_default();
        let pin = self.pin.with_file_name(key);
        // Of an only result, the builds are gone.
        let Some((id, digest)) = read_pin(&pin)?.filter(|_| !is_spent(generations)) else {
            return Ok(None);
        };
        if generations.join(EMPTIED).try_exists()? {
            return Ok(None);
        }
        let work = generations.join(&id);
        let builds = work.join("builds");
        roots::private(&work)?;
        roots::private(&builds)?;
        // The cleanup takes a read of the receipt for a use of the build, and this is none.
        let receipt = work.join("receipt");
        let meta = receipt.symlink_metadata()?;
        ensure!(meta.is_file(), "{} is not a file", receipt.display());
        let opened = LocalBuildReceipt::open(&receipt, digest);
        File::open(&receipt)?.set_times(fs::FileTimes::new().set_accessed(meta.accessed()?))?;
        Ok(Some(Earlier {
            receipt: opened?,
            builds,
            is_ours: Maker::read(&pin, &id)
                .is_some_and(|maker| maker.is_ours() && maker.forced == self.forced),
        }))
    }

    /// Note that this build is used now. Without a record it is merely never cleaned up.
    fn note_use(&self) {
        if let Some(origin) = &self.origin
            && let Err(err) = origin.write(&self.generations)
        {
            debug!(
                "not recording use of {}: {err:#}",
                self.generations.display()
            );
        }
    }

    /// Whether this installation pinned a local build for `digest`. A
    /// cheap check, without the lock: [Entry::existing] verifies the pin.
    pub(super) fn pinned(data: &Path, digest: [u8; 32]) -> Result<bool> {
        let data = match data.canonicalize() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            other => other?,
        };
        let pin = data.join("nix-local-pins").join(hex::encode(digest));
        Ok(read_pin(&pin)?.is_some())
    }

    /// [replace_hint] for the build that this entry pins.
    pub(super) fn rebuild_hint(&self, err: &jdx_err::Report) -> String {
        replace_hint(&self.pin, err)
    }

    pub(super) fn existing(&self) -> Result<Option<(LocalBuildReceipt, PathBuf, PathBuf)>> {
        self.existing_with(|err| replace_hint(&self.pin, err))
    }

    /// [Self::existing] for a caller that can build again itself.
    pub(super) fn existing_or_not(&self) -> Result<Option<(LocalBuildReceipt, PathBuf, PathBuf)>> {
        self.existing_with(|_| String::new())
    }

    fn existing_with(
        &self,
        hint: impl Fn(&jdx_err::Report) -> String,
    ) -> Result<Option<(LocalBuildReceipt, PathBuf, PathBuf)>> {
        let Some((id, pin)) = read_pin(&self.pin)? else {
            return Ok(None);
        };
        // A previous commit may have made the pin visible before its sync failed.
        gc::sync_dir(self.pin.parent().unwrap())?;
        self.note_use();
        let work = self.generations.join(id);
        self.open(&work, pin).map(Some).map_err(|err| {
            let hint = hint(&err);
            err.wrap_err(format!(
                "cannot use the finished local build in {}{hint}",
                work.display()
            ))
        })
    }

    fn open(&self, work: &Path, pin: [u8; 32]) -> Result<(LocalBuildReceipt, PathBuf, PathBuf)> {
        roots::private(work)?;
        let store = work.join("store");
        let builds = work.join("builds");
        if self.is_emptied()? {
            runtime::private_dir(&store)?;
            runtime::private_dir(&builds)?;
        }
        roots::private(&store)?;
        roots::private(&builds)?;
        let receipt = LocalBuildReceipt::open(&work.join("receipt"), pin)?;
        Ok((receipt, store, builds))
    }

    /// Whether only the relocated copy of the finished build is left.
    pub(super) fn is_emptied(&self) -> Result<bool> {
        Ok(self.generations.join(EMPTIED).try_exists()?)
    }

    /// Before a use that needs more than the relocated copy.
    pub(super) fn need_inputs(&self, offline: bool) -> Result<()> {
        ensure!(!offline || !self.is_emptied()?, OFFLINE_MISS);
        forget_emptied(&self.pin, &self.generations).map(drop)
    }

    pub(super) fn stage(&self) -> Result<(Staged, PathBuf, PathBuf)> {
        // Before this one needs the space. A failure must not stop it.
        let mut errors = Vec::new();
        let removed = remove_unfinished_of(&self.generations, false, &mut errors)
            .and_then(|_| remove_unfinished(self.generations.parent().unwrap(), false));
        match removed {
            Ok((_, others)) => errors.extend(others),
            Err(err) => errors.push(err),
        }
        for err in errors {
            debug!("not removing unfinished local Nix builds: {err:#}");
        }
        let dir = tempfile::Builder::new()
            .prefix("")
            .rand_bytes(ID)
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&self.generations)?;
        let work = Staged {
            path: dir.keep(),
            keep: false,
        };
        let store = work.path.join("store");
        let builds = work.path.join("builds");
        runtime::private_dir(&store)?;
        runtime::private_dir(&builds)?;

        Ok((work, store, builds))
    }

    /// With `replace`, another finished build can have been there.
    pub(super) fn publish(
        &self,
        work: &Path,
        receipt: &LocalBuildReceipt,
        replace: bool,
    ) -> Result<()> {
        self.note_use();
        let pin = receipt.publish(&work.join("receipt"))?;
        gc::sync_dir(&self.generations)?;
        let parent = self.pin.parent().unwrap();
        let id = work.file_name().unwrap();
        // First, as it says nothing until the pin names the same build.
        if let Some(origin) = &self.origin {
            let maker = Maker {
                id: id.to_string_lossy().into_owned(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                source: origin.source.clone(),
                forced: self.forced.clone(),
            };
            maker.write(&self.pin)?;
        }
        let mut pending = tempfile::NamedTempFile::new_in(parent)?;
        pending.write_all(id.as_encoded_bytes())?;
        pending.write_all(&pin)?;
        pending.as_file().sync_all()?;
        if replace {
            pending.persist(&self.pin)?;
        } else {
            pending.persist_noclobber(&self.pin)?;
        }
        gc::sync_dir(parent)?;
        Ok(())
    }

    fn build_pin_path(&self) -> PathBuf {
        let mut name = self.pin.file_name().unwrap().to_os_string();
        name.push(".build");
        self.pin.with_file_name(name)
    }

    /// What refers to the finished build. Without it, the next one starts anew.
    pub(super) fn pin(&self) -> &Path {
        &self.pin
    }

    /// Whether the pin of the retained build may name the prefix `id`, also
    /// after publishing it failed.
    pub(super) fn may_retain(&self, id: &str) -> bool {
        match self.retained_build() {
            Ok(build) => build.is_some_and(|build| build.id == id),
            Err(_) => true,
        }
    }

    /// Beside the pin of the retained build, which older versions of mise read
    /// and would refuse with anything more in it: the digest in that pin and
    /// the version that made the tree. Without a match, an older mise has
    /// replaced the pin since.
    fn transform_path(&self) -> PathBuf {
        self.build_pin_path().with_extension(TRANSFORM)
    }

    /// The version that made the tree with `digest`, if that is recorded.
    fn transform(&self, digest: &[u8; 32]) -> Option<u32> {
        let record = File::options()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(self.transform_path());
        let mut bytes = Vec::new();
        // One byte more than it has, to notice a longer one.
        record.ok()?.take(32 + 4 + 1).read_to_end(&mut bytes).ok()?;
        let version = bytes.strip_prefix(digest)?;
        Some(u32::from_le_bytes(version.try_into().ok()?))
    }

    /// Read the pinned retained build prefix for this local build, if one was
    /// published.
    pub(super) fn retained_build(&self) -> Result<Option<RetainedBuild>> {
        let path = self.build_pin_path();
        let mut file = match File::options()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(&path)
        {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        let meta = file.metadata()?;
        let fixed = (roots::ID_LEN + 32) as u64;
        ensure!(
            meta.is_file()
                && meta.nlink() == 1
                && meta.uid() == nix::unistd::geteuid().as_raw()
                && meta.mode() & 0o077 == 0
                && (fixed..=fixed + NAME_MAX as u64).contains(&meta.len()),
            "invalid local Nix build prefix pin"
        );
        let mut id = [0; roots::ID_LEN];
        let mut digest = [0; 32];
        file.read_exact(&mut id)?;
        file.read_exact(&mut digest)?;
        let mut alias = String::new();
        file.take(NAME_MAX as u64 + 1).read_to_string(&mut alias)?;
        ensure!(
            id.iter().all(u8::is_ascii_alphanumeric),
            "invalid local Nix build prefix reservation"
        );
        ensure!(
            alias.is_empty() || is_alias(&alias),
            "invalid local Nix build output name"
        );
        Ok(Some(RetainedBuild {
            id: String::from_utf8(id.to_vec())?,
            digest,
            alias: Some(alias).filter(|alias| !alias.is_empty()),
            transform: self.transform(&digest),
        }))
    }

    /// Atomically record the retained build prefix and its verified tree digest
    /// so repeated local builds/replays reuse it instead of exhausting prefixes.
    /// Without an alias the pin is one that older versions of mise can read.
    pub(super) fn publish_retained_build(&self, build: &RetainedBuild) -> Result<()> {
        let RetainedBuild {
            id,
            digest,
            alias,
            transform,
        } = build;
        ensure!(
            id.len() == roots::ID_LEN && id.bytes().all(|b| b.is_ascii_alphanumeric()),
            "invalid local Nix build prefix reservation"
        );
        ensure!(
            alias.as_deref().is_none_or(is_alias),
            "invalid local Nix build output name"
        );
        let parent = self.pin.parent().unwrap();
        // First, as it says nothing until the pin has the same digest.
        if let Some(version) = transform {
            let mut pending = tempfile::NamedTempFile::new_in(parent)?;
            pending.write_all(digest)?;
            pending.write_all(&version.to_le_bytes())?;
            pending.as_file().sync_all()?;
            let path = self.transform_path();
            pending
                .persist(&path)
                .wrap_err_with(|| format!("could not write {}", path.display()))?;
        }
        let mut pending = tempfile::NamedTempFile::new_in(parent)?;
        fs::set_permissions(pending.path(), fs::Permissions::from_mode(0o600))?;
        pending.write_all(id.as_bytes())?;
        pending.write_all(digest)?;
        pending.write_all(alias.as_deref().unwrap_or_default().as_bytes())?;
        pending.as_file().sync_all()?;
        pending.persist(self.build_pin_path())?;
        gc::sync_dir(parent)?;
        Ok(())
    }
}

/// Deterministic SHA-256 digest of a relocated build prefix tree (`<id>/r`),
/// hashing relative paths, file types, modes, symlink targets, and file bytes
/// without following symlinks.
pub(super) fn hash_prefix_tree(root: &Path) -> Result<[u8; 32]> {
    use sha2::{Digest, Sha256};

    fn walk(base: &Path, dir: &Path, hasher: &mut Sha256) -> Result<()> {
        let mut entries = fs::read_dir(dir)?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        entries.sort();
        for name in entries {
            let path = dir.join(&name);
            let rel = path.strip_prefix(base)?;
            let meta = fs::symlink_metadata(&path)?;
            let ft = meta.file_type();
            hasher.update(rel.as_os_str().as_encoded_bytes());
            hasher.update([0]);
            if ft.is_dir() {
                hasher.update(b"D");
                hasher.update((meta.mode() & 0o7777).to_le_bytes());
                walk(base, &path, hasher)?;
            } else if ft.is_symlink() {
                hasher.update(b"L");
                let target = fs::read_link(&path)?;
                let target_bytes = target.as_os_str().as_encoded_bytes();
                hasher.update((target_bytes.len() as u64).to_le_bytes());
                hasher.update(target_bytes);
            } else if ft.is_file() {
                hasher.update(b"F");
                hasher.update((meta.mode() & 0o7777).to_le_bytes());
                let mut file = File::options()
                    .read(true)
                    .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
                    .open(&path)?;
                let mut buf = [0u8; 16 * 1024];
                let mut total = 0u64;
                loop {
                    let n = file.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    total += n as u64;
                    hasher.update(&buf[..n]);
                }
                hasher.update(total.to_le_bytes());
            } else {
                jdx_err::bail!(
                    "unexpected non-regular entry in retained build prefix at {}",
                    path.display()
                );
            }
        }
        Ok(())
    }

    let mut hasher = Sha256::new();
    hasher.update(b"mise-local-build-tree-v1\0");
    walk(root, root, &mut hasher)?;
    Ok(hasher.finalize().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn pin_must_be_a_private_regular_file_and_name_one_generation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pin = dir.path().join("pin");
        assert!(read_pin(&pin)?.is_none());
        let mut bytes = [b'a'; ID + 32];
        fs::write(&pin, bytes)?;
        fs::set_permissions(&pin, fs::Permissions::from_mode(0o600))?;
        assert_eq!(read_pin(&pin)?, Some(("a".repeat(ID), [b'a'; 32])));
        let alias = dir.path().join("alias");
        symlink(&pin, &alias)?;
        assert!(read_pin(&alias).is_err());
        fs::remove_file(&alias)?;
        fs::hard_link(&pin, &alias)?;
        assert!(read_pin(&pin).is_err());
        fs::remove_file(&alias)?;
        bytes[0] = b'/';
        fs::write(&pin, bytes)?;
        assert!(read_pin(&pin).is_err());
        fs::write(&pin, "short")?;
        assert!(read_pin(&pin).is_err());
        Ok(())
    }

    #[test]
    fn a_finished_build_that_cannot_be_used_is_named() -> Result<()> {
        let tmp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let dir = tmp.path().canonicalize()?;
        let entry = Entry {
            _lock: File::open(&dir)?,
            generations: dir.clone(),
            pin: dir.join("key"),
            origin: None,
            forced: None,
        };
        let pin = |bytes: &[u8]| -> Result<()> {
            fs::write(&entry.pin, bytes)?;
            Ok(fs::set_permissions(
                &entry.pin,
                fs::Permissions::from_mode(0o600),
            )?)
        };
        let error = || format!("{:#}", entry.existing().err().unwrap());
        let hint = format!("To replace it, delete {}", entry.pin.display());
        pin(&[b'a'; ID + 32])?;
        let work = dir.join("a".repeat(ID));
        let build = format!("the finished local build in {}", work.display());
        let named = |cause: &str| {
            let err = error();
            assert!(err.contains(&build) && err.contains(&hint), "{err}");
            assert!(err.ends_with(cause), "{err}");
        };
        // The whole folder, the receipt, and one that is not the pinned one.
        named("No such file or directory (os error 2)");
        for name in ["store", "builds"] {
            runtime::private_dir(&work)?;
            runtime::private_dir(&work.join(name))?;
        }
        named("No such file or directory (os error 2)");
        let receipt = work.join("receipt");
        fs::write(&receipt, "{}")?;
        named("local build receipt digest mismatch");
        // Deleting anything doesn't help here.
        fs::set_permissions(&receipt, fs::Permissions::from_mode(0o000))?;
        if File::open(&receipt).is_err() {
            let err = error();
            assert!(err.contains(&build) && !err.contains("delete"), "{err}");
        }
        pin(b"short")?;
        let err = error();
        assert!(
            err.contains(&hint) && err.ends_with("Nix build pin"),
            "{err}"
        );
        Ok(())
    }

    #[test]
    fn forgetting_an_emptied_build_continues_after_an_interruption() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let generations = dir.path().join("generations");
        let work = generations.join("a".repeat(ID));
        let pin = dir.path().join("key");
        let setup = |with_pin: bool| -> Result<()> {
            fs::create_dir_all(&work)?;
            fs::write(work.join("receipt"), "{}")?;
            if with_pin {
                fs::write(&pin, [b'a'; ID + 32])?;
                fs::set_permissions(&pin, fs::Permissions::from_mode(0o600))?;
            }
            Ok(())
        };
        // Without the mark, the build still has its inputs.
        setup(true)?;
        forget_emptied(&pin, &generations)?;
        assert!(pin.exists() && work.exists());
        // The second time, an earlier attempt got only as far as the pin.
        for with_pin in [true, false] {
            setup(with_pin)?;
            File::create(generations.join(EMPTIED))?;
            forget_emptied(&pin, &generations)?;
            assert!(!pin.exists());
            assert_eq!(fs::read_dir(&generations)?.count(), 0);
        }
        Ok(())
    }

    #[test]
    fn pinned_names_only_a_published_pin_without_creating_anything() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let data = dir.path().join("data");
        let digest = [7; 32];
        assert!(!Entry::pinned(&data, digest)?);
        fs::create_dir(&data)?;
        assert!(!Entry::pinned(&data, digest)?);
        assert!(!data.join("nix-local-pins").exists());
        let pins = data.join("nix-local-pins");
        fs::create_dir(&pins)?;
        let pin = pins.join(hex::encode(digest));
        fs::write(&pin, [b'a'; ID + 32])?;
        fs::set_permissions(&pin, fs::Permissions::from_mode(0o600))?;
        assert!(Entry::pinned(&data, digest)?);
        assert!(!Entry::pinned(&data, [8; 32])?);
        Ok(())
    }

    #[test]
    fn retained_build_pin_records_only_a_shortened_name() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let entry = Entry {
            _lock: File::open(dir.path())?,
            generations: dir.path().join("generations"),
            pin: dir.path().join("key"),
            origin: None,
            forced: None,
        };
        assert_eq!(entry.retained_build()?, None);
        let build = |alias: Option<&str>| RetainedBuild {
            id: "a".repeat(roots::ID_LEN),
            digest: [7; 32],
            alias: alias.map(str::to_owned),
            transform: Some(27),
        };
        for (alias, len) in [(None, 0), (Some("AAAAAAAAAAAAAAAAA"), 17)] {
            entry.publish_retained_build(&build(alias))?;
            assert_eq!(entry.retained_build()?, Some(build(alias)));
            let pin = fs::read(entry.build_pin_path())?;
            assert_eq!(pin.len(), roots::ID_LEN + 32 + len);
        }
        // An older mise that builds again replaces only the pin.
        let transform = fs::read(entry.transform_path())?;
        fs::write(
            entry.transform_path(),
            [&[8; 32][..], &transform[32..]].concat(),
        )?;
        let unknown = RetainedBuild {
            transform: None,
            ..build(Some("AAAAAAAAAAAAAAAAA"))
        };
        assert_eq!(entry.retained_build()?, Some(unknown));
        // One that failed to be published may be in use nevertheless.
        assert!(entry.may_retain(&"a".repeat(roots::ID_LEN)));
        assert!(!entry.may_retain(&"b".repeat(roots::ID_LEN)));
        let long = "a".repeat(NAME_MAX + 1);
        for alias in ["", ".", "..", "../other", &long] {
            assert!(entry.publish_retained_build(&build(Some(alias))).is_err());
        }
        // The pin is only trusted as far as it names an entry of the prefix.
        let mut pin = fs::read(entry.build_pin_path())?;
        pin.truncate(roots::ID_LEN + 32);
        pin.extend(b"../other");
        fs::write(entry.build_pin_path(), pin)?;
        assert!(entry.retained_build().is_err());
        Ok(())
    }

    #[test]
    fn hash_prefix_tree_detects_modifications() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let r = dir.path().join("r");
        fs::create_dir_all(r.join("pkg/bin"))?;
        fs::write(r.join("pkg/bin/hello"), b"v1")?;
        let d1 = hash_prefix_tree(&r)?;
        let d2 = hash_prefix_tree(&r)?;
        assert_eq!(d1, d2);
        fs::write(r.join("pkg/bin/hello"), b"v2")?;
        let d3 = hash_prefix_tree(&r)?;
        assert_ne!(d1, d3);
        Ok(())
    }

    #[test]
    fn only_unfinished_builds_that_do_not_run_are_removed() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let local = tmp.path().join("local");
        assert_eq!(remove_unfinished(&local, false)?.0, 0);
        let make = |key: &str, id: &str| -> Result<PathBuf> {
            let work = local.join(key).join(id);
            fs::create_dir_all(work.join("store"))?;
            fs::set_permissions(work.join("store"), fs::Permissions::from_mode(0o555))?;
            Ok(work)
        };
        let (a, b) = (&"a".repeat(64), &"b".repeat(64));
        let killed = make(a, &"a".repeat(ID))?;
        let finished = make(a, &"b".repeat(ID))?;
        fs::write(finished.join("receipt"), "")?;
        let unknown = make(a, "store")?;
        let running = make(b, &"a".repeat(ID))?;
        let lock = open_generations(&local.join(b))?;
        lock.lock()?;
        // Not a folder of builds, and one that leads elsewhere.
        fs::write(local.join("file"), "")?;
        let photos = make("photos", &"a".repeat(ID))?;
        // Another letter than the others, as macOS doesn't tell `A` from `a`.
        let upper = make(&"E".repeat(64), &"a".repeat(ID))?;
        let elsewhere = tmp.path().join("elsewhere").join("c".repeat(ID));
        fs::create_dir_all(&elsewhere)?;
        symlink(elsewhere.parent().unwrap(), local.join("c".repeat(64)))?;
        symlink(&elsewhere, local.join(a).join("d".repeat(ID)))?;

        assert_eq!(remove_unfinished(&local, true)?.0, 1);
        assert!(killed.exists());
        assert_eq!(remove_unfinished(&local, false)?.0, 1);
        assert!(!killed.exists());
        for kept in [&finished, &unknown, &running, &elsewhere, &photos, &upper] {
            assert!(kept.exists(), "{}", kept.display());
        }
        drop(lock);
        assert_eq!(remove_unfinished(&local, false)?.0, 1);
        assert!(!running.exists());
        Ok(())
    }

    #[test]
    fn a_system_error_is_found_behind_its_contexts() {
        let error = |kind: io::ErrorKind| {
            let err = jdx_err::Report::from(io::Error::from(kind));
            err.wrap_err("reading").wrap_err(format!("a build: {kind}"))
        };
        let refused = |errno| {
            let err = jdx_err::Report::from(io::Error::from_raw_os_error(errno));
            replace_hint(
                Path::new("/pin"),
                &err.wrap_err("reading").wrap_err("a build"),
            )
        };
        assert_eq!(refused(nix::libc::EACCES), "");
        assert!(refused(nix::libc::ENOENT).contains("delete /pin"));
        let missing = error(io::ErrorKind::NotFound);
        let found = missing.downcast_ref::<io::Error>().map(io::Error::kind);
        assert_eq!(found, Some(io::ErrorKind::NotFound));
    }

    #[test]
    fn an_entry_that_cannot_be_listed_does_not_keep_the_others() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let builds = tmp.path().join("a".repeat(64));
        let killed = builds.join("a".repeat(ID));
        fs::create_dir_all(&killed)?;
        for dir in [tmp.path(), &builds] {
            fs::write(dir.join("unlistable"), "")?;
        }
        let (count, errors) = remove_unfinished(tmp.path(), false)?;
        assert_eq!((count, errors.len()), (1, 2));
        assert!(!killed.exists());
        Ok(())
    }

    #[test]
    fn an_unreadable_build_folder_does_not_keep_the_others() -> Result<()> {
        if nix::unistd::geteuid().is_root() {
            return Ok(());
        }
        let tmp = tempfile::tempdir()?;
        let work = |key: char| {
            tmp.path()
                .join(key.to_string().repeat(64))
                .join("a".repeat(ID))
        };
        for key in ['a', 'b', 'c'] {
            fs::create_dir_all(work(key))?;
        }
        let closed = work('b').parent().unwrap().to_path_buf();
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o000))?;
        let removed = remove_unfinished(tmp.path(), false);
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o700))?;
        let (count, errors) = removed?;
        assert_eq!((count, errors.len()), (2, 1));
        assert!(!work('a').exists() && work('b').exists() && !work('c').exists());
        Ok(())
    }

    #[test]
    fn staged_generation_cleans_up_readonly_trees_unless_kept() -> Result<()> {
        let tmp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let data = tmp.path().join("data");
        let project = tmp.path().join("project");
        let root = tmp.path().join("root");
        for dir in [&data, &project, &root, &root.join("runtime")] {
            fs::create_dir_all(dir)?;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
        let entry = Entry::lock(&data, &project, &root, [9; 32], None)?;

        // Confirmed-stopped failure re-enables cleanup and removes read-only store objects.
        let (mut work, store, _builds) = entry.stage()?;
        let staged_dir = work.path.clone();
        let pkg = store.join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-pkg");
        fs::create_dir(&pkg)?;
        fs::write(pkg.join("bin"), b"payload")?;
        fs::set_permissions(&pkg, fs::Permissions::from_mode(0o555))?;
        work.disable_cleanup(true);
        work.disable_cleanup(false);
        drop(work);
        assert!(!staged_dir.exists());

        // Ambiguous failure keeps cleanup disabled and leaves the generation intact.
        let (mut work, _store, _builds) = entry.stage()?;
        let ambiguous_dir = work.path.clone();
        work.disable_cleanup(true);
        drop(work);
        assert!(ambiguous_dir.is_dir());

        // Published generation is kept explicitly via `keep()`.
        let (work, _store, _builds) = entry.stage()?;
        let published_dir = work.keep();
        assert!(published_dir.is_dir());
        Ok(())
    }
}
