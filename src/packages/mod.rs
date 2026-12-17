//! Native packages belong to a project or a single task. Each effective set
//! is solved as one group and has its own lock, independent of tool versions.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::lockfile::{Lockfile, lockfile_path_for_config};
use crate::platform::Platform;
use crate::task::Task;
use eyre::{Result, bail, ensure, eyre};
use indexmap::IndexMap;
use mise_pkg_core::PackageRequest;
use serde::{Deserialize, Serialize};

pub mod activation;
#[cfg(unix)]
mod conda;
mod plan;
pub(crate) mod scopes;
pub(crate) use scopes::declares_task_packages;
pub use scopes::{edit_scopes, install_scopes, lock_scopes, task_config, task_edit_scopes};
mod spec;
pub use plan::{Change, Mode, Plan};
pub use spec::parse_spec;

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

fn unavailable_provider(key: &str) -> Option<&str> {
    match key.split_once(':') {
        Some(("conda", _)) | None => None,
        Some((provider, _)) => Some(provider),
    }
}

/// The tool and library namespaces are separate. An explicit provider on a
/// root restricts the whole solve, including requests inherited by a task.
fn requests(roots: &Roots) -> Result<Vec<PackageRequest>> {
    roots
        .iter()
        .map(|(key, version)| {
            spec::validate_name(key)?;
            if let Some(provider) = unavailable_provider(key) {
                bail!("native package provider {provider} is not available for this group");
            }
            let name = package_name(key);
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
pub(crate) fn scope_dir(dir: &Path) -> Result<String> {
    let dir = dir
        .to_str()
        .ok_or_else(|| eyre!("native package project paths must be valid UTF-8"))?;
    Ok(if cfg!(windows) {
        dir.replace('\\', "/")
    } else {
        dir.to_owned()
    })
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
    pub fn unavailable_provider(&self) -> Option<&str> {
        self.roots.keys().find_map(|key| unavailable_provider(key))
    }

    /// The inherited environment and local overlay can each select a different
    /// lock. Only retire inactive groups belonging to the edited project.
    pub fn retire_removed(config: &Config, file: &Path, groups: &mut Vec<Self>) -> Result<()> {
        let removed = Self::new(config, file, "project".into(), Roots::new())?;
        let previous = [
            Self::project(config)?,
            Self::project_for(config, removed.global, false)?,
        ];
        let variants = previous.into_iter().flatten().filter(|old| {
            old.global == removed.global
                && (!removed.local || old.local)
                && old.id == removed.id
                && old.path.parent() == removed.path.parent()
        });
        for mut retired in variants.chain([removed.clone()]) {
            if !groups
                .iter()
                .any(|group| group.path == retired.path && group.id == retired.id)
            {
                retired.roots.clear();
                groups.push(retired);
            }
        }
        Ok(())
    }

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
        let files = config
            .config_files
            .iter()
            .rev()
            .filter(|(path, _)| {
                (include_local || !crate::lockfile::is_local_config(path))
                    && crate::config::is_global_config(path) == use_global
            })
            .map(|(path, file)| (path.as_path(), file.packages()));
        Self::project_from_declarations(config, files)
    }

    /// Apply package declarations from lowest to highest precedence.
    pub(crate) fn project_from_declarations<'a>(
        config: &Config,
        files: impl IntoIterator<Item = (&'a Path, IndexMap<String, String>)>,
    ) -> Result<Option<Self>> {
        let mut source = None;
        let mut local_source = None;
        let mut environment = None;
        let mut roots = Roots::new();
        for (path, local) in files {
            if local.is_empty() {
                continue;
            }
            overlay(&mut roots, &local)?;
            source = Some(path);
            if crate::lockfile::extract_env_from_config_path(path).is_some() {
                environment = source;
            }
            if crate::lockfile::is_local_config(path) {
                local_source = source;
            }
        }
        let Some(path) = source else { return Ok(None) };
        // The nearest declaration owns the directory. A base local file
        // can override an environment declaration without losing its name.
        let mut scope = Self::new(config, path, "project".into(), roots)?;
        let variant = if let Some(local) = local_source {
            Some(inherited_local_name(path, environment.unwrap_or(local)))
        } else {
            environment
                .and_then(crate::lockfile::extract_env_from_config_path)
                .map(|env| format!("mise.{env}.lock"))
        };
        if let Some(variant) = variant
            && scope.path.file_name() != Some(variant.as_ref())
        {
            scope.path.set_file_name(variant);
            scope.local = local_source.is_some();
            scope.check_inherited_path()?;
        }
        Ok(Some(scope))
    }

    fn new(config: &Config, file: &Path, mut id: String, roots: Roots) -> Result<Self> {
        use crate::config::config_file::config_root::project_by_name;
        let monorepo = config.monorepo_lockfile_root();
        if let Some(root) = &monorepo
            && let Ok(dir) = project_by_name(file).strip_prefix(root)
            && !dir.as_os_str().is_empty()
        {
            id = format!("{}/{}", scope_dir(dir)?, id);
        }
        let (path, local) = lockfile_path_for_config(file, monorepo.as_deref());
        Ok(Self {
            global: crate::config::is_global_config(file),
            local,
            path,
            id,
            roots,
        })
    }

    pub fn from_task(config: &Config, project: Option<&Self>, task: &Task) -> Result<Self> {
        let path = task
            .package_lock_config_path(config)
            .or_else(|| task.config_root.as_ref().map(|root| root.join("mise.toml")))
            .ok_or_else(|| {
                eyre!(
                    "cannot determine the package lock location for {}",
                    task.name
                )
            })?;
        let mut file = path.clone();
        if crate::lockfile::extract_env_from_config_path(&file).is_none()
            && let Some(env) = &task.package_environment
        {
            // An inline overlay keeps the command's config source. It may
            // change the lock variant, never the task's project directory.
            let local = if crate::lockfile::is_local_config(&file) {
                ".local"
            } else {
                ""
            };
            file.set_file_name(format!("mise.{env}{local}.toml"));
        }
        let scope = Self::for_task(config, project, &file, &task.name, &task.packages)?;
        if file != path || task.package_overlay_path.is_some() {
            scope.check_inherited_path()?;
        }
        Ok(scope)
    }

    pub fn for_task(
        config: &Config,
        project: Option<&Self>,
        file: &Path,
        task: &str,
        local: &IndexMap<String, String>,
    ) -> Result<Self> {
        // Global tasks must be independent of the calling project. Base
        // task locks must be reproducible without any local config overlays.
        let global = crate::config::is_global_config(file);
        let include_local = crate::lockfile::is_local_config(file);
        let fallback;
        let project = if project.is_some_and(|s| s.global != global || (s.local && !include_local))
        {
            fallback = Self::project_for(config, global, include_local)?;
            fallback.as_ref().filter(|s| s.global == global)
        } else {
            project
        };
        let mut roots = project.map(|s| s.roots.clone()).unwrap_or_default();
        overlay(&mut roots, local)?;
        let mut scope = Self::new(config, file, format!("task:{task}"), roots)?;
        if crate::lockfile::extract_env_from_config_path(file).is_none()
            && let Some(project) = project
            && project.path.parent() == scope.path.parent()
            && let Some(env) =
                crate::lockfile::extract_env_from_config_path(&project.path.with_extension("toml"))
        {
            let local = if scope.local { ".local" } else { "" };
            scope.path.set_file_name(format!("mise.{env}{local}.lock"));
            scope.check_inherited_path()?;
        }
        Ok(scope)
    }

    fn check_inherited_path(&self) -> Result<()> {
        ensure!(
            !self.path.is_symlink(),
            "inherited native package lock {} must be a regular file",
            self.path.display()
        );
        Ok(())
    }

    pub fn locked<'a>(&self, lockfile: &'a Lockfile) -> Option<&'a NativeLock> {
        lockfile
            .native_packages()
            .get(&Platform::current().to_key())?
            .get(&self.id)
    }

    /// Inspect the lock in the declaring project, with the inherited task
    /// definitions resolved by the invocation that selected this scope.
    pub fn read_lock(&self, owner: &Config, task_view: &Config) -> Result<Lockfile> {
        crate::lockfile::read_lockfile_with_task_view(owner, task_view, &self.path, None)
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
                    "missing or stale native package lock for {} in {}. Run `mise lock{}{}`",
                    self.id,
                    self.path.display(),
                    if self.global { " --global" } else { "" },
                    if self.local { " --local" } else { "" },
                )
            })
    }
}

pub(crate) fn prefix(config: &Config, task: Option<(&Task, &Config)>) -> Result<Option<PathBuf>> {
    let project = Scope::project(config)?;
    let (scope, project_only) = match task {
        Some((t, _)) if !t.packages.is_empty() => {
            (Scope::from_task(config, project.as_ref(), t)?, false)
        }
        _ => match project {
            Some(scope) => (scope, true),
            None => return Ok(None),
        },
    };
    ensure_enabled()?;
    let task_view = task.map_or(config, |(_, view)| view);
    let file = crate::lockfile::read_lockfile_with_task_view(
        config,
        task_view,
        &scope.path,
        project_only.then_some(scope.id.as_str()),
    )?;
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

    #[cfg(unix)]
    #[test]
    fn invalid_project_names_cannot_alias_each_other() {
        use std::os::unix::ffi::OsStrExt;
        for name in [b"apps/\xff", b"apps/\xfe"] {
            assert!(scope_dir(Path::new(std::ffi::OsStr::from_bytes(name))).is_err());
        }
        assert_eq!(scope_dir(Path::new("apps/é")).unwrap(), "apps/é");
    }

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
