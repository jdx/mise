//! The inputs of flake shells that a binary cache signed, each once for all projects.
//!
//! [DIR] has their relocated copies. The name of each covers its whole closure, so a
//! project whose binary caches have another build of a dependency gets a copy of its
//! own. A slot (see [super::slots]) then has the shell's other inputs in [OWN], such as the
//! project itself, and in [LIST] the names of the shared ones that it uses.
//!
//! The list is there before anything is looked up or added, and leaves with what else
//! is in the slot, also when an older mise empties it. [collect] removes only what no list
//! names. So whatever keeps a slot keeps these too. Both happen under a lock, which
//! nobody holds while files are written.
//!
//! What is there never changes. If a file was damaged, no new shell uses it, and it is
//! not replaced either, since an open one can.
use crate::backend::nix_backend::roots::slots::{SLOTS, open_lock, slots};
use jdix_core::sealed;
use jdix_nix_build::{BuildError, DevShellPlan};
use jdix_relocate::{SharedObjects, remove_tree};
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Short, since the names in it have to be as long as those in `/nix/store`.
const DIR: &str = "runtime/i";
const LOCK: &str = "runtime/i.lock";
/// In [DIR]: the fingerprint of each copy.
const STATE: &str = ".jdix";
/// In `runtime`: copies that [collect] is removing.
const REMOVED: &str = "i-old-";
/// In a slot.
const LIST: &str = "shared";
const OWN: &str = "r";
const STAGE: &str = "new-";
// As for a slot itself (see super::slots).
const _: () = assert!("/runtime/l/00/r".len() <= "/.dXXXX/dYYYYYY/s".len());

/// The directory that holds everything a shell uses, for `NIX_STORE`: nixpkgs' linker
/// wrapper lets a program find only libraries below it.
pub(super) fn store(root: &Path) -> PathBuf {
    root.join("runtime")
}

/// The signed inputs of `plan` with their places in the shared directory. An error if they
/// can't be shared here.
pub(super) fn find(root: &Path, plan: &DevShellPlan) -> Result<SharedObjects, BuildError> {
    let dir = root.join(DIR);
    for path in [&store(root), &dir, &dir.join(STATE)] {
        super::super::runtime::private_dir(path).map_err(io::Error::other)?;
    }
    jdix_relocate::check_reusable_prefix(&dir)?;
    plan.shared_objects_by_closure(&dir)
}

/// Have all of `shared` in their places, checked, for the slot at `slot`, which the caller
/// holds. Returns the directory for the shell's other inputs.
pub(super) fn provide(root: &Path, shared: &SharedObjects, slot: &Path) -> io::Result<PathBuf> {
    let own = slot.join(OWN);
    super::super::runtime::private_dir(&own).map_err(io::Error::other)?;
    add(root, shared, slot)?;
    Ok(own)
}

/// The directories that can have the packages of the shell whose slot is at `slot`.
pub(super) fn places(root: &Path, slot: &Path) -> [PathBuf; 3] {
    [root.join(DIR), slot.join(OWN), slot.to_owned()]
}

/// Where the packages of one shell are: in its slot, or shared and in the slot's list.
pub(crate) struct Packages {
    slot: PathBuf,
    shared: PathBuf,
    names: BTreeSet<String>,
}

impl Packages {
    /// Those of the shell whose slot is at `slot`.
    pub(crate) fn of(slot: &Path) -> io::Result<Self> {
        let slot = slot.canonicalize()?;
        let root = slot.ancestors().nth(Path::new(SLOTS).iter().count() + 1);
        let root = root.ok_or(io::ErrorKind::NotFound)?;
        Ok(Self {
            shared: root.join(DIR),
            names: read_list(&slot.join(LIST))?,
            slot,
        })
    }

    /// Where each of them is.
    pub(crate) fn paths(&self) -> impl Iterator<Item = PathBuf> {
        let shared = self.names.iter().map(|name| self.shared.join(name));
        let own = [self.slot.clone(), self.slot.join(OWN)];
        let own = own
            .into_iter()
            .flat_map(crate::backend::nix_backend::packages_in);
        shared.chain(own.filter(|path| self.contain(path)))
    }

    /// Whether `path` is one of them or in one, going by the path alone.
    pub(crate) fn contain(&self, path: &Path) -> bool {
        fn first(path: &Path) -> Option<&str> {
            path.iter().next()?.to_str()
        }
        if let Ok(rest) = path.strip_prefix(&self.shared) {
            return first(rest).is_some_and(|name| self.names.contains(name));
        }
        let Ok(rest) = path.strip_prefix(&self.slot) else {
            return false;
        };
        // jdix's name for a package starts with an uppercase base32 digit, at least one and as
        // many as the length of the root leaves room for. mise's own names, such as [LIST],
        // [OWN] and a [STAGE], start with a lowercase letter.
        first(rest.strip_prefix(OWN).unwrap_or(rest))
            .is_some_and(|name| name.starts_with(|c| matches!(c, 'A'..='Z' | '2'..='7')))
    }
}

fn add(root: &Path, shared: &SharedObjects, slot: &Path) -> io::Result<()> {
    let dir = root.join(DIR);
    let state = dir.join(STATE);
    let (missing, left) = {
        let _lock = lock(root)?;
        write_list(slot, shared)?;
        (missing(shared, &dir)?, left_stages(slot)?)
    };
    for (path, _lock) in left {
        discard(&path);
    }
    if missing.is_empty() {
        return Ok(());
    }
    let (stage, _in_use) = stage(root, slot)?;
    let added = (|| {
        shared.relocate(&missing, &stage)?;
        let _lock = lock(root)?;
        let mut ours = BTreeSet::new();
        for (object, path) in shared.objects() {
            if !missing.contains(&object.store_path) {
                continue;
            }
            match sealed::rename_path_noreplace(&stage.join(path.file_name().unwrap()), path) {
                Ok(()) => {
                    ours.insert(object.store_path.clone());
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
        File::open(&dir)?.sync_all()?;
        shared.record(&ours, &state)?;
        // Another process added these meanwhile.
        let theirs = missing.difference(&ours).cloned().collect();
        match shared.check_some(theirs, &state, false)?.pop_first() {
            Some((path, err)) => Err(io::Error::other(format!("{path}: {err}"))),
            None => Ok(()),
        }
    })();
    discard(&stage);
    added
}

/// A directory for new inputs, in the slot, so that it leaves with it if this process is
/// stopped. It is locked while it is in use, and nobody sees it without the lock.
fn stage(root: &Path, slot: &Path) -> io::Result<(PathBuf, File)> {
    let _lock = lock(root)?;
    let stage = tempfile::Builder::new()
        .prefix(STAGE)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(slot)?;
    let in_use = File::open(stage.path())?;
    in_use.lock()?;
    Ok((stage.keep(), in_use))
}

/// Each [stage] in the slot whose process was stopped, locked. Others can be adding inputs
/// to the slot right now. The caller holds the lock of the shared directory.
fn left_stages(slot: &Path) -> io::Result<Vec<(PathBuf, File)>> {
    let mut left = Vec::new();
    for entry in slot.read_dir()? {
        let entry = entry?;
        let is_stage = (entry.file_name().to_str()).is_some_and(|name| name.starts_with(STAGE));
        if !is_stage || !entry.file_type()?.is_dir() {
            continue;
        }
        // Its process can remove it meanwhile.
        if let Ok(dir) = File::open(entry.path())
            && dir.try_lock().is_ok()
        {
            left.push((entry.path(), dir));
        }
    }
    Ok(left)
}

fn discard(stage: &Path) {
    if let Err(err) = remove_tree(stage)
        && err.kind() != io::ErrorKind::NotFound
    {
        debug!("could not remove {}: {err}", stage.display());
    }
}

/// The store paths of those that aren't there. An error if one that is there is not
/// what it should be.
fn missing(shared: &SharedObjects, dir: &Path) -> io::Result<BTreeSet<String>> {
    let state = dir.join(STATE);
    let mut missing = BTreeSet::new();
    for (path, err) in shared.check(&state, false)? {
        if err.kind() != io::ErrorKind::NotFound {
            // Or a process was stopped between moving it here and sealing it.
            let place = shared
                .objects()
                .find(|(object, _)| object.store_path == path);
            if let Some(name) = place.and_then(|(_, place)| place.file_name()) {
                sealed::reseal(File::open(dir)?, Path::new(name))?;
            }
            let again = shared.check_some([path.clone()].into(), &state, true)?;
            if !again.is_empty() {
                return Err(io::Error::other(format!(
                    "the shared {path} changed: {err}"
                )));
            }
            continue;
        }
        missing.insert(path);
    }
    Ok(missing)
}

fn lock(root: &Path) -> io::Result<File> {
    let lock = open_lock(&root.join(LOCK))?;
    lock.lock()?;
    Ok(lock)
}

/// Add `shared` to the list of the slot at `slot`. What is in there stays: another shell
/// with the same inputs can use the slot, and share more of them.
fn write_list(slot: &Path, shared: &SharedObjects) -> io::Result<()> {
    let path = slot.join(LIST);
    let last = read_list(&path)?;
    let mut names = last.clone();
    names.extend(
        shared
            .objects()
            .map(|(_, path)| path.file_name().unwrap().to_string_lossy().into_owned()),
    );
    if names == last {
        return Ok(());
    }
    let mut file = tempfile::NamedTempFile::new_in(slot)?;
    for name in names {
        writeln!(file, "{name}")?;
    }
    file.as_file().sync_all()?;
    file.persist(path).map_err(|err| err.error)?;
    // Up to the directory with the slot, which can be new too.
    File::open(slot)?.sync_all()?;
    File::open(slot.parent().unwrap())?.sync_all()
}

/// Empty if the slot has none.
fn read_list(path: &Path) -> io::Result<BTreeSet<String>> {
    match fs::read_to_string(path) {
        Ok(list) => Ok(list.lines().map(str::to_owned).collect()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(err) => Err(err),
    }
}

/// The shared inputs that no slot lists besides those in `emptied`. An error if one list can't
/// be read. Without the lock, it can name some that a shell is adding.
fn unlisted(root: &Path, emptied: &BTreeSet<usize>) -> io::Result<Vec<OsString>> {
    let mut used = BTreeSet::new();
    for n in slots(&root.join(SLOTS))? {
        if !emptied.contains(&n) {
            let slot = root.join(SLOTS).join(format!("{n:02}"));
            used.extend(read_list(&slot.join(LIST))?);
        }
    }
    let mut unlisted = Vec::new();
    for entry in root.join(DIR).read_dir()? {
        let name = entry?.file_name();
        if name != STATE && !name.to_str().is_some_and(|name| used.contains(name)) {
            unlisted.push(name);
        }
    }
    Ok(unlisted)
}

/// What [collect] would remove once the slots `emptied` are empty.
pub(super) fn unused(root: &Path, emptied: &BTreeSet<usize>) -> io::Result<Vec<PathBuf>> {
    let dir = root.join(DIR);
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let _lock = lock(root)?;
    let names = unlisted(root, emptied)?.into_iter();
    Ok(names.map(|name| dir.join(name)).collect())
}

/// Whether there may be some that no slot lists. This doesn't wait for the lock, so [unused] and
/// [collect] look again. Without any shared inputs, no list is read.
pub(super) fn has_unlisted(root: &Path) -> io::Result<bool> {
    let entries = match root.join(DIR).read_dir() {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        entries => entries?,
    };
    let has_any = entries.flatten().any(|entry| entry.file_name() != STATE);
    Ok(has_any && !unlisted(root, &BTreeSet::new())?.is_empty())
}

/// Whether [collect] has moved some away, but not deleted all of them yet.
pub(super) fn has_removed(root: &Path) -> bool {
    let entries = store(root).read_dir().into_iter().flatten().flatten();
    entries
        .into_iter()
        .any(|entry| is_removed(&entry.file_name()))
}

fn is_removed(name: &OsStr) -> bool {
    name.to_str().is_some_and(|name| name.starts_with(REMOVED))
}

/// Remove the shared inputs that no slot lists, and nothing if one list can't be read. Returns
/// where they were. After `until` it stops deleting, and the next call goes on.
pub(super) fn collect(root: &Path, until: Option<Instant>) -> io::Result<Vec<PathBuf>> {
    let dir = root.join(DIR);
    let mut unused = Vec::new();
    if !dir.is_dir() {
        return Ok(unused);
    }
    let runtime = store(root);
    let mut removed = Vec::new();
    {
        let _lock = lock(root)?;
        let names = unlisted(root, &BTreeSet::new())?;
        // What an interrupted one left.
        for entry in runtime.read_dir()? {
            let entry = entry?;
            if is_removed(&entry.file_name()) {
                removed.push(entry.path());
            }
        }
        let mut old = None;
        for name in names {
            let old = match &old {
                Some(old) => old,
                None => {
                    let path = tempfile::Builder::new()
                        .prefix(REMOVED)
                        .tempdir_in(&runtime)?
                        .keep();
                    removed.push(path.clone());
                    old.insert(path)
                }
            };
            sealed::rename(&dir.join(&name), &old.join(&name))?;
            let _ = fs::remove_file(dir.join(STATE).join(&name));
            unused.push(dir.join(name));
        }
    }
    let remove = |path: &Path| match remove_tree(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    };
    for dir in removed {
        if until.is_some() {
            for entry in dir.read_dir()? {
                remove(&entry?.path())?;
                if until.is_some_and(|until| Instant::now() >= until) {
                    return Ok(unused);
                }
            }
        }
        remove(&dir)?;
    }
    Ok(unused)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jdix_relocate::{SharedObject, StoreObject};
    use std::os::unix::fs::MetadataExt;

    const LIB: &str = "/nix/store/11111111111111111111111111111111-lib";
    const TOOL: &str = "/nix/store/22222222222222222222222222222222-tool";
    const OTHER: &str = "/nix/store/33333333333333333333333333333333-other";

    /// A directory directly in `/tmp`, to choose the length of its path.
    struct Temp(tempfile::TempDir);

    impl Temp {
        fn new(prefix: &str, random: usize) -> Self {
            let mut dir = tempfile::Builder::new();
            dir.prefix(prefix).rand_bytes(random);
            dir.permissions(fs::Permissions::from_mode(0o700));
            Self(dir.tempdir_in(tmp()).unwrap())
        }
    }

    impl Drop for Temp {
        /// `TempDir` can't delete the read-only directories of relocated packages.
        fn drop(&mut self) {
            let removed = remove_tree(self.0.path());
            assert!(removed.is_ok() || std::thread::panicking(), "{removed:?}");
        }
    }

    fn tmp() -> PathBuf {
        Path::new("/tmp").canonicalize().unwrap()
    }

    /// A Nix root with a short path, and the trees that a cache signed.
    struct Root(Temp);

    impl Root {
        /// None where files can't be verified later, as in a terminal whose files macOS labels.
        fn new() -> Option<Self> {
            let root = Self(Temp::new("s", 5));
            for path in ["runtime", SLOTS, DIR, "runtime/i/.jdix"] {
                private(&root.path().join(path));
            }
            for path in [LIB, TOOL, OTHER] {
                let tree = root.tree(path);
                fs::create_dir_all(&tree).unwrap();
                fs::write(tree.join("file"), format!("{path} uses {LIB}\n")).unwrap();
            }
            jdix_relocate::check_reusable_prefix(&root.path().join(DIR)).ok()?;
            Some(root)
        }

        fn path(&self) -> &Path {
            self.0.0.path()
        }

        fn tree(&self, path: &str) -> PathBuf {
            self.path()
                .join("in")
                .join(path.rsplit('/').next().unwrap())
        }

        fn shared(&self, paths: &[&str]) -> SharedObjects {
            let objects = paths.iter().map(|&path| {
                let object = StoreObject {
                    store_path: path.to_owned(),
                    nar_hash: format!("sha256:{}", "0".repeat(52)),
                };
                let needs = [LIB.to_owned()].into_iter().filter(|lib| lib != path);
                SharedObject::new(object, self.tree(path), needs.collect())
            });
            SharedObjects::by_closure(&self.path().join(DIR), objects.collect()).unwrap()
        }

        fn slot(&self, n: usize) -> PathBuf {
            let slot = self.path().join(SLOTS).join(format!("{n:02}"));
            private(&slot);
            open_lock(&slot.with_extension("lock")).unwrap();
            slot
        }

        /// What the shared directory has.
        fn names(&self) -> BTreeSet<String> {
            let entries = self.path().join(DIR).read_dir().unwrap();
            let names = entries.map(|entry| entry.unwrap().file_name().into_string().unwrap());
            names.filter(|name| name != STATE).collect()
        }
    }

    fn private(path: &Path) {
        super::super::super::runtime::private_dir(path).unwrap();
    }

    fn place(shared: &SharedObjects, path: &str) -> PathBuf {
        let mut objects = shared.objects();
        let found = objects.find(|(object, _)| object.store_path == path);
        found.unwrap().1.to_owned()
    }

    fn change(path: &Path, text: &str) {
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(path, text).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o444)).unwrap();
    }

    #[test]
    fn packages_are_found_whatever_the_length_of_the_root() {
        let tmp = tmp();
        for len in [12_usize, 14, 15, 16, 18, 19, 22, 30, 34] {
            let Some(random) = len.checked_sub(tmp.as_os_str().len() + 1) else {
                continue;
            };
            let dir = Temp::new("", random);
            let root = dir.0.path();
            assert_eq!(root.as_os_str().len(), len);
            let slot = |n: &str| root.join(SLOTS).join(n);
            // Without and with shared ones.
            for (slot, dir) in [(slot("00"), slot("00")), (slot("01"), slot("01").join(OWN))] {
                for path in [&root.join("runtime"), slot.parent().unwrap(), &slot, &dir] {
                    private(path);
                }
                let names = [
                    "python3-3.14-env",
                    "newlib-4.5",
                    "r-digest-0.6",
                    "shared-mime-info-2",
                ];
                let closure: Vec<_> = (names.iter().enumerate())
                    .map(|(n, name)| StoreObject {
                        store_path: format!("/nix/store/{}-{name}", n.to_string().repeat(32)),
                        nar_hash: format!("sha256:{}", "0".repeat(52)),
                    })
                    .collect();
                let from = tempfile::tempdir().unwrap();
                for object in &closure {
                    let tree = object.store_path.trim_start_matches("/nix/store/");
                    fs::create_dir_all(from.path().join(tree).join("lib")).unwrap();
                }
                jdix_relocate::relocate(from.path(), &dir, &dir, &closure).unwrap();
                let packages = Packages::of(&slot).unwrap();
                let found = dir.read_dir().unwrap().map(|entry| entry.unwrap().path());
                let found: Vec<_> = found.collect();
                assert_eq!(found.len(), names.len());
                for package in found {
                    assert!(packages.contain(&package.join("lib")), "{len}: {package:?}");
                }
                for other in [
                    "",
                    LIST,
                    OWN,
                    "new-x/AAAA-lib",
                    "r/new-x",
                    ".x",
                    "../02/AAAA-lib",
                ] {
                    assert!(!packages.contain(&slot.join(other)), "{other}");
                }
            }
        }
    }

    #[test]
    fn a_second_shell_adds_only_what_is_missing() {
        let Some(root) = Root::new() else { return };
        let shared = root.shared(&[LIB, TOOL]);
        let own = provide(root.path(), &shared, &root.slot(0)).unwrap();
        assert!(own.ends_with("00/r") && own.is_dir());
        let lib = place(&shared, LIB);
        let text = fs::read_to_string(lib.join("file")).unwrap();
        assert_eq!(text, format!("{0} uses {0}\n", lib.display()));

        let inode = lib.metadata().unwrap().ino();
        let more = root.shared(&[LIB, OTHER]);
        provide(root.path(), &more, &root.slot(1)).unwrap();
        assert_eq!(lib.metadata().unwrap().ino(), inode);
        assert_eq!(root.names().len(), 3);
        // Neither left anything else in its slot.
        assert_eq!(root.slot(1).read_dir().unwrap().count(), 2);
    }

    #[test]
    fn a_changed_one_is_neither_used_nor_replaced() {
        let Some(root) = Root::new() else { return };
        let shared = root.shared(&[LIB, TOOL]);
        provide(root.path(), &shared, &root.slot(0)).unwrap();
        let file = place(&shared, LIB).join("file");
        change(&file, "changed");
        // Also not the second time.
        for n in [0, 1, 1] {
            let err = provide(root.path(), &shared, &root.slot(n)).unwrap_err();
            assert!(err.to_string().contains(LIB), "{err}");
            assert_eq!(fs::read_to_string(&file).unwrap(), "changed");
        }
        // One that nothing says anything about is compared with its source.
        let other = root.shared(&[LIB, OTHER]);
        fs::create_dir(place(&other, OTHER)).unwrap();
        assert!(provide(root.path(), &other, &root.slot(2)).is_err());
        assert_eq!(place(&other, OTHER).read_dir().unwrap().count(), 0);
    }

    #[test]
    fn an_interrupted_process_leaves_what_the_next_one_can_finish() {
        let Some(root) = Root::new() else { return };
        let (slot, shared) = (root.slot(0), root.shared(&[LIB, TOOL]));
        // After the list.
        write_list(&slot, &shared).unwrap();
        // While writing them.
        fs::create_dir(slot.join("new-x")).unwrap();
        fs::write(slot.join("new-x/part"), "").unwrap();
        // Another process is still writing this one.
        let (stage, in_use) = stage(root.path(), &slot).unwrap();
        provide(root.path(), &shared, &slot).unwrap();
        assert!(!slot.join("new-x").exists() && stage.is_dir());
        // Also when nothing is missing.
        drop(in_use);
        provide(root.path(), &shared, &slot).unwrap();
        assert!(!stage.exists());
        // After moving one, without its fingerprint, and before the other.
        remove_tree(&place(&shared, TOOL)).unwrap();
        let state = root.path().join(DIR).join(STATE);
        for path in [LIB, TOOL] {
            fs::remove_file(state.join(place(&shared, path).file_name().unwrap())).unwrap();
        }
        // On macOS a directory is only read-only again after the move.
        let lib = place(&shared, LIB);
        fs::set_permissions(&lib, fs::Permissions::from_mode(0o755)).unwrap();
        let inode = lib.metadata().unwrap().ino();
        provide(root.path(), &shared, &root.slot(1)).unwrap();
        let meta = lib.metadata().unwrap();
        assert_eq!((meta.ino(), meta.mode() & 0o777), (inode, 0o555));
        assert!(place(&shared, TOOL).join("file").is_file());
    }

    #[test]
    fn processes_can_add_the_same_ones_at_once() {
        let Some(root) = Root::new() else { return };
        let slots: Vec<_> = (0..8).map(|n| root.slot(n)).collect();
        std::thread::scope(|scope| {
            for (n, slot) in slots.iter().enumerate() {
                let root = &root;
                scope.spawn(move || {
                    let paths = if n % 2 == 0 {
                        [LIB, TOOL]
                    } else {
                        [OTHER, LIB]
                    };
                    provide(root.path(), &root.shared(&paths), slot).unwrap();
                    collect(root.path(), None).unwrap();
                });
            }
        });
        let all = root.shared(&[LIB, TOOL, OTHER]);
        let state = root.path().join(DIR).join(STATE);
        assert!(all.check(&state, true).unwrap().is_empty());
        assert_eq!(root.names().len(), 3);
    }

    #[test]
    fn only_what_no_slot_lists_is_removed() {
        let Some(root) = Root::new() else { return };
        let (one, two) = (root.slot(0), root.slot(1));
        let (tool, other) = (root.shared(&[LIB, TOOL]), root.shared(&[LIB, OTHER]));
        provide(root.path(), &tool, &one).unwrap();
        provide(root.path(), &other, &two).unwrap();
        // The slot of `tool` is now also that of another shell, with fewer signed inputs.
        provide(root.path(), &root.shared(&[LIB]), &one).unwrap();
        collect(root.path(), None).unwrap();
        assert_eq!(root.names().len(), 3);

        // As an older mise empties a slot, which knows nothing of the list.
        remove_tree(&one).unwrap();
        // A list that can't be read could name anything.
        fs::rename(two.join(LIST), two.join("moved")).unwrap();
        fs::create_dir(two.join(LIST)).unwrap();
        assert!(collect(root.path(), None).is_err());
        assert_eq!(root.names().len(), 3);
        fs::remove_dir(two.join(LIST)).unwrap();
        fs::rename(two.join("moved"), two.join(LIST)).unwrap();

        // What an interrupted one moved away.
        fs::create_dir(root.path().join("runtime/i-old-x")).unwrap();
        collect(root.path(), None).unwrap();
        assert!(!place(&tool, TOOL).exists());
        assert!(place(&other, OTHER).is_dir() && place(&other, LIB).is_dir());
        let entries = store(root.path()).read_dir().unwrap();
        let names = entries.map(|entry| entry.unwrap().file_name().into_string().unwrap());
        let names: BTreeSet<_> = names.collect();
        assert_eq!(names, ["i", "i.lock", "l"].map(str::to_owned).into());
        // It is added again.
        provide(root.path(), &tool, &root.slot(0)).unwrap();
        assert!(place(&tool, TOOL).is_dir());
    }
}
