//! What each `prune = true` merge entry last wrote to its target.
//!
//! A merge owns the keys in its source, but the target does not say which of
//! its keys those are. This record does, so a key that leaves the source can
//! be taken out of the target again. It holds the path of every key and a
//! digest of its value, never the value, and only its owner can read it.
//!
//! Only entries that ask for pruning have a record. A key is claimed by an
//! apply that ran with `prune = true`, so turning the option on never removes
//! a key that left the source before that.

use std::io::Write;
use std::path::PathBuf;

use eyre::Result;
use mise_util::hash::hash_to_str;
use mise_util::path::PathExt;
use mise_util::structured_merge::OwnedKey;
use mise_util::{dirs, file};
use serde::{Deserialize, Serialize};

use crate::edits::EditRequest;
use crate::files::lexical_normalize;

const MERGE_RECORD_VERSION: u8 = 1;

/// New fields must default, so a record written by an older mise still loads;
/// bump the version only for an incompatible change.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct MergeRecord {
    version: u8,
    target: PathBuf,
    id: String,
    keys: Vec<OwnedKey>,
}

fn record_path(req: &EditRequest) -> PathBuf {
    let key = (lexical_normalize(&req.path), &req.id);
    dirs::STATE
        .join("dotfiles")
        .join("merges")
        .join(format!("{}.toml", hash_to_str(&key)))
}

/// The keys `req` last wrote. A missing, unreadable, or foreign record proves
/// nothing, so it reads as no keys at all and nothing is removed.
pub(crate) fn load(req: &EditRequest) -> Vec<OwnedKey> {
    let path = record_path(req);
    if !path.exists() {
        return vec![];
    }
    let record = file::read_to_string(&path)
        .and_then(|contents| toml::from_str::<MergeRecord>(&contents).map_err(Into::into));
    match record {
        Ok(record)
            if record.version == MERGE_RECORD_VERSION
                && record.target == lexical_normalize(&req.path)
                && record.id == req.id =>
        {
            record.keys
        }
        Ok(_) => {
            warn!(
                "edits: ignoring invalid merge record {}",
                path.display_user()
            );
            vec![]
        }
        Err(err) => {
            warn!(
                "edits: failed to read merge record {}: {err}",
                path.display_user()
            );
            vec![]
        }
    }
}

/// Record `keys` as what `req` last wrote. A record that cannot be written
/// only means a key retired later stays, so it warns.
pub(crate) fn save(req: &EditRequest, keys: Vec<OwnedKey>) {
    let path = record_path(req);
    if path.exists() && load(req) == keys {
        return;
    }
    let record = MergeRecord {
        version: MERGE_RECORD_VERSION,
        target: lexical_normalize(&req.path),
        id: req.id.clone(),
        keys,
    };
    let result = (|| -> Result<()> {
        let dir = path.parent().expect("merge record parent");
        file::create_dir_all(dir)?;
        // created readable by its owner only, and it keeps that mode
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(toml::to_string_pretty(&record)?.as_bytes())?;
        tmp.persist(&path)?;
        Ok(())
    })();
    if let Err(err) = result {
        warn!(
            "edits: failed to write merge record {}: {err}",
            path.display_user()
        );
    }
}

/// Drop the record of `req`: whatever it wrote so far stays in the target.
pub(crate) fn forget(req: &EditRequest) {
    let path = record_path(req);
    if path.exists()
        && let Err(err) = file::remove_file(&path)
    {
        warn!(
            "edits: failed to remove merge record {}: {err}",
            path.display_user()
        );
    }
}
