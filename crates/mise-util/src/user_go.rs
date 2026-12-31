//! Whether a mise that another one started still has the user's Go settings.
//!
//! These settings decide which module names mise may send to the public Go proxy. A project's
//! `[env]`, a task, a flake shell or `deny_env` can replace them for a command. So mise puts a
//! fingerprint of what the user has in its own environment when it starts ([hand_on]), and in
//! [crate::env::PRISTINE_ENV], from which it builds each environment that doesn't inherit its
//! own. A mise that finds another fingerprint than its own settings give sends no name.
use crate::env_diff::EnvMap;
use std::path::PathBuf;
use std::sync::LazyLock as Lazy;

/// The fingerprint. Neither `[env]` nor a flake shell can set it.
pub const HANDED_ON: &str = "__MISE_USER_GO";

/// The variables that decide.
pub const SETTINGS: [&str; 4] = ["GOPROXY", "GOPRIVATE", "GONOPROXY", "GOENV"];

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

/// Variables that choose which mise configs count, and with them the Go settings of the user's.
const CONFIGS: [&str; 9] = [
    "MISE_NO_CONFIG",
    "MISE_CONFIG_DIR",
    "MISE_GLOBAL_CONFIG_FILE",
    "MISE_GLOBAL_CONFIG_ROOT",
    "MISE_SYSTEM_CONFIG_DIR",
    "MISE_SYSTEM_CONFIG_FILE",
    "MISE_IGNORED_CONFIG_PATHS",
    "MISE_CEILING_PATHS",
    "MISE_ENV_FILE",
];

/// [HANDED_ON] for whatever this process starts. None if the user has no Go settings.
pub(crate) static VALUE: Lazy<Option<String>> = Lazy::new(|| {
    if cfg!(windows) {
        // Nothing there gets Go modules for a flake.
        return None;
    }
    // Once something replaced the settings, that stays so for all below it.
    let inherited = std::env::var_os(HANDED_ON).filter(|value| !value.is_empty());
    match inherited {
        Some(value) => Some(value.to_string_lossy().into()),
        None => fingerprint(&crate::env::pristine_vars(&NAMES)),
    }
});

/// Put it in the environment of this process. Call this before there are other threads.
pub fn hand_on() {
    if let Some(value) = &*VALUE {
        crate::env::set_var(HANDED_ON, value);
    }
}

/// Whether something between the user and this process replaced the user's Go settings.
pub fn replaced() -> bool {
    VALUE.is_some() && *VALUE != fingerprint(&crate::env::pristine_vars(&NAMES))
}

/// A variable that chooses configs, if the `[env]` of a project changed it for this process. This
/// doesn't see what a task or `deny_env` does.
pub fn changed_config() -> Option<&'static str> {
    let before = crate::env::pristine_vars(&CONFIGS);
    CONFIGS.into_iter().find(|name| {
        let now = std::env::var_os(name).map(|value| value.to_string_lossy().into_owned());
        now.as_ref() != before.get(*name)
    })
}

fn fingerprint(env: &EnvMap) -> Option<String> {
    let vars: Vec<_> = (SETTINGS.iter())
        .filter_map(|name| Some((name, env.get(*name).filter(|value| !value.is_empty())?)))
        .map(|(name, value)| (name, without_login(value)))
        .collect();
    let exists = |file: &PathBuf| file.try_exists().unwrap_or(true);
    let file = go_env_file(|name| env.get(name).cloned()).filter(exists);
    if vars.is_empty() && file.is_none() {
        return None;
    }
    let text = format!("{vars:?}{file:?}");
    Some(crate::hash::hash_sha256_to_str(&text))
}

/// A value without the login of a URL in it. Even a hash could give a short one away. What is
/// left still says whether the public proxy comes first.
fn without_login(value: &str) -> String {
    let Some((before, after)) = value.rsplit_once('@') else {
        return value.into();
    };
    let mut entries = before.split([',', '|']).map(str::trim);
    let first = entries.find(|entry| !entry.is_empty()).unwrap_or("");
    let first = first.trim_end_matches('/').to_ascii_lowercase();
    // The last entry ends in the login.
    let is_public = entries.next().is_some()
        && first.strip_prefix("https://").unwrap_or(&first) == "proxy.golang.org";
    format!("{}@{after}", if is_public { "public" } else { "" })
}

/// The file that `go env -w` writes in an environment, whether or not it is there.
pub fn go_env_file(var: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let var = |name: &str| var(name).filter(|value| !value.is_empty());
    if let Some(file) = var("GOENV") {
        return (file != "off").then(|| file.into());
    }
    let home = var("HOME").map(PathBuf::from);
    let dir = match var("XDG_CONFIG_HOME") {
        _ if cfg!(target_os = "macos") => home?.join("Library/Application Support"),
        Some(dir) => dir.into(),
        None => home?.join(".config"),
    };
    Some(dir.join("go/env"))
}

/// Which of [NAMES] the text of an env file, of any format, assigns. This reads the text without
/// running or decrypting anything, so it doesn't know the values.
pub fn assigned_in(text: &str) -> Vec<&'static str> {
    static ASSIGNED: Lazy<regex::Regex> = Lazy::new(|| {
        let names = NAMES.join("|");
        regex::Regex::new(&format!(r#"(?m)(?:^|[\s{{,"'])({names})["']?\s*[=:]"#)).unwrap()
    });
    let found: Vec<_> = (ASSIGNED.captures_iter(text))
        .filter_map(|found| Some(found.get(1)?.as_str()))
        .collect();
    let mut names = NAMES.to_vec();
    names.retain(|name| found.contains(name));
    names
}

/// If a list of private modules has a URL or a clone address, what to write instead. Go ignores
/// such an entry, but whoever wrote it meant to keep something private.
pub fn url_in(list: &str) -> Option<String> {
    // A module path has no `:` or `@`.
    let is_url = |entry: &&str| entry.contains([':', '@']) || entry.ends_with(".git");
    let entry = list.split(',').map(str::trim).find(is_url)?;
    let place = entry.split_once("://").map_or(entry, |(_, place)| place);
    let place = place.rsplit_once('@').map_or(place, |(_, place)| place);
    let path = match place.split_once(':') {
        // A port, or the path of `git@host:path`.
        Some((host, rest)) => {
            let rest = rest.trim_start_matches(|c: char| c.is_ascii_digit());
            format!("{host}/{}", rest.trim_start_matches('/'))
        }
        None => place.into(),
    };
    let path = path.trim_end_matches('/').trim_end_matches(".git");
    let valid = |c: char| c.is_ascii_alphanumeric() || "-._~/*".contains(c);
    // A password can have an unescaped `,` or `/`, and must not be shown.
    let whole = entry.contains("://") || !entry.contains(':');
    let is_clear = path
        .split('/')
        .next()
        .is_some_and(|host| host.contains('.'))
        && path.chars().all(valid)
        && (entry.contains('@') || whole && !list.contains('@'));
    Some(match is_clear {
        true => format!("Write {path} instead"),
        false => "Write a module path instead, such as git.example.com/team/*".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> EnvMap {
        let own = |(name, value): &(&str, &str)| (name.to_string(), value.to_string());
        pairs.iter().map(own).collect()
    }

    #[test]
    fn a_fingerprint_shows_a_change_and_no_login() {
        let print = |pairs: &[(&str, &str)]| fingerprint(&map(pairs));
        assert_eq!(print(&[("X", "1"), ("GOPRIVATE", "")]), None);
        let user = print(&[("GOPRIVATE", "a.example")]);
        assert!(
            user.as_ref()
                .is_some_and(|value| !value.contains("a.example"))
        );
        assert_eq!(print(&[("GOPRIVATE", "a.example"), ("X", "1")]), user);
        for other in [
            ("GOPRIVATE", "b.example"),
            ("GOPRIVATE", ""),
            ("GONOPROXY", "a.example"),
        ] {
            assert_ne!(print(&[other]), user);
        }
        for (value, left) in [
            ("https://u:se,cr/et@a.example", "@a.example"),
            ("https://token@a.example,off", "@a.example,off"),
            (
                "https://proxy.golang.org,https://u:p@a.example",
                "public@a.example",
            ),
            (
                "proxy.golang.org/|https://u:p@a.example",
                "public@a.example",
            ),
            ("https://a.example,https://u:p@a.example", "@a.example"),
            ("https://proxy.golang.org", "https://proxy.golang.org"),
        ] {
            assert_eq!(without_login(value), left);
        }
    }

    #[test]
    fn the_file_of_go_env_counts() {
        let home = tempfile::tempdir().unwrap();
        let env = map(&[("HOME", home.path().to_str().unwrap())]);
        assert_eq!(fingerprint(&env), None);
        let file = go_env_file(|name| env.get(name).cloned()).unwrap();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "").unwrap();
        assert!(fingerprint(&env).is_some());
    }

    #[test]
    fn a_setting_is_found_in_the_text_of_an_env_file() {
        for text in [
            "A=1\nGOPRIVATE=a",
            "export GOPRIVATE = a",
            r#"{"A": 1, "GOPRIVATE": "a"}"#,
            "GOPRIVATE: a",
        ] {
            assert_eq!(assigned_in(text), ["GOPRIVATE"], "{text}");
        }
        for text in [
            "A=$HOME/bin",
            "MY_GOPRIVATE=a",
            "B=${HOME}:x",
            "GOPRIVATE_X=1",
        ] {
            assert!(assigned_in(text).is_empty(), "{text}");
        }
    }

    #[test]
    fn a_url_is_no_module_path() {
        for list in ["", "none", "a.example/*, b.example,", "goog*/s?lex"] {
            assert_eq!(url_in(list), None, "{list}");
        }
        for (list, instead) in [
            ("a.example,https://b.example/x/*", "b.example/x/*"),
            ("git@b.example:x/*", "b.example/x/*"),
            ("ssh://git@b.example:22/x", "b.example/x"),
            ("https://u:secret@b.example", "b.example"),
            ("https://b.example/x/y.git", "b.example/x/y"),
            ("b.example/x/y.git", "b.example/x/y"),
        ] {
            let instead = format!("Write {instead} instead");
            assert_eq!(url_in(list), Some(instead), "{list}");
        }
        for list in [
            "u:secret",
            "https://b.example?t=secret",
            "https://u.se:c,ret@b.example",
        ] {
            assert!(url_in(list).unwrap().contains("such as"), "{list}");
        }
    }
}
