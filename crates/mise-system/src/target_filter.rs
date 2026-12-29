//! Which `[dotfiles]` entries the target arguments of `mise dot apply`,
//! `diff` and `status` name.
//!
//! An argument that is the target of an entry names that entry. Any other one
//! is a path: it names the entries whose targets lie beneath it, and the part
//! of a `copy` or `symlink-each` tree that deploys there. A relative argument
//! starts from the current directory.

use std::path::{Path, PathBuf};

use jdx_err::Result;
use mise_util::file;
use mise_util::path::PathExt;

use crate::edits::{self, EditRequest};
use crate::files::{self, FileMode, FileRequest};

#[derive(Clone, PartialEq)]
enum Picked {
    No,
    Whole,
    /// only these paths of the entry's tree
    Under(Vec<PathBuf>),
}

impl Picked {
    fn add(&mut self, path: &Path) {
        match self {
            Picked::No => *self = Picked::Under(vec![path.to_path_buf()]),
            Picked::Whole => {}
            Picked::Under(paths) => paths.push(path.to_path_buf()),
        }
    }
}

struct Selection<'a> {
    files: &'a [FileRequest],
    edits: &'a [EditRequest],
    picked: Vec<Picked>,
    picked_edits: Vec<bool>,
}

/// What the target arguments of a command name.
pub struct Selected {
    pub files: Vec<FileRequest>,
    pub edits: Vec<EditRequest>,
    /// the arguments that name nothing, or a path in a tree whose source does
    /// not exist (see [`missing_source`])
    pub unmatched: Vec<String>,
}

/// The requests `filters` name, in their order; everything without filters.
/// Entries of a tree come back narrowed to the named paths (see
/// [`FileRequest::only`]), so validate the composed footprint before this.
pub fn select(
    all_files: &[FileRequest],
    all_edits: &[EditRequest],
    filters: &[String],
) -> Result<Selected> {
    if filters.is_empty() {
        return Ok(Selected {
            files: all_files.to_vec(),
            edits: all_edits.to_vec(),
            unmatched: vec![],
        });
    }
    let mut selection = Selection {
        files: all_files,
        edits: all_edits,
        picked: vec![Picked::No; all_files.len()],
        picked_edits: vec![false; all_edits.len()],
    };
    let mut unmatched = vec![];
    for filter in filters {
        // an entry's key as written comes first, whatever it would resolve to
        if selection.pick_exact(filter) {
            continue;
        }
        let from_cwd = files::target_arg_from_cwd(filter)?;
        if from_cwd != *filter && selection.pick_exact(&from_cwd) {
            continue;
        }
        let path = files::resolve_target_arg(&from_cwd);
        // what is known to be at such a path is picked all the same, for status
        if !path.is_absolute()
            || !selection.pick_path(&path)?
            || missing_source_above(all_files, &path).is_some()
        {
            unmatched.push(filter.clone());
        }
    }
    let (files, edits) = selection.finish();
    Ok(Selected {
        files,
        edits,
        unmatched,
    })
}

impl Selection<'_> {
    /// Pick the entries and edits `filter` is the target or the key of.
    fn pick_exact(&mut self, filter: &str) -> bool {
        let filter = [filter.to_string()];
        let mut found = false;
        for (req, pick) in self.files.iter().zip(&mut self.picked) {
            if files::matches_target(&req.target, &req.target_raw, &filter) {
                *pick = Picked::Whole;
                found = true;
            }
        }
        for (req, pick) in self.edits.iter().zip(&mut self.picked_edits) {
            if edits::matches_target(req, &filter) {
                *pick = true;
                found = true;
            }
        }
        found
    }

    /// Pick everything that deploys at or beneath `path`. Where that replaces
    /// a directory link above `path` with a real directory, everything beneath
    /// the link is picked too: it would be gone otherwise.
    fn pick_path(&mut self, path: &Path) -> Result<bool> {
        let mut found = false;
        let mut seen = vec![path.to_path_buf()];
        let mut next = 0;
        while let Some(path) = seen.get(next).cloned() {
            next += 1;
            for (req, pick) in self.files.iter().zip(&mut self.picked) {
                if req.target.starts_with(&path) {
                    *pick = Picked::Whole;
                    found = true;
                } else if deploys_under(req, &path, self.files)? {
                    pick.add(&path);
                    found = true;
                    for link in replaced_links(req, &path)? {
                        if !seen.contains(&link) {
                            seen.push(link);
                        }
                    }
                }
            }
            for (req, pick) in self.edits.iter().zip(&mut self.picked_edits) {
                if req.path.starts_with(&path) {
                    *pick = true;
                    found = true;
                }
            }
        }
        Ok(found)
    }

    fn finish(self) -> (Vec<FileRequest>, Vec<EditRequest>) {
        let files = self
            .files
            .iter()
            .zip(&self.picked)
            .filter(|(_, pick)| **pick != Picked::No)
            .map(|(req, pick)| narrow(req, pick))
            .collect();
        let edits = self
            .edits
            .iter()
            .zip(self.picked_edits)
            .filter(|(_, pick)| *pick)
            .map(|(req, _)| req.clone())
            .collect();
        (files, edits)
    }
}

/// The absolute path a target argument names, relative ones starting from the
/// current directory.
fn named_path(filter: &str) -> Option<PathBuf> {
    let filter = files::target_arg_from_cwd(filter).ok()?;
    Some(files::resolve_target_arg(&filter)).filter(|path| path.is_absolute())
}

/// Whether a path is one `filters` name, for files that no entry declares.
pub fn names_path(path: &Path, filters: &[String]) -> bool {
    files::matches_target(path, &path.display_user(), filters)
        || filters
            .iter()
            .filter_map(|filter| named_path(filter))
            .any(|named| path.starts_with(named))
}

/// The tree `path` lies in whose source does not exist, so what it deploys
/// there is unknown. An entry it depends on may be what creates the source.
fn missing_source_above<'a>(files: &'a [FileRequest], path: &Path) -> Option<&'a FileRequest> {
    files.iter().find(|req| {
        matches!(req.mode, FileMode::Copy | FileMode::SymlinkEach)
            && beneath(path, &req.target)
            && !req.source.exists()
    })
}

/// The error for the first of the unmatched `filters` that names a path in a
/// tree whose source does not exist. Apply may leave out an argument that a
/// config it wrote no longer declares, but not one of these.
pub fn missing_source(all_files: &[FileRequest], filters: &[String]) -> Option<jdx_err::Report> {
    filters.iter().find_map(|filter| {
        let req = missing_source_above(all_files, &named_path(filter)?)?;
        let target = req.target.display_user();
        Some(jdx_err::err!(
            "{filter} is inside {target}, whose source {} does not exist; apply {target} or the whole config first",
            req.source.display_user(),
        ))
    })
}

/// The error for `filters` that name nothing.
pub fn no_match(all_files: &[FileRequest], filters: &[String]) -> jdx_err::Report {
    for filter in filters {
        let Some(path) = named_path(filter) else {
            continue;
        };
        // the whole tree is one link, so there is no part of it to act on
        if let Some(req) = all_files.iter().find(|req| {
            req.mode == FileMode::Symlink && beneath(&path, &req.target) && req.source.is_dir()
        }) {
            let target = req.target.display_user();
            return jdx_err::err!(
                "{filter} is inside {target}, which mode = \"symlink\" deploys as one link to {}; use {target} instead",
                req.source.display_user(),
            );
        }
    }
    if let Some(err) = missing_source(all_files, filters) {
        return err;
    }
    jdx_err::err!("no dotfiles matched target filter: {}", filters.join(", "))
}

fn beneath(path: &Path, dir: &Path) -> bool {
    path != dir && path.starts_with(dir)
}

/// Whether `req` walks a source directory and has something to do at or
/// beneath `path`: a file to deploy, or a link that no entry of `active`
/// deploys any more, whether its source file is gone or the entry's source was
/// another directory then.
fn deploys_under(req: &FileRequest, path: &Path, active: &[FileRequest]) -> Result<bool> {
    if !matches!(req.mode, FileMode::Copy | FileMode::SymlinkEach)
        || !beneath(path, &req.target)
        || !req.source.is_dir()
    {
        return Ok(false);
    }
    let narrowed = with_only(req, vec![path.to_path_buf()]);
    Ok(!files::directory_source_files(&narrowed)?.is_empty()
        || req.mode == FileMode::SymlinkEach && !files::stale_links(&narrowed)?.is_empty()
        || files::has_reconciled_links(&narrowed, active)?)
}

fn with_only(req: &FileRequest, only: Vec<PathBuf>) -> FileRequest {
    FileRequest {
        only,
        ..req.clone()
    }
}

/// The directory links above `path` that applying `req` there replaces with
/// real directories: one into its own source, or with `--force` any other.
/// The target itself may be a link, which stays unless it is one of the first.
/// Also the directories an apply that failed has left half way between the two.
fn replaced_links(req: &FileRequest, path: &Path) -> Result<Vec<PathBuf>> {
    if req.mode == FileMode::Copy {
        // a link an earlier copy made, where the source has a directory now
        let mut links = files::outgrown_links(&with_only(req, vec![path.to_path_buf()]))?;
        links.retain(|link| beneath(path, link) && link.starts_with(&req.target));
        return Ok(links);
    }
    if req.mode != FileMode::SymlinkEach {
        return Ok(vec![]);
    }
    let mut links = path
        .ancestors()
        .skip(1)
        .take_while(|dir| beneath(dir, &req.target))
        .filter(|dir| file::is_symlink_or_junction(dir) && dir.is_dir())
        .map(Path::to_path_buf)
        .collect::<Vec<_>>();
    let narrowed = with_only(req, vec![path.to_path_buf()]);
    links.extend(
        files::folded_source_links(&narrowed)?
            .into_iter()
            .map(|(link, _)| link)
            .filter(|link| *link == req.target),
    );
    links.extend(
        files::unfinished_dirs(req)
            .into_iter()
            .filter(|dir| path != dir && path.starts_with(dir) && dir.starts_with(&req.target)),
    );
    Ok(links)
}

/// `req` as it was picked, named by its paths when it is not picked whole.
fn narrow(req: &FileRequest, pick: &Picked) -> FileRequest {
    let Picked::Under(paths) = pick else {
        return req.clone();
    };
    let only = outermost(paths.clone());
    let target_raw = only
        .iter()
        .map(|path| path.display_user())
        .collect::<Vec<_>>()
        .join(", ");
    FileRequest {
        target_raw,
        ..with_only(req, only)
    }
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
