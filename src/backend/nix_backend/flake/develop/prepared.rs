//! What is left of a prepared development shell: the environment its setup
//! exported, the slot that holds its inputs, and the state of the files its
//! evaluation read. `mise activate` applies it at the prompt from this record
//! alone, without a snapshot, an evaluation or a process.
//!
//! Records are in the Nix root's private runtime directory. Each keeps its
//! slot from being filled for another shell, since the shells of the user name
//! the slot's paths and hold no lock.
use super::super::super::roots::{NixRoot, slots::SLOTS};
use super::super::evaluations::Reads;
use super::super::project::{self, Location};
use super::super::{authorize, ensure_enabled, parse_reference};
use super::slots;
use crate::config::Config;
use crate::file::display_path;
use crate::flake::{Activation, Selection, Watch};
use crate::toolset::{FlakeEnv, FlakePosition};
use eyre::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

const SHELLS: &str = "runtime/shells";
/// Records of another format are ignored: the shell is prepared again.
const FORMAT: u32 = 1;
/// How long a record keeps its slot after it was last used.
const KEEP: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// Uses closer together than this are not noted, so that the prompt writes
/// nothing.
const NOTE: Duration = Duration::from_secs(24 * 60 * 60);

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

    pub(super) fn record(&self, root: &Path) -> PathBuf {
        let mut sha = Sha256::new();
        sha.update(self.dir.as_os_str().as_encoded_bytes());
        sha.update([0, u8::from(self.explicit_path)]);
        sha.update(self.name.as_bytes());
        let key = hex::encode(sha.finalize());
        root.join(SHELLS).join(format!("{}.json", &key[..32]))
    }

    pub(super) fn position(&self, selection: &Selection) -> FlakePosition {
        position(&self.dir, selection)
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

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Prepared {
    format: u32,
    /// Another mise can evaluate the same source to another shell.
    mise: String,
    pub(super) drv: String,
    pub(super) attribute: String,
    pub(super) dir: PathBuf,
    /// The source root that `reads` is relative to.
    root: PathBuf,
    slot: usize,
    variables: BTreeMap<String, String>,
    reads: Vec<Read>,
    /// Which of `reads` the Git index had, if it decides what is in the source.
    index: Option<String>,
    /// The shell also depends on whole directories, the Git revision or the
    /// hash of the source, which only an evaluation compares.
    more: bool,
}

/// A path that evaluation read.
#[derive(Debug, Serialize, Deserialize)]
struct Read {
    path: String,
    state: State,
    stamp: Option<Stamp>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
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
    } else {
        fs::read(path).map_or(State::Unknown, |contents| State::File {
            sha256: hex::encode(Sha256::digest(contents)),
            executable: meta.mode() & 0o100 != 0,
        })
    };
    (state, Some(Stamp::new(&meta)))
}

/// A digest of the names in `path` that a flake is likely to load. The source
/// root collects build output and editor files, so there only Nix files count.
fn listing(path: &Path, is_root: bool) -> State {
    let Ok(entries) = path.read_dir() else {
        return State::Missing;
    };
    let names: BTreeSet<_> = entries
        .flatten()
        .map(|entry| entry.file_name())
        .filter(|name| {
            let name = name.to_string_lossy();
            if is_root {
                name.ends_with(".nix")
            } else {
                !name.starts_with('.') && !name.ends_with('~')
            }
        })
        .collect();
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
    /// The state of `path` now, if nothing changed it since `started`, when
    /// the evaluated snapshot was not taken yet.
    fn entry(root: &Path, path: String, started: SystemTime) -> Self {
        let (mut state, stamp) = inspect(&below(root, &path));
        if state != State::Dir && stamp.as_ref().is_some_and(|s| s.changed_since(started)) {
            state = State::Unknown;
        }
        Self { path, state, stamp }
    }

    fn listed(root: &Path, path: String) -> Self {
        let host = below(root, &path);
        Self {
            state: listing(&host, path.is_empty()),
            stamp: host.symlink_metadata().ok().as_ref().map(Stamp::new),
            path,
        }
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

impl Prepared {
    pub(super) fn new(
        shell: &Shell,
        (reads, started): (&Reads, SystemTime),
        index: impl FnOnce(&mut dyn Iterator<Item = &str>) -> Option<String>,
        (drv, attribute, slot): (&str, &str, usize),
        variables: &BTreeMap<String, String>,
    ) -> Self {
        let source_root = &shell.root;
        let mut entries = reads.entries.clone();
        // Whatever evaluation reported, the flake and its lock decide the shell.
        if let Ok(flake) = shell.dir.strip_prefix(source_root) {
            for name in ["flake.nix", "flake.lock"] {
                entries.extend(flake.join(name).to_str().map(str::to_string));
            }
        }
        let entries = entries
            .into_iter()
            .map(|path| Read::entry(source_root, path, started));
        let listings = reads
            .listings
            .iter()
            .map(|path| Read::listed(source_root, path.clone()));
        let more = reads.more;
        let reads: Vec<Read> = entries.chain(listings).collect();
        Self {
            format: FORMAT,
            mise: env!("CARGO_PKG_VERSION").to_string(),
            drv: drv.to_string(),
            attribute: attribute.to_string(),
            dir: shell.dir.clone(),
            root: source_root.to_path_buf(),
            slot,
            variables: variables.clone(),
            index: index(&mut reads.iter().map(|read| read.path.as_str())),
            reads,
            more,
        }
    }

    /// Save the record. The caller still holds the slot, so no other shell
    /// can take it before the record keeps it.
    pub(super) fn save(&self, path: &Path) -> Result<()> {
        let dir = path.parent().unwrap();
        super::super::runtime::private_dir(dir)?;
        // Created readable by the user alone: variables may be private.
        let temp = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(io::BufWriter::new(temp.as_file()), self)?;
        temp.persist(path).map_err(|err| err.error)?;
        Ok(())
    }

    pub(super) fn load(path: &Path) -> Option<Self> {
        let bytes = fs::read(path).ok()?;
        serde_json::from_slice::<Self>(&bytes)
            .ok()
            .filter(|prepared| prepared.format == FORMAT)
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
            && self.root == shell.root
            && self.changed().is_none()
            && self.has_index_of(shell)
    }

    /// Whether an [unchanged](Self::is_unchanged) shell can still differ from
    /// what evaluating again gives. One with a listed directory can:
    /// [listing] skips some names.
    pub(super) fn needs_evaluation(&self) -> bool {
        let listed = |read: &Read| matches!(read.state, State::Listing(_));
        self.more || self.reads.iter().any(listed)
    }

    /// Whether Git includes the same files: `git add` and `git rm --cached`
    /// change the source without touching them.
    fn has_index_of(&self, shell: &Shell) -> bool {
        if !shell.in_git {
            return self.index.is_none();
        }
        let paths = self.reads.iter().map(|read| read.path.as_str());
        self.index.is_some() && self.index == project::index_digest(&shell.root, paths)
    }

    pub(super) fn slot(&self) -> usize {
        self.slot
    }

    pub(super) fn env(self, position: FlakePosition) -> FlakeEnv {
        FlakeEnv {
            root: self.dir,
            shell: self.drv,
            variables: self.variables,
            trusted: false,
            position,
        }
    }
}

/// Note that the record at `path` is in use, so that it keeps its slot.
pub(super) fn note_use(path: &Path) {
    let old = |time: SystemTime| time.elapsed().is_ok_and(|age| age > NOTE);
    if path
        .metadata()
        .and_then(|meta| meta.modified())
        .is_ok_and(old)
        && let Err(err) = fs::File::options()
            .write(true)
            .open(path)
            .and_then(|file| file.set_modified(SystemTime::now()))
    {
        debug!("could not note the use of {}: {err}", path.display());
    }
}

/// The slots below `runtime` that records keep, by number and derivation.
/// Records that are unused for [KEEP], or whose flake is gone, are removed.
pub(super) fn kept_slots(runtime: &Path) -> BTreeMap<usize, String> {
    let mut kept = BTreeMap::new();
    let Ok(records) = runtime.join("shells").read_dir() else {
        return kept;
    };
    for entry in records.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let used = entry.metadata().and_then(|meta| meta.modified());
        let expired = used.is_ok_and(|time| time.elapsed().is_ok_and(|age| age > KEEP));
        match Prepared::load(&path) {
            Some(prepared) if !expired && prepared.dir.join("flake.nix").exists() => {
                kept.insert(prepared.slot, prepared.drv);
            }
            _ => {
                let _ = fs::remove_file(&path);
            }
        }
    }
    kept
}

/// The files that decide whether the record at `path` still holds, for
/// [Watch].
pub(crate) fn watched_by(path: &Path) -> Vec<PathBuf> {
    let Some(prepared) = Prepared::load(path) else {
        return vec![];
    };
    let id = path
        .ancestors()
        .nth(3)
        .map(|root| root.join(SLOTS).join(format!("{:02}.id", prepared.slot)));
    prepared
        .reads
        .iter()
        .filter(|read| read.state != State::Dir)
        .map(|read| below(&prepared.root, &read.path))
        .chain(id)
        .collect()
}

/// Why `shell` is not in the environment.
pub(super) fn not_prepared(shell: &Shell) -> String {
    format!("flake shell {shell} is not prepared. Run `mise install` to build it")
}

/// That the environment has `shell` as it was before `changed`.
pub(super) fn out_of_date(shell: &Shell, changed: &str) -> String {
    format!(
        "flake shell {shell} is out of date: {changed} changed. Run `mise install` to update it"
    )
}

/// Which variables the shell sets that are left out of the environment.
pub(super) fn left_out(attribute: &str, variables: &BTreeMap<String, String>) -> Option<String> {
    let code = crate::toolset::flake_layer::held_back(variables);
    (!code.is_empty()).then(|| {
        format!(
            "flake shell {attribute} sets variables that run code or affect what mise trusts, applied only with --hook: {}",
            code.join(", ")
        )
    })
}

/// The selected shell as last prepared, for the prompt. See
/// [crate::flake::activation].
pub(crate) fn activate(config: &Config, selection: &Selection) -> Activation {
    match last(config, selection) {
        Ok(activation) => activation,
        Err(err) => {
            let path = selection.reference.split('#').next().unwrap_or_default();
            let dir = Path::new(path.strip_prefix("path:").unwrap_or(path));
            Activation {
                env: None,
                notices: vec![format!("flake shell {}: {err:#}", selection.reference)],
                watch: Some(Watch::new(None, vec![dir.join("flake.nix")])),
            }
        }
    }
}

fn last(config: &Config, selection: &Selection) -> Result<Activation> {
    let shell = Shell::find(config, selection)?;
    let root = NixRoot::peek()?;
    let record = shell.record(&root);
    note_use(&record);
    // Before the record is read: a change meanwhile shows at the next prompt.
    let watch = Some(Watch::new(Some(record.clone()), vec![]));
    let prepared = Prepared::load(&record)
        .filter(|prepared| slots::is_filled(&root, prepared.slot, &prepared.drv));
    let Some(prepared) = prepared else {
        return Ok(Activation {
            env: None,
            notices: vec![not_prepared(&shell)],
            watch,
        });
    };
    let notices = prepared
        .changed()
        .map(|changed| out_of_date(&shell, changed))
        .into_iter()
        .chain(left_out(&prepared.attribute, &prepared.variables))
        .collect();
    let position = shell.position(selection);
    Ok(Activation {
        env: Some(Arc::new(prepared.env(position))),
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

    fn prepared(dir: &Path, reads: Reads) -> Prepared {
        // A file system can round times down by a clock tick.
        std::thread::sleep(Duration::from_millis(20));
        let shell = shell(dir, false, "default");
        let source = (&reads, SystemTime::now());
        let slot = ("a.drv", "default", 3);
        Prepared::new(&shell, source, |_| None, slot, &BTreeMap::new())
    }

    fn reads(entries: &[&str], listings: &[&str]) -> Reads {
        let set = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
        Reads {
            entries: set(entries),
            listings: set(listings),
            more: false,
        }
    }

    #[test]
    fn a_record_is_out_of_date_when_what_was_read_changed() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write(&dir.join("flake.nix"), "{ }");
        write(&dir.join("shell.nix"), "{ }");
        write(&dir.join("notes"), "a");
        let record = prepared(dir, reads(&["", "shell.nix", "absent.nix"], &[]));
        assert!(record.is_unchanged(&shell(dir, false, "")) && !record.needs_evaluation());

        let mut older = prepared(dir, reads(&[], &[]));
        older.mise = "2026.1.0".into();
        assert!(!older.is_unchanged(&shell(dir, false, "")));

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
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write(&dir.join("flake.nix"), "{ }");
        fs::create_dir(dir.join("shells")).unwrap();
        let record = prepared(dir, reads(&[], &["", "shells"]));
        write(&dir.join("build.log"), "");
        write(&dir.join("shells/.ci.nix.swp"), "");
        assert_eq!(record.changed(), None);
        // The digest skips names, so commands check with an evaluation.
        assert!(record.is_unchanged(&shell(dir, false, "")) && record.needs_evaluation());
        write(&dir.join("shells/ci.nix"), "");
        assert_eq!(record.changed(), Some("shells"));
        fs::remove_file(dir.join("shells/ci.nix")).unwrap();
        write(&dir.join("ci.nix"), "");
        assert_eq!(record.changed(), Some("."));
    }

    #[test]
    fn a_change_of_the_git_index_needs_an_evaluation() {
        use gix::index::{File, State, entry};
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        gix::init(&dir).unwrap();
        for name in ["flake.nix", "label"] {
            write(&dir.join(name), "");
        }
        let track = |names: &[&str]| {
            let hash = gix::hash::Kind::Sha1;
            let mut state = State::new(hash);
            for name in names {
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
        };
        track(&["flake.nix", "label"]);
        let mut shell = shell(&dir, false, "");
        shell.in_git = true;
        std::thread::sleep(Duration::from_millis(20));
        let record = Prepared::new(
            &shell,
            (&reads(&["label"], &[]), SystemTime::now()),
            |paths| project::index_digest(&dir, paths),
            ("a.drv", "default", 3),
            &BTreeMap::new(),
        );
        assert!(record.is_unchanged(&shell));
        track(&["flake.nix", "label", "unrelated"]);
        assert!(record.is_unchanged(&shell));
        track(&["flake.nix"]);
        assert_eq!(record.changed(), None);
        assert!(!record.is_unchanged(&shell));
    }

    #[test]
    fn a_file_changed_during_the_preparation_is_never_current() {
        let tmp = tempfile::tempdir().unwrap();
        let started = SystemTime::now() - Duration::from_secs(5);
        write(&tmp.path().join("flake.nix"), "{ }");
        let read = Read::entry(tmp.path(), "flake.nix".into(), started);
        assert!(!read.is_current(tmp.path()));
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
        assert_eq!(kept_slots(&runtime).len(), 0);
        prepared(&project, reads(&[], &[])).save(&path).unwrap();
        assert_eq!(kept_slots(&runtime)[&3], "a.drv");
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
        assert_eq!(kept_slots(&runtime).len(), 1);
        fs::remove_file(project.join("flake.nix")).unwrap();
        assert_eq!(kept_slots(&runtime).len(), 0);
        assert!(!path.exists());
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
