//! Native discovery paths belong to one child, after tool and task env caching.
use crate::config::Config;
use crate::env;
use crate::env_diff::{EnvDiff, EnvMap};
use eyre::{Result, eyre};
use jdix_core::PackageEnvironment;
use std::collections::BTreeSet;

const DISCOVERY_PATHS: [&str; 3] = jdix_env::VARIABLES;

/// A shim inherits the selected package paths. Record just those managed
/// values so a nested explicit exec can restore the pristine environment.
pub fn forward(env: &mut EnvMap, remove: &BTreeSet<String>) {
    for key in DISCOVERY_PATHS {
        if env::__MISE_DIFF.new.contains_key(key)
            && !remove.contains(key)
            && !env.contains_key(key)
            && let Ok(value) = std::env::var(key)
        {
            env.insert(key.into(), value);
        }
    }
}

/// Apply the installed project group to the environment of an explicit `mise exec`.
pub fn exec(config: &Config, env: &mut EnvMap, remove: &mut BTreeSet<String>) -> Result<()> {
    let package = super::environment(config, None)?;
    let paths = paths_for_child(package.as_ref(), env, remove)?;
    env.extend(paths);
    Ok(())
}

pub(crate) fn paths_for_child(
    package: Option<&PackageEnvironment>,
    env: &mut EnvMap,
    remove: &mut BTreeSet<String>,
) -> Result<EnvMap> {
    discovery_paths(package, env, remove, &env::PRISTINE_ENV, &env::__MISE_DIFF)
}

fn discovery_paths(
    package: Option<&PackageEnvironment>,
    env: &mut EnvMap,
    remove: &mut BTreeSet<String>,
    pristine: &EnvMap,
    parent: &EnvDiff,
) -> Result<EnvMap> {
    let paths = match package {
        Some(package) => installed_paths(package, env, remove, pristine)?,
        None => EnvMap::new(),
    };
    // Both launchers inherit the live process env. Reversing __MISE_DIFF
    // only changes the pristine map, so explicitly undo outer discovery paths
    // even if this child has no packages or contributes only some of them
    // (except when the outer task's original value was redacted and therefore
    // intentionally omitted from __MISE_DIFF).
    for key in DISCOVERY_PATHS {
        if !paths.contains_key(key)
            && parent.new.contains_key(key)
            && !env.contains_key(key)
            && !remove.contains(key)
        {
            if let Some(value) = pristine.get(key) {
                env.insert(key.into(), value.clone());
            } else {
                remove.insert(key.into());
            }
        }
    }
    Ok(paths)
}

fn installed_paths(
    package: &PackageEnvironment,
    env: &EnvMap,
    remove: &BTreeSet<String>,
    pristine: &EnvMap,
) -> Result<EnvMap> {
    // exec has a delta over pristine, tasks have their own full env.
    let inherited = DISCOVERY_PATHS
        .into_iter()
        .filter(|key| !remove.contains(*key))
        .filter_map(|key| {
            env.get(key)
                .or_else(|| pristine.get(key))
                .map(|value| (key.into(), value.into()))
        })
        .collect();
    let mut paths = EnvMap::new();
    for (key, value) in jdix_env::activation(std::slice::from_ref(package), &inherited)? {
        let key = key
            .into_string()
            .map_err(|_| eyre!("invalid package environment key"))?;
        if !remove.contains(&key) {
            let value = value
                .into_string()
                .map_err(|_| eyre!("non-UTF-8 package path in {key}"))?;
            paths.insert(key, value);
        }
    }
    Ok(paths)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn combines_package_and_caller_paths_only_for_discovery() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?.join("private prefix");
        let pc = root.join("lib/pkgconfig");
        fs::create_dir_all(&pc)?;
        fs::create_dir_all(root.join("share/cmake"))?;
        fs::create_dir_all(root.join("bin"))?;
        let pristine = EnvMap::from([
            ("PKG_CONFIG_PATH".into(), "/caller/pc".into()),
            ("CMAKE_PREFIX_PATH".into(), "/caller/cmake".into()),
        ]);
        let mut env = EnvMap::from([("CMAKE_PREFIX_PATH".into(), "/task/cmake".into())]);
        let mut remove = BTreeSet::new();
        let paths = discovery_paths(
            Some(&jdix_env::from_output_roots([&root])?),
            &mut env,
            &mut remove,
            &pristine,
            &EnvDiff::default(),
        )?;
        assert_eq!(
            paths,
            EnvMap::from([
                (
                    "PKG_CONFIG_PATH".into(),
                    format!("{}:/caller/pc", pc.display())
                ),
                // Hides the host's .pc files. The caller set no LIBDIR.
                ("PKG_CONFIG_LIBDIR".into(), pc.display().to_string()),
                (
                    "CMAKE_PREFIX_PATH".into(),
                    format!("{}:/task/cmake", root.display())
                ),
            ])
        );
        assert!(remove.is_empty());
        env.extend(paths.clone());
        assert_eq!(
            installed_paths(
                &jdix_env::from_output_roots([&root])?,
                &env,
                &remove,
                &pristine
            )?,
            paths
        );
        Ok(())
    }

    #[test]
    fn honors_unsets_and_keeps_sibling_prefixes_separate() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let base = dir.path().canonicalize()?;
        let pristine = EnvMap::from([("CMAKE_PREFIX_PATH".into(), "/caller".into())]);
        let mut remove = BTreeSet::from(["CMAKE_PREFIX_PATH".into()]);
        let mut shared = EnvMap::new();
        for name in ["one", "two"] {
            let root = base.join(name);
            let pc = root.join("share/pkgconfig");
            fs::create_dir_all(&pc)?;
            fs::create_dir_all(root.join("lib/cmake"))?;
            let paths = discovery_paths(
                Some(&jdix_env::from_output_roots([&root])?),
                &mut shared,
                &mut remove,
                &pristine,
                &EnvDiff::default(),
            )?;
            assert_eq!(
                paths,
                EnvMap::from([
                    ("PKG_CONFIG_PATH".into(), pc.display().to_string()),
                    ("PKG_CONFIG_LIBDIR".into(), pc.display().to_string()),
                ])
            );
            assert!(shared.is_empty());
            assert!(remove.contains("CMAKE_PREFIX_PATH"));
        }
        Ok(())
    }

    #[test]
    fn refuses_a_discovery_directory_outside_the_prefix() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("prefix");
        fs::create_dir_all(root.join("lib"))?;
        std::os::unix::fs::symlink(dir.path(), root.join("lib/pkgconfig"))?;
        assert!(jdix_env::from_output_roots([&root]).is_err());
        Ok(())
    }

    #[test]
    fn nested_child_drops_outer_paths_even_without_packages() -> Result<()> {
        let pristine = EnvMap::from([("PKG_CONFIG_PATH".into(), "/caller".into())]);
        let outer = EnvMap::from([
            ("PKG_CONFIG_PATH".into(), "/outer/pc:/caller".into()),
            ("CMAKE_PREFIX_PATH".into(), "/outer".into()),
        ]);
        let parent = EnvDiff::from_final_env(&pristine, &outer);
        let mut env = EnvMap::new();
        let mut remove = BTreeSet::new();
        assert!(discovery_paths(None, &mut env, &mut remove, &pristine, &parent)?.is_empty());
        assert_eq!(env, pristine);
        assert_eq!(remove, BTreeSet::from(["CMAKE_PREFIX_PATH".into()]));

        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        fs::create_dir_all(root.join("lib/cmake"))?;
        let mut remove = BTreeSet::new();
        let paths = discovery_paths(
            Some(&jdix_env::from_output_roots([&root])?),
            &mut env,
            &mut remove,
            &pristine,
            &parent,
        )?;
        assert_eq!(paths["CMAKE_PREFIX_PATH"], root.display().to_string());
        assert!(remove.is_empty());
        Ok(())
    }
}
