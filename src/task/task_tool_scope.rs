//! A task's `enable_tools`: the tools of its config it runs with. The others are left out of
//! the toolset the task runs with, so they are neither on its `PATH` nor in its cache key.

use std::collections::BTreeSet;

use indexmap::IndexMap;

use crate::args::{BackendArg, ToolArg};
use crate::config::Config;
use crate::task::Task;
use crate::toolset::{Toolset, tool_enabled_for_backend_in};

/// Leaves out of `ts` the tools `task`'s `enable_tools` does not name. The tools the run asks
/// for by name stay: the task's own `tools` (a `matrix` cell's among them) and `--tool`, both
/// in `tools`. Names match as `enable_tools` names do in settings, aliases included: those of
/// the current config and `task_aliases`, those of the config hierarchy a monorepo task's
/// toolset is built from, which the current config does not hold.
pub(crate) fn apply(
    config: &Config,
    task: &Task,
    task_aliases: &IndexMap<String, String>,
    tools: &[ToolArg],
    ts: &mut Toolset,
) {
    let Some(enable_tools) = &task.enable_tools else {
        return;
    };
    // Whether `name` selects `ba`: by the name `[tools]` gives it, or through an alias. An alias
    // of the task's hierarchy decides alone, as it is the one the task's own config sees; the
    // current config's aliases apply only to names the hierarchy does not alias. A name is
    // looked up as the setting looks it up, by its short form (`core:node` as `node`).
    let selects = |name: &str, ba: &BackendArg| {
        let short = BackendArg::from(name).short;
        match task_aliases.get(&short).or_else(|| task_aliases.get(name)) {
            Some(backend) => {
                short == ba.short
                    || BackendArg::from(backend.as_str()).full_without_opts()
                        == ba.full_without_opts()
            }
            None => {
                let names = BTreeSet::from([short]);
                tool_enabled_for_backend_in(Some(config), Some(&names), &BTreeSet::new(), ba)
            }
        }
    };
    // A name the toolset does not have, such as `shellcheck` for a tool `[tools]` lists as
    // `aqua:koalaman/shellcheck`, would leave the tool out without a word. The toolset is
    // what the settings left of the config's tools, and a tool whose requests are all for
    // other platforms is in it but not on the PATH, so the message names those causes too.
    for name in enable_tools {
        let found = ts.versions.iter().any(|(ba, tvl)| {
            selects(name, ba) && tvl.requests.iter().any(|request| request.is_os_supported())
        });
        if !found {
            warn_once!(
                "task {}: enable_tools names {name}, which matches none of the tools it could \
                 run with: check that [tools] lists it under that name, and that the \
                 enable_tools and disable_tools settings and this platform leave it in",
                task.name
            );
        }
    }
    // The tools the run names itself are kept as they are, not through an alias: a config
    // request the alias also names is a different entry of the toolset, and would put the
    // config's version into the task's key.
    let own = tools
        .iter()
        .map(|tool| tool.ba.short.as_str())
        .collect::<BTreeSet<_>>();
    ts.retain_tools(|ba| {
        enable_tools.iter().any(|name| selects(name, ba)) || own.contains(ba.short.as_str())
    });
}
