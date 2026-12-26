use std::collections::{BTreeSet, HashMap};

use eyre::{Result, bail};
use mise_util::redactions::redact_output_in_arg;
use tokio::sync::mpsc;

use crate::deps_graph::DepsGraph;
use crate::install_context::install_dependency_declarations;
use crate::toolset::ToolVersionOptions;
use crate::toolset::tool_request::ToolRequest;

/// Stable display and result key for an unresolved tool request.
///
/// This deliberately matches the historical progress identity. A request's
/// source controls resolution, but must not leak into user-facing progress
/// rows or result bookkeeping. Its backend is named only where the config of
/// another project chooses it, since the same name can then be two tools.
pub(super) type ToolKey = String;

/// Creates the stable progress/result key for a ToolRequest.
pub fn tool_key(tr: &ToolRequest) -> String {
    let ba = tr.ba();
    format!("{}@{}{}", ba.short, tr.version(), ba.project_label())
}

/// Creates a scope-aware key for dependency scheduling and deduplication.
///
/// Two lockfile scopes can resolve the same selector to different concrete
/// pins, so graph nodes must retain their source identity.
pub(crate) fn graph_key(tr: &ToolRequest) -> ToolKey {
    format!("{}#{}", tool_key(tr), tr.source())
}

/// Multiple option variants cannot safely share one install destination.
/// Reject them before any install job starts instead of letting one variant
/// silently satisfy (or race with) another.
pub fn ensure_compatible_install_requests(requests: &[ToolRequest]) -> Result<()> {
    let mut seen: HashMap<String, Vec<(&ToolRequest, ToolVersionOptions)>> = HashMap::new();
    for request in requests {
        let key = format!("{}@{}", request.ba().short, request.version());
        let options = comparable_options(request);
        let others = seen.entry(key.clone()).or_default();
        if let Some((existing, _)) = others
            .iter()
            .find(|(other, existing)| existing != &options && !has_own_backend(other, request))
        {
            bail!(
                "conflicting options for {key}: multiple requests share the same install destination{}",
                describe_option_conflict(existing, request)
            );
        }
        others.push((request, options));
    }
    Ok(())
}

/// Whether projects of a monorepo give the tool name of these requests different
/// backends. Two that would share a directory were settled on one before.
fn has_own_backend(a: &ToolRequest, b: &ToolRequest) -> bool {
    (a.ba().project().is_some() || b.ba().project().is_some())
        && a.ba().full_without_opts() != b.ba().full_without_opts()
}

/// A request's options with different spellings of the same install made equal. `os`
/// and `lazy` say where and when to install and not what: requests that they rule out are
/// left out before.
fn comparable_options(request: &ToolRequest) -> ToolVersionOptions {
    let mut options = request.options();
    options.os = None;
    options.lazy = None;
    options.lazy_bins.clear();
    if is_core_rust(request) {
        crate::plugins::core::rust::canonicalize_list_options(&mut options);
    }
    options
}

fn is_core_rust(request: &ToolRequest) -> bool {
    request.ba().full_without_opts() == "core:rust"
}

/// Whether an error may print an option's value. Anything else can hold a
/// credential that redaction would not recognize, so only its name is shown.
/// Plugins give their own meaning to option names, so this covers core Rust only.
fn is_printable_option(request: &ToolRequest, key: &str, value: &toml::Value) -> bool {
    is_core_rust(request)
        && matches!(key, "components" | "profile" | "targets")
        && match value {
            toml::Value::String(_) => true,
            toml::Value::Array(items) => items.iter().all(toml::Value::is_str),
            _ => false,
        }
}

/// Lists each option the two requests disagree on and where each one is from.
fn describe_option_conflict(first: &ToolRequest, second: &ToolRequest) -> String {
    let (first_comparable, second_comparable) = (
        option_table(comparable_options(first)),
        option_table(comparable_options(second)),
    );
    let (first_written, second_written) = (
        option_table(first.options()),
        option_table(second.options()),
    );
    let keys: BTreeSet<&String> = first_comparable
        .keys()
        .chain(second_comparable.keys())
        .filter(|key| first_comparable.get(*key) != second_comparable.get(*key))
        .collect();
    let mut lines = String::new();
    for key in keys {
        for (request, table) in [(first, &first_written), (second, &second_written)] {
            let value = match table.get(key) {
                Some(value) if is_printable_option(request, key, value) => {
                    format!("{key} = {}", redact_output_in_arg(&value.to_string()))
                }
                Some(_) => format!("{key} is set"),
                None => format!("{key} is not set"),
            };
            lines.push_str(&format!("\n  {value} ({})", request.source()));
        }
    }
    lines
}

fn option_table(options: ToolVersionOptions) -> toml::Table {
    toml::Table::try_from(options).unwrap_or_default()
}

/// Manages a dependency graph of tools for installation scheduling.
/// Thin wrapper around `DepsGraph<ToolKey, ToolRequest>` with
/// tool-specific dependency resolution.
#[derive(Debug)]
pub(super) struct ToolDeps {
    inner: DepsGraph<ToolKey, ToolRequest>,
    progress_keys: HashMap<ToolKey, ToolKey>,
}

impl ToolDeps {
    /// Creates a new ToolDeps from a list of tool requests.
    /// Builds the dependency graph based on each tool's dependencies.
    /// Duplicate tool requests (same tool short name and version) are deduplicated.
    /// Distinct aliases may resolve to the same backend/version but still need separate
    /// install jobs because they have distinct short names and install directories.
    pub(super) fn new(requests: Vec<ToolRequest>) -> Result<Self> {
        ensure_compatible_install_requests(&requests)?;

        // Build nodes
        let nodes: Vec<(ToolKey, ToolRequest)> = requests
            .iter()
            .map(|tr| (graph_key(tr), tr.clone()))
            .collect();

        // Compute edges from the shared backend/plugin and per-tool declarations.
        // Metadata errors remain ignored here, matching the scheduler's historical
        // behavior; strict consumers validate the same declaration object.
        let mut edges: Vec<(ToolKey, ToolKey)> = vec![];
        for tr in &requests {
            let tr_key = graph_key(tr);
            let declarations = install_dependency_declarations(tr);
            for other_tr in &requests {
                if declarations.matches_request(other_tr) {
                    let other_key = graph_key(other_tr);
                    if tr_key != other_key {
                        edges.push((tr_key.clone(), other_key));
                    }
                }
            }
        }

        let progress_keys = requests
            .iter()
            .map(|tr| (graph_key(tr), tool_key(tr)))
            .collect();
        let inner = DepsGraph::new(nodes, edges, graph_key)?;
        Ok(Self {
            inner,
            progress_keys,
        })
    }

    /// Subscribe to receive tools that are ready to install.
    pub(super) fn subscribe(&mut self) -> mpsc::UnboundedReceiver<Option<ToolRequest>> {
        self.inner.subscribe()
    }

    pub(super) fn has_dependents(&self, tr: &ToolRequest) -> bool {
        self.inner.has_dependents(&graph_key(tr))
    }

    /// Mark a tool as successfully installed and emit any newly-ready tools.
    pub(super) fn complete_success(&mut self, tr: &ToolRequest) {
        self.inner.complete_success(&graph_key(tr));
    }

    /// Mark a tool as failed and block all transitive dependents.
    pub(super) fn complete_failure(&mut self, tr: &ToolRequest) {
        self.inner.complete_failure(&graph_key(tr));
    }

    /// Tools this request is still waiting on, by key.
    pub(super) fn pending_dependencies(&self, tr: &ToolRequest) -> Vec<ToolKey> {
        self.inner
            .dependencies_of(&graph_key(tr))
            .into_iter()
            .filter_map(|key| self.progress_keys.get(&key).cloned())
            .collect()
    }

    /// Returns the list of blocked tools (those whose dependencies failed or are in cycles)
    pub(super) fn blocked_tools(&self) -> Vec<ToolRequest> {
        self.inner.blocked_nodes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use crate::args::BackendArg;
    use crate::config::Config;
    use crate::toolset::{CoreToolOptions, ToolSource, parse_tool_options};

    #[test]
    fn test_empty_deps() {
        let _deps = ToolDeps::new(vec![]).unwrap();
    }

    #[tokio::test]
    async fn test_aliases_to_same_backend_are_distinct() {
        let _config = Config::get().await.unwrap();
        let source = ToolSource::Argument;
        let backend1 = Arc::new(BackendArg::new(
            "foo".to_string(),
            Some("github:owner/repo".to_string()),
        ));
        let backend2 = Arc::new(BackendArg::new(
            "bar".to_string(),
            Some("github:owner/repo".to_string()),
        ));
        let requests = vec![
            ToolRequest::new(backend1, "1.0.0", source.clone()).unwrap(),
            ToolRequest::new(backend2, "1.0.0", source).unwrap(),
        ];

        let mut deps = ToolDeps::new(requests).unwrap();
        let mut rx = deps.subscribe();
        let mut emitted = vec![];
        while let Ok(Some(tr)) = rx.try_recv() {
            emitted.push(tr.ba().short.clone());
        }

        emitted.sort();
        assert_eq!(emitted, vec!["bar".to_string(), "foo".to_string()]);
    }

    #[test]
    fn test_same_tool_and_version_with_different_options_are_rejected() {
        let backend = Arc::new(BackendArg::from("tiny"));
        let requests = vec![
            ToolRequest::new_with_options(
                backend.clone(),
                "1.0.0",
                parse_tool_options("flavor=one"),
                ToolSource::Argument,
            )
            .unwrap(),
            ToolRequest::new_with_options(
                backend,
                "1.0.0",
                parse_tool_options("flavor=two"),
                ToolSource::Argument,
            )
            .unwrap(),
        ];

        let err = ToolDeps::new(requests).unwrap_err();
        assert!(
            err.to_string()
                .contains("conflicting options for tiny@1.0.0")
        );
    }

    #[test]
    fn test_same_destination_from_different_sources_with_different_options_is_rejected() {
        let backend = Arc::new(BackendArg::from("tiny"));
        let requests = vec![
            ToolRequest::new_with_options(
                backend.clone(),
                "1.0.0",
                parse_tool_options("flavor=one"),
                ToolSource::ToolStub("/tmp/first-tool-stub.toml".into()),
            )
            .unwrap(),
            ToolRequest::new_with_options(
                backend,
                "1.0.0",
                parse_tool_options("flavor=two"),
                ToolSource::ToolStub("/tmp/second-tool-stub.toml".into()),
            )
            .unwrap(),
        ];

        let err = ToolDeps::new(requests).unwrap_err();
        assert!(
            err.to_string()
                .contains("conflicting options for tiny@1.0.0")
        );
    }

    fn rust_request(options: &str, source: &str) -> ToolRequest {
        let options: ToolVersionOptions = toml::from_str(options).unwrap();
        ToolRequest::new_with_options(
            Arc::new(BackendArg::new(
                "rust".to_string(),
                Some("core:rust".to_string()),
            )),
            "1.0.0",
            options,
            ToolSource::MiseToml(source.into()),
        )
        .unwrap()
    }

    #[test]
    fn rust_list_options_compare_by_content() {
        let requests = [
            rust_request(
                r#"components = "rustfmt, clippy"
                targets = "wasm32-wasip1""#,
                "/tmp/mise.toml",
            ),
            rust_request(
                r#"components = ["clippy", "rustfmt", "clippy"]
                targets = ["wasm32-wasip1"]"#,
                "/tmp/rust/mise.toml",
            ),
        ];

        ensure_compatible_install_requests(&requests).unwrap();
    }

    /// How an error names a config file, which differs on Windows.
    fn source_label(path: &str) -> String {
        ToolSource::MiseToml(path.into()).to_string()
    }

    #[test]
    fn option_conflict_names_the_values_and_sources() {
        let requests = [
            rust_request(r#"components = "clippy""#, "/tmp/first.toml"),
            rust_request(r#"components = ["rustfmt"]"#, "/tmp/second.toml"),
        ];

        let err = ensure_compatible_install_requests(&requests)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(&format!(
                r#"components = "clippy" ({})"#,
                source_label("/tmp/first.toml")
            )),
            "{err}"
        );
        assert!(
            err.contains(&format!(
                r#"components = ["rustfmt"] ({})"#,
                source_label("/tmp/second.toml")
            )),
            "{err}"
        );
    }

    #[test]
    fn option_conflict_hides_values_that_may_be_secret() {
        let requests = [
            rust_request("install_env = { PASSWORD = 123456 }", "/tmp/first.toml"),
            rust_request(r#"npm_args = "--_authToken=hunter2""#, "/tmp/second.toml"),
        ];

        let err = ensure_compatible_install_requests(&requests)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(&format!(
                "install_env is set ({})",
                source_label("/tmp/first.toml")
            )),
            "{err}"
        );
        assert!(
            err.contains(&format!(
                "npm_args is set ({})",
                source_label("/tmp/second.toml")
            )),
            "{err}"
        );
        assert!(!err.contains("123456") && !err.contains("hunter2"), "{err}");
    }

    #[test]
    fn option_conflict_hides_nested_and_plugin_defined_values() {
        let plugin_request = |options: &str, source: &str| {
            ToolRequest::new_with_options(
                Arc::new(BackendArg::new(
                    "tiny".to_string(),
                    Some("asdf:tiny".to_string()),
                )),
                "1.0.0",
                toml::from_str(options).unwrap(),
                ToolSource::MiseToml(source.into()),
            )
            .unwrap()
        };
        for requests in [
            [
                rust_request(r#"profile = { api_token = "hunter2" }"#, "/tmp/first.toml"),
                rust_request(r#"profile = "minimal""#, "/tmp/second.toml"),
            ],
            [
                plugin_request(r#"components = "hunter2""#, "/tmp/first.toml"),
                plugin_request(r#"components = "other""#, "/tmp/second.toml"),
            ],
        ] {
            let err = ensure_compatible_install_requests(&requests)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(&format!("is set ({})", source_label("/tmp/first.toml"))),
                "{err}"
            );
            assert!(!err.contains("hunter2"), "{err}");
        }
    }

    #[test]
    fn selected_python_dependencies_remain_distinct_per_source() {
        let backend = Arc::new(BackendArg::from("pypi:demo"));
        let first = ToolRequest::new_with_options(
            backend.clone(),
            "1.0.0",
            parse_tool_options(r#"python = "3.12""#),
            ToolSource::ToolStub("/tmp/first-tool-stub.toml".into()),
        )
        .unwrap();
        let second = ToolRequest::new_with_options(
            backend,
            "1.0.0",
            parse_tool_options(r#"python = "3.12""#),
            ToolSource::ToolStub("/tmp/second-tool-stub.toml".into()),
        )
        .unwrap();

        let first_python = crate::backend::pipx::selected_python_dependency(&first)
            .unwrap()
            .unwrap();
        let second_python = crate::backend::pipx::selected_python_dependency(&second)
            .unwrap()
            .unwrap();
        assert_eq!(first_python.ba().short, "python");
        assert_eq!(second_python.ba().short, "python");
        assert_ne!(first_python.source(), second_python.source());
        assert_eq!(tool_key(&first_python), tool_key(&second_python));
        assert_ne!(graph_key(&first_python), graph_key(&second_python));
    }

    #[test]
    fn selected_python_dependency_waits_for_configured_option_variant() {
        let source = ToolSource::ToolStub("/tmp/project.mise.toml".into());
        let tool = ToolRequest::new_with_options(
            Arc::new(BackendArg::from("pypi:black")),
            "24.10.0",
            parse_tool_options(r#"python = "3.12""#),
            source.clone(),
        )
        .unwrap();
        let python = ToolRequest::new_with_options(
            Arc::new(BackendArg::from("python")),
            "3.12",
            parse_tool_options("patch_sysconfig = false"),
            source,
        )
        .unwrap();

        assert_dependency_edge(tool, python);
    }

    #[test]
    fn test_same_tool_and_version_with_different_core_options_are_rejected() {
        let backend = Arc::new(BackendArg::from("tiny"));
        let first_options = ToolVersionOptions {
            core: CoreToolOptions {
                depends: Some(vec!["node".to_string()]),
                ..Default::default()
            },
            ..Default::default()
        };
        let second_options = ToolVersionOptions {
            core: CoreToolOptions {
                depends: Some(vec!["python".to_string()]),
                ..Default::default()
            },
            ..Default::default()
        };
        let requests = vec![
            ToolRequest::new_with_options(
                backend.clone(),
                "1.0.0",
                first_options,
                ToolSource::Argument,
            )
            .unwrap(),
            ToolRequest::new_with_options(backend, "1.0.0", second_options, ToolSource::Argument)
                .unwrap(),
        ];

        let err = ToolDeps::new(requests).unwrap_err();
        assert!(
            err.to_string()
                .contains("conflicting options for tiny@1.0.0")
        );
    }

    fn request(tool: &str, options: &str) -> ToolRequest {
        ToolRequest::new_with_options(
            Arc::new(BackendArg::from(tool)),
            "1.0.0",
            parse_tool_options(options),
            ToolSource::Argument,
        )
        .unwrap()
    }

    fn assert_dependency_edge(dependent: ToolRequest, dependency: ToolRequest) {
        let mut deps = ToolDeps::new(vec![dependent.clone(), dependency.clone()]).unwrap();
        let mut rx = deps.subscribe();
        assert_eq!(rx.try_recv().unwrap(), Some(dependency.clone()));
        assert!(rx.try_recv().is_err());
        deps.complete_success(&dependency);
        assert_eq!(rx.try_recv().unwrap(), Some(dependent));
    }

    #[tokio::test]
    async fn backend_dependency_graph_edge_is_preserved() {
        let _config = Config::get().await.unwrap();
        assert_dependency_edge(request("elixir", ""), request("erlang", ""));
    }

    #[tokio::test]
    async fn per_tool_dependency_graph_edge_is_preserved() {
        let _config = Config::get().await.unwrap();
        assert_dependency_edge(
            request("needs-dummy", "depends=dummy"),
            request("dummy", ""),
        );
    }
}
