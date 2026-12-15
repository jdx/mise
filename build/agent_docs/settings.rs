//! What a page's `<Settings />` shows, written as Markdown from `settings.toml`.
//! The site renders the same entries in the browser with
//! `docs/components/settings.vue`, whose rules these follow.

use toml::{Table, Value};

pub(crate) struct Settings {
    items: Vec<Item>,
}

enum Item {
    Setting(Setting),
    Group { key: String, settings: Vec<Setting> },
}

impl Item {
    fn key(&self) -> &str {
        match self {
            Item::Setting(s) => &s.key,
            Item::Group { key, .. } => key,
        }
    }
}

struct Setting {
    key: String,
    props: Table,
}

/// The attributes of a `<Settings />` tag.
#[derive(Default)]
pub(crate) struct Attrs {
    pub(crate) child: Option<String>,
    pub(crate) prefix: Option<String>,
    pub(crate) keys: Option<Vec<String>>,
    pub(crate) level: usize,
    pub(crate) index: bool,
    pub(crate) intro: Option<bool>,
}

impl Settings {
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let doc: Table = text.parse().map_err(|e| format!("settings.toml: {e}"))?;
        let mut items = vec![];
        for (key, value) in &doc {
            let Some(props) = value.as_table() else {
                continue;
            };
            if hidden(props) {
                continue;
            }
            if props.contains_key("type") {
                items.push(Item::Setting(Setting {
                    key: key.clone(),
                    props: props.clone(),
                }));
            } else {
                let mut settings = vec![];
                collect(props, key, &mut settings);
                settings.sort_by(|a, b| a.key.cmp(&b.key));
                if !settings.is_empty() {
                    items.push(Item::Group {
                        key: key.clone(),
                        settings,
                    });
                }
            }
        }
        items.sort_by(|a, b| a.key().cmp(b.key()));
        Ok(Self { items })
    }

    /// The Markdown for one `<Settings />`, in the syntax of a docs page.
    pub(crate) fn render(&self, attrs: &Attrs) -> Result<String, String> {
        let level = attrs.level.clamp(2, 5);
        let wanted: Option<Vec<String>> = attrs.keys.as_ref().map(|keys| {
            keys.iter()
                .map(|k| match &attrs.child {
                    Some(child) if !k.starts_with(&format!("{child}.")) => format!("{child}.{k}"),
                    _ => k.clone(),
                })
                .collect()
        });
        let keep = |s: &&Setting| wanted.as_ref().is_none_or(|w| w.contains(&s.key));

        // (heading, settings below it, their heading level)
        let mut sections: Vec<(Option<&str>, Vec<&Setting>, usize)> = vec![];
        for item in &self.items {
            let key = item.key();
            let selected = match (&attrs.child, &attrs.prefix) {
                (Some(child), _) => matches!(item, Item::Group { .. }) && key == child,
                (None, Some(p)) => {
                    key == p
                        || key.starts_with(&format!("{p}_"))
                        || key.starts_with(&format!("{p}."))
                }
                (None, None) => true,
            };
            if !selected {
                continue;
            }
            match item {
                Item::Setting(s) => {
                    if keep(&s) {
                        sections.push((None, vec![s], level));
                    }
                }
                Item::Group { settings, .. } => {
                    let settings: Vec<&Setting> = settings.iter().filter(keep).collect();
                    if settings.is_empty() {
                        continue;
                    }
                    let bare = attrs.child.is_some() || attrs.prefix.as_deref() == Some(key);
                    if bare {
                        sections.push((None, settings, level));
                    } else {
                        sections.push((Some(key), settings, level + 1));
                    }
                }
            }
        }
        let shown: Vec<&Setting> = sections.iter().flat_map(|(_, s, _)| s.clone()).collect();
        if let Some(missing) = wanted
            .iter()
            .flatten()
            .find(|k| !shown.iter().any(|s| &s.key == *k))
        {
            return Err(format!("<Settings keys> matches no setting: {missing}"));
        }
        if shown.is_empty() {
            return Err("<Settings> matches no settings".to_string());
        }

        let mut out = vec![];
        if attrs
            .intro
            .unwrap_or(attrs.child.is_some() || attrs.prefix.is_some())
        {
            let narrowed = if shown.iter().any(|s| !s.restrictions().is_empty()) {
                " A \"Set in\" line under a setting narrows where it takes effect."
            } else {
                ""
            };
            out.push(format!(
                "Set these under `[settings]` in a config file, with \
                 [`mise settings set`](/cli/settings/set.html), or with a setting's \
                 environment variable where it has one.{narrowed} See \
                 [which value wins](/configuration/settings.html#which-value-wins) \
                 when a setting is set in more than one place."
            ));
        }
        let groups: Vec<String> = sections
            .iter()
            .filter_map(|(heading, ..)| heading.map(|h| format!("[`{h}`](#{h})")))
            .collect();
        if attrs.index && !groups.is_empty() {
            out.push(format!("Groups: {}", groups.join(", ")));
        }
        for (heading, settings, level) in &sections {
            if let Some(heading) = heading {
                // the id is the key, as on the site, so that links to it hold
                out.push(format!(
                    "{} `{heading}` {{#{heading}}}",
                    "#".repeat(level - 1)
                ));
            }
            for setting in settings {
                out.push(setting.render(*level));
            }
        }
        Ok(out.join("\n\n"))
    }
}

fn hidden(props: &Table) -> bool {
    props.get("hide").and_then(Value::as_bool) == Some(true)
}

fn collect(node: &Table, path: &str, into: &mut Vec<Setting>) {
    for (key, value) in node {
        let Some(props) = value.as_table() else {
            continue;
        };
        if hidden(props) {
            continue;
        }
        let key = format!("{path}.{key}");
        if props.contains_key("type") {
            into.push(Setting {
                key,
                props: props.clone(),
            });
        } else {
            collect(props, &key, into);
        }
    }
}

impl Setting {
    fn text(&self, key: &str) -> Option<&str> {
        self.props.get(key).and_then(Value::as_str)
    }

    fn flag(&self, key: &str) -> bool {
        self.props.get(key).and_then(Value::as_bool) == Some(true)
    }

    /// Where the setting may be set, when that is narrower than everywhere:
    /// the badge and the "Set in" text.
    fn restrictions(&self) -> Vec<(&'static str, String)> {
        let env = self.text("env");
        let mut out = vec![];
        if self.flag("global_only") {
            out.push((
                "global only",
                format!(
                    "global or system config{}. Ignored, with a warning, in project config. \
                     See [global-only settings](/configuration/settings.html#global-only-settings).",
                    env.map(|e| format!(", or `{e}`")).unwrap_or_default()
                ),
            ));
        }
        if self.flag("rc") {
            out.push((
                "miserc",
                format!(
                    "a [`.miserc.toml`](/configuration.html#miserc) file{}. mise reads it before \
                     config files load, so `[settings]` in `mise.toml` has no effect. See \
                     [settings read before config files](/configuration/settings.html#early-initialization).",
                    env.map(|e| format!(" or `{e}`")).unwrap_or_default()
                ),
            ));
        }
        if self.flag("env_only") {
            out.push((
                "env only",
                format!(
                    "{} only. mise reads it before config files load and ignores it in any \
                     config file. See \
                     [environment-only settings](/configuration/settings.html#environment-only-settings).",
                    env.map(|e| format!("`{e}`"))
                        .unwrap_or_else(|| "the environment variable".to_string())
                ),
            ));
        }
        out
    }

    fn default(&self) -> String {
        let ty = self.text("type").unwrap_or_default();
        if let Some(docs) = self.props.get("default_docs") {
            let text = match docs {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            // Prose is Markdown already; a single value is shown as TOML.
            if text.contains(['`', ' ', '\n', '\t']) {
                return text;
            }
            return if matches!(ty, "Bool" | "Integer") {
                format!("`{text}`")
            } else {
                format!("`{}`", toml_literal(&Value::String(text)))
            };
        }
        match self.props.get("default") {
            Some(value) => format!("`{}`", toml_literal(value)),
            None if ty == "Bool" && !self.flag("optional") => "`false`".to_string(),
            None => "unset".to_string(),
        }
    }

    fn render(&self, level: usize) -> String {
        let description = self.text("description").unwrap_or_default();
        let experimental = description.starts_with("[experimental]");
        let lead = description
            .trim_start_matches("[experimental]")
            .trim_start_matches("[deprecated]")
            .trim();
        let deprecated = self.text("deprecated");
        let restrictions = self.restrictions();

        let mut heading = format!("{} `{}`", "#".repeat(level), self.key);
        if deprecated.is_some() {
            heading.push_str(" (deprecated)");
        }
        if experimental {
            heading.push_str(" (experimental)");
        }
        for (badge, _) in &restrictions {
            heading.push_str(&format!(" ({badge})"));
        }
        heading.push_str(&format!(" {{#{}}}", self.key));

        let ty = self.text("type").unwrap_or_default();
        let mut facts = vec![match type_hint(ty) {
            Some(hint) => format!("- Type: `{}` ({hint})", type_label(ty)),
            None => format!("- Type: `{}`", type_label(ty)),
        }];
        facts.push(format!("- Default: {}", self.default()));
        if let Some(env) = self.text("env") {
            facts.push(match self.text("parse_env").and_then(parse_env_label) {
                Some(how) => format!("- Environment variable: `{env}` ({how})"),
                None => format!("- Environment variable: `{env}`"),
            });
        }
        for (_, text) in &restrictions {
            facts.push(format!("- Set in: {text}"));
        }
        if let Some(deprecated) = deprecated {
            facts.push(format!("- Deprecated: {}", deprecated.trim()));
        }
        if let Some(choices) = self.props.get("enum").and_then(Value::as_array) {
            facts.push("- Choices:".to_string());
            for choice in choices {
                facts.push(match choice {
                    Value::Table(t) => {
                        let value = t.get("value").map(plain).unwrap_or_default();
                        match t.get("description").and_then(Value::as_str) {
                            Some(d) => format!("  - `{value}`: {}", d.trim()),
                            None => format!("  - `{value}`"),
                        }
                    }
                    other => format!("  - `{}`", plain(other)),
                });
            }
        }

        let mut parts = vec![heading];
        if !lead.is_empty() {
            parts.push(lead.to_string());
        }
        parts.push(facts.join("\n"));
        if let Some(docs) = self.text("docs") {
            parts.push(docs.trim().to_string());
        }
        parts.join("\n\n")
    }
}

fn type_label(ty: &str) -> &str {
    match ty {
        "String" => "string",
        "Path" => "path",
        "Url" => "URL",
        "Duration" => "duration",
        "Bool" => "boolean",
        "Integer" => "integer",
        "ListString" | "SetString" => "string[]",
        "ListPath" => "path[]",
        "IndexMap<String, String>" => "table",
        "BoolOrString" => "boolean | string",
        "BoolOrList" => "boolean | string[]",
        other => other,
    }
}

fn type_hint(ty: &str) -> Option<&'static str> {
    (ty == "Duration").then_some("for example `30s`, `10m`, `1h` or `7d`")
}

/// How a list setting's environment variable is split.
fn parse_env_label(parse_env: &str) -> Option<&'static str> {
    Some(match parse_env {
        "list_by_comma" | "set_by_comma" => "comma-separated",
        "list_by_colon" => "colon-separated",
        "list_by_os_path_separator" => "separated by `:` (`;` on Windows)",
        "parse_url_replacements" => "a JSON object",
        "parse_lock_pools" => "NAME=SLOTS pairs separated by commas, or a JSON object",
        _ => return None,
    })
}

/// A value without the quotes of a string.
fn plain(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// A key as TOML takes it: bare where it can be, quoted where a dot or a
/// space would otherwise make it something else.
fn toml_key(key: &str) -> String {
    let bare = !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
    if bare {
        key.to_string()
    } else {
        toml_literal(&Value::String(key.to_string()))
    }
}

/// A default as it would be written in TOML: `"30s"`, `8`, `["a", "b"]`.
fn toml_literal(value: &Value) -> String {
    match value {
        Value::String(s) => {
            let mut out = String::from('"');
            for c in s.chars() {
                match c {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\t' => out.push_str("\\t"),
                    c => out.push(c),
                }
            }
            out.push('"');
            out
        }
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(toml_literal).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Table(table) if table.is_empty() => "{}".to_string(),
        Value::Table(table) => {
            // Sorted: the order a table keeps its keys in depends on how the
            // toml crate was built, and the skill and the site must agree.
            let mut entries: Vec<String> = table
                .iter()
                .map(|(k, v)| format!("{} = {}", toml_key(k), toml_literal(v)))
                .collect();
            entries.sort();
            format!("{{ {} }}", entries.join(", "))
        }
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOML: &str = r#"
[jobs]
default = 8
description = "How many jobs to run at once."
env = "MISE_JOBS"
type = "Integer"

[secret]
hide = true
type = "String"

[yes]
description = "Answer yes to prompts."
env = "MISE_YES"
global_only = true
type = "Bool"

[node.mirror_url]
description = "[experimental] Where to download node from."
docs = "See [node](/lang/node.html)."
env = "MISE_NODE_MIRROR_URL"
optional = true
type = "Url"

[node.flavor]
default_docs = "glibc"
deprecated = "Use `node.mirror_url`."
enum = ["glibc", { value = "musl", description = "For Alpine." }]
type = "String"

[node.timeout]
default = "30s"
parse_env = "list_by_comma"
env = "MISE_NODE_TIMEOUT"
type = "Duration"
"#;

    fn settings() -> Settings {
        Settings::parse(TOML).unwrap()
    }

    #[test]
    fn a_group_is_written_without_its_heading() {
        let md = settings()
            .render(&Attrs {
                child: Some("node".into()),
                level: 3,
                ..Default::default()
            })
            .unwrap();
        assert!(md.starts_with("Set these under `[settings]`"), "{md}");
        assert!(!md.contains("\"Set in\""), "{md}");
        assert!(md.contains(
            "### `node.flavor` (deprecated) {#node.flavor}\n\n- Type: `string`\n- Default: `\"glibc\"`\n- Deprecated: Use `node.mirror_url`.\n- Choices:\n  - `glibc`\n  - `musl`: For Alpine."
        ), "{md}");
        assert!(md.contains(
            "### `node.mirror_url` (experimental) {#node.mirror_url}\n\nWhere to download node from.\n\n- Type: `URL`\n- Default: unset\n- Environment variable: `MISE_NODE_MIRROR_URL`\n\nSee [node](/lang/node.html)."
        ), "{md}");
        assert!(md.contains(
            "- Type: `duration` (for example `30s`, `10m`, `1h` or `7d`)\n- Default: `\"30s\"`\n- Environment variable: `MISE_NODE_TIMEOUT` (comma-separated)"
        ), "{md}");
        assert!(!md.contains("jobs"), "{md}");
    }

    #[test]
    fn every_setting_is_written_under_its_group() {
        let md = settings()
            .render(&Attrs {
                level: 3,
                index: true,
                ..Default::default()
            })
            .unwrap();
        assert!(
            md.starts_with("Groups: [`node`](#node)\n\n### `jobs` {#jobs}\n\nHow many jobs"),
            "{md}"
        );
        assert!(
            md.contains("\n\n### `node` {#node}\n\n#### `node.flavor`"),
            "{md}"
        );
        assert!(md.contains(
            "### `yes` (global only) {#yes}\n\nAnswer yes to prompts.\n\n- Type: `boolean`\n- Default: `false`\n- Environment variable: `MISE_YES`\n- Set in: global or system config, or `MISE_YES`."
        ), "{md}");
        assert!(!md.contains("secret"), "{md}");
    }

    #[test]
    fn a_table_default_keeps_a_key_that_needs_quotes() {
        let value: Value = toml::from_str("d = { plain = 1, \"a.b\" = \"x\" }").unwrap();
        let literal = toml_literal(&value["d"]);
        assert_eq!(literal, "{ \"a.b\" = \"x\", plain = 1 }");
        let back: Value = toml::from_str(&format!("d = {literal}")).unwrap();
        assert_eq!(back, value);
    }

    #[test]
    fn keys_limit_the_settings_and_must_exist() {
        let attrs = |keys: &[&str]| Attrs {
            child: Some("node".into()),
            keys: Some(keys.iter().map(|k| k.to_string()).collect()),
            level: 3,
            ..Default::default()
        };
        let md = settings().render(&attrs(&["flavor"])).unwrap();
        assert!(
            md.contains("`node.flavor`") && !md.contains("### `node.timeout`"),
            "{md}"
        );
        let err = settings().render(&attrs(&["nope"])).unwrap_err();
        assert_eq!(err, "<Settings keys> matches no setting: node.nope");
        let err = settings()
            .render(&Attrs {
                child: Some("ruby".into()),
                level: 3,
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(err, "<Settings> matches no settings");
    }
}
