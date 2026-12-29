//! The tools a project uses, as `mise audit` and `mise sbom` see them.

use std::collections::HashSet;
use std::sync::Arc;

use indexmap::IndexSet;
use jdx_err::{Result, ensure};

use crate::args::{BackendArg, ToolArg};
use crate::backend::ABackend;
use crate::config::Config;
use crate::parallel;
use crate::toolset::{ConfigScope, ToolRequest, ToolVersion, ToolsetBuilder};

/// How [`ProjectTools::collect`] turns requests into versions.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Resolution {
    /// As commands that install do: a tool stops at its first failure, and a
    /// channel that does not resolve fails the command.
    Toolset,
    /// Each request on its own, so that one failure leaves the others
    /// resolved, for a command that reports what did not resolve. Requests
    /// whose `os` excludes this machine are not resolved at all.
    EachRequest,
}

pub(crate) struct ProjectTools {
    /// The config of the current directory.
    pub(crate) config: Arc<Config>,
    /// One config per directory looked at.
    pub(crate) configs: Vec<Arc<Config>>,
    /// Each tool version, with the backend it resolved to and the config that
    /// asks for it.
    pub(crate) items: Vec<(ABackend, ToolVersion, Arc<Config>)>,
    /// Requests that resolved to no version.
    pub(crate) unresolved: Vec<(Arc<BackendArg>, ToolRequest)>,
    /// The tools a version is asked of, or that have one installed when
    /// [`Self::add_installed`] ran.
    pub(crate) configured: HashSet<Arc<BackendArg>>,
    /// Tools left out because their `os` excludes this machine.
    pub(crate) other_os: IndexSet<String>,
}

impl ProjectTools {
    /// The tools of the current config, or with `monorepo` of every config
    /// root. Only `args` are looked at when there are any. `command` is the
    /// one to name in errors.
    ///
    /// Installed versions that no config asks for are left out; see
    /// [`Self::add_installed`].
    pub(crate) async fn collect(
        args: &[ToolArg],
        monorepo: bool,
        no_global: bool,
        command: &str,
        resolution: Resolution,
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
            let builder = ToolsetBuilder::new().with_args(args).with_scope(scope);
            let ts = match resolution {
                Resolution::Toolset => builder.build(dir_config).await?,
                Resolution::EachRequest => builder.build_unresolved(dir_config)?,
            };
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
            if resolution == Resolution::EachRequest {
                let mut requests = vec![];
                for (ba, tvl) in ts.versions.iter().filter(|(ba, _)| wanted(ba)) {
                    for request in &tvl.requests {
                        if request.is_os_supported() {
                            requests.push((dir_config.clone(), ba.clone(), request.clone()));
                        } else {
                            other_os.insert(format!("{ba}@{}", request.version()));
                        }
                    }
                }
                let resolved = parallel::parallel(requests, |(config, ba, request)| async move {
                    let item = resolve(&config, &request).await;
                    Ok((config, ba, request, item))
                })
                .await?;
                for (config, ba, request, item) in resolved {
                    match item {
                        Some((backend, tv)) => items.push((backend, tv, config)),
                        None => unresolved.push((ba, request)),
                    }
                }
                continue;
            }
            items.extend(
                ts.list_current_versions()
                    .into_iter()
                    .filter(|(_, tv)| wanted(tv.ba()))
                    // A version can resolve to another backend than its group's.
                    .map(|(backend, tv)| (tv.backend().unwrap_or(backend), tv, dir_config.clone())),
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

    /// Adds the installed versions of `args`, or of every tool, that no config
    /// looked at asks for.
    pub(crate) async fn add_installed(&mut self, args: &[ToolArg]) -> Result<()> {
        let tool_set = args.iter().map(|t| t.ba.clone()).collect::<HashSet<_>>();
        // A version a config asks for is already there with its source.
        let requested = self
            .items
            .iter()
            .map(|(_, tv, _)| tv.install_path())
            .collect::<HashSet<_>>();
        let ts = ToolsetBuilder::new().build(&self.config).await?;
        for (backend, tv) in ts.list_installed_versions(&self.config).await? {
            if !tool_set.is_empty() && !tool_set.contains(tv.ba()) {
                continue;
            }
            self.configured.insert(Arc::new(tv.ba().clone()));
            if !requested.contains(&tv.install_path()) {
                self.items.push((backend, tv, self.config.clone()));
            }
        }
        Ok(())
    }
}

async fn resolve(config: &Arc<Config>, request: &ToolRequest) -> Option<(ABackend, ToolVersion)> {
    let resolved = async {
        let tv = request.resolve(config, &Default::default()).await?;
        Ok::<_, jdx_err::Report>((tv.backend()?, tv))
    };
    match resolved.await {
        // `latest` left as it is names no version.
        Ok((backend, tv)) if tv.version == "latest" || unexpanded(config, &backend, &tv) => None,
        Ok(item) => Some(item),
        Err(err) => {
            warn!(
                "failed to resolve {}@{}: {err:#}",
                request.ba(),
                request.version()
            );
            None
        }
    }
}

/// Whether `tv` only repeats what was asked: without its plugin, mise cannot
/// tell whether `1` or `lts` is a version or names one, unless mise.lock records
/// the version or that very version is installed.
fn unexpanded(config: &Arc<Config>, backend: &ABackend, tv: &ToolVersion) -> bool {
    if tv.resolved_from_lockfile() || backend.plugin().is_none_or(|plugin| plugin.is_installed()) {
        return false;
    }
    match tv.request {
        // A runtime symlink such as `1` is not a version of its own.
        ToolRequest::Version { .. } => !backend.is_version_installed(config, tv, true),
        // These name a version and are never one. What is installed for a
        // `sub-` request is under the computed version, not under its text.
        ToolRequest::Prefix { .. } | ToolRequest::Sub { .. } => true,
        ToolRequest::Ref { .. } | ToolRequest::Path { .. } | ToolRequest::System { .. } => false,
    }
}
