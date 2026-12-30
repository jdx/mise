//! What the user has set for Go, for a mise that a command starts.
//!
//! These settings decide which module names mise may send to the public Go proxy. A flake shell
//! that `--flake` selects, a task's `env` and the env of a hook replace them for the command, and
//! `__MISE_DIFF` doesn't undo that. So mise hands on what the user had.
use crate::env::PRISTINE_ENV;
use crate::env_diff::EnvMap;
use jdx_err::{Result, WrapErr};
use std::collections::BTreeSet;

/// A JSON list with the variables of each environment that was replaced.
const REPLACED_ENV: &str = "__MISE_USER_GO";

/// The variables that decide, with those that say where the file of `go env -w` is.
pub(crate) const NAMES: [&str; 6] = [
    "GOPROXY",
    "GOPRIVATE",
    "GONOPROXY",
    "GOENV",
    "HOME",
    "XDG_CONFIG_HOME",
];

/// The user's variables in the environments that a mise around this one replaced.
pub(crate) fn replaced() -> Result<Vec<EnvMap>> {
    match std::env::var_os(REPLACED_ENV) {
        Some(json) => serde_json::from_slice(json.as_encoded_bytes())
            .wrap_err_with(|| format!("reading {REPLACED_ENV}")),
        None => Ok(vec![]),
    }
}

/// Hand on what the user has set, if a command that gets `env` without `removed` sees
/// something else. Call this after the `__MISE_DIFF` of `env` was made.
pub fn hand_on(env: &mut EnvMap, removed: &BTreeSet<String>) {
    let inherited = |name: &str| std::env::var(name).ok();
    let Ok(replaced) = replaced() else {
        // Whoever reads it says so, and sends nothing.
        return;
    };
    if let Some(json) = with_replaced(replaced, env, removed, &PRISTINE_ENV, inherited) {
        env.insert(REPLACED_ENV.into(), json);
    }
}

fn with_replaced(
    mut replaced: Vec<EnvMap>,
    env: &EnvMap,
    removed: &BTreeSet<String>,
    user: &EnvMap,
    inherited: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let seen = |name: &str| match env.get(name) {
        Some(value) => Some(value.clone()),
        None if removed.contains(name) => None,
        None => inherited(name),
    };
    if NAMES
        .iter()
        .all(|name| seen(name).as_ref() == user.get(*name))
    {
        return None;
    }
    let own: EnvMap = NAMES
        .iter()
        .filter_map(|name| Some((name.to_string(), user.get(*name)?.clone())))
        .collect();
    if !replaced.contains(&own) {
        replaced.push(own);
    }
    serde_json::to_string(&replaced).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_a_command_would_not_see_is_handed_on() {
        let map = |pairs: &[(&str, &str)]| -> EnvMap {
            let own = |(name, value): &(&str, &str)| (name.to_string(), value.to_string());
            pairs.iter().map(own).collect()
        };
        let user = map(&[("GOPRIVATE", "a.example"), ("HOME", "/h"), ("X", "1")]);
        let none = BTreeSet::new();
        let hand_on = |replaced: Vec<EnvMap>, env: &EnvMap, removed: &BTreeSet<String>| {
            let inherited = |name: &str| user.get(name).cloned();
            with_replaced(replaced, env, removed, &user, inherited)
        };
        let own = r#"{"GOPRIVATE":"a.example","HOME":"/h"}"#;
        assert_eq!(hand_on(vec![], &map(&[("X", "2")]), &none), None);
        assert_eq!(hand_on(vec![], &user, &none), None);
        let empty = map(&[("GOPRIVATE", "")]);
        let json = hand_on(vec![], &empty, &none).unwrap();
        assert_eq!(json, format!("[{own}]"));
        let removed = BTreeSet::from(["GOPRIVATE".to_string()]);
        assert_eq!(hand_on(vec![], &map(&[]), &removed), Some(json.clone()));
        // Each environment around it stays, once.
        let outer = map(&[("GOPRIVATE", "b.example")]);
        let nested = hand_on(vec![outer], &empty, &none).unwrap();
        assert_eq!(nested, format!(r#"[{{"GOPRIVATE":"b.example"}},{own}]"#));
        let again = serde_json::from_str(&json).unwrap();
        assert_eq!(hand_on(again, &empty, &none), Some(json));
    }
}
