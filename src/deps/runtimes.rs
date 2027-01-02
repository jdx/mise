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
use std::path::{Path, PathBuf};

use crate::deps::DepsCommand;
use crate::env::PATH_KEY;
use crate::file::display_path;

/// Value recorded for a runtime that is not on the provider's PATH.
const NOT_FOUND: &str = "";

/// Resolve each runtime executable the way `cmd` will find it when it runs:
/// on the PATH from `cmd.env` if the provider sets one, otherwise from
/// `effective_env` (falling back to mise's own PATH), with relative entries
/// taken from the command's working directory. mise's shim directories are
/// skipped, since a shim does not say which version it dispatches to.
/// Returns runtime name → canonical path, with an empty value for a runtime
/// that is not found.
pub(crate) fn resolve(
    runtimes: &[&str],
    effective_env: &BTreeMap<String, String>,
    cmd: &DepsCommand,
) -> BTreeMap<String, String> {
    if runtimes.is_empty() {
        return BTreeMap::new();
    }
    let path = command_path(cmd, effective_env);
    runtimes
        .iter()
        .map(|runtime| {
            let resolved = crate::backend::which_in_path_value_no_shims_spawnable(runtime, &path)
                .map(|bin| {
                    // Canonicalize so a version alias symlink such as
                    // `installs/ruby/4.0` names the release it points to.
                    let bin = bin.canonicalize().unwrap_or(bin);
                    bin.to_string_lossy().to_string()
                })
                .unwrap_or_else(|| NOT_FOUND.to_string());
            (runtime.to_string(), resolved)
        })
        .collect()
}

/// The PATH that `cmd` runs with, with relative entries taken from its working
/// directory.
pub(super) fn command_path(
    cmd: &DepsCommand,
    effective_env: &BTreeMap<String, String>,
) -> OsString {
    // `execute_command` applies `cmd.env` over the effective env, so its PATH wins.
    let path: OsString = path_value(&cmd.env)
        .or_else(|| path_value(effective_env))
        .map(OsString::from)
        .or_else(|| std::env::var_os(&*PATH_KEY))
        .unwrap_or_default();
    let cwd = cmd
        .cwd
        .clone()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    absolute_path_value(&path, &cwd)
}

/// The PATH value in `env`, matching the key case-insensitively on Windows as
/// the child process does.
fn path_value(env: &BTreeMap<String, String>) -> Option<&str> {
    env.get(&*PATH_KEY)
        .or_else(|| {
            cfg!(windows)
                .then(|| {
                    env.iter()
                        .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
                        .map(|(_, value)| value)
                })
                .flatten()
        })
        .map(String::as_str)
}

/// Resolve relative PATH entries (including an empty one, which means the
/// current directory) against `cwd`, where the command runs.
fn absolute_path_value(path: &OsString, cwd: &Path) -> OsString {
    let dirs = std::env::split_paths(path)
        // Unix reads an empty entry as the working directory; Windows skips it.
        .filter(|dir| !cfg!(windows) || !dir.as_os_str().is_empty())
        .map(|dir| {
            if dir.is_absolute() {
                dir
            } else {
                cwd.join(dir)
            }
        });
    std::env::join_paths(dirs.collect::<Vec<PathBuf>>()).unwrap_or_else(|_| path.clone())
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

    /// How a path appears in a message: with the platform's separators.
    fn shown(path: &str) -> String {
        display_path(Path::new(path))
    }

    fn map(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn no_runtimes_never_change() {
        assert_eq!(change_reason(None, &BTreeMap::new()), None);
        let cmd = command(BTreeMap::new(), Path::new("."));
        assert!(resolve(&[], &BTreeMap::new(), &cmd).is_empty());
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
            format!(
                "ruby changed from {} to {}",
                shown("/rubies/4.0.9/bin/ruby"),
                shown("/rubies/4.0.10/bin/ruby")
            )
        );
    }

    #[test]
    fn runtime_appearing_or_disappearing_is_a_change() {
        let found = map(&[("ruby", "/rubies/4.0.9/bin/ruby")]);
        let missing = map(&[("ruby", NOT_FOUND)]);
        assert_eq!(
            change_reason(Some(&found), &missing).unwrap(),
            format!(
                "ruby changed from {} to not found",
                shown("/rubies/4.0.9/bin/ruby")
            )
        );
        assert_eq!(
            change_reason(Some(&missing), &found).unwrap(),
            format!(
                "ruby changed from not found to {}",
                shown("/rubies/4.0.9/bin/ruby")
            )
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
    const RUBY: &str = "fake-ruby-runtime";

    /// Two fake Ruby installs under `root/<version>/bin`, plus a `4.0` alias
    /// symlink pointing at 4.0.10. Returns the two bin directories.
    #[cfg(unix)]
    fn fake_rubies(root: &Path) -> Vec<PathBuf> {
        use std::os::unix::fs::PermissionsExt;

        let mut dirs = vec![];
        for version in ["4.0.9", "4.0.10"] {
            let bin = root.join(version).join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let ruby = bin.join(RUBY);
            std::fs::write(&ruby, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&ruby, std::fs::Permissions::from_mode(0o755)).unwrap();
            dirs.push(bin);
        }
        std::os::unix::fs::symlink(root.join("4.0.10"), root.join("4.0")).unwrap();
        dirs
    }

    #[cfg(unix)]
    fn path_env(path: &Path) -> BTreeMap<String, String> {
        BTreeMap::from([(PATH_KEY.to_string(), path.to_string_lossy().to_string())])
    }

    fn command(env: BTreeMap<String, String>, cwd: &Path) -> DepsCommand {
        DepsCommand {
            inline: true,
            program: "sh".to_string(),
            args: vec!["-c".to_string(), "bundle install".to_string()],
            env,
            env_remove: Default::default(),
            cwd: Some(cwd.to_path_buf()),
            description: "bundle install".to_string(),
        }
    }

    #[cfg(unix)]
    fn canonical(path: PathBuf) -> String {
        path.canonicalize().unwrap().to_string_lossy().to_string()
    }

    #[cfg(unix)]
    #[test]
    fn resolve_follows_the_effective_path() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = fake_rubies(tmp.path());
        let cmd = command(BTreeMap::new(), tmp.path());
        let resolve_in = |dir: &Path| resolve(&[RUBY], &path_env(dir), &cmd);

        let first = resolve_in(&dirs[0]);
        let second = resolve_in(&dirs[1]);
        // A version alias symlink resolves to the release it points to.
        let alias = resolve_in(&tmp.path().join("4.0").join("bin"));
        let none = resolve_in(tmp.path());

        assert_ne!(first, second);
        assert_eq!(second, alias);
        assert_eq!(none[RUBY], NOT_FOUND);
        assert!(change_reason(Some(&first), &second).is_some());
        assert!(change_reason(Some(&second), &alias).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn resolve_uses_the_command_path_over_the_effective_path() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = fake_rubies(tmp.path());
        let toolset_env = path_env(&dirs[0]);

        let toolset = resolve(&[RUBY], &toolset_env, &command(BTreeMap::new(), tmp.path()));
        // The provider's `env.PATH` is the one its install command runs with.
        let overridden = resolve(
            &[RUBY],
            &toolset_env,
            &command(path_env(&dirs[1]), tmp.path()),
        );

        assert_eq!(toolset[RUBY], canonical(dirs[0].join(RUBY)));
        assert_eq!(overridden[RUBY], canonical(dirs[1].join(RUBY)));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_takes_relative_path_entries_from_the_command_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("app");
        fake_rubies(&app);
        let env = path_env(Path::new("4.0/bin"));

        // `4.0/bin` is searched in the command's directory (`deps.<id>.dir`),
        // not mise's, and the alias resolves to the release it points to.
        let resolved = resolve(&[RUBY], &env, &command(BTreeMap::new(), &app));
        assert_eq!(resolved[RUBY], canonical(app.join("4.0.10/bin").join(RUBY)));

        let elsewhere = resolve(&[RUBY], &env, &command(BTreeMap::new(), tmp.path()));
        assert_eq!(elsewhere[RUBY], NOT_FOUND);

        // An empty entry means the command's directory itself.
        let bin = app.join("4.0.9/bin");
        let empty = resolve(
            &[RUBY],
            &path_env(Path::new("")),
            &command(BTreeMap::new(), &bin),
        );
        assert_eq!(empty[RUBY], canonical(bin.join(RUBY)));
    }
}
