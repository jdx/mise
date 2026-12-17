//! Bind Git metadata to the immutable bytes used by the evaluator. Reading
//! HEAD or consulting the index alone would mislabel dirty worktree files.
use eyre::{Result, ensure};
use gix::objs::{
    Kind, Tree, WriteTo, compute_hash,
    tree::{Entry as GitEntry, EntryKind},
};
use mise_pkg_nix_build::LocalFlake;
use mise_pkg_store::source::{Entry, LargeSource};
use std::collections::BTreeMap;

// The archive has bounded depth, bytes and entry count. Fold it from the
// leaves to the root without looking up objects, executing filters, or
// walking the host filesystem again.
fn tree_id(source: &LargeSource<'_>, hash: gix::hash::Kind) -> Result<gix::ObjectId> {
    let mut pending = BTreeMap::<&[u8], Tree>::new();
    let entries = source.entries().skip(1).collect::<Vec<_>>();
    for (path, node) in entries.into_iter().rev() {
        let (parent, filename) = path
            .iter()
            .rposition(|&b| b == b'/')
            .map_or((&b""[..], path), |i| (&path[..i], &path[i + 1..]));
        let (kind, oid) = match node {
            Entry::Directory => (
                EntryKind::Tree,
                hash_tree(pending.remove(path).unwrap_or_default(), hash)?,
            ),
            Entry::Symlink { target } => (EntryKind::Link, compute_hash(hash, Kind::Blob, target)?),
            Entry::Regular {
                contents,
                executable,
            } => (
                if *executable {
                    EntryKind::BlobExecutable
                } else {
                    EntryKind::Blob
                },
                compute_hash(hash, Kind::Blob, contents)?,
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

fn hash_tree(mut tree: Tree, hash: gix::hash::Kind) -> Result<gix::ObjectId> {
    tree.entries.sort_unstable();
    let mut bytes = Vec::new();
    tree.write_to(&mut bytes)?;
    Ok(compute_hash(hash, Kind::Tree, &bytes)?)
}

pub(super) fn attach(repo: &gix::Repository, snapshot: LocalFlake) -> Result<LocalFlake> {
    let mut head = repo.head()?;
    if head.is_unborn() {
        return Ok(snapshot);
    }
    let commit = head.peel_to_commit()?;
    let revision = commit.id.to_string();
    ensure!(
        revision.len() == 40,
        "expected a Git SHA-1 revision for this flake"
    );
    let modified = commit.time()?.seconds.try_into()?;
    let source = LargeSource::verify(snapshot.nar(), snapshot.nar_hash())?;
    if tree_id(&source, commit.id.kind())? != commit.tree_id()?.detach() {
        return Ok(snapshot.with_dirty_git_revision(&revision, modified)?);
    }
    let count = if repo.is_shallow()? {
        None
    } else {
        let mut count = 0u64;
        for info in commit.ancestors().all()? {
            info?;
            count += 1;
        }
        Some(count)
    };
    Ok(snapshot.with_git_revision(&revision, modified, count)?)
}
