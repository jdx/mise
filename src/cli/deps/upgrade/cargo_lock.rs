//! Tells a `cargo update` that updated something from one that only shuffled
//! `Cargo.lock`.

use std::collections::BTreeMap;
use std::path::Path;

use eyre::Result;

use super::DepsCommand;

/// Puts `original` back at `path` when `cargo update` moved no package, and
/// returns whether it did. `path` holds `updated`, what Cargo wrote.
///
/// Cargo has the last word: a manifest that changed since the lockfile was
/// written, such as in the features it asks of a dependency, can need the new
/// one.
pub(super) fn keep_original(
    path: &Path,
    original: &str,
    updated: &str,
    update: &DepsCommand,
    execute: impl Fn(&DepsCommand) -> Result<()>,
) -> Result<bool> {
    if !only_repoints(original, updated) || !replace(path, updated, original)? {
        return Ok(false);
    }
    let mut check = update.clone();
    check.args = ["update", "--workspace", "--locked", "--quiet"]
        .map(String::from)
        .to_vec();
    check.description = format!("{} {}", check.program, check.args.join(" "));
    if let Err(err) = execute(&check) {
        debug!("the previous Cargo.lock does not fit the project: {err:#}");
        replace(path, original, updated)?;
        return Ok(false);
    }
    info!("cargo updated no package, keeping Cargo.lock as it was");
    Ok(true)
}

/// Writes `to` unless something else changed the file from `from` meanwhile.
fn replace(path: &Path, from: &str, to: &str) -> Result<bool> {
    if std::fs::read_to_string(path)? != from {
        return Ok(false);
    }
    crate::file::write_atomic(path, to)?;
    Ok(true)
}

/// Whether `after` holds the same packages as `before`, and differs only in
/// which locked version of a crate the registry and Git packages depend on.
///
/// Where several locked versions meet a wide requirement, `cargo update` can
/// choose another one than last time, as with `windows-sys = ">=0.52, <0.62"`.
/// That can also turn off a feature, and with it an optional dependency. No
/// package moves, and the lockfile it had is normally as valid as the new one,
/// since those packages still state the same requirements. A dependency that was not
/// there before can be needed, so it counts as an update. The project's own
/// crates have no source and are compared whole: their requirements can have
/// changed.
fn only_repoints(before: &str, after: &str) -> bool {
    let (Ok(mut before), Ok(mut after)) =
        (before.parse::<toml::Table>(), after.parse::<toml::Table>())
    else {
        return false;
    };
    // Equal contents differ only in comments or layout, which is Cargo's call.
    if before == after {
        return false;
    }
    let old = take_dependencies(&mut before);
    let new = take_dependencies(&mut after);
    // With the rest equal, both list the same packages in the same order.
    before == after
        && new.iter().zip(&old).all(|(new, old)| {
            new.iter()
                .all(|(name, count)| old.get(name).is_some_and(|had| count <= had))
        })
}

/// Removes the dependencies of each package that has a source, and returns how
/// many it has by each name: `name` of `name version (source)`. A renamed
/// dependency lets a package depend on several versions of one crate.
fn take_dependencies(lock: &mut toml::Table) -> Vec<BTreeMap<String, usize>> {
    let packages = lock.get_mut("package").and_then(|p| p.as_array_mut());
    packages
        .into_iter()
        .flatten()
        .filter_map(|package| package.as_table_mut())
        .filter(|package| package.contains_key("source"))
        .map(|package| {
            let mut names = BTreeMap::new();
            if let Some(toml::Value::Array(dependencies)) = package.remove("dependencies") {
                for name in dependencies
                    .iter()
                    .filter_map(|d| d.as_str()?.split(' ').next())
                {
                    *names.entry(name.to_string()).or_default() += 1;
                }
            }
            names
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCK: &str = r#"version = 4

[[package]]
name = "demo"
version = "0.1.0"
dependencies = ["errno", "windows-sys 0.61.2"]

[[package]]
name = "errno"
version = "0.3.14"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "aa"
dependencies = ["libc", "windows-sys 0.61.2"]

[[package]]
name = "windows-sys"
version = "0.52.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "bb"

[[package]]
name = "windows-sys"
version = "0.61.2"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "cc"
"#;

    #[test]
    fn a_registry_package_that_picks_another_locked_version_updates_nothing() {
        let after = LOCK.replace(
            r#"["libc", "windows-sys 0.61.2"]"#,
            r#"["libc", "windows-sys 0.52.0"]"#,
        );
        assert_ne!(after, LOCK);
        assert!(only_repoints(LOCK, &after));
        let without_optional = after.replace(r#""libc", "#, "");
        assert_ne!(without_optional, after);
        assert!(only_repoints(LOCK, &without_optional));
        assert!(!only_repoints(&without_optional, LOCK));
    }

    #[test]
    fn every_other_change_is_an_update() {
        for (from, to) in [
            // A package, its contents, or what it depends on.
            (r#"version = "0.52.0""#, r#"version = "0.52.1""#),
            (r#"checksum = "bb""#, r#"checksum = "dd""#),
            (r#"["libc", "windows"#, r#"["libc", "once_cell", "windows"#),
            // Another locked version of a crate it already depends on.
            (
                r#"["libc", "windows-sys 0.61.2"]"#,
                r#"["libc", "windows-sys 0.52.0", "windows-sys 0.61.2"]"#,
            ),
            // A project crate, whose requirement can have changed.
            (
                r#"["errno", "windows-sys 0.61.2"]"#,
                r#"["errno", "windows-sys 0.52.0"]"#,
            ),
            ("version = 4", "version = 5"),
            ("version = 4", "# comment\nversion = 4"),
        ] {
            let after = LOCK.replacen(from, to, 1);
            assert_ne!(after, LOCK, "{from}");
            assert!(!only_repoints(LOCK, &after), "{from}");
        }
        assert!(!only_repoints(LOCK, LOCK));
        assert!(!only_repoints("", "not a lockfile"));
    }
}
