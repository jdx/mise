//! A flake development shell's environment as one layer of the mise
//! environment. It sits above the inherited environment and the tools of
//! less specific configs (global, parent directories), and below the tools of
//! the project that selects it, then every `[env]`. Selecting another shell
//! never moves it.
use crate::toolset::ToolSource;
use eyre::Result;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

type EnvMap = BTreeMap<String, String>;

/// The captured environment of one flake development shell, already
/// filtered of sandbox-only variables. Only data: nothing here runs code.
#[derive(Debug)]
pub struct FlakeEnv {
    /// The flake project. Tools configured inside it go above the layer.
    pub root: PathBuf,
    /// What stdenv setup exported, naming host-visible inputs.
    pub variables: EnvMap,
}

impl FlakeEnv {
    /// Whether a tool from `source` belongs below the layer: one configured
    /// outside the project, such as a global default. Tools named on the
    /// command line or in the environment are the project's.
    pub(crate) fn is_outer(&self, source: &ToolSource) -> bool {
        source
            .path()
            .is_some_and(|path| !path.starts_with(&self.root))
    }

    /// The shell's own `PATH` entries, in order, without empty entries.
    pub(crate) fn path(&self) -> Vec<PathBuf> {
        self.variables
            .get("PATH")
            .map(|value| {
                std::env::split_paths(value)
                    .filter(|path| !path.as_os_str().is_empty())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The variables the layer sets over `below`, the inherited environment
    /// with the outer tools applied. `PATH` is assembled with the other
    /// search paths and is not included.
    pub(crate) fn overrides(&self, below: &EnvMap) -> Result<EnvMap> {
        let inherited: BTreeMap<OsString, OsString> = below
            .iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v)))
            .collect();
        let layer = mise_pkg_env::DevShellLayer {
            variables: &self.variables,
            hook_variables: None,
            hook_path_prepend: None,
        };
        let mut overrides = EnvMap::new();
        for (key, value) in mise_pkg_env::dev_shell_layer(layer, &inherited)? {
            if key == "PATH" {
                continue;
            }
            // Captured names and values are valid UTF-8, and so is `below`.
            let (Ok(key), Ok(value)) = (key.into_string(), value.into_string()) else {
                eyre::bail!("invalid development shell variable");
            };
            overrides.insert(key, value);
        }
        Ok(overrides)
    }

    /// Order tool bin directories around the layer: the project's tools,
    /// then the shell's entries, then the outer tools.
    pub(crate) fn layer_paths(&self, tools: Vec<(PathBuf, bool)>) -> Vec<PathBuf> {
        let (outer, project): (Vec<_>, Vec<_>) = tools.into_iter().partition(|(_, outer)| *outer);
        project
            .into_iter()
            .map(|(path, _)| path)
            .chain(self.path())
            .chain(outer.into_iter().map(|(path, _)| path))
            .collect()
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
            variables: [
                ("PATH", "/s/go/bin::/s/coreutils/bin"),
                ("GOROOT", "/s/go/share/go"),
                ("XDG_DATA_DIRS", "/s/share"),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        }
    }

    #[test]
    fn project_tools_are_above_and_outer_tools_below() {
        let layer = layer();
        assert!(layer.is_outer(&ToolSource::MiseToml(
            "/home/u/.config/mise/config.toml".into()
        )));
        assert!(layer.is_outer(&ToolSource::MiseToml("/mise.toml".into())));
        assert!(!layer.is_outer(&ToolSource::MiseToml("/p/mise.toml".into())));
        assert!(!layer.is_outer(&ToolSource::MiseToml("/p/sub/mise.toml".into())));
        assert!(!layer.is_outer(&ToolSource::Argument));
        assert!(!layer.is_outer(&ToolSource::Environment(
            "MISE_GO_VERSION".into(),
            "1".into()
        )));

        let tools = vec![
            (PathBuf::from("/g/node/bin"), true),
            (PathBuf::from("/m/go/bin"), false),
        ];
        assert_eq!(
            layer.layer_paths(tools),
            ["/m/go/bin", "/s/go/bin", "/s/coreutils/bin", "/g/node/bin"]
                .map(PathBuf::from)
                .to_vec()
        );
    }

    #[test]
    fn the_shell_replaces_outer_values_and_prepends_search_paths() -> Result<()> {
        let below = [
            ("GOROOT", "/g/go"),
            ("XDG_DATA_DIRS", "/usr/share"),
            ("PATH", "/usr/bin"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let overrides = layer().overrides(&below)?;
        assert_eq!(overrides["GOROOT"], "/s/go/share/go");
        assert_eq!(overrides["XDG_DATA_DIRS"], "/s/share:/usr/share");
        assert!(!overrides.contains_key("PATH"));
        Ok(())
    }
}
