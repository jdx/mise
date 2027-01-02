//! The config that mise refuses to act on unless `experimental = true`.
//!
//! Each [`Experimental`] below is used twice: the schema labels a key with it
//! (`#[schemars(transform = experimental::SECRETS.labels())]`, or [`Experimental::label`] where
//! the schema is written by hand), and the code that acts on that key names it in its check
//! (`Settings::ensure_experimental(experimental::SECRETS.what)` or
//! `Settings::experimental_enabled(&experimental::SECRETS)`). The tests at the end of this file
//! fail when one of the two is missing, and when a description says "experimental" on its own.
//!
//! The `[settings]` schema takes its labels from `settings.toml`, not from here.
//!
//! Every experimental feature has a version to revisit it by: a field of its constant, or an
//! entry of [`OTHERS`] where it has none. A test in mise fails once mise reaches that version,
//! so that someone decides whether the feature graduates, goes away or stays experimental.

use schemars::Schema;
use schemars::transform::Transform;

/// What the schema puts in front of the description of an experimental key.
pub const LABEL: &str = "[experimental]";

/// Config that needs `experimental = true`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Experimental {
    /// The name of the constant, which is how the checks refer to it.
    pub name: &'static str,
    /// What `Settings::ensure_experimental` says is experimental.
    pub what: &'static str,
    /// The mise version to revisit it by.
    pub revisit: &'static str,
}

macro_rules! experimental {
    ($($(#[$doc:meta])* $name:ident = $what:literal, revisit $revisit:literal;)*) => {
        $(
            $(#[$doc])*
            pub const $name: Experimental = Experimental {
                name: stringify!($name),
                what: $what,
                revisit: $revisit,
            };
        )*

        /// Every experimental part of the config.
        pub const ALL: &[Experimental] = &[$($name),*];
    };
}

experimental! {
    /// `age` values in `[env]` and `[vars]`.
    AGE = "age encryption", revisit "2027.3.0";
    /// `[bootstrap.settings]`.
    BOOTSTRAP_SETTINGS = "bootstrap settings plugins", revisit "2027.12.0";
    /// `version` on a `[bootstrap.plugins]` entry.
    PLUGIN_VERSIONS = "versioned bootstrap plugins", revisit "2027.12.0";
    /// `plugin:service` entries of `[bootstrap.services]`.
    SERVICE_PLUGINS = "service plugins", revisit "2028.1.0";
    /// `[conf.d]` in miserc files.
    GIT_CONF_D = "Git conf.d folders", revisit "2027.12.0";
    /// `[completions]`.
    COMPLETIONS = "declared completions", revisit "2027.12.0";
    /// `[daemons]`, `[daemon_providers]`, `[daemons_settings]`, `[daemon_groups]` and a task's
    /// `daemons`.
    DAEMONS = "mise daemons", revisit "2027.12.0";
    /// `[deps]`.
    DEPS = "deps", revisit "2027.3.0";
    /// `workflow`, `branch` and `artifact_version_regex` on a `github:` tool.
    GITHUB_WORKFLOW_ARTIFACTS = "installing workflow artifacts", revisit "2027.12.0";
    /// `[packages]` and a task's `packages`.
    PACKAGES = "native packages", revisit "2027.12.0";
    /// `[oci]`.
    OCI = "mise oci build", revisit "2027.6.0";
    /// `[secrets]` and a task's `secrets`.
    SECRETS = "mise secrets", revisit "2027.12.0";
    /// `[skills]`.
    SKILLS = "declared skills", revisit "2027.12.0";
    /// Tools of the `nix:` backend and `[flake]`.
    NIX = "the nix backend", revisit "2027.12.0";
    /// Tools of the `spinel:` backend.
    SPINEL = "the spinel backend", revisit "2027.12.0";
    /// `shim = "static"` on a tool.
    STATIC_SHIMS = "static shims", revisit "2027.12.0";
    /// A task's `cache` and `[task_config].cache`.
    TASK_CACHE = "task artifact caching", revisit "2027.6.0";
    /// A task's `shard` and `mise run --shard`.
    TASK_SHARD = "task sharding", revisit "2027.12.0";
    /// A task's `retry` and `mise run --retry`.
    TASK_RETRY = "task retries", revisit "2027.12.0";
    /// `[task_config].global_env` and `global_pass_through_env`.
    TASK_GLOBAL_ENV = "global task environment configuration", revisit "2027.6.0";
    /// `[task_config].global_inputs` and `input_groups`.
    TASK_INPUT_GROUPS = "task input groups", revisit "2027.6.0";
    /// A task's `matrix` and `mise run --matrix`.
    TASK_MATRIX = "task matrix runs", revisit "2027.12.0";
    /// A task's `pass_through_env`.
    TASK_PASS_THROUGH_ENV = "task environment pass-through", revisit "2027.6.0";
    /// `[upgrade_prs]`.
    UPGRADE_PRS = "upgrade pull request groups", revisit "2027.12.0";
}

/// The experimental features with no constant above, since the config schema has no key of
/// their own, with the mise version to revisit each by.
pub const OTHERS: &[(&str, &str)] = &[
    ("OpenTelemetry export", "2027.12.0"),
    ("built-in task shell", "2027.12.0"),
    ("environment cache", "2027.6.0"),
    ("identity install layout", "2027.12.0"),
    ("install verification", "2027.12.0"),
    ("project dependency upgrades", "2027.12.0"),
    ("remote task execution", "2027.12.0"),
    ("remote task sources", "2027.3.0"),
    ("task plan", "2027.12.0"),
    ("upgrade pull requests", "2027.12.0"),
];

/// Every experimental feature, by the name of its constant or its entry in [`OTHERS`], and
/// the mise version to revisit it by.
pub fn revisits() -> impl Iterator<Item = (&'static str, &'static str)> {
    ALL.iter()
        .map(|feature| (feature.name, feature.revisit))
        .chain(OTHERS.iter().copied())
}

impl Experimental {
    /// `description` with the experimental label in front.
    pub fn label(&self, description: &str) -> String {
        #[cfg(test)]
        tests::LABELLED.lock().unwrap().insert(self.name);
        format!("{LABEL} {description}")
    }

    /// Labels the description a doc comment gave the schema.
    pub fn labels(self) -> impl Transform {
        move |schema: &mut Schema| {
            let description = schema
                .get("description")
                .and_then(|description| description.as_str())
                .unwrap_or_else(|| panic!("{} labels a schema without a description", self.name));
            let labelled = self.label(description);
            schema.insert("description".to_string(), labelled.into());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::Path;
    use std::sync::Mutex;

    use serde_json::Value;

    use super::*;

    const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

    /// The names of the constants that labelled a description in this process.
    pub(super) static LABELLED: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());

    /// What `ensure_experimental` is called with for something the config schema has no key
    /// for, why, and the feature of [`revisits`] it belongs to. A check that is not named here
    /// has to use a constant of this module.
    const NOT_IN_THE_SCHEMA: &[(&str, &str, &str)] = &[
        (
            "OpenTelemetry export",
            "the `otel` settings",
            "OpenTelemetry export",
        ),
        (
            "the built-in task shell",
            "`mise` as a task's `shell`, a value of a key that is not experimental otherwise",
            "built-in task shell",
        ),
        ("daemon presets", "`mise daemons init`", "DAEMONS"),
        (
            "install verification",
            "the `verify_installs` setting and `mise install --verify`",
            "install verification",
        ),
        (
            "loading task `{}` from a `git::` file",
            "one form of a task's `file`, which is not experimental otherwise",
            "remote task sources",
        ),
        (
            "mise installs",
            "the `mise installs` command",
            "identity install layout",
        ),
        ("mise oci push", "the `mise oci push` command", "OCI"),
        ("mise oci run", "the `mise oci run` command", "OCI"),
        (
            "project dependency upgrades",
            "`mise deps upgrade` and `mise upgrade --deps`",
            "project dependency upgrades",
        ),
        (
            "mise tasks plan",
            "the `mise tasks plan` command",
            "task plan",
        ),
        (
            "remote task execution",
            "the `--on` flag of `mise run`",
            "remote task execution",
        ),
        (
            "mise upgrade --pr",
            "the `--pr` flag of `mise upgrade`",
            "upgrade pull requests",
        ),
    ];

    /// The settings `settings.toml` labels experimental, by the start of their name, and the
    /// feature of [`revisits`] they belong to.
    const SETTINGS: &[(&str, &str)] = &[
        ("env_cache", "environment cache"),
        ("install_layout", "identity install layout"),
        ("oci.", "OCI"),
        ("otel.", "OpenTelemetry export"),
        ("task.cache", "TASK_CACHE"),
        ("upgrade.pr_forge", "upgrade pull requests"),
        ("verify_installs", "install verification"),
    ];

    /// The names of the settings in `table`, below `prefix`, labelled experimental.
    fn experimental_settings(table: &toml::Table, prefix: &str, out: &mut Vec<String>) {
        for (key, value) in table {
            let Some(value) = value.as_table() else {
                continue;
            };
            let name = format!("{prefix}{key}");
            match value.get("description").and_then(|d| d.as_str()) {
                Some(description) if description.starts_with(LABEL) => out.push(name),
                Some(_) => {}
                None => experimental_settings(value, &format!("{name}."), out),
            }
        }
    }

    fn render() -> Vec<(&'static str, Value)> {
        let settings = std::fs::read_to_string(format!("{ROOT}/settings.toml")).unwrap();
        crate::schema::render(&settings)
    }

    /// Every Rust source file of mise and its crates, except this one and vendored plugins.
    fn sources() -> Vec<(String, String)> {
        fn walk(dir: &Path, out: &mut Vec<(String, String)>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    if !path.ends_with("embedded-plugins") {
                        walk(&path, out);
                    }
                } else if path.extension().is_some_and(|ext| ext == "rs")
                    && !path.ends_with("mise-config/src/experimental.rs")
                {
                    let text = std::fs::read_to_string(&path).unwrap();
                    out.push((path.display().to_string(), text));
                }
            }
        }
        let mut out = vec![];
        walk(Path::new(&format!("{ROOT}/src")), &mut out);
        for entry in std::fs::read_dir(format!("{ROOT}/crates")).unwrap() {
            let src = entry.unwrap().path().join("src");
            if src.is_dir() {
                walk(&src, &mut out);
            }
        }
        assert!(out.len() > 100, "found only {} source files", out.len());
        out
    }

    /// Whether `text` holds `name` as a whole identifier after `experimental::`.
    fn refers_to(text: &str, name: &str) -> bool {
        let needle = format!("experimental::{name}");
        text.match_indices(&needle).any(|(at, _)| {
            !text[at + needle.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        })
    }

    fn descriptions<'a>(value: &'a Value, pointer: String, out: &mut Vec<(String, &'a str)>) {
        match value {
            Value::Object(object) => {
                for (key, value) in object {
                    let at = format!("{pointer}/{key}");
                    match value {
                        Value::String(text) if key == "description" => out.push((at, text)),
                        _ => descriptions(value, at, out),
                    }
                }
            }
            Value::Array(items) => {
                for (i, item) in items.iter().enumerate() {
                    descriptions(item, format!("{pointer}/{i}"), out);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn every_constant_labels_the_schema_and_names_a_check() {
        render();
        let labelled = LABELLED.lock().unwrap().clone();
        let sources = sources();
        for feature in ALL {
            assert!(
                labelled.contains(feature.name),
                "experimental::{} labels nothing in the schema: mise checks for it, so label \
                 the key it gates with `#[schemars(transform = experimental::{}.labels())]`",
                feature.name,
                feature.name
            );
            let checked = sources.iter().any(|(path, text)| {
                !path.contains("/mise-config/src/")
                    && (text.contains("ensure_experimental(")
                        || text.contains("experimental_enabled("))
                    && refers_to(text, feature.name)
            });
            assert!(
                checked,
                "experimental::{} labels the schema but no check names it: pass it to \
                 `Settings::ensure_experimental` or `Settings::experimental_enabled` where mise \
                 acts on that config, or remove the label",
                feature.name
            );
        }
    }

    #[test]
    fn only_the_constants_label_the_schema() {
        for (path, schema) in render() {
            let mut found = vec![];
            descriptions(&schema, String::new(), &mut found);
            for (pointer, description) in found {
                // `[settings]` and `miserc.json` are labelled from `settings.toml`.
                if pointer.starts_with("/$defs/settings/") || path.ends_with("miserc.json") {
                    continue;
                }
                let rest = description
                    .strip_prefix(LABEL)
                    .unwrap_or(description)
                    .to_lowercase();
                assert!(
                    !rest.contains("experimental"),
                    "{path}: {pointer} says \"experimental\" in its own words; label it with \
                     a constant of `mise_config::experimental` instead: {description:?}"
                );
            }
        }
        // A label typed by hand reads the same in the schema as one a constant added,
        // whether it sits in a doc comment or in a description passed to `json_schema!`,
        // so the sources are checked where they are written.
        for (path, text) in sources() {
            if !path.contains("/mise-config/src/") {
                continue;
            }
            let typed = hand_typed_labels(&text);
            assert!(
                typed.is_empty(),
                "{path}: lines {typed:?} hold the label; label the key with a constant of \
                 `mise_config::experimental` instead"
            );
        }
    }

    /// The 1-based lines of a source file that spell the label out.
    fn hand_typed_labels(text: &str) -> Vec<usize> {
        text.lines()
            .enumerate()
            .filter(|(_, line)| line.contains(LABEL))
            .map(|(i, _)| i + 1)
            .collect()
    }

    #[test]
    fn a_hand_typed_label_is_found_wherever_it_is_written() {
        let label = LABEL;
        let source = format!(
            "/// {label} in a doc comment\n\
             pub field: String,\n\
             json_schema!({{ \"description\": \"{label} in a schema literal\" }})\n\
             #[schemars(description = \"{label} in an attribute\")]\n"
        );
        assert_eq!(hand_typed_labels(&source), [1, 3, 4]);
        assert_eq!(hand_typed_labels("/// an experimental idea\n"), [0usize; 0]);
    }

    #[test]
    fn every_other_check_is_listed() {
        let mut unknown = BTreeSet::new();
        let mut seen = BTreeSet::new();
        for (path, text) in sources() {
            for (at, call) in text.match_indices("ensure_experimental(") {
                let rest = &text[at + call.len()..];
                // The definition, not a call.
                if rest.starts_with("&self") {
                    continue;
                }
                let argument = rest
                    .trim_start()
                    .trim_start_matches("&format!(")
                    .trim_start();
                if let Some(literal) = argument.strip_prefix('"') {
                    let literal = &literal[..literal.find('"').unwrap()];
                    seen.insert(literal.to_string());
                    if !NOT_IN_THE_SCHEMA.iter().any(|(what, ..)| *what == literal) {
                        unknown.insert(format!("{path}: {literal:?}"));
                    }
                } else if !ALL.iter().any(|feature| {
                    argument
                        .strip_prefix("experimental::")
                        .or_else(|| argument.strip_prefix("mise_config::experimental::"))
                        .or_else(|| argument.strip_prefix("crate::experimental::"))
                        .is_some_and(|rest| rest.starts_with(&format!("{}.what", feature.name)))
                }) {
                    let shown = argument.lines().next().unwrap_or_default();
                    unknown.insert(format!("{path}: {shown}"));
                }
            }
        }
        assert!(
            unknown.is_empty(),
            "these `ensure_experimental` calls name neither a constant of \
             `mise_config::experimental` (for config the schema describes) nor an entry of \
             NOT_IN_THE_SCHEMA (for everything else):\n{}",
            unknown.into_iter().collect::<Vec<_>>().join("\n")
        );
        for (what, ..) in NOT_IN_THE_SCHEMA {
            assert!(
                seen.contains(*what),
                "NOT_IN_THE_SCHEMA lists {what:?}, which no `ensure_experimental` call uses"
            );
        }
    }

    #[test]
    fn every_experimental_feature_has_a_version_to_revisit_it_by() {
        for (name, revisit) in revisits() {
            let parts: Vec<_> = revisit.split('.').collect();
            assert!(
                parts.len() == 3 && parts.iter().all(|part| part.parse::<u32>().is_ok()),
                "{name}: {revisit:?} is not a mise version"
            );
        }
        let settings = std::fs::read_to_string(format!("{ROOT}/settings.toml")).unwrap();
        let mut experimental = vec![];
        experimental_settings(&toml::from_str(&settings).unwrap(), "", &mut experimental);
        for setting in &experimental {
            assert!(
                SETTINGS.iter().any(|(start, _)| setting.starts_with(start)),
                "the setting {setting} is experimental: add it to SETTINGS with the feature \
                 it belongs to, which needs a version to revisit it by"
            );
        }
        for (start, _) in SETTINGS {
            assert!(
                experimental
                    .iter()
                    .any(|setting| setting.starts_with(start)),
                "SETTINGS lists {start:?}, which starts no experimental setting"
            );
        }
        let used: BTreeSet<_> = NOT_IN_THE_SCHEMA
            .iter()
            .map(|(.., feature)| *feature)
            .chain(SETTINGS.iter().map(|(_, feature)| *feature))
            .collect();
        for feature in &used {
            assert!(
                revisits().any(|(name, _)| name == *feature),
                "{feature:?} has no version to revisit it by: it is neither a constant nor in OTHERS"
            );
        }
        for (name, _) in OTHERS {
            assert!(
                used.contains(name),
                "OTHERS lists {name:?}, which no check or setting belongs to"
            );
        }
    }
}
