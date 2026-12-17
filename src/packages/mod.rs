//! Native packages belong to a project. Each effective set
//! is solved as one group and has its own lock, independent of tool versions.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::lockfile::{Lockfile, lockfile_path_for_config};
use crate::platform::Platform;
use eyre::{Result, bail, ensure, eyre};
use indexmap::IndexMap;
use mise_pkg_core::PackageRequest;
use serde::{Deserialize, Serialize};

pub mod activation;
#[cfg(unix)]
mod conda;
mod plan;
pub(crate) mod scopes;
pub use scopes::{install_scopes, lock_scopes};
mod spec;
pub use plan::{Change, Mode, Plan};

pub type Roots = BTreeMap<String, String>;
pub type NativeLocks = BTreeMap<String, BTreeMap<String, NativeLock>>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeLock {
    pub roots: Roots,
    pub group: Group,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Group {
    pub channel: String,
    pub lock: mise_pkg_conda::GroupLock,
}

pub fn ensure_enabled() -> Result<()> {
    crate::config::Settings::get().ensure_experimental(mise_config::experimental::PACKAGES.what)
}

/// The tool and library namespaces are separate. An explicit provider on a
/// root restricts the whole solve, including requests inherited by a task.
fn requests(roots: &Roots) -> Result<Vec<PackageRequest>> {
    roots
        .iter()
        .map(|(key, version)| {
            spec::validate_name(key)?;
            let name = match key.split_once(':') {
                Some(("conda", name)) => name,
                Some((provider, _)) => {
                    bail!("native package provider {provider} is not available for this group")
                }
                None => key,
            };
            ensure!(
                !version.is_empty() && !version.contains(['\n', '\r', '\0']),
                "invalid package version for {key}"
            );
            Ok(PackageRequest {
                name: name.to_string(),
                version: version.clone(),
                outputs: Vec::new(),
            })
        })
        .collect()
}

pub fn package_name(key: &str) -> &str {
    key.split_once(':').map_or(key, |(_, name)| name)
}

fn overlay(roots: &mut Roots, local: &IndexMap<String, String>) -> Result<()> {
    let mut seen = std::collections::BTreeSet::new();
    for (key, version) in local {
        let name = package_name(key);
        ensure!(
            seen.insert(name.to_ascii_lowercase()),
            "multiple package declarations for {name} in one scope"
        );
        roots.retain(|k, _| !package_name(k).eq_ignore_ascii_case(name));
        roots.insert(key.clone(), version.clone());
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct Scope {
    global: bool,
    local: bool,
    pub path: PathBuf,
    pub id: String,
    pub roots: Roots,
}

/// Normalize separators without changing literal Unix backslashes.
pub(crate) fn scope_dir(dir: &Path) -> String {
    dir.components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// An environment-specific child declaration owns its local lock variant.
/// Otherwise keep the environment selected by the inherited overlay.
pub(crate) fn inherited_local_name(file: &Path, overlay: &Path) -> String {
    match crate::lockfile::extract_env_from_config_path(file)
        .or_else(|| crate::lockfile::extract_env_from_config_path(overlay))
    {
        Some(env) => format!("mise.{env}.local.lock"),
        None => "mise.local.lock".into(),
    }
}

/// A single read per target during a planning or pruning pass. Publishing
/// always reopens the files under the write guards.
#[derive(Default)]
struct LockViews(BTreeMap<PathBuf, Lockfile>);

impl LockViews {
    fn read(&mut self, config: &Config, path: &Path) -> Result<&Lockfile> {
        use std::collections::btree_map::Entry;
        Ok(match self.0.entry(path.to_path_buf()) {
            Entry::Occupied(view) => view.into_mut(),
            Entry::Vacant(view) => {
                view.insert(crate::lockfile::read_lockfile_as_trusted(config, path)?)
            }
        })
    }
}

impl Scope {
    pub fn project(config: &Config) -> Result<Option<Self>> {
        Self::project_for(config, false, true)
    }

    /// Shared locks must be reproducible without the user's local overlays.
    pub fn project_for_lock(config: &Config, global: bool, local: bool) -> Result<Option<Self>> {
        Ok(Self::project_for(config, global, local)?
            .filter(|scope| scope.global == global && scope.local == local))
    }

    fn project_for(
        config: &Config,
        global_only: bool,
        include_local: bool,
    ) -> Result<Option<Self>> {
        // A project group must be reproducible on machines with different
        // global configs. Global packages are a fallback outside such a group.
        let use_global = global_only
            || !config.config_files.iter().any(|(path, file)| {
                !crate::config::is_global_config(path)
                    && (include_local || !crate::lockfile::is_local_config(path))
                    && !file.packages().is_empty()
            });
        let mut source = None;
        let mut local_source = None;
        let mut roots = Roots::new();
        for (path, file) in config.config_files.iter().rev() {
            let is_local = crate::lockfile::is_local_config(path);
            if is_local && !include_local {
                continue;
            }
            let local = file.packages();
            if !local.is_empty() && crate::config::is_global_config(path) == use_global {
                overlay(&mut roots, &local)?;
                source = Some(path.as_path());
                if is_local {
                    local_source = source;
                }
            }
        }
        Ok(source.map(|path| {
            // The nearest declaration owns the directory and monorepo ID.
            // An inherited local overlay only selects the local lock filename.
            let mut scope = Self::new(config, path, "project".into(), roots);
            if let Some(local) = local_source
                && !scope.local
            {
                scope.path.set_file_name(inherited_local_name(path, local));
                scope.local = true;
            }
            scope
        }))
    }

    fn new(config: &Config, file: &Path, mut id: String, roots: Roots) -> Self {
        use crate::config::config_file::config_root::project_by_name;
        let monorepo = config.monorepo_lockfile_root();
        if let Some(root) = &monorepo
            && let Ok(dir) = project_by_name(file).strip_prefix(root)
            && !dir.as_os_str().is_empty()
        {
            id = format!("{}/{}", scope_dir(dir), id);
        }
        let (path, local) = lockfile_path_for_config(file, monorepo.as_deref());
        Self {
            global: crate::config::is_global_config(file),
            local,
            path,
            id,
            roots,
        }
    }

    pub fn locked<'a>(&self, lockfile: &'a Lockfile) -> Option<&'a NativeLock> {
        lockfile
            .native_packages()
            .get(&Platform::current().to_key())?
            .get(&self.id)
    }

    pub fn check_lock(&self, config: &Config) -> Result<()> {
        ensure_enabled()?;
        let file = crate::lockfile::read_lockfile_as_trusted(config, &self.path)?;
        if self.roots.is_empty() {
            ensure!(
                self.locked(&file).is_none(),
                "stale native package lock for {} in {}",
                self.id,
                self.path.display()
            );
            return Ok(());
        }
        let pin = self.matching(&file)?;
        let requests = requests(&self.roots)?;
        #[cfg(unix)]
        conda::check_lock(&pin.group, &requests)?;
        #[cfg(not(unix))]
        for request in requests {
            ensure!(
                pin.group
                    .lock
                    .packages
                    .iter()
                    .any(|p| p.name.eq_ignore_ascii_case(&request.name)),
                "missing native package {} in {}",
                request.name,
                self.path.display()
            );
        }
        Ok(())
    }

    fn matching<'a>(&self, lockfile: &'a Lockfile) -> Result<&'a NativeLock> {
        self.locked(lockfile)
            .filter(|pin| pin.roots == self.roots)
            .ok_or_else(|| {
                eyre!(
                    "missing or stale native package lock for {} in {}. Run `mise lock`",
                    self.id,
                    self.path.display()
                )
            })
    }
}

pub(crate) fn prefix(config: &Config) -> Result<Option<PathBuf>> {
    let Some(scope) = Scope::project(config)? else {
        return Ok(None);
    };
    ensure_enabled()?;
    let file = crate::lockfile::read_lockfile_as_trusted(config, &scope.path)?;
    let pin = scope.matching(&file)?;
    #[cfg(unix)]
    return conda::installed_for(&pin.group, &requests(&scope.roots)?).map(Some);
    #[cfg(not(unix))]
    {
        let _ = pin;
        bail!("native package installation requires Unix")
    }
}

#[cfg(test)]
mod overlay_tests {
    use super::*;

    #[test]
    fn conda_identity_is_case_insensitive_across_layers() {
        let mut roots = Roots::from([("zlib".into(), ">=2".into())]);
        let mut local = IndexMap::from([("conda:ZLIB".into(), "*".into())]);
        overlay(&mut roots, &local).unwrap();
        assert_eq!(roots, Roots::from([("conda:ZLIB".into(), "*".into())]));
        local.insert("zlib".into(), "*".into());
        assert!(overlay(&mut roots, &local).is_err());
    }
}
