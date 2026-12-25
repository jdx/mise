//! Which `[dotfiles]` entries the target arguments of `mise dot apply`,
//! `diff` and `status` name.
//!
//! An argument that is the target of an entry names that entry. Any other one
//! is a path: it names the entries whose targets lie beneath it, and the part
//! of a `copy` or `symlink-each` tree that deploys there.

use std::path::{Path, PathBuf};

use eyre::Result;
use mise_util::path::PathExt;

use crate::edits::{self, EditRequest};
use crate::files::{self, FileMode, FileRequest};

#[derive(Clone)]
enum Picked {
    No,
    Whole,
    /// only these paths of the entry's tree
    Under(Vec<PathBuf>),
}

/// The requests `filters` name, in their order; everything without filters.
/// Entries of a tree come back narrowed to the named paths (see
/// [`FileRequest::only`]), so validate the composed footprint before this.
pub fn select(
    all_files: &[FileRequest],
    all_edits: &[EditRequest],
    filters: &[String],
) -> Result<(Vec<FileRequest>, Vec<EditRequest>)> {
    if filters.is_empty() {
        return Ok((all_files.to_vec(), all_edits.to_vec()));
    }
    let mut picked = vec![Picked::No; all_files.len()];
    let mut picked_edits = vec![false; all_edits.len()];
    for filter in filters {
        let exact = std::slice::from_ref(filter);
        let mut found = false;
        for (req, pick) in all_files.iter().zip(&mut picked) {
            if files::matches_target(&req.target, &req.target_raw, exact) {
                *pick = Picked::Whole;
                found = true;
            }
        }
        for (req, pick) in all_edits.iter().zip(&mut picked_edits) {
            if edits::matches_target(req, exact) {
                *pick = true;
                found = true;
            }
        }
        let path = files::resolve_target_arg(filter);
        if found || !path.is_absolute() {
            continue;
        }
        for (req, pick) in all_files.iter().zip(&mut picked) {
            if req.target.starts_with(&path) {
                *pick = Picked::Whole;
            } else if deploys_under(req, &path)? {
                match pick {
                    Picked::No => *pick = Picked::Under(vec![path.clone()]),
                    Picked::Whole => {}
                    Picked::Under(paths) => paths.push(path.clone()),
                }
            }
        }
        for (req, pick) in all_edits.iter().zip(&mut picked_edits) {
            *pick |= req.path.starts_with(&path);
        }
    }
    let mut selected = vec![];
    for (req, pick) in all_files.iter().zip(picked) {
        match pick {
            Picked::No => {}
            Picked::Whole => selected.push(req.clone()),
            Picked::Under(paths) => selected.push(narrow(req, paths)?),
        }
    }
    let selected_edits = all_edits
        .iter()
        .zip(picked_edits)
        .filter(|(_, pick)| *pick)
        .map(|(req, _)| req.clone())
        .collect();
    Ok((selected, selected_edits))
}

/// Whether a path is one `filters` name, for files that no entry declares.
pub fn names_path(path: &Path, filters: &[String]) -> bool {
    files::matches_target(path, &path.display_user(), filters)
        || filters.iter().any(|filter| {
            let filter = files::resolve_target_arg(filter);
            filter.is_absolute() && path.starts_with(filter)
        })
}

/// The error for `filters` that name nothing.
pub fn no_match(all_files: &[FileRequest], filters: &[String]) -> eyre::Report {
    for filter in filters {
        let path = files::resolve_target_arg(filter);
        // the whole tree is one link, so there is no part of it to act on
        if let Some(req) = all_files.iter().find(|req| {
            req.mode == FileMode::Symlink && beneath(&path, &req.target) && req.source.is_dir()
        }) {
            let target = req.target.display_user();
            return eyre::eyre!(
                "{filter} is inside {target}, which mode = \"symlink\" deploys as one link to {}; use {target} instead",
                req.source.display_user(),
            );
        }
    }
    eyre::eyre!("no dotfiles matched target filter: {}", filters.join(", "))
}

fn beneath(path: &Path, dir: &Path) -> bool {
    path != dir && path.starts_with(dir)
}

/// Whether `req` walks a source directory and has something to do at or
/// beneath `path`: a file to deploy, or a link whose source is gone.
fn deploys_under(req: &FileRequest, path: &Path) -> Result<bool> {
    if !matches!(req.mode, FileMode::Copy | FileMode::SymlinkEach)
        || !beneath(path, &req.target)
        || !req.source.is_dir()
    {
        return Ok(false);
    }
    let narrowed = with_only(req, vec![path.to_path_buf()]);
    Ok(!files::directory_source_files(&narrowed)?.is_empty()
        || req.mode == FileMode::SymlinkEach && !files::stale_links(&narrowed)?.is_empty())
}

fn with_only(req: &FileRequest, only: Vec<PathBuf>) -> FileRequest {
    FileRequest {
        only,
        ..req.clone()
    }
}

/// `req` for `paths` of its tree alone, named by them.
fn narrow(req: &FileRequest, paths: Vec<PathBuf>) -> Result<FileRequest> {
    let mut only = outermost(paths);
    if req.mode == FileMode::SymlinkEach {
        // a directory that is one link to its source becomes a directory of
        // links, which has to hold all of its files, not only the named ones
        let folded = files::folded_source_links(&with_only(req, only.clone()))?;
        only.extend(folded.into_iter().map(|(link, _)| link));
        only = outermost(only);
    }
    if only.contains(&req.target) {
        return Ok(req.clone());
    }
    let target_raw = only
        .iter()
        .map(|path| path.display_user())
        .collect::<Vec<_>>()
        .join(", ");
    Ok(FileRequest {
        target_raw,
        ..with_only(req, only)
    })
}

/// `paths` sorted, without those beneath another one.
fn outermost(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths.sort();
    let mut out: Vec<PathBuf> = vec![];
    for path in paths {
        if !out.iter().any(|outer| path.starts_with(outer)) {
            out.push(path);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_paths_collapse_into_the_outer_one() {
        let paths = ["/h/b/c", "/h/a", "/h/b", "/h/a", "/h/bc"].map(PathBuf::from);
        assert_eq!(
            outermost(paths.to_vec()),
            ["/h/a", "/h/b", "/h/bc"].map(PathBuf::from)
        );
    }

    #[test]
    fn a_directory_is_not_beneath_itself() {
        assert!(beneath(Path::new("/h/a/b"), Path::new("/h/a")));
        assert!(!beneath(Path::new("/h/a"), Path::new("/h/a")));
        assert!(!beneath(Path::new("/h/ab"), Path::new("/h/a")));
    }
}
