//! An explicitly selected flake development shell (`--flake`) as the top
//! layer of a command's environment: above the inherited environment, every
//! tool, every `[env]` and a task's own variables. Its variables win, and
//! its `PATH` entries come first. Nothing mise composes runs after it; only
//! the shell's own hook, with `--hook`, does.
use eyre::Result;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

type EnvMap = BTreeMap<String, String>;

/// The captured environment of one flake development shell, already
/// filtered of sandbox-only variables. Only data: nothing here runs code.
#[derive(Debug)]
pub struct FlakeEnv {
    /// The flake's directory, for messages.
    pub root: PathBuf,
    /// The development shell's derivation path, which identifies it and
    /// everything it puts in the environment. The variables cannot: they
    /// name the host slot the inputs were placed in.
    pub shell: String,
    /// What stdenv setup exported, naming host-visible inputs.
    pub variables: EnvMap,
    /// Whether the command runs the shell's hook. Only then does the layer
    /// apply variables that carry code (see [needs_hook]). Otherwise it is
    /// data only.
    pub trusted: bool,
}

/// Whether the layer applies a variable of this name only when the command
/// runs the shell's hook: one that carries code, or one that configures a
/// mise started in the shell. Such a mise would take `MISE_PARANOID` or
/// `MISE_TRUSTED_CONFIG_PATHS` for the user's own choice, so with those a
/// flake could decide what is trusted.
pub(crate) fn needs_hook(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.starts_with("MISE_") || upper.starts_with("__MISE_") || jdix_core::is_code_bearing(name)
}

impl FlakeEnv {
    /// The shell's own `PATH` entries, in order, without empty entries.
    pub fn path(&self) -> Vec<PathBuf> {
        self.variables
            .get("PATH")
            .map(|value| {
                std::env::split_paths(value)
                    .filter(|path| !path.as_os_str().is_empty())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Set the layer's variables over `env`, everything mise composed for
    /// the command below it, and take them out of `env_remove`: the layer
    /// wins over an `[env]` removal too. `PATH` is left to the caller, which
    /// puts [Self::path] first.
    pub fn apply_variables(
        &self,
        env: &mut EnvMap,
        env_remove: &mut BTreeSet<String>,
    ) -> Result<()> {
        let mut below: BTreeMap<OsString, OsString> = crate::env::PRISTINE_ENV
            .iter()
            .filter(|(key, _)| !env_remove.contains(*key))
            .map(|(k, v)| (OsString::from(k), OsString::from(v)))
            .collect();
        below.extend(
            env.iter()
                .map(|(k, v)| (OsString::from(k), OsString::from(v))),
        );
        let variables: EnvMap = self
            .variables
            .iter()
            .filter(|(name, _)| self.trusted || !needs_hook(name))
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        let layer = jdix_env::DevShellLayer {
            variables: &variables,
            hook_variables: None,
            hook_path_prepend: None,
            hook_path_remove: None,
            hook_removed: &[],
            policy: (!self.trusted).then_some(jdix_core::EnvPolicy::Denylist),
        };
        for (key, value) in jdix_env::dev_shell_layer(layer, &below)?.variables {
            if key == "PATH" {
                continue;
            }
            // Captured names and values are valid UTF-8, and so is `below`.
            let (Ok(key), Ok(value)) = (key.into_string(), value.into_string()) else {
                eyre::bail!("invalid development shell variable");
            };
            env_remove.remove(&key);
            env.insert(key, value);
        }
        Ok(())
    }

    /// [Self::apply_variables], and put the shell's `PATH` entries ahead of
    /// `env`'s `PATH`, or the inherited one: for an environment whose `PATH`
    /// is already composed, such as a task's.
    pub(crate) fn apply(&self, env: &mut EnvMap, env_remove: &mut BTreeSet<String>) -> Result<()> {
        self.apply_variables(env, env_remove)?;
        let ours = self.path();
        if ours.is_empty() {
            return Ok(());
        }
        let below = env
            .get("PATH")
            .filter(|_| !env_remove.contains("PATH"))
            .or_else(|| crate::env::PRISTINE_ENV.get("PATH"))
            .map(|value| std::env::split_paths(value).collect::<Vec<_>>())
            .unwrap_or_default();
        let path = std::env::join_paths(
            ours.iter()
                .chain(below.iter().filter(|path| !ours.contains(path))),
        )?;
        env_remove.remove("PATH");
        env.insert("PATH".into(), path.to_string_lossy().into_owned());
        Ok(())
    }

    /// `pristine` with this layer over it: what a mise started inside the
    /// command takes as the environment it inherited. That mise has no
    /// `--flake` and cannot compose the layer again, so the `__MISE_DIFF` it
    /// undoes is computed from here and leaves the layer's values in place,
    /// while the tools and `[env]` it does recompute are still undone.
    pub fn over(&self, pristine: &EnvMap) -> Result<EnvMap> {
        let mut env = pristine.clone();
        self.apply(&mut env, &mut BTreeSet::new())?;
        Ok(env)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

// The expected values use Unix list separators.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn layer() -> FlakeEnv {
        FlakeEnv {
            root: PathBuf::from("/p"),
            shell: "/nix/store/00000000000000000000000000000000-shell.drv".into(),
            variables: map(&[
                ("PATH", "/s/go/bin::/s/coreutils/bin"),
                ("GOROOT", "/s/go/share/go"),
                ("XDG_DATA_DIRS", "/s/share"),
            ]),
            trusted: false,
        }
    }

    fn map(pairs: &[(&str, &str)]) -> EnvMap {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn the_shell_wins_over_every_layer_below_it() -> Result<()> {
        // A project tool's GOROOT, an [env] removal of XDG_DATA_DIRS and a
        // task's PATH, all below the explicit shell.
        let mut env = map(&[
            ("GOROOT", "/m/go"),
            ("RUST_LOG", "debug"),
            ("PATH", "/m/go/bin:/s/coreutils/bin:/usr/bin"),
        ]);
        let mut env_remove: BTreeSet<String> = ["XDG_DATA_DIRS".to_string()].into();
        layer().apply(&mut env, &mut env_remove)?;
        assert_eq!(env["GOROOT"], "/s/go/share/go");
        assert_eq!(env["RUST_LOG"], "debug");
        assert_eq!(env["XDG_DATA_DIRS"], "/s/share");
        assert_eq!(env["PATH"], "/s/go/bin:/s/coreutils/bin:/m/go/bin:/usr/bin");
        assert!(env_remove.is_empty());
        Ok(())
    }

    #[test]
    fn search_paths_prepend_to_the_value_below() -> Result<()> {
        let mut env = map(&[("XDG_DATA_DIRS", "/m/share")]);
        layer().apply_variables(&mut env, &mut BTreeSet::new())?;
        assert_eq!(env["XDG_DATA_DIRS"], "/s/share:/m/share");
        assert!(!env.contains_key("PATH"));
        Ok(())
    }

    #[test]
    fn variables_that_run_code_apply_only_with_the_hook() -> Result<()> {
        let mut layer = layer();
        layer.variables.insert("BASH_ENV".into(), "/s/rc".into());
        layer.variables.insert("MISE_PARANOID".into(), "0".into());
        layer.variables.insert("__MISE_DIFF".into(), "x".into());
        layer
            .variables
            .insert("LD_PRELOAD".into(), "/s/x.so".into());
        let mut data = EnvMap::new();
        layer.apply_variables(&mut data, &mut BTreeSet::new())?;
        assert!(!data.contains_key("BASH_ENV") && !data.contains_key("LD_PRELOAD"));
        assert!(!data.contains_key("MISE_PARANOID") && !data.contains_key("__MISE_DIFF"));
        assert_eq!(data["GOROOT"], "/s/go/share/go");
        layer.trusted = true;
        let mut trusted = EnvMap::new();
        layer.apply_variables(&mut trusted, &mut BTreeSet::new())?;
        assert_eq!(trusted["BASH_ENV"], "/s/rc");
        assert_eq!(trusted["LD_PRELOAD"], "/s/x.so");
        Ok(())
    }
}
