//! `[tool_alias]` and the deprecated `[alias]`: shorthands for a tool's backend and versions.

use std::borrow::Cow;
use std::fmt::Formatter;

use indexmap::IndexMap;
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer};

use crate::deprecation::{Deprecation, report};

/// A `[tool_alias]` entry: where the alias points, version aliases for that tool, and what the
/// registry would otherwise say about it.
#[derive(Debug, Clone, Default)]
pub struct Alias {
    pub backend: Option<String>,
    pub versions: IndexMap<String, String>,
    pub metadata: AliasMetadata,
}

/// The fields of a registry entry that a `[tool_alias]` can set for its tool.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AliasMetadata {
    pub description: Option<String>,
    pub url: Option<String>,
    pub os: Option<Vec<String>>,
}

impl AliasMetadata {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Take the fields that are not set here from `lower`.
    fn fill(&mut self, lower: Self) {
        self.description = self.description.take().or(lower.description);
        self.url = self.url.take().or(lower.url);
        self.os = self.os.take().or(lower.os);
    }
}

impl Alias {
    /// Take the backend and metadata that are not set here from `lower`, the entry of a config
    /// with less precedence. An entry that names a backend takes neither: what `lower` says
    /// describes the tool it points at, which may be another one.
    pub fn fill_backend(&mut self, backend: Option<String>, metadata: AliasMetadata) {
        if self.backend.is_none() {
            self.backend = backend;
            self.metadata.fill(metadata);
        }
    }
}

#[derive(Deserialize)]
#[serde(transparent)]
struct OsSelectors(#[serde(deserialize_with = "crate::de::deserialize_os")] Vec<String>);

impl<'de> Deserialize<'de> for Alias {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct AliasVisitor;

        impl<'de> Visitor<'de> for AliasVisitor {
            type Value = Alias;
            fn expecting(&self, formatter: &mut Formatter) -> std::fmt::Result {
                formatter.write_str("alias")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(Alias {
                    backend: Some(v.to_string()),
                    ..Default::default()
                })
            }

            fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
            where
                M: de::MapAccess<'de>,
            {
                let mut backend = None;
                let mut versions = IndexMap::new();
                let mut metadata = AliasMetadata::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "backend" => {
                            backend = Some(map.next_value()?);
                        }
                        "versions" => {
                            versions = map.next_value()?;
                        }
                        "description" => {
                            metadata.description = Some(map.next_value()?);
                        }
                        "url" => {
                            metadata.url = Some(map.next_value()?);
                        }
                        "os" => {
                            metadata.os = Some(map.next_value::<OsSelectors>()?.0);
                        }
                        _ => {
                            report(Deprecation::ToolVersionAliases);
                            versions.insert(key, map.next_value()?);
                        }
                    }
                }
                Ok(Alias {
                    backend,
                    versions,
                    metadata,
                })
            }
        }

        deserializer.deserialize_any(AliasVisitor)
    }
}

// Written by hand next to the parser: an entry is a backend string or a table, and the table
// still takes the deprecated flat `<from> = <to>` spelling.
impl JsonSchema for Alias {
    fn schema_name() -> Cow<'static, str> {
        "tool_alias_entry".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "the backend this tool name points to, or a table with its backend, version aliases, description, url and os",
            "oneOf": [
                {"description": "where the alias goes", "type": "string"},
                {
                    "description": "tool to set aliases for",
                    "type": "object",
                    "properties": {
                        "backend": {"description": "where the alias goes", "type": "string"},
                        "versions": {"$ref": "#/$defs/tool_alias_versions"},
                        "description": {"description": "what the tool is, shown by `mise tool` and `mise search`", "type": "string"},
                        "url": {"description": "the tool's homepage or repository, shown by `mise tool` and `mise search`", "type": "string"},
                        "os": {
                            "description": "operating systems the tool is available on, in place of the registry's list; mise skips it on others",
                            "$ref": "#/$defs/os_filter"
                        }
                    },
                    "additionalProperties": {"description": "version alias points to", "type": "string"}
                }
            ]
        })
    }
}

/// `$defs/tool_alias_versions`, shared by every alias entry.
pub(crate) fn versions_schema() -> Schema {
    json_schema!({
        "description": "tool version aliases",
        "type": "object",
        "additionalProperties": {"description": "version alias points to", "type": "string"}
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(toml: &str) -> Result<Alias, toml::de::Error> {
        toml::from_str(toml)
    }

    #[test]
    fn reads_metadata_beside_the_backend_and_versions() {
        let alias = parse(
            "backend = 'github:acme/deploy'\ndescription = 'Deploys'\nurl = 'https://acme.test'\n\
             os = 'linux'\nversions.lts = '1'",
        )
        .unwrap();
        assert_eq!(alias.backend.as_deref(), Some("github:acme/deploy"));
        assert_eq!(alias.versions["lts"], "1");
        assert_eq!(alias.metadata.description.as_deref(), Some("Deploys"));
        assert_eq!(alias.metadata.url.as_deref(), Some("https://acme.test"));
        assert_eq!(alias.metadata.os.unwrap(), ["linux"]);

        let alias = parse("os = ['linux', 'macos/arm64']").unwrap();
        assert_eq!(alias.metadata.os.unwrap(), ["linux", "macos/arm64"]);
        assert!(alias.versions.is_empty());
    }

    #[test]
    fn rejects_an_os_that_matches_nothing() {
        assert!(parse("os = []").is_err());
        assert!(parse("os = ''").is_err());
        assert!(parse("os = 'linux/x64/musl'").is_err());
    }

    #[test]
    fn metadata_stays_with_the_backend_it_describes() {
        let farther = parse("backend = 'aqua:a/a'\ndescription = 'A'\nos = 'linux'").unwrap();

        let mut described = parse("url = 'https://a.test'\nos = 'macos'").unwrap();
        described.fill_backend(farther.backend.clone(), farther.metadata.clone());
        assert_eq!(described.backend.as_deref(), Some("aqua:a/a"));
        assert_eq!(described.metadata.description.as_deref(), Some("A"));
        assert_eq!(described.metadata.url.as_deref(), Some("https://a.test"));
        assert_eq!(described.metadata.os.unwrap(), ["macos"]);

        let mut replaced = parse("backend = 'aqua:b/b'").unwrap();
        replaced.fill_backend(farther.backend, farther.metadata);
        assert_eq!(replaced.backend.as_deref(), Some("aqua:b/b"));
        assert!(replaced.metadata.is_empty());
    }
}
