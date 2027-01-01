//! `[monorepo]`: how task discovery finds the projects of a monorepo.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::de::value::MapAccessDeserializer;
use serde::de::{DeserializeSeed, IntoDeserializer, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};

use crate::task::TaskTemplate;

// The doc comments on these types are their descriptions in schema/mise.json, which editors show
// to users. Notes for Rust readers go in plain comments.

/// Configuration for monorepo task discovery
#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
#[schemars(extend("unevaluatedProperties" = false))]
pub struct MonorepoConfig {
    /// Explicit list of config root paths for monorepo task discovery. Supports single-level glob patterns (*). When set, skips filesystem walking for better performance.
    pub config_roots: Option<Vec<String>>,
    /// Short names for configured monorepo task roots. Keys are single path segments; values are paths in config_roots.
    #[serde(default)]
    #[schemars(with = "BTreeMap<String, MonorepoPathAlias>")]
    pub path_aliases: BTreeMap<String, String>,
    /// Use a single lockfile at the monorepo root for descendant config roots. true opts in now, false keeps lockfiles next to subproject configs, and unset keeps the current behavior until the scheduled default flip.
    // None follows the rollout default; true opts in, false keeps colocated locks.
    pub lockfile: Option<bool>,
    /// Paths, relative to the monorepo root, whose changes select no project for `mise run --affected`, such as README.md or .github/renovate.json. Uses the same glob syntax as task sources; a path that also matches task_config.global_inputs still selects every project.
    pub affected_ignore: Option<Vec<String>>,
    /// Task defaults applied by task name across inferred and explicit workspace projects
    #[serde(default)]
    #[schemars(schema_with = "task_defaults")]
    pub task_defaults: IndexMap<String, TaskDefault>,
    /// Explicit additions, removals, and overrides applied to provider-inferred workspace projects
    // Consumed when workspace providers are connected to task loading.
    #[serde(default)]
    pub projects: BTreeMap<String, WorkspaceProjectOverride>,
}

/// Config root this alias names, as listed in config_roots
#[derive(JsonSchema)]
pub struct MonorepoPathAlias(pub String);

fn task_defaults(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": "object",
        "additionalProperties": {"$ref": "#/$defs/task_default"}
    })
}

/// A `[monorepo.task_defaults.<name>]` table: the fields of a task template, and `create`.
// `task_default` in `task/schema.rs` is its schema.
#[derive(Debug, Default, Clone)]
pub struct TaskDefault {
    /// Create the task in every config root that does not declare it.
    pub create: bool,
    pub template: TaskTemplate,
}

impl TaskDefault {
    /// Whether `create = true` adds a task: one with nothing to run is not created.
    pub fn creates_task(&self) -> bool {
        self.create && self.has_something_to_run()
    }

    fn has_something_to_run(&self) -> bool {
        let template = &self.template;
        !template.run.is_empty()
            || template
                .run_windows
                .as_ref()
                .is_some_and(|run| !run.is_empty())
            || template.file.is_some()
            || !template.depends.is_empty()
            || !template.depends_post.is_empty()
    }
}

// Not `#[serde(flatten)]`, which takes every key and so hides the unknown ones from
// `serde_ignored`: this keeps `create` and passes the other keys on to the template.
impl<'de> Deserialize<'de> for TaskDefault {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TaskDefaultVisitor;

        impl<'de> Visitor<'de> for TaskDefaultVisitor {
            type Value = TaskDefault;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a table of task defaults")
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                let mut create = false;
                let template =
                    TaskTemplate::deserialize(MapAccessDeserializer::new(TemplateKeys {
                        map,
                        create: &mut create,
                    }))?;
                Ok(TaskDefault { create, template })
            }
        }

        deserializer.deserialize_map(TaskDefaultVisitor)
    }
}

/// The keys of a [`TaskDefault`] that belong to its template.
struct TemplateKeys<'a, M> {
    map: M,
    create: &'a mut bool,
}

impl<'de, M: MapAccess<'de>> MapAccess<'de> for TemplateKeys<'_, M> {
    type Error = M::Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Self::Error> {
        while let Some(key) = self.map.next_key::<String>()? {
            if key != "create" {
                return seed.deserialize(key.into_deserializer()).map(Some);
            }
            *self.create = self.map.next_value()?;
        }
        Ok(None)
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> Result<V::Value, Self::Error> {
        self.map.next_value_seed(seed)
    }
}

// Explicit changes applied after workspace providers discover their projects.
/// Changes to the workspace project with this ID, or a new project when the ID is new
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, JsonSchema)]
#[serde(default, deny_unknown_fields)]
#[schemars(transform = crate::schema::unevaluated)]
pub struct WorkspaceProjectOverride {
    /// Remove this project and every dependency edge connected to it
    pub remove: bool,
    /// Add the project at this workspace-relative root or replace its inferred root
    pub root: Option<PathBuf>,
    /// Replace provider-inferred project metadata
    pub metadata: Option<BTreeMap<String, String>>,
    /// Replace the complete provider-inferred dependency set
    pub depends: Option<BTreeSet<String>>,
    /// Add dependency edges after an optional depends replacement
    pub depends_add: BTreeSet<String>,
    /// Remove dependency edges after an optional depends replacement
    pub depends_remove: BTreeSet<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `create` is the default's own key, and the template still reports the keys it cannot read.
    #[test]
    fn a_task_default_keeps_create_apart_from_its_template() {
        let mut ignored = vec![];
        let config: MonorepoConfig = serde_ignored::deserialize(
            toml::Deserializer::parse(
                "[task_defaults.compose]\nrun = 'docker compose'\ncreate = true\nextends = 'x'\nraw = true\n\
                 [task_defaults.build]\nrun = 'make'",
            )
            .unwrap(),
            |path| ignored.push(path.to_string()),
        )
        .unwrap();
        let compose = &config.task_defaults["compose"];
        assert!(compose.create);
        assert_eq!(compose.template.run.len(), 1);
        assert_eq!(compose.template.raw, Some(true));
        assert!(!config.task_defaults["build"].create);
        assert_eq!(ignored, ["task_defaults.compose.extends"]);

        for bad in ["create = 'yes'", "secrets = ['A']"] {
            let toml = format!("[task_defaults.compose]\n{bad}");
            assert!(toml::from_str::<MonorepoConfig>(&toml).is_err(), "{bad}");
        }
    }
}
