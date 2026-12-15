//! A task's `enable_tools`: the tools of its config it runs with. The others are left out of
//! the toolset the task runs with, so they are neither on its `PATH` nor in its cache key.

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::args::{BackendArg, ToolArg};
use crate::config::Config;
use crate::config::config_file::ConfigFile;
use crate::task::Task;
use crate::toolset::{Toolset, tool_enabled_for_backend_in};

/// Leaves out of `ts` the tools `task`'s `enable_tools` does not name. The tools the run asks
/// for by name stay: the task's own `tools` (a `matrix` cell's among them) and `--tool`, both
/// in `tools`. Names match as `enable_tools` names do in settings, aliases included: those of
/// the current config and those of `task_cf`, the task's own config file, which for a monorepo
/// task the current config does not hold.
pub(crate) fn apply(
    config: &Config,
    task: &Task,
    task_cf: Option<&Arc<dyn ConfigFile>>,
    tools: &[ToolArg],
    ts: &mut Toolset,
) {
    let Some(enable_tools) = &task.enable_tools else {
        return;
    };
    let task_aliases = task_cf.map(|cf| cf.backend_aliases()).unwrap_or_default();
    let matches = |names: &BTreeSet<String>, ba: &BackendArg| {
        tool_enabled_for_backend_in(Some(config), Some(names), &BTreeSet::new(), ba)
            || names
                .iter()
                .filter_map(|name| task_aliases.get(name))
                .any(|backend| {
                    BackendArg::from(backend.as_str()).full_without_opts() == ba.full_without_opts()
                })
    };
    // A name the toolset does not have, such as `shellcheck` for a tool `[tools]` lists as
    // `aqua:koalaman/shellcheck`, would leave the tool out without a word. The toolset is
    // what the settings and the platform left of the config's tools, so the message names
    // those causes too.
    for name in enable_tools {
        let names = BTreeSet::from([BackendArg::from(name.as_str()).short]);
        if !ts.versions.keys().any(|ba| matches(&names, ba)) {
            warn_once!(
                "task {}: enable_tools names {name}, which matches none of the tools it could \
                 run with: check that [tools] lists it under that name, and that the \
                 enable_tools and disable_tools settings and this platform leave it in",
                task.name
            );
        }
    }
    let names = enable_tools
        .iter()
        .map(|name| BackendArg::from(name.as_str()).short)
        .chain(tools.iter().map(|tool| tool.ba.short.clone()))
        .collect::<BTreeSet<_>>();
    ts.retain_tools(|ba| matches(&names, ba));
}
