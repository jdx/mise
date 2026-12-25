//! `[flake]`: the flake development shell a project's environment includes.

use std::borrow::Cow;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, de::Error};

// The doc comments on these types are their descriptions in schema/mise.json, which editors show
// to users. Notes for Rust readers go in plain comments.

/// The flake development shell this project's environment includes
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FlakeConfig {
    /// which development shell to load: the name of one in the flake of this directory, such as "default"; a flake directory with an optional #name, such as "./nix#ci"; or false for none, which turns off one that a config further up selects
    pub shell: FlakeShell,
}

/// What `[flake].shell` selects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlakeShell {
    /// `false`: no shell, whatever a config further up selects.
    Off,
    /// A name in the flake of the config's own directory.
    Named(String),
    /// A flake directory, as written, and the name after `#`.
    Dir(String, Option<String>),
}

impl FlakeShell {
    fn parse(value: &str) -> Result<Self, &'static str> {
        const EMPTY: &str = "expected a development shell name, a flake directory with an \
                             optional #name, or false";
        let is_dir =
            |text: &str| text.starts_with(['.', '/', '~']) || text.strip_prefix("path:").is_some();
        match value.split_once('#') {
            Some((_, name)) if name.contains('#') => Err("a flake reference has one # at most"),
            Some(("", "")) => Err(EMPTY),
            Some(("", name)) => Ok(Self::Named(name.to_string())),
            Some((dir, "")) => Ok(Self::Dir(dir.to_string(), None)),
            Some((dir, name)) => Ok(Self::Dir(dir.to_string(), Some(name.to_string()))),
            None if value.is_empty() => Err(EMPTY),
            None if is_dir(value) => Ok(Self::Dir(value.to_string(), None)),
            None => Ok(Self::Named(value.to_string())),
        }
    }
}

impl<'de> Deserialize<'de> for FlakeShell {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged, expecting = "expected a development shell name or false")]
        enum Value {
            Bool(bool),
            String(String),
        }
        match Value::deserialize(deserializer)? {
            Value::Bool(false) => Ok(Self::Off),
            Value::Bool(true) => Err(D::Error::custom(
                "name the development shell, such as shell = \"default\"",
            )),
            Value::String(value) => Self::parse(&value).map_err(D::Error::custom),
        }
    }
}

impl JsonSchema for FlakeShell {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        "flake_shell".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "oneOf": [
                {
                    "type": "string",
                    "pattern": "^([^#]+#?|[^#]*#[^#]+)$",
                    "examples": ["default", "ci", "./nix", "./nix#ci"]
                },
                {"const": false}
            ]
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(value: &str) -> Result<FlakeShell, String> {
        toml::from_str::<FlakeConfig>(&format!("shell = {value}"))
            .map(|config| config.shell)
            .map_err(|err| err.to_string())
    }

    #[test]
    fn a_shell_is_a_name_a_directory_or_false() {
        let named = |name: &str| Ok(FlakeShell::Named(name.into()));
        let dir = |dir: &str, name: Option<&str>| {
            Ok(FlakeShell::Dir(dir.into(), name.map(str::to_string)))
        };
        assert_eq!(shell("false"), Ok(FlakeShell::Off));
        assert_eq!(shell(r#""default""#), named("default"));
        assert_eq!(shell(r##""#ci""##), named("ci"));
        assert_eq!(shell(r#""./nix""#), dir("./nix", None));
        assert_eq!(shell(r#"".""#), dir(".", None));
        assert_eq!(shell(r##""./nix#ci""##), dir("./nix", Some("ci")));
        assert_eq!(shell(r##""nix#ci""##), dir("nix", Some("ci")));
        assert_eq!(
            shell(r##""path:/src/nix#ci""##),
            dir("path:/src/nix", Some("ci"))
        );
        for invalid in ["true", "1", r#""""#, r##""#""##, r##""a#b#c""##] {
            assert!(shell(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn a_shell_is_required_and_no_other_key_is_known() {
        assert!(toml::from_str::<FlakeConfig>("").is_err());
        assert!(toml::from_str::<FlakeConfig>("shell = 'ci'\nhook = true").is_err());
    }
}
