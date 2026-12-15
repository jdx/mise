//! A task's `enable_tools`: the tools of its config it runs with. The others are left out of
//! the toolset the task runs with, so they are neither on its `PATH` nor in its cache key.

use std::collections::BTreeSet;

use crate::args::{BackendArg, ToolArg};
use crate::config::Config;
use crate::task::Task;
use crate::toolset::{Toolset, tool_enabled_for_backend_in};

/// Leaves out of `ts` the tools `task`'s `enable_tools` does not name. The tools the run asks
/// for by name stay: the task's own `tools` (a `matrix` cell's among them) and `--tool`, both
/// in `tools`. Names match as `enable_tools` names do in settings, aliases included.
pub(crate) fn apply(config: &Config, task: &Task, tools: &[ToolArg], ts: &mut Toolset) {
    let Some(enable_tools) = &task.enable_tools else {
        return;
    };
    let matches = |names: &BTreeSet<String>, ba: &BackendArg| {
        tool_enabled_for_backend_in(Some(config), Some(names), &BTreeSet::new(), ba)
    };
    // A name the toolset does not have, such as `shellcheck` for a tool `[tools]` lists as
    // `aqua:koalaman/shellcheck`, would leave the tool out without a word.
    for name in enable_tools {
        let names = BTreeSet::from([BackendArg::from(name.as_str()).short]);
        if !ts.versions.keys().any(|ba| matches(&names, ba)) {
            warn_once!(
                "task {}: enable_tools names {name}, which is not one of the tools of its \
                 config; name it as [tools] does",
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
