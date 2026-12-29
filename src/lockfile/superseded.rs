//! Tools whose request in a config file changed after this run read or wrote it.
//!
//! The config lock is released before the lockfile is written, since resolving, relinking and
//! locking other platforms can take long and can run the user's scripts. So another command can
//! change mise.toml in between and lock what it asked for, and this run must not replace that
//! with the older version. Every command saves the config first and updates the lockfile after,
//! so while this run holds the lockfile's guard, one of two things is true for each tool: the
//! config still has the request this run knows, and whoever changes it updates the lockfile
//! later, or it has another one, and the command that wrote it updates the lockfile.

use crate::args::BackendArg;
use crate::config::config_file::idiomatic_version::package_json;
use crate::config::{Config, Settings, config_file};
use crate::file::{self, display_path};
use crate::toolset::{ToolSource, ToolVersion};
use jdx_err::Result;
use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

/// A tool this run installed, whose request was another one when the config was loaded again.
struct Overtaken {
    source: ToolSource,
    short: String,
    /// The config that was loaded again.
    text: Arc<str>,
}

static OVERTAKEN: Mutex<Vec<Overtaken>> = Mutex::new(Vec::new());

/// Starts over after this run put the config files back as they were, as `mise upgrade --pr` does
/// between two groups. Otherwise what the first one wrote would look like another command's
/// change to the next, and an install that failed in the first would keep the next from updating
/// its lockfiles.
pub fn forget_config_changes() {
    OVERTAKEN.lock().unwrap().clear();
    config_file::forget_saved_texts();
    super::generate::forget_install_failure();
}

/// Loads the config again after `installed` were installed as `config` asks. An install can take
/// long, so this also notes which of them the file no longer asks for in the same way: compared
/// with the config loaded here, nothing would have changed.
pub async fn reload_config_after_install(
    config: &mut Arc<Config>,
    installed: &[ToolVersion],
) -> Result<()> {
    let before = config.clone();
    *config = Config::reset().await?;
    let settings = Settings::get();
    if !settings.lockfile_enabled() || settings.generate_lockfiles() {
        return Ok(());
    }
    let mut tools: HashMap<&ToolSource, Vec<&str>> = HashMap::new();
    for tv in installed {
        let shorts = tools.entry(tv.request.source()).or_default();
        shorts.push(&tv.ba().short);
    }
    for (source, shorts) in tools {
        let Some(path) = locked_config(source) else {
            continue;
        };
        let text = |config: &Arc<Config>| {
            let cf = config.config_files.get(path)?;
            cf.loaded_text().map(Arc::<str>::from)
        };
        let (Some(old), Some(new)) = (text(&before), text(config)) else {
            continue;
        };
        if old == new {
            continue;
        }
        let saved = config_file::last_saved(path);
        let (old, saved) = (Text::new(&old), saved.as_deref().map(Text::new));
        let now = Text::new(&new);
        for short in shorts {
            // This run can have changed it as well, as `mise upgrade --bump` does.
            let ours = (saved.as_ref()).is_some_and(|saved| !changed(source, saved, &now, short));
            if !ours && changed(source, &old, &now, short) {
                OVERTAKEN.lock().unwrap().push(Overtaken {
                    source: source.clone(),
                    short: short.to_string(),
                    text: new.clone(),
                });
            }
        }
    }
    Ok(())
}

/// Of the `tools` that `lockfile_path` locks, those to leave to the command that changed their
/// request. Call this under the guard of that lockfile.
pub(super) fn superseded_tools(
    config: &Config,
    tools: &HashMap<ToolSource, HashMap<String, Vec<ToolVersion>>>,
    lockfile_path: &Path,
) -> HashSet<(ToolSource, String)> {
    let mut superseded = HashSet::new();
    let overtaken = OVERTAKEN.lock().unwrap();
    for (source, tools) in tools {
        let Some(path) = locked_config(source) else {
            continue;
        };
        if super::lockfile_path_for_tool_source(config, source)
            .is_none_or(|(path, _)| path != lockfile_path)
        {
            continue;
        }
        let loaded = config.config_files.get(path);
        let saved = config_file::last_saved(path);
        let known = [loaded.and_then(|cf| cf.loaded_text()), saved.as_deref()];
        let known: Vec<_> = known.into_iter().flatten().map(Text::new).collect();
        let overtaken: Vec<_> = (overtaken.iter())
            .filter(|tool| tool.source == *source)
            .map(|tool| (tool.short.as_str(), Text::new(&tool.text)))
            .collect();
        let now = file::read_config_to_string_if_exists(path)
            .ok()
            .map(Option::unwrap_or_default);
        let now = now.as_deref().map(Text::new);
        for short in tools.keys() {
            // If the file can't be read, nothing says what it asks for.
            let is_superseded = now.as_ref().is_none_or(|now| {
                known.iter().any(|text| changed(source, text, now, short))
                    || (overtaken.iter())
                        .any(|(tool, text)| tool == short && !changed(source, text, now, short))
            });
            if is_superseded {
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

/// The config file of a `source` that can change while the tools it asks for are locked.
/// .tool-versions is never locked, and the file of a tool stub is not among the loaded ones.
fn locked_config(source: &ToolSource) -> Option<&Path> {
    match source {
        ToolSource::MiseToml(path)
        | ToolSource::MiseTomlDaemon(path)
        | ToolSource::IdiomaticVersionFile(path) => Some(path),
        _ => None,
    }
}

/// A config file's text, parsed at most once.
struct Text<'a> {
    text: &'a str,
    requests: OnceCell<Option<Requests>>,
}

impl<'a> Text<'a> {
    fn new(text: &'a str) -> Self {
        let requests = OnceCell::new();
        Self { text, requests }
    }

    fn requests(&self) -> Option<&Requests> {
        let requests = self.requests.get_or_init(|| Requests::parse(self.text));
        requests.as_ref()
    }
}

/// What a mise.toml requests, as written: rendering templates could run the user's commands
/// under the guard.
struct Requests {
    /// Every entry of a tool, with the options in its key: `"http:a[url=…]"`.
    tools: HashMap<String, Vec<(Option<String>, toml::Value)>>,
    /// What selects the tools of daemons.
    daemons: Vec<(String, String, toml::Table)>,
}

impl Requests {
    /// `None` if `text` is no valid config.
    fn parse(text: &str) -> Option<Self> {
        let mut doc = text.parse::<toml::Table>().ok()?;
        let mut tools: HashMap<_, Vec<_>> = HashMap::new();
        match doc.remove("tools") {
            None => {}
            Some(toml::Value::Table(table)) => {
                for (name, request) in table {
                    if let Ok(ba) = name.parse::<BackendArg>() {
                        let options = name.split_once('[').map(|(_, options)| options.to_string());
                        tools.entry(ba.short).or_default().push((options, request));
                    }
                }
            }
            Some(_) => return None,
        }
        let mut daemons = vec![];
        for section in ["daemons", "daemon_templates", "daemon_providers"] {
            let Some(toml::Value::Table(table)) = doc.remove(section) else {
                continue;
            };
            for (name, daemon) in table {
                let mut daemon = match daemon {
                    toml::Value::Table(daemon) => daemon,
                    // `postgres = "16"`
                    version @ toml::Value::String(_) => {
                        [("version".to_string(), version)].into_iter().collect()
                    }
                    _ => continue,
                };
                daemon.retain(|key, _| {
                    ["preset", "version", "tool", "extends", "provider"].contains(&key)
                });
                if !daemon.is_empty() {
                    daemons.push((section.to_string(), name, daemon));
                }
            }
        }
        Some(Self { tools, daemons })
    }
}

/// Whether the request of `source` for `short` is not the same in both texts of its file.
fn changed(source: &ToolSource, known: &Text, now: &Text, short: &str) -> bool {
    if known.text == now.text {
        return false;
    }
    if let ToolSource::IdiomaticVersionFile(path) = source {
        // Most of these files have nothing but versions.
        return !(package_json::is_package_json(path)
            && package_json::same_request(known.text, now.text, short));
    }
    let (Some(known), Some(now)) = (known.requests(), now.requests()) else {
        return true;
    };
    // A daemon's tool can come from a template and has the preset's name by default, so any other
    // selection counts. [tools] comes first where it has the tool too.
    known.tools.get(short) != now.tools.get(short)
        || (source.is_mise_toml_daemon() && known.daemons != now.daemons)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changed_in(file: &ToolSource, known: &str, now: &str, short: &str) -> bool {
        changed(file, &Text::new(known), &Text::new(now), short)
    }

    #[test]
    fn only_another_request_for_the_tool_is_a_change() {
        let known = "[tools]\nnode = '20'\ntiny = \"1\"\n";
        let source = ToolSource::MiseToml("mise.toml".into());
        let changed = |now, short| changed_in(&source, known, now, short);
        // Layout, comments, another name of the tool or another tool.
        let same = "# note\n[tools]\ntiny = '2' # two\nnodejs = \"20\"\n[env]\nA = '1'\n";
        assert!(!changed(known, "node"));
        assert!(!changed(same, "node"));
        assert!(changed(same, "tiny"));
        // Neither has it, as for one that an include declares.
        assert!(!changed(same, "dummy"));
        assert!(changed(
            "[tools]\nnode = {version = '20', a = '1'}\n",
            "node"
        ));
        assert!(changed("", "node"));
        assert!(changed("[tools\n", "node"));
        // Options in the key.
        let demo = |url| format!("[tools]\n\"http:demo[url={url},bin=demo]\" = '1'\n");
        let changed =
            |now: &str, short| changed_in(&source, &demo("https://example.com/a"), now, short);
        let same = format!("# note\n{}tiny = '1'\n", demo("https://example.com/a"));
        assert!(!changed(&same, "http:demo"));
        assert!(changed(&demo("https://example.com/b"), "http:demo"));
        assert!(changed("[tools]\n\"http:demo\" = '1'\n", "http:demo"));
    }

    #[test]
    fn a_daemon_asks_for_its_tool_with_more_than_one_key() {
        let known = "[daemons.db]\npreset = 'postgres'\nversion = '16'\nport = 1\n";
        let daemon = ToolSource::MiseTomlDaemon("mise.toml".into());
        let changed = |now| changed_in(&daemon, known, now, "postgres");
        assert!(!changed(
            "[daemons.db]\nversion = \"16\"\npreset = 'postgres'\nport = 2\n[daemons.web]\nrun = 'x'\n"
        ));
        assert!(changed(
            "[daemons.db]\npreset = 'postgres'\nversion = '17'\nport = 1\n"
        ));
        assert!(changed(
            "[daemons.db]\npreset = 'postgres'\nversion = '16'\ntool = 'aqua:a/b'\n"
        ));
        // `mise use postgres@17` takes the tool over.
        assert!(changed(&format!("{known}[tools]\npostgres = '17'\n")));
        // Only the version, for the preset of that name.
        let short = |version| format!("[daemons]\npostgres = '{version}'\n");
        assert!(changed_in(&daemon, &short("16"), &short("17"), "postgres"));
        let with_note = format!("# note\n{}", short("16"));
        assert!(!changed_in(&daemon, &short("16"), &with_note, "postgres"));
        // The version can be in a template.
        let template = |version| {
            format!(
                "[daemons.db]\nextends = 'pg'\n[daemon_templates.pg]\npreset = 'postgres'\nversion = '{version}'\n"
            )
        };
        assert!(changed_in(
            &daemon,
            &template("16"),
            &template("17"),
            "postgres"
        ));
        // The tools in [tools] have nothing to do with it.
        let tools = ToolSource::MiseToml("mise.toml".into());
        assert!(!changed_in(
            &tools,
            &template("16"),
            &template("17"),
            "node"
        ));
    }

    #[test]
    fn a_version_file_changes_with_its_text() {
        let source = ToolSource::IdiomaticVersionFile(".nvmrc".into());
        assert!(!changed_in(&source, "20\n", "20\n", "node"));
        assert!(changed_in(&source, "20\n", "22\n", "node"));
        let source = ToolSource::IdiomaticVersionFile("package.json".into());
        let known = r#"{"packageManager": "pnpm@9.0.0"}"#;
        let same = r#"{"dependencies": {"a": "1"}, "packageManager": "pnpm@9.0.0"}"#;
        assert!(!changed_in(&source, known, same, "pnpm"));
        let other = r#"{"packageManager": "pnpm@10.0.0"}"#;
        assert!(changed_in(&source, known, other, "pnpm"));
        assert!(changed_in(&source, known, "{", "pnpm"));
        // Another tool in the file still has the same version.
        let both = |pnpm| {
            format!(
                r#"{{"packageManager": "pnpm@{pnpm}", "devEngines": {{"runtime": {{"name": "node", "version": "20"}}}}}}"#
            )
        };
        assert!(!changed_in(
            &source,
            &both("9.0.0"),
            &both("10.0.0"),
            "node"
        ));
        assert!(changed_in(&source, &both("9.0.0"), &both("10.0.0"), "pnpm"));
    }
}
