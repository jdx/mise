//! Bootstrap publishes a single index after validating all selected snapshots.
//! Discovery only reads that index. It never resolves refs or runs Git.
use crate::{dirs, file};
use jdx_err::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, RwLock};

pub const REVIEW: &str = "__MISE_CONF_D_REVIEW";
pub static REVIEW_DIR: LazyLock<Option<PathBuf>> =
    LazyLock::new(|| std::env::var_os(REVIEW).map(PathBuf::from));

/// Only the direct bootstrap child is a review pass. Called before starting
/// any threads, so commands run by hooks inherit the published selection.
pub fn take_review_dir() {
    if REVIEW_DIR.is_some() {
        mise_util::env::remove_var(REVIEW);
    }
}

pub const PULL: &str = "__MISE_SIGNED_PULL";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Folder {
    pub source: String,
    pub env: Vec<String>,
    pub commit: String,
    pub digest: String,
    #[serde(skip)]
    pub preview: Option<PathBuf>,
}

pub type Folders = BTreeMap<String, Folder>;
pub type Index = BTreeMap<PathBuf, Folders>;

pub fn directory() -> PathBuf {
    dirs::DATA.join("conf-d")
}

pub fn index_path() -> PathBuf {
    directory().join("installed.json")
}

pub fn read() -> Result<Index> {
    let mut index = match file::read_config_to_string_if_exists(index_path())? {
        Some(text) => serde_json::from_str(&text)?,
        None => Index::new(),
    };
    if let Some((staged, stable)) = staged_owner()
        && let Some(folders) = index.remove(&stable)
    {
        index.insert(staged, folders);
    }
    Ok(index)
}

// The remote controller already sends a stable identity for the project.
// Use that for storage, but always use the current trust root for discovery.
fn staged_owner() -> Option<(PathBuf, PathBuf)> {
    let id = crate::system::remote::staged_project_id()?;
    // Hooks and tasks can change directory before invoking mise again.
    let root = std::env::var_os(crate::system::remote::CONF_D_PROJECT)?;
    let project = std::fs::canonicalize(root).ok()?;
    Some((project.join(".mise"), directory().join("remote").join(id)))
}

/// current_dir() resolves symlinked parents, while discovery keeps the
/// user's spelling of the config directory as the global index key.
pub fn is_global_dir(cwd: &Path) -> bool {
    cwd == *dirs::CONFIG || dunce::canonicalize(*dirs::CONFIG).is_ok_and(|dir| dir == cwd)
}

pub fn source_id(name: &str, source: &str) -> String {
    crate::hash::hash_sha256_to_str(&format!("{name}\0{source}"))
}

pub fn publish(mut index: Index) -> Result<()> {
    if let Some((staged, stable)) = staged_owner()
        && let Some(folders) = index.remove(&staged)
    {
        index.insert(stable, folders);
    }
    let bytes = serde_json::to_vec_pretty(&index)?;
    if bytes.len() as u64 > file::CONFIG_FILE_LIMIT {
        jdx_err::bail!("installed conf.d index is too large");
    }
    file::write_atomic(index_path(), bytes)?;
    Ok(())
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && !name.ends_with('.')
        && !name.ends_with(".toml")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
}

// Keep every revision in the owning project's directory so trust removal
// also reaches records for inactive or retired snapshots.
fn owner_key(owner: &Path) -> String {
    let stable = staged_owner().filter(|(staged, _)| staged == owner);
    let owner = stable.as_ref().map_or(owner, |(_, stable)| stable);
    crate::hash::hash_sha256_to_str(&owner.to_string_lossy())
}

pub(super) fn project_storage(project: &Path) -> PathBuf {
    directory().join(owner_key(&project.join(".mise")))
}

impl Folder {
    pub fn path(&self, owner: &Path, name: &str) -> PathBuf {
        // Derive the path rather than trusting arbitrary paths in an index.
        let key = crate::hash::hash_sha256_to_str(&format!(
            "{name}\0{}\0{}\0{}",
            self.source, self.commit, self.digest
        ));
        self.preview
            .clone()
            .unwrap_or_else(directory)
            .join(owner_key(owner))
            .join(key)
            .join("mise/conf.d")
            .join(name)
    }

    pub fn selected(&self, envs: &[String]) -> bool {
        self.env.is_empty() || self.env.iter().any(|s| envs.contains(s))
    }
}

static ACTIVE: LazyLock<RwLock<Index>> = LazyLock::new(|| {
    let index = if std::env::var_os(PULL).is_some() || REVIEW_DIR.is_some() {
        Index::new()
    } else {
        read().unwrap_or_else(|e| {
            warn!("cannot read installed conf.d folders: {e:#}");
            Index::new()
        })
    };
    RwLock::new(index)
});

/// Install a candidate for this invocation only. A dry run stops here.
pub fn preview(index: Index) {
    *ACTIVE.write().unwrap() = index;
}

pub(super) fn empty() -> bool {
    ACTIVE.read().unwrap().is_empty()
}

pub(super) fn folders(owner: &Path, envs: &[String]) -> Vec<PathBuf> {
    matching_folders(owner, |f| f.selected(envs))
}

pub(super) fn all_project_folders(project: &Path) -> Vec<PathBuf> {
    matching_folders(&project.join(".mise"), |_| true)
}

fn matching_folders(owner: &Path, include: impl Fn(&Folder) -> bool) -> Vec<PathBuf> {
    let index = ACTIVE.read().unwrap();
    let Some(entries) = index.get(owner) else {
        return vec![];
    };
    entries
        .iter()
        .filter(|(name, f)| valid_name(name) && include(f))
        .map(|(name, f)| f.path(owner, name))
        .collect()
}

/// A project snapshot stays under the trust and lockfile of its project.
/// No other file in the data directory gets this treatment.
pub(super) fn project(path: &Path) -> Option<PathBuf> {
    let owner = owner(path)?;
    if owner == *dirs::CONFIG {
        return None;
    }
    owner.parent().map(Path::to_path_buf)
}

pub(crate) fn owner(path: &Path) -> Option<PathBuf> {
    let root = path.parent()?;
    if root.parent()?.file_name()? != "conf.d" {
        return None;
    }
    let name = root.file_name()?.to_str()?;
    let index = ACTIVE.read().unwrap();
    index.iter().find_map(|(owner, entries)| {
        let f = entries.get(name)?;
        (f.path(owner, name) == root).then(|| owner.clone())
    })
}
