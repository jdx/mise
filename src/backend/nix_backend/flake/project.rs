//! Select the local source tree before taking a flake snapshot.

use super::{ClosureProfile, LocalFlake, revision};
use jdx_err::{Result, WrapErr, ensure, err};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, FileType};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

mod submodules;

pub(super) struct Project {
    /// Absolute source root. For Git this is the worktree's root directory.
    pub(super) root: PathBuf,
    /// Directory containing flake.nix, relative to the source root.
    pub(super) flake_dir: PathBuf,
    /// Selected with `path:`, so Git does not decide what is in the source.
    pub(super) explicit_path: bool,
    /// What the Git index has and the worktree too. A directory is there only
    /// for a tracked file in it.
    tracked: Option<BTreeSet<PathBuf>>,
    pub(super) gitlinks: BTreeSet<PathBuf>,
    replaced_gitlink: bool,
    repository: Option<gix::Repository>,
}

/// Where a local flake is, known from directory entries alone.
pub(super) struct Location {
    /// As [Project::root].
    pub(super) root: PathBuf,
    /// The absolute directory containing flake.nix.
    pub(super) flake: PathBuf,
    /// Whether the Git index decides what is in the source.
    pub(super) in_git: bool,
}

impl Location {
    pub(super) fn find(path: &Path, explicit_path: bool) -> Result<Self> {
        let start = path
            .canonicalize()
            .wrap_err_with(|| format!("resolving local flake path {}", path.display()))?;
        let metadata = fs::metadata(&start)?;
        ensure!(
            metadata.is_dir(),
            "expected a flake directory at {}",
            start.display()
        );

        if explicit_path {
            ensure!(
                has_flake(&start)?,
                "no flake.nix in path source {}",
                start.display()
            );
            return Ok(Self {
                root: start.clone(),
                flake: start,
                in_git: false,
            });
        }

        // Find the closest flake, but keep looking for its worktree root.
        // A nested repository bounds the search even when it has no flake.
        let mut flake = None;
        for dir in start.ancestors() {
            if fs::metadata(dir)?.dev() != metadata.dev() {
                break;
            }
            if flake.is_none() && has_flake(dir)? {
                flake = Some(dir);
            }
            if entry_type(&dir.join(".git"))?.is_some() {
                let flake =
                    flake.ok_or_else(|| err!("no flake.nix in Git worktree {}", dir.display()))?;
                return Ok(Self {
                    root: dir.to_owned(),
                    flake: flake.to_owned(),
                    in_git: true,
                });
            }
        }
        let root = flake.ok_or_else(|| err!("no flake.nix found from {}", start.display()))?;
        Ok(Self {
            root: root.to_owned(),
            flake: root.to_owned(),
            in_git: false,
        })
    }
}

impl Project {
    /// `authorize` gets the source root and the directory of the selected
    /// flake in it, before anything but directory entries is read.
    pub(super) fn discover(
        path: &Path,
        explicit_path: bool,
        authorize: impl FnOnce(&Path, &Path) -> Result<()>,
    ) -> Result<Self> {
        let found = Location::find(path, explicit_path)?;
        authorize(&found.root, &found.flake)?;
        if found.in_git {
            return Self::git(&found.root, &found.flake);
        }
        Ok(Self::path(found.root, explicit_path))
    }

    /// A folder that mise wrote, so nobody has to trust it.
    pub(super) fn own(root: &Path) -> Result<Self> {
        Ok(Self::path(root.canonicalize()?, true))
    }

    /// The folder of the flake below the root, for records.
    pub(super) fn flake_bytes(&self) -> &[u8] {
        self.flake_dir.as_os_str().as_encoded_bytes()
    }

    pub(super) fn snapshot(&self, profile: ClosureProfile) -> Result<LocalFlake> {
        let flake_dir = self
            .flake_dir
            .to_str()
            .ok_or_else(|| err!("the flake directory must be valid UTF-8"))?;
        let root = LocalFlake::snapshot_at_with_gitlinks(
            &self.root,
            flake_dir,
            |path| self.includes(path),
            &self.gitlinks,
        )
        .wrap_err("snapshotting the local flake")?
        .with_closure_profile(profile);
        let root = match self.repository.as_ref() {
            Some(repo) if root.requests_submodules()? => {
                drop(root);
                submodules::expand(repo, &self.root, flake_dir, profile)
                    .wrap_err("verifying local Git submodules")
            }
            Some(repo) => revision::attach(repo, root, &self.gitlinks, self.replaced_gitlink)
                .wrap_err("checking the flake's Git revision"),
            None => return Ok(root),
        }?;
        // `explain` has the command for a lock that Git doesn't track.
        let lock = self.flake_dir.join("flake.lock");
        if !self.includes(&lock) && self.root.join(&lock).exists() {
            return Ok(root);
        }
        // For an error about another file that Git doesn't track. Evaluation doesn't read it.
        Ok(root.with_checkout(self.root.clone()))
    }

    fn path(root: PathBuf, explicit_path: bool) -> Self {
        Self {
            root,
            flake_dir: PathBuf::new(),
            explicit_path,
            tracked: None,
            gitlinks: BTreeSet::new(),
            replaced_gitlink: false,
            repository: None,
        }
    }

    fn git(root: &Path, flake: &Path) -> Result<Self> {
        // Read the index directly. Do not consult Git environment overrides,
        // external config, worktree filters or the Git executable.
        let repo = gix::open_opts(root, gix::open::Options::isolated())
            .map_err(|error| err!("opening Git worktree {}: {error}", root.display()))?;
        ensure!(
            repo.workdir()
                .and_then(|dir| dir.canonicalize().ok())
                .as_deref()
                == Some(root),
            "Git worktree root does not match {}",
            root.display()
        );
        let index = repo
            .index_or_empty()
            .map_err(|error| err!("reading Git index at {}: {error}", root.display()))?;
        ensure!(
            !index.is_sparse(),
            "sparse Git indexes are unsupported for local flakes"
        );

        let mut replaced_gitlink = false;
        let mut gitlinks = BTreeSet::new();
        let mut tracked = BTreeSet::new();
        for entry in index.entries() {
            let bytes: &[u8] = entry.path(&index).as_ref();
            let relative = index_path(root, bytes)?;
            let gitlink = entry.mode == gix::index::entry::Mode::COMMIT;
            let kind = worktree_kind(root, relative)?;
            if gitlink {
                gitlinks.insert(relative.to_owned());
                // A missing checkout is normal. A file or symlink replacing the
                // gitlink dirties the revision but still archives as an empty dir.
                replaced_gitlink |= kind.is_some_and(|kind| !kind.is_dir());
            }
            if is_in_source(gitlink, kind) {
                tracked.extend(relative.ancestors().map(Path::to_owned));
            }
        }
        let flake_dir = flake.strip_prefix(root)?.to_owned();
        ensure!(
            tracked.contains(&flake_dir.join("flake.nix")),
            "flake.nix is not in the Git index at {}. Add it to Git or use an explicit path: reference",
            flake.display()
        );
        Ok(Self {
            root: root.to_owned(),
            flake_dir,
            explicit_path: false,
            tracked: Some(tracked),
            gitlinks,
            replaced_gitlink,
            repository: Some(repo),
        })
    }

    /// Whether a flake in Git leaves out the source-relative file `path`,
    /// because the index does not have it. Reads the index again.
    pub(super) fn is_untracked(&self, path: &Path) -> Result<bool> {
        let Some(repo) = &self.repository else {
            return Ok(false);
        };
        let index = repo
            .index_or_empty()
            .map_err(|error| err!("reading Git index at {}: {error}", self.root.display()))?;
        let path = path.as_os_str().as_bytes();
        Ok(!index.entries().iter().any(|entry| {
            let tracked: &[u8] = entry.path(&index).as_ref();
            tracked == path
        }))
    }

    pub(super) fn location(&self) -> Location {
        Location {
            root: self.root.clone(),
            flake: self.root.join(&self.flake_dir),
            in_git: self.repository.is_some(),
        }
    }

    /// [tracked_digest] of the source that this project selects.
    pub(super) fn tracked_digest<'a>(
        &self,
        paths: impl Iterator<Item = &'a str>,
    ) -> Option<String> {
        self.tracked.as_ref()?;
        digest_of(paths, |path| Ok(self.includes(path))).ok()
    }

    /// Query a source-relative entry during a walk that does not follow symlinks.
    pub(super) fn includes(&self, relative: &Path) -> bool {
        self.tracked
            .as_ref()
            .is_none_or(|paths| paths.contains(relative))
    }
}

/// A digest of which `paths` the source of a flake in the Git worktree `root`
/// has now, as [Project::includes] says it. The file system alone does not tell:
/// a file can be untracked, and a directory can outlive the tracked files in it.
/// None if that cannot be read.
pub(super) fn tracked_digest<'a>(
    root: &Path,
    paths: impl Iterator<Item = &'a str>,
) -> Option<String> {
    let repo = gix::open_opts(root, gix::open::Options::isolated()).ok()?;
    let index = repo.index_or_empty().ok()?;
    digest_of(paths, |path| is_tracked(root, &index, path)).ok()
}

/// Whether the source has `path`: it is in the index or above something in it,
/// and that is in the worktree too. The entries are in the order of their bytes,
/// so those below a directory follow each other, and mostly the first is there.
fn is_tracked(root: &Path, index: &gix::index::State, path: &Path) -> Result<bool> {
    let entries = index.entries();
    let name = |entry: &gix::index::Entry| -> &[u8] { entry.path(index) };
    let from = |start: &[u8]| {
        let at = entries.partition_point(|entry| name(entry) < start);
        &entries[at..]
    };
    let is_there = |entry: &gix::index::Entry| -> Result<bool> {
        let path = Path::new(OsStr::from_bytes(name(entry)));
        let gitlink = entry.mode == gix::index::entry::Mode::COMMIT;
        Ok(is_in_source(gitlink, worktree_kind(root, path)?))
    };
    let mut below = path.as_os_str().as_bytes().to_vec();
    // In a merge conflict, the index can have a path several times, and also one
    // below it. Any of them counts, as in [Project::tracked].
    for entry in from(&below) {
        if name(entry) != below {
            break;
        }
        if is_there(entry)? {
            return Ok(true);
        }
    }
    // Without the directory itself, there is no need to look for each file.
    if !below.is_empty() {
        if !worktree_kind(root, path)?.is_some_and(|kind| kind.is_dir()) {
            return Ok(false);
        }
        below.push(b'/');
    }
    for entry in from(&below) {
        if !name(entry).starts_with(&below) {
            break;
        }
        if is_there(entry)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether an entry of the index is in the source, given what the worktree has
/// in its place.
fn is_in_source(gitlink: bool, kind: Option<FileType>) -> bool {
    kind.is_some_and(|kind| gitlink || kind.is_file() || kind.is_symlink())
}

fn digest_of<'a>(
    paths: impl Iterator<Item = &'a str>,
    includes: impl Fn(&Path) -> Result<bool>,
) -> Result<String> {
    // Before 2, a directory counted while the index had a file in it, whether or not
    // that file was still there. A record with such a digest is not to be trusted.
    let mut sha = Sha256::new_with_prefix("tracked 2\0");
    for path in paths {
        sha.update(path.as_bytes());
        sha.update([0, u8::from(includes(Path::new(path))?)]);
    }
    Ok(hex::encode(sha.finalize()))
}

fn index_path<'a>(root: &Path, bytes: &'a [u8]) -> Result<&'a Path> {
    ensure!(
        bytes.split(|byte| *byte == b'/').all(|part| {
            !part.is_empty()
                && !matches!(part, b"." | b"..")
                && !part.eq_ignore_ascii_case(b".git")
                && !part.contains(&0)
        }),
        "invalid Git index path in {}",
        root.display()
    );
    Ok(Path::new(OsStr::from_bytes(bytes)))
}

fn has_flake(dir: &Path) -> Result<bool> {
    Ok(entry_type(&dir.join("flake.nix"))?.is_some_and(|kind| kind.is_file() || kind.is_symlink()))
}

fn entry_type(path: &Path) -> Result<Option<FileType>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata.file_type())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).wrap_err_with(|| format!("inspecting {}", path.display())),
    }
}

// The index specifies membership, while worktree bytes determine the source.
// A deleted file or a symlink replacing a tracked parent directory has no
// tracked contents to copy. A checked-out submodule is an empty directory.
fn worktree_kind(root: &Path, path: &Path) -> Result<Option<FileType>> {
    let mut full = root.to_owned();
    let mut parts = path.components().peekable();
    while let Some(part) = parts.next() {
        full.push(part);
        let kind = entry_type(&full)?;
        if parts.peek().is_none() {
            return Ok(kind);
        }
        if !kind.is_some_and(|kind| kind.is_dir()) {
            return Ok(None);
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    mod snapshots;

    use super::*;
    use std::os::unix::fs::symlink;
    use std::process::Command;

    fn discover(path: &Path, explicit_path: bool) -> Result<Project> {
        Project::discover(path, explicit_path, |_, _| Ok(()))
    }

    #[test]
    fn checks_trust_at_the_source_root_before_opening_git() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let nested = root.join("nested");
        fs::create_dir(&nested)?;
        fs::write(root.join(".git"), "invalid gitfile")?;
        fs::write(nested.join("flake.nix"), "{}")?;
        let result = Project::discover(&nested, false, |source, flake| {
            assert_eq!(source, root);
            assert_eq!(flake, nested);
            Err(err!("trust denied"))
        });
        assert_eq!(result.err().unwrap().to_string(), "trust denied");
        Ok(())
    }

    fn git(dir: &Path, args: &[&str]) -> Result<()> {
        let output = Command::new("git")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args([
                "-c",
                "init.templateDir=",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(args)
            .current_dir(dir)
            .output()?;
        ensure!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    /// The index has a path once for each side of a merge conflict, and can have a file
    /// and a directory of the same name.
    #[test]
    fn a_merge_conflict_does_not_change_what_a_record_compares() -> Result<()> {
        use gix::index::entry::{Flags, Mode, Stage};
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        git(&root, &["init", "-q"])?;
        let hash = gix::hash::Kind::Sha1;
        let mut state = gix::index::State::new(hash);
        for (path, stage, mode) in [
            ("both", Stage::Base, Mode::FILE),
            ("both", Stage::Ours, Mode::FILE),
            ("both", Stage::Theirs, Mode::FILE),
            ("flake.nix", Stage::Unconflicted, Mode::FILE),
            ("module", Stage::Ours, Mode::FILE),
            ("module", Stage::Theirs, Mode::COMMIT),
            ("p", Stage::Ours, Mode::FILE),
            ("p/x", Stage::Theirs, Mode::FILE),
        ] {
            let flags = Flags::from_stage(stage);
            let (stat, id) = (Default::default(), hash.empty_blob());
            state.dangerously_push_entry(stat, id, flags, mode, path.into());
        }
        state.sort_entries();
        gix::index::File::from_state(state, root.join(".git/index"))
            .write(Default::default(), Default::default())?;
        fs::write(root.join("flake.nix"), "{}")?;
        fs::write(root.join("both"), "")?;
        fs::create_dir(root.join("module"))?;
        fs::create_dir(root.join("p"))?;
        fs::write(root.join("p/x"), "")?;
        let check = |there: &[&str]| -> Result<()> {
            let project = discover(&root, false)?;
            for path in ["", "both", "flake.nix", "module", "p", "p/x"] {
                let one = || [path].into_iter();
                let expected = path.is_empty() || there.contains(&path);
                assert_eq!(project.includes(Path::new(path)), expected, "{path}");
                let now = tracked_digest(&root, one());
                assert!(
                    now.is_some() && now == project.tracked_digest(one()),
                    "{path}"
                );
            }
            Ok(())
        };
        check(&["both", "flake.nix", "module", "p", "p/x"])?;
        // The directory stays without its file, then the file takes its place.
        fs::remove_file(root.join("p/x"))?;
        fs::remove_file(root.join("both"))?;
        check(&["flake.nix", "module"])?;
        fs::remove_dir(root.join("p"))?;
        fs::write(root.join("p"), "")?;
        check(&["flake.nix", "module", "p"])
    }

    /// The source of a flake has a directory only for a tracked file in it. What a record
    /// compares later has to say the same as the snapshot, whatever is on disk.
    #[test]
    fn a_directory_is_in_the_source_only_while_a_tracked_file_in_it_exists() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        git(&root, &["init", "-q"])?;
        for name in [
            "flake.nix",
            "dir/x",
            "dir-old/x",
            "dir.x",
            "deep/er/x",
            "deep/y",
            "two/a",
            "two/b",
            "replaced/x",
            "linked/x",
        ] {
            fs::create_dir_all(root.join(name).parent().unwrap())?;
            fs::write(root.join(name), "{}")?;
        }
        symlink("dir", root.join("link"))?;
        git(&root, &["add", "."])?;
        fs::create_dir(root.join("empty"))?;
        fs::create_dir(root.join("untracked"))?;
        fs::write(root.join("untracked/x"), "")?;
        let paths = [
            "",
            "flake.nix",
            "dir",
            "dir/x",
            "dir-old",
            "dir.x",
            "deep",
            "deep/er",
            "deep/er/x",
            "two",
            "replaced",
            "replaced/x",
            "linked",
            "linked/x",
            "link",
            "empty",
            "untracked",
            "untracked/x",
            "missing",
            "di",
        ];
        // Whether the source has each of them, by a snapshot, and that a record agrees.
        let check = |changed: &[&str]| -> Result<()> {
            let project = discover(&root, false)?;
            let snapshot = project.snapshot(ClosureProfile::Standard)?;
            let source = snapshot.source()?;
            let has = |path: &str| source.entries().any(|(entry, _)| entry == path.as_bytes());
            let gone: Vec<_> = paths.iter().copied().filter(|path| !has(path)).collect();
            let never = ["empty", "untracked", "untracked/x", "missing", "di"];
            let expected = |path: &&str| never.contains(path) || changed.contains(path);
            let expected: Vec<_> = paths.iter().copied().filter(expected).collect();
            assert_eq!(gone, expected);
            for path in paths {
                let one = || [path].into_iter();
                let now = tracked_digest(&root, one());
                assert!(
                    now.is_some() && now == project.tracked_digest(one()),
                    "{path}"
                );
                assert_eq!(
                    now,
                    digest_of(one(), |_| Ok(has(path))).ok(),
                    "{path} after {changed:?}"
                );
            }
            Ok(())
        };
        check(&[])?;
        // Emptied, with an untracked file left, and only below another directory.
        fs::remove_file(root.join("dir/x"))?;
        fs::write(root.join("dir/build.log"), "")?;
        fs::remove_file(root.join("deep/er/x"))?;
        fs::remove_file(root.join("two/a"))?;
        let gone = ["dir", "dir/x", "deep/er", "deep/er/x"];
        check(&gone)?;
        // A tracked file that is a directory now, and directories that are something else.
        fs::remove_dir_all(root.join("replaced"))?;
        fs::write(root.join("replaced"), "")?;
        fs::rename(root.join("linked"), root.join("untracked/linked"))?;
        symlink("untracked/linked", root.join("linked"))?;
        fs::remove_file(root.join("dir.x"))?;
        fs::create_dir(root.join("dir.x"))?;
        let more = ["replaced", "replaced/x", "linked", "linked/x", "dir.x"];
        check(&[&gone[..], &more].concat())?;
        // All of them back.
        git(&root, &["checkout", "-q", "dir", "deep", "two"])?;
        check(&more)
    }

    #[test]
    fn selects_indexed_worktree_files_from_a_nested_flake() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        git(&root, &["init", "-q"])?;
        fs::create_dir_all(root.join("nested/from/here"))?;
        fs::create_dir(root.join("removed-parent"))?;
        fs::create_dir(root.join("replaced-parent"))?;
        for (name, contents) in [
            ("nested/flake.nix", "{}"),
            ("tracked", "committed"),
            ("deleted", "delete from worktree"),
            ("staged-removal", "remove from index"),
            ("removed-parent/file", "delete from subdirectory"),
            ("replaced-parent/file", "replace parent with symlink"),
            (".gitignore", "ignored*\n"),
        ] {
            fs::write(root.join(name), contents)?;
        }
        fs::write(root.join("ignored-but-tracked"), "tracked")?;
        git(&root, &["add", "."])?;
        git(&root, &["add", "-f", "ignored-but-tracked"])?;
        git(&root, &["commit", "-qm", "fixture"])?;

        fs::write(root.join("tracked"), "dirty")?;
        fs::remove_file(root.join("deleted"))?;
        git(&root, &["rm", "--cached", "staged-removal"])?;
        fs::remove_file(root.join("removed-parent/file"))?;
        fs::remove_file(root.join("replaced-parent/file"))?;
        fs::remove_dir(root.join("replaced-parent"))?;
        symlink("nested", root.join("replaced-parent"))?;
        for name in ["ignored", "untracked", "staged"] {
            fs::write(root.join(name), "new")?;
        }
        git(&root, &["add", "staged"])?;

        let project = discover(&root.join("nested/from/here"), false)?;
        assert_eq!(project.root, root);
        assert_eq!(project.flake_dir, Path::new("nested"));
        for path in [
            "",
            "nested",
            "nested/flake.nix",
            "tracked",
            "staged",
            "ignored-but-tracked",
        ] {
            assert!(project.includes(Path::new(path)), "missing {path}");
        }
        for path in [
            ".git",
            "deleted",
            "staged-removal",
            "removed-parent",
            "replaced-parent",
            "ignored",
            "untracked",
            "nested/from",
        ] {
            assert!(!project.includes(Path::new(path)), "unexpected {path}");
        }
        assert_eq!(fs::read_to_string(project.root.join("tracked"))?, "dirty");
        Ok(())
    }

    #[test]
    fn linked_worktree_uses_its_own_index_and_source_root() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("main");
        let linked = temp.path().join("linked");
        fs::create_dir(&root)?;
        git(&root, &["init", "-q"])?;
        fs::write(root.join("flake.nix"), "{}")?;
        git(&root, &["add", "flake.nix"])?;
        git(&root, &["commit", "-qm", "fixture"])?;
        git(&root, &["worktree", "add", "-q", "--detach", "../linked"])?;

        fs::write(linked.join("linked-only"), "staged in linked worktree")?;
        git(&linked, &["add", "linked-only"])?;
        let project = discover(&linked, false)?;
        assert_eq!(project.root, linked.canonicalize()?);
        assert!(project.flake_dir.as_os_str().is_empty());
        assert!(project.includes(Path::new("linked-only")));
        assert!(!project.includes(Path::new(".git")));
        assert!(!discover(&root, false)?.includes(Path::new("linked-only")));
        Ok(())
    }

    #[test]
    fn explicit_path_uses_exact_directory_and_includes_untracked_files() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        fs::create_dir_all(root.join("nested/from"))?;
        fs::write(root.join("nested/flake.nix"), "{}")?;
        let plain = discover(&root.join("nested/from"), false)?;
        assert_eq!(plain.root, root.join("nested"));
        assert!(plain.flake_dir.as_os_str().is_empty());

        git(&root, &["init", "-q"])?;
        assert!(
            discover(&root.join("nested/from"), false)
                .err()
                .unwrap()
                .to_string()
                .contains("Git index")
        );
        assert!(discover(&root.join("nested/from"), true).is_err());
        fs::write(root.join("nested/untracked"), "part of the explicit source")?;
        let path = discover(&root.join("nested"), true)?;
        assert_eq!(path.root, root.join("nested"));
        assert!(path.flake_dir.as_os_str().is_empty());
        assert!(path.includes(Path::new("untracked")));
        Ok(())
    }

    #[test]
    fn does_not_search_past_an_inner_worktree() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        fs::write(root.join("flake.nix"), "{}")?;
        let nested = root.join("inner");
        fs::create_dir_all(nested.join("from"))?;
        git(&nested, &["init", "-q"])?;
        assert!(
            discover(&nested.join("from"), false)
                .err()
                .unwrap()
                .to_string()
                .contains("no flake.nix in Git worktree")
        );
        Ok(())
    }
}
