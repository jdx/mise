use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::Deserialize;

// The doc comments on these types are their descriptions in schema/mise.json, which editors show
// to users. Notes for Rust readers go in plain comments.

/// git repository to clone to this path, then keep on ref when one is set
#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
pub struct RepoTomlConfig {
    /// git repository URL
    // Optional in the type, required by the schema. An `Option` field is optional to serde
    // without `#[serde(default)]`, which would also stop schemars from marking it required.
    #[schemars(required, length(min = 1), regex(pattern = r".*\S.*"))]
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
            {"type": "string", "pattern": "^[^=]*\\S[^=]*="},
            {"type": "array", "items": {"type": "string", "pattern": "^[^=]*\\S[^=]*="}}
        ]
    })
}
