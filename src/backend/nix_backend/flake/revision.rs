//! Bind Git metadata to the immutable bytes used by the evaluator. Reading
//! HEAD or consulting the index alone would mislabel dirty worktree files.
use eyre::Result;
use gix::objs::{
    Kind, Tree, WriteTo, compute_hash,
    tree::{Entry as GitEntry, EntryKind},
};
use mise_pkg_nix_build::LocalFlake;
use mise_pkg_store::source::{Entry, LargeSource};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

// The archive has bounded depth, bytes and entry count. Fold it from the
// leaves to the root without looking up objects, executing filters, or
// walking the host filesystem again.
fn tree_id(
    source: &LargeSource<'_>,
    hash: gix::hash::Kind,
    links: &BTreeMap<&[u8], gix::ObjectId>,
) -> Result<gix::ObjectId> {
    let mut pending = BTreeMap::<&[u8], Tree>::new();
    let mut entries = source.entries().skip(1).collect::<BTreeMap<_, _>>();
    // Submodule contents are excluded from the NAR. For the tree comparison
    // only, restore the commit entry even in an uninitialized checkout.
    for &path in links.keys() {
        let mut missing = path;
        while !missing.is_empty() && !entries.contains_key(missing) {
            entries.insert(missing, Entry::Directory);
            let Some(i) = missing.iter().rposition(|b| *b == b'/') else {
                break;
            };
            missing = &missing[..i];
        }
    }
    for (path, node) in entries.into_iter().rev() {
        let (parent, filename) = path
            .iter()
            .rposition(|&b| b == b'/')
            .map_or((&b""[..], path), |i| (&path[..i], &path[i + 1..]));
        let (kind, oid) = match node {
            Entry::Directory if links.contains_key(path) => (EntryKind::Commit, links[path]),
            Entry::Directory => (
                EntryKind::Tree,
                hash_tree(pending.remove(path).unwrap_or_default(), hash)?,
            ),
            Entry::Symlink { target } => (EntryKind::Link, compute_hash(hash, Kind::Blob, target)?),
            Entry::Regular {
                contents,
                executable,
            } => (
                if executable {
                    EntryKind::BlobExecutable
                } else {
                    EntryKind::Blob
                },
                compute_hash(hash, Kind::Blob, contents.bytes()?)?,
            ),
        };
        pending.entry(parent).or_default().entries.push(GitEntry {
            mode: kind.into(),
            filename: filename.into(),
            oid,
        });
    }
    hash_tree(pending.remove(&b""[..]).unwrap_or_default(), hash)
}

pub(super) fn hash_tree(mut tree: Tree, hash: gix::hash::Kind) -> Result<gix::ObjectId> {
    tree.entries.sort_unstable();
    let mut bytes = Vec::new();
    tree.write_to(&mut bytes)?;
    Ok(compute_hash(hash, Kind::Tree, &bytes)?)
}

// A staged change can turn a submodule into the parent of another
// gitlink. Its commit lives in a separate object database, so descend
// through trees only, even if the parent repository happens to know it.
fn head_gitlink(root: &gix::Tree<'_>, path: &Path) -> Result<Option<gix::ObjectId>> {
    let mut parent = None;
    let mut components = path.iter().peekable();
    while let Some(name) = components.next() {
        let tree = parent.as_ref().unwrap_or(root);
        let Some(entry) = tree.lookup_entry_by_path(name)? else {
            return Ok(None);
        };
        let kind = entry.mode().kind();
        if components.peek().is_none() {
            return Ok((kind == EntryKind::Commit).then(|| entry.object_id()));
        }
        if kind != EntryKind::Tree {
            return Ok(None);
        }
        parent = Some(entry.object()?.try_into_tree()?);
    }
    Ok(None)
}

pub(super) fn attach(
    repo: &gix::Repository,
    snapshot: LocalFlake,
    gitlinks: &BTreeSet<PathBuf>,
    replaced_gitlink: bool,
) -> Result<LocalFlake> {
    let mut head = repo.head()?;
    if head.is_unborn() {
        return Ok(snapshot);
    }
    let commit = head.peel_to_commit()?;
    // Nix 2.36 and the revision metadata API only understand SHA-1.
    // A SHA-256 checkout can still be used as a plain indexed source.
    if commit.id.kind() != gix::hash::Kind::Sha1 {
        return Ok(snapshot);
    }
    let revision = commit.id.to_string();
    let mut links = BTreeMap::new();
    if !gitlinks.is_empty() {
        let tree = commit.tree()?;
        for path in gitlinks {
            if let Some(oid) = head_gitlink(&tree, path)? {
                links.insert(path.as_os_str().as_encoded_bytes(), oid);
            }
        }
    }
    let modified = commit.time()?.seconds.try_into()?;
    let source = snapshot.source()?;
    if replaced_gitlink || tree_id(&source, commit.id.kind(), &links)? != commit.tree_id()?.detach()
    {
        return Ok(snapshot.with_dirty_git_revision(&revision, modified)?);
    }
    let count = revision_count(repo, &commit)?;
    Ok(snapshot.with_git_revision(&revision, modified, count)?)
}

pub(super) fn revision_count(
    repo: &gix::Repository,
    commit: &gix::Commit<'_>,
) -> Result<Option<u64>> {
    Ok(if repo.is_shallow()? {
        None
    } else {
        let mut count = 0u64;
        for info in commit.ancestors().all()? {
            info?;
            count += 1;
        }
        Some(count)
    })
}
