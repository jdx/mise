//! `[bootstrap.settings.git]`, which is built in: the user's global Git configuration, read and
//! written with `git config --global`. Git picks the file (`$GIT_CONFIG_GLOBAL`, `~/.gitconfig`,
//! or `$XDG_CONFIG_HOME/git/config`) and quotes the values, so mise never parses it.
//!
//! A value is a string, a boolean, an integer, or an array of one of them for a key Git allows
//! more than once, such as `safe.directory`. An array is every value the key has: values it does
//! not list are removed, and `[]` removes the key. Booleans and integers are read back with Git's
//! `--bool` and `--int`, so `yes` matches `true` and `1k` matches `1024`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use eyre::{Result, bail, eyre};
use indexmap::IndexMap;
use serde_json::Value as Json;

/// The section name, which no settings plugin can have.
pub(crate) const NAME: &str = "git";

/// The key a Git config key names: Git ignores case in the section and the variable name, but not
/// in a subsection, so `init.defaultBranch` and `INIT.defaultbranch` are one key and
/// `url.A.insteadOf` and `url.a.insteadOf` are two.
pub(crate) fn identity(key: &str) -> String {
    match (key.split_once('.'), key.rsplit_once('.')) {
        (Some((section, rest)), Some((_, name))) if rest.len() > name.len() => {
            let subsection = &rest[..rest.len() - name.len() - 1];
            format!(
                "{}.{subsection}.{}",
                section.to_ascii_lowercase(),
                name.to_ascii_lowercase()
            )
        }
        _ => key.to_ascii_lowercase(),
    }
}

/// The Git key that a value's path of TOML keys names. Each TOML level is one Git level, so a path
/// is a section and a name, with a subsection between them when there is one, and only the
/// subsection may hold a dot: `init.defaultBranch` or `url."git@github.com:".insteadOf`. A quoted
/// `"init.defaultBranch"` is one TOML key, and is rejected with the spelling to use instead.
pub(crate) fn key_from_path(path: &[String]) -> Result<String> {
    let structured = match path {
        [section, name] | [section, _, name] => !section.contains('.') && !name.contains('.'),
        _ => false,
    };
    if structured {
        return Ok(path.join("."));
    }
    let written = toml_path(path);
    let flat = path.join(".");
    let suggestion = match (flat.split_once('.'), flat.rsplit_once('.')) {
        (Some((section, rest)), Some((_, name))) if rest.len() > name.len() => {
            let subsection = &rest[..rest.len() - name.len() - 1];
            Some(toml_path(&[
                section.to_string(),
                subsection.to_string(),
                name.to_string(),
            ]))
        }
        (Some(_), _) => Some(flat.clone()),
        _ => None,
    };
    match suggestion {
        Some(suggestion) => bail!(
            "[bootstrap.settings.git]: {written} is not a Git config key as written; each TOML \
             key is one Git level, so write {suggestion}"
        ),
        None => bail!(
            "[bootstrap.settings.git]: {written} is not a Git config key, such as user.email or \
             url.\"<base>\".insteadOf"
        ),
    }
}

/// A path of TOML keys as TOML writes it, quoting the keys that need it.
fn toml_path(path: &[String]) -> String {
    let bare = |key: &str| {
        !key.is_empty()
            && key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    };
    path.iter()
        .map(|key| {
            if bare(key) {
                key.clone()
            } else {
                toml::Value::String(key.clone()).to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(".")
}

/// The `git` that reads and writes the global configuration.
pub(crate) struct GitConfig {
    git: PathBuf,
    path: Option<String>,
    /// `$GIT_CONFIG_GLOBAL` made absolute: Git runs from the home directory, but the user named
    /// the file from the directory mise runs in.
    global: Option<PathBuf>,
    /// The XDG file, when Git reads it besides the file `--global` names (see
    /// [`other_global_file`]).
    shadowed: Option<PathBuf>,
}

impl GitConfig {
    /// `git` as found on `path`, the `PATH` settings plugins get, which includes global
    /// `[tools]`; or why the section cannot be applied here.
    pub(crate) fn find(path: Option<&str>) -> std::result::Result<Self, String> {
        let dirs: Vec<PathBuf> = path
            .map(|path| std::env::split_paths(path).collect())
            .unwrap_or_default();
        let git = mise_util::file::which_spawnable_in("git", &dirs)
            .ok_or_else(|| "git was not found on PATH".to_string())?;
        // A relative PATH entry finds a relative git, which Git's working directory would change.
        let cwd = std::env::current_dir().ok();
        let absolute = |p: PathBuf| match &cwd {
            Some(cwd) if p.is_relative() => cwd.join(p),
            _ => p,
        };
        let global = std::env::var_os("GIT_CONFIG_GLOBAL").map(PathBuf::from);
        let shadowed = other_global_file(
            global.is_some(),
            &git_home(),
            std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
        );
        Ok(Self {
            git: absolute(git),
            path: path.map(str::to_string),
            global: global
                .filter(|global| !global.as_os_str().is_empty())
                .map(absolute),
            shadowed,
        })
    }

    /// The current value of each key in `declared`, typed like its declared value. A key with
    /// no value is left out, unless an array was declared: that reads as `[]`.
    pub(crate) fn read(&self, declared: &IndexMap<String, Json>) -> Result<IndexMap<String, Json>> {
        let mut current = IndexMap::new();
        for (key, value) in declared {
            if let Some(value) = self.read_key(key, &Declared::new(key, value)?)? {
                current.insert(key.clone(), value);
            }
        }
        Ok(current)
    }

    /// Sets each key to its declared value. Every value is checked before the first write, so a
    /// value Git cannot take never leaves a key half replaced.
    pub(crate) fn write<'a>(
        &self,
        changes: impl IntoIterator<Item = (&'a str, &'a Json)>,
    ) -> Result<()> {
        let changes = changes
            .into_iter()
            .map(|(key, value)| Ok((key, Declared::new(key, value)?)))
            .collect::<Result<Vec<_>>>()?;
        for (key, declared) in changes {
            if declared.multi {
                // `--unset-all` exits 5 when the key has no value.
                self.check(key, self.git().args(["--unset-all", "--", key]), &[0, 5])?;
                for value in &declared.values {
                    self.check(key, self.git().args(["--add", "--", key, value]), &[0])?;
                }
            } else {
                self.check(
                    key,
                    self.git()
                        .args(["--replace-all", "--", key, &declared.values[0]]),
                    &[0],
                )?;
            }
            if let Some(file) = &self.shadowed {
                // Git reads this file as well but writes the other one, so a value left here
                // would still count. Removed only once the other file holds the declared value,
                // so a failed write never leaves the key with neither.
                self.check(
                    key,
                    self.config_file(file).args(["--unset-all", "--", key]),
                    &[0, 5],
                )?;
            }
        }
        Ok(())
    }
}

/// Fails for a key or value Git cannot hold, such as a float.
pub(crate) fn check(key: &str, value: &Json) -> Result<()> {
    Declared::new(key, value).map(drop)
}

/// Whether a key's value is likely a credential, such as `http.<url>.extraHeader` with an
/// `Authorization` header, so mise does not print it.
pub(crate) fn is_secret(key: &str) -> bool {
    let name = key.rsplit('.').next().unwrap_or(key).to_ascii_lowercase();
    // `sendemail.smtpPass` is Git's own name for a password.
    name.ends_with("pass")
        || ["extraheader", "password", "passwd", "token", "secret"]
            .iter()
            .any(|word| name.contains(word))
}

/// The home directory Git uses: `$HOME`, as Git reads it.
fn git_home() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| mise_util::env::HOME.clone())
}

/// The global file Git reads but `git config --global` does not write: the XDG one, when
/// `~/.gitconfig` exists too and is not a symlink to it.
/// `$GIT_CONFIG_GLOBAL` makes Git read only the file it names.
fn other_global_file(
    git_config_global: bool,
    home: &Path,
    xdg_config_home: Option<PathBuf>,
) -> Option<PathBuf> {
    if git_config_global {
        return None;
    }
    let xdg = xdg_config_home
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| home.join(".config"))
        .join("git")
        .join("config");
    let gitconfig = home.join(".gitconfig");
    // removing a key from a file that is ~/.gitconfig would remove the value just written. Only a
    // symlink stays one file: Git writes by renaming a lock file, which splits a hard link.
    let distinct = gitconfig.is_file()
        && xdg.is_file()
        && gitconfig.canonicalize().ok() != xdg.canonicalize().ok();
    distinct.then_some(xdg)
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
            // `--bool` and `--int`, not `--type=`, which needs Git 2.18
            Self::Bool => Some("--bool"),
            Self::Int => Some("--int"),
        }
    }

    /// A value as `git config --bool` or `--int` prints it, or `None` when it is not of this kind.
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
            let item = match item {
                Json::String(s) => s.clone(),
                other => other.to_string(),
            };
            // No process argument can hold a NUL, so Git could never be given this value.
            if item.contains('\0') {
                bail!("[bootstrap.settings.git]: {key} has a NUL character in {value}");
            }
            // A Git without the fix for CVE-2025-48384 writes a trailing carriage return
            // unquoted and drops it when it reads the line back, so the value would never read
            // as declared.
            if item.ends_with('\r') {
                bail!("[bootstrap.settings.git]: {key} ends with a carriage return in {value}");
            }
            values.push(item);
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
/// a newline (or a NUL, which no argument can hold). Checked here because `git config --get-all` exits 1 for a bad name, which would
/// otherwise read as an unset key.
fn check_key(key: &str) -> Result<()> {
    let word = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    let valid = match (key.split_once('.'), key.rsplit_once('.')) {
        (Some((section, _)), Some((_, name))) => {
            word(section)
                && word(name)
                && name.starts_with(|c: char| c.is_ascii_alphabetic())
                && !key.contains(['\n', '\0'])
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

enum Got {
    Values(Vec<String>),
    Unset,
    Failed(String),
}

impl GitConfig {
    /// The key's values as Git sees them. When Git reads the XDG file besides the one `--global`
    /// names, `--global` alone would miss the values there, so both are read, the XDG file first
    /// as Git reads it.
    fn read_key(&self, key: &str, declared: &Declared) -> Result<Option<Json>> {
        let mut values = vec![];
        if let Some(file) = &self.shadowed {
            values.extend(self.read_values(key, declared.kind, Some(file))?);
        }
        values.extend(self.read_values(key, declared.kind, None)?);
        Ok(match (declared.multi, values.len()) {
            (false, 0) => None,
            (false, 1) => values.pop(),
            _ => Some(Json::Array(values)),
        })
    }

    /// The key's values in `file`, or in the file `--global` names.
    fn read_values(&self, key: &str, kind: Kind, file: Option<&Path>) -> Result<Vec<Json>> {
        let failed = |err: String| eyre!("git config --get-all {key} failed: {err}");
        Ok(match self.get_all(key, kind.type_flag(), file)? {
            Got::Values(values) => values
                .into_iter()
                .map(|raw| kind.parse(&raw).unwrap_or(Json::String(raw)))
                .collect(),
            Got::Unset => vec![],
            // Git cannot read a value as the declared type, such as `maybe` for a boolean: show
            // it as written, which differs from the declared value.
            Got::Failed(_) if kind != Kind::String => match self.get_all(key, None, file)? {
                Got::Values(values) => values.into_iter().map(Json::String).collect(),
                Got::Unset => vec![],
                Got::Failed(err) => return Err(failed(err)),
            },
            Got::Failed(err) => return Err(failed(err)),
        })
    }

    fn get_all(&self, key: &str, type_flag: Option<&str>, file: Option<&Path>) -> Result<Got> {
        let mut cmd = match file {
            Some(file) => self.config_file(file),
            None => self.git(),
        };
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

    /// `git config`, run outside any repository so a project's `.git/config` never applies.
    fn config(&self) -> Command {
        let mut cmd = Command::new(&self.git);
        crate::git::detach_git_command(&mut cmd);
        if let Some(path) = &self.path {
            cmd.env("PATH", path);
        }
        if let Some(global) = &self.global {
            cmd.env("GIT_CONFIG_GLOBAL", global);
        }
        cmd.arg("config");
        cmd
    }

    /// `git config --global`.
    fn git(&self) -> Command {
        let mut cmd = self.config();
        cmd.arg("--global");
        cmd
    }

    /// `git config --file <file>`.
    fn config_file(&self, file: &Path) -> Command {
        let mut cmd = self.config();
        cmd.arg("--file").arg(file);
        cmd
    }

    fn check(&self, key: &str, cmd: &mut Command, ok: &[i32]) -> Result<()> {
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

fn run(cmd: &mut Command) -> Result<Output> {
    cmd.output()
        .map_err(|err| eyre!("could not run git: {err}"))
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
        assert!(Declared::new("safe.directory", &json!(["/a", "/b\u{0}c"])).is_err());
        assert!(Declared::new("url.a\u{0}b.insteadOf", &json!("x")).is_err());
        assert!(Declared::new("a.b", &json!("x\r")).is_err());
        assert!(Declared::new("a.b", &json!("x\r\ny")).is_ok());
    }

    #[test]
    fn credentials_are_secret() {
        assert!(is_secret("http.https://example.com.extraHeader"));
        assert!(is_secret("sendemail.smtpPass"));
        assert!(is_secret("sendemail.smtpPassword"));
        assert!(!is_secret("http.proxyAuthMethod"));
        assert!(is_secret("github.token"));
        assert!(!is_secret("user.email"));
        assert!(!is_secret("url.secret.insteadOf"));
    }

    #[test]
    fn section_and_name_ignore_case_but_subsections_do_not() {
        assert_eq!(
            identity("init.defaultBranch"),
            identity("INIT.defaultbranch")
        );
        assert_eq!(identity("user.email"), "user.email");
        assert_eq!(
            identity("URL.git@GitHub.com:.insteadOf"),
            "url.git@GitHub.com:.insteadof"
        );
        assert_ne!(identity("url.A.insteadOf"), identity("url.a.insteadOf"));
        assert_eq!(identity("url.a.b.c"), "url.a.b.c");
    }

    #[test]
    fn each_toml_key_is_one_git_level() {
        let path = |keys: &[&str]| keys.iter().map(|k| k.to_string()).collect::<Vec<_>>();
        let key = |keys: &[&str]| key_from_path(&path(keys)).map_err(|e| e.to_string());
        assert_eq!(
            key(&["init", "defaultBranch"]).unwrap(),
            "init.defaultBranch"
        );
        assert_eq!(
            key(&["url", "git@github.com:", "insteadOf"]).unwrap(),
            "url.git@github.com:.insteadOf"
        );
        assert_eq!(
            key(&["http", "https://example.com/", "extraHeader"]).unwrap(),
            "http.https://example.com/.extraHeader"
        );
        // a quoted dotted key gets the spelling to use instead
        let err = key(&["init.defaultBranch"]).unwrap_err();
        assert!(err.contains("write init.defaultBranch"), "{err}");
        let err = key(&["http.https://example.com/.extraHeader"]).unwrap_err();
        assert!(
            err.contains(r#"write http."https://example.com/".extraHeader"#),
            "{err}"
        );
        let err = key(&["url.a", "insteadOf"]).unwrap_err();
        assert!(err.contains("write url.a.insteadOf"), "{err}");
        // an unquoted subsection with dots splits into too many levels
        let err = key(&["url", "github", "com", "insteadOf"]).unwrap_err();
        assert!(err.contains(r#"write url."github.com".insteadOf"#), "{err}");
        assert!(
            key(&["nosection"])
                .unwrap_err()
                .contains("not a Git config key")
        );
    }

    #[test]
    fn the_xdg_file_is_shadowed_only_when_both_global_files_exist() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let xdg = home.join(".config/git/config");
        std::fs::create_dir_all(xdg.parent().unwrap()).unwrap();
        std::fs::write(&xdg, "").unwrap();
        // only the XDG file: --global writes it
        assert_eq!(other_global_file(false, home, None), None);
        std::fs::write(home.join(".gitconfig"), "").unwrap();
        assert_eq!(other_global_file(false, home, None), Some(xdg.clone()));
        assert_eq!(
            other_global_file(false, home, Some(PathBuf::new())),
            Some(xdg)
        );
        assert_eq!(other_global_file(true, home, None), None);
        assert_eq!(
            other_global_file(false, home, Some(home.join("elsewhere"))),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn only_a_symlinked_gitconfig_is_the_xdg_file() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let xdg = home.join(".config/git/config");
        std::fs::create_dir_all(xdg.parent().unwrap()).unwrap();
        std::fs::write(&xdg, "").unwrap();
        std::os::unix::fs::symlink(&xdg, home.join(".gitconfig")).unwrap();
        assert_eq!(other_global_file(false, home, None), None);
        std::fs::remove_file(home.join(".gitconfig")).unwrap();
        // Git's first write splits a hard link, so the XDG file still needs cleaning up
        std::fs::hard_link(&xdg, home.join(".gitconfig")).unwrap();
        assert_eq!(other_global_file(false, home, None), Some(xdg));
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
