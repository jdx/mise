//! Runtimes whose identity is part of a deps provider's freshness.
//!
//! Some installs are tied to the interpreter that ran them: gems that bundler
//! vendors into `vendor/bundle/ruby/<ABI>/` belong to one Ruby, so switching
//! Ruby needs a fresh `bundle install` even when no lockfile changed. The Ruby
//! can be selected in many ways (`mise.toml`, `.tool-versions`,
//! `.ruby-version`, `MISE_RUBY_VERSION`, a system install), so rather than
//! tracking any one of those files, mise records which executable the
//! provider's environment resolves and treats a different one as a change.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

use crate::env::PATH_KEY;
use crate::file::display_path;

/// Value recorded for a runtime that is not on the provider's PATH.
const NOT_FOUND: &str = "";

/// Resolve each runtime executable on the PATH of `effective_env` (falling back
/// to mise's own PATH), skipping mise's shim directories since a shim does not
/// say which version it dispatches to. Returns runtime name → canonical path,
/// with an empty value for a runtime that is not found.
pub(crate) fn resolve(
    runtimes: &[&str],
    effective_env: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    if runtimes.is_empty() {
        return BTreeMap::new();
    }
    let path: OsString = effective_env
        .get(&*PATH_KEY)
        .map(OsString::from)
        .or_else(|| std::env::var_os(&*PATH_KEY))
        .unwrap_or_default();
    runtimes
        .iter()
        .map(|runtime| {
            let resolved = crate::backend::which_in_path_value_no_shims_spawnable(runtime, &path)
                .map(|bin| {
                    // Canonicalize so a version alias symlink such as
                    // `installs/ruby/4.0` names the release it points to.
                    let bin = std::path::absolute(&bin).unwrap_or(bin);
                    let bin = bin.canonicalize().unwrap_or(bin);
                    bin.to_string_lossy().to_string()
                })
                .unwrap_or_else(|| NOT_FOUND.to_string());
            (runtime.to_string(), resolved)
        })
        .collect()
}

/// Describe how `current` differs from the runtimes recorded after the last
/// successful run, or `None` when they match.
pub(crate) fn change_reason(
    stored: Option<&BTreeMap<String, String>>,
    current: &BTreeMap<String, String>,
) -> Option<String> {
    if current.is_empty() {
        return None;
    }
    let Some(stored) = stored else {
        // State written before runtimes were tracked cannot tell which runtime
        // the last install used. Re-run once to record it.
        let names = current.keys().cloned().collect::<Vec<_>>().join(", ");
        return Some(format!("{names} not recorded by the previous run"));
    };
    for (runtime, path) in current {
        let previous = stored.get(runtime).map(String::as_str);
        if previous == Some(path.as_str()) {
            continue;
        }
        return Some(match previous {
            None => format!("{runtime} not recorded by the previous run"),
            Some(previous) => format!(
                "{runtime} changed from {} to {}",
                describe(previous),
                describe(path)
            ),
        });
    }
    None
}

fn describe(path: &str) -> String {
    if path == NOT_FOUND {
        "not found".to_string()
    } else {
        display_path(Path::new(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn no_runtimes_never_change() {
        assert_eq!(change_reason(None, &BTreeMap::new()), None);
        assert!(resolve(&[], &BTreeMap::new()).is_empty());
    }

    #[test]
    fn unchanged_runtime_is_fresh() {
        let current = map(&[("ruby", "/rubies/4.0.9/bin/ruby")]);
        assert_eq!(change_reason(Some(&current.clone()), &current), None);
    }

    #[test]
    fn changed_runtime_names_both_paths() {
        let stored = map(&[("ruby", "/rubies/4.0.9/bin/ruby")]);
        let current = map(&[("ruby", "/rubies/4.0.10/bin/ruby")]);
        assert_eq!(
            change_reason(Some(&stored), &current).unwrap(),
            "ruby changed from /rubies/4.0.9/bin/ruby to /rubies/4.0.10/bin/ruby"
        );
    }

    #[test]
    fn runtime_appearing_or_disappearing_is_a_change() {
        let found = map(&[("ruby", "/rubies/4.0.9/bin/ruby")]);
        let missing = map(&[("ruby", NOT_FOUND)]);
        assert_eq!(
            change_reason(Some(&found), &missing).unwrap(),
            "ruby changed from /rubies/4.0.9/bin/ruby to not found"
        );
        assert_eq!(
            change_reason(Some(&missing), &found).unwrap(),
            "ruby changed from not found to /rubies/4.0.9/bin/ruby"
        );
    }

    #[test]
    fn unrecorded_runtime_is_a_change() {
        let current = map(&[("ruby", "/rubies/4.0.9/bin/ruby")]);
        assert_eq!(
            change_reason(None, &current).unwrap(),
            "ruby not recorded by the previous run"
        );
        assert_eq!(
            change_reason(Some(&BTreeMap::new()), &current).unwrap(),
            "ruby not recorded by the previous run"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_follows_the_effective_path() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let mut dirs = vec![];
        for version in ["4.0.9", "4.0.10"] {
            let bin = tmp.path().join(version).join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let ruby = bin.join("fake-ruby-runtime");
            std::fs::write(&ruby, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&ruby, std::fs::Permissions::from_mode(0o755)).unwrap();
            dirs.push(bin);
        }
        // A version alias symlink resolves to the release it points to.
        std::os::unix::fs::symlink(tmp.path().join("4.0.10"), tmp.path().join("4.0")).unwrap();

        let env_for = |dir: &Path| {
            BTreeMap::from([(PATH_KEY.to_string(), dir.to_string_lossy().to_string())])
        };
        let runtimes = ["fake-ruby-runtime"];
        let first = resolve(&runtimes, &env_for(&dirs[0]));
        let second = resolve(&runtimes, &env_for(&dirs[1]));
        let alias = resolve(&runtimes, &env_for(&tmp.path().join("4.0").join("bin")));
        let none = resolve(&runtimes, &env_for(tmp.path()));

        assert_ne!(first, second);
        assert_eq!(second, alias);
        assert_eq!(none["fake-ruby-runtime"], NOT_FOUND);
        assert!(change_reason(Some(&first), &second).is_some());
        assert!(change_reason(Some(&second), &alias).is_none());
    }
}
