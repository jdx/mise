//! The symlinks that directory copies recreated.
//!
//! The record has a single use: when a file belongs beneath such a link, apply puts a directory in
//! the link's place instead of writing into wherever it leads (see `outgrown_links`). Nothing is
//! listed as orphaned or pruned because of it.
//!
//! A link is recorded before it is made, and an apply that cannot record it fails: later, nothing
//! would tell it from a link of the user's, which files do go through. A group's own record is
//! written after the apply and only warns, so its links are here too. Nothing is taken out again,
//! because undo and rollback can bring back a link that an apply or unapply removed.

use std::path::PathBuf;

use jdx_err::{Result, WrapErr, bail};
use serde::{Deserialize, Serialize};

use mise_util::path::PathExt;
use mise_util::{dirs, file};

use crate::dotfile_groups::RecordedPath;
use crate::files::{self, CopyKind, FileMode, FileRequest};

const VERSION: u32 = 1;

#[derive(Debug, Default, Serialize, Deserialize)]
struct CopiedLinks {
    version: u32,
    #[serde(default)]
    links: Vec<RecordedPath>,
}

fn record_path() -> PathBuf {
    dirs::STATE.join("dotfiles").join("copied_links.toml")
}

/// Every link in the record, whether or not it is still there. An error when the record cannot be
/// read, since a link it names must not be written through.
pub(crate) fn load() -> Result<Vec<RecordedPath>> {
    let path = record_path();
    if std::fs::symlink_metadata(&path).is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(vec![]);
    }
    let record = file::read_to_string(&path)
        .and_then(|body| toml::from_str::<CopiedLinks>(&body).map_err(Into::into))
        .wrap_err_with(|| {
            format!(
                "cannot read which links mise made; fix or remove {}",
                path.display_user()
            )
        })?;
    if record.version != VERSION {
        bail!("{} is of another version of mise", path.display_user());
    }
    Ok(record.links)
}

/// Add `made` to the record, holding a lock so that two mise processes do not each overwrite what
/// the other recorded. The lock is beside the record, since they may differ in cache directory.
fn add(made: Vec<RecordedPath>) -> Result<()> {
    let path = record_path();
    let _lock = mise_util::lock_file::LockFile::at(&path.with_extension("lock")).lock()?;
    let mut links = load()?;
    let known = links.len();
    for link in made {
        if !links.contains(&link) {
            links.push(link);
        }
    }
    if links.len() == known {
        return Ok(());
    }
    let version = VERSION;
    file::write_atomic(
        &path,
        toml::to_string_pretty(&CopiedLinks { version, links })?,
    )
}

/// Record the links `req` recreates, before apply makes them or once it found them in place.
pub(crate) fn record(req: &FileRequest) -> Result<()> {
    if req.mode != FileMode::Copy || !req.source.is_dir() {
        return Ok(());
    }
    let mut links = vec![];
    for (source, target) in files::directory_source_files(req)? {
        if let CopyKind::Link(text) = files::copy_kind(req, &source)? {
            // the record is TOML, which holds only UTF-8 paths
            if target.to_str().is_none() || text.to_str().is_none() {
                bail!(
                    "{} cannot be recorded as a link mise made because its name or its target is not UTF-8; exclude it",
                    target.display_user()
                );
            }
            links.push(RecordedPath {
                target,
                root: req.target.clone(),
                link: None,
                link_text: Some(text),
                digest: None,
            });
        }
    }
    if links.is_empty() {
        return Ok(());
    }
    add(links).wrap_err_with(|| {
        format!(
            "cannot record the links mise makes under {}, so it does not make them",
            req.target.display_user()
        )
    })
}
