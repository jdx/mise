//! `[completions]`: how mise completes each command.

use std::collections::BTreeMap;
use std::fmt::Formatter;

use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, de};

// The doc comments on these types are their descriptions in schema/mise.json, which editors show
// to users. Notes for Rust readers go in plain comments.

/// The shells mise registers a declared completion in, by the name `{shell}` stands for.
pub const SHELLS: &[&str] = &["bash", "zsh", "fish", "powershell"];

/// The command names of [`is_command_name`], for the schema.
pub(crate) const COMMAND_NAME_PATTERN: &str = r"^[A-Za-z0-9_][A-Za-z0-9_.+-]*$";

/// Whether `name` is a command mise can register a completion for: it is written into the
/// shell code activation prints, so it holds only letters, digits and `_ - . +`, and starts
/// with a letter, a digit or `_`.
pub fn is_command_name(name: &str) -> bool {
    name.bytes()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_')
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-.+".contains(&c))
}

// What `[completions]` says about one command. Deserialized by hand: `#[serde(untagged)]`
// reports only that no variant matched, which hides a mistyped key of the table form.
#[derive(Debug, Clone, PartialEq, Eq, JsonSchema)]
#[schemars(untagged, transform = crate::schema::one_of)]
pub enum CompletionDecl {
    /// command that prints the completion script, starting with one of the tool's own executables; mise runs it without a shell when the command is completed, and {shell} stands for bash, zsh, fish or powershell
    Command(#[schemars(length(min = 1), regex(pattern = r".*\S.*"))] String),
    /// false registers no completion for the command, not the one a parent config declares nor the one a packslip release ships
    Off(#[schemars(extend("const" = false))] bool),
    Detailed(CompletionOptions),
    File(CompletionFile),
    Files(CompletionFiles),
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CompletionOptions {
    /// command that prints the completion script, starting with one of the tool's own executables; mise runs it without a shell when the command is completed, and {shell} stands for bash, zsh, fish or powershell
    #[schemars(length(min = 1), regex(pattern = r".*\S.*"))]
    pub run: String,
    /// the shells the command prints a script for; every shell mise completes in when omitted
    #[serde(default)]
    #[schemars(length(min = 1), extend("uniqueItems" = true))]
    pub shells: Option<Vec<CompletionShell>>,
    /// environment variables set only for the command that prints the script, in which {shell} stands for the shell as in `run`; they replace a variable of the same name in the environment mise runs it in, apart from PATH, which mise sets
    #[serde(default)]
    #[schemars(extend(
        "propertyNames" = {"pattern": "^[^=\\u0000]+$", "not": {"pattern": "^[Pp][Aa][Tt][Hh]$"}},
        "additionalProperties" = {"type": "string", "pattern": "^[^\\u0000]*$"},
    ))]
    pub env: BTreeMap<String, String>,
    /// files the script depends on besides the executable, as paths or glob patterns relative to the config root: mise runs the command again when one is changed, added or removed (entries starting with `!` are excluded; use `\!` to escape a literal `!` prefix)
    #[serde(default)]
    pub sources: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CompletionFile {
    /// script relative to the resolved executable's directory inside the tool installation, or an absolute path in global config for a trusted script independent of tools. {shell} stands for bash, zsh, fish or powershell
    #[schemars(regex(pattern = r".*\S.*"))]
    pub file: String,
    /// shells to load the script in, all four when omitted
    #[schemars(length(min = 1), extend("uniqueItems" = true))]
    pub shells: Option<Vec<CompletionShell>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CompletionFiles {
    /// scripts by shell, each relative to the resolved executable's directory inside the tool installation or, in global config, an absolute path to a trusted script independent of tools
    #[schemars(with = "IndexMap<String, String>", extend("minProperties" = 1, "propertyNames" = {"enum": SHELLS}, "additionalProperties" = {"type":"string", "pattern":r".*\S.*"}))]
    pub files: IndexMap<CompletionShell, String>,
}

/// a shell mise registers completions in
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum CompletionShell {
    Bash,
    Zsh,
    Fish,
    Powershell,
}

impl CompletionShell {
    /// The name `{shell}` stands for, one of [`SHELLS`].
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::Zsh => "zsh",
            Self::Fish => "fish",
            Self::Powershell => "powershell",
        }
    }
}

impl CompletionDecl {
    /// The command line that prints the script, or `None` for files and disabled entries.
    pub fn run(&self) -> Option<&str> {
        match self {
            Self::Command(run) => Some(run),
            Self::Off(_) | Self::File(_) | Self::Files(_) => None,
            Self::Detailed(options) => Some(&options.run),
        }
    }

    /// The environment variables set for the command that prints the script, before
    /// `{shell}` is replaced in their values; `None` for the forms with no table.
    pub fn env(&self) -> Option<&BTreeMap<String, String>> {
        match self {
            Self::Detailed(options) => Some(&options.env),
            Self::Command(_) | Self::Off(_) | Self::File(_) | Self::Files(_) => None,
        }
    }

    /// The patterns of the files the script depends on besides the executable; empty for
    /// the forms with no table.
    pub fn sources(&self) -> &[String] {
        match self {
            Self::Detailed(options) => &options.sources,
            Self::Command(_) | Self::Off(_) | Self::File(_) | Self::Files(_) => &[],
        }
    }

    pub fn file(&self, shell: &str) -> Option<&str> {
        match self {
            Self::File(options) if self.covers(shell) => Some(&options.file),
            Self::Files(options) => options
                .files
                .iter()
                .find(|(key, _)| key.as_str() == shell)
                .map(|(_, path)| path.as_str()),
            _ => None,
        }
    }

    fn shells(&self) -> Option<&[CompletionShell]> {
        match self {
            Self::Detailed(options) => options.shells.as_deref(),
            Self::File(options) => options.shells.as_deref(),
            _ => None,
        }
    }

    /// Whether this entry applies in the given shell, including an explicit opt-out.
    pub fn covers(&self, shell: &str) -> bool {
        match self {
            Self::Files(options) => options.files.keys().any(|s| s.as_str() == shell),
            _ => self.shells().map_or_else(
                || SHELLS.contains(&shell),
                |shells| shells.iter().any(|s| s.as_str() == shell),
            ),
        }
    }
}

impl<'de> Deserialize<'de> for CompletionDecl {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DeclVisitor;

        impl<'de> de::Visitor<'de> for DeclVisitor {
            type Value = CompletionDecl;

            fn expecting(&self, formatter: &mut Formatter) -> std::fmt::Result {
                formatter.write_str("a command, false, or a table with `run`, `file` or `files`")
            }

            fn visit_str<E: de::Error>(self, run: &str) -> Result<Self::Value, E> {
                Ok(CompletionDecl::Command(run.to_string()))
            }

            fn visit_bool<E: de::Error>(self, on: bool) -> Result<Self::Value, E> {
                if on {
                    return Err(E::custom(
                        "true does not say how to complete the command: give the command that prints its completion script, or false to turn its completions off",
                    ));
                }
                Ok(CompletionDecl::Off(false))
            }

            fn visit_map<M: de::MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                let table = toml::Table::deserialize(de::value::MapAccessDeserializer::new(map))?;
                if table.contains_key("files") {
                    table.try_into().map(CompletionDecl::Files)
                } else if table.contains_key("file") {
                    table.try_into().map(CompletionDecl::File)
                } else {
                    table.try_into().map(CompletionDecl::Detailed)
                }
                .map_err(M::Error::custom)
            }
        }

        deserializer.deserialize_any(DeclVisitor)
    }
}

/// Reads `[completions]`, refusing what mise could not act on: a key that is not a command
/// name, a blank command, an empty list of shells, an environment variable no process can
/// be given, or `PATH`, which mise sets for the command itself.
pub fn deserialize_completions<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<IndexMap<String, CompletionDecl>, D::Error> {
    let completions = IndexMap::<String, CompletionDecl>::deserialize(deserializer)?;
    if let Some(name) = completions.keys().find(|name| !is_command_name(name)) {
        return Err(D::Error::custom(format!(
            "invalid command {name:?}: a completion is declared for the name of a command, which holds only letters, digits and `_ - . +`"
        )));
    }
    for (name, decl) in &completions {
        if decl.run().is_some_and(|run| run.trim().is_empty()) {
            return Err(D::Error::custom(format!(
                "the completion of {name:?} needs the command that prints its completion script"
            )));
        }
        if matches!(decl, CompletionDecl::Files(options) if options.files.is_empty())
            || SHELLS
                .iter()
                .any(|shell| decl.file(shell).is_some_and(|path| path.trim().is_empty()))
        {
            return Err(D::Error::custom(format!(
                "the completion of {name:?} needs a nonempty file path"
            )));
        }
        if decl.shells().is_some_and(<[_]>::is_empty) {
            return Err(D::Error::custom(format!(
                "the completion of {name:?} lists no shells: leave `shells` out for every shell, or set {name} = false to turn its completions off"
            )));
        }
        if let Some(shells) = decl.shells()
            && let Some((i, repeated)) = shells
                .iter()
                .enumerate()
                .find(|(i, shell)| shells[..*i].contains(shell))
        {
            return Err(D::Error::custom(format!(
                "the completion of {name:?} lists {} twice (shells[{i}])",
                repeated.as_str()
            )));
        }
        for (key, value) in decl.env().into_iter().flatten() {
            if key.is_empty() || key.contains(['=', '\0']) {
                return Err(D::Error::custom(format!(
                    "the completion of {name:?} sets the environment variable {key:?}: a name is not empty and holds no `=` or NUL"
                )));
            }
            // mise puts the tool's directories on PATH for the command; `run` names the
            // tool's own executable, so there is nothing for a declared PATH to find. Any
            // spelling, as Windows does not tell `Path` from `PATH`.
            if key.eq_ignore_ascii_case("PATH") {
                return Err(D::Error::custom(format!(
                    "the completion of {name:?} sets {key}: mise sets PATH for the command that prints the script"
                )));
            }
            if value.contains('\0') {
                return Err(D::Error::custom(format!(
                    "the completion of {name:?} sets {key} to a value that holds NUL"
                )));
            }
        }
    }
    Ok(completions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Deserialize)]
    struct File {
        #[serde(default, deserialize_with = "deserialize_completions")]
        completions: IndexMap<String, CompletionDecl>,
    }

    fn parse(body: &str) -> Result<IndexMap<String, CompletionDecl>, String> {
        toml::from_str::<File>(body)
            .map(|file| file.completions)
            .map_err(|err| err.to_string())
    }

    #[test]
    fn a_command_covers_every_shell() {
        let completions = parse("[completions]\nkubectl = \"kubectl completion {shell}\"").unwrap();
        let decl = &completions["kubectl"];
        assert_eq!(decl.run(), Some("kubectl completion {shell}"));
        for shell in SHELLS {
            assert!(decl.covers(shell), "{shell}");
        }
        assert!(!decl.covers("nu"));
    }

    #[test]
    fn a_table_covers_the_shells_it_lists() {
        let completions = parse(
            "[completions]\nscw = { run = \"scw autocomplete script shell={shell}\", shells = [\"bash\", \"zsh\"] }",
        )
        .unwrap();
        let decl = &completions["scw"];
        assert_eq!(decl.run(), Some("scw autocomplete script shell={shell}"));
        assert!(decl.covers("bash"));
        assert!(decl.covers("zsh"));
        assert!(!decl.covers("fish"));
        assert!(!decl.covers("powershell"));
    }

    #[test]
    fn a_table_sets_environment_variables() {
        let completions = parse(
            "[completions]\napm = { run = \"apm\", env = { _APM_COMPLETE = \"{shell}_source\" }, shells = [\"zsh\"] }",
        )
        .unwrap();
        let decl = &completions["apm"];
        assert_eq!(decl.run(), Some("apm"));
        assert_eq!(
            decl.env().unwrap().get("_APM_COMPLETE").map(String::as_str),
            Some("{shell}_source")
        );
        let completions = parse("[completions]\nkubectl = \"kubectl completion {shell}\"").unwrap();
        assert_eq!(completions["kubectl"].env(), None);
    }

    #[test]
    fn a_table_lists_sources() {
        let completions = parse(
            "[completions]\nmycli = { run = \"mycli --completions {shell}\", sources = [\"src/**/*.ts\", \"!src/**/*.test.ts\"] }",
        )
        .unwrap();
        assert_eq!(
            completions["mycli"].sources(),
            ["src/**/*.ts", "!src/**/*.test.ts"]
        );
        let completions = parse("[completions]\nmycli = { run = \"mycli\" }").unwrap();
        assert!(completions["mycli"].sources().is_empty());
    }

    #[test]
    fn file_forms_agree_with_the_schema() {
        let schema = serde_json::to_value(schemars::schema_for!(CompletionDecl)).unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        for (entry, valid) in [
            (r#"{ file = "bin/foo.{shell}", shells = ["fish"] }"#, true),
            (r#"{ files = { zsh = "_foo", fish = "foo.fish" } }"#, true),
            (r#"{ file = " " }"#, false),
            (r#"{ file = "foo", run = "foo" }"#, false),
            (r#"{ file = "foo", shells = [] }"#, false),
            (r#"{ file = "foo", env = {} }"#, false),
            (r#"{ file = "foo", sources = ["src/**"] }"#, false),
            (r#"{ run = "foo", sources = ["src/**"] }"#, true),
            (r#"{ run = "foo", sources = "src/**" }"#, false),
            (r#"{ files = {} }"#, false),
            (r#"{ files = { zsh = " " } }"#, false),
            (r#"{ files = { nu = "foo" } }"#, false),
            (r#"{ files = { zsh = "_foo" }, shells = ["fish"] }"#, false),
        ] {
            let body = format!("[completions]\nfoo = {entry}");
            let table: toml::Table = toml::from_str(&body).unwrap();
            let json = serde_json::to_value(&table["completions"]["foo"]).unwrap();
            assert_eq!(validator.is_valid(&json), valid, "{entry}");
            assert_eq!(parse(&body).is_ok(), valid, "{entry}");
        }
    }

    #[test]
    fn false_turns_completions_off_in_every_shell() {
        let completions = parse("[completions]\nhk = false").unwrap();
        let decl = &completions["hk"];
        assert_eq!(decl.run(), None);
        for shell in SHELLS {
            assert!(decl.covers(shell), "{shell}");
        }
    }

    #[test]
    fn mistakes_are_named() {
        for (body, expected) in [
            ("[completions]\nhk = true", "true does not say how"),
            (
                "[completions]\n\"a b\" = \"a completion\"",
                "invalid command",
            ),
            (
                "[completions]\n\"-x\" = \"x completion\"",
                "invalid command",
            ),
            ("[completions]\nhk = \" \"", "needs the command"),
            (
                "[completions]\nhk = { run = \"hk completion\", shell = [\"bash\"] }",
                "unknown field `shell`",
            ),
            (
                "[completions]\nhk = { run = \"hk completion\", shells = [\"nu\"] }",
                "unknown variant `nu`",
            ),
            (
                "[completions]\nhk = { run = \"hk completion\", shells = [] }",
                "lists no shells",
            ),
            (
                "[completions]\nhk = { run = \"hk completion\", shells = [\"bash\", \"bash\"] }",
                "lists bash twice",
            ),
            (
                "[completions]\nhk = { shells = [\"bash\"] }",
                "missing field `run`",
            ),
            ("[completions]\nhk = 1", "a command, false, or a table"),
            (
                "[completions]\nhk = { run = \"hk\", env = { \"A=B\" = \"c\" } }",
                "holds no `=` or NUL",
            ),
            (
                "[completions]\nhk = { run = \"hk\", env = { \"\" = \"c\" } }",
                "holds no `=` or NUL",
            ),
            (
                "[completions]\nhk = { run = \"hk\", env = { Path = \"/bin\" } }",
                "mise sets PATH",
            ),
            (
                "[completions]\nhk = { run = \"hk\", env = { A = \"\\u0000\" } }",
                "a value that holds NUL",
            ),
            (
                "[completions]\nhk = { run = \"hk\", env = { A = 1 } }",
                "expected a string",
            ),
        ] {
            let err = parse(body).unwrap_err();
            assert!(err.contains(expected), "{body}: {err}");
        }
    }

    #[test]
    fn the_schema_takes_the_environment_the_parser_takes() {
        let schema = serde_json::to_value(schemars::schema_for!(CompletionOptions)).unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        for (key, value) in [
            ("_APM_COMPLETE", "{shell}_source"),
            ("A", ""),
            ("PATHS", "x"),
            ("A=B", "x"),
            ("", "x"),
            ("A\0", "x"),
            ("A", "x\0"),
            ("PATH", "/bin"),
            ("Path", "/bin"),
        ] {
            let table = toml::Table::from_iter([
                ("run".to_string(), toml::Value::from("hk")),
                (
                    "env".to_string(),
                    toml::Value::Table(toml::Table::from_iter([(
                        key.to_string(),
                        toml::Value::from(value),
                    )])),
                ),
            ]);
            let body = toml::to_string(&toml::Table::from_iter([(
                "completions".to_string(),
                toml::Value::Table(toml::Table::from_iter([(
                    "hk".to_string(),
                    toml::Value::Table(table.clone()),
                )])),
            )]))
            .unwrap();
            assert_eq!(
                validator.is_valid(&serde_json::to_value(&table).unwrap()),
                parse(&body).is_ok(),
                "{key:?} = {value:?}"
            );
        }
    }

    #[test]
    fn the_schema_pattern_is_the_command_name_rule() {
        let schema = serde_json::json!({"type": "string", "pattern": COMMAND_NAME_PATTERN});
        let pattern = jsonschema::validator_for(&schema).unwrap();
        for name in [
            "kubectl",
            "g++",
            "python3.12",
            "_x",
            "a-b",
            "",
            "-x",
            ".x",
            "a b",
            "a/b",
            "a\n",
            "é",
        ] {
            assert_eq!(
                pattern.is_valid(&serde_json::json!(name)),
                is_command_name(name),
                "{name:?}"
            );
        }
    }
}
