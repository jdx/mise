//! What is left of a prepared development shell: the environment its setup
//! exported, the slot that holds its inputs, and the state of the files its
//! evaluation read. `mise activate` applies it at the prompt from this record
//! alone, without a snapshot, an evaluation or a process.
//!
//! Records are in the Nix root's private runtime directory. Each keeps its
//! slot from being filled for another shell, since the shells of the user name
//! the slot's paths and hold no lock.
use super::super::super::roots::{
    NixRoot,
    slots::{SLOTS, open_lock},
};
use super::super::evaluations::Reads;
use super::super::generation::{self, Origin};
use super::super::project::{self, Location, Project};
use super::super::{
    authorize, ensure_enabled, lock as flake_lock, parse_reference, quoted, separate,
};
use super::{shared, slots};
use crate::config::Config;
use crate::file::display_path;
use crate::flake::{Activation, Notice, Selection, Watch};
use crate::toolset::{FlakeEnv, FlakePosition};
use jdx_err::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, Metadata};
use std::io::{self, Read as _, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

const SHELLS: &str = "runtime/shells";
/// Records of another format are ignored: the shell is prepared again.
const FORMAT: u32 = 1;
/// The format of a record with [Prepared::separate]. A mise that does not know
/// the field would use the shell without its warnings, so it must ignore the
/// record. Any later format has to keep `slot` and `drv`, and name no other slot: see [named].
const SEPARATE_FORMAT: u32 = 2;
/// In `runtime`. Its time says when [warning] last had something to say.
const TOLD: &str = ".last-record-warning";
/// How long a record keeps its slot after it was last used.
const KEEP: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// Uses closer together than this are not noted, so that the prompt writes
/// nothing.
const NOTE: Duration = Duration::from_secs(24 * 60 * 60);
/// [KEEP] for a [Shell::command_record].
const KEEP_COMMAND: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// The end of the name of a [Shell::command_record].
const COMMAND: &str = ".command.json";

/// A selected shell in a project the user trusts.
pub(super) struct Shell {
    /// The directory containing flake.nix.
    dir: PathBuf,
    /// The source root.
    root: PathBuf,
    in_git: bool,
    /// Selected with `path:`, so Git does not decide what is in the source.
    explicit_path: bool,
    /// Empty for the default shell.
    name: String,
}

impl Shell {
    pub(super) fn new(found: Location, explicit_path: bool, name: &str) -> Self {
        Self {
            // Collected again, since joining an empty path adds a slash.
            dir: found.flake.components().collect(),
            root: found.root,
            in_git: found.in_git,
            explicit_path,
            name: if name == "default" { "" } else { name }.to_string(),
        }
    }

    /// Find the shell from directory entries alone. As for an evaluation, an
    /// untrusted project is an error, and nothing in it was read.
    pub(super) fn find(config: &Config, selection: &Selection) -> Result<Self> {
        ensure_enabled()?;
        let (named, explicit_path, name) = parse_reference(&selection.reference)?;
        let found = Location::find(named, explicit_path)?;
        authorize(config, named, &found.root, &found.flake, false)?;
        Ok(Self::new(found, explicit_path, name))
    }

    /// The record that `[flake]` and the prompt use.
    pub(super) fn record(&self, root: &Path) -> PathBuf {
        root.join(SHELLS).join(format!("{}.json", self.key()))
    }

    /// The record that `--flake` uses. Only such commands do, so that a flag changes nothing
    /// for the project's `[flake]`. `mise install` removes it: see [forget_commands].
    pub(super) fn command_record(&self, root: &Path) -> PathBuf {
        root.join(SHELLS).join(format!("{}{COMMAND}", self.key()))
    }

    fn key(&self) -> String {
        let mut sha = Sha256::new();
        sha.update(self.dir.as_os_str().as_encoded_bytes());
        sha.update([0, u8::from(self.explicit_path)]);
        sha.update(self.name.as_bytes());
        hex::encode(&sha.finalize()[..16])
    }

    pub(super) fn position(&self, selection: &Selection) -> FlakePosition {
        position(&self.dir, selection)
    }

    /// The flag that selects this shell for a command in the current directory, to copy into a
    /// terminal. None if no such text is safe or possible.
    fn flag(&self) -> Option<String> {
        let nearest = || Location::find(Path::new("."), false).ok();
        self.flag_from(nearest().map(|found| found.flake).as_deref())
    }

    /// [Self::flag], where `nearest` is the directory of the closest flake.
    fn flag_from(&self, nearest: Option<&Path>) -> Option<String> {
        let is_nearest = !self.explicit_path && nearest == Some(&self.dir);
        let dir = match self.dir.to_str() {
            _ if is_nearest => ".",
            Some(dir) if !dir.contains(['#', '?']) => dir,
            _ => return None,
        };
        let scheme = if self.explicit_path { "path:" } else { "" };
        let reference = match &*self.name {
            "" if is_nearest => return Some("--flake".into()),
            "" => format!("{scheme}{dir}"),
            name => format!("{scheme}{dir}#{name}"),
        };
        // Quotes don't help against these in a message with backticks.
        let is_safe = |c: char| !c.is_control() && c != '`';
        (reference.chars().all(is_safe)).then(|| format!("--flake={}", quoted(&reference)))
    }
}

impl std::fmt::Display for Shell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = if self.name.is_empty() {
            "default"
        } else {
            &self.name
        };
        write!(f, "{}#{name}", display_path(&self.dir))
    }
}

/// Where the shell of the flake in `dir` goes. The project of `[flake]` is the
/// one that declares it and the Git worktree the flake is in.
pub(super) fn position(dir: &Path, selection: &Selection) -> FlakePosition {
    let Some(project) = &selection.project else {
        return FlakePosition::Top;
    };
    let worktree = dir
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(dir);
    FlakePosition::Project(vec![
        crate::file::canonicalize_or_self(project),
        worktree.to_path_buf(),
    ])
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Prepared {
    format: u32,
    /// Another mise can evaluate the same source to another shell.
    mise: String,
    /// Or [super::slots::shared_identity] of it.
    pub(super) drv: String,
    pub(super) attribute: String,
    pub(super) dir: PathBuf,
    /// The source root that `reads` is relative to.
    root: PathBuf,
    slot: usize,
    variables: BTreeMap<String, String>,
    reads: Vec<Read>,
    /// Which of `reads` the source had, if Git decides what is in it: a digest from
    /// [Project::tracked_digest].
    index: Option<String>,
    /// The shell also depends on whole directories, the Git revision or the
    /// hash of the source, which only an evaluation compares.
    more: bool,
    /// What else the shell depends on. A mise that did not record it left it empty.
    #[serde(default)]
    conditions: String,
    /// The folder in `runtime/local` with the local build that the shell is from.
    #[serde(default)]
    build: Option<String>,
    /// Warnings about inputs that `flake.lock` pins separately. The shell is
    /// used only where the user sees them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) separate: Vec<String>,
    /// Random, for [Self::mark]. A project cannot know it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    secret: String,
    /// The variables that were left out when the user was last told which, or when the shell
    /// was first recorded if warnings were hidden then. None from a mise that did not record it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    told: Option<Vec<String>>,
    /// The disk that `dir` is on, to tell a deleted one from one whose disk is missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device: Option<u64>,
    /// Whether the shell has a hook, also an empty one. None from a mise that did not record it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) has_hook: Option<bool>,
    /// The Nix root it was saved in, which `variables` name. None from a mise that did not
    /// record it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    store: Option<PathBuf>,
}

/// What a shell was evaluated from.
pub(super) struct Source<'a> {
    pub(super) project: &'a Project,
    /// Every path in the snapshot of the project.
    pub(super) snapshot: BTreeSet<PathBuf>,
    pub(super) reads: Reads,
    /// Before the snapshot was taken.
    pub(super) started: SystemTime,
}

/// A path that evaluation read.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Read {
    path: String,
    state: State,
    stamp: Option<Stamp>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum State {
    Missing,
    Dir,
    /// A directory whose entries were listed, by a digest of their names.
    Listing(String),
    File {
        sha256: String,
        executable: bool,
    },
    Link(PathBuf),
    /// Changed while the shell was prepared, so what it was made from is not
    /// known. It matches nothing.
    Unknown,
}

/// Tells an untouched file without reading it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Stamp {
    len: u64,
    ino: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl Stamp {
    fn new(meta: &Metadata) -> Self {
        Self {
            len: meta.len(),
            ino: meta.ino(),
            mtime: (meta.mtime(), meta.mtime_nsec()),
            ctime: (meta.ctime(), meta.ctime_nsec()),
        }
    }

    fn changed_since(&self, time: SystemTime) -> bool {
        let Ok(since) = time.duration_since(SystemTime::UNIX_EPOCH) else {
            return true;
        };
        let since = (since.as_secs() as i64, i64::from(since.subsec_nanos()));
        self.mtime >= since || self.ctime >= since
    }
}

/// What is at `path`. Of all that is no directory or link, only a regular file
/// is read: a pipe would keep the prompt waiting.
fn inspect(path: &Path) -> (State, Option<Stamp>) {
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return (State::Missing, None);
        }
        Err(_) => return (State::Unknown, None),
    };
    let state = if meta.is_dir() {
        State::Dir
    } else if meta.is_symlink() {
        path.read_link().map_or(State::Unknown, State::Link)
    } else if meta.is_file()
        && let Ok(Some(file)) = flake_lock::open_regular(path, rustix::fs::OFlags::NOFOLLOW)
    {
        return read_file(file).unwrap_or((State::Unknown, Some(Stamp::new(&meta))));
    } else {
        State::Unknown
    };
    (state, Some(Stamp::new(&meta)))
}

/// The state and stamp of an open file, which can have replaced the one that
/// was at its path a moment ago.
fn read_file(mut file: fs::File) -> io::Result<(State, Option<Stamp>)> {
    let meta = file.metadata()?;
    let mut contents = Vec::new();
    file.read_to_end(&mut contents)?;
    let state = State::File {
        sha256: hex::encode(Sha256::digest(contents)),
        executable: meta.mode() & 0o100 != 0,
    };
    Ok((state, Some(Stamp::new(&meta))))
}

/// Whether a flake is likely to load a file of this name. The source root
/// collects build output and editor files, so there only Nix files count.
fn is_listed(name: &OsStr, is_root: bool) -> bool {
    let name = name.to_string_lossy();
    if is_root {
        name.ends_with(".nix")
    } else {
        !name.starts_with('.') && !name.ends_with('~')
    }
}

fn names(dir: &Path, is_root: bool) -> Option<BTreeSet<OsString>> {
    let names = dir.read_dir().ok()?.flatten();
    let names = names.map(|entry| entry.file_name());
    Some(names.filter(|name| is_listed(name, is_root)).collect())
}

/// A digest of the names in `path` that a flake is likely to load.
fn listing(path: &Path, is_root: bool) -> State {
    let Some(names) = names(path, is_root) else {
        return State::Missing;
    };
    let mut sha = Sha256::new();
    for name in names {
        sha.update(name.as_encoded_bytes());
        sha.update([0]);
    }
    State::Listing(hex::encode(sha.finalize()))
}

/// `path` below `root`, which the empty path is.
fn below(root: &Path, path: &str) -> PathBuf {
    if path.is_empty() {
        root.to_path_buf()
    } else {
        root.join(path)
    }
}

impl Read {
    /// The state of `path` now, if it is still what the snapshot has.
    fn entry(source: &Source, path: String) -> Self {
        let (mut state, stamp) = inspect(&below(&source.project.root, &path));
        let changed = match &stamp {
            Some(stamp) => state != State::Dir && stamp.changed_since(source.started),
            None => source.snapshot.contains(Path::new(&path)),
        };
        if changed {
            state = State::Unknown;
        }
        Self { path, state, stamp }
    }

    /// As [Self::entry], for the names in a directory.
    fn listed(source: &Source, path: String) -> Self {
        let (host, is_root) = (below(&source.project.root, &path), path.is_empty());
        let stamp = host.symlink_metadata().ok().as_ref().map(Stamp::new);
        let dir = Path::new(&path);
        let now = names(&host, is_root).unwrap_or_default();
        let added = now
            .iter()
            .map(|name| dir.join(name))
            .any(|child| source.project.includes(&child) && !source.snapshot.contains(&child));
        let removed = source.snapshot.iter().any(|child| {
            child.parent() == Some(dir)
                && child
                    .file_name()
                    .is_some_and(|name| is_listed(name, is_root) && !now.contains(name))
        });
        let state = if added || removed {
            State::Unknown
        } else {
            listing(&host, is_root)
        };
        Self { path, state, stamp }
    }

    fn is_current(&self, root: &Path) -> bool {
        let path = below(root, &self.path);
        if self.state == State::Unknown {
            return false;
        }
        if self.stamp.is_some()
            && self.stamp == path.symlink_metadata().ok().as_ref().map(Stamp::new)
        {
            return true;
        }
        match &self.state {
            State::Listing(_) => listing(&path, self.path.is_empty()) == self.state,
            state => inspect(&path).0 == *state,
        }
    }
}

/// The files and folders that a record of `shell` follows.
fn paths_of(shell: &Shell, reads: &Reads) -> BTreeSet<String> {
    let mut paths = reads.entries.clone();
    // Whatever evaluation reported, the flake and its lock decide the shell.
    if let Ok(flake) = shell.dir.strip_prefix(&shell.root) {
        for name in ["flake.nix", "flake.lock"] {
            paths.extend(flake.join(name).to_str().map(str::to_string));
        }
    }
    paths
}

impl Prepared {
    pub(super) fn new(
        shell: &Shell,
        source: &Source,
        (drv, attribute, slot): (&str, &str, usize),
        variables: &BTreeMap<String, String>,
        separate: Vec<String>,
    ) -> Self {
        let entries = paths_of(shell, &source.reads)
            .into_iter()
            .map(|path| Read::entry(source, path));
        let listings = source.reads.listings.iter();
        let listings = listings.map(|path| Read::listed(source, path.clone()));
        let reads: Vec<Read> = entries.chain(listings).collect();
        let paths = reads.iter().map(|read| read.path.as_str());
        Self {
            format: format_with(&separate),
            mise: env!("CARGO_PKG_VERSION").to_string(),
            drv: drv.to_string(),
            attribute: attribute.to_string(),
            dir: shell.dir.clone(),
            root: shell.root.clone(),
            slot,
            variables: variables.clone(),
            index: source.project.tracked_digest(paths),
            reads,
            // Nor does the record follow the indexes of submodules.
            more: source.reads.more || !source.project.gitlinks.is_empty(),
            conditions: String::new(),
            build: None,
            secret: if separate.is_empty() {
                String::new()
            } else {
                new_secret()
            },
            separate,
            told: None,
            device: shell.dir.metadata().ok().map(|meta| meta.dev()),
            has_hook: None,
            // Known when it is saved.
            store: None,
        }
    }

    pub(super) fn made_with(mut self, conditions: String, build: Option<String>) -> Self {
        self.conditions = conditions;
        self.build = build;
        self
    }

    pub(super) fn with_hook(mut self, has_hook: bool) -> Self {
        self.has_hook = Some(has_hook);
        self
    }

    pub(super) fn with_told(mut self, told: Option<Vec<String>>) -> Self {
        self.told = told;
        self
    }

    /// What to record as told once this process has said what is left out of `env`. If it may
    /// not say it, what was told before stays, so that a variable lost since is still said.
    pub(super) fn told_with(&self, env: &FlakeEnv, can_warn: bool) -> Option<Vec<String>> {
        if self.told.is_some() && !can_warn {
            return self.told.clone();
        }
        Some(env.left_out().into_iter().map(String::from).collect())
    }

    pub(super) fn has_told(&self, told: &Option<Vec<String>>) -> bool {
        self.told == *told
    }

    /// Says which variables `env`, this shell as it is now, lost since the user was told what
    /// is left out: a library path that names something else now, or paranoid mode. A
    /// terminal whose prompt has listed all that is left out does not need it.
    pub(super) fn lost(&self, shell: &Shell, env: &FlakeEnv) -> Option<Notice> {
        let told = self.told.as_ref()?;
        let is_new = |name: &&str| !told.iter().any(|told| told == name);
        let lost: Vec<&str> = env.left_out().into_iter().filter(is_new).collect();
        if lost.is_empty() {
            return None;
        }
        let mark = self.left_out(shell, env)?.mark;
        let text = format!(
            "flake shell {} no longer sets {} without --hook: not every path in it is in the shell's packages any more, or paranoid mode is on. Run `mise install` to prepare the shell again",
            self.attribute,
            lost.join(", ")
        );
        Some(Notice::marked(text, mark))
    }

    /// [left_out] of `env`, this shell as it is now.
    pub(super) fn left_out(&self, shell: &Shell, env: &FlakeEnv) -> Option<Notice> {
        left_out(shell, &self.attribute, self.has_hook, env)
    }

    /// Whether this is the shell that an evaluation gave now.
    pub(super) fn is_of(&self, drv: &str, attribute: &str, conditions: &str) -> bool {
        self.is_of_derivation(drv) && self.attribute == attribute && self.is_made_with(conditions)
    }

    pub(super) fn is_of_derivation(&self, drv: &str) -> bool {
        self.drv == drv || self.drv == super::slots::shared_identity(drv)
    }

    pub(super) fn is_made_with(&self, conditions: &str) -> bool {
        self.conditions == conditions
    }

    /// Whether the record follows exactly what an evaluation of `shell` read now.
    pub(super) fn has_reads(&self, shell: &Shell, reads: &Reads) -> bool {
        let (listings, entries): (Vec<_>, Vec<_>) =
            (self.reads.iter()).partition(|read| matches!(read.state, State::Listing(_)));
        let paths = |reads: Vec<&Read>| -> BTreeSet<String> {
            reads.into_iter().map(|read| read.path.clone()).collect()
        };
        reads.more <= self.more
            && paths_of(shell, reads) == paths(entries)
            && reads.listings == paths(listings)
    }

    /// The record of the same shell, evaluated from `source` now. `separate` is from that
    /// evaluation, too.
    pub(super) fn read_again(&self, shell: &Shell, source: &Source, separate: Vec<String>) -> Self {
        let what = (&*self.drv, &*self.attribute, self.slot);
        let mut again = Self::new(shell, source, what, &self.variables, separate)
            .made_with(self.conditions.clone(), self.build.clone())
            .with_told(self.told.clone());
        again.has_hook = self.has_hook;
        again
    }

    /// Note that the local build of this shell is in use, so that it is not cleaned up.
    pub(super) fn note_build(&self, root: &Path) {
        let is_name = |name: &&String| name.bytes().all(|b| b.is_ascii_hexdigit());
        if let Some(build) = self.build.as_ref().filter(is_name)
            && let Err(err) = Origin::note_use(&root.join("runtime/local").join(build))
        {
            debug!("could not note the use of {build}: {err}");
        }
    }

    pub(super) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Whether the record at `path` still has the shell in the same slot as this one. For a
    /// `claim` of [Self::save_with]: `mise install` can have removed it since it was loaded.
    pub(super) fn is_recorded(&self, path: &Path) -> bool {
        Self::load(path).is_some_and(|now| now.slot == self.slot && now.drv == self.drv)
    }

    /// Save the record of `shell`. The caller still holds the slot, so no other
    /// shell can fill it before the record keeps it. Right before the record is
    /// replaced, `claim` makes sure that the slot is this shell's, as in
    /// [slots::claim]. If it isn't, nothing is saved, and this returns false.
    ///
    /// A preparation that took long does not replace a record that was made
    /// meanwhile from the files as they are now, unless it is as current. A record
    /// that lost its slot, as an edit was interrupted, is replaced in any case.
    pub(super) fn save_with(
        &self,
        path: &Path,
        shell: &Shell,
        claim: impl FnOnce() -> io::Result<bool>,
    ) -> Result<bool> {
        let dir = path.parent().unwrap();
        let root = root_of(path);
        super::super::runtime::private_dir(dir)?;
        let _lock = lock(dir)?;
        let last = Self::load(path);
        if let Some(last) = &last
            && last.root == shell.root
            && last.has_packages(path)
            && last.is_unchanged(shell)
            && !self.is_unchanged(shell)
            && root.is_some_and(|root| super::slots::is_filled(root, last.slot, &last.drv))
        {
            debug!("keeping the newer record of {shell}");
            return Ok(true);
        }
        let mut record = self.clone();
        record.store = root.map(Path::to_owned);
        // A terminal that has said it about this shell need not repeat it. For a command,
        // that is what the prompt said about the project's.
        let project = match KeptFor::of(path) {
            KeptFor::Command => root.and_then(|root| Self::load(&shell.record(root))),
            KeptFor::Project => None,
        };
        if let Some(said) = project
            .iter()
            .chain(&last)
            .find(|last| self.is_same_shell(last))
        {
            record.secret.clone_from(&said.secret);
        }
        // Created readable by the user alone: variables may be private.
        let temp = tempfile::NamedTempFile::new_in(dir)?;
        let mut writer = io::BufWriter::new(temp.as_file());
        serde_json::to_writer(&mut writer, &record)?;
        writer.flush()?;
        drop(writer);
        if !claim()? {
            debug!("not recording {shell}: another shell has its slot");
            return Ok(false);
        }
        // Open terminals use the last inputs until their next prompt. Before the
        // new record: from then on, nothing else keeps their slot.
        if let Some(last) = last.filter(|last| last.slot != self.slot || last.drv != self.drv)
            && let Some(runtime) = dir.parent()
        {
            super::slots::note_replaced(runtime, last.slot, &last.drv);
        }
        temp.persist(path).map_err(|err| err.error)?;
        Ok(true)
    }

    #[cfg(test)]
    fn save(&self, path: &Path, shell: &Shell) -> Result<()> {
        assert!(self.save_with(path, shell, || Ok(true))?);
        Ok(())
    }

    /// The record at `path`, if the shell was prepared from the source root
    /// `shell` has now, which is the one the user trusts, and its packages are still there.
    pub(super) fn load_for(path: &Path, shell: &Shell) -> Option<Self> {
        Self::load(path)
            .filter(|prepared| prepared.root == shell.root && prepared.has_packages(path))
    }

    /// Whether the Nix root is still where it was when this was saved at `path`, and has the
    /// packages in `PATH`. Without one of them, the shell would run the host's program of the
    /// same name. What is in a package isn't looked at: that is for `mise install`.
    fn has_packages(&self, path: &Path) -> bool {
        let root = root_of(path);
        if self.store.as_deref() != root {
            debug!(
                "the flake shell in {} is for another Nix root: {:?}",
                path.display(),
                self.store
            );
            return false;
        }
        let missing = |package: &PathBuf| package.symlink_metadata().is_err();
        let missing = root.and_then(|root| self.packages(root).into_iter().find(missing));
        if let Some(package) = &missing {
            debug!("a flake shell has lost {}", package.display());
        }
        missing.is_none()
    }

    /// The packages in the Nix root `root` that `PATH` names.
    fn packages(&self, root: &Path) -> BTreeSet<PathBuf> {
        let places = shared::places(root, &slots::inputs(root, self.slot));
        let path = self.variables.get("PATH").map(OsStr::new);
        std::env::split_paths(path.unwrap_or_default())
            .filter_map(|entry| {
                places.iter().find_map(|place| {
                    let name = entry.strip_prefix(place).ok()?.iter().next()?;
                    Some(place.join(name))
                })
            })
            .collect()
    }

    /// [Self::load_for], with what `find` finds for it. A record and its slot
    /// change one after the other, so look again once nobody is changing them.
    pub(super) fn load_with<T>(
        path: &Path,
        shell: &Shell,
        find: impl Fn(&Self) -> Option<T>,
    ) -> Option<(Self, T)> {
        let load = || {
            let prepared = Self::load_for(path, shell)?;
            let found = find(&prepared)?;
            Some((prepared, found))
        };
        load().or_else(|| {
            path.symlink_metadata().ok()?;
            let _lock = lock(path.parent()?).ok()?;
            load()
        })
    }

    fn load(path: &Path) -> Option<Self> {
        Self::read(path).ok().flatten()
    }

    /// `None` if there is no record.
    fn read(path: &Path) -> io::Result<Option<Self>> {
        let bytes = match fs::read(path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            bytes => bytes?,
        };
        let prepared: Self = serde_json::from_slice(&bytes)?;
        if prepared.format != format_with(&prepared.separate) {
            let format = prepared.format;
            return Err(io::Error::other(format!(
                "this mise doesn't know format {format}"
            )));
        }
        Ok(Some(prepared))
    }

    /// A file that is not as evaluation read it.
    pub(super) fn changed(&self) -> Option<&str> {
        self.reads
            .iter()
            .find(|read| !read.is_current(&self.root))
            .map(|read| match read.path.as_str() {
                "" => ".",
                path => path,
            })
    }

    /// Whether nothing is known to have changed since, in the source or in
    /// mise.
    pub(super) fn is_unchanged(&self, shell: &Shell) -> bool {
        self.mise == env!("CARGO_PKG_VERSION")
            && self.changed().is_none()
            && self.has_source_of(shell)
    }

    /// Whether an [unchanged](Self::is_unchanged) shell can still differ from
    /// what evaluating again gives. One with a listed directory can:
    /// [listing] skips some names.
    pub(super) fn needs_evaluation(&self) -> bool {
        let listed = |read: &Read| matches!(read.state, State::Listing(_));
        self.more || self.reads.iter().any(listed)
    }

    /// Whether Git includes the same files and directories: `git add` and
    /// `git rm --cached` change the source without touching them, and a directory
    /// is only in it while a tracked file in it exists.
    fn has_source_of(&self, shell: &Shell) -> bool {
        if !shell.in_git {
            return self.index.is_none();
        }
        let paths = self.reads.iter().map(|read| read.path.as_str());
        self.index.is_some() && self.index == project::tracked_digest(&shell.root, paths)
    }

    /// Whether `last` is the same shell, from the same lock.
    fn is_same_shell(&self, last: &Self) -> bool {
        self.root == last.root
            && self.drv == last.drv
            && self.separate == last.separate
            && match (self.lock_file(), last.lock_file()) {
                (Some(new), Some(old)) => new.state != State::Unknown && new.state == old.state,
                _ => false,
            }
    }

    fn lock_file(&self) -> Option<&Read> {
        let path = self.dir.strip_prefix(&self.root).ok()?.join("flake.lock");
        self.reads.iter().find(|read| Path::new(&read.path) == path)
    }

    /// What the user should know when a command or the prompt uses `shell` as
    /// recorded. The prompt also says what is [left_out].
    pub(super) fn notices(&self, shell: &Shell) -> Vec<Notice> {
        let session = rustix::process::getsid(None).ok();
        self.changed()
            .map(|changed| out_of_date(shell, changed))
            .into_iter()
            .map(Notice::from)
            .chain(self.separate.iter().map(|warning| {
                // Without a terminal to name, no mark is like another one.
                let mark = session.map_or_else(new_secret, |id| {
                    self.mark(warning, id.as_raw_nonzero().get())
                });
                Notice::marked(warning.clone(), mark)
            }))
            .collect()
    }

    /// Tells the session of an activated terminal that `warning` was shown. It
    /// is for this shell and `flake.lock` as it is now, in the terminal of the
    /// Unix session `session`: another terminal can inherit the variable that
    /// has the mark, and a project can set that variable.
    fn mark(&self, warning: &str, session: i32) -> String {
        let lock = match flake_lock::contents(&self.dir.join("flake.lock")) {
            Ok(Some(contents)) => hex::encode(Sha256::digest(contents)),
            Ok(None) => String::new(),
            // It can be any lock, so no mark is like another one.
            Err(_) => new_secret(),
        };
        let mut sha = Sha256::new();
        sha.update(self.secret.as_bytes());
        sha.update(session.to_le_bytes());
        sha.update(lock.as_bytes());
        sha.update([0]);
        sha.update(warning.as_bytes());
        hex::encode(&sha.finalize()[..16])
    }

    pub(super) fn slot(&self) -> usize {
        self.slot
    }

    /// Whether the flake was certainly deleted. If not, its record stays for [KEEP].
    fn is_gone(&self) -> bool {
        generation::is_deleted(&self.dir.join("flake.nix"), self.device)
    }

    /// The shell's environment, with its inputs in the Nix root `root`.
    pub(super) fn env(&self, root: &Path, position: FlakePosition) -> FlakeEnv {
        FlakeEnv {
            root: self.dir.clone(),
            shell: self.drv.clone(),
            variables: self.variables.clone(),
            trusted: false,
            inputs: slots::inputs(root, self.slot),
            position,
        }
    }
}

fn new_secret() -> String {
    hex::encode(rand::random::<[u8; 16]>())
}

fn format_with(separate: &[String]) -> u32 {
    if separate.is_empty() {
        FORMAT
    } else {
        SEPARATE_FORMAT
    }
}

/// The Nix root with the record at `path`.
fn root_of(path: &Path) -> Option<&Path> {
    path.ancestors().nth(Path::new(SHELLS).iter().count() + 1)
}

/// Held to replace a record, or to remove one after another look at it.
fn lock(records: &Path) -> io::Result<fs::File> {
    let lock = open_lock(&records.join("lock"))?;
    lock.lock()?;
    Ok(lock)
}

/// How long ago the record at `path` was last used.
fn unused_for(path: &Path) -> io::Result<Duration> {
    let used = path.metadata()?.modified()?;
    Ok(used.elapsed().unwrap_or_default())
}

/// Remove each [Shell::command_record] of a flake that is around `dir` or below it.
pub(super) fn forget_commands(root: &Path, dir: &Path) {
    let shells = root.join(SHELLS);
    let Ok(records) = shells.read_dir() else {
        return;
    };
    let is_of_project = |path: &Path| {
        KeptFor::of(path) == KeptFor::Command
            && Prepared::load(path).is_some_and(|last| {
                [&last.dir, &last.root]
                    .iter()
                    .any(|flake| dir.starts_with(flake) || flake.starts_with(dir))
            })
    };
    let paths = records.flatten().map(|entry| entry.path());
    let paths: Vec<_> = paths.filter(|path| is_of_project(path)).collect();
    if paths.is_empty() {
        return;
    }
    // A command that saves its record after this has checked the files, or finds that the record
    // it used is gone: see [Prepared::is_recorded].
    let _lock = lock(&shells);
    for path in paths {
        // Only the record knows how lately a command used the shell.
        let used = path.metadata().and_then(|meta| meta.modified());
        if let (Some(last), Ok(used)) = (Prepared::load(&path), used) {
            slots::note_use(&root.join("runtime"), last.slot, &last.drv, used);
        }
        if let Err(err) = fs::remove_file(&path)
            && err.kind() != io::ErrorKind::NotFound
        {
            warn!("could not remove {}: {err}", path.display());
        }
    }
}

/// Note that the record at `path` is in use, so that it keeps its slot.
pub(super) fn note_use(path: &Path) {
    if unused_for(path).is_ok_and(|age| age > NOTE)
        && let Err(err) = lock(path.parent().unwrap()).and_then(|_lock| {
            let file = fs::File::options().write(true).open(path)?;
            file.set_modified(SystemTime::now())
        })
    {
        debug!("could not note the use of {}: {err}", path.display());
    }
}

/// What a slot is kept for. The least comes first where slots run out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum KeptFor {
    /// A [Shell::command_record].
    Command,
    /// A [Shell::record].
    Project,
}

impl KeptFor {
    fn of(record: &Path) -> Self {
        let name = record.as_os_str().as_encoded_bytes();
        match name.ends_with(COMMAND.as_bytes()) {
            true => Self::Command,
            false => Self::Project,
        }
    }

    /// How long a record that nothing uses keeps it.
    fn time(self) -> Duration {
        match self {
            Self::Command => KEEP_COMMAND,
            Self::Project => KEEP,
        }
    }
}

/// What the records below a Nix root say.
#[derive(Default)]
pub(super) struct Records {
    /// The slots that they keep, by number and derivation.
    pub(super) kept: BTreeMap<(usize, String), KeptFor>,
    /// Those that only the records of deleted flakes name.
    pub(super) gone: BTreeSet<(usize, String)>,
    /// When a record that keeps nothing any more says that its shell was last used. With `clean`,
    /// [super::slots::note_use] has noted that too.
    pub(super) last_used: BTreeMap<(usize, String), SystemTime>,
    /// Why one can't be read. It may keep any slot that has no [Self::proof] against that.
    unreadable: Option<String>,
    /// Identifies all those records as they are now. `None` if that isn't possible.
    seen: Option<BTreeSet<String>>,
    /// What to say about one that can't be read, but that says which slot it keeps.
    foreign: Option<String>,
}

impl Records {
    fn keep(&mut self, slot: (usize, String), kept_for: KeptFor) {
        let last = self.kept.entry(slot).or_insert(kept_for);
        *last = kept_for.max(*last);
    }

    /// An error if a record can't be read, as then no slot is known to be unused.
    pub(super) fn complete(self) -> io::Result<Self> {
        match self.unreadable {
            Some(why) => Err(io::Error::other(why)),
            None => Ok(self),
        }
    }

    /// Whether one can't be read, and may keep any slot.
    pub(super) fn is_incomplete(&self) -> bool {
        self.unreadable.is_some()
    }

    /// What to tell the user about records that can't be read.
    pub(super) fn warning(self) -> Option<String> {
        let blocked = |why| format!("mise can no longer clean up all flake shells: {why}");
        self.unreadable.map(blocked).or(self.foreign)
    }

    /// What to leave in a slot that gets filled from here on: none of the records that can't be
    /// read can name it, as they are older. `None` if there are none, or it isn't certain.
    ///
    /// A time of the last change that differs later means that somebody wrote or used one since.
    pub(super) fn proof(&self) -> Option<&BTreeSet<String>> {
        self.seen.as_ref().filter(|_| self.unreadable.is_some())
    }

    fn note_unreadable(&mut self, path: &Path, err: &io::Error) {
        // Without the folder, there is no telling which records there are.
        let id = path.symlink_metadata().ok().filter(|meta| meta.is_file());
        let id = id.zip(path.file_name()).map(|(meta, name)| {
            let (ino, time, nano) = (meta.ino(), meta.ctime(), meta.ctime_nsec());
            format!("{} {ino} {time}.{nano}", name.to_string_lossy())
        });
        if self.unreadable.is_none() {
            self.seen = Some(BTreeSet::new());
        }
        self.seen = self.seen.take().zip(id).map(|(mut seen, id)| {
            seen.insert(id);
            seen
        });
        self.unreadable.get_or_insert_with(|| {
            let advice = if is_newer(path) {
                "A newer mise wrote it, so use that one to clean up"
            } else {
                "If the file is damaged, delete it, and run `mise install` in its project again"
            };
            format!(
                "can't tell which flake shell {} is for, so the shells and downloads that it may \
                 need stay: {err}. {advice}",
                path.display()
            )
        });
    }
}

/// Whether a newer mise wrote the record at `path`.
fn is_newer(path: &Path) -> bool {
    #[derive(Deserialize)]
    struct Format {
        format: u32,
    }
    let format = fs::read(path).map(|bytes| serde_json::from_slice::<Format>(&bytes));
    matches!(format, Ok(Ok(found)) if found.format > SEPARATE_FORMAT)
}

/// The slot, by number and derivation, that the record at `path` keeps, though the rest of it
/// can't be read. Only if the slot confirms it: a newer mise may mean something else.
fn named(runtime: &Path, path: &Path) -> Option<(usize, String)> {
    #[derive(Deserialize)]
    struct Named {
        slot: usize,
        drv: String,
    }
    let Named { slot, drv } = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    super::slots::is_filled(runtime.parent()?, slot, &drv).then_some((slot, drv))
}

/// What to say, at most once a day, if a record below `runtime` can't be read.
pub(super) fn warning(runtime: &Path, now: SystemTime) -> Option<String> {
    let told = runtime.join(TOLD);
    let is_due = told.symlink_metadata().and_then(|meta| meta.modified());
    let is_due = is_due.map_or(true, |last| {
        now.duration_since(last).is_ok_and(|age| age >= NOTE)
    });
    let warning = records(runtime, false).warning().filter(|_| is_due)?;
    if let Err(err) = fs::File::create(&told).and_then(|file| file.set_modified(now)) {
        debug!("could not note a warning in {}: {err}", told.display());
    }
    Some(warning)
}

/// What the records below `runtime` say. With `clean`, those that are unused for [KeptFor::time] are
/// removed, and those of deleted flakes once their slot is empty. One that can't be read stays.
pub(super) fn records(runtime: &Path, clean: bool) -> Records {
    let mut found = Records::default();
    let dir = runtime.join("shells");
    let records = match dir
        .read_dir()
        .and_then(Iterator::collect::<io::Result<Vec<_>>>)
    {
        Ok(records) => records,
        Err(err) => {
            if err.kind() != io::ErrorKind::NotFound {
                found.note_unreadable(&dir, &err);
            }
            return found;
        }
    };
    let is_live = |path: &Path, prepared: &Prepared| {
        !prepared.is_gone() && unused_for(path).is_ok_and(|age| age <= KeptFor::of(path).time())
    };
    let load = |path: &Path| Prepared::load(path).filter(|prepared| is_live(path, prepared));
    let is_filled = |last: &Prepared| {
        (runtime.parent()).is_some_and(|root| super::slots::is_filled(root, last.slot, &last.drv))
    };
    for entry in records {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let mut prepared = load(&path);
        if prepared.is_none() {
            // It can have been prepared again since.
            let _lock = clean.then(|| lock(&dir));
            prepared = load(&path);
            if prepared.is_none() {
                let last = match Prepared::read(&path) {
                    Ok(Some(last)) => last,
                    Ok(None) => continue,
                    Err(err) => {
                        if let Some(slot) = named(runtime, &path) {
                            found.keep(slot, KeptFor::of(&path));
                            found.foreign.get_or_insert_with(|| foreign(&path, &err));
                        } else {
                            found.note_unreadable(&path, &err);
                        }
                        continue;
                    }
                };
                if let Ok(used) = path.metadata().and_then(|meta| meta.modified()) {
                    if clean {
                        super::slots::note_use(runtime, last.slot, &last.drv, used);
                    }
                    // As there, a time in the future counts as now.
                    let used = used.min(SystemTime::now());
                    let slot = (last.slot, last.drv.clone());
                    let latest = found.last_used.entry(slot).or_insert(used);
                    *latest = used.max(*latest);
                }
                // Until then it says why the slot can go.
                let is_needed = last.is_gone()
                    && is_filled(&last)
                    && unused_for(&path).is_ok_and(|age| age <= KeptFor::of(&path).time());
                if !is_needed && matches!(_lock, Some(Ok(_))) {
                    let _ = fs::remove_file(&path);
                }
                if last.is_gone() {
                    found.gone.insert((last.slot, last.drv));
                }
            }
        }
        if let Some(prepared) = prepared {
            found.keep((prepared.slot, prepared.drv), KeptFor::of(&path));
        }
    }
    found.gone.retain(|slot| !found.kept.contains_key(slot));
    found
}

/// [Records::foreign] for the record at `path`.
fn foreign(path: &Path, err: &io::Error) -> String {
    let advice = if is_newer(path) {
        "A newer mise wrote it. Use that one in its project"
    } else {
        "If the file is damaged, delete it, and run `mise install` in its project again"
    };
    let path = path.display();
    format!("can't read all of {path}, so the flake shell that it names stays: {err}. {advice}")
}

/// Whether a record besides `ours` names slot `n` for a derivation that `is_its`, or may do so,
/// as it can't be read. The caller knows whether that `can_be` so for this slot. The one of a
/// project ignores those of commands, which then prepare their shell again.
pub(super) fn is_named_by_another(
    ours: &Path,
    n: usize,
    is_its: impl Fn(&str) -> bool,
    can_be: bool,
) -> bool {
    let runtime = ours.ancestors().nth(2);
    let records = ours.parent().and_then(|dir| dir.read_dir().ok());
    let records = records.into_iter().flatten().flatten();
    records
        .map(|entry| entry.path())
        .filter(|path| path != ours && path.extension().is_some_and(|ext| ext == "json"))
        .filter(|path| KeptFor::of(path) >= KeptFor::of(ours))
        .any(|path| match Prepared::read(&path) {
            Ok(None) => false,
            Ok(Some(found)) => found.slot == n && is_its(&found.drv),
            Err(_) => match runtime.and_then(|runtime| named(runtime, &path)) {
                Some((slot, drv)) => slot == n && is_its(&drv),
                None => can_be,
            },
        })
}

/// The files that decide whether the record at `path` still holds, for
/// [Watch].
pub(crate) fn watched_by(path: &Path) -> Vec<PathBuf> {
    let Some(prepared) = Prepared::load(path) else {
        return vec![];
    };
    let root = root_of(path);
    let id = root.map(|root| root.join(SLOTS).join(format!("{:02}.id", prepared.slot)));
    // The folders with its packages, which change when one is removed.
    let packages = root.map(|root| prepared.packages(root));
    let places: BTreeSet<PathBuf> = packages
        .iter()
        .flatten()
        .filter_map(|package| package.parent().map(Path::to_owned))
        .collect();
    prepared
        .reads
        .iter()
        .filter(|read| read.state != State::Dir)
        .map(|read| below(&prepared.root, &read.path))
        .chain(id)
        .chain(places)
        .collect()
}

/// Why `shell` is not in the environment.
pub(super) fn not_prepared(shell: &Shell) -> String {
    format!("flake shell {shell} is not prepared. Run `mise install` to build it")
}

/// Why `shell` is not in the environment where its warnings are hidden.
pub(super) fn not_shown(shell: &Shell) -> String {
    format!(
        "flake shell {shell} is left out: its flake.lock pins an input that a dependency has follow another one, and warnings are turned off"
    )
}

/// That the environment has `shell` as it was before `changed`.
pub(super) fn out_of_date(shell: &Shell, changed: &str) -> String {
    format!(
        "flake shell {shell} is out of date: {changed} changed. Run `mise install` to update it"
    )
}

/// Which variables `shell` sets that are left out of its environment `env`, and what to do
/// if programs miss one. `attribute` is what the evaluation found for it, and `has_hook` whether
/// that has a hook, if known: without one, --hook applies nothing.
pub(super) fn left_out(
    shell: &Shell,
    attribute: &str,
    has_hook: Option<bool>,
    env: &FlakeEnv,
) -> Option<Notice> {
    let code = env.left_out();
    if code.is_empty() {
        return None;
    }
    let what = |how: &str| {
        format!(
            "flake shell {attribute} sets variables that run code or affect what mise trusts, {how}: {}",
            code.join(", ")
        )
    };
    let with_hook = what("applied only with --hook");
    // The rest depends on the current directory. It is not news in another one.
    let mark = Notice::from(with_hook.clone()).mark;
    let mut text = match has_hook {
        Some(false) => what("which are left out"),
        _ => with_hook,
    };
    // What fails without it says nothing of this shell.
    if cfg!(target_os = "linux") && code.contains(&"LD_LIBRARY_PATH") {
        text.push_str(". Without LD_LIBRARY_PATH, Python packages with compiled parts, such as numpy, may not find their libraries. ");
        text.push_str(&match (has_hook, shell.flag()) {
            (Some(false), _) => "The shell has no `shellHook`, so --hook doesn't set it either. To make --hook work, add `shellHook = \"\";` to the shell, or set LD_LIBRARY_PATH in [env]".into(),
            (Some(true), Some(flag)) => {
                format!("To set it for one command, run `mise exec {flag} --hook -- COMMAND`")
            }
            (None, Some(flag)) => format!(
                "If the shell has a `shellHook`, `mise exec {flag} --hook -- COMMAND` sets it for one command"
            ),
            (Some(true), None) => {
                "To set it for one command, use the same shell with `mise exec` and --hook".into()
            }
            (None, None) => "If the shell has a `shellHook`, `mise exec` with the same shell and --hook sets it for one command".into(),
        });
    }
    Some(Notice::marked(text, mark))
}

/// The selected shell as last prepared, for the prompt. See
/// [crate::flake::activation].
pub(crate) fn activate(config: &Config, selection: &Selection, can_warn: bool) -> Activation {
    match last(config, selection, can_warn && separate::can_warn()) {
        Ok(activation) => activation,
        Err(err) => {
            let path = selection.reference.split('#').next().unwrap_or_default();
            let dir = Path::new(path.strip_prefix("path:").unwrap_or(path));
            Activation {
                notices: vec![format!("flake shell {}: {err:#}", selection.reference).into()],
                watch: Some(Watch::new(None, vec![dir.join("flake.nix")])),
                ..Default::default()
            }
        }
    }
}

fn last(config: &Config, selection: &Selection, can_warn: bool) -> Result<Activation> {
    let shell = Shell::find(config, selection)?;
    let root = NixRoot::peek()?;
    let record = shell.record(&root);
    note_use(&record);
    // Before the record is read: a change meanwhile shows at the next prompt.
    let watch = Some(Watch::new(Some(record.clone()), vec![]));
    let prepared = Prepared::load_with(&record, &shell, |prepared| {
        slots::is_filled(&root, prepared.slot, &prepared.drv).then_some(())
    });
    let Some((prepared, ())) = prepared else {
        return Ok(Activation {
            notices: vec![not_prepared(&shell).into()],
            watch,
            ..Default::default()
        });
    };
    if !prepared.separate.is_empty() && !can_warn {
        return Ok(Activation {
            notices: vec![not_shown(&shell).into()],
            watch: watch.map(Watch::without_shell),
            ..Default::default()
        });
    }
    prepared.note_build(&root);
    let mut notices = prepared.notices(&shell);
    let env = prepared.env(&root, shell.position(selection));
    notices.extend(prepared.left_out(&shell, &env));
    let watch = watch.map(|watch| watch.with_libraries(env.libraries()));
    Ok(Activation {
        needs_warning: !prepared.separate.is_empty(),
        env: Some(Arc::new(env)),
        notices,
        watch,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        fs::write(path, text).unwrap();
    }

    fn shell(dir: &Path, explicit_path: bool, name: &str) -> Shell {
        let found = Location {
            root: dir.to_path_buf(),
            flake: dir.to_path_buf(),
            in_git: false,
        };
        Shell::new(found, explicit_path, name)
    }

    fn project(dir: &Path, explicit_path: bool) -> Project {
        Project::discover(dir, explicit_path, |_, _| Ok(())).unwrap()
    }

    /// The source `reads` are from, as it is on disk now.
    fn source(project: &Project, reads: Reads) -> Source<'_> {
        // A file system can round times down by a clock tick.
        std::thread::sleep(Duration::from_millis(20));
        let paths = walkdir::WalkDir::new(&project.root).into_iter();
        let paths = paths.map(|entry| entry.unwrap().into_path());
        let paths = paths.map(|path| path.strip_prefix(&project.root).unwrap().to_owned());
        Source {
            project,
            snapshot: paths.filter(|path| project.includes(path)).collect(),
            reads,
            started: SystemTime::now(),
        }
    }

    fn record(source: &Source) -> Prepared {
        let project = source.project;
        let shell = Shell::new(project.location(), project.explicit_path, "default");
        let closure = ("a.drv", "default", 3);
        Prepared::new(&shell, source, closure, &BTreeMap::new(), vec![])
    }

    fn prepared(dir: &Path, reads: Reads) -> Prepared {
        record(&source(&project(dir, true), reads))
    }

    fn root() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        (tmp, dir)
    }

    fn reads(entries: &[&str], listings: &[&str]) -> Reads {
        let set = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
        Reads {
            entries: set(entries),
            listings: set(listings),
            more: false,
        }
    }

    /// Put `names` into the Git index of `dir`, and into `dir` if absent.
    fn track(dir: &Path, names: &[&str]) {
        use gix::index::{File, State, entry};
        gix::init(dir).ok();
        let hash = gix::hash::Kind::Sha1;
        let mut state = State::new(hash);
        for name in names {
            if !dir.join(name).exists() {
                write(&dir.join(name), "");
            }
            state.dangerously_push_entry(
                Default::default(),
                hash.empty_blob(),
                entry::Flags::empty(),
                entry::Mode::FILE,
                (*name).into(),
            );
        }
        state.sort_entries();
        File::from_state(state, dir.join(".git/index"))
            .write(Default::default(), Default::default())
            .unwrap();
    }

    #[test]
    fn a_record_is_out_of_date_when_what_was_read_changed() {
        let (_tmp, dir) = root();
        let dir = dir.as_path();
        write(&dir.join("flake.nix"), "{ }");
        write(&dir.join("shell.nix"), "{ }");
        write(&dir.join("notes"), "a");
        let record = prepared(dir, reads(&["", "shell.nix", "absent.nix"], &[]));
        assert!(record.is_unchanged(&shell(dir, true, "")) && !record.needs_evaluation());

        let mut older = prepared(dir, reads(&[], &[]));
        older.mise = "2026.1.0".into();
        assert!(!older.is_unchanged(&shell(dir, true, "")));

        // Not read, and read but touched only.
        write(&dir.join("notes"), "b");
        write(&dir.join("shell.nix"), "{ }");
        assert_eq!(record.changed(), None);

        write(&dir.join("shell.nix"), "{ x = 1; }");
        assert_eq!(record.changed(), Some("shell.nix"));
        write(&dir.join("shell.nix"), "{ }");
        write(&dir.join("absent.nix"), "");
        assert_eq!(record.changed(), Some("absent.nix"));
        fs::remove_file(dir.join("absent.nix")).unwrap();
        // The lock counts even if evaluation did not report it.
        write(&dir.join("flake.lock"), "{}");
        assert_eq!(record.changed(), Some("flake.lock"));
    }

    #[test]
    fn a_new_file_in_a_listed_directory_counts() {
        let (_tmp, dir) = root();
        let dir = dir.as_path();
        write(&dir.join("flake.nix"), "{ }");
        fs::create_dir(dir.join("shells")).unwrap();
        let record = prepared(dir, reads(&[], &["", "shells"]));
        write(&dir.join("build.log"), "");
        write(&dir.join("shells/.ci.nix.swp"), "");
        assert_eq!(record.changed(), None);
        // The digest skips names, so commands check with an evaluation.
        assert!(record.is_unchanged(&shell(dir, true, "")) && record.needs_evaluation());
        write(&dir.join("shells/ci.nix"), "");
        assert_eq!(record.changed(), Some("shells"));
        fs::remove_file(dir.join("shells/ci.nix")).unwrap();
        write(&dir.join("ci.nix"), "");
        assert_eq!(record.changed(), Some("."));
    }

    #[test]
    fn a_change_of_the_git_index_needs_an_evaluation() {
        let (_tmp, dir) = root();
        let track = |names: &[&str]| track(&dir, names);
        track(&["flake.nix", "label"]);
        let project = project(&dir, false);
        let shell = Shell::new(project.location(), false, "");
        let record = record(&source(&project, reads(&["label"], &[""])));
        assert!(record.is_unchanged(&shell));
        track(&["flake.nix", "label", "unrelated"]);
        assert!(record.is_unchanged(&shell));
        track(&["flake.nix"]);
        assert_eq!(record.changed(), None);
        assert!(!record.is_unchanged(&shell));
    }

    #[test]
    fn a_file_missing_from_the_worktree_is_still_in_the_index() {
        let (_tmp, dir) = root();
        track(&dir, &["flake.nix", "flake.lock"]);
        fs::remove_file(dir.join("flake.lock")).unwrap();
        let project = project(&dir, false);
        let shell = Shell::new(project.location(), false, "");
        assert!(record(&source(&project, reads(&[], &[]))).is_unchanged(&shell));
    }

    /// The files on disk don't show it: the directory itself stays.
    #[test]
    fn a_directory_without_its_tracked_files_needs_an_evaluation() {
        let (_tmp, dir) = root();
        fs::create_dir_all(dir.join("modules/deep")).unwrap();
        track(&dir, &["flake.nix", "modules/deep/a.nix"]);
        let shell = Shell::new(project(&dir, false).location(), false, "");
        let prepare = || {
            let project = project(&dir, false);
            record(&source(&project, reads(&["modules", "modules/deep"], &[])))
        };
        let file = dir.join("modules/deep/a.nix");
        let with = prepare();
        assert!(with.is_unchanged(&shell));
        fs::remove_file(&file).unwrap();
        write(&dir.join("modules/deep/untracked"), "");
        assert_eq!(with.changed(), None);
        assert!(!with.is_unchanged(&shell));

        let without = prepare();
        assert!(without.is_unchanged(&shell));
        write(&file, "");
        assert_eq!(without.changed(), None);
        assert!(!without.is_unchanged(&shell) && with.is_unchanged(&shell));

        // As mise saved it before, when the index alone counted: right or wrong.
        let mut old = with.clone();
        let mut sha = Sha256::new();
        for read in &old.reads {
            sha.update(read.path.as_bytes());
            sha.update([0, u8::from(read.path != "flake.lock")]);
        }
        old.index = Some(hex::encode(sha.finalize()));
        assert!(!old.is_unchanged(&shell));

        // Without Git, the source has every directory, also an empty one.
        let plain = dir.join("modules");
        write(&plain.join("flake.nix"), "{ }");
        let record = prepared(&plain, reads(&["deep"], &[]));
        fs::remove_dir_all(plain.join("deep")).unwrap();
        assert_eq!(record.changed(), Some("deep"));
        fs::create_dir(plain.join("deep")).unwrap();
        assert_eq!(record.changed(), None);
    }

    #[test]
    fn what_changed_during_the_preparation_is_never_current() {
        let (_tmp, dir) = root();
        fs::create_dir(dir.join("shells")).unwrap();
        for name in ["flake.nix", "flake.lock", "shells/a.nix"] {
            write(&dir.join(name), "{ }");
        }
        let project = project(&dir, true);
        let source = source(&project, reads(&["absent.nix"], &["", "shells"]));
        write(&dir.join("build.log"), "");
        assert_eq!(record(&source).changed(), None);

        write(&dir.join("shells/b.nix"), "{ }");
        assert_eq!(record(&source).changed(), Some("shells"));
        fs::remove_file(dir.join("shells/b.nix")).unwrap();
        fs::remove_file(dir.join("shells/a.nix")).unwrap();
        assert_eq!(record(&source).changed(), Some("shells"));
        write(&dir.join("shells/a.nix"), "{ }");
        assert_eq!(record(&source).changed(), None);

        write(&dir.join("flake.nix"), "{ }");
        assert_eq!(record(&source).changed(), Some("flake.nix"));
        fs::remove_file(dir.join("flake.nix")).unwrap();
        assert_eq!(record(&source).changed(), Some("flake.nix"));
    }

    #[test]
    fn a_slow_preparation_does_not_replace_a_newer_record() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = tmp.path().canonicalize().unwrap().join("runtime");
        fs::create_dir(&runtime).unwrap();
        let dir = runtime.with_file_name("p");
        fs::create_dir(&dir).unwrap();
        let shell = shell(&dir, false, "");
        let path = shell.record(tmp.path());
        let prepare = |text: &str, drv: &str| {
            write(&dir.join("flake.nix"), text);
            let mut prepared = prepared(&dir, reads(&[], &[]));
            prepared.drv = drv.into();
            prepared
        };
        let last = || Prepared::load(&path).unwrap().drv;
        let slow = prepare("{ }", "old.drv");
        let new = prepare("{ outputs = 1; }", "new.drv");
        fs::create_dir_all(runtime.join("l/03")).unwrap();
        let give_slot = |drv| {
            fs::write(runtime.join("l/03.id"), hex::encode(Sha256::digest(drv))).unwrap();
        };
        give_slot("new.drv");
        new.save(&path, &shell).unwrap();
        slow.save(&path, &shell).unwrap();
        assert_eq!(last(), "new.drv");
        // An edit was interrupted after it got the slot.
        give_slot("other.drv");
        assert!(!slow.save_with(&path, &shell, || Ok(false)).unwrap());
        assert_eq!(last(), "new.drv");
        slow.save(&path, &shell).unwrap();
        assert_eq!(last(), "old.drv");
        new.save(&path, &shell).unwrap();
        // With neither current, the last one to finish stays.
        write(&dir.join("flake.nix"), "{ outputs = 2; }");
        slow.save(&path, &shell).unwrap();
        assert_eq!(last(), "old.drv");
    }

    #[test]
    fn a_shell_without_its_packages_is_prepared_again() {
        let (_tmp, dir) = root();
        write(&dir.join("flake.nix"), "{ }");
        let (old, new) = (dir.join("old"), dir.join("new"));
        let shell = shell(&dir, true, "default");
        let make = |root: &Path| {
            let path = |rest: &str| root.join("runtime").join(rest).join("bin");
            let entries = [path("i/A-jq"), path("l/03/r/B-own"), path("l/03/C-alone")];
            for entry in &entries {
                fs::create_dir_all(entry).unwrap();
            }
            // One that never was a package.
            let host = PathBuf::from("/nonexistent/bin");
            let entries = entries.into_iter().chain([host]);
            let mut prepared = prepared(&dir, reads(&["flake.nix"], &[]));
            let value = std::env::join_paths(entries).unwrap();
            prepared
                .variables
                .insert("PATH".into(), value.into_string().unwrap());
            prepared
        };
        let record = shell.record(&old);
        make(&old).save(&record, &shell).unwrap();
        assert!(Prepared::load_for(&record, &shell).is_some());

        // The whole root has another place.
        fs::rename(&old, &new).unwrap();
        let moved = shell.record(&new);
        assert!(Prepared::load(&moved).is_some());
        assert!(Prepared::load_for(&moved, &shell).is_none());
        // Such a record isn't kept as a newer one.
        make(&new).save(&moved, &shell).unwrap();
        assert!(Prepared::load_for(&moved, &shell).is_some());
        // Or it is back, with what was prepared there.
        fs::rename(&new, &old).unwrap();
        assert!(Prepared::load_for(&record, &shell).is_none());

        for package in ["i/A-jq", "l/03/r/B-own", "l/03/C-alone"] {
            make(&old).save(&record, &shell).unwrap();
            let watched = watched_by(&record);
            let package = old.join("runtime").join(package);
            assert!(watched.contains(&package.parent().unwrap().to_owned()));
            fs::remove_dir_all(&package).unwrap();
            assert!(Prepared::load_for(&record, &shell).is_none());
        }

        // An older mise didn't record the root.
        make(&old).save(&record, &shell).unwrap();
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
        value.as_object_mut().unwrap().remove("store").unwrap();
        write(&record, &value.to_string());
        assert!(Prepared::load(&record).is_some());
        assert!(Prepared::load_for(&record, &shell).is_none());
    }

    /// The slot gets another identity, then the record another derivation.
    #[test]
    fn a_shell_is_found_while_an_edit_takes_over_its_slot() {
        let (_tmp, dir) = root();
        let runtime = dir.join("runtime");
        fs::create_dir(&runtime).unwrap();
        let project = dir.join("p");
        fs::create_dir(&project).unwrap();
        write(&project.join("flake.nix"), "{ }");
        let shell = shell(&project, false, "");
        let path = shell.record(runtime.parent().unwrap());
        let mut prepared = prepared(&project, reads(&[], &[]));
        prepared.save(&path, &shell).unwrap();
        prepared.drv = "b.drv".into();
        let (claimed, reading) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let claim = || {
                    claimed.send(()).unwrap();
                    std::thread::sleep(Duration::from_millis(100));
                    Ok(true)
                };
                assert!(prepared.save_with(&path, &shell, claim).unwrap());
            });
            reading.recv().unwrap();
            let is_b = |found: &Prepared| (found.drv == "b.drv").then_some(());
            assert!(Prepared::load_with(&path, &shell, is_b).is_some());
        });
        // Without the slot there is no new record.
        prepared.drv = "c.drv".into();
        assert!(!prepared.save_with(&path, &shell, || Ok(false)).unwrap());
        let last = Prepared::load_for(&path, &shell).unwrap();
        assert_eq!(last.drv, "b.drv");
        // Only another record counts, and only for that slot and derivation.
        let named = |ours: &Path, n, drv| is_named_by_another(ours, n, |is| is == drv, true);
        let other = path.with_file_name("other.json");
        assert!(named(&other, 3, "b.drv"));
        assert!(!named(&path, 3, "b.drv"));
        assert!(!named(&other, 4, "b.drv") && !named(&other, 3, "a.drv"));
    }

    #[test]
    fn a_record_of_a_command_gives_way_to_one_of_a_project() {
        let (_tmp, dir) = root();
        let runtime = dir.join("runtime");
        fs::create_dir(&runtime).unwrap();
        let project = dir.join("p");
        fs::create_dir(&project).unwrap();
        write(&project.join("flake.nix"), "{ }");
        let shell = shell(&project, false, "");
        let (ours, command) = (shell.record(&dir), shell.command_record(&dir));
        assert_ne!(ours, command);
        let prepared = prepared(&project, reads(&[], &[]));
        prepared.save(&command, &shell).unwrap();
        // `[flake]` and the prompt don't see it.
        assert!(Prepared::load(&ours).is_none());
        let other = ours.with_file_name("other.json");
        let other_command = ours.with_file_name("other.command.json");
        let named = |ours: &Path| is_named_by_another(ours, 3, |is| is == "a.drv", false);
        assert!(!named(&other) && named(&other_command));
        let kept = || {
            records(&runtime, true)
                .kept
                .into_values()
                .collect::<Vec<_>>()
        };
        assert_eq!(kept(), [KeptFor::Command]);
        prepared.save(&ours, &shell).unwrap();
        assert!(named(&other) && named(&other_command));
        assert_eq!(kept(), [KeptFor::Project]);

        // It is kept for less long.
        for path in [&ours, &command] {
            let file = fs::File::options().write(true).open(path).unwrap();
            file.set_modified(SystemTime::now() - KEEP_COMMAND - NOTE)
                .unwrap();
        }
        assert_eq!(kept(), [KeptFor::Project]);
        assert!(ours.exists() && !command.exists());
    }

    #[test]
    fn an_install_forgets_the_commands_of_its_project_only() {
        let (_tmp, dir) = root();
        fs::create_dir(dir.join("runtime")).unwrap();
        let mut records = vec![];
        for name in ["p", "p/nix", "q"] {
            let project = dir.join(name);
            fs::create_dir(&project).unwrap();
            write(&project.join("flake.nix"), "{ }");
            let shell = shell(&project, false, "");
            let prepared = prepared(&project, reads(&[], &[]));
            for path in [shell.record(&dir), shell.command_record(&dir)] {
                prepared.save(&path, &shell).unwrap();
                records.push(path);
            }
        }
        let left = || records.iter().map(|path| path.exists()).collect::<Vec<_>>();
        fs::create_dir(dir.join("other")).unwrap();
        forget_commands(&dir, &dir.join("other"));
        assert_eq!(left(), [true; 6]);
        forget_commands(&dir, &dir.join("p"));
        assert_eq!(left(), [true, false, true, false, true, true]);
        forget_commands(&dir, &dir.join("q/src"));
        assert_eq!(left(), [true, false, true, false, true, false]);
    }

    /// An older use counts for the cleanup only where nothing newer is known.
    #[test]
    fn a_forgotten_command_leaves_its_last_use() {
        let (_tmp, dir) = root();
        let runtime = dir.join("runtime");
        fs::create_dir_all(runtime.join("l/03")).unwrap();
        let project = dir.join("p");
        fs::create_dir(&project).unwrap();
        write(&project.join("flake.nix"), "{ }");
        let shell = shell(&project, false, "");
        let path = shell.command_record(&dir);
        // As of a slot with shared inputs.
        let mut prepared = prepared(&project, reads(&[], &[]));
        prepared.drv = slots::shared_identity("a.drv");
        let id = runtime.join("l/03.id");
        write(&id, &hex::encode(Sha256::digest(&prepared.drv)));
        let receipt = super::super::super::runtime::receipt_file(&runtime, "shell:a.drv");
        write(&receipt, "{}");
        let set = |path: &Path, time| {
            let file = fs::File::options().write(true).open(path).unwrap();
            file.set_modified(time).unwrap();
        };
        let time = |path: &Path| path.metadata().unwrap().modified().unwrap();
        let (old, new) = (SystemTime::UNIX_EPOCH, SystemTime::now() - NOTE);
        for (kept, used) in [(old, new), (new, old)] {
            prepared.save(&path, &shell).unwrap();
            set(&path, used);
            set(&id, kept);
            set(&receipt, kept);
            forget_commands(&dir, &project);
            assert!(!path.exists());
            assert_eq!((time(&id), time(&receipt)), (new, new));
        }
    }

    /// The files were not checked for it since.
    #[test]
    fn a_command_does_not_save_a_forgotten_record_again() {
        let (_tmp, dir) = root();
        fs::create_dir(dir.join("runtime")).unwrap();
        let project = dir.join("p");
        fs::create_dir(&project).unwrap();
        write(&project.join("flake.nix"), "{ }");
        let shell = shell(&project, false, "");
        let path = shell.command_record(&dir);
        prepared(&project, reads(&[], &[]))
            .save(&path, &shell)
            .unwrap();
        let last = Prepared::load_for(&path, &shell).unwrap();
        let again = || last.save_with(&path, &shell, || Ok(last.is_recorded(&path)));
        assert!(again().unwrap());
        forget_commands(&dir, &project);
        assert!(!again().unwrap());
        assert!(!path.exists());
        // An install that prepared the shell has given it a slot of its own.
        let mut newer = last.clone();
        newer.slot += 1;
        newer.save(&path, &shell).unwrap();
        assert!(!again().unwrap());
        assert_eq!(Prepared::load(&path).unwrap().slot, newer.slot);
    }

    /// The same shell gets another slot too: see
    /// [super::super::slots::acquire].
    #[test]
    fn the_slot_of_a_replaced_record_counts_as_used_then() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = tmp.path().canonicalize().unwrap().join("runtime");
        fs::create_dir_all(runtime.join("l/03")).unwrap();
        let project = tmp.path().join("p");
        fs::create_dir(&project).unwrap();
        write(&project.join("flake.nix"), "{ }");
        let shell = shell(&project, false, "");
        let path = shell.record(runtime.parent().unwrap());
        let mut prepared = prepared(&project, reads(&[], &[]));
        prepared.save(&path, &shell).unwrap();
        let id = runtime.join("l/03.id");
        fs::write(&id, hex::encode(Sha256::digest(&prepared.drv))).unwrap();
        let file = fs::File::options().write(true).open(&id).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH).unwrap();
        prepared.save(&path, &shell).unwrap();
        assert!(unused_for(&id).unwrap() > NOTE);
        prepared.slot += 1;
        prepared.save(&path, &shell).unwrap();
        assert!(unused_for(&id).unwrap() < NOTE);
    }

    #[test]
    fn a_record_keeps_its_slot_while_it_is_used_and_its_flake_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = tmp.path().canonicalize().unwrap().join("runtime");
        fs::create_dir(&runtime).unwrap();
        let project = tmp.path().join("p");
        fs::create_dir(&project).unwrap();
        write(&project.join("flake.nix"), "{ }");
        let shell = shell(&project, false, "");
        let path = shell.record(tmp.path());
        assert_eq!(records(&runtime, true).kept.len(), 0);
        prepared(&project, reads(&[], &[]))
            .save(&path, &shell)
            .unwrap();
        let kept = |drv: &str| {
            records(&runtime, true)
                .kept
                .contains_key(&(3, drv.to_string()))
        };
        assert!(kept("a.drv"));
        // Another shell's record can name the slot it had before.
        let mut other = prepared(&project, reads(&[], &[]));
        other.drv = "b.drv".into();
        other
            .save(&path.with_file_name("other.json"), &shell)
            .unwrap();
        assert!(kept("a.drv") && kept("b.drv"));
        fs::remove_file(path.with_file_name("other.json")).unwrap();
        assert!(
            watched_by(&path)
                .iter()
                .any(|p| p.ends_with("runtime/l/03.id"))
        );

        let age = |by: Duration| {
            let file = fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(SystemTime::now() - by).unwrap();
        };
        age(KEEP + NOTE);
        note_use(&path);
        assert_eq!(records(&runtime, true).kept.len(), 1);
        fs::remove_file(project.join("flake.nix")).unwrap();
        assert_eq!(records(&runtime, true).kept.len(), 0);
        assert!(!path.exists());
    }

    #[test]
    fn a_flake_is_not_gone_while_its_disk_may_be_missing() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let project = base.join("disk/work/p");
        fs::create_dir_all(&project).unwrap();
        write(&project.join("flake.nix"), "{ }");
        let here = prepared(&project, reads(&[], &[]));
        let mut elsewhere = here.clone();
        elsewhere.device = here.device.map(|device| device + 1);
        let gone = || (here.is_gone(), elsewhere.is_gone());
        assert_eq!(gone(), (false, false));
        fs::remove_dir_all(&project).unwrap();
        assert_eq!(gone(), (true, false));
        fs::remove_dir_all(base.join("disk")).unwrap();
        assert_eq!(gone(), (true, false));
        // The folder around it has other things, as /Volumes on a Mac.
        fs::create_dir_all(base.join("disk/work/other")).unwrap();
        assert_eq!(gone(), (true, false));
        // An empty mount point.
        fs::create_dir(&project).unwrap();
        assert_eq!(gone(), (true, false));
        // From a mise that didn't note the disk.
        elsewhere.device = None;
        assert!(!elsewhere.is_gone());
        // A link into something that isn't there now.
        std::os::unix::fs::symlink(base.join("no"), project.join("flake.nix")).unwrap();
        assert!(!here.is_gone());
    }

    #[test]
    fn a_flake_in_a_folder_without_access_is_not_gone() {
        // Root has access anyway.
        if nix::unistd::geteuid().is_root() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let (_temp, base) = root();
        let project = base.join("work/p");
        fs::create_dir_all(&project).unwrap();
        write(&project.join("flake.nix"), "{ }");
        let record = prepared(&project, reads(&[], &[]));
        for closed in [&project, &base.join("work")] {
            let access = |mode| {
                fs::set_permissions(closed, fs::Permissions::from_mode(mode)).unwrap();
            };
            access(0o000);
            let is_gone = record.is_gone();
            access(0o755);
            assert!(!is_gone, "{}", closed.display());
        }
    }

    #[test]
    fn a_record_that_can_not_be_read_stays_and_is_named() {
        let (_temp, base) = root();
        let runtime = base.join("runtime");
        let project = base.join("p");
        fs::create_dir(&runtime).unwrap();
        fs::create_dir(&project).unwrap();
        write(&project.join("flake.nix"), "{ }");
        let shell = shell(&project, false, "");
        let path = shell.record(&base);
        let record = prepared(&project, reads(&[], &[]));
        record.save(&path, &shell).unwrap();
        assert!(records(&runtime, true).complete().is_ok());
        let mut newer = record.clone();
        newer.format = 99;
        for text in ["{", &serde_json::to_string(&newer).unwrap()] {
            write(&path, text);
            let err = records(&runtime, true).complete().map(drop).unwrap_err();
            assert!(err.to_string().contains(path.to_str().unwrap()), "{err}");
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
            // It may name any slot.
            let other = path.with_file_name("other.json");
            assert!(is_named_by_another(&other, 3, |_| true, true));
        }
    }

    #[test]
    fn a_record_of_a_newer_mise_keeps_only_its_own_slot() {
        let (_temp, base) = root();
        let runtime = base.join("runtime");
        let shells = runtime.join("shells");
        fs::create_dir_all(&shells).unwrap();
        fs::create_dir_all(runtime.join("l/03")).unwrap();
        let path = shells.join("a.json");
        let now = SystemTime::now();
        write(
            &path,
            r#"{"format": 99, "slot": 3, "drv": "a.drv", "new": 1}"#,
        );
        // The slot has another shell, so `slot` may mean something else by now.
        assert!(records(&runtime, true).complete().is_err());
        write(
            &runtime.join("l/03.id"),
            &hex::encode(Sha256::digest("a.drv")),
        );
        let found = records(&runtime, true).complete().unwrap();
        assert_eq!(
            found.kept,
            [((3, "a.drv".to_string()), KeptFor::Project)].into()
        );
        assert!(path.exists());
        let named =
            |n, drv: &str| is_named_by_another(&shells.join("b.json"), n, |is| is == drv, true);
        assert!(named(3, "a.drv") && !named(4, "a.drv") && !named(3, "b.drv"));

        let text = warning(&runtime, now).unwrap();
        assert!(
            text.contains("newer mise") && !text.contains("delete it"),
            "{text}"
        );
        assert!(text.contains(path.to_str().unwrap()), "{text}");
        // At most once a day.
        assert_eq!(warning(&runtime, now), None);
        write(&path, "damaged");
        let text = warning(&runtime, now + NOTE).unwrap();
        assert!(
            text.contains("no longer clean up all") && text.contains("delete it"),
            "{text}"
        );
        fs::remove_file(&path).unwrap();
        assert_eq!(warning(&runtime, now + NOTE * 2), None);
    }

    /// An older mise reads format 1 and ignores fields it does not know.
    #[test]
    fn a_record_with_a_separate_input_is_not_for_an_older_mise() {
        let (_tmp, dir) = root();
        write(&dir.join("flake.nix"), "{ }");
        let path = dir.join("record.json");
        let mut record = prepared(&dir, reads(&[], &[]));
        let mut written = |separate: &[&str], format: u32| {
            record.separate = separate.iter().map(|text| text.to_string()).collect();
            record.format = format;
            write(&path, &serde_json::to_string(&record).unwrap());
            (
                fs::read_to_string(&path).unwrap().contains("separate"),
                Prepared::load(&path).map(|record| record.separate),
            )
        };
        assert_eq!(written(&[], 1), (false, Some(vec![])));
        assert_eq!(written(&["pin"], 2), (true, Some(vec!["pin".into()])));
        // A record that would hide the warning from one of them is not used.
        assert_eq!(written(&["pin"], 1), (true, None));
        assert_eq!(written(&[], 2), (false, None));
        assert_eq!((format_with(&[]), format_with(&["pin".into()])), (1, 2));
    }

    /// What the prompt showed is known by its mark. See [Prepared::mark].
    #[test]
    fn a_separate_input_is_new_to_another_terminal_shell_and_lock() {
        let (_tmp, root) = root();
        let dir = root.join("p");
        fs::create_dir(&dir).unwrap();
        fs::create_dir(root.join("runtime")).unwrap();
        write(&dir.join("flake.nix"), "{ }");
        let lock = |text: &str| write(&dir.join("flake.lock"), text);
        lock("{ }");
        let shell = shell(&dir, true, "");
        let path = shell.record(&root);
        // As `mise install` leaves it.
        let install = |drv: &str| {
            let mut record = prepared(&dir, reads(&[], &[]));
            record.separate = vec!["pin".into()];
            record.format = format_with(&record.separate);
            record.secret = new_secret();
            record.drv = drv.into();
            record.save(&path, &shell).unwrap();
            Prepared::load(&path).unwrap()
        };
        let first = install("a.drv");
        let mark = first.mark("pin", 1);
        assert_eq!(first.mark("pin", 1), mark);
        assert_ne!(first.mark("pin", 2), mark);
        assert_ne!(first.mark("other", 1), mark);
        // Prepared again from the same lock, as a command can do each time.
        assert_eq!(install("a.drv").mark("pin", 1), mark);

        lock("{ \"nodes\": { } }");
        let edited = first.mark("pin", 1);
        assert_ne!(edited, mark);
        assert_eq!(first.mark("pin", 1), edited);
        // Edited again before the shell is prepared again.
        lock("{ \"nodes\": { }, \"version\": 7 }");
        assert!(![&mark, &edited].contains(&&first.mark("pin", 1)));
        fs::remove_file(dir.join("flake.lock")).unwrap();
        assert!(![&mark, &edited].contains(&&first.mark("pin", 1)));
        lock("{ \"nodes\": { } }");
        let changed = install("a.drv").mark("pin", 1);
        assert_ne!(changed, mark);
        assert_ne!(install("b.drv").mark("pin", 1), changed);
        // Without the secret, a project could work it out.
        let mut guess = first.clone();
        lock("{ }");
        assert_eq!(first.mark("pin", 1), mark);
        guess.secret.clear();
        assert_ne!(guess.mark("pin", 1), mark);
    }

    /// The prompt must not wait for a file that became a pipe.
    #[test]
    fn a_file_that_became_a_pipe_has_changed() {
        let (_tmp, dir) = root();
        for name in ["flake.nix", "flake.lock", "shell.nix"] {
            write(&dir.join(name), "{ }");
        }
        let record = prepared(&dir, reads(&["shell.nix"], &[]));
        assert_eq!(record.changed(), None);
        let changed = || {
            let (record, (send, changed)) = (record.clone(), std::sync::mpsc::channel());
            std::thread::spawn(move || send.send(record.changed().map(str::to_string)));
            changed
                .recv_timeout(Duration::from_secs(20))
                .expect("waits for the file")
        };
        for name in ["flake.nix", "flake.lock", "shell.nix"] {
            let path = dir.join(name);
            fs::remove_file(&path).unwrap();
            nix::unistd::mkfifo(&path, nix::sys::stat::Mode::S_IRWXU).unwrap();
            assert_eq!(changed().as_deref(), Some(name));
            // One that was there before evaluation is not known either.
            assert_eq!(inspect(&path).0, State::Unknown);
            fs::remove_file(&path).unwrap();
            write(&path, "{ }");
            assert_eq!(changed(), None);
        }
    }

    /// The prompt must not wait for a lock that is no regular file.
    #[test]
    fn a_lock_that_cannot_be_read_is_new_each_time() {
        let (_tmp, root) = root();
        write(&root.join("flake.nix"), "{ }");
        let path = root.join("flake.lock");
        let record = prepared(&root, reads(&[], &[]));
        let mark = || {
            let (record, (send, marks)) = (record.clone(), std::sync::mpsc::channel());
            std::thread::spawn(move || send.send(record.mark("pin", 1)));
            marks
                .recv_timeout(Duration::from_secs(20))
                .expect("waits for the lock")
        };
        let link_to = |target: &Path| {
            let _ = fs::remove_file(&path);
            std::os::unix::fs::symlink(target, &path).unwrap();
        };
        nix::unistd::mkfifo(&path, nix::sys::stat::Mode::S_IRWXU).unwrap();
        assert_ne!(mark(), mark());
        let pipe = root.join("pipe");
        fs::rename(&path, &pipe).unwrap();
        for target in [&pipe, Path::new("/dev/zero"), &root, &path] {
            link_to(target);
            assert_ne!(mark(), mark(), "{}", target.display());
        }

        let real = root.join("real.lock");
        write(&real, "{ }");
        link_to(&real);
        let linked = mark();
        assert_eq!(mark(), linked);
        let file = fs::File::options().write(true).open(&real).unwrap();
        file.set_len(4 << 20).unwrap();
        assert_eq!(mark(), mark());
        file.set_len((4 << 20) + 1).unwrap();
        assert_ne!(mark(), mark());
        fs::remove_file(&path).unwrap();
        write(&path, "{ }");
        assert_eq!(mark(), linked);
    }

    #[test]
    fn a_record_is_only_reused_for_the_same_shell_and_conditions() {
        let (_tmp, dir) = root();
        write(&dir.join("flake.nix"), "{ }");
        let shell = shell(&dir, true, "");
        let first = prepared(&dir, reads(&[], &[]));
        // As a mise saved it that recorded no conditions.
        let mut old = serde_json::to_value(&first).unwrap();
        old.as_object_mut().unwrap().remove("conditions");
        old.as_object_mut().unwrap().remove("build");
        let old: Prepared = serde_json::from_value(old).unwrap();
        assert!(!old.is_of("a.drv", "default", "now"));

        let record = first.made_with("now".into(), Some("ab12".into()));
        assert!(record.is_of("a.drv", "default", "now"));
        assert!(!record.is_of("b.drv", "default", "now"));
        assert!(!record.is_of("a.drv", "ci", "now"));
        assert!(!record.is_of("a.drv", "default", "later"));

        // The next record of it follows what the last evaluation read.
        write(&dir.join("new.nix"), "1");
        let project = project(&dir, true);
        let now = reads(&["new.nix"], &[""]);
        assert!(record.has_reads(&shell, &reads(&["flake.nix"], &[])));
        assert!(!record.has_reads(&shell, &now));
        let again = record.read_again(&shell, &source(&project, now.clone()), vec![]);
        assert!(again.has_reads(&shell, &now) && again.is_unchanged(&shell));
        assert!(again.is_of("a.drv", "default", "now"));
        assert_eq!(again.build, record.build);
        let more = Reads { more: true, ..now };
        assert!(!again.has_reads(&shell, &more));
    }

    /// Without the warnings in the record, later commands and the prompt would use the
    /// shell silently.
    #[test]
    fn a_reused_shell_keeps_its_separate_inputs() {
        let (_tmp, root) = root();
        let dir = root.join("p");
        fs::create_dir(&dir).unwrap();
        fs::create_dir(root.join("runtime")).unwrap();
        write(&dir.join("flake.nix"), "{ }");
        write(&dir.join("flake.lock"), "{ }");
        let shell = shell(&dir, true, "");
        let path = shell.record(&root);
        let project = project(&dir, true);
        let pin = vec!["pin".to_string()];
        let first = Prepared::new(
            &shell,
            &source(&project, reads(&[], &[])),
            ("a.drv", "default", 3),
            &BTreeMap::new(),
            pin.clone(),
        )
        .made_with("now".into(), None);
        first.save(&path, &shell).unwrap();
        write(&dir.join("flake.nix"), "{ } # edited");
        let read = |separate| {
            let last = Prepared::load_for(&path, &shell).unwrap();
            let again = last.read_again(
                &shell,
                &source(&project, reads(&["flake.nix"], &[])),
                separate,
            );
            again.save(&path, &shell).unwrap();
            Prepared::load_for(&path, &shell).unwrap()
        };
        let again = read(pin.clone());
        assert!(again.is_unchanged(&shell) && again.is_of("a.drv", "default", "now"));
        assert_eq!((again.format, &again.separate), (SEPARATE_FORMAT, &pin));
        assert_eq!(again.notices(&shell).len(), 1);
        // The evaluation decides, not the last record.
        let none = read(vec![]);
        assert_eq!((none.format, none.separate.len()), (FORMAT, 0));
        assert_eq!(read(pin.clone()).separate, pin);
    }

    #[test]
    fn only_a_variable_lost_since_the_user_was_told_is_said() {
        let _guard = crate::test::SettingsGuard::lock();
        let (_tmp, dir) = root();
        write(&dir.join("flake.nix"), "{ }");
        let mut record = prepared(&dir, reads(&[], &[]));
        for name in ["PYTHONPATH", "PYTHONSTARTUP"] {
            record.variables.insert(name.into(), "/x".into());
        }
        let env = record.env(&dir, FlakePosition::Top);
        let shell = shell(&dir, true, "");
        let lost = |told: Option<&[&str]>| {
            let told = told.map(|told| told.iter().map(|name| name.to_string()).collect());
            record.clone().with_told(told).lost(&shell, &env)
        };
        let all = record.left_out(&shell, &env).unwrap();
        let said = lost(Some(&["PYTHONSTARTUP"])).unwrap();
        assert!(said.text.contains("no longer sets PYTHONPATH without"));
        assert!(!said.text.contains("PYTHONSTARTUP"));
        // So that a prompt that has listed all has said it too.
        assert_eq!(said.mark, all.mark);
        assert_eq!(lost(Some(&["PYTHONPATH", "PYTHONSTARTUP"])), None);
        // The record of an older mise.
        assert_eq!(lost(None), None);
        let json = serde_json::to_string(&record).unwrap();
        assert!(!json.contains("told"));

        let project = project(&dir, true);
        let record = record.with_told(Some(vec!["PYTHONSTARTUP".into()]));
        let again = (record.clone().with_hook(true)).read_again(
            &shell,
            &source(&project, reads(&[], &[])),
            vec![],
        );
        assert_eq!((&again.told, again.has_hook), (&record.told, Some(true)));

        // While warnings are hidden, what the user was told stays. The first record has what
        // was left out then, so that a library path that applied is missed later.
        assert_eq!(record.told_with(&env, false), record.told);
        assert_eq!(record.told_with(&env, true).unwrap().len(), 2);
        let first = record.with_told(None).told_with(&env, false).unwrap();
        assert_eq!(first, ["PYTHONPATH", "PYTHONSTARTUP"]);
    }

    #[test]
    fn a_left_out_library_path_says_what_may_fail() {
        let _guard = crate::test::SettingsGuard::lock();
        let (_tmp, dir) = root();
        write(&dir.join("flake.nix"), "{ }");
        let mut record = prepared(&dir, reads(&[], &[]));
        record.variables.insert("PYTHONSTARTUP".into(), "/x".into());
        let said = |record: &Prepared| {
            // Not the default shell of the test's own directory.
            let shell = shell(&dir, false, "group.ci");
            let env = record.env(&dir, FlakePosition::Top);
            record.left_out(&shell, &env).unwrap()
        };
        let text = said(&record).text;
        assert!(text.ends_with("only with --hook: PYTHONSTARTUP"));
        record
            .variables
            .insert("LD_LIBRARY_PATH".into(), "/x".into());
        // The variable does nothing on macOS.
        let is_linux = cfg!(target_os = "linux");
        let command = format!(
            "`mise exec --flake='{}#group.ci' --hook -- COMMAND`",
            dir.display()
        );
        let unknown = said(&record);
        assert!(
            (unknown.text).contains("only with --hook: LD_LIBRARY_PATH, PYTHONSTARTUP"),
            "{}",
            unknown.text
        );
        assert_eq!(unknown.text.contains("numpy"), is_linux);
        assert_eq!(
            unknown.text.contains("If the shell has a `shellHook`"),
            is_linux
        );
        assert_eq!(unknown.text.contains(&command), is_linux);
        let with = said(&record.clone().with_hook(true));
        assert_eq!(with.text.ends_with(&command), is_linux, "{}", with.text);
        // Without a hook, --hook applies nothing.
        let without = said(&record.with_hook(false));
        assert!(!without.text.contains("mise exec"), "{}", without.text);
        assert!(
            (without.text).contains("which are left out: LD_LIBRARY_PATH, PYTHONSTARTUP"),
            "{}",
            without.text
        );
        assert_eq!(
            without.text.contains("or set LD_LIBRARY_PATH in [env]"),
            is_linux
        );
        // A terminal says it once.
        assert_eq!((&with.mark, &without.mark), (&unknown.mark, &unknown.mark));
    }

    #[test]
    fn a_shell_has_the_flag_that_selects_it() {
        let nearest = Path::new("/p");
        let flag = |dir: &str, explicit, name: &str| {
            shell(Path::new(dir), explicit, name).flag_from(Some(nearest))
        };
        for (dir, explicit, name, expected) in [
            ("/p", false, "", "--flake"),
            ("/p", false, "default", "--flake"),
            ("/p", false, "ci", "--flake='.#ci'"),
            ("/p", false, "group.default", "--flake='.#group.default'"),
            ("/p", false, "it's", r"--flake='.#it'\''s'"),
            ("/p", true, "", "--flake=path:/p"),
            ("/p/nix", false, "", "--flake=/p/nix"),
            ("/p/nix", false, "ci", "--flake='/p/nix#ci'"),
            ("/p/a b", false, "", "--flake='/p/a b'"),
        ] {
            assert_eq!(flag(dir, explicit, name).as_deref(), Some(expected));
        }
        for (dir, name) in [("/p", "a`b"), ("/p/a#b", ""), ("/p/a\nb", "ci")] {
            assert_eq!(flag(dir, false, name), None, "{dir}#{name}");
        }
        let elsewhere = shell(nearest, false, "").flag_from(None);
        assert_eq!(elsewhere.as_deref(), Some("--flake=/p"));
    }

    #[test]
    fn using_a_shell_counts_as_using_its_local_build() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("p");
        let build = tmp.path().join("runtime/local/ab12");
        for dir in [&project, &build] {
            fs::create_dir_all(dir).unwrap();
        }
        write(&project.join("flake.nix"), "{ }");
        let record = |build: &str| {
            prepared(&project, reads(&[], &[])).made_with("now".into(), Some(build.into()))
        };
        let origin = Origin::new((&project, b""), "source", "default", "shell").unwrap();
        origin.write(&build).unwrap();
        let used = || Origin::read(&build).unwrap().unwrap().1;
        let set = |time| {
            let file = build.read_dir().unwrap().next().unwrap().unwrap().path();
            let file = fs::File::options().write(true).open(file).unwrap();
            file.set_modified(time).unwrap();
            used()
        };
        let days = |days: u64| Duration::from_secs(days * 24 * 60 * 60);
        let old = set(SystemTime::now() - days(8));
        record("../local/ab12").note_build(tmp.path());
        assert_eq!(used(), old);
        record("ab12").note_build(tmp.path());
        assert!(used() > SystemTime::now() - days(1));
        // Not at every command, and never back in time.
        for time in [SystemTime::now() - days(1) / 2, SystemTime::now() + days(3)] {
            let time = set(time);
            record("ab12").note_build(tmp.path());
            assert_eq!(used(), time);
        }
        assert_eq!(Origin::read(&build).unwrap().unwrap().0, origin);
        // A build that was removed doesn't come back.
        fs::remove_dir_all(&build).unwrap();
        record("ab12").note_build(tmp.path());
        assert!(!build.exists());
    }

    #[test]
    fn each_selection_has_its_own_record() {
        let record = |dir: &str, explicit, name| {
            shell(Path::new(dir), explicit, name).record(Path::new("/r"))
        };
        assert_eq!(record("/p", false, ""), record("/p/", false, "default"));
        assert_ne!(record("/p", false, ""), record("/p", false, "ci"));
        assert_ne!(record("/p", false, ""), record("/p", true, ""));
        assert_ne!(record("/p", false, ""), record("/q", false, ""));
    }
}
