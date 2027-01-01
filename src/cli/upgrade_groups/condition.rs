//! `bump_when`: an expr-lang condition that a group's bump waits for.
//!
//! The expression sees only what [`Facts`] holds. It cannot run a command, read
//! a file or see the environment, so one from a shared file learns nothing
//! about the project but the answer.

use std::path::Path;

use expr::{Context, Environment, Value};
use jdx_err::{Result, WrapErr, bail, err};
use semver::{Version, VersionReq};

use crate::config::{Settings, SettingsExt};
use crate::file::display_path;

/// What a condition can ask about the directory its group runs in.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Facts {
    /// The oldest Rust the project supports, as its `Cargo.toml` writes it.
    rust_version: Option<String>,
}

impl Facts {
    pub(super) fn read(dir: &Path) -> Result<Self> {
        Ok(Self {
            rust_version: rust_version(dir)?,
        })
    }

    fn context(&self) -> Context {
        let mut ctx = Context::default();
        let rust_version = self.rust_version.clone();
        ctx.insert("rust_version", rust_version.map_or(Value::Nil, Value::from));
        ctx
    }
}

/// Whether `condition` holds. Anything but true or false is an error: a mistake
/// must not look like a condition that is still waiting.
pub(super) fn holds(condition: &str, facts: &Facts) -> Result<bool> {
    // Nothing limits the memory or time an expression takes.
    Settings::ensure_not_safe("bump_when")?;
    eval(condition, facts)
}

fn eval(condition: &str, facts: &Facts) -> Result<bool> {
    let mut env = Environment::new();
    env.add_function("semver", |c| {
        let [version, range] = c.args.as_slice() else {
            return Err("semver() takes a version and a range".to_string().into());
        };
        let Some(version) = version.as_string() else {
            return Err(
                "the version semver() got is not a string; rust_version is nil when Cargo.toml sets no rust-version"
                    .to_string()
                    .into(),
            );
        };
        let Some(range) = range.as_string() else {
            return Err("the range semver() got is not a string".to_string().into());
        };
        in_range(version, range)
            .map(Value::from)
            .map_err(|err| format!("{err:#}").into())
    });
    let value = env
        .eval(condition, &facts.context())
        .map_err(|err| err!("{err}"))?;
    match value {
        Value::Bool(holds) => Ok(holds),
        value => bail!("it is {value}, not true or false"),
    }
}

/// Whether `range`, as Cargo writes one, takes `version`, which can leave out
/// its last parts as a `rust-version` does.
fn in_range(version: &str, range: &str) -> Result<bool> {
    let end = version.find(['-', '+']).unwrap_or(version.len());
    let (numbers, rest) = version.split_at(end);
    let missing = 2_usize.saturating_sub(numbers.matches('.').count());
    let full = format!("{numbers}{}{rest}", ".0".repeat(missing));
    let full = Version::parse(&full).wrap_err_with(|| format!("{version:?} is not a version"))?;
    let range =
        VersionReq::parse(range).wrap_err_with(|| format!("{range:?} is not a version range"))?;
    Ok(range.matches(&full))
}

/// The `rust-version` of the package in `dir`, or of its workspace.
pub(in crate::cli) fn rust_version(dir: &Path) -> Result<Option<String>> {
    let path = dir.join("Cargo.toml");
    if !path.is_file() {
        return Ok(None);
    }
    let manifest = read(&path)?;
    let package = manifest.get("package");
    match package.and_then(|package| package.get("rust-version")) {
        Some(toml::Value::String(version)) => return Ok(Some(version.clone())),
        // `rust-version.workspace = true`
        Some(_) => {}
        // A package that does not say has none, whatever its workspace says.
        None if package.is_some() => return Ok(None),
        None => return Ok(of_workspace(&manifest)),
    }
    if manifest.contains_key("workspace") {
        return Ok(of_workspace(&manifest));
    }
    if let Some(root) = package
        .and_then(|package| package.get("workspace"))
        .and_then(toml::Value::as_str)
    {
        return Ok(of_workspace(&read(&dir.join(root).join("Cargo.toml"))?));
    }
    for dir in dir.ancestors().skip(1) {
        let path = dir.join("Cargo.toml");
        if !path.is_file() {
            continue;
        }
        let manifest = read(&path)?;
        if manifest.contains_key("workspace") {
            return Ok(of_workspace(&manifest));
        }
    }
    Ok(None)
}

fn read(path: &Path) -> Result<toml::Table> {
    crate::file::read_to_string(path)?
        .parse()
        .wrap_err_with(|| format!("reading {}", display_path(path)))
}

fn of_workspace(manifest: &toml::Table) -> Option<String> {
    let version = manifest
        .get("workspace")?
        .get("package")?
        .get("rust-version")?;
    version.as_str().map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rust(version: &str) -> Facts {
        Facts {
            rust_version: Some(version.into()),
        }
    }

    #[test]
    fn compares_versions_by_number() {
        let condition = r#"semver(rust_version, ">1.97")"#;
        let holds = |version| eval(condition, &rust(version)).unwrap();
        assert!(!holds("1.97"));
        // Cargo reads >1.97 as any later minor version.
        assert!(!holds("1.97.1"));
        assert!(holds("1.98"));
        assert!(holds("1.100"));
        assert!(!holds("1.9"));
        assert!(holds("2"));
    }

    #[test]
    fn takes_the_rest_of_the_language() {
        let holds = |condition| eval(condition, &rust("1.97")).unwrap();
        assert!(holds(r#"semver(rust_version, ">=1.90, <2") && true"#));
        assert!(holds(r#"now() > date("2026-01-01")"#));
        assert!(!holds(r#"now() > date("2999-01-01")"#));
        assert!(eval("rust_version == nil", &Facts::default()).unwrap());
    }

    #[test]
    fn mistakes_are_errors() {
        let error = |condition, facts: &Facts| format!("{:#}", eval(condition, facts).unwrap_err());
        let rust = rust("1.97");
        assert!(error("rust_verson", &rust).contains("rust_verson"));
        assert!(error("rust_version", &rust).contains("not true or false"));
        assert!(error("semver(rust_version", &rust).len() > 1);
        assert!(error(r#"semver(rust_version, "newer")"#, &rust).contains("not a version range"));
        assert!(error(r#"semver("x", ">1")"#, &rust).contains("not a version"));
        let condition = r#"semver(rust_version, ">1.97")"#;
        let unset = error(condition, &Facts::default());
        assert!(unset.contains("sets no rust-version"), "{unset}");
    }

    #[test]
    fn reads_the_rust_version_of_a_package_or_its_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let member = root.join("crates/a");
        std::fs::create_dir_all(&member).unwrap();
        let write = |dir: &Path, text: &str| std::fs::write(dir.join("Cargo.toml"), text).unwrap();
        let read = |dir: &Path| rust_version(dir).unwrap();
        assert_eq!(read(root), None);

        write(root, "[package]\nname = \"a\"\nrust-version = \"1.90\"\n");
        assert_eq!(read(root).as_deref(), Some("1.90"));

        write(root, "[workspace.package]\nrust-version = \"1.91\"\n");
        assert_eq!(read(root).as_deref(), Some("1.91"));
        write(
            &member,
            "[package]\nname = \"a\"\nrust-version.workspace = true\n",
        );
        assert_eq!(read(&member).as_deref(), Some("1.91"));
        write(&member, "[package]\nname = \"a\"\n");
        assert_eq!(read(&member), None);

        write(&member, "not toml");
        assert!(rust_version(&member).is_err());
    }
}
