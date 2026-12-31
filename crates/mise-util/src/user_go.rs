//! Whether a mise that another one started still has the user's Go settings.
//!
//! These settings decide which module names mise may send to the public Go proxy. A project's
//! `[env]`, a task, a flake shell or `deny_env` can replace them for a command. So mise puts a
//! fingerprint of what the user has in its own environment when it starts ([hand_on]), and in
//! [crate::env::PRISTINE_ENV], from which it builds each environment that doesn't inherit its
//! own. A mise that finds another fingerprint than its own settings give sends no name.
use crate::env_diff::{EnvDiff, EnvMap};
use std::borrow::Cow;
use std::collections::BTreeSet;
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

/// Variables that choose which mise configs count, and with them the Go settings in those. A
/// test in the Nix backend fails if one that mise reads for that is missing.
pub const CONFIGS: [&str; 25] = [
    "HOME",
    "XDG_CONFIG_HOME",
    "MISE_NO_CONFIG",
    "MISE_CONFIG_DIR",
    "MISE_CONFIG_FILE",
    "MISE_GLOBAL_CONFIG_FILE",
    "MISE_GLOBAL_CONFIG_ROOT",
    "MISE_SYSTEM_DIR",
    "MISE_SYSTEM_CONFIG_DIR",
    "MISE_SYSTEM_CONFIG_FILE",
    "MISE_IGNORED_CONFIG_PATHS",
    "MISE_CEILING_PATHS",
    "MISE_ENV_FILE",
    "MISE_ENV_CONF_D",
    "MISE_AUTO_ENV",
    "MISE_OVERRIDE_CONFIG_FILENAMES",
    "MISE_DEFAULT_CONFIG_FILENAME",
    // mise reads a config with such a name as `.tool-versions`.
    "MISE_OVERRIDE_TOOL_VERSIONS_FILENAMES",
    "MISE_DEFAULT_TOOL_VERSIONS_FILENAME",
    // These have the list of ignored configs.
    "XDG_STATE_HOME",
    "MISE_STATE_DIR",
    // In what mise runs, the user's MISE_ENV wins over `[env]`, and mise doesn't record the one it
    // sets as a change. So it differs only in an activated shell, where `[env]` replaces it.
    "MISE_ENV",
    "MISE_PROFILE",
    "MISE_ENVIRONMENT",
    // It lets a config count that the user once said no to.
    "MISE_TRUSTED_CONFIG_PATHS",
];

/// [HANDED_ON] for whatever this process starts. None if the user has no Go settings.
pub(crate) static VALUE: Lazy<Option<String>> = Lazy::new(|| {
    if cfg!(windows) {
        // Nothing there gets Go modules for a flake.
        return None;
    }
    // Once something replaced the settings, that stays so for all below it.
    (INHERITED.clone()).or_else(|| fingerprint(&crate::env::pristine_vars(&NAMES)))
});

/// What the mise around this one handed on. [hand_on] reads it before it sets it.
static INHERITED: Lazy<Option<String>> = Lazy::new(|| {
    let value = std::env::var_os(HANDED_ON).filter(|value| !value.is_empty())?;
    Some(value.to_string_lossy().into())
});

/// Variables of what mise runs, such as a task, a hook or a flake shell. Each of these can set
/// variables that a mise in it can't tell from the user's.
const RUN_BY_MISE: [&str; 7] = [
    "MISE_PROJECT_ROOT",
    "MISE_CONFIG_ROOT",
    "MISE_TASK_NAME",
    "MISE_TASK_PGID_MANAGED",
    "MISE_TOOL_NAME",
    "MISE_FLAKE",
    "__MISE_FLAKE_PROJECT",
];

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

/// Whether one of [SETTINGS] has a value in the user's own environment, for a process that is not
/// [replaced]. If that is not sure, it has none: a mise with Go settings of the user hands them
/// on, so without that, a value in what mise runs came from somewhere else.
pub fn is_own(name: &str) -> bool {
    let is_set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    (crate::env::pristine_vars(&[name]).get(name)).is_some_and(|value| !value.is_empty())
        && (INHERITED.is_some() || !RUN_BY_MISE.into_iter().any(is_set))
}

/// Whether a variable can choose configs. Any of mise that is not known to be harmless counts.
fn can_choose_configs(name: &str) -> bool {
    // mise sets the first itself for a flake shell, and nixpkgs' mkShell the second. mise doesn't
    // read that one.
    let harmless = ["MISE_FLAKE", "XDG_DATA_DIRS"].contains(&name);
    CONFIGS.contains(&name) || !harmless && (name.starts_with("MISE_") || name.starts_with("XDG_"))
}

/// Note in the diff for a mise in a command which of [CONFIGS] its environment lacks. The diff has
/// no other removed variables, as they can be secrets.
pub fn note_removed(diff: &mut EnvDiff, pristine: &EnvMap, removed: &BTreeSet<String>) {
    for name in CONFIGS.into_iter().filter(|name| removed.contains(*name)) {
        if let Some(value) = pristine.get(name).filter(|_| !diff.new.contains_key(name)) {
            diff.old.insert(name.into(), value.clone());
        }
    }
}

/// A variable that can choose configs, if the `[env]` of a config set or removed it for this
/// process. This doesn't see what a task or `deny_env` does.
pub fn changed_config() -> Option<&'static str> {
    let diff = &crate::env::__MISE_DIFF;
    let others = (diff.old.keys().chain(diff.new.keys())).map(String::as_str);
    let names: Vec<&'static str> = (CONFIGS.into_iter().chain(others))
        .filter(|name| can_choose_configs(name))
        .collect();
    let before = crate::env::pristine_vars(&names);
    let now = |name: &str| std::env::var_os(name).map(crate::env::text_of);
    names.into_iter().find(|name| {
        let default = match *name {
            "XDG_CONFIG_HOME" => ".config",
            "XDG_STATE_HOME" => ".local/state",
            // More trust hides nothing, and projects set this for their worktrees.
            "MISE_TRUSTED_CONFIG_PATHS" if !before.contains_key(*name) => return false,
            _ => return now(name).as_ref() != before.get(*name),
        };
        // Many set these to what they are anyway.
        let folder = |value: Option<String>, home: Option<String>| {
            (value
                .filter(|value| !value.is_empty())
                .map(crate::file::replace_path))
            .or_else(|| Some(PathBuf::from(home?).join(default)))
        };
        let before = |name: &str| before.get(name).cloned();
        folder(now(name), now("HOME")) != folder(before(name), before("HOME"))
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

/// Which of [NAMES] the text of an env file, of any format, assigns, each as often as it does. This
/// reads the text without running or decrypting anything, so it doesn't know the values.
pub fn assigned_in(text: &str) -> Vec<&'static str> {
    static ASSIGNED: Lazy<regex::Regex> = Lazy::new(|| {
        let names = NAMES.join("|");
        regex::Regex::new(&format!(r#"(?m)(?:^|[\s{{,"'])({names})["']?\s*[=:]"#)).unwrap()
    });
    (ASSIGNED.captures_iter(text))
        .filter_map(|found| NAMES.into_iter().find(|name| *name == &found[1]))
        .collect()
}

/// The text of a JSON, YAML or TOML file with the characters that it has as numbers, since a name
/// can be written that way, too.
pub fn without_escapes(text: &str) -> Cow<'_, str> {
    static ESCAPE: Lazy<regex::Regex> = Lazy::new(|| {
        regex::Regex::new(r"\\(?:x([[:xdigit:]]{2})|u([[:xdigit:]]{4})|U([[:xdigit:]]{8}))")
            .unwrap()
    });
    ESCAPE.replace_all(text, |found: &regex::Captures| {
        let number = found
            .iter()
            .skip(1)
            .flatten()
            .next()
            .map_or("", |hex| hex.as_str());
        let char = u32::from_str_radix(number, 16)
            .ok()
            .and_then(char::from_u32);
        char.map_or_else(|| found[0].to_string(), String::from)
    })
}

/// The text of a dotenv file without the lines that assign one of [NAMES] a value of ordinary
/// characters only.
pub fn without_plain_lines(text: &str) -> String {
    static PLAIN: Lazy<regex::Regex> = Lazy::new(|| {
        let names = NAMES.join("|");
        let value = r"[\w.,:/@%+|*?-]*";
        let quoted = r"[\w.,:/@%+|*? -]*";
        regex::Regex::new(&format!(
            r#"(?m)^[ \t]*(?:export[ \t]+)?(?:{names})=(?:{value}|"{quoted}"|'{quoted}')[ \t\r]*$"#
        ))
        .unwrap()
    });
    PLAIN.replace_all(text, "").into()
}

/// Whether each line of a dotenv file is empty, a comment or one assignment that ends there. A
/// carriage return alone also ends a line for the parser, which is unusual enough to say no.
pub fn has_only_whole_lines(text: &str) -> bool {
    static WHOLE: Lazy<regex::Regex> = Lazy::new(|| {
        // A quote further inside of a value never goes on in the next line.
        let value = r#"[^\s"'\\](?:.*[^\\])?|"(?:[^"\\]|\\.)*"|'[^']*'"#;
        regex::Regex::new(&format!(
            r"^(?:#.*|(?:export\s+)?[\w.-]+\s*=\s*(?:{value})?(?:\s+#.*)?)?$"
        ))
        .unwrap()
    });
    (text.lines()).all(|line| !line.contains('\r') && WHOLE.is_match(line.trim()))
}

/// The text of a dotenv file without the lines that are comments.
pub fn without_comments(text: &str) -> String {
    static COMMENT: Lazy<regex::Regex> =
        Lazy::new(|| regex::Regex::new(r"(?m)^[ \t]*#[^\r\n]*").unwrap());
    COMMENT.replace_all(text, "").into()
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
        && (entry.contains('@') || whole)
        // With a login, a comma could also be a part of it.
        && !(list.contains('@') && list.contains(','));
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

    #[cfg(unix)]
    #[test]
    fn a_value_that_is_no_text_is_like_no_other() {
        use std::os::unix::ffi::OsStringExt;
        let print = |value: Vec<u8>| {
            let value = crate::env::text_of(std::ffi::OsString::from_vec(value));
            fingerprint(&map(&[("GOPRIVATE", &value)]))
        };
        assert_ne!(print(b"a\xff".into()), print("a\u{fffd}".into()));
        assert_ne!(print(b"a\xff".into()), print(b"a\xfe".into()));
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
        assert_eq!(assigned_in("GOPRIVATE=a\nGOPRIVATE=b").len(), 2);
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
    fn a_name_with_characters_as_numbers_is_found() {
        for text in [
            r#"{"\u0047OPRIVATE": "a"}"#,
            r#"{"GO\u0050\u0052IVATE": "a"}"#,
            r#""\x47OPRIVATE": a"#,
            r#""\U00000047OPRIVATE" = "a""#,
        ] {
            assert!(assigned_in(text).is_empty(), "{text}");
            assert_eq!(assigned_in(&without_escapes(text)), ["GOPRIVATE"], "{text}");
        }
        // Nothing that is a character.
        for text in [r"\ud800", r"\u12", r"\Uffffffff", "a"] {
            assert_eq!(without_escapes(text), text);
        }
    }

    #[test]
    fn only_lines_with_one_meaning_count() {
        for text in [
            "GOPRIVATE=a.example/*,b.example",
            "export GOPRIVATE='a.example, b.example'\r\nGOPROXY=\"https://a.example|direct\"",
            "  # GOPRIVATE=$X\nGOPRIVATE=",
        ] {
            assert!(
                assigned_in(&without_plain_lines(&without_comments(text))).is_empty(),
                "{text}"
            );
        }
        for text in [
            "GOPRIVATE=$X",
            "GOPRIVATE=\"\n${X}\n\"",
            "GOPRIVATE='a\nb'",
            "GOPRIVATE=a\\\nb",
            "GOPRIVATE=`x`",
            "GOPRIVATE={{ env.X }}",
            "GOPRIVATE=ENC[a]",
            "GOPRIVATE=a # b",
            "GOPRIVATE = a",
            "GOPRIVATE\n=a",
            "GOPRIVATE=a b",
        ] {
            assert!(
                !assigned_in(&without_plain_lines(text)).is_empty(),
                "{text}"
            );
        }
        for text in ["# c\rGOPRIVATE=a", "# c\r# d\rGOPRIVATE=a\n"] {
            assert_eq!(
                assigned_in(&without_comments(text)),
                ["GOPRIVATE"],
                "{text}"
            );
        }
        for text in [
            "",
            "# it's\n\nA=1\r\nexport B = 'a b' # c\nC=\"a\\\"b $D\"\nD=it's ${A}:{{ x }}\nE=",
        ] {
            assert!(has_only_whole_lines(text), "{text}");
        }
        for text in [
            "A",
            "BROKEN line",
            "A='\n'",
            "A=\"b\nc\"",
            "A=b\\\nc",
            "A=\"b\\\"",
            "A: b",
            "# c\rA=b",
        ] {
            assert!(!has_only_whole_lines(text), "{text}");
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
            "https://u:pa@ss.word,rest@b.example",
            "a.example,https://u:secret@b.example",
        ] {
            assert!(url_in(list).unwrap().contains("such as"), "{list}");
        }
    }
}
