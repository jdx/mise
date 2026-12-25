//! The parts of the `[dotfiles]` schema a derive cannot express, written by hand.
//!
//! The declaration types in `super` give each key its type and description. Which keys an entry
//! may combine depends on its mode and on whether it is a whole-file entry or an edit, so those
//! rules are written here and added to the derived schema. Change them together with
//! mise-system's dotfiles parsers, then run `mise run render:schema`.

use schemars::{Schema, SchemaGenerator, json_schema};
use serde_json::{Value, json};

/// Adds the rules between an entry's keys to its derived schema.
pub(crate) fn entry_rules(schema: &mut Schema) {
    let rules: Vec<Value> = vec![
        rule_0(),
        rule_1(),
        rule_2(),
        rule_3(),
        rule_4(),
        rule_5(),
        rule_6(),
        rule_7(),
        rule_8(),
        rule_9(),
        rule_10(),
        rule_11(),
        rule_12(),
        rule_13(),
        rule_15(),
        rule_16(),
    ];
    schema.insert("allOf".into(), rules.into());
    // an encrypted entry is a whole file from a source, never inline content or an edit
    schema.insert(
        "anyOf".into(),
        json!([
            {"properties": {"encrypt": {"const": false}}},
            {"properties": {"content": false, "block": false, "line": false, "template": false}}
        ]),
    );
}

/// [`entry_rules`] plus the rule for a tracked entry's `merge = "union"`, which a
/// dotfile group entry does not offer.
pub(crate) fn tracked_entry_rules(schema: &mut Schema) {
    entry_rules(schema);
    if let Some(Value::Array(rules)) = schema.get_mut("allOf") {
        rules.push(rule_14());
    }
}

/// A merge edits a structured file, so it takes none of the whole-file or line keys except
/// `permissions`, which sets the mode of a target the merge creates.
fn rule_0() -> Value {
    json!({
        "if": {"properties": {"merge": {"enum": [true, "missing"]}}, "required": ["merge"]},
        "then": {
            "properties": {
                "mode": false,
                "content": false,
                "exclude": false,
                "include": false,
                "manifest": false,
                "autosave": false,
                "encrypt": false,
                "allow_plaintext": false,
                "variants": false,
                "enabled": false,
                "remove_empty": false,
                "create_if_missing": false,
                "relative": false,
                "main_checkout": false,
                "dot_prefix": false,
                "group": false,
                "depends": false,
                "block": false,
                "line": false,
                "position": false,
                "comment": false
            }
        }
    })
}

/// `relative` applies to symlink modes only.
fn rule_1() -> Value {
    symlink_only("relative")
}

/// `main_checkout` applies to symlink modes only.
fn rule_13() -> Value {
    symlink_only("main_checkout")
}

/// A boolean key that only a `symlink` or `symlink-each` entry may set to true; with no mode
/// it follows `dotfiles.default_mode`, so only the keys of other kinds of entry rule it out.
fn symlink_only(key: &str) -> Value {
    json!({
        "anyOf": [
            {"properties": {key: {"const": false}}},
            {"properties": {"mode": {"enum": ["symlink", "symlink-each"]}}, "required": ["mode"]},
            {
                "properties": {
                    "mode": false,
                    "content": false,
                    "permissions": false,
                    "block": false,
                    "line": false
                }
            }
        ]
    })
}

/// `remove_empty` applies to templates only, and `absent` takes no source or content.
fn rule_2() -> Value {
    json!({
        "anyOf": [
            {"properties": {"remove_empty": {"const": false}}},
            {
                "properties": {
                    "mode": {"const": "template"},
                    "content": false,
                    "block": false,
                    "line": false
                },
                "anyOf": [
                    {"required": ["source"]},
                    {"required": ["mode"]},
                    {"properties": {"permissions": false}}
                ]
            }
        ],
        "if": {"properties": {"mode": {"const": "absent"}}, "required": ["mode"]},
        "then": {
            "properties": {
                "source": false,
                "content": false,
                "exclude": false,
                "manifest": false,
                "permissions": false,
                "remove_empty": false,
                "create_if_missing": false,
                "dot_prefix": {"const": false},
                "encrypt": {"const": false},
                "block": false,
                "line": false,
                "position": false,
                "template": false,
                "comment": false
            }
        }
    })
}

/// `manifest` selects files from a directory source in copy or symlink-each mode.
fn rule_3() -> Value {
    json!({
        "oneOf": [
            {
                "properties": {
                    "source": {},
                    "content": false,
                    "permissions": false,
                    "mode": {"enum": ["copy", "symlink-each"]},
                    "exclude": {},
                    "manifest": {},
                    "block": false,
                    "line": false,
                    "template": false,
                    "comment": false
                },
                "required": ["manifest"]
            },
            {"properties": {"manifest": false}}
        ]
    })
}

/// `dot_prefix` applies to directory walks only.
fn rule_4() -> Value {
    json!({
        "if": {"properties": {"dot_prefix": {"const": true}}, "required": ["dot_prefix"]},
        "then": {
            "properties": {
                "content": false,
                "mode": {"enum": ["copy", "symlink-each"]},
                "block": false,
                "line": false,
                "template": false,
                "comment": false
            },
            "anyOf": [
                {"required": ["source"]},
                {"required": ["mode"]},
                {"properties": {"permissions": false}}
            ]
        }
    })
}

/// `permissions` applies to copy, template and inline content, to a merge that creates its
/// target, or on its own to an existing target.
fn rule_5() -> Value {
    json!({
        "oneOf": [
            {
                "properties": {
                    "mode": {"enum": ["copy", "template", "fnox"]},
                    "block": false,
                    "comment": false
                },
                "required": ["permissions"],
                "anyOf": [
                    {"required": ["source"]},
                    {"required": ["content"]},
                    {"required": ["mode"]},
                    {"properties": {"exclude": false, "manifest": false, "encrypt": false}}
                ],
                "allOf": [
                    {"anyOf": [{"properties": {"template": false}}, {"required": ["merge"]}]}
                ]
            },
            {"properties": {"permissions": false}}
        ]
    })
}

/// `content`, `line` and the other keys exclude each other.
fn rule_6() -> Value {
    json!({
        "oneOf": [
            {
                "properties": {
                    "source": false,
                    "manifest": false,
                    "mode": false,
                    "exclude": false,
                    "block": false,
                    "line": false,
                    "position": false,
                    "template": false,
                    "comment": false
                },
                "required": ["content"]
            },
            {
                "properties": {
                    "content": false,
                    "permissions": false,
                    "mode": false,
                    "exclude": false,
                    "source": false,
                    "block": false,
                    "template": false,
                    "comment": false
                },
                "required": ["line"]
            },
            {"properties": {"content": false, "line": false, "position": false}}
        ]
    })
}

/// `include` applies to track modes only.
fn rule_7() -> Value {
    json!({
        "oneOf": [
            {
                "properties": {"mode": {"enum": ["track", "track-local"]}},
                "required": ["include", "mode"]
            },
            {"properties": {"include": false}}
        ]
    })
}

/// `depends` orders whole-file deployment, so an edit or a track entry takes none.
fn rule_12() -> Value {
    json!({
        "if": {"required": ["depends"]},
        "then": {
            "properties": {
                "block": false,
                "line": false,
                "mode": {"not": {"enum": ["track", "track-local"]}}
            }
        }
    })
}

/// `requires_tools` delays writing an entry, and a track entry writes nothing.
fn rule_16() -> Value {
    json!({
        "if": {"properties": {"mode": {"enum": ["track", "track-local"]}}, "required": ["mode"]},
        "then": {"properties": {"requires_tools": {"const": false}}}
    })
}

/// `allow_plaintext` applies to track modes only.
fn rule_8() -> Value {
    json!({
        "oneOf": [
            {
                "properties": {"mode": {"enum": ["track", "track-local"]}},
                "required": ["allow_plaintext", "mode"]
            },
            {"properties": {"allow_plaintext": false}}
        ]
    })
}

/// `format` names the format of a merge, so it takes `merge = true` or `"missing"`.
fn rule_10() -> Value {
    json!({
        "anyOf": [
            {"properties": {"format": false}},
            {"properties": {"merge": {"enum": [true, "missing"]}}, "required": ["merge"]}
        ]
    })
}

/// `prune` removes keys a merge enforced, which only `merge = true` does.
fn rule_15() -> Value {
    json!({
        "anyOf": [
            {"properties": {"prune": false}},
            {"properties": {"merge": {"const": true}}, "required": ["merge"]}
        ]
    })
}

/// `create_if_missing` applies to copy, template and inline content.
fn rule_9() -> Value {
    json!({
        "anyOf": [
            {"properties": {"create_if_missing": {"const": false}}},
            {
                "properties": {
                    "mode": {"enum": ["copy", "template"]},
                    "block": false,
                    "line": false,
                    "template": false,
                    "comment": false
                },
                "anyOf": [
                    {"required": ["source"]},
                    {"required": ["content"]},
                    {"required": ["mode"]}
                ]
            }
        ]
    })
}

/// `fnox` writes the file fnox stores for the target, so it takes no source,
/// inline content, edit, or directory key.
fn rule_11() -> Value {
    json!({
        "if": {"properties": {"mode": {"const": "fnox"}}, "required": ["mode"]},
        "then": {
            "properties": {
                "source": false,
                "content": false,
                "exclude": false,
                "manifest": false,
                "remove_empty": false,
                "create_if_missing": false,
                "dot_prefix": {"const": false},
                "relative": {"const": false},
                "main_checkout": {"const": false},
                "encrypt": {"const": false},
                "merge": false,
                "format": false,
                "block": false,
                "line": false,
                "position": false,
                "template": false,
                "comment": false
            }
        }
    })
}

/// `merge = "union"` is how a tracked file is synchronized, not an edit.
fn rule_14() -> Value {
    json!({
        "if": {"properties": {"merge": {"const": "union"}}, "required": ["merge"]},
        "then": {
            "properties": {
                "mode": {"const": "track"},
                "encrypt": {"const": false},
                "block": false,
                "line": false,
                "position": false,
                "template": false,
                "comment": false
            },
            "required": ["mode"]
        }
    })
}

/// `merge`: `true`, `"missing"`, or `"union"`.
pub(crate) fn merge(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"oneOf": [
        {"type": "boolean"},
        {"enum": [super::MergeSetting::MISSING, super::MergeSetting::UNION]}
    ]})
}

/// A group entry's `merge`: groups hold no tracked entries, so no `"union"`.
pub(crate) fn group_merge(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"oneOf": [{"type": "boolean"}, {"const": super::MergeSetting::MISSING}]})
}

/// A variant's `os`: one name or a list of them.
pub(crate) fn one_or_many_strings(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"oneOf": [{"type": "string"}, {"type": "array", "items": {"type": "string"}}]})
}

/// A group entry written as a table, checked when mise expands the group.
pub(crate) fn any_table(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"type": "object"})
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::dotfiles::{DotfileGroupEntryTableDecl, DotfileTableDecl};
    use crate::schema::property_enum;

    /// The strings a schema names with `const` or `enum`, at any depth.
    fn strings(schema: &Value, out: &mut BTreeSet<String>) {
        match schema {
            Value::Object(object) => {
                for (keyword, value) in object {
                    match (keyword.as_str(), value) {
                        ("const", Value::String(name)) => {
                            out.insert(name.clone());
                        }
                        ("enum", Value::Array(names)) => {
                            out.extend(names.iter().filter_map(Value::as_str).map(str::to_string));
                        }
                        _ => strings(value, out),
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|item| strings(item, out)),
            _ => {}
        }
    }

    /// The values the rules name for `key`, wherever a rule constrains it.
    fn named(rules: &Value, key: &str, out: &mut BTreeSet<String>) {
        match rules {
            Value::Object(object) => {
                if let Some(schema) = object.get("properties").and_then(|keys| keys.get(key)) {
                    strings(schema, out);
                }
                object.values().for_each(|value| named(value, key, out));
            }
            Value::Array(items) => items.iter().for_each(|item| named(item, key, out)),
            _ => {}
        }
    }

    /// A rule that names a mode or a merge setting the declaration types do not list never
    /// applies to a value an editor offers.
    #[test]
    fn the_rules_name_declared_values() {
        let mut schema = json_schema!({});
        entry_rules(&mut schema);
        let rules = schema.to_value();
        for key in [
            "mode", "merge", "format", "manifest", "position", "template",
        ] {
            let mut values = BTreeSet::new();
            named(&rules, key, &mut values);
            for declared in [
                property_enum::<DotfileTableDecl>(key),
                property_enum::<DotfileGroupEntryTableDecl>(key),
            ] {
                assert!(
                    values.is_subset(&declared),
                    "the rules name {key} values {values:?}, the declaration {declared:?}"
                );
            }
        }
        let mut modes = BTreeSet::new();
        named(&rules, "mode", &mut modes);
        assert!(modes.contains("fnox"), "the rules were not read: {modes:?}");
    }
}
