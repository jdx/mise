//! Tools whose request in mise.toml changed after this run read or wrote it.
//!
//! The config lock is released before the lockfile is written, since resolving, relinking and
//! locking other platforms can take long and can run the user's scripts. So another command can
//! change mise.toml in between and lock what it asked for, and this run must not replace that
//! with the older version. Every command saves the config first and updates the lockfile after,
//! so while this run holds the lockfile's guard, one of two things is true for each tool: the
//! config still has the request this run knows, and whoever changes it updates the lockfile
//! later, or it has another one, and the command that wrote it updates the lockfile.

use crate::args::BackendArg;
use crate::config::{Config, config_file};
use crate::file::{self, display_path};
use crate::toolset::{ToolSource, ToolVersion};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Of the `tools` that `lockfile_path` locks, those to leave to the command that changed their
/// request. Call this under the guard of that lockfile.
pub(super) fn superseded_tools(
    config: &Config,
    tools: &HashMap<ToolSource, HashMap<String, Vec<ToolVersion>>>,
    lockfile_path: &Path,
) -> HashSet<(ToolSource, String)> {
    let mut superseded = HashSet::new();
    for (source, tools) in tools {
        // .tool-versions is never locked, and mise writes no other version file.
        let ToolSource::MiseToml(path) = source else {
            continue;
        };
        if super::lockfile_path_for_tool_source(config, source)
            .is_none_or(|(path, _)| path != lockfile_path)
        {
            continue;
        }
        let loaded = config.config_files.get(path).and_then(|cf| cf.dump().ok());
        let known = [loaded, config_file::last_saved(path)];
        let now = file::read_config_to_string_if_exists(path)
            .ok()
            .map(Option::unwrap_or_default);
        for short in tools.keys() {
            if known
                .iter()
                .flatten()
                .any(|known| changed(known, now.as_deref(), short))
            {
                debug!(
                    "not locking {short}: its request in {} changed meanwhile",
                    display_path(path)
                );
                superseded.insert((source.clone(), short.clone()));
            }
        }
    }
    superseded
}

/// Whether the request for `short` is not the same in both mise.toml texts. If the file can't
/// be read `now`, nothing says what it asks for.
fn changed(known: &str, now: Option<&str>, short: &str) -> bool {
    let Some(now) = now else {
        return true;
    };
    if known == now {
        return false;
    }
    match (request(known, short), request(now, short)) {
        (Some(known), Some(now)) => known != now,
        _ => true,
    }
}

/// What `text` requests for `short`, as written: rendering templates could run the user's
/// commands under the guard. `None` if it is no valid config.
fn request(text: &str, short: &str) -> Option<Option<toml::Value>> {
    let mut doc = text.parse::<toml::Table>().ok()?;
    match doc.remove("tools") {
        None => Some(None),
        Some(toml::Value::Table(tools)) => Some(
            tools
                .into_iter()
                .find(|(name, _)| name.parse::<BackendArg>().is_ok_and(|ba| ba.short == short))
                .map(|(_, request)| request),
        ),
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_another_request_for_the_tool_is_a_change() {
        let known = "[tools]\nnode = '20'\ntiny = \"1\"\n";
        let changed = |now, short| changed(known, Some(now), short);
        // Layout, comments, another name of the tool or another tool.
        let same = "# note\n[tools]\ntiny = '2' # two\nnodejs = \"20\"\n[env]\nA = '1'\n";
        assert!(!changed(known, "node"));
        assert!(!changed(same, "node"));
        assert!(changed(same, "tiny"));
        // Neither has it, as for one that another key declares.
        assert!(!changed(same, "dummy"));
        assert!(changed(
            "[tools]\nnode = {version = '20', a = '1'}\n",
            "node"
        ));
        assert!(changed("", "node"));
        assert!(changed("[tools\n", "node"));
        assert!(super::changed(known, None, "node"));
    }
}
