//! The tools a project uses, as `mise audit` and `mise sbom` see them.

use std::collections::HashSet;
use std::sync::Arc;

use eyre::{Result, ensure};
use indexmap::IndexSet;

use crate::args::{BackendArg, ToolArg};
use crate::backend::ABackend;
use crate::config::Config;
use crate::toolset::{ConfigScope, ToolRequest, ToolVersion, ToolsetBuilder};

pub(crate) struct ProjectTools {
    /// The config of the current directory.
    pub(crate) config: Arc<Config>,
    /// One config per directory looked at.
    pub(crate) configs: Vec<Arc<Config>>,
    /// Each tool version, with the backend it resolved to.
    pub(crate) items: Vec<(ABackend, ToolVersion)>,
    /// Requests that resolved to no version.
    pub(crate) unresolved: Vec<(Arc<BackendArg>, ToolRequest)>,
    /// The tools a version is asked of.
    pub(crate) configured: HashSet<Arc<BackendArg>>,
    /// Tools left out because their `os` excludes this machine.
    pub(crate) other_os: IndexSet<String>,
}

impl ProjectTools {
    /// The tools of the current config, or with `monorepo` of every config
    /// root. Only `args` are looked at when there are any. `command` is the
    /// one to name in errors.
    pub(crate) async fn collect(
        args: &[ToolArg],
        monorepo: bool,
        no_global: bool,
        command: &str,
    ) -> Result<Self> {
        let config = Config::get().await?;
        let configs = if monorepo {
            config.monorepo_config_hierarchies().await?
        } else {
            vec![config.clone()]
        };
        let scope = if no_global {
            ConfigScope::LocalOnly
        } else {
            ConfigScope::All
        };
        let tool_set = args.iter().map(|t| t.ba.clone()).collect::<HashSet<_>>();
        let wanted = |ba: &BackendArg| tool_set.is_empty() || tool_set.contains(ba);
        let mut configured = HashSet::new();
        let mut items = vec![];
        let mut unresolved = vec![];
        let mut other_os = IndexSet::new();
        for dir_config in &configs {
            let ts = ToolsetBuilder::new()
                .with_args(args)
                .with_scope(scope)
                .build(dir_config)
                .await?;
            // Which backend a tool name stands for is read from the config of
            // the current directory, so a directory that disagrees would be
            // taken for the wrong tool.
            for ba in ts.versions.keys().filter(|ba| wanted(ba)) {
                ensure!(
                    dir_config.aliased_backend(&ba.short) == config.aliased_backend(&ba.short),
                    "not checked: [tool_alias] gives {} another backend in some directories of the \
                     monorepo. Define it in the monorepo root's config, or run `{command}` in each \
                     directory.",
                    ba.short
                );
            }
            configured.extend(
                ts.versions
                    .iter()
                    .filter(|(_, tvl)| !tvl.requests.is_empty())
                    .map(|(ba, _)| ba.clone()),
            );
            items.extend(
                ts.list_current_versions()
                    .into_iter()
                    .filter(|(_, tv)| wanted(tv.ba()))
                    // A version can resolve to another backend than its group's.
                    .map(|(backend, tv)| (tv.backend().unwrap_or(backend), tv)),
            );
            for (ba, tvl) in ts.versions.iter().filter(|(ba, _)| wanted(ba)) {
                // A version that failed to resolve was only warned about.
                // Requests resolve in order, one version each, and resolution
                // stops at the first failure. Comparing the requests themselves
                // would not work: a lockfile can rewrite a request's options.
                unresolved.extend(
                    tvl.requests
                        .iter()
                        .skip(tvl.versions.len())
                        .filter(|r| r.is_os_supported())
                        .map(|r| (ba.clone(), r.clone())),
                );
                other_os.extend(
                    tvl.requests
                        .iter()
                        .filter(|r| !r.is_os_supported())
                        .map(|r| format!("{ba}@{}", r.version())),
                );
            }
        }
        Ok(Self {
            config,
            configs,
            items,
            unresolved,
            configured,
            other_os,
        })
    }
}
