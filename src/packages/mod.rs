//! Native packages belong to a project or a single task. Each effective set
//! is solved as one group and has its own lock, independent of tool versions.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::lockfile::{Lockfile, lockfile_path_for_config};
use crate::platform::Platform;
use crate::task::Task;
use indexmap::IndexMap;
use jdx_err::{Result, ensure, err};
use serde::{Deserialize, Serialize};

pub mod activation;
#[cfg(unix)]
mod conda;
#[cfg(unix)]
mod fingerprint;
#[cfg(nix_store)]
mod nix;
#[cfg(nix_store)]
pub(crate) use nix::collection_receipt;
#[cfg(all(test, nix_store, target_os = "linux", target_env = "gnu"))]
pub(crate) use nix::install_shell_group;
mod plan;
mod provider;
pub use provider::{Group, matches_name, package_key};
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

pub fn ensure_enabled() -> Result<()> {
    crate::config::Settings::get().ensure_experimental(mise_config::experimental::PACKAGES.what)
}

fn package_name(key: &str) -> &str {
    key.split_once(':').map_or(key, |(_, name)| name)
}

/// Nix attributes are case-sensitive. Preserve provider overrides across
/// layers while keeping different attributes in a Nix group distinct.
pub fn same_declaration(a: &str, b: &str) -> bool {
    if a.starts_with("nix:") && b.starts_with("nix:") {
        a == b
    } else {
        package_name(a).eq_ignore_ascii_case(package_name(b))
    }
}

fn overlay(roots: &mut Roots, local: &IndexMap<String, String>) -> Result<()> {
    let mut seen = Vec::new();
    for (key, version) in local {
        let name = package_name(key);
        ensure!(
            !seen.iter().any(|&prev| same_declaration(prev, key)),
            "multiple package declarations for {name} in one scope"
        );
        seen.push(key.as_str());
        roots.retain(|k, _| !same_declaration(k, key));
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
        .ok_or_else(|| err!("native package project paths must be valid UTF-8"))?;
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
        self.roots
            .keys()
            .find_map(|key| provider::unavailable_provider(key))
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

    /// Select the project scope a task inherits when it has no packages of its own.
    /// Global tasks inherit only global `[packages]`, never the calling project's.
    pub fn project_for_task(config: &Config, task: Option<&Task>) -> Result<Option<Self>> {
        if task.is_some_and(|t| t.global) {
            Self::project_for(config, true, true)
        } else {
            Self::project(config)
        }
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
                err!(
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

    pub async fn check_lock(&self, config: &Config) -> Result<()> {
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
        self.matching(&file)?
            .verify_for_lock_check(&self.path)
            .await
    }

    fn matching<'a>(&self, lockfile: &'a Lockfile) -> Result<&'a NativeLock> {
        self.locked(lockfile)
            .filter(|pin| pin.roots == self.roots)
            .ok_or_else(|| {
                err!(
                    "missing or stale native package lock for {} in {}. Run `mise lock{}{}`",
                    self.id,
                    self.path.display(),
                    if self.global { " --global" } else { "" },
                    if self.local { " --local" } else { "" },
                )
            })
    }
}

/// An explicit flake invocation must not inherit another project's packages,
/// overlays, global defaults or any task group.
#[cfg(all(nix_store, target_os = "linux"))]
pub(crate) fn develop_libraries(
    config: &Config,
    project: &Path,
    store: &Path,
    client: &jdix_lib::nix::Client,
) -> Result<jdix_nix_build::DevShellLibraries> {
    ensure_enabled()?;
    let file = project.join("mise.toml");
    let mut declarations = config
        .config_files
        .iter()
        .filter(|(path, cf)| !crate::config::is_global_config(path) && !cf.packages().is_empty());
    ensure!(
        config.project_root.as_deref() == Some(project)
            && declarations.next().is_some_and(|(path, _)| path == &file)
            && declarations.next().is_none()
            && file.symlink_metadata()?.is_file()
            && crate::config::config_file::is_path_trusted(&file),
        "--with-packages requires a single trusted project [packages] in {}",
        file.display()
    );
    let scope = Scope::project(config)?.ok_or_else(|| err!("missing project packages"))?;
    ensure!(
        scope.id == "project"
            && scope.path == project.join("mise.lock")
            && scope
                .path
                .symlink_metadata()
                .is_ok_and(|meta| meta.is_file()),
        "--with-packages requires a project mise.lock alongside flake.nix"
    );
    let lock = crate::lockfile::read_lockfile_with_task_view(
        config,
        config,
        &scope.path,
        Some(&scope.id),
    )?;
    let pin = scope.matching(&lock)?;
    let Group::Nix(group) = &pin.group else {
        jdx_err::bail!("--with-packages requires Nix packages");
    };
    nix::develop(store, group, &pin.requests()?, client)
}

pub(crate) fn environment(
    config: &Config,
    task: Option<(&Task, &Config)>,
) -> Result<Option<jdix_core::PackageEnvironment>> {
    let project = Scope::project_for_task(config, task.map(|(t, _)| t))?;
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
    scope.matching(&file)?.environment().map(Some)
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
