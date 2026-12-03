//! A [`Report`] as a SARIF 2.1.0 log, the format GitHub code scanning takes.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use eyre::Result;
use indexmap::IndexMap;
use itertools::Itertools;
use serde_json::{Value, json};
use toml_edit::Item;
use url::Url;

use crate::args::BackendArg;
use crate::audit::{Finding, Report, Severity};
use crate::daemons::presets;
use crate::file;
use crate::toolset::ToolSource;

/// The directory result paths are relative to: the root of the git repository
/// holding the current directory, or else the current directory.
pub fn source_root() -> Result<PathBuf> {
    let cwd = std::env::current_dir()?;
    let root = cwd.ancestors().find(|dir| dir.join(".git").exists());
    Ok(root.unwrap_or(&cwd).to_path_buf())
}

/// A file a config includes, as it was read.
pub struct Include {
    pub path: PathBuf,
    /// A remote include is a cached copy, which is no file of the repository.
    pub remote: bool,
}

/// The log for `report`, with paths relative to `root`. `includes` has the
/// files each config includes, the one that wins first.
pub fn log(report: &Report, root: &Path, includes: &HashMap<PathBuf, Vec<Include>>) -> Value {
    let mut rules: IndexMap<String, Value> = IndexMap::new();
    let mut results = vec![];
    let mut notifications = vec![];
    let mut files = Files::default();
    let mut located = HashSet::new();
    let root = file::desymlink_path(root);
    // One result for each source that asks for the finding's version.
    let asked = report
        .findings
        .iter()
        .flat_map(|f| askers(f).map(move |asker| (f, asker)));
    for (finding, asker) in asked {
        let Some(path) = asker.0.path() else {
            // A result needs a location, and code scanning rejects a whole
            // upload over one without.
            let text = format!("{} No file asks for this version.", message(finding));
            warn!("not a SARIF result: {text}");
            notifications.push(notification("warning", text));
            continue;
        };
        let (path, line) = location(finding, asker, path, includes, &mut files);
        // Projects that include the same file ask for the version on the same line.
        // Code scanning has one alert for that line, so the log has one result.
        let path = file::desymlink_path(&path);
        if !located.insert((
            &finding.id,
            &finding.tool,
            &finding.version,
            path.clone(),
            line,
        )) {
            continue;
        }
        let rule = rules
            .entry(finding.id.clone())
            .or_insert_with(|| rule(finding));
        let level = rule["defaultConfiguration"]["level"].clone();
        let index = rules.get_index_of(finding.id.as_str());
        results.push(json!({
            "ruleId": finding.id,
            "ruleIndex": index,
            "level": level,
            "message": { "text": message(finding) },
            "locations": [{
                "physicalLocation": {
                    // Code scanning shows nothing on a symlink.
                    "artifactLocation": artifact_location(&path, &root),
                    "region": { "startLine": line },
                },
            }],
            "properties": {
                "tool": finding.tool,
                "version": finding.version,
                "aliases": finding.aliases,
                "fixed": finding.fixed,
            },
        }));
    }
    notifications.extend(report.unchecked.iter().map(|u| {
        notification(
            "note",
            format!(
                "not checked, no known advisory source: {}@{}",
                u.tool, u.version
            ),
        )
    }));
    json!({
        "$schema": "https://json.schemastore.org/sarif-2.1.0.json",
        "version": "2.1.0",
        "runs": [{
            "tool": {
                "driver": {
                    "name": "mise audit",
                    "informationUri": "https://mise.jdx.dev/cli/audit.html",
                    "version": env!("CARGO_PKG_VERSION"),
                    "rules": rules.into_values().collect_vec(),
                },
            },
            "invocations": [{
                "executionSuccessful": true,
                "toolExecutionNotifications": notifications,
            }],
            "results": results,
        }],
    })
}

/// A source that asks for a version, the tool as it names it and the version as
/// it asks for it.
type Asker<'a> = (&'a ToolSource, &'a BackendArg, &'a str);

/// The text of each file read so far, empty for one that cannot be read.
#[derive(Default)]
struct Files(HashMap<PathBuf, String>);

impl Files {
    fn text(&mut self, path: &Path) -> &str {
        self.0
            .entry(path.to_path_buf())
            .or_insert_with(|| std::fs::read_to_string(path).unwrap_or_default())
    }
}

/// The file and line, counted from 1, where the asker asks for the finding's
/// tool. A tool that a `mise.toml` gets from a file it includes is found in that
/// file, since that is where a bump is made. One that comes from a remote
/// include, which has no file in the repository, is reported at the `include`.
fn location(
    finding: &Finding,
    asker: Asker,
    path: &Path,
    includes: &HashMap<PathBuf, Vec<Include>>,
    files: &mut Files,
) -> (PathBuf, usize) {
    let (source, tool, _) = asker;
    if let ToolSource::MiseToml(_) = source {
        let text = files.text(path);
        if let Some(line) = mise_toml_line(text, tool) {
            return (path.to_path_buf(), line + 1);
        }
        let include_line = key_line(text, "include");
        // The first include that sets the tool is the one in effect, so a remote
        // one ends the search too.
        let winner = includes
            .get(path)
            .into_iter()
            .flatten()
            .find_map(|include| {
                mise_toml_line(files.text(&include.path), tool).map(|line| (include, line))
            });
        return match winner {
            Some((include, line)) if !include.remote => (include.path.clone(), line + 1),
            _ => (path.to_path_buf(), include_line.map_or(1, |line| line + 1)),
        };
    }
    (
        path.to_path_buf(),
        source_line(finding, asker, files.text(path)),
    )
}

fn askers(finding: &Finding) -> impl Iterator<Item = Asker<'_>> {
    let first = (
        &finding.source,
        &*finding.requested,
        finding.requested_version.as_str(),
    );
    let others = finding.also_asked_by.iter();
    std::iter::once(first)
        .chain(others.map(|a| (&a.source, &*a.requested, a.requested_version.as_str())))
}

fn notification(level: &str, text: String) -> Value {
    json!({ "level": level, "message": { "text": text } })
}

fn message(finding: &Finding) -> String {
    let Finding {
        tool,
        version,
        id,
        summary,
        fixed,
        ..
    } = finding;
    let mut message = format!("{tool} {version} is affected by {id}");
    if !summary.is_empty() {
        message = format!("{message}: {}", summary.trim_end_matches('.'));
    }
    message.push('.');
    if !fixed.is_empty() {
        message = format!("{message} Fixed in {}.", fixed.join(", "));
    }
    message
}

/// The advisory, which every result for it shares.
fn rule(finding: &Finding) -> Value {
    let summary = if finding.summary.is_empty() {
        &finding.id
    } else {
        &finding.summary
    };
    let level = match finding.severity {
        Some(Severity::Critical | Severity::High) => "error",
        Some(Severity::Medium) | None => "warning",
        Some(Severity::Low) => "note",
    };
    let mut properties = json!({ "tags": ["security", "vulnerability"] });
    // GitHub ranks security alerts by this score. An advisory rated without a
    // CVSS vector gets one in the middle of its rating's range.
    let score = finding.cvss.as_ref().map(|c| c.score).or_else(|| {
        finding.severity.map(|s| match s {
            Severity::Critical => 9.5,
            Severity::High => 8.0,
            Severity::Medium => 5.5,
            Severity::Low => 2.0,
        })
    });
    if let Some(score) = score {
        properties["security-severity"] = json!(format!("{score:.1}"));
    }
    json!({
        "id": finding.id,
        "shortDescription": { "text": summary },
        "fullDescription": { "text": summary },
        "helpUri": finding.url,
        "help": {
            "text": format!("{summary}\n{}", finding.url),
            "markdown": format!("{summary}\n\n[{}]({})", finding.id, finding.url),
        },
        "defaultConfiguration": { "level": level },
        "properties": properties,
    })
}

/// `path` relative to `root`, or as a `file:` URI when it is outside it.
fn artifact_location(path: &Path, root: &Path) -> Value {
    let url = Url::from_file_path(path).ok();
    let relative = path
        .starts_with(root)
        .then(|| {
            Url::from_directory_path(root)
                .ok()?
                .make_relative(url.as_ref()?)
        })
        .flatten();
    match (relative, url) {
        (Some(uri), _) => json!({ "uri": uri, "uriBaseId": "%SRCROOT%" }),
        (None, Some(url)) => json!({ "uri": url.as_str() }),
        (None, None) => json!({ "uri": path.to_string_lossy() }),
    }
}

/// The line, counted from 1, of the file `text` where the asker asks for the
/// finding's tool. The first line when there is no telling.
fn source_line(finding: &Finding, (source, tool, requested_version): Asker, text: &str) -> usize {
    let line = match source {
        ToolSource::MiseToml(_) => mise_toml_line(text, tool),
        ToolSource::MiseTomlDaemon(_) => daemon_line(text, tool),
        ToolSource::ToolVersions(_) => text.lines().position(|line| {
            line.split_whitespace()
                .next()
                .is_some_and(|name| !name.starts_with('#') && BackendArg::from(name) == *tool)
        }),
        ToolSource::IdiomaticVersionFile(path)
            if path
                .file_name()
                .is_some_and(|name| name == "go.mod" || name == "go.work") =>
        {
            go_directive_line(text)
        }
        ToolSource::IdiomaticVersionFile(_) => {
            idiomatic_line(text, &[requested_version, &finding.version])
        }
        _ => None,
    };
    line.map_or(1, |line| line + 1)
}

/// The index of the line of a `go.mod` or `go.work` that names the toolchain:
/// `toolchain`, or else `go`. Other lines, such as a requirement, can spell the
/// same version.
fn go_directive_line(text: &str) -> Option<usize> {
    ["toolchain", "go"].into_iter().find_map(|directive| {
        text.lines()
            .position(|line| line.split_whitespace().next() == Some(directive))
    })
}

/// The index of the line of a version file that pins the version. Each kind of
/// file has its own syntax, so this looks for the first line spelling out one
/// of `versions`, the one asked for first, and else takes the first line that
/// is not blank or a comment: `lts/iron` is not spelled as mise names it.
fn idiomatic_line(text: &str, versions: &[&str]) -> Option<usize> {
    let lines = || {
        text.lines().enumerate().filter(|(_, line)| {
            let line = line.trim_start();
            !(line.is_empty() || line.starts_with('#') || line.starts_with("//"))
        })
    };
    versions
        .iter()
        .find_map(|version| lines().find(|(_, line)| spells(line, version)))
        .or_else(|| lines().next())
        .map(|(index, _)| index)
}

/// Whether `line` has `version` other than as part of another number, as `20`
/// is part of `1.20` and of `200`.
fn spells(line: &str, version: &str) -> bool {
    !version.is_empty()
        && line.match_indices(version).any(|(start, found)| {
            let before = line[..start].chars().next_back();
            let after = line[start + found.len()..].chars().next();
            !before.is_some_and(|c| c.is_ascii_digit() || c == '.')
                && !after.is_some_and(|c| c.is_ascii_digit())
        })
}

/// The index of the line naming `tool` under `[tools]`.
fn mise_toml_line(text: &str, tool: &BackendArg) -> Option<usize> {
    entry_line(text, "tools", |name, _| BackendArg::from(name) == *tool)
}

/// The index of the line declaring a daemon under `[daemons]` that runs `tool`.
fn daemon_line(text: &str, tool: &BackendArg) -> Option<usize> {
    entry_line(text, "daemons", |name, item| {
        daemon_tool(name, item).is_some_and(|t| BackendArg::from(t.as_str()) == *tool)
    })
}

/// The tool a daemon declaration asks for. Only a preset daemon has one, and
/// the short form `postgres = "18"` is the preset of that name.
fn daemon_tool(name: &str, item: &Item) -> Option<String> {
    let Some(table) = item.as_table_like() else {
        return presets::default_tool(name).ok();
    };
    let string = |key| table.get(key).and_then(Item::as_str);
    let preset = string("preset")?;
    match string("tool") {
        Some(tool) => Some(tool.to_string()),
        None => presets::default_tool(preset).ok(),
    }
}

/// The index of the line of the first entry of the table `section` that
/// `matches` its name and value.
fn entry_line(text: &str, section: &str, matches: impl Fn(&str, &Item) -> bool) -> Option<usize> {
    let doc = toml_edit::Document::parse(text).ok()?;
    let table = doc.get(section)?.as_table_like()?;
    let (name, _) = table.iter().find(|(name, item)| matches(name, item))?;
    let (key, item) = table.get_key_value(name)?;
    let start = key.span().or_else(|| item.span())?.start;
    Some(text.get(..start)?.matches('\n').count())
}

/// The index of the line of the top-level key `key`.
fn key_line(text: &str, key: &str) -> Option<usize> {
    let doc = toml_edit::Document::parse(text).ok()?;
    let (key, item) = doc.as_table().get_key_value(key)?;
    let start = key.span().or_else(|| item.span())?.start;
    Some(text.get(..start)?.matches('\n').count())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn finding(id: &str, tool: &str, source: ToolSource) -> Finding {
        let ba = std::sync::Arc::new(BackendArg::from(tool));
        Finding {
            also_asked_by: vec![],
            ba: ba.clone(),
            tool: tool.to_string(),
            version: "20.0.0".to_string(),
            id: id.to_string(),
            aliases: vec![],
            severity: None,
            cvss: None,
            summary: String::new(),
            fixed: vec![],
            url: format!("https://osv.dev/vulnerability/{id}"),
            source,
            requested: ba,
            requested_version: "20.0.0".to_string(),
        }
    }

    fn line(source: ToolSource, text: &str, tool: &str) -> usize {
        {
            let finding = finding("X", tool, source);
            source_line(&finding, askers(&finding).next().unwrap(), text)
        }
    }

    #[test]
    fn mise_toml_lines() {
        let text = r#"[env]
node = "not a tool"

[tools]
go = "1.22.0"
"npm:lodash" = ["4.17.15"]

[tools.node]
version = "20.0.0"
"#;
        let source = || ToolSource::MiseToml("mise.toml".into());
        assert_eq!(line(source(), text, "go"), 5);
        assert_eq!(line(source(), text, "npm:lodash"), 6);
        assert_eq!(line(source(), text, "node"), 8);
        assert_eq!(line(source(), text, "python"), 1);
        assert_eq!(line(source(), "tools = { go = '1' }", "go"), 1);
    }

    #[test]
    fn other_file_lines() {
        let source = ToolSource::ToolVersions(".tool-versions".into());
        assert_eq!(line(source, "# go\ngo 1.22.0\nnode 20.0.0\n", "node"), 3);
    }

    #[test]
    fn daemon_lines() {
        let text = r#"[daemons]
redis = "8"

[daemons.api]
run = "serve"

[daemons.db]
preset = "postgres"
version = "18"

[daemons.other]
preset = "postgres"
version = "18"
tool = "conda:postgresql"
"#;
        let source = || ToolSource::MiseTomlDaemon("mise.toml".into());
        let tool = |preset| presets::default_tool(preset).unwrap();
        assert_eq!(line(source(), text, &tool("redis")), 2);
        assert_eq!(line(source(), text, &tool("postgres")), 7);
        assert_eq!(line(source(), text, "conda:postgresql"), 11);
        assert_eq!(line(source(), text, "python"), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_config_is_reported_at_its_target() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("shared")).unwrap();
        std::fs::write(
            root.path().join("shared/mise.toml"),
            "[tools]\nnode = \"20\"\n",
        )
        .unwrap();
        let link = root.path().join("mise.toml");
        std::os::unix::fs::symlink("shared/mise.toml", &link).unwrap();
        let report = Report {
            findings: vec![finding("A", "node", ToolSource::MiseToml(link))],
            ..Default::default()
        };
        let location =
            log(&report, root.path(), &HashMap::new())["runs"][0]["results"][0]["locations"][0]["physicalLocation"]
                .clone();
        assert_eq!(location["artifactLocation"]["uri"], "shared/mise.toml");
        assert_eq!(location["region"]["startLine"], 2);
    }

    #[test]
    fn a_tool_from_an_include_is_reported_where_the_include_sets_it() {
        let root = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| {
            let path = root.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            path
        };
        let shared = write("toolsets/node.toml", "# shared\n[tools]\nnode = \"20\"\n");
        let lower = write("toolsets/old.toml", "[tools]\nnode = \"18\"\ngo = \"1\"\n");
        let a = write(
            "a/mise.toml",
            "include = [\"../toolsets/old.toml\", \"../toolsets/node.toml\"]\n",
        );
        let b = write(
            "b/mise.toml",
            "include = [\"../toolsets/node.toml\"]\n\n[tools]\nzig = \"0.13\"\n",
        );
        let remote = write(
            "c/mise.toml",
            "# shared tools\ninclude = [\"git::x\"]\n\n[tools]\nzig = \"0.13\"\n",
        );
        // The cached copy of a remote include.
        let cached = write("cache/fragment.toml", "[tools]\nnode = \"20\"\n");
        let local = |path: &PathBuf| Include {
            path: path.clone(),
            remote: false,
        };
        let fragment = Include {
            path: cached,
            remote: true,
        };
        let includes = HashMap::from([
            (a.clone(), vec![local(&shared), local(&lower)]),
            (b.clone(), vec![local(&shared)]),
            (remote.clone(), vec![fragment, local(&shared)]),
        ]);
        let mut node = finding("A", "node", ToolSource::MiseToml(a.clone()));
        node.also_asked_by = [b, remote.clone()]
            .into_iter()
            .map(|path| crate::audit::Asked {
                source: ToolSource::MiseToml(path),
                requested: node.requested.clone(),
                requested_version: node.requested_version.clone(),
            })
            .collect();
        let go = finding("B", "go", ToolSource::MiseToml(a));
        let report = Report {
            findings: vec![node, go],
            ..Default::default()
        };
        let log = log(&report, root.path(), &includes);
        let locations = log["runs"][0]["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                let location = &r["locations"][0]["physicalLocation"];
                format!(
                    "{} {}:{}",
                    r["ruleId"].as_str().unwrap(),
                    location["artifactLocation"]["uri"].as_str().unwrap(),
                    location["region"]["startLine"]
                )
            })
            .collect_vec();
        // Both projects get node from the same line, which is one result. A
        // remote include has no file to point at, also when it overrides a
        // local one.
        assert_eq!(
            locations,
            vec![
                "A toolsets/node.toml:3",
                "A c/mise.toml:2",
                "B toolsets/old.toml:3",
            ]
        );
    }

    #[test]
    fn tools_on_one_line_each_have_a_result() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("mise.toml");
        std::fs::write(&path, "tools = { node = \"20\", go = \"20\" }\n").unwrap();
        let file = || ToolSource::MiseToml(path.clone());
        let report = Report {
            findings: vec![finding("A", "node", file()), finding("A", "go", file())],
            ..Default::default()
        };
        let log = log(&report, root.path(), &HashMap::new());
        assert_eq!(log["runs"][0]["results"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn go_mod_lines() {
        let source = || ToolSource::IdiomaticVersionFile("go.mod".into());
        let text = "module example.com/app\nrequire example.com/lib v20.0.0\ngo 20.0.0\n";
        assert_eq!(line(source(), text, "go"), 3);
        let text = "go 1.20\n\ntoolchain go20.0.0\n";
        assert_eq!(line(source(), text, "go"), 3);
    }

    #[test]
    fn idiomatic_file_lines() {
        let line = |text, asked: &str, resolved| idiomatic_line(text, &[asked, resolved]);
        assert_eq!(line("# pinned\n20.0.0\n", "20.0.0", "20.0.0"), Some(1));
        // A fuzzy pin is not spelled as the version it resolves to.
        assert_eq!(line("# node 20\nv20\n", "20", "20.18.1"), Some(1));
        assert_eq!(line("1.20\n200\n20\n", "20", "20.18.1"), Some(2));
        assert_eq!(
            line("# pinned\n\nlts/iron\n", "lts-iron", "20.18.1"),
            Some(2)
        );
        assert_eq!(line("// c\ngo 1.22.0\n", "1.22.0", "1.22.0"), Some(1));
        assert_eq!(line("# nothing\n", "20", "20.18.1"), None);
    }

    #[test]
    fn a_whole_log() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("mise.toml");
        std::fs::write(&path, "[tools]\nnode = \"20\"\ngo = \"1\"\n").unwrap();
        let file = || ToolSource::MiseToml(path.clone());
        let mut scored = finding("A", "node", file());
        scored.severity = Some(Severity::High);
        scored.cvss = crate::audit::Cvss::new("CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:H/A:H");
        scored.summary = "Bad thing.".to_string();
        scored.fixed = vec!["20.1.0".to_string(), "21.0.0".to_string()];
        let mut rated = finding("B", "node", file());
        rated.severity = Some(Severity::Low);
        let unrated = finding("C", "node", file());
        // The same advisory for another tool shares the rule.
        let mut again = finding("A", "go", file());
        again.severity = Some(Severity::High);
        let argument = finding("D", "node", ToolSource::Argument);
        let report = Report {
            findings: vec![scored, rated, argument, unrated, again],
            unchecked: vec![crate::audit::Unchecked {
                ba: std::sync::Arc::new(BackendArg::from("zig")),
                tool: "zig".to_string(),
                version: "0.13.0".to_string(),
                source: file(),
            }],
            ..Default::default()
        };

        let log = log(&report, root.path(), &HashMap::new());
        let run = &log["runs"][0];
        let rules = run["tool"]["driver"]["rules"].as_array().unwrap();
        let rule = |r: &Value| {
            json!([
                r["id"],
                r["defaultConfiguration"]["level"],
                r["properties"]["security-severity"],
                r["shortDescription"]["text"],
            ])
        };
        assert_eq!(
            rules.iter().map(rule).collect_vec(),
            vec![
                json!(["A", "error", "9.8", "Bad thing."]),
                json!(["B", "note", "2.0", "B"]),
                json!(["C", "warning", null, "C"]),
            ]
        );
        let results = run["results"].as_array().unwrap();
        let result = |r: &Value| {
            let location = &r["locations"][0]["physicalLocation"];
            json!([
                r["ruleId"],
                r["ruleIndex"],
                r["level"],
                location["artifactLocation"]["uri"],
                location["region"]["startLine"],
            ])
        };
        assert_eq!(
            results.iter().map(result).collect_vec(),
            vec![
                json!(["A", 0, "error", "mise.toml", 2]),
                json!(["B", 1, "note", "mise.toml", 2]),
                json!(["C", 2, "warning", "mise.toml", 2]),
                json!(["A", 0, "error", "mise.toml", 3]),
            ]
        );
        assert_eq!(
            results[0]["message"]["text"],
            "node 20.0.0 is affected by A: Bad thing. Fixed in 20.1.0, 21.0.0."
        );
        assert_eq!(
            run["invocations"],
            json!([{
                "executionSuccessful": true,
                "toolExecutionNotifications": [
                    {
                        "level": "warning",
                        "message": { "text": "node 20.0.0 is affected by D. No file asks for this version." },
                    },
                    {
                        "level": "note",
                        "message": { "text": "not checked, no known advisory source: zig@0.13.0" },
                    },
                ],
            }])
        );
    }

    #[cfg(unix)]
    #[test]
    fn paths_are_relative_to_the_root() {
        let root = Path::new("/repo");
        assert_eq!(
            artifact_location(Path::new("/repo/a dir/mise.toml"), root),
            json!({ "uri": "a%20dir/mise.toml", "uriBaseId": "%SRCROOT%" })
        );
        assert_eq!(
            artifact_location(Path::new("/home/u/config.toml"), root),
            json!({ "uri": "file:///home/u/config.toml" })
        );
    }
}
