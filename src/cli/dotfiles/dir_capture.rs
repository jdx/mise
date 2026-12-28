//! Capturing a live directory into a source directory that already exists.
//!
//! The live directory then usually holds links that mise made to that same
//! source. Putting it in the source's place would replace each file with a link
//! to itself, so only what the source does not hold yet is captured, path by
//! path.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use eyre::{Result, bail};
use walkdir::WalkDir;

use super::add::{MovedTarget, move_target, remove_path};
use crate::file;
use crate::path::PathExt;
use crate::system;
use crate::system::files::{FileMode, FileRequest};

/// What to capture from a live directory into its existing source directory.
/// Source files that nothing here replaces stay as they are.
pub(super) struct DirCapture {
    /// the source directory, with any symlink to it resolved
    pub(super) root: PathBuf,
    /// live links that already lead to their own source path
    pub(super) linked: Vec<PathBuf>,
    /// directories the source lacks, parents first
    dirs: Vec<CapturedPath>,
    files: Vec<CapturedPath>,
}

struct CapturedPath {
    live: PathBuf,
    stored: PathBuf,
    /// for a live link to another path of the source that this capture
    /// replaces: that path, relative to `root`. Its old contents are stored
    /// instead of the link, which nothing else would hold
    contents_of: Option<PathBuf>,
}

impl DirCapture {
    /// The capture of the live directory `live` into `source`, which is the
    /// source of `req` or a directory in it. `None` when `live` can take the
    /// place of `source` as a whole: `source` is not a directory yet, or
    /// nothing in `live` leads into it and `mode` keeps the two identical.
    pub(super) fn plan(
        req: Option<&FileRequest>,
        mode: FileMode,
        live: &Path,
        source: &Path,
    ) -> Result<Option<Self>> {
        if !live.is_dir() || !source.is_dir() {
            return Ok(None);
        }
        let canonical_root = dunce::canonicalize(source)?;
        let root = if file::is_symlink_or_junction(source) {
            canonical_root.clone()
        } else {
            source.to_path_buf()
        };
        // where `source` is in the entry's tree, which `exclude` is read from
        let beneath = match req {
            Some(req) => source.strip_prefix(&req.source)?,
            None => Path::new(""),
        };
        // symlink-each links the files the source holds and leaves the rest of
        // the directory alone, so a live directory without a source file (an
        // excluded one, say) does not mean the file was deleted
        let mut applies = mode == FileMode::SymlinkEach;
        let mut capture = Self {
            root,
            linked: vec![],
            dirs: vec![],
            files: vec![],
        };
        let mut names = HashSet::new();
        let mut replaced = HashSet::new();
        let mut walk = WalkDir::new(live)
            .min_depth(1)
            .sort_by_file_name()
            .into_iter();
        while let Some(entry) = walk.next() {
            let entry = entry?;
            let live_path = entry.path().to_path_buf();
            let rel = system::dotfile_groups::source_rel_for(
                &capture.root,
                live_path.strip_prefix(live)?,
                req.is_some_and(|req| req.dot_prefix),
            );
            let is_dir = entry.file_type().is_dir();
            if req.is_some_and(|req| system::files::is_excluded(&beneath.join(&rel), &req.exclude))
            {
                if is_dir {
                    walk.skip_current_dir();
                }
                continue;
            }
            let stored = capture.root.join(&rel);
            if !names.insert(rel.clone()) {
                bail!(
                    "{} and another path beside it are both stored as {} with dot_prefix",
                    live_path.display_user(),
                    stored.display_user()
                );
            }
            let existing = std::fs::symlink_metadata(&stored).ok();
            let mut contents_of = None;
            if is_dir {
                if existing.as_ref().is_some_and(|meta| meta.is_dir()) {
                    continue;
                }
                if existing.is_some() && stored.is_dir() {
                    bail!(
                        "{} is a directory, but its source {} is a symlink to one; change what the symlink leads to instead",
                        live_path.display_user(),
                        stored.display_user()
                    );
                }
            } else if system::files::link_points_to(&stored, &live_path) {
                applies = true;
                capture.linked.push(live_path);
                continue;
            } else if file::is_symlink_or_junction(&live_path) {
                contents_of = dunce::canonicalize(&live_path)
                    .ok()
                    .and_then(|dest| Some(dest.strip_prefix(&canonical_root).ok()?.to_path_buf()));
                applies |= contents_of.is_some();
            }
            if existing.is_some() {
                replaced.insert(rel);
            }
            let captured = CapturedPath {
                live: live_path,
                stored,
                contents_of,
            };
            if is_dir {
                capture.dirs.push(captured);
            } else {
                capture.files.push(captured);
            }
        }
        if !applies {
            return Ok(None);
        }
        let canonical_live = dunce::canonicalize(live)?;
        if canonical_root.starts_with(&canonical_live) {
            bail!(
                "{} contains its own source {}; add the files in it one at a time",
                live.display_user(),
                source.display_user()
            );
        }
        for path in &mut capture.files {
            // what the link leads to stays in the source, so the link does too
            if path
                .contents_of
                .as_ref()
                .is_some_and(|rel| !rel.ancestors().any(|dir| replaced.contains(dir)))
            {
                path.contents_of = None;
            }
        }
        Ok(Some(capture))
    }

    /// Whether the source already holds everything in the live directory.
    pub(super) fn is_empty(&self) -> bool {
        self.dirs.is_empty() && self.files.is_empty()
    }

    /// Move what is captured into the source. `backup` is a copy of the source
    /// from before the capture.
    pub(super) fn move_live(&self, backup: &Path, moved: &mut Vec<MovedTarget>) -> Result<()> {
        self.store(|path| {
            let contents = path.contents_of.as_ref().map(|rel| backup.join(rel));
            move_target(&path.live, &path.stored, contents.as_deref(), moved)
        })
    }

    /// Copy what is captured into the source, leaving the live directory as it
    /// is. `backup` is a copy of the source from before the capture.
    pub(super) fn copy_live(&self, backup: &Path) -> Result<()> {
        self.store(|path| {
            if let Some(rel) = &path.contents_of {
                system::files::copy_path(&backup.join(rel), &path.stored)
            } else if file::is_symlink_or_junction(&path.live) {
                file::SavedLink::read(&path.live)?.write(&path.stored)
            } else if path.live.is_file() {
                system::files::copy_path(&path.live, &path.stored)
            } else {
                // a socket or a pipe holds nothing to copy
                Ok(())
            }
        })
    }

    fn store(&self, mut store_file: impl FnMut(&CapturedPath) -> Result<()>) -> Result<()> {
        for dir in &self.dirs {
            remove_path(&dir.stored)?;
            file::create_dir_all(&dir.stored)?;
        }
        for path in &self.files {
            remove_path(&path.stored)?;
            store_file(path)?;
        }
        // last, so that a read-only directory can be filled first
        for dir in self.dirs.iter().rev() {
            std::fs::set_permissions(&dir.stored, std::fs::metadata(&dir.live)?.permissions())?;
        }
        Ok(())
    }
}
