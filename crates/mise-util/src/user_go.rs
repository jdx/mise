//! What the user has set for Go, for each mise that this one or its commands start.
//!
//! These settings decide which module names mise may send to the public Go proxy. A project's
//! `[env]`, a task or a flake shell replaces them for a command, and `__MISE_DIFF` doesn't
//! always undo that. So mise puts what the user had in its own environment when it starts
//! ([hand_on]), and in [crate::env::PRISTINE_ENV], from which it builds each environment that
//! doesn't inherit its own. Nothing that starts a command has to think of it.
//!
//! Only `deny_env` leaves it out, see [behind_deny_env]. A nested mise adds to the list and
//! never takes anything from it: what one environment keeps private stays private below it.
use crate::env_diff::EnvMap;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock as Lazy;

/// A JSON list with the variables of each environment, the outermost first. Neither `[env]`
/// nor a flake shell can set it.
pub const HANDED_ON: &str = "__MISE_USER_GO";

/// The variables that decide.
const SETTINGS: [&str; 4] = ["GOPROXY", "GOPRIVATE", "GONOPROXY", "GOENV"];

/// Those of them that list private modules.
pub const LISTS: [&str; 2] = [SETTINGS[1], SETTINGS[2]];

/// Those with the ones that say where the file of `go env -w` is.
pub const NAMES: [&str; 6] = [
    SETTINGS[0],
    SETTINGS[1],
    SETTINGS[2],
    SETTINGS[3],
    "HOME",
    "XDG_CONFIG_HOME",
];

/// What one environment has.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Layer {
    /// Those of [NAMES] that are set, without any password.
    #[serde(default, skip_serializing_if = "EnvMap::is_empty")]
    pub env: EnvMap,
    /// A variable that `deny_env` keeps from the command, whose value nobody knows here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<String>,
}

impl Layer {
    fn new(env: &EnvMap) -> Self {
        let own = |name: &&str| Some((name.to_string(), without_password(name, env.get(*name)?)));
        Self {
            env: NAMES.iter().filter_map(own).collect(),
            hidden: None,
        }
    }

    /// Whether it has any setting, or a file that may have some.
    fn matters(&self) -> bool {
        let dirs = [
            ("XDG_CONFIG_HOME", "go/env"),
            ("HOME", ".config/go/env"),
            ("HOME", "Library/Application Support/go/env"),
        ];
        let set = |name: &str| self.env.get(name).filter(|value| !value.is_empty());
        SETTINGS.iter().any(|name| set(name).is_some())
            || dirs.iter().any(|(name, file)| {
                set(name).is_some_and(|dir| std::path::Path::new(dir).join(file).exists())
            })
    }
}

/// [HANDED_ON] for whatever this process starts. None if the user has no Go settings.
pub(crate) static VALUE: Lazy<Option<String>> = Lazy::new(|| {
    if cfg!(windows) {
        // Nothing there gets Go modules for a flake.
        return None;
    }
    let inherited = std::env::var(HANDED_ON).ok();
    add(inherited, &crate::env::pristine_vars(&NAMES))
});

/// Put it in the environment of this process. Call this before there are other threads.
pub fn hand_on() {
    if let Some(value) = &*VALUE {
        crate::env::set_var(HANDED_ON, value);
    }
}

fn add(inherited: Option<String>, user: &EnvMap) -> Option<String> {
    let own = Layer::new(user);
    let Ok(mut layers) = parse(inherited.as_deref()) else {
        // Whoever reads it says so, and sends nothing.
        return inherited;
    };
    if own.matters() && !layers.contains(&own) {
        layers.push(own);
    }
    if layers.is_empty() {
        return None;
    }
    serde_json::to_string(&layers).ok()
}

fn parse(value: Option<&str>) -> serde_json::Result<Vec<Layer>> {
    match value {
        Some(value) if !value.is_empty() => serde_json::from_str(value),
        _ => Ok(vec![]),
    }
}

/// The environments around this one, the outermost first, without the user's own if that is
/// the same.
pub fn around() -> serde_json::Result<Vec<Layer>> {
    let mut layers = parse(VALUE.as_deref())?;
    let own = Layer::new(&crate::env::PRISTINE_ENV);
    if layers.last() == Some(&own) {
        layers.pop();
    }
    Ok(layers)
}

/// [HANDED_ON] for a command that gets only the variables that `keeps` allows. It doesn't
/// learn the values of the others from it, only that there is one.
pub(crate) fn behind_deny_env(value: &str, keeps: impl Fn(&str) -> bool) -> String {
    let Ok(mut layers) = parse(Some(value)) else {
        // As unreadable as before.
        return "?".into();
    };
    for layer in &mut layers {
        let set = |name: &&&str| layer.env.get(**name).is_some_and(|value| !value.is_empty());
        if let Some(name) = SETTINGS.iter().filter(set).find(|name| !keeps(name)) {
            *layer = Layer {
                env: EnvMap::new(),
                hidden: Some(name.to_string()),
            };
        }
    }
    layers.dedup();
    serde_json::to_string(&layers).unwrap_or_else(|_| "?".into())
}

/// Which of [NAMES] the text of an env file, of any format, assigns, if any. This reads the file
/// without running or decrypting anything, so it doesn't know the value.
pub fn assigned_in(text: &str) -> Option<&'static str> {
    static ASSIGNED: Lazy<regex::Regex> = Lazy::new(|| {
        let names = NAMES.join("|");
        regex::Regex::new(&format!(r#"(?m)(?:^|[\s{{,"'])({names})["']?\s*[=:]"#)).unwrap()
    });
    let name = ASSIGNED.captures(text)?.get(1)?.as_str();
    NAMES.into_iter().find(|known| *known == name)
}

/// The value of a variable without what may be a secret. It never allows more than before.
fn without_password(name: &str, value: &str) -> String {
    match name {
        "GOPROXY" => first_proxy(value),
        name if LISTS.contains(&name) => patterns(value),
        _ => value.into(),
    }
}

/// The first entry of `GOPROXY`, the only one that matters here, as a scheme and host.
fn first_proxy(value: &str) -> String {
    // Go knows no such word, so this is another proxy for whoever reads it.
    let unknown = || "hidden".to_string();
    let mut entries = value.split([',', '|']).map(str::trim);
    let Some(first) = entries.find(|entry| !entry.is_empty()) else {
        return if value.trim().is_empty() { "" } else { "," }.into();
    };
    if ["off", "direct"].contains(&first.to_ascii_lowercase().as_str()) {
        return first.into();
    }
    let (scheme, place) = first.split_once("://").unwrap_or(("https", first));
    let scheme = scheme.to_ascii_lowercase();
    let end = place.find(['/', '?', '#']).unwrap_or(place.len());
    let (authority, path) = place.split_at(end);
    let (login, host) = match authority.rsplit_once('@') {
        Some((_, host)) => (true, host),
        None => (false, authority),
    };
    // A password can have an unescaped `/` or `,`, and then the host isn't where it seems.
    let cut = path.contains('@') || entries.any(|entry| entry.contains('@'));
    let (label, port) = host.split_once(':').unwrap_or((host, "0"));
    let address = label.contains('.') || label == "localhost";
    let valid = |char: char| char.is_ascii_alphanumeric() || "-.".contains(char);
    if cut
        || !["http", "https"].contains(&scheme.as_str())
        || !address
        || !label.chars().all(valid)
        || port.parse::<u16>().is_err()
    {
        return unknown();
    }
    // The public proxy with a login or a path is another one.
    let rest = match login || !path.trim_end_matches('/').is_empty() {
        true => "/-",
        false => "",
    };
    format!("{scheme}://{host}{rest}")
}

/// A list of module paths. None of them has a `:` or `@`, so one that does is a URL. That
/// becomes the path it has, or `*` if it isn't clear.
pub fn patterns(value: &str) -> String {
    let entries: Vec<&str> = value.split(',').collect();
    let is_url = |entry: &&str| entry.contains([':', '@']);
    let Some(from) = entries.iter().position(is_url) else {
        return value.into();
    };
    let to = entries.iter().rposition(is_url).unwrap_or(from);
    // A password can have an unescaped `,`, so everything between them may be a part of it.
    let place = entries[from].rsplit(['@', ':']).next().unwrap_or("");
    let place = place.trim_start_matches('/').trim();
    let valid = |char: char| char.is_ascii_alphanumeric() || "-._~/*".contains(char);
    let one = from == to && place.contains('.') && place.chars().all(valid);
    // It was meant to keep something private, and nobody knows what.
    let place = if one { place } else { "*" };
    let mut kept = entries[..from].to_vec();
    kept.push(place);
    kept.extend(&entries[to + 1..]);
    kept.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> EnvMap {
        let own = |(name, value): &(&str, &str)| (name.to_string(), value.to_string());
        pairs.iter().map(own).collect()
    }

    #[test]
    fn a_nested_mise_only_adds_layers() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().to_str().unwrap();
        assert_eq!(add(None, &map(&[("HOME", home), ("X", "1")])), None);
        assert_eq!(add(None, &map(&[("GOPRIVATE", "")])), None);
        let user = map(&[("GOPRIVATE", "a.example"), ("X", "1")]);
        let first = add(None, &user).unwrap();
        assert_eq!(first, r#"[{"env":{"GOPRIVATE":"a.example"}}]"#);
        // Nothing takes it away, and it is there once.
        let empty = map(&[("GOPRIVATE", "")]);
        for env in [&user, &empty, &map(&[])] {
            assert_eq!(add(Some(first.clone()), env), Some(first.clone()));
        }
        let second = add(Some(first), &map(&[("GOPRIVATE", "b.example")])).unwrap();
        assert_eq!(parse(Some(&second)).unwrap().len(), 2);
        assert!(second.starts_with(r#"[{"env":{"GOPRIVATE":"a.example"}}"#));
        // What nobody can read stays, so that nothing is sent.
        assert_eq!(add(Some("?".into()), &user), Some("?".into()));
    }

    #[test]
    fn the_file_of_go_env_counts() {
        let home = tempfile::tempdir().unwrap();
        let env = map(&[("HOME", home.path().to_str().unwrap())]);
        assert_eq!(add(None, &env), None);
        std::fs::create_dir_all(home.path().join(".config/go")).unwrap();
        std::fs::write(home.path().join(".config/go/env"), "").unwrap();
        assert!(add(None, &env).unwrap().contains("HOME"));
    }

    #[test]
    fn deny_env_hides_values_but_not_that_there_are_some() {
        let user = map(&[("GOPRIVATE", "a.example"), ("HOME", "/h")]);
        let value = add(None, &user).unwrap();
        assert_eq!(behind_deny_env(&value, |_| true), value);
        let hidden = r#"[{"hidden":"GOPRIVATE"}]"#;
        assert_eq!(behind_deny_env(&value, |name| name == "HOME"), hidden);
        // It stays when it is handed on again.
        assert_eq!(add(Some(hidden.into()), &map(&[])), Some(hidden.into()));
    }

    #[test]
    fn a_setting_is_found_in_the_text_of_an_env_file() {
        for text in [
            "A=1\nGOPRIVATE=a",
            "export GOPRIVATE = a",
            r#"{"A": 1, "GOPRIVATE": "a"}"#,
            "GOPRIVATE: a",
        ] {
            assert_eq!(assigned_in(text), Some("GOPRIVATE"), "{text}");
        }
        for text in [
            "A=$HOME/bin",
            "MY_GOPRIVATE=a",
            "B=${HOME}:x",
            "GOPRIVATE_X=1",
        ] {
            assert_eq!(assigned_in(text), None, "{text}");
        }
    }

    #[test]
    fn no_password_is_handed_on() {
        for (value, handed_on) in [
            ("", ""),
            (",", ","),
            ("off", "off"),
            ("direct,https://a.example", "direct"),
            (
                "https://proxy.golang.org|direct",
                "https://proxy.golang.org",
            ),
            ("proxy.golang.org/", "https://proxy.golang.org"),
            ("http://proxy.golang.org", "http://proxy.golang.org"),
            (
                "https://u:secret@proxy.golang.org",
                "https://proxy.golang.org/-",
            ),
            (
                "https://proxy.golang.org/secret",
                "https://proxy.golang.org/-",
            ),
            ("https://a.example:8080/", "https://a.example:8080"),
            ("https://u:secret@a.example,off", "https://a.example/-"),
            ("https://a.example?token=secret", "https://a.example/-"),
            ("https://u:se/secret@a.example", "hidden"),
            ("https://u:se,secret@a.example", "hidden"),
            ("https://u:1/secret@a.example", "hidden"),
            ("https://u.example:1,secret@a.example", "hidden"),
            ("secret", "hidden"),
            ("file:///secret", "hidden"),
        ] {
            assert_eq!(first_proxy(value), handed_on, "{value}");
        }
        for (value, handed_on) in [
            ("a.example/*, b.example,", "a.example/*, b.example,"),
            ("goog*/s?lex", "goog*/s?lex"),
            (
                "a.example,https://u:secret@b.example/x",
                "a.example,b.example/x",
            ),
            ("https://b.example", "b.example"),
            (
                "a.example,https://u:se,secret,x@b.example,c.example",
                "a.example,*,c.example",
            ),
            ("u:secret", "*"),
            ("https://b.example?token=secret", "*"),
        ] {
            assert_eq!(patterns(value), handed_on, "{value}");
        }
    }
}
