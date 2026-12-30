//! `[deps]`: the providers that bring a project's dependencies up to date.
//!
//! The doc comments on these types are their descriptions in `schema/mise.json`, which editors
//! show to users. Notes for Rust readers go in plain comments.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The built-in providers, which have specialized implementations in mise. The schema lists
/// them by name so an editor can offer them; any other name is a custom provider.
pub const BUILTIN_PROVIDERS: &[&str] = &[
    "npm",
    "yarn",
    "pnpm",
    "bun",           // Node.js
    "aube",          // Node.js
    "deno",          // Deno
    "go",            // Go
    "pip",           // Python (requirements.txt)
    "poetry",        // Python (poetry)
    "uv",            // Python (uv)
    "bundler",       // Ruby
    "composer",      // PHP
    "dart",          // Dart
    "flutter",       // Flutter
    "git-submodule", // Git
];

/// The providers `mise deps upgrade` has built in, whose names a project's own
/// `[deps.<name>.upgrade]` cannot take. The first six refresh a lockfile, and the others plan
/// their edits ahead; a test in mise compares both with the code.
pub const UPGRADE_PROVIDERS: &[&str] = &[
    "cargo",
    "npm",
    "go",
    "bundler",
    "uv",
    "poetry",
    "composer",
    "nuget",
    "maven",
    "gradle",
    "github-actions",
    "docker",
    "kubernetes",
    "helm",
    "git-submodule",
    "nix",
    "terraform",
    "pip",
];

/// Refresh the project's dependencies in a temporary copy of the listed files.
#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
pub enum DepsUpgradeDecl {
    /// Refresh every dependency with a single command.
    Run {
        /// Existing project-relative text files.
        files: Vec<String>,
        /// Shell command to run during an upgrade.
        run: String,
    },
    /// Have mise select individual updates from a proposed plan.
    Scripts {
        /// Existing project-relative text files.
        files: Vec<String>,
        /// Read a JSON request on stdin and print an array of proposed changes.
        plan: String,
        /// Read the selected changes on stdin and update the files.
        apply: String,
    },
    /// Use an installed vfox plugin to plan and apply upgrades.
    Plugin {
        /// Existing project-relative text files.
        files: Vec<String>,
        /// Installed plugin name. No plugin is installed automatically.
        plugin: String,
    },
}

/// Prepare provider configuration
// Built-in providers have auto-detected sources/outputs and default run commands. Custom
// providers require explicit sources, outputs, and run.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = crate::schema::unevaluated)]
pub struct DepsProviderDecl {
    /// Optional provider for mise deps upgrade, independent of installation.
    pub upgrade: Option<DepsUpgradeDecl>,
    /// Auto-run before `mise x` and `mise run`
    #[serde(default)]
    pub auto: bool,
    /// Command to run when stale
    pub run: Option<String>,
    /// Shell command that decides whether the provider is fresh: if it exits 0, `run` is
    /// skipped; any other exit status runs it. Replaces the `sources` and `outputs` checks.
    pub skip_if: Option<String>,
    /// Files/patterns to check for changes
    pub sources: Option<Vec<String>>,
    /// Files/directories that should be newer than sources
    pub outputs: Option<Vec<String>>,
    /// Environment variables to set
    #[serde(default)]
    #[schemars(with = "BTreeMap<String, crate::schema::EnvVarValue>")]
    pub env: BTreeMap<String, String>,
    /// Working directory for the command
    pub dir: Option<String>,
    /// Description shown in output
    pub description: Option<String>,
    /// Other deps providers that must complete before this one runs
    #[serde(default)]
    pub depends: Vec<String>,
    /// Timeout for the run command (e.g., "30s", "5m", "1h")
    pub timeout: Option<String>,
}

// Top-level [deps] configuration section. All providers are configured at the same level:
// `[deps.npm]` is a built-in provider and `[deps.codegen]` a custom one.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[schemars(transform = named_providers)]
pub struct DepsDecl {
    /// Disable specific deps providers
    #[serde(default)]
    pub disable: Vec<String>,
    /// Providers `mise deps upgrade` runs when it names none, such as "npm" or "github-actions", instead of the detected ones
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upgrade_providers: Option<Vec<String>>,
    /// All provider configurations (both built-in and custom)
    #[serde(flatten)]
    #[schemars(skip)]
    pub providers: BTreeMap<String, DepsProviderDecl>,
}

// The flattened map is every provider, so the derive skips it and this adds them: the built-in
// ones by name, as properties, so an editor offers them, and any other name as a custom one.
fn named_providers(schema: &mut schemars::Schema) {
    let provider = serde_json::json!({"$ref": "#/$defs/deps_provider"});
    if let Some(properties) = schema
        .get_mut("properties")
        .and_then(serde_json::Value::as_object_mut)
    {
        let upgrade_only = UPGRADE_PROVIDERS
            .iter()
            .filter(|name| !BUILTIN_PROVIDERS.contains(name));
        for name in BUILTIN_PROVIDERS.iter().chain(upgrade_only).copied() {
            let mut schema = provider.clone();
            // These names already have an upgrade implementation. Keep
            // their install settings, including custom Cargo installers.
            if UPGRADE_PROVIDERS.contains(&name) {
                schema["type"] = serde_json::json!("object");
                // Install keys come from the reference above. Close the combined
                // schema only after both sets of properties have been evaluated.
                schema["unevaluatedProperties"] = serde_json::json!(false);
                schema["properties"] = serde_json::json!({"upgrade": false});
            }
            properties.insert(name.into(), schema);
        }
    }
    schema.insert("additionalProperties".into(), provider);
}
