use indexmap::IndexMap;
use mise_bootstrap::{ManagedFilePhase, ManagedState};
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};

use crate::schema::refs;

// The doc comments on these types are their descriptions in schema/mise.json, which editors show
// to users. Notes for Rust readers go in plain comments.

/// The accounts that may access a file or directory on Windows, by account name or SID.
pub type Acl = IndexMap<String, AclAccess>;

/// what an account may do: read (and execute), modify (also write and delete), or full (also change the owner and the access list)
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, JsonSchema, Serialize)]
#[serde(rename_all = "lowercase")]
#[schemars(inline)]
pub enum AclAccess {
    Read,
    Modify,
    Full,
}

impl AclAccess {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Modify => "modify",
            Self::Full => "full",
        }
    }
}

/// file whose content, owner, group, and mode mise manages, keyed by an absolute or ~/ target path
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, JsonSchema)]
#[schemars(extend("allOf" = [
    {
        "if": {"required": ["remove_empty"], "properties": {"remove_empty": {"const": true}}},
        "then": {
            "required": ["template"],
            "properties": {"template": {"const": true}, "state": {"const": "present"}}
        }
    },
    {
        "$comment": "A block edits one marked region of a file mise does not own: it needs an id, takes its body from block alone, and is never removed or replaced.",
        "if": {"required": ["block"]},
        "then": {
            "required": ["id"],
            "not": {"anyOf": [{"required": ["source"]}, {"required": ["content"]}]},
            "properties": {
                "state": {"const": "present"},
                "replace": {"const": false},
                "remove_empty": {"const": false}
            }
        }
    },
    {
        "if": {"required": ["id"]},
        "then": {"required": ["block"]}
    },
    {
        "$comment": "A present file without source, content or block manages only its permissions: it must declare some, and cannot be templated or replaced.",
        "if": {
            "properties": {"state": {"const": "present"}},
            "not": {"anyOf": [
                {"required": ["source"]},
                {"required": ["content"]},
                {"required": ["block"]},
                {"required": ["skip"], "properties": {"skip": {"const": true}}}
            ]}
        },
        "then": {
            "anyOf": [
                {"required": ["mode"]},
                {"required": ["permissions"]},
                {"required": ["owner"]},
                {"required": ["group"]},
                {"required": ["acl"]}
            ],
            "properties": {"template": {"const": false}, "replace": {"const": false}}
        }
    }
]))]
#[schemars(transform = permissions_alias)]
pub struct ManagedFileTomlConfig {
    /// leave this entry out, even if a lower config declares it: mise does nothing to what it names
    #[serde(default)]
    pub skip: bool,
    #[serde(default)]
    #[schemars(schema_with = "refs::bootstrap_file_phase")]
    pub phase: ManagedFilePhase,
    /// file to copy the content from; a relative path resolves from the declaring config's directory and ~/ from your home directory
    pub source: Option<String>,
    /// inline file content; cannot be combined with source
    pub content: Option<String>,
    /// block content kept between marker comments named by id, in a file mise does not own; the rest of the file is left alone, a missing file is created with just the block, and the block is appended when its markers are absent. Cannot be combined with source or content, and needs id
    pub block: Option<String>,
    /// names the block's marker comments, as in "# >>> mise:<id> >>>"; required with block
    pub id: Option<String>,
    /// user that should own the file; left as it is when unset
    pub owner: Option<String>,
    /// group that should own the file; left as it is when unset. Not for Windows: use acl
    pub group: Option<String>,
    /// octal permissions such as "0640"; defaults to "0644" for a file with source or content, or one a block creates, otherwise left as it is. Not for Windows: use acl
    // `permissions` is the key [dotfiles] uses for the same thing.
    #[serde(alias = "permissions")]
    pub mode: Option<String>,
    /// Windows only: every account that may access the file, by name or SID, with "read", "modify", or "full"; no other account gets access and nothing is inherited from the parent directory. Left as it is when unset, and a new file inherits its access
    #[schemars(extend("minProperties" = 1))]
    pub acl: Option<Acl>,
    /// render source or content with mise's template engine; without it, template syntax is written unchanged
    #[serde(default)]
    pub template: bool,
    /// remove the target when the template renders to empty or whitespace-only content; requires template = true
    #[serde(default)]
    pub remove_empty: bool,
    /// present creates or updates the file; absent removes it whatever its content
    #[serde(default)]
    #[schemars(schema_with = "managed_state")]
    pub state: ManagedState,
    /// replace a path of another type at the target, such as an empty directory; requires source or content
    #[serde(default)]
    pub replace: bool,
    /// system services declared in [bootstrap.services] to reload or restart when mise changes this file
    #[serde(default)]
    pub notify: Vec<String>,
    /// command or commands to run after mise changes this file; a command that has not succeeded runs again on the next apply
    #[serde(default)]
    #[schemars(with = "OnChangeDecl")]
    pub on_change: OnChange,
    /// OS or OS/arch selectors; entries on other platforms are skipped
    #[serde(default, deserialize_with = "crate::packages::deserialize_package_os")]
    #[schemars(schema_with = "refs::os_filter")]
    pub os: Vec<String>,
    // Set by `[bootstrap.repeat]` expansion, never by the file: the `repeat` value a templated
    // `content`, `block`, or `source` of this copy renders with.
    #[serde(skip)]
    #[schemars(skip)]
    pub repeat: Option<serde_json::Value>,
}

/// directory whose owner, group, and mode mise manages, keyed by an absolute or ~/ target path
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, JsonSchema)]
#[schemars(transform = permissions_alias)]
pub struct ManagedDirectoryTomlConfig {
    /// leave this entry out, even if a lower config declares it: mise does nothing to what it names
    #[serde(default)]
    pub skip: bool,
    #[serde(default)]
    #[schemars(schema_with = "refs::bootstrap_file_phase")]
    pub phase: ManagedFilePhase,
    /// user that should own the directory; left as it is when unset, and parents mise creates get the system defaults
    pub owner: Option<String>,
    /// group that should own the directory; left as it is when unset, and parents mise creates get the system defaults. Not for Windows: use acl
    pub group: Option<String>,
    /// octal permissions such as "0755"; defaults to "0755". Not for Windows: use acl
    #[serde(alias = "permissions")]
    pub mode: Option<String>,
    /// Windows only: every account that may access the directory and what is inside it, by name or SID, with "read", "modify", or "full"; no other account gets access and nothing is inherited from the parent directory. Left as it is when unset, and a new directory inherits its access
    #[schemars(extend("minProperties" = 1))]
    pub acl: Option<Acl>,
    /// present creates the directory with any missing parents; absent removes it, which must then be empty unless recursive is set
    #[serde(default)]
    #[schemars(schema_with = "managed_state")]
    pub state: ManagedState,
    /// with state = "absent", delete the directory and everything in it
    #[serde(default)]
    pub recursive: bool,
    /// replace a path of another type at the target, such as a file
    #[serde(default)]
    pub replace: bool,
    /// system services declared in [bootstrap.services] to reload or restart when mise changes this directory
    #[serde(default)]
    pub notify: Vec<String>,
    /// command or commands to run after mise changes this directory; a command that has not succeeded runs again on the next apply
    #[serde(default)]
    #[schemars(with = "OnChangeDecl")]
    pub on_change: OnChange,
    /// OS or OS/arch selectors; entries on other platforms are skipped
    #[serde(default, deserialize_with = "crate::packages::deserialize_package_os")]
    #[schemars(schema_with = "refs::os_filter")]
    pub os: Vec<String>,
}

/// The `on_change` commands of a file or directory.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct OnChange {
    pub commands: Vec<String>,
    /// `run_as = "root"`
    pub as_root: bool,
    /// `[bootstrap.repeat]` rendered them: rendering again would evaluate
    /// template syntax that an item carries as data.
    pub rendered: bool,
}

// The shapes `on_change` is written in.
#[derive(JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum OnChangeDecl {
    One(String),
    Many(Vec<String>),
    Table(OnChangeTable),
}

// An unknown key is refused: a misspelled `run_as` would run the command without root.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OnChangeTable {
    /// shell command or commands to run in order, with the default inline shell; Tera templates are rendered first
    run: OnChangeRun,
    /// account the commands run as; without it, they run as the user running mise
    run_as: Option<OnChangeRunAs>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(untagged)]
#[schemars(transform = crate::schema::one_of)]
pub enum OnChangeRun {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum OnChangeRunAs {
    /// root, through sudo, run0 or doas unless mise already runs as root; Windows ignores it
    Root,
}

impl<'de> Deserialize<'de> for OnChange {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = OnChange;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a command, a list of commands, or a table with `run`")
            }

            fn visit_str<E>(self, command: &str) -> Result<OnChange, E> {
                Ok(OnChange {
                    commands: vec![command.to_string()],
                    ..Default::default()
                })
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, seq: A) -> Result<OnChange, A::Error> {
                let commands =
                    Deserialize::deserialize(serde::de::value::SeqAccessDeserializer::new(seq))?;
                Ok(OnChange {
                    commands,
                    ..Default::default()
                })
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<OnChange, A::Error> {
                let table =
                    OnChangeTable::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                Ok(OnChange {
                    commands: match table.run {
                        OnChangeRun::One(command) => vec![command],
                        OnChangeRun::Many(commands) => commands,
                    },
                    as_root: matches!(table.run_as, Some(OnChangeRunAs::Root)),
                    rendered: false,
                })
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

// `ManagedState` lives in mise-bootstrap, which does not depend on schemars.
fn managed_state(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type": "string", "enum": ["present", "absent"]})
}

// serde reads `permissions` as an alias of `mode`, which schemars does not describe: declare the
// key, and that an entry sets only one of the two.
fn permissions_alias(schema: &mut schemars::Schema) {
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    if let Some(properties) = object
        .get_mut("properties")
        .and_then(|properties| properties.as_object_mut())
        && let Some(mode) = properties.get("mode").cloned()
    {
        let mut permissions = mode;
        if let Some(permissions) = permissions.as_object_mut() {
            permissions.insert(
                "description".into(),
                "the same as mode, under the name [dotfiles] uses; set only one of the two".into(),
            );
        }
        properties.insert("permissions".into(), permissions);
    }
    let both = serde_json::json!({"not": {"required": ["mode", "permissions"]}});
    match object.get_mut("allOf").and_then(|all| all.as_array_mut()) {
        Some(all) => all.push(both),
        None => {
            object.insert("allOf".into(), serde_json::json!([both]));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn on_change_is_a_command_a_list_or_a_table() {
        let parse = |on_change: &str| {
            toml::from_str::<ManagedDirectoryTomlConfig>(&format!("on_change = {on_change}"))
                .map(|directory| directory.on_change)
        };
        let on_change = |commands: &[&str], as_root| OnChange {
            commands: commands.iter().map(|c| c.to_string()).collect(),
            as_root,
            rendered: false,
        };
        assert_eq!(parse("'a'").unwrap(), on_change(&["a"], false));
        assert_eq!(parse("['a', 'b']").unwrap(), on_change(&["a", "b"], false));
        assert_eq!(parse("{ run = 'a' }").unwrap(), on_change(&["a"], false));
        assert_eq!(
            parse("{ run = ['a', 'b'], run_as = 'root' }").unwrap(),
            on_change(&["a", "b"], true)
        );
        // never ignored: the command would run without root
        assert!(parse("{ run = 'a', run_as = 'admin' }").is_err());
        assert!(parse("{ run = 'a', run-as = 'root' }").is_err());
        assert!(parse("{ run_as = 'root' }").is_err());
        assert!(parse("1").is_err());
    }

    #[test]
    fn acl_names_accounts_and_their_access() {
        let file: ManagedFileTomlConfig =
            toml::from_str(r#"acl = { Administrators = "full", 'NT SERVICE\sshd' = "read" }"#)
                .unwrap();
        assert_eq!(
            file.acl,
            Some(Acl::from([
                ("Administrators".to_string(), AclAccess::Full),
                (r"NT SERVICE\sshd".to_string(), AclAccess::Read),
            ]))
        );
        assert!(toml::from_str::<ManagedFileTomlConfig>(r#"acl = { me = "write" }"#).is_err());
    }

    #[test]
    fn permissions_is_an_alias_of_mode() {
        let file: ManagedFileTomlConfig = toml::from_str(r#"permissions = "0600""#).unwrap();
        assert_eq!(file.mode.as_deref(), Some("0600"));
        assert_eq!(
            file,
            toml::from_str::<ManagedFileTomlConfig>(r#"mode = "0600""#).unwrap()
        );
        let directory: ManagedDirectoryTomlConfig =
            toml::from_str(r#"permissions = "0700""#).unwrap();
        assert_eq!(directory.mode.as_deref(), Some("0700"));
    }

    #[test]
    fn mode_and_permissions_together_are_refused() {
        let both = "mode = \"0600\"\npermissions = \"0600\"";
        assert!(toml::from_str::<ManagedFileTomlConfig>(both).is_err());
        assert!(toml::from_str::<ManagedDirectoryTomlConfig>(both).is_err());
    }
}
