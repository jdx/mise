//! Which lazy tools a config leaves unusable: those that `enable_tools`, `disable_tools`,
//! `enable_backends` or `disable_backends` rule out wherever it applies.
//!
//! The shims directory serves every project, so what counts is not the settings of the directory
//! reshim runs in but those of each place a config applies to: the directory it is in, and every
//! project below that has settings of its own. Only config files count. A variable such as
//! `MISE_ENABLE_TOOLS` narrows one command.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::{fill_aliases, is_system_config, static_shims::is_global};
use crate::args::{BackendArg, split_bracketed_opts};
use crate::backend;
use crate::config::config_file::ConfigFile;
use crate::config::config_file::config_root::project_by_name;
use crate::config::settings::SettingsPartial;
use crate::config::{
    AliasMap, Settings, SettingsExt, TOML_CONFIG_FILENAMES, is_global_config,
    load_config_paths_from,
};
use crate::file;

/// Whether a tool can be used somewhere its config applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Usable {
    Yes,
    /// Only if a config that this process does not trust or cannot read applies.
    Maybe,
    No,
}

/// What the `[settings]` of one config, or of the configs of one place together, say about which
/// tools to use.
#[derive(Debug, Clone, Default)]
struct ToolFilters {
    enable_tools: Option<BTreeSet<String>>,
    disable_tools: Option<BTreeSet<String>>,
    enable_backends: Option<Vec<String>>,
    disable_backends: Option<Vec<String>>,
}

impl ToolFilters {
    fn new(settings: &SettingsPartial) -> Self {
        Self {
            enable_tools: settings.enable_tools.clone(),
            disable_tools: settings.disable_tools.clone(),
            enable_backends: settings.enable_backends.clone(),
            disable_backends: settings.disable_backends.clone(),
        }
    }

    /// Those in the text of a config that is not loaded, or `None` when it does not tell.
    fn written(path: &Path) -> Option<Self> {
        let text = file::read_config_to_string(path).ok()?;
        let config: toml::Table = toml::from_str(&text).ok()?;
        let mut settings = match config.get("settings") {
            Some(settings) => settings.as_table()?.clone(),
            None => return Some(Self::default()),
        };
        settings.retain(|key, _| {
            matches!(
                key,
                "enable_tools" | "disable_tools" | "enable_backends" | "disable_backends"
            )
        });
        let settings: SettingsPartial = settings.try_into().ok()?;
        Some(Self::new(&settings))
    }

    fn is_empty(&self) -> bool {
        self.enable_tools.is_none()
            && self.disable_tools.is_none()
            && self.enable_backends.is_none()
            && self.disable_backends.is_none()
    }

    /// Take what is not set here from `lower`, of a config with less precedence.
    fn fill(&mut self, lower: &Self) {
        fn fill<T: Clone>(own: &mut Option<T>, lower: &Option<T>) {
            if own.is_none() {
                own.clone_from(lower);
            }
        }
        fill(&mut self.enable_tools, &lower.enable_tools);
        fill(&mut self.disable_tools, &lower.disable_tools);
        fill(&mut self.enable_backends, &lower.enable_backends);
        fill(&mut self.disable_backends, &lower.disable_backends);
    }

    /// Whether they leave `tool` in, where `aliases` apply.
    fn allow(&self, tool: &BackendArg, aliases: &AliasMap) -> bool {
        // As in `tool_enabled_for_backend`, a name can be an alias of the tool's backend.
        let names = |names: &BTreeSet<String>| {
            names.iter().any(|name| {
                let name = BackendArg::from(name).short;
                name == tool.short
                    || aliases
                        .get(&name)
                        .and_then(|alias| alias.backend.as_deref())
                        .is_some_and(|backend| {
                            BackendArg::from(backend).full_without_opts()
                                == tool.full_without_opts()
                        })
            })
        };
        let tool_allowed = match &self.enable_tools {
            Some(enabled) => names(enabled),
            None => !self.disable_tools.as_ref().is_some_and(names),
        };
        let disabled = self.disable_backends.as_deref().unwrap_or_default();
        let enabled = self.enable_backends.as_deref().unwrap_or_default();
        tool_allowed
            && (disabled.is_empty() && enabled.is_empty()
                || tool.has_backend_allowed_by(|name| {
                    backend::is_backend_name_allowed_by(name, disabled, enabled)
                }))
    }
}

/// A config as far as it matters here.
struct Layer {
    path: PathBuf,
    /// The directory of the project it is in, without links in it.
    dir: PathBuf,
    /// `None` when its text does not tell.
    filters: Option<ToolFilters>,
    aliases: AliasMap,
    /// Whether this process trusts and can read it.
    loaded: bool,
}

/// The configs of every project this process knows, to tell which tools each can use.
pub(super) struct LazyFilters {
    /// Loaded configs first, and of these the ones of the current directory by precedence.
    layers: Vec<Layer>,
    /// The position of each in `layers`, by its path without links in it.
    by_path: HashMap<PathBuf, usize>,
    /// The layers that a project directory has, by precedence.
    found: RefCell<HashMap<PathBuf, Arc<Vec<usize>>>>,
}

impl LazyFilters {
    /// `loaded` has the configs of the current directory first, in order of precedence, and
    /// `unread` the ones this process does not trust or cannot read.
    pub(super) fn new<'a>(
        loaded: impl Iterator<Item = (&'a PathBuf, &'a Arc<dyn ConfigFile>)>,
        unread: impl Iterator<Item = &'a PathBuf>,
    ) -> Self {
        // Safe mode takes no such setting from a project.
        let counts = |path: &Path| !Settings::safe_mode() || is_global_config(path);
        let layer = |path: &PathBuf, filters, aliases, loaded| Layer {
            path: path.clone(),
            dir: file::canonicalize_or_self(&project_by_name(path)),
            filters,
            aliases,
            loaded,
        };
        let mut filters = Self {
            layers: vec![],
            by_path: HashMap::new(),
            found: RefCell::default(),
        };
        for (path, cf) in loaded.filter(|(path, _)| counts(path)) {
            let own = cf.settings().map(ToolFilters::new).unwrap_or_default();
            filters.add(layer(path, Some(own), cf.aliases_without_versions(), true));
        }
        // Paranoid mode does not look into a config that is not trusted, and `existing_lazy_shims`
        // takes no shim away while there is one.
        if !Settings::get().paranoid.config() {
            for path in unread.filter(|path| counts(path)) {
                let own = ToolFilters::written(path);
                filters.add(layer(path, own, AliasMap::new(), false));
            }
        }
        filters
    }

    fn add(&mut self, layer: Layer) {
        let index = self.layers.len();
        self.by_path
            .entry(file::canonicalize_or_self(&layer.path))
            .or_insert(index);
        self.layers.push(layer);
    }

    /// Whether `tool`, which the config at `path` declares, can be used somewhere.
    pub(super) fn usable(&self, tool: &BackendArg, path: &Path) -> Usable {
        let narrows = |layer: &Layer| layer.filters.as_ref().is_none_or(|f| !f.is_empty());
        if !self.layers.iter().any(narrows) {
            return Usable::Yes;
        }
        let Some(own) = self.by_path.get(&file::canonicalize_or_self(path)).copied() else {
            return Usable::Yes;
        };
        // What no project changes applies as it does where the config itself is.
        let places: Vec<Vec<usize>> = std::iter::once(own)
            .chain(
                (0..self.layers.len())
                    .filter(|i| *i != own && narrows(&self.layers[*i]))
                    .filter(|i| self.applies_at(own, *i)),
            )
            .map(|place| self.layers_at(place, own))
            .collect();
        let allowed = |unread: bool| {
            places
                .iter()
                .any(|place| self.allowed_at(place, tool, unread))
        };
        if allowed(false) {
            Usable::Yes
        } else if allowed(true) {
            Usable::Maybe
        } else {
            Usable::No
        }
    }

    /// Whether the config `own` also applies where the config `place` is.
    fn applies_at(&self, own: usize, place: usize) -> bool {
        let (own, place) = (&self.layers[own], &self.layers[place]);
        is_global(&own.path) || !is_global(&place.path) && place.dir.starts_with(&own.dir)
    }

    /// The configs that apply where the config `place` is, by precedence, with `own` among them.
    fn layers_at(&self, place: usize, own: usize) -> Vec<usize> {
        let path = &self.layers[place].path;
        let mut layers = if is_global(path) {
            // System config serves every account, whatever the config of this one says.
            let system = is_system_config(path) && place == own;
            (0..self.layers.len())
                .filter(|i| {
                    let path = &self.layers[*i].path;
                    is_global_config(path) && (!system || is_system_config(path))
                })
                .collect()
        } else {
            self.project_layers(&project_by_name(path)).to_vec()
        };
        // A config of an environment that is not selected is not found.
        for missing in [own, place] {
            if !layers.contains(&missing) {
                let dir = &self.layers[missing].dir;
                let global = is_global(&self.layers[missing].path);
                let at = layers.iter().position(|i| {
                    let layer = &self.layers[*i];
                    is_global(&layer.path) || !global && dir.starts_with(&layer.dir)
                });
                layers.insert(at.unwrap_or(layers.len()), missing);
            }
        }
        layers
    }

    fn project_layers(&self, dir: &Path) -> Arc<Vec<usize>> {
        if let Some(found) = self.found.borrow().get(dir) {
            return Arc::clone(found);
        }
        let layers = load_config_paths_from(dir, &TOML_CONFIG_FILENAMES, false)
            .iter()
            .filter_map(|path| self.by_path.get(&file::canonicalize_or_self(path)).copied())
            .collect();
        let layers = Arc::new(layers);
        self.found
            .borrow_mut()
            .insert(dir.to_path_buf(), Arc::clone(&layers));
        layers
    }

    /// Whether the configs in `place` leave `tool` in. With `unread`, those this process does not
    /// trust count too.
    fn allowed_at(&self, place: &[usize], tool: &BackendArg, unread: bool) -> bool {
        let mut filters = ToolFilters::default();
        let mut aliases = AliasMap::new();
        for layer in place.iter().map(|i| &self.layers[*i]) {
            if !layer.loaded && !unread {
                continue;
            }
            let Some(own) = &layer.filters else {
                return true;
            };
            filters.fill(own);
            fill_aliases(&mut aliases, layer.aliases.clone());
        }
        filters.allow(tool, &aliases)
    }
}

impl BackendArg {
    /// Whether `allowed` accepts a backend this tool can be installed with. A registry tool falls
    /// back to the next one of its entry.
    fn has_backend_allowed_by(&self, allowed: impl Fn(&str) -> bool) -> bool {
        let current = self.backend_type();
        // It may be a plugin that is not known here.
        let Some(key) = current.disable_key() else {
            return self
                .registry_fallback()
                .is_none_or(|tool| tool.has_backend_allowed_by(allowed));
        };
        allowed(key)
            || self
                .registry_fallback()
                .is_some_and(|tool| tool.has_backend_allowed_by(allowed))
    }

    /// The registry entry that picks this tool's backend, unless an alias does.
    fn registry_fallback(&self) -> Option<&'static crate::registry::RegistryTool> {
        let aliased = self.tool_alias().is_some_and(|alias| {
            split_bracketed_opts(&alias)
                .map_or(alias.as_str(), |(name, _)| name)
                .contains(':')
        });
        (!aliased).then(|| self.registry_tool()).flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::config_file::mise_toml::MiseToml;

    /// The configs in `loaded` and `unread`, by their paths in a temporary directory.
    struct Projects {
        dir: tempfile::TempDir,
        loaded: Vec<(PathBuf, Arc<dyn ConfigFile>)>,
        unread: Vec<PathBuf>,
    }

    impl Projects {
        fn new(loaded: &[(&str, &str)], unread: &[(&str, &str)]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let write = |(name, text): &(&str, &str)| {
                let path = dir.path().join(name);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, text).unwrap();
                path
            };
            let loaded = loaded
                .iter()
                .map(|config| {
                    let path = write(config);
                    let cf = MiseToml::from_str(config.1, &path).unwrap();
                    (path, Arc::new(cf) as Arc<dyn ConfigFile>)
                })
                .collect();
            let unread = unread.iter().map(write).collect();
            Self {
                dir,
                loaded,
                unread,
            }
        }

        fn usable(&self, tool: &str, config: &str) -> Usable {
            let loaded = self.loaded.iter().map(|(path, cf)| (path, cf));
            LazyFilters::new(loaded, self.unread.iter())
                .usable(&BackendArg::from(tool), &self.dir.path().join(config))
        }
    }

    const OFF: &str = "[settings]\ndisable_tools = ['dummy']\n";
    const ON: &str = "[settings]\ndisable_tools = []\n";

    #[test]
    fn the_settings_where_a_config_applies_decide() {
        let none = Projects::new(&[("a/.test.mise.toml", "")], &[]);
        assert_eq!(none.usable("dummy", "a/.test.mise.toml"), Usable::Yes);
        // Its own, those above it, and a file beside it that goes before it.
        for configs in [
            [("a/.test.mise.toml", OFF), ("b/.test.mise.toml", ON)],
            [("a/.test.mise.toml", ""), (".test.mise.toml", OFF)],
            [("a/.test.mise.toml", ON), ("a/test.config.toml", OFF)],
        ] {
            let projects = Projects::new(&configs, &[]);
            assert_eq!(
                projects.usable("dummy", "a/.test.mise.toml"),
                Usable::No,
                "{configs:?}"
            );
            assert_eq!(projects.usable("tiny", "a/.test.mise.toml"), Usable::Yes);
        }
        // A project below can take it back, and one that disables it leaves it to the others.
        for configs in [
            [("a/.test.mise.toml", OFF), ("a/b/.test.mise.toml", ON)],
            [("a/.test.mise.toml", ON), ("a/b/.test.mise.toml", OFF)],
            [("a/.test.mise.toml", ON), (".test.mise.toml", OFF)],
        ] {
            let projects = Projects::new(&configs, &[]);
            assert_eq!(
                projects.usable("dummy", "a/.test.mise.toml"),
                Usable::Yes,
                "{configs:?}"
            );
        }
    }

    #[test]
    fn a_config_of_an_environment_that_is_not_selected_goes_by_its_own_settings() {
        let file = "a/mise.not-selected.toml";
        let projects = Projects::new(&[("a/.test.mise.toml", ON), (file, OFF)], &[]);
        assert_eq!(projects.usable("dummy", file), Usable::No);
        let projects = Projects::new(&[("a/.test.mise.toml", OFF), (file, ON)], &[]);
        assert_eq!(projects.usable("dummy", file), Usable::Yes);
        assert_eq!(projects.usable("dummy", "a/.test.mise.toml"), Usable::Yes);
    }

    #[test]
    fn a_config_that_is_not_loaded_only_may_allow_a_tool() {
        let loaded = [("a/.test.mise.toml", OFF)];
        for (text, usable) in [
            (ON, Usable::Maybe),
            ("[settings]\nenable_tools = ['dummy']\n", Usable::Maybe),
            ("[settings]\ndisable_tools = 7\n", Usable::Maybe),
            ("[settings\n", Usable::Maybe),
            ("[settings]\njobs = 2\n", Usable::No),
            (OFF, Usable::No),
        ] {
            let projects = Projects::new(&loaded, &[("a/b/.test.mise.toml", text)]);
            assert_eq!(
                projects.usable("dummy", "a/.test.mise.toml"),
                usable,
                "{text}"
            );
            let projects = Projects::new(&loaded, &[("b/.test.mise.toml", text)]);
            assert_eq!(projects.usable("dummy", "a/.test.mise.toml"), Usable::No);
        }
        let projects = Projects::new(
            &[("a/.test.mise.toml", "")],
            &[("a/b/.test.mise.toml", OFF)],
        );
        assert_eq!(projects.usable("dummy", "a/.test.mise.toml"), Usable::Yes);
    }

    #[test]
    fn filters_name_tools_aliases_and_backends() {
        let usable = |tool: &str, settings: &str| {
            let text = format!("[settings]\n{settings}\n[tool_alias]\nmine = 'github:jdx/mine'\n");
            let projects = Projects::new(&[(".test.mise.toml", &text)], &[]);
            projects.usable(tool, ".test.mise.toml") == Usable::Yes
        };
        assert!(!usable("node", "disable_tools = ['nodejs']"));
        assert!(!usable("node", "disable_tools = ['core:node']"));
        assert!(!usable("github:jdx/mine", "disable_tools = ['mine']"));
        assert!(usable("github:jdx/mine", "enable_tools = ['mine']"));
        assert!(!usable("github:jdx/mine", "enable_tools = []"));
        // `disable_tools` does not count once there is an allowlist.
        let both = "enable_tools = ['dummy']\ndisable_tools = ['dummy']";
        assert!(usable("dummy", both));

        assert!(!usable("github:jdx/mine", "disable_backends = ['github']"));
        assert!(!usable("github:jdx/mine", "enable_backends = ['aqua']"));
        assert!(usable("github:jdx/mine", "enable_backends = ['github']"));
        assert!(usable("github:jdx/mine", "enable_backends = []"));
        assert!(!usable("pypi:black", "disable_backends = ['pipx']"));
        // A registry tool has the next backend of its entry.
        assert!(!usable("node", "disable_backends = ['core']"));
        let tool = crate::registry::REGISTRY
            .values()
            .find(|tool| {
                let names = ["aqua", "github"];
                names
                    .iter()
                    .all(|name| tool.has_backend_allowed_by(|backend| backend == *name))
            })
            .unwrap();
        assert!(usable(tool.short, "disable_backends = ['aqua']"));
        assert!(usable(tool.short, "disable_backends = ['github']"));
        assert!(!usable(tool.short, "enable_backends = ['not-one']"));
    }
}
