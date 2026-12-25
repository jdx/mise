use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::Deserialize;

// The doc comments on these types are their descriptions in schema/mise.json, which editors show
// to users. Notes for Rust readers go in plain comments.

/// git repository to clone to this path, then keep on ref when one is set
#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
#[schemars(transform = bare_has_no_checkout)]
#[schemars(extend("anyOf" = [
    {"required": ["url"]},
    {"required": ["skip"], "properties": {"skip": {"const": true}}}
]))]
pub struct RepoTomlConfig {
    /// leave this entry out, even if a lower config declares it: mise does nothing to what it names
    #[serde(default)]
    pub skip: bool,
    /// git repository URL
    // Required by the schema unless the entry sets `skip`.
    #[serde(default)]
    #[schemars(length(min = 1), regex(pattern = r".*\S.*"))]
    pub url: Option<String>,
    /// optional branch, tag, or full commit SHA to check out
    #[serde(default, rename = "ref")]
    #[schemars(length(min = 1), regex(pattern = r".*\S.*"))]
    pub git_ref: Option<String>,
    /// partial clone filter passed to `git clone --filter`, such as `blob:none`; applies to the first clone only
    #[serde(default)]
    #[schemars(length(min = 1), regex(pattern = r".*\S.*"))]
    pub filter: Option<String>,
    /// shallow clone depth passed to `git clone --depth`; applies to the first clone only
    #[serde(default)]
    #[schemars(range(min = 1))]
    pub depth: Option<u32>,
    /// clone with `--recurse-submodules`; applies to the first clone only
    #[serde(default)]
    pub submodules: Option<bool>,
    /// clone with `--bare`, so the path is the repository itself with no working tree; `update` runs `git fetch` in it. Cannot be combined with `ref` or `submodules`
    #[serde(default)]
    pub bare: Option<bool>,
    /// git config for the new repository as `key=value`, or a list of them, passed to `git clone --config`; applies to the first clone only
    #[serde(default, deserialize_with = "crate::de::deserialize_opt_arr")]
    #[schemars(schema_with = "config_entries")]
    pub config: Option<Vec<String>>,
    /// when git cannot clone or update this repository, warn and go on with the run instead of stopping it
    #[serde(default)]
    pub optional: Option<bool>,
    // Set by `[bootstrap.repeat]` expansion, never by the file: the key, `url`, and `ref` are
    // already rendered, and rendering them again would evaluate text they carry.
    #[serde(skip)]
    #[schemars(skip)]
    pub rendered: bool,
}

/// `key=value`, or a list of them, as `git clone --config` takes them.
fn config_entries(_: &mut SchemaGenerator) -> Schema {
    json_schema!({
        "oneOf": [
            {"type": "string", "pattern": "^[^=]*[^=\\s][^=]*="},
            {"type": "array", "items": {"type": "string", "pattern": "^[^=]*[^=\\s][^=]*="}}
        ]
    })
}

/// `bare = true` makes a repository with no working tree, so `ref` and `submodules` cannot go
/// with it; mise rejects the entry.
// Each branch says it is open: tombi's strict mode reads a branch as a table of its own and
// reports every key the branch does not name.
fn bare_has_no_checkout(schema: &mut Schema) {
    schema.insert(
        "if".into(),
        serde_json::json!({
            "properties": {"bare": {"const": true}},
            "required": ["bare"],
            "additionalProperties": true
        }),
    );
    schema.insert(
        "then".into(),
        serde_json::json!({
            "not": {"anyOf": [
                {"required": ["ref"]},
                {"properties": {"submodules": {"const": true}}, "required": ["submodules"]}
            ]},
            "additionalProperties": true
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn validator() -> jsonschema::Validator {
        let schema = serde_json::to_value(schemars::schema_for!(RepoTomlConfig)).unwrap();
        jsonschema::validator_for(&schema).unwrap()
    }

    #[test]
    fn the_config_schema_refuses_an_empty_key() {
        let validator = validator();
        let entry = |config: &str| serde_json::json!({"url": "u", "config": config});
        for good in ["a.b=c", "a.b=", " a.b = c ", "a.b=x=y"] {
            assert!(validator.is_valid(&entry(good)), "{good}");
        }
        for bad in ["a.b", "=c", " =c", "=x=y", "=="] {
            assert!(!validator.is_valid(&entry(bad)), "{bad}");
        }
    }

    #[test]
    fn the_schema_refuses_ref_or_submodules_with_bare() {
        let validator = validator();
        let valid = |entry| validator.is_valid(&entry);
        assert!(valid(serde_json::json!({"url": "u", "bare": true})));
        assert!(valid(
            serde_json::json!({"url": "u", "bare": true, "submodules": false})
        ));
        assert!(valid(
            serde_json::json!({"url": "u", "bare": false, "ref": "main"})
        ));
        assert!(!valid(
            serde_json::json!({"url": "u", "bare": true, "ref": "main"})
        ));
        assert!(!valid(
            serde_json::json!({"url": "u", "bare": true, "submodules": true})
        ));
    }
}
