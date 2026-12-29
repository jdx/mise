//! Verify initialized gitlinks locally. Git configuration and .gitmodules
//! never select a transport, an executable or a file for the archive.
use super::super::quoted;
use super::{ClosureProfile, LocalFlake, entry_type, index_path, revision, worktree_kind};
use base64::prelude::*;
use gix::hash::Kind::Sha1;
use gix::index::entry::{Mode, Stage};
use gix::objs::{
    Kind, Tree, compute_hash,
    tree::{Entry as TreeEntry, EntryKind},
};
use jdix_store::source::Entry;
use jdx_err::{Result, WrapErr, ensure, err};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

pub(super) fn expand(
    repo: &gix::Repository,
    root: &Path,
    flake_dir: &str,
    profile: ClosureProfile,
) -> Result<LocalFlake> {
    local_objects(repo.common_dir())?;
    let commit = repo.head_commit()?;
    let mut selection = Selection::default();
    selection.collect(root, Path::new(""), repo, &commit)?;
    let snapshot =
        LocalFlake::snapshot_at(root, flake_dir, |path| selection.files.contains_key(path))?
            .with_closure_profile(profile);
    ensure!(
        snapshot.requests_submodules()?,
        "flake changed during Git snapshot"
    );
    selection.verify(&snapshot)?;
    // Only hash the canonical archive after authenticating every entry
    // against the recursive commit trees. Never reopen the worktree.
    let sri = format!(
        "sha256-{}",
        BASE64_STANDARD.encode(Sha256::digest(snapshot.nar()))
    );
    Ok(snapshot.with_git_submodules(
        &commit.id.to_string(),
        commit.time()?.seconds.try_into()?,
        revision::revision_count(repo, &commit)?,
        &sri,
    )?)
}

const COMMIT_FIRST: &str = "A flake with `inputs.self.submodules` is read only when every change \
     to a tracked file is committed";

/// The command that checks out all submodules of the repository at `root`, also
/// those that .gitmodules leaves out with `update = none`.
fn update(root: &Path) -> String {
    format!(
        "`git -C {} submodule update --init --recursive --checkout`",
        quoted(&root.to_string_lossy())
    )
}

#[derive(Default)]
struct Selection {
    // Directories (including gitlink roots) have no blob.
    files: BTreeMap<PathBuf, Option<(Mode, gix::ObjectId)>>,
    path_bytes: usize,
}

impl Selection {
    fn collect(
        &mut self,
        root: &Path,
        prefix: &Path,
        repo: &gix::Repository,
        commit: &gix::Commit<'_>,
    ) -> Result<()> {
        ensure!(
            commit.id.kind() == Sha1
                && compute_hash(Sha1, Kind::Commit, &commit.data)? == commit.id,
            "expected a verified SHA-1 commit at {}",
            root.display()
        );
        let index = repo.index()?;
        ensure!(!index.is_sparse(), "sparse Git index at {}", root.display());
        let mut pending = BTreeMap::<&[u8], Tree>::new();
        let mut children = Vec::new();
        for entry in index.entries() {
            let bytes: &[u8] = entry.path(&index).as_ref();
            let relative = index_path(root, bytes)?;
            let path = prefix.join(relative);
            ensure!(
                entry.stage() == Stage::Unconflicted
                    && matches!(
                        entry.mode,
                        Mode::FILE | Mode::FILE_EXECUTABLE | Mode::SYMLINK | Mode::COMMIT
                    ),
                "unsupported or conflicted Git entry {}",
                path.display()
            );
            ensure!(
                path.as_os_str().len() <= 4096 && path.components().count() <= 64,
                "Git path exceeds snapshot limits"
            );
            let link = entry.mode == Mode::COMMIT;
            self.insert(&path, (!link).then_some((entry.mode, entry.id)))?;
            for parent in path.ancestors().skip(1) {
                if parent.as_os_str().is_empty() || self.files.contains_key(parent) {
                    break;
                }
                self.insert(parent, None)?;
            }
            let mode = entry
                .mode
                .to_tree_entry_mode()
                .ok_or_else(|| err!("invalid Git mode"))?;
            push(&mut pending, bytes, mode, entry.id);
            if link {
                children.push((relative, entry.id));
            }
        }
        // Authenticate the entire index before using a gitlink to open
        // another repository. Staged edits count even if reverted on disk.
        let tree = loop {
            let Some((path, tree)) = pending.pop_last() else {
                break revision::hash_tree(Tree::default(), Sha1)?;
            };
            let id = revision::hash_tree(tree, Sha1)?;
            if path.is_empty() {
                break id;
            }
            push(&mut pending, path, EntryKind::Tree.into(), id);
        };
        ensure!(
            tree == commit.tree_id()?.detach(),
            "Git index differs from HEAD at {}. {COMMIT_FIRST}",
            root.display()
        );
        for (relative, expected) in children {
            let dir = root.join(relative);
            let kind = worktree_kind(root, relative)?;
            // Git leaves an empty directory where it checked out nothing.
            ensure!(
                match kind {
                    Some(kind) => !kind.is_dir() || entry_type(&dir.join(".git"))?.is_some(),
                    None => false,
                },
                "Git submodule {} is not checked out, and flake.nix asks for submodules with \
                 `inputs.self.submodules`. Run {}",
                dir.display(),
                update(root)
            );
            ensure!(
                kind.is_some_and(|kind| kind.is_dir()),
                "missing or replaced Git submodule {}",
                dir.display()
            );
            let child = checkout(repo, &dir)
                .wrap_err_with(|| format!("opening local Git submodule {}", dir.display()))?;
            let head = child.head_commit()?;
            ensure!(
                head.id == expected,
                "Git submodule HEAD differs from gitlink at {}. Run {} to check out the \
                 recorded commit, or commit the new one in {}",
                dir.display(),
                update(root),
                root.display()
            );
            self.collect(&dir, &prefix.join(relative), &child, &head)?;
        }
        Ok(())
    }

    fn insert(&mut self, path: &Path, blob: Option<(Mode, gix::ObjectId)>) -> Result<()> {
        self.path_bytes += path.as_os_str().len();
        ensure!(
            self.files.len() < 100_000 && self.path_bytes <= 8 << 20,
            "expanded Git tree exceeds snapshot limits"
        );
        ensure!(
            self.files.insert(path.to_owned(), blob).is_none(),
            "duplicate Git entry"
        );
        Ok(())
    }

    fn verify(mut self, snapshot: &LocalFlake) -> Result<()> {
        for (name, entry) in snapshot.source()?.entries().skip(1) {
            let path = Path::new(OsStr::from_bytes(name));
            let actual = match entry {
                Entry::Directory => None,
                Entry::Regular {
                    contents,
                    executable,
                } => Some((
                    if executable {
                        Mode::FILE_EXECUTABLE
                    } else {
                        Mode::FILE
                    },
                    compute_hash(Sha1, Kind::Blob, contents.bytes()?)?,
                )),
                Entry::Symlink { target } => {
                    Some((Mode::SYMLINK, compute_hash(Sha1, Kind::Blob, target)?))
                }
            };
            ensure!(
                self.files.remove(path) == Some(actual),
                "dirty tracked Git path {}. {COMMIT_FIRST}, and not if a filter such as Git LFS \
                 changes the file on checkout",
                path.display()
            );
        }
        if let Some(path) = self.files.keys().next() {
            jdx_err::bail!(
                "missing tracked Git path {}. {COMMIT_FIRST}",
                path.display()
            );
        }
        Ok(())
    }
}

fn push<'a>(
    pending: &mut BTreeMap<&'a [u8], Tree>,
    path: &'a [u8],
    mode: gix::objs::tree::EntryMode,
    oid: gix::ObjectId,
) {
    let (parent, name) = path
        .iter()
        .rposition(|&b| b == b'/')
        .map_or((&b""[..], path), |i| (&path[..i], &path[i + 1..]));
    pending.entry(parent).or_default().entries.push(TreeEntry {
        mode,
        filename: name.into(),
        oid,
    });
}

// Accept embedded repositories and Git's absorbed layout. A checkout
// cannot redirect us to an unrelated gitdir through its .git file.
fn checkout(parent: &gix::Repository, dir: &Path) -> Result<gix::Repository> {
    let marker = dir.join(".git");
    let meta = marker.symlink_metadata()?;
    let expected = if meta.is_dir() {
        marker
    } else {
        ensure!(
            meta.is_file() && meta.len() <= 4096,
            "invalid Git submodule marker"
        );
        let bytes = fs::read(marker)?;
        let raw = bytes
            .strip_prefix(b"gitdir: ")
            .ok_or_else(|| err!("invalid gitdir file"))?;
        let path = dir
            .join(OsStr::from_bytes(raw.strip_suffix(b"\n").unwrap_or(raw)))
            .canonicalize()?;
        let modules = parent.git_dir().canonicalize()?.join("modules");
        ensure!(
            path.starts_with(&modules) && path != modules,
            "Git submodule metadata outside parent modules"
        );
        path
    };
    ensure!(
        entry_type(&expected.join("commondir"))?.is_none(),
        "redirected Git submodule common directory"
    );
    local_objects(&expected)?;
    let repo = gix::open_opts(dir, gix::open::Options::isolated())?;
    ensure!(
        repo.git_dir().canonicalize()? == expected
            && repo.common_dir().canonicalize()? == expected
            && repo
                .workdir()
                .and_then(|p| p.canonicalize().ok())
                .as_deref()
                == Some(dir),
        "Git submodule worktree mismatch"
    );
    Ok(repo)
}

// Git object alternates can silently turn a local HEAD read into access
// to a different repository. Require a self-contained database when
// expanding gitlinks, including at the trusted worktree root.
fn local_objects(gitdir: &Path) -> Result<()> {
    let objects = gitdir.join("objects");
    ensure!(
        entry_type(&objects)?.is_some_and(|kind| kind.is_dir()),
        "expected a local Git objects directory"
    );
    for name in ["info", "pack"] {
        ensure!(
            entry_type(&objects.join(name))?.is_none_or(|kind| kind.is_dir()),
            "redirected Git objects/{name} directory"
        );
    }
    ensure!(
        entry_type(&objects.join("info/alternates"))?.is_none(),
        "Git object alternates are unsupported for expanded submodules"
    );
    Ok(())
}
