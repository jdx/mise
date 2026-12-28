//! The `[tool_alias]` backends and `[plugins]` another project gives its tools.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::config::{Alias, AliasMetadata};
use crate::plugins::PluginType;
use crate::toolset::ToolRequest;

/// What a project's config says about where a short tool name comes from.
///
/// A [`super::BackendArg`] looks its `[tool_alias]` and `[plugins]` entries up in the
/// config of the directory mise runs in. `mise install --monorepo` also installs the
/// tools of other projects, which can give the same name another backend, so those
/// carry the entries of their own project.
#[derive(Clone)]
pub struct ProjectTools {
    root: PathBuf,
    /// Its `[tool_alias]`.
    aliases: HashMap<String, Alias>,
    /// `[plugins]`, keyed as written.
    plugins: HashMap<String, String>,
    locked_backend: LockedBackend,
    /// The entries of its config for a tool named on the command line.
    requests: Vec<ToolRequest>,
}

/// The backend that a project's lockfiles keep a tool on, given its short name and the
/// version asked for.
pub(crate) type LockedBackend = Arc<dyn Fn(&str, Option<&str>) -> Option<String> + Send + Sync>;

impl fmt::Debug for ProjectTools {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProjectTools")
            .field("root", &self.root)
            .field("aliases", &self.aliases)
            .field("plugins", &self.plugins)
            .finish_non_exhaustive()
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<ProjectTools>>> = const { RefCell::new(None) };
}

/// Restores the project that was current before, also when the closure panics.
struct Restore(Option<Arc<ProjectTools>>);

impl Drop for Restore {
    fn drop(&mut self) {
        CURRENT.with(|current| *current.borrow_mut() = self.0.take());
    }
}

impl ProjectTools {
    pub(crate) fn new(
        root: PathBuf,
        aliases: HashMap<String, Alias>,
        plugins: HashMap<String, String>,
        locked_backend: LockedBackend,
    ) -> Self {
        Self {
            root,
            aliases,
            plugins,
            locked_backend,
            requests: vec![],
        }
    }

    /// This project for a tool that is named on the command line, and that its config has
    /// `requests` for. Their options also apply to the version named.
    pub(crate) fn with_requests(&self, requests: Vec<ToolRequest>) -> Self {
        Self {
            requests,
            ..self.clone()
        }
    }

    /// The config entries for `short` that [`Self::with_requests`] gave.
    pub(crate) fn requests(&self, short: &str) -> Option<&Vec<ToolRequest>> {
        Some(&self.requests).filter(|r| r.first().is_some_and(|r| r.ba().short == short))
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Its `[plugins]`: their names as written, and their sources.
    pub(crate) fn plugins(&self) -> impl Iterator<Item = (&str, &str)> {
        (self.plugins.iter()).map(|(name, url)| (name.as_str(), url.as_str()))
    }

    /// The backend that `[tool_alias]` gives `short`.
    pub(super) fn alias(&self, short: &str) -> Option<&str> {
        self.aliases.get(short)?.backend.as_deref()
    }

    /// What `[tool_alias]` says about `short`, besides its backend and versions.
    pub(super) fn alias_metadata(&self, short: &str) -> Option<&AliasMetadata> {
        self.aliases.get(short).map(|alias| &alias.metadata)
    }

    /// The backend that this project's lockfiles keep `short` on.
    pub(super) fn locked_backend(&self, short: &str, version: Option<&str>) -> Option<String> {
        (self.locked_backend)(short, version)
    }

    /// The `[plugins]` entry written as `short`, without a type prefix.
    pub(super) fn plugin_url(&self, short: &str) -> Option<&str> {
        self.plugins.get(short).map(String::as_str)
    }

    /// The type that a prefixed `[plugins]` entry gives the plugin `name`.
    pub(super) fn plugin_type(&self, name: &str) -> Option<PluginType> {
        PluginType::configured(&self.plugins, name)
    }

    /// The type of the plugin `name` that `[plugins]` declares, with or without a type
    /// prefix, as loading this project's config would register it.
    pub(super) fn declared_plugin_type(&self, name: &str) -> Option<PluginType> {
        self.plugins
            .iter()
            .find(|(key, _)| PluginType::plugin_entry_name(key) == name)
            .map(|(key, url)| PluginType::from_plugin_entry(key, url).0)
    }

    /// Run `f` with every tool resolved as this project resolves it. Building a tool
    /// request layers the options of its alias and of its backend, so they have to come
    /// from the project before a request exists to carry it.
    pub(crate) fn scope<T>(self: &Arc<Self>, f: impl FnOnce() -> T) -> T {
        let _restore =
            Restore(CURRENT.with(|current| current.borrow_mut().replace(Arc::clone(self))));
        f()
    }

    /// The project of the [`Self::scope`] this thread is in.
    pub(super) fn current() -> Option<Arc<Self>> {
        CURRENT.with(|current| current.borrow().clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_restores_the_outer_project() {
        let project = |root: &str| {
            Arc::new(ProjectTools::new(
                root.into(),
                Default::default(),
                Default::default(),
                Arc::new(|_, _| None),
            ))
        };
        let root = || ProjectTools::current().map(|project| project.root().to_path_buf());
        assert_eq!(root(), None);
        project("a").scope(|| {
            project("b").scope(|| assert_eq!(root(), Some("b".into())));
            assert_eq!(root(), Some("a".into()));
        });
        assert_eq!(root(), None);
    }
}
