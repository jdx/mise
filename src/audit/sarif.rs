//! A [`Report`] as a SARIF 2.1.0 log, the format GitHub code scanning takes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use eyre::Result;
use indexmap::IndexMap;
use itertools::Itertools;
use serde_json::{Value, json};
use url::Url;

use crate::args::BackendArg;
use crate::audit::{Finding, Report, Severity};
use crate::toolset::ToolSource;

/// The directory result paths are relative to: the root of the git repository
/// holding the current directory, or else the current directory.
pub fn source_root() -> Result<PathBuf> {
    let cwd = std::env::current_dir()?;
    let root = cwd.ancestors().find(|dir| dir.join(".git").exists());
    Ok(root.unwrap_or(&cwd).to_path_buf())
}

/// The log for `report`, with paths relative to `root`.
pub fn log(report: &Report, root: &Path) -> Value {
    let mut rules: IndexMap<&str, Value> = IndexMap::new();
    let mut results = vec![];
    let mut notifications = vec![];
    let mut files = HashMap::new();
    for finding in &report.findings {
        let Some(path) = finding.source.path() else {
            // A result needs a location, and code scanning rejects a whole
            // upload over one without.
            let text = format!("{} No file asks for this version.", message(finding));
            warn!("not a SARIF result: {text}");
            notifications.push(notification("warning", text));
            continue;
        };
        let text = files
            .entry(path)
            .or_insert_with(|| std::fs::read_to_string(path).unwrap_or_default());
        let line = source_line(&finding.source, text, &finding.requested, &finding.version);
        let rule = rules.entry(&finding.id).or_insert_with(|| rule(finding));
        let level = rule["defaultConfiguration"]["level"].clone();
        let index = rules.get_index_of(finding.id.as_str());
        results.push(json!({
            "ruleId": finding.id,
            "ruleIndex": index,
            "level": level,
            "message": { "text": message(finding) },
            "locations": [{
                "physicalLocation": {
                    "artifactLocation": artifact_location(path, root),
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

/// The line, counted from 1, of the file `text` where `source` asks for
/// `tool`. The first line when there is no telling.
fn source_line(source: &ToolSource, text: &str, tool: &BackendArg, version: &str) -> usize {
    let line = match source {
        ToolSource::MiseToml(_) => mise_toml_line(text, tool),
        ToolSource::ToolVersions(_) => text.lines().position(|line| {
            line.split_whitespace()
                .next()
                .is_some_and(|name| !name.starts_with('#') && BackendArg::from(name) == *tool)
        }),
        // Each kind has its own syntax. Most spell the version out.
        ToolSource::IdiomaticVersionFile(_) => text.lines().position(|line| line.contains(version)),
        _ => None,
    };
    line.map_or(1, |line| line + 1)
}

/// The index of the line naming `tool` under `[tools]`.
fn mise_toml_line(text: &str, tool: &BackendArg) -> Option<usize> {
    let doc = toml_edit::Document::parse(text).ok()?;
    let tools = doc.get("tools")?.as_table_like()?;
    let (name, _) = tools
        .iter()
        .find(|(name, _)| BackendArg::from(*name) == *tool)?;
    let (key, item) = tools.get_key_value(name)?;
    let start = key.span().or_else(|| item.span())?.start;
    Some(text.get(..start)?.matches('\n').count())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn line(source: ToolSource, text: &str, tool: &str) -> usize {
        source_line(&source, text, &BackendArg::from(tool), "20.0.0")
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
        let source = ToolSource::IdiomaticVersionFile(".nvmrc".into());
        assert_eq!(line(source, "# pinned\n20.0.0\n", "node"), 2);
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
