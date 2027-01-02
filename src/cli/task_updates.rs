//! Newer versions of the tools tasks declare, for `mise outdated --include-task-tools` and
//! `mise upgrade --include-task-tools`.

use std::sync::Arc;

use indexmap::IndexSet;
use itertools::Itertools;
use jdx_err::{Result, bail};

use super::configured_args::matching_names;
use crate::args::{BackendArg, ToolArg};
use crate::config::Config;
use crate::task::declared_tools::TaskTool;
use crate::toolset::outdated_info::OutdatedInfo;
use crate::toolset::{
    OutdatedSelection, OutdatedVersions, ResolveOptions, ToolRequest, ToolSource, ToolVersion,
    Toolset,
};

/// A newer version of one tool of one task.
#[derive(Debug, Clone)]
pub(super) struct TaskUpdate {
    pub tool: TaskTool,
    /// Its `source` is the task.
    pub info: OutdatedInfo,
}

/// The tools of tasks, resolved apart from `[tools]` and from each other: a task can ask for
/// another version of a tool than `[tools]` and than the next task, and each is its own request.
#[derive(Default)]
pub(super) struct TaskCheck {
    pub tools: Vec<TaskTool>,
    /// Without two requests for one tool in the same toolset, which would share options and stop
    /// resolving at the first that fails.
    pub layers: Vec<Toolset>,
}

pub(super) struct TaskLookup<'a> {
    pub bump: bool,
    pub opts: &'a ResolveOptions,
    /// The tools named on the command line, if any. Without, `bump = false` counts.
    pub named: &'a [ToolArg],
    pub show_progress: bool,
    /// Whether a lazy tool with nothing installed counts without being named.
    pub missing_lazy: bool,
}

impl TaskCheck {
    pub(super) async fn new(
        config: &Arc<Config>,
        tools: Vec<TaskTool>,
        opts: &ResolveOptions,
    ) -> Result<Self> {
        let requests: IndexSet<&ToolRequest> = tools.iter().map(|tool| &tool.request).collect();
        let mut layers: Vec<Toolset> = vec![];
        for request in requests {
            let free = |layer: &&mut Toolset| !layer.versions.contains_key(request.ba());
            match layers.iter_mut().find(free) {
                Some(layer) => layer.add_version(request.clone()),
                None => {
                    let mut layer = Toolset::new(ToolSource::Unknown);
                    layer.add_version(request.clone());
                    layers.push(layer);
                }
            }
        }
        for layer in &mut layers {
            layer.resolve_with_opts(config, opts).await?;
        }
        Ok(Self { tools, layers })
    }

    /// The layer that has `request`, and the version it resolved to. No layer has a tool that is
    /// disabled.
    fn find(&self, request: &ToolRequest) -> Option<(usize, Option<&ToolVersion>)> {
        self.layers.iter().enumerate().find_map(|(i, layer)| {
            let tvl = layer.versions.get(request.ba())?;
            (tvl.requests.contains(request)).then(|| (i, tvl.versions.first()))
        })
    }

    pub(super) fn resolved(&self, tool: &TaskTool) -> Option<&ToolVersion> {
        self.find(&tool.request)?.1
    }

    /// The updates, in the order of the tools, and the tools that could not be checked.
    pub(super) async fn updates(
        &self,
        config: &Arc<Config>,
        lookup: TaskLookup<'_>,
    ) -> (Vec<TaskUpdate>, OutdatedVersions) {
        let mut found = vec![];
        let mut unchecked = OutdatedVersions::default();
        for layer in &self.layers {
            for (ba, tvl) in &layer.versions {
                if tvl.versions.is_empty() && tvl.os_supported_requests().next().is_some() {
                    unchecked.unchecked.push(ba.short.clone());
                    unchecked.unchecked_tools.insert(ba.short.clone());
                }
            }
            let named = (!lookup.named.is_empty()).then_some(lookup.named);
            let checked = layer
                .list_outdated_versions_selecting(
                    config,
                    lookup.bump,
                    lookup.opts,
                    OutdatedSelection {
                        filter_tools: None,
                        exclude_tools: None,
                        named_tools: named,
                        show_progress: lookup.show_progress,
                        select: &|tv| named.is_some() || lookup.missing_lazy || !tv.is_unrun_lazy(),
                    },
                )
                .await;
            unchecked.unchecked.extend(checked.unchecked);
            unchecked.unchecked_tools.extend(checked.unchecked_tools);
            found.push(checked.outdated);
        }
        let mut updates = vec![];
        for tool in &self.tools {
            let Some((layer, _)) = self.find(&tool.request) else {
                continue;
            };
            let infos = found[layer]
                .iter()
                .filter(|info| info.tool_version.ba() == tool.ba().as_ref());
            updates.extend(infos.map(|info| TaskUpdate {
                tool: tool.clone(),
                info: OutdatedInfo {
                    source: tool.source(),
                    ..info.clone()
                },
            }));
        }
        (updates, unchecked)
    }
}

/// The tools a command names, when it also covers the tools of tasks.
#[derive(Debug, Default)]
pub(super) struct NamedTools {
    /// Those for `[tools]`, and those nothing asks for.
    pub config: Vec<ToolArg>,
    /// Those for tasks, by the names the tasks give them.
    pub tasks: Vec<ToolArg>,
}

impl NamedTools {
    pub(super) fn split<'a>(
        args: &[ToolArg],
        configured: impl IntoIterator<Item = &'a BackendArg>,
        tools: &[TaskTool],
    ) -> Result<Self> {
        let configured = configured.into_iter().collect_vec();
        let in_tasks = tools.iter().map(|tool| tool.ba().as_ref()).collect_vec();
        let mut named = Self::default();
        for arg in args {
            if let Some(version) = &arg.version {
                bail!(
                    "{}@{version} names a version, which --include-task-tools does not support: name the tool without one",
                    arg.ba
                );
            }
            let names = matching_names(&in_tasks, &arg.ba);
            if names.is_empty() || !matching_names(&configured, &arg.ba).is_empty() {
                named.config.push(arg.clone());
            }
            for name in names.into_iter().unique() {
                named.tasks.push(name.parse()?);
            }
        }
        Ok(named)
    }

    /// Whether the command names tools that only tasks have.
    pub(super) fn only_tasks(&self) -> bool {
        self.config.is_empty() && !self.tasks.is_empty()
    }

    /// Keeps the tools that the command names, all of them if it names none, without those it
    /// excludes.
    pub(super) fn select(&self, tools: &mut Vec<TaskTool>, exclude: &[ToolArg]) {
        let in_tasks = tools.iter().map(|tool| tool.ba().clone()).collect_vec();
        let in_tasks = in_tasks.iter().map(AsRef::as_ref).collect_vec();
        let excluded = exclude
            .iter()
            .flat_map(|arg| matching_names(&in_tasks, &arg.ba))
            .collect_vec();
        let none_named = self.config.is_empty() && self.tasks.is_empty();
        tools.retain(|tool| {
            !excluded.contains(&tool.ba().short)
                && (none_named || self.tasks.iter().any(|arg| arg.ba == *tool.ba()))
        });
    }
}
