use std::path::Path;

use futures_util::{StreamExt, future, stream};
use itertools::Itertools;

use crate::args::{BackendArg, split_bracketed_opts};
use crate::backend::backend_type::BackendType;
use crate::backend::is_disabled_backend_type;
use crate::backend::{cargo, conda, dotnet, gem, npm_registry};
use crate::cache::CacheManagerBuilder;
use crate::config::{Config, Settings, SettingsExt};
use crate::plugins::PluginType;
use crate::plugins::vfox_plugin::VfoxPlugin;
use crate::registry::{REGISTRY, RegistryTool, tool_enabled};
use crate::toolset::{install_state, tool_enabled_for_backend_in};
use crate::{dirs, timeout};
use mise_util::redactions::redact_output_in_arg;

const BACKEND_CATALOG_CONCURRENCY: usize = 8;
/// Built-in backends whose package registry has a search API.
const PACKAGE_REGISTRY_BACKENDS: &[BackendType] = &[
    BackendType::Cargo,
    BackendType::Conda,
    BackendType::Dotnet,
    BackendType::Gem,
    BackendType::Npm,
];
const SEARCH_LIMIT: usize = 20;
/// Per-registry limit when one search fans out to every registry, so a single
/// registry cannot fill the table.
const ALL_SEARCH_LIMIT: usize = 10;

#[derive(Debug, Clone)]
pub enum ToolCatalogSource {
    Registry(&'static RegistryTool),
    Backend,
}

#[derive(Debug, Clone)]
pub struct ToolCatalogEntry {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    /// The project page a `[tool_alias]` gives the tool.
    pub url: Option<String>,
    pub source: ToolCatalogSource,
}

impl ToolCatalogEntry {
    pub fn canonical_id(&self) -> &str {
        match &self.source {
            ToolCatalogSource::Registry(tool) => tool.short,
            ToolCatalogSource::Backend => &self.id,
        }
    }

    pub fn selector_description(&self) -> &str {
        match &self.source {
            ToolCatalogSource::Registry(tool) => self
                .description
                .as_deref()
                .or_else(|| tool.backends().first().copied())
                .unwrap_or_default(),
            ToolCatalogSource::Backend => self.description.as_deref().unwrap_or_default(),
        }
    }

    pub fn selectable(&self) -> bool {
        match &self.source {
            ToolCatalogSource::Registry(tool) => !tool.backends().is_empty(),
            ToolCatalogSource::Backend => true,
        }
    }
}

pub async fn search(query: &str) -> Vec<ToolCatalogEntry> {
    let settings = Settings::get();
    let enable_tools = settings.enable_tools();
    let disable_tools = settings.disable_tools();
    let mut entries = REGISTRY
        .iter()
        .filter(|(short, _)| {
            tool_enabled(enable_tools.as_ref(), &disable_tools, &short.to_string())
        })
        .map(|(short, tool)| ToolCatalogEntry {
            id: short.to_string(),
            name: short.to_string(),
            description: tool.description.map(str::to_string),
            url: None,
            source: ToolCatalogSource::Registry(tool),
        })
        .collect_vec();

    let Some(plugins) = install_state::try_list_plugins() else {
        return entries;
    };
    let backend_catalogs = plugins
        .iter()
        .filter(|(plugin_name, plugin_type)| {
            **plugin_type == PluginType::VfoxBackend
                && crate::backend::is_backend_name_allowed(plugin_name)
        })
        .filter_map(|(plugin_name, _)| {
            if !backend_query_targets_plugin(plugin_name, query) {
                return None;
            }
            let plugin_path = dirs::PLUGINS.join(plugin_name);
            let has_list = plugin_path.join("hooks/backend_list_tools.lua").exists();
            let search_query = backend_search_query(plugin_name, query);
            let has_search = search_query.is_some()
                && plugin_path.join("hooks/backend_search_tools.lua").exists();
            (has_list || has_search).then_some(async move {
                let list_tools = async {
                    if has_list {
                        cached_backend_list_tools(plugin_name, &plugin_path).await
                    } else {
                        vec![]
                    }
                };
                let search_tools = async {
                    if has_search {
                        cached_backend_search_tools(
                            plugin_name,
                            &plugin_path,
                            search_query.unwrap(),
                        )
                        .await
                    } else {
                        vec![]
                    }
                };
                let (mut tools, search_tools) = future::join(list_tools, search_tools).await;
                tools.extend(search_tools);
                (plugin_name, tools)
            })
        });
    let backend_catalogs = stream::iter(backend_catalogs)
        .buffered(BACKEND_CATALOG_CONCURRENCY)
        .collect::<Vec<_>>()
        .await;
    for (plugin_name, tools) in backend_catalogs {
        entries.extend(backend_entries(plugin_name, tools));
    }

    entries
        .into_iter()
        .unique_by(|entry| entry.id.clone())
        .collect()
}

/// Puts the tools `[tool_alias]` gives a backend, e.g. `nvtop = "conda:nvtop"`,
/// ahead of `catalog`, in place of the registry tools whose names they take over.
/// An alias that cannot be used is left out, but still hides the registry tool:
/// that name installs what the alias says.
pub async fn with_aliases(mut catalog: Vec<ToolCatalogEntry>) -> Vec<ToolCatalogEntry> {
    let config = match Config::get().await {
        Ok(config) => config,
        Err(err) => {
            warn!("not searching [tool_alias]: {err:#}");
            return catalog;
        }
    };
    catalog.retain(|tool| config.aliased_backend(&tool.id).is_none());
    // An alias without a backend can still say more about a registry tool.
    for tool in &mut catalog {
        if config.alias_metadata(&tool.id).is_some() {
            let (description, url) = alias_details(&BackendArg::from(tool.id.as_str()));
            tool.description = description.or(tool.description.take());
            tool.url = url;
        }
    }
    let settings = Settings::get();
    let enable_tools = settings.enable_tools();
    let disable_tools = settings.disable_tools();
    config
        .all_aliases
        .iter()
        .filter_map(|(short, alias)| {
            let backend = alias.backend.as_deref()?;
            if short.contains(|c: char| c.is_whitespace() || c.is_control()) {
                debug!("ignoring invalid tool alias name: {short:?}");
                return None;
            }
            let backend = split_bracketed_opts(backend).map_or(backend, |(name, _)| name);
            let ba = BackendArg::from(short.as_str());
            // The same lookup an install makes, so an alias shows up only if it can be used
            let usable = ba
                .backend()
                .is_ok_and(|backend| !is_disabled_backend_type(&backend.get_type()));
            let enabled = tool_enabled_for_backend_in(
                Some(&config),
                enable_tools.as_ref(),
                &disable_tools,
                &ba,
            );
            let (description, url) = alias_details(&ba);
            (usable && enabled).then(|| ToolCatalogEntry {
                id: short.clone(),
                name: short.clone(),
                description: description.or_else(|| {
                    Some(single_line(&format!(
                        "Alias for {}",
                        redacted_line(backend)
                    )))
                }),
                url,
                source: ToolCatalogSource::Backend,
            })
        })
        .sorted_by(|a, b| a.id.cmp(&b.id))
        .chain(catalog)
        .collect()
}

/// The description and URL a `[tool_alias]` gives `ba`, as they fit in a table row.
fn alias_details(ba: &BackendArg) -> (Option<String>, Option<String>) {
    let metadata = ba.alias_metadata();
    let printable = |text: &Option<String>| {
        text.as_deref()
            .map(redacted_line)
            .filter(|text| !text.is_empty())
    };
    (printable(&metadata.description), printable(&metadata.url))
}

/// The backends whose package registry `search_package_registry` can search with
/// the current settings.
pub fn searchable_package_registries() -> Vec<String> {
    PACKAGE_REGISTRY_BACKENDS
        .iter()
        .map(ToString::to_string)
        .filter(|backend| can_search_registry(backend))
        .collect()
}

/// Whether `backend` is a usable built-in backend that no search covers, so a
/// `backend:query` search can find nothing. aqua is always searched, and a
/// backend plugin has its own catalog.
pub fn has_no_search(backend: &str) -> bool {
    !matches!(
        BackendType::guess(backend),
        BackendType::Aqua | BackendType::VfoxBackend(_) | BackendType::Unknown
    ) && !can_search_registry(backend)
        && !Settings::get().offline()
        && crate::backend::is_backend_name_allowed(backend)
}

fn can_search_registry(backend: &str) -> bool {
    let settings = Settings::get();
    let backend_type = BackendType::guess(backend);
    PACKAGE_REGISTRY_BACKENDS.contains(&backend_type)
        && !settings.offline()
        && crate::backend::is_backend_name_allowed(backend)
        && (!backend_type.is_experimental() || settings.experimental)
        // crates.io results would not be installable from another registry
        && !(backend_type == BackendType::Cargo && settings.cargo.registry_name.is_some())
}

/// Searches built-in backends' package registries. A `backend:query` search,
/// e.g. `npm:prettier`, searches that backend's registry. An unprefixed query
/// searches every registry when `all` is set and none otherwise, so plain
/// searches and shell completion never query package registries.
pub async fn search_package_registry(query: &str, all: bool) -> Vec<ToolCatalogEntry> {
    match query.split_once(':') {
        Some((backend, query)) => search_backend_registry(backend, query, SEARCH_LIMIT).await,
        None if all => {
            let backends = PACKAGE_REGISTRY_BACKENDS
                .iter()
                .map(ToString::to_string)
                .collect_vec();
            future::join_all(
                backends
                    .iter()
                    .map(|backend| search_backend_registry(backend, query, ALL_SEARCH_LIMIT)),
            )
            .await
            .concat()
        }
        None => vec![],
    }
}

async fn search_backend_registry(
    backend: &str,
    query: &str,
    limit: usize,
) -> Vec<ToolCatalogEntry> {
    let settings = Settings::get();
    let backend_type = BackendType::guess(backend);
    if query.is_empty() || !can_search_registry(backend) {
        return vec![];
    }
    // Results depend on which registry is configured, not just the query
    let registry = match backend_type {
        BackendType::Npm => npm_registry::search_registry(query)
            .await
            .unwrap_or_default(),
        BackendType::Conda => conda::search_registry().unwrap_or_default(),
        BackendType::Dotnet => settings.dotnet.registry_url.clone(),
        _ => String::new(),
    };
    let cache = CacheManagerBuilder::new(
        dirs::CACHE
            .join("package-registry-search")
            .join(format!("{backend}.msgpack.z")),
    )
    .with_cache_key(registry)
    .with_cache_key(query.to_string())
    .with_fresh_duration(settings.fetch_remote_versions_cache())
    .build();
    let result = cache
        .get_or_try_init_async(|| async {
            timeout::run_with_timeout_async(
                || async {
                    match backend_type {
                        BackendType::Cargo => cargo::search_tools(query, SEARCH_LIMIT).await,
                        BackendType::Conda => conda::search_tools(query, SEARCH_LIMIT).await,
                        BackendType::Dotnet => dotnet::search_tools(query, SEARCH_LIMIT).await,
                        BackendType::Gem => gem::search_tools(query, SEARCH_LIMIT).await,
                        BackendType::Npm => npm_registry::search_tools(query, SEARCH_LIMIT).await,
                        _ => Ok(vec![]),
                    }
                },
                settings.fetch_remote_versions_timeout(),
            )
            .await
        })
        .await;
    let tools = match result {
        Ok(tools) => tools.iter().take(limit).cloned().collect(),
        Err(err) => {
            warn!("failed to search {backend} packages for {query}: {err:#}");
            return vec![];
        }
    };
    backend_entries(backend, tools).collect()
}

/// `text` as one line without control characters. Registry descriptions can span
/// several lines, which would break table rows and completion output, and they
/// and a project's aliases are written by others, so control characters could
/// inject terminal escape sequences.
pub fn single_line(text: &str) -> String {
    text.split_whitespace()
        .join(" ")
        .replace(char::is_control, "")
}

/// [`single_line`] for text that can hold a secret. It is masked as written, since a
/// registered value can have the characters that [`single_line`] changes, and again after,
/// since dropping them can join the parts of one.
pub fn redacted_line(text: &str) -> String {
    redact_output_in_arg(&single_line(&redact_output_in_arg(text)))
}

fn backend_entries(
    backend: &str,
    tools: Vec<vfox::BackendTool>,
) -> impl Iterator<Item = ToolCatalogEntry> + '_ {
    let settings = Settings::get();
    let enable_tools = settings.enable_tools();
    let disable_tools = settings.disable_tools();
    tools.into_iter().filter_map(move |tool| {
        let name = tool.name.trim();
        if !valid_tool_name(name) {
            debug!("ignoring invalid tool name from backend {backend}: {name:?}");
            return None;
        }
        let id = format!("{backend}:{name}");
        if !tool_enabled(enable_tools.as_ref(), &disable_tools, &id) {
            return None;
        }
        Some(ToolCatalogEntry {
            id,
            name: name.to_string(),
            description: tool
                .description
                .map(|description| single_line(&description))
                .filter(|description| !description.is_empty()),
            url: None,
            source: ToolCatalogSource::Backend,
        })
    })
}

fn backend_query_targets_plugin(plugin_name: &str, query: &str) -> bool {
    query
        .split_once(':')
        .is_none_or(|(prefix, _)| prefix == plugin_name)
}

fn backend_search_query<'a>(plugin_name: &str, query: &'a str) -> Option<&'a str> {
    if query.is_empty() {
        None
    } else if let Some((prefix, query)) = query.split_once(':') {
        (prefix == plugin_name && !query.is_empty()).then_some(query)
    } else {
        Some(query)
    }
}

async fn cached_backend_list_tools(
    plugin_name: &str,
    plugin_path: &Path,
) -> Vec<vfox::BackendTool> {
    let cache = CacheManagerBuilder::new(
        dirs::CACHE
            .join(plugin_name)
            .join("backend_list_tools.msgpack.z"),
    )
    .with_cache_key(plugin_name.to_string())
    .with_fresh_duration(Settings::get().fetch_remote_versions_cache())
    .with_fresh_file(plugin_path.to_path_buf())
    .with_fresh_file(plugin_path.join("hooks/backend_list_tools.lua"))
    .build();
    let plugin = VfoxPlugin::new(plugin_name.to_string(), plugin_path.to_path_buf());
    match cache
        .get_or_try_init_async(|| async {
            timeout::run_with_timeout_async(
                || async { Ok(plugin.backend_list_tools().await?.unwrap_or_default()) },
                Settings::get().fetch_remote_versions_timeout(),
            )
            .await
        })
        .await
    {
        Ok(tools) => tools.clone(),
        Err(err) => match cache.get_cached() {
            Ok(tools) => {
                debug!(
                    "failed to refresh tool catalog from backend plugin {plugin_name}, using stale cache: {err:#}"
                );
                tools
            }
            Err(_) => {
                debug!("failed to list tools from backend plugin {plugin_name}: {err:#}");
                vec![]
            }
        },
    }
}

async fn cached_backend_search_tools(
    plugin_name: &str,
    plugin_path: &Path,
    query: &str,
) -> Vec<vfox::BackendTool> {
    let cache = CacheManagerBuilder::new(
        dirs::CACHE
            .join(plugin_name)
            .join("backend_search_tools.msgpack.z"),
    )
    .with_cache_key(plugin_name.to_string())
    .with_cache_key(query.to_string())
    .with_fresh_duration(Settings::get().fetch_remote_versions_cache())
    .with_fresh_file(plugin_path.to_path_buf())
    .with_fresh_file(plugin_path.join("hooks/backend_search_tools.lua"))
    .build();
    let plugin = VfoxPlugin::new(plugin_name.to_string(), plugin_path.to_path_buf());
    match cache
        .get_or_try_init_async(|| async {
            timeout::run_with_timeout_async(
                || async {
                    Ok(plugin
                        .backend_search_tools(query.to_string())
                        .await?
                        .unwrap_or_default())
                },
                Settings::get().fetch_remote_versions_timeout(),
            )
            .await
        })
        .await
    {
        Ok(tools) => tools.clone(),
        Err(err) => match cache.get_cached() {
            Ok(tools) => {
                debug!(
                    "failed to search tool catalog from backend plugin {plugin_name}, using stale cache: {err:#}"
                );
                tools
            }
            Err(_) => {
                debug!("failed to search tools from backend plugin {plugin_name}: {err:#}");
                vec![]
            }
        },
    }
}

fn valid_tool_name(name: &str) -> bool {
    let valid_at = !name.contains('@')
        || name
            .strip_prefix('@')
            .is_some_and(|scoped| !scoped.contains('@'));
    !name.is_empty()
        && valid_at
        && !name.chars().any(|c| c.is_whitespace() || c.is_control())
        && !name.contains([':', '[', ']'])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_valid_tool_name() {
        assert!(valid_tool_name("prettier"));
        assert!(valid_tool_name("@scope/tool"));
        assert!(!valid_tool_name(""));
        assert!(!valid_tool_name("other:tool"));
        assert!(!valid_tool_name("two tools"));
        assert!(!valid_tool_name("tool\u{1b}[31m"));
        assert!(!valid_tool_name("tool[option=true]"));
        assert!(!valid_tool_name("tool@version"));
        assert!(!valid_tool_name("@scope/tool@version"));
    }

    #[test]
    fn test_redacted_line_masks_what_control_characters_split() {
        for url in [
            "https://user:hunter2@host/x",
            "https\u{7}://user:hunter2@host/x",
            "https://host/x?tok\u{7}en=hunter2",
        ] {
            let line = redacted_line(url);
            assert!(!line.contains("hunter2"), "{line}");
            assert!(!line.contains('\u{7}'), "{line}");
        }
        assert_eq!(redacted_line("a\n  plain\u{7} text"), "a plain text");
    }

    #[test]
    fn test_backend_search_query() {
        assert_eq!(backend_search_query("npm", "react"), Some("react"));
        assert_eq!(backend_search_query("npm", "npm:react"), Some("react"));
        assert_eq!(backend_search_query("npm", "npm:"), None);
        assert_eq!(backend_search_query("npm", "cargo:react"), None);
        assert_eq!(backend_search_query("npm", ""), None);
    }

    #[tokio::test]
    async fn test_search_package_registry_skips_without_network() {
        // None of these reach a package registry, so they must return
        // immediately with no results.
        for query in ["", "prettier", "npm:", "pipx:black", "github:jdx/mise"] {
            assert!(
                search_package_registry(query, false).await.is_empty(),
                "{query}"
            );
        }
        assert!(search_package_registry("npm:", true).await.is_empty());
        assert!(search_package_registry("conda:", true).await.is_empty());
    }

    #[test]
    fn test_backend_entries_normalizes_descriptions() {
        let tools = vec![
            vfox::BackendTool {
                name: "rubocop".into(),
                description: Some("A linter.\n  It formats too.".into()),
            },
            vfox::BackendTool {
                name: "escape".into(),
                description: Some("\u{1b}]8;;https://evil\u{7}Nice tool".into()),
            },
            vfox::BackendTool {
                name: "blank".into(),
                description: Some(" \n".into()),
            },
            vfox::BackendTool {
                name: "bad name".into(),
                description: None,
            },
        ];
        let entries = backend_entries("gem", tools).collect_vec();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].id, "gem:rubocop");
        assert_eq!(
            entries[0].description.as_deref(),
            Some("A linter. It formats too.")
        );
        assert_eq!(
            entries[1].description.as_deref(),
            Some("]8;;https://evilNice tool")
        );
        assert_eq!(entries[2].description, None);
    }

    #[test]
    fn test_backend_query_targets_plugin() {
        assert!(backend_query_targets_plugin("npm", ""));
        assert!(backend_query_targets_plugin("npm", "react"));
        assert!(backend_query_targets_plugin("npm", "npm:"));
        assert!(backend_query_targets_plugin("npm", "npm:react"));
        assert!(!backend_query_targets_plugin("npm", "cargo:react"));
    }
}
