//! Native package groups are independent of tools and their shared Conda artifacts.

mod trust;
pub(super) use trust::trusted_inherited_local;

use super::Lockfile;
use crate::config::{Config, config_file::config_root::project_by_name};
use crate::packages::NativeLocks;
use jdx_err::{Result, bail, err};
use std::path::{Path, PathBuf};

impl Lockfile {
    /// An inherited local lock can still describe older declarations on
    /// other hosts. Never authorize those groups based on this host's tasks.
    pub(super) fn retain_host_packages(&mut self) {
        let platform = crate::platform::Platform::current().to_key();
        self.native_packages.retain(|key, _| *key == platform);
    }

    /// A full local relock can discard stale task names. Verify the remaining
    /// groups before using any of their pins. Never expose the removed pins
    /// to a solver, activation, or installation.
    pub(crate) fn inherited_local_relock(
        config: &Config,
        path: &Path,
        active: &std::collections::BTreeSet<&str>,
    ) -> Result<Option<(Self, NativeLocks)>> {
        if path.is_symlink() || !path.is_file() || super::lockfile_is_trusted(config, path) {
            return Ok(None);
        }
        let mut file = Self::read(path)?;
        file.retain_host_packages();
        let mut locks = file.native_packages;
        let platform = crate::platform::Platform::current().to_key();
        let Some(groups) = locks.get_mut(&platform) else {
            return Ok(None);
        };
        let retired = groups
            .extract_if(.., |id, _| {
                id.starts_with("task:") && !active.contains(id.as_str())
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        if retired.is_empty() || !trusted_inherited_local(config, config, path, &locks) {
            return Ok(None);
        }
        let view = Self {
            native_packages: locks,
            ..Default::default()
        };
        Ok(Some((view, NativeLocks::from([(platform, retired)]))))
    }

    /// Solved groups keyed by platform and then by project or task scope.
    pub fn native_packages(&self) -> &NativeLocks {
        &self.native_packages
    }

    /// Update only the platforms and scopes being resolved.
    pub fn native_packages_mut(&mut self) -> &mut NativeLocks {
        &mut self.native_packages
    }
}

pub(super) fn validate(locks: &NativeLocks) -> Result<()> {
    for (platform, scopes) in locks {
        if platform.trim().is_empty() {
            bail!("missing platform in [native-packages]");
        }
        for scope in scopes.keys() {
            // A shared lockfile prefixes the scope with a project directory.
            // A task name may itself contain slashes.
            let task = scope
                .strip_prefix("task:")
                .or_else(|| scope.split_once("/task:").map(|(_, name)| name));
            if scope != "project"
                && !scope.ends_with("/project")
                && task.is_none_or(|name| name.trim().is_empty())
            {
                bail!("expected project or task:<name> scope in [native-packages]");
            }
        }
    }
    Ok(())
}

/// A config may keep its lock below the project (e.g. app/.config/mise.toml).
/// Match the actual config, not a directory name that might itself be a project.
fn legacy_configs<'a>(source: &'a Path, base: &'a Path) -> impl Iterator<Item = PathBuf> + 'a {
    source
        .parent()
        .into_iter()
        .flat_map(Path::ancestors)
        .take_while(move |dir| dir.starts_with(base))
        .flat_map(crate::config::config_paths_in_dir)
        .filter(move |file| {
            file.extension().is_some_and(|ext| ext == "toml")
                && super::lockfile_path_for_config(file, None).0.parent() == source.parent()
        })
}

/// A child declaring packages under a shared config can also have a local
/// lock beside it, named by a local overlay higher in the project tree.
pub(super) fn inherited_local_paths(config: &Config, file: &Path, base: &Path) -> Vec<PathBuf> {
    if super::is_local_config(file) || !file.extension().is_some_and(|ext| ext == "toml") {
        return Vec::new();
    }
    let project = project_by_name(file);
    let lock = super::lockfile_path_for_config(file, None).0;
    config
        .config_files
        .iter()
        .filter_map(|(overlay, decl)| {
            let has_packages = !decl.packages().is_empty()
                || decl.tasks().iter().any(|t| !t.packages.is_empty())
                || decl
                    .task_templates()
                    .values()
                    .any(|t| !t.packages.is_empty())
                || decl.monorepo().is_some_and(|workspace| {
                    workspace
                        .task_defaults
                        .values()
                        .any(|d| !d.template.packages.is_empty())
                });
            if !has_packages {
                return None;
            }
            let parent = project_by_name(overlay);
            if !parent.starts_with(base)
                || !project.starts_with(&parent)
                || (project == parent && super::extract_env_from_config_path(file).is_none())
            {
                return None;
            }
            if super::is_local_config(overlay) {
                Some(lock.with_file_name(crate::packages::inherited_local_name(file, overlay)))
            } else {
                let env = super::extract_env_from_config_path(overlay)?;
                super::extract_env_from_config_path(file)
                    .is_none()
                    .then(|| lock.with_file_name(format!("mise.{env}.lock")))
            }
        })
        .collect()
}

/// The shared lockfile uses the config directory relative to the monorepo
/// root. Keep a subproject's `project` distinct from the root's `project`.
pub(super) fn merge_legacy(
    root: &mut NativeLocks,
    other: NativeLocks,
    source: &Path,
    monorepo: Option<&Path>,
) -> Result<()> {
    if other.is_empty() {
        return Ok(());
    }
    let owner = monorepo.and_then(|base| {
        legacy_configs(source, base)
            .find(|file| super::lockfile_path_for_config(file, None).0 == source)
            .or_else(|| {
                // The lock's local or environment name came from an ancestor.
                if !super::is_local_config(source)
                    && super::extract_env_from_config_path(&source.with_extension("toml")).is_none()
                {
                    return None;
                }
                legacy_configs(source, base).find(|file| {
                    !super::is_local_config(file)
                        && super::extract_env_from_config_path(file).is_none_or(|env| {
                            source.file_name().is_some_and(|name| {
                                name == format!("mise.{env}.local.lock").as_str()
                            })
                        })
                })
            })
            .map(|file| project_by_name(&file))
    });
    let dir = monorepo
        .and_then(|base| {
            owner
                .as_deref()
                .or_else(|| source.parent())?
                .strip_prefix(base)
                .ok()
        })
        .filter(|dir| dir.to_str().is_some())
        .ok_or_else(|| err!("cannot determine native package scope for legacy lockfile"))?;
    let dir = crate::packages::scope_dir(dir)?;
    for (platform, scopes) in other {
        let kept = root.entry(platform).or_default();
        for (scope, group) in scopes {
            let key = if dir.is_empty() {
                scope
            } else {
                format!("{dir}/{scope}")
            };
            if kept.get(&key).is_some_and(|existing| existing != &group) {
                bail!("conflicting native package groups during monorepo lockfile migration");
            }
            kept.insert(key, group);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packages::NativeLock;
    use std::{collections::BTreeSet, fs};

    fn group() -> NativeLock {
        group_for_channel("test")
    }

    fn group_for_channel(channel: &str) -> NativeLock {
        serde_json::from_value(serde_json::json!({
            "roots": {"zlib": "*"},
            "group": {
                "provider": "conda",
                "channel": channel,
                "lock": {"platform":"linux-64", "virtual_packages":[], "packages":[]}
            }
        }))
        .unwrap()
    }

    #[test]
    fn native_groups_survive_tool_writes_and_pruning() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mise.lock");
        fs::write(
            &path,
            "lockfile_version = 5\n[[tools.node]]\nversion = '22'\n",
        )
        .unwrap();
        let mut lockfile = Lockfile::read(&path).unwrap();
        let groups = lockfile
            .native_packages_mut()
            .entry("linux-x64".into())
            .or_default();
        let mut task = group();
        task.roots.insert("conda:openssl".into(), ">=3".into());
        groups.insert("task:test.db".into(), task);
        groups.insert("project".into(), group());
        groups.insert("libs/db/project".into(), group());
        lockfile.write(&path).unwrap();

        let mut loaded = Lockfile::read(&path).unwrap();
        assert_eq!(loaded.native_packages(), lockfile.native_packages());
        assert!(loaded.tools_for("node").is_some());
        assert!(!loaded.needs_upgrade());
        loaded.retain_tools_by_short_or_backend(&BTreeSet::new(), &BTreeSet::new());
        loaded.write(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("lockfile_version = 7"));
        assert_eq!(text.matches(r#"provider = "conda""#).count(), 3);
        assert!(text.contains("native-packages.linux-x64.\"task:test.db\""));
        let mut only_native = Lockfile::read(&path).unwrap();
        assert!(only_native.tools().is_empty());
        assert_eq!(only_native.native_packages(), lockfile.native_packages());
        assert!(only_native.prepare_write(&path).unwrap().is_none());
        only_native.drop_what_needs_trust(&path);
        assert!(only_native.native_packages().is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn adding_native_groups_to_an_old_revision_requires_an_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mise.lock");
        fs::write(&path, "lockfile_version = 4\n").unwrap();
        let mut lockfile = Lockfile::read(&path).unwrap();
        lockfile
            .native_packages_mut()
            .entry("linux-x64".into())
            .or_default()
            .insert("project".into(), group());
        assert!(
            lockfile
                .write(&path)
                .unwrap_err()
                .to_string()
                .contains("mise lock --upgrade")
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "lockfile_version = 4\n");
        lockfile.upgrade();
        lockfile.write(&path).unwrap();
        lockfile.native_packages_mut().clear();
        lockfile.write(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("lockfile_version = 5"));
        assert!(!text.contains("native-packages"));
    }

    #[test]
    fn legacy_groups_keep_their_project_scope() {
        let mut root =
            NativeLocks::from([("linux-x64".into(), [("project".into(), group())].into())]);
        let other = root.clone();
        let source = Path::new("repo/lib/mise.lock");
        let base = Some(Path::new("repo"));
        merge_legacy(&mut root, other.clone(), source, base).unwrap();
        assert_eq!(root["linux-x64"].len(), 2);
        root.get_mut("linux-x64")
            .unwrap()
            .insert("lib/project".into(), group_for_channel("different"));
        assert!(merge_legacy(&mut root, other, source, base).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn literal_backslash_is_not_a_scope_separator() {
        let mut root = NativeLocks::new();
        for dir in [r"a\b", "a/b"] {
            let mut other = NativeLocks::new();
            other
                .entry("linux-x64".into())
                .or_default()
                .insert("project".into(), group());
            let base = Path::new("/workspace");
            merge_legacy(
                &mut root,
                other,
                &base.join(dir).join("mise.lock"),
                Some(base),
            )
            .unwrap();
        }
        assert!(root["linux-x64"].contains_key(r"a\b/project"));
        assert!(root["linux-x64"].contains_key("a/b/project"));
    }

    #[test]
    fn native_group_credentials_are_not_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mise.lock");
        let mut lockfile = Lockfile::default();
        let pin = group_for_channel("https://example.invalid/?token=synthetic");
        lockfile
            .native_packages_mut()
            .entry("linux-x64".into())
            .or_default()
            .insert("project".into(), pin);
        let err = lockfile.write(&path).unwrap_err().to_string();
        assert!(err.contains("credential"));
        assert!(!err.contains("synthetic"));
        assert!(!path.exists());
    }

    #[test]
    fn invalid_native_groups_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mise.lock");
        let mut lockfile = Lockfile::default();
        let scopes = lockfile
            .native_packages_mut()
            .entry("linux-x64".into())
            .or_default();
        scopes.insert("task:".into(), group());
        assert!(lockfile.write(&path).is_err());
        assert!(!path.exists());

        fs::write(
            &path,
            "lockfile_version = 7\n[native-packages.linux-x64.project]\nroots = {}\ngroup = 1\n",
        )
        .unwrap();
        assert!(Lockfile::read(&path).is_err());
    }
}
