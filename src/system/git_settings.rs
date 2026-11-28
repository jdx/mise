//! `[bootstrap.settings.git]`, which is built in: the user's global Git configuration, read and
//! written with `git config --global`. Git picks the file (`$GIT_CONFIG_GLOBAL`, `~/.gitconfig`,
//! or `$XDG_CONFIG_HOME/git/config`) and quotes the values, so mise never parses it.
//!
//! A value is a string, a boolean, an integer, or an array of one of them for a key Git allows
//! more than once, such as `safe.directory`. An array is every value the key has: values it does
//! not list are removed, and `[]` removes the key. Booleans and integers are read back with Git's
//! `--type`, so `yes` matches `true` and `1k` matches `1024`.

use std::process::{Command, Output};

use eyre::{Result, bail, eyre};
use indexmap::IndexMap;
use serde_json::Value as Json;

/// The section name, which no settings plugin can have.
pub(crate) const NAME: &str = "git";

/// Why the section cannot be applied here, if it cannot.
pub(crate) fn unavailable() -> Option<String> {
    mise_util::file::which_spawnable("git")
        .is_none()
        .then(|| "git was not found on PATH".to_string())
}

/// The current value of each key in `declared`, typed like its declared value. A key with no
/// value is left out, unless an array was declared: that reads as `[]`.
pub(crate) fn read(declared: &IndexMap<String, Json>) -> Result<IndexMap<String, Json>> {
    let mut current = IndexMap::new();
    for (key, value) in declared {
        if let Some(value) = read_key(key, &Declared::new(key, value)?)? {
            current.insert(key.clone(), value);
        }
    }
    Ok(current)
}

/// Sets each key to its declared value.
pub(crate) fn write<'a>(changes: impl IntoIterator<Item = (&'a str, &'a Json)>) -> Result<()> {
    for (key, value) in changes {
        let declared = Declared::new(key, value)?;
        if declared.multi {
            // `--unset-all` exits 5 when the key has no value.
            check(key, git().args(["--unset-all", "--", key]), &[0, 5])?;
            for value in &declared.values {
                check(key, git().args(["--add", "--", key, value]), &[0])?;
            }
        } else {
            check(
                key,
                git().args(["--replace-all", "--", key, &declared.values[0]]),
                &[0],
            )?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    String,
    Bool,
    Int,
}

impl Kind {
    fn of(value: &Json) -> Option<Self> {
        match value {
            Json::String(_) => Some(Self::String),
            Json::Bool(_) => Some(Self::Bool),
            Json::Number(n) if n.is_i64() => Some(Self::Int),
            _ => None,
        }
    }

    fn type_flag(self) -> Option<&'static str> {
        match self {
            Self::String => None,
            Self::Bool => Some("--type=bool"),
            Self::Int => Some("--type=int"),
        }
    }

    /// A value as `git config --type` prints it, or `None` when it is not of this kind.
    fn parse(self, raw: &str) -> Option<Json> {
        match self {
            Self::String => Some(Json::String(raw.to_string())),
            Self::Bool => match raw {
                "true" => Some(Json::Bool(true)),
                "false" => Some(Json::Bool(false)),
                _ => None,
            },
            Self::Int => raw.parse::<i64>().ok().map(Json::from),
        }
    }
}

/// A declared value as Git stores it.
#[derive(Debug, PartialEq)]
struct Declared {
    kind: Kind,
    values: Vec<String>,
    /// Declared as an array, so the values are every value the key has.
    multi: bool,
}

impl Declared {
    fn new(key: &str, value: &Json) -> Result<Self> {
        check_key(key)?;
        let (items, multi) = match value {
            Json::Array(items) => (items.iter().collect::<Vec<_>>(), true),
            value => (vec![value], false),
        };
        let mut kind = None;
        let mut values = vec![];
        for item in items {
            let Some(item_kind) = Kind::of(item) else {
                bail!(
                    "[bootstrap.settings.git]: {key} is {value}; a Git value is a string, a \
                     boolean, an integer, or an array of one of them (quote other numbers)"
                );
            };
            if kind.is_some_and(|kind| kind != item_kind) {
                bail!("[bootstrap.settings.git]: {key} mixes value types in {value}");
            }
            kind = Some(item_kind);
            values.push(match item {
                Json::String(s) => s.clone(),
                other => other.to_string(),
            });
        }
        Ok(Self {
            kind: kind.unwrap_or(Kind::String),
            values,
            multi,
        })
    }
}

/// Git's rule for a variable name: `section[.subsection].name`. The section and the name are
/// letters, digits and `-`, and the name starts with a letter; a subsection may hold anything but
/// a newline. Checked here because `git config --get-all` exits 1 for a bad name, which would
/// otherwise read as an unset key.
fn check_key(key: &str) -> Result<()> {
    let word = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    let valid = match (key.split_once('.'), key.rsplit_once('.')) {
        (Some((section, _)), Some((_, name))) => {
            word(section)
                && word(name)
                && name.starts_with(|c: char| c.is_ascii_alphabetic())
                && !key.contains('\n')
        }
        _ => false,
    };
    if !valid {
        bail!(
            "[bootstrap.settings.git]: {key:?} is not a Git config key, such as user.email or \
             url.<base>.insteadOf"
        );
    }
    Ok(())
}

fn read_key(key: &str, declared: &Declared) -> Result<Option<Json>> {
    let values = match get_all(key, declared.kind.type_flag())? {
        Got::Values(values) => values
            .into_iter()
            .map(|raw| declared.kind.parse(&raw).unwrap_or(Json::String(raw)))
            .collect(),
        Got::Unset => vec![],
        // Git cannot read a value as the declared type, such as `maybe` for a boolean: show it
        // as written, which differs from the declared value.
        Got::Failed(_) if declared.kind != Kind::String => match get_all(key, None)? {
            Got::Values(values) => values.into_iter().map(Json::String).collect(),
            Got::Unset => vec![],
            Got::Failed(err) => bail!("git config --global --get-all {key} failed: {err}"),
        },
        Got::Failed(err) => bail!("git config --global --get-all {key} failed: {err}"),
    };
    Ok(match (declared.multi, values.len()) {
        (false, 0) => None,
        (false, 1) => values.into_iter().next(),
        _ => Some(Json::Array(values)),
    })
}

enum Got {
    Values(Vec<String>),
    Unset,
    Failed(String),
}

fn get_all(key: &str, type_flag: Option<&str>) -> Result<Got> {
    let mut cmd = git();
    cmd.args(["--null", "--get-all"]);
    cmd.args(type_flag);
    cmd.args(["--", key]);
    let output = run(&mut cmd)?;
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Ok(match output.status.code() {
        Some(0) => Got::Values(split_null(&output.stdout)),
        Some(1) if stderr.is_empty() => Got::Unset,
        _ if stderr.is_empty() => Got::Failed(output.status.to_string()),
        _ => Got::Failed(stderr),
    })
}

/// `--null` ends every value with a NUL, so a value may hold a newline.
fn split_null(stdout: &[u8]) -> Vec<String> {
    stdout
        .split(|&b| b == 0)
        .map(|value| String::from_utf8_lossy(value).into_owned())
        .collect::<Vec<_>>()
        .split_last()
        .map(|(_, values)| values.to_vec())
        .unwrap_or_default()
}

/// `git config --global`, run outside any repository so a project's `.git/config` never applies.
fn git() -> Command {
    let mut cmd = Command::new("git");
    crate::git::detach_git_command(&mut cmd);
    cmd.args(["config", "--global"]);
    cmd
}

fn run(cmd: &mut Command) -> Result<Output> {
    cmd.output()
        .map_err(|err| eyre!("could not run git: {err}"))
}

fn check(key: &str, cmd: &mut Command, ok: &[i32]) -> Result<()> {
    let output = run(cmd)?;
    if output.status.code().is_some_and(|code| ok.contains(&code)) {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    bail!(
        "[bootstrap.settings.git]: setting {key} failed ({}): {}",
        output.status,
        stderr.trim()
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keys_follow_gits_variable_names() {
        for key in [
            "user.email",
            "init.defaultBranch",
            "url.git@github.com:.insteadOf",
            "includeIf.gitdir:~/work/.path",
            "hook.hk-pre-commit.command",
        ] {
            assert!(check_key(key).is_ok(), "{key}");
        }
        for key in [
            "user",
            ".email",
            "user.",
            "user.1st",
            "us er.email",
            "a.b\nc.d",
        ] {
            assert!(check_key(key).is_err(), "{key:?}");
        }
    }

    #[test]
    fn values_are_scalars_or_arrays_of_one_type() {
        let declared = Declared::new("safe.directory", &json!(["/a", "/b"])).unwrap();
        assert_eq!(
            declared,
            Declared {
                kind: Kind::String,
                values: vec!["/a".into(), "/b".into()],
                multi: true,
            }
        );
        let declared = Declared::new("core.bigFileThreshold", &json!(1024)).unwrap();
        assert_eq!(
            (declared.kind, declared.values),
            (Kind::Int, vec!["1024".into()])
        );
        let declared = Declared::new("safe.directory", &json!([])).unwrap();
        assert!(declared.multi && declared.values.is_empty());
        assert!(Declared::new("pack.ratio", &json!(1.5)).is_err());
        assert!(Declared::new("a.b", &json!([true, "x"])).is_err());
        assert!(Declared::new("a.b", &json!([[1]])).is_err());
    }

    #[test]
    fn typed_output_parses_to_the_declared_type() {
        assert_eq!(Kind::Bool.parse("true"), Some(json!(true)));
        assert_eq!(Kind::Bool.parse("yes"), None);
        assert_eq!(Kind::Int.parse("-3"), Some(json!(-3)));
        assert_eq!(Kind::Int.parse("1k"), None);
    }

    #[test]
    fn null_terminated_output_splits_into_values() {
        assert_eq!(split_null(b""), Vec::<String>::new());
        assert_eq!(split_null(b"a\0b\nc\0"), vec!["a", "b\nc"]);
        assert_eq!(split_null(b"\0"), vec![""]);
    }
}
