//! The symlinks that directory copies outside a dotfile group recreated.
//!
//! A group's record names the links its copies made; an entry outside a group has none, so they are
//! kept here, in one record. It has a single use: when a file belongs beneath such a link, apply
//! puts a directory in the link's place instead of writing into wherever it leads (see
//! `outgrown_links`). Nothing is listed as orphaned or pruned because of it.
//!
//! A link is recorded before it is made, and an apply that cannot record it fails: later, nothing
//! would tell it from a link of the user's, which files do go through.

use std::path::PathBuf;

use eyre::{Result, WrapErr, bail};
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

/// Load the record, let `change` modify it, and write it back if that changed it, holding a lock so
/// that two mise processes do not each overwrite what the other recorded.
fn update(change: impl FnOnce(&mut Vec<RecordedPath>)) -> Result<()> {
    let path = record_path();
    let _lock = mise_util::lock_file::LockFile::new(&path).lock()?;
    let before = load()?;
    let mut links = before.clone();
    change(&mut links);
    if links == before {
        return Ok(());
    }
    if links.is_empty() {
        return file::remove_file(&path);
    }
    let version = VERSION;
    file::create_dir_all(path.parent().expect("dotfiles state parent"))?;
    file::write_atomic(
        &path,
        toml::to_string_pretty(&CopiedLinks { version, links })?,
    )
}

/// Record the links `req` recreates, before apply makes them or once it found them in place. One
/// recorded with another text stays while it still holds that text.
pub(crate) fn record(req: &FileRequest) -> Result<()> {
    if req.group.is_some() || req.mode != FileMode::Copy || !req.source.is_dir() {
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
    update(|recorded| {
        recorded.retain(|old| {
            !links.iter().any(|new| new.target == old.target)
                || links.contains(old)
                || old.is_owned()
        });
        for link in links {
            if !recorded.contains(&link) {
                recorded.push(link);
            }
        }
    })
    .wrap_err_with(|| {
        format!(
            "cannot record the links mise makes under {}, so it does not make them",
            req.target.display_user()
        )
    })
}

/// Drop the links an unapply `removed`.
pub(crate) fn forget(removed: &[PathBuf]) {
    if removed.is_empty() || !record_path().exists() {
        return;
    }
    if let Err(err) = update(|links| links.retain(|link| !removed.contains(&link.target))) {
        warn!("files: {err:#}");
    }
}
