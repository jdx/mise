//! Finding executables for mise's own internal use without re-entering mise.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::config::Config;
use crate::{env, file};
use jdx_err::Result;

/// Whether `path` is the running mise binary, including symlinks and hard links.
#[cfg(unix)]
pub(super) fn is_mise_binary(path: &Path) -> bool {
    is_same_binary(path, env::MISE_BIN.as_path())
}

fn is_same_binary(path: &Path, binary: &Path) -> bool {
    same_file::is_same_file(path, binary).unwrap_or(false)
}

/// Internal commands must not re-enter mise through its dispatch directories or binary.
fn which_non_pristine_executable(bin: &str) -> Option<PathBuf> {
    which_non_pristine_executable_in(bin, &env::PATH_NON_PRISTINE)
}

fn which_non_pristine_executable_in(bin: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    which_executable_skipping(bin, dirs, env::MISE_BIN.as_path())
}

fn which_executable_skipping(bin: &str, dirs: &[PathBuf], mise_bin: &Path) -> Option<PathBuf> {
    file::executable_names(bin).into_iter().find_map(|name| {
        dirs.iter()
            .filter(|dir| !file::is_mise_dispatch_dir_here(dir))
            .filter_map(|dir| std::path::absolute(dir.join(&name)).ok())
            .find(|candidate| {
                candidate.is_file()
                    && file::is_spawnable(candidate)
                    && !is_same_binary(candidate, mise_bin)
            })
    })
}

/// The first `bin` on `dirs`, in directory order, that does not re-enter mise and is not in,
/// or a link into, `destination`, the directory an install is writing.
///
/// Unlike [`which_non_pristine_executable_in`], a shim is told by the file as well as by its
/// directory: shims can be in a shared directory, and can be scripts or copies.
pub(super) fn which_outside_mise(
    bin: &str,
    dirs: &[PathBuf],
    destination: &Path,
) -> Option<PathBuf> {
    let destination =
        std::path::absolute(destination).unwrap_or_else(|_| destination.to_path_buf());
    let destination = file::canonicalize_or_self(&destination);
    let dirs = dirs
        .iter()
        .filter(|dir| !file::is_mise_dispatch_dir_here(dir))
        .filter(|dir| !file::canonicalize_or_self(dir).starts_with(&destination))
        .filter_map(|dir| std::path::absolute(dir).ok());
    which_in_dirs_where(dirs, bin, true, |candidate| {
        !is_same_binary(candidate, env::MISE_BIN.as_path())
            && !crate::shims::is_shim_file(candidate)
            && !file::canonicalize_or_self(candidate).starts_with(&destination)
    })
}

/// On macOS's default case-insensitive volume `dir/python` also opens `dir/Python`, so a
/// lookup for an interpreter can land on an unrelated file (aws-cli's embedded `Python`
/// dylib). A spawnable lookup is a statement about a program the tool ships under that
/// name, so require the directory entry to match the requested case exactly. Elsewhere
/// the filesystem already does this (Linux) or case-insensitivity is the intended
/// semantics (Windows `PATHEXT`).
fn has_exact_case_entry(path: &Path) -> bool {
    if !cfg!(target_os = "macos") {
        return true;
    }
    let Some(name) = path.file_name() else {
        return true;
    };
    // An empty PATH component joins to a bare name whose parent is `""`: the cwd.
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    match std::fs::read_dir(dir) {
        Ok(mut entries) => entries.any(|e| e.is_ok_and(|e| e.file_name() == name)),
        Err(_) => true,
    }
}

/// Resolve `bin` inside `dirs`, in the order the OS itself resolves: directory-major,
/// extension-minor.
///
/// `spawnable` picks the predicate, and the distinction is the whole point:
///
/// * `false` — the historical "looks executable" test. On Windows that deliberately
///   accepts a shebang-only script and a `.ps1`, because it answers *"does this tool
///   provide this bin"* for `mise which`, shims, auto-install and tool-stubs. Not to be
///   narrowed.
/// * `true` — [`is_spawnable`], i.e. *"can the OS launch this"*. Crucially it keeps
///   searching **past** a candidate it rejects, so `None` means "nothing spawnable
///   exists" rather than "the first thing I looked at was not spawnable".
///
/// Directory-major only matters on Windows, where [`file::executable_names`] yields several
/// candidates per directory. It is the order `CreateProcess`+`PATHEXT`, `cmd.exe` and the
/// `which` crate all use, and the order [`Backend::which`] has always used. It diverges
/// from [`which_non_pristine_executable`], which is *name-major* — the bare name is tried
/// across the whole PATH before any extension — and that one is left alone. Only
/// directory-major resolves the case this exists for: mise's own node install ships a
/// shebang `npm` and an `npm.cmd` side by side in one directory, with no `npm.exe`.
///
/// On unix `file::executable_names` returns exactly one name, so both orders are the same
/// traversal and this degenerates to `file::_which` with a different predicate.
pub(super) fn which_in_dirs<I>(dirs: I, bin: &str, spawnable: bool) -> Option<PathBuf>
where
    I: IntoIterator<Item = PathBuf>,
{
    which_in_dirs_where(dirs, bin, spawnable, |_| true)
}

/// [`which_in_dirs`] for a caller that rejects some candidates, and so has to go on to the
/// other names in the same directory.
fn which_in_dirs_where<I>(
    dirs: I,
    bin: &str,
    spawnable: bool,
    accept: impl Fn(&Path) -> bool,
) -> Option<PathBuf>
where
    I: IntoIterator<Item = PathBuf>,
{
    let names = file::executable_names(bin);
    dirs.into_iter().find_map(|dir| {
        names.iter().map(|name| dir.join(name)).find(|candidate| {
            // is_file() first: a directory has the x bit set, so a tool that ships a
            // `skills/` dir would otherwise shadow another tool's `skills` binary.
            candidate.is_file()
                && if spawnable {
                    file::is_spawnable(candidate) && has_exact_case_entry(candidate)
                } else {
                    file::is_executable(candidate)
                }
                && accept(candidate)
        })
    })
}

/// PATH-side counterpart of [`which_non_pristine_executable`], narrowed to what the OS can
/// actually spawn.
///
/// Non-pristine to match that function, which is what [`Backend::dependency_which`] uses.
/// The "a mise-managed tool beats a system one" contract that
/// `e2e/backend/test_pipx_direct_dependencies` asserts comes from consulting the toolset
/// first in [`Backend::spawnable_dependency`], not from the PATH flavor, so it is kept.
///
/// mise's shim directories are skipped on Windows. A shim re-enters mise, and once a
/// resolved absolute path is handed to `Command::new` the child PATH no longer gets a
/// vote, so a shim that the child PATH would have shadowed must not win —
/// [`file::which_no_shims`] exists for the same reason. Unlike internal command lookups,
/// unix dependency lookups still allow shim directories here.
///
/// The skip is not free for callers that treat `None` as fatal. Through
/// [`Backend::spawn_program`] a miss falls back to the bare name, i.e. today's code path.
/// Through [`Backend::spawnable_dependency`] it is a gate, so a tool reachable *only* via a
/// mise shim — installed by mise yet declared in no active config, so the dependency
/// toolset does not have it either — now reports its install instructions instead of
/// re-entering mise through the shim. That trade is deliberate: the alternative is
/// spawning our own shim from inside an install, and the instructions are correct advice
/// for a tool that is installed but unconfigured.
pub(super) fn which_non_pristine_spawnable(bin: &str) -> Option<PathBuf> {
    let skip_shims = cfg!(windows);
    let dirs = env::PATH_NON_PRISTINE
        .iter()
        .filter(|p| !skip_shims || !file::is_mise_dispatch_dir_here(p))
        .cloned();
    which_in_dirs(dirs, bin, true)
}

pub(crate) fn which_no_shims_spawnable(bin: &str) -> Option<PathBuf> {
    let dirs = env::PATH_NON_PRISTINE
        .iter()
        .filter(|p| !file::is_mise_dispatch_dir_here(p))
        .cloned();
    which_in_dirs(dirs, bin, true)
}

/// [`which_no_shims_spawnable`] over an explicit PATH value instead of the inherited one.
pub(crate) fn which_in_path_value_no_shims_spawnable(
    bin: &str,
    path: &std::ffi::OsStr,
) -> Option<PathBuf> {
    which_in_dirs_no_shims_spawnable(bin, std::env::split_paths(path))
}

/// [`which_no_shims_spawnable`] over explicit directories, in order.
pub(crate) fn which_in_dirs_no_shims_spawnable(
    bin: &str,
    dirs: impl IntoIterator<Item = PathBuf>,
) -> Option<PathBuf> {
    let dirs = dirs
        .into_iter()
        .filter(|p| !file::is_mise_dispatch_dir_here(p))
        .collect::<Vec<_>>();
    which_in_dirs(dirs, bin, true)
}

pub(crate) async fn configured_toolset_or_path_which(
    config: &Arc<Config>,
    tools: impl IntoIterator<Item = String>,
    bin: &str,
) -> Result<Option<PathBuf>> {
    let filtered = config
        .get_tool_request_set()
        .await?
        .filter_by_tool(tools.into_iter().collect::<std::collections::HashSet<_>>());
    if !filtered.tools.is_empty() {
        let mut ts = filtered.into_toolset();
        Box::pin(ts.resolve(config)).await?;
        if let Some(bin) = ts.which_bin(config, bin).await {
            return Ok(Some(bin));
        }
    }
    Ok(which_non_pristine_executable(bin))
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs;

    #[cfg(unix)]
    #[test]
    fn outside_lookup_skips_shim_files_and_the_destination() {
        let root = tempfile::tempdir().unwrap();
        let program = |dir: &str, contents: &str| {
            let dir = root.path().join(dir);
            fs::create_dir_all(&dir).unwrap();
            let path = dir.join("pnpm");
            fs::write(&path, contents).unwrap();
            file::make_executable(&path).unwrap();
            (dir, path)
        };
        // A shim script outside a directory named `shims`.
        let (shared, _) = program("shared", "#!/bin/sh\n# mise generated shim\n");
        let (destination, installed) = program("installs/pnpm/1/bin", "#!/bin/sh\n");
        // A link into the destination from elsewhere.
        let linked = root.path().join("linked");
        fs::create_dir_all(&linked).unwrap();
        std::os::unix::fs::symlink(installed, linked.join("pnpm")).unwrap();
        let (first, expected) = program("first", "#!/bin/sh\n");
        let (second, _) = program("second", "#!/bin/sh\n");
        let dirs = vec![shared, destination, linked, first, second];
        assert_eq!(
            which_outside_mise("pnpm", &dirs, &root.path().join("installs/pnpm/1")),
            Some(expected)
        );
    }

    #[cfg(windows)]
    #[test]
    fn outside_lookup_tries_the_next_extension_in_a_directory() {
        let dir = tempfile::tempdir_in(env::MISE_BIN.parent().unwrap()).unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::hard_link(env::MISE_BIN.as_path(), outside.join("pnpm.exe")).unwrap();
        fs::write(outside.join("pnpm.cmd"), "@echo off\r\n").unwrap();

        assert_eq!(
            which_outside_mise(
                "pnpm",
                std::slice::from_ref(&outside),
                &dir.path().join("installs")
            ),
            Some(outside.join("pnpm.cmd"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn internal_lookup_skips_a_foreign_mise_shim() {
        let outer_shims = tempfile::tempdir().unwrap();
        let real_bin = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(&*env::MISE_BIN, outer_shims.path().join("sops")).unwrap();
        let sops = real_bin.path().join("sops");
        fs::write(&sops, "#!/bin/sh\n").unwrap();
        file::make_executable(&sops).unwrap();
        let dirs = vec![
            outer_shims.path().to_path_buf(),
            real_bin.path().to_path_buf(),
        ];
        assert_eq!(which_non_pristine_executable_in("sops", &dirs), Some(sops));
    }

    #[cfg(unix)]
    #[test]
    fn internal_lookup_rejects_a_foreign_mise_shim_without_a_fallback() {
        let outer_shims = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(&*env::MISE_BIN, outer_shims.path().join("sops")).unwrap();
        assert_eq!(
            which_non_pristine_executable_in("sops", &[outer_shims.path().to_path_buf()]),
            None
        );
    }

    #[test]
    fn internal_lookup_skips_a_foreign_mise_hard_link() {
        // A stand-in for mise, not the running test binary: macOS checks a binary again
        // after it gets a new hard link, which held up the start of every test that
        // came next for more than their time limit.
        let dir = tempfile::tempdir().unwrap();
        let mise_bin = dir.path().join("mise-fixture");
        fs::write(&mise_bin, "#!/bin/sh\n").unwrap();
        file::make_executable(&mise_bin).unwrap();
        let outer_shims = dir.path().join("outer-shims");
        let real_bin = dir.path().join("real-bin");
        fs::create_dir_all(&outer_shims).unwrap();
        fs::create_dir_all(&real_bin).unwrap();
        let name = format!("sops{}", std::env::consts::EXE_SUFFIX);
        fs::hard_link(&mise_bin, outer_shims.join(&name)).unwrap();
        let sops = real_bin.join(&name);
        fs::write(&sops, "#!/bin/sh\n").unwrap();
        file::make_executable(&sops).unwrap();

        assert_eq!(
            which_executable_skipping("sops", &[outer_shims.clone(), real_bin], &mise_bin),
            Some(sops)
        );
        assert_eq!(
            which_executable_skipping("sops", &[outer_shims], &mise_bin),
            None
        );
    }

    #[cfg(windows)]
    #[test]
    fn internal_lookup_rejects_interpreter_only_extensions() {
        for name in ["sops.ps1", "sops.vbs"] {
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join(name);
            fs::write(&script, "exit 42\n").unwrap();
            assert!(file::is_executable(&script));
            assert_eq!(
                which_non_pristine_executable_in("sops", &[dir.path().to_path_buf()]),
                None
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn internal_lookup_skips_a_bare_script_for_native_fallback() {
        let scripts = tempfile::tempdir().unwrap();
        let native = tempfile::tempdir().unwrap();
        fs::write(
            scripts.path().join("sops"),
            "#!/usr/bin/env bash\nexit 42\n",
        )
        .unwrap();
        let sops = native.path().join("sops.cmd");
        fs::write(&sops, "@echo off\r\n").unwrap();

        assert_eq!(
            which_non_pristine_executable_in(
                "sops",
                &[scripts.path().to_path_buf(), native.path().to_path_buf()]
            ),
            Some(sops)
        );
        assert_eq!(
            which_non_pristine_executable_in("sops", &[scripts.path().to_path_buf()]),
            None
        );
    }

    #[test]
    #[cfg(windows)]
    fn which_in_dirs_skips_shebang_script_for_node_npm_layout() {
        // The exact on-disk shape of installs\node\<version>: a bare `npm` that is a
        // `#!/usr/bin/env bash` script, an `npm.cmd`, an `npm.ps1`, and no `npm.exe`. On
        // Windows the node plugin puts that directory itself on PATH.
        //
        // The paired assertion is the point. The permissive predicate answers with the
        // bash script, because `executable_names` puts the bare name first and
        // `file::is_executable` accepts a shebang — and that is precisely why
        // `NPM_PROGRAM = "npm.cmd"` had to be hardcoded. The spawnable predicate walks
        // past it to `npm.cmd`, which is what makes the hardcode removable.
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("npm"), "#!/usr/bin/env bash\nexit 0\n").unwrap();
        fs::write(dir.path().join("npm.cmd"), "@echo off\n").unwrap();
        fs::write(dir.path().join("npm.ps1"), "exit 0\n").unwrap();
        fs::write(dir.path().join("node.exe"), "MZ").unwrap();

        let dirs = || vec![dir.path().to_path_buf()];
        assert_eq!(
            which_in_dirs(dirs(), "npm", false),
            Some(dir.path().join("npm")),
            "the permissive predicate still answers with the shebang script"
        );
        assert_eq!(
            which_in_dirs(dirs(), "npm", true),
            Some(dir.path().join("npm.cmd")),
            "the spawnable predicate has to walk past it to npm.cmd"
        );
    }

    #[test]
    #[cfg(windows)]
    fn which_in_dirs_rejects_interpreter_only_extensions() {
        // A .ps1 needs `pwsh -File` and a .vbs needs wscript/cscript, so neither can be
        // handed to Command::new — but both extensions are in the default
        // windows_executable_extensions list, so the permissive predicate accepts them.
        //
        // Casing is deliberately not exercised here: `which_in_dirs` builds its candidates
        // from `executable_names`, whose entries are always lowercase, so the guard would
        // never see an uppercase extension through this path however the file is named on a
        // case-insensitive filesystem. See
        // `is_spawnable_rejects_interpreter_only_extensions_case_insensitively`.
        for name in ["pipx.ps1", "pipx.vbs"] {
            let dir = tempfile::tempdir().unwrap();
            fs::write(dir.path().join(name), "exit 42\n").unwrap();
            let dirs = || vec![dir.path().to_path_buf()];
            assert!(
                which_in_dirs(dirs(), "pipx", false).is_some(),
                "{name} must still satisfy the permissive predicate"
            );
            assert_eq!(
                which_in_dirs(dirs(), "pipx", true),
                None,
                "{name} cannot be spawned directly"
            );
        }
    }

    #[test]
    #[cfg(windows)]
    fn which_in_dirs_prefers_exe_over_cmd_within_a_directory() {
        // `executable_names` orders by the settings list, where `exe` precedes `cmd`.
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("tool.cmd"), "@echo off\n").unwrap();
        fs::write(dir.path().join("tool.exe"), "MZ").unwrap();
        assert_eq!(
            which_in_dirs(vec![dir.path().to_path_buf()], "tool", true),
            Some(dir.path().join("tool.exe"))
        );
    }

    #[test]
    #[cfg(windows)]
    fn which_in_dirs_is_directory_major() {
        // Pins the ordering decision. `which_non_pristine_executable` is name-major and
        // would answer dir_b/tool.exe here, because it tries every directory for one name
        // before moving to the next name. This resolver is directory-major, like
        // CreateProcess+PATHEXT and like Backend::which, so the earlier directory wins even
        // though its candidate has a later extension.
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        fs::write(dir_a.path().join("tool.cmd"), "@echo off\n").unwrap();
        fs::write(dir_b.path().join("tool.exe"), "MZ").unwrap();
        assert_eq!(
            which_in_dirs(
                vec![dir_a.path().to_path_buf(), dir_b.path().to_path_buf()],
                "tool",
                true
            ),
            Some(dir_a.path().join("tool.cmd"))
        );
    }

    #[test]
    #[cfg(windows)]
    fn is_spawnable_rejects_interpreter_only_extensions_case_insensitively() {
        // The casing guard inside `can_execute_directly`, exercised where it is actually
        // reachable: with a path read off disk rather than one built from
        // `executable_names`. `task::task_executor` hands it exactly such a path when
        // deciding whether a file task can be executed directly, so an uppercase `.PS1`
        // there must be rejected — Windows extensions are case-insensitive while the guard
        // compares strings.
        //
        // The paired `is_executable` assertion is the point: these files do look executable
        // (their extensions are in windows_executable_extensions), which is why the spawn
        // side needs a predicate of its own.
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.ps1", "b.PS1", "c.vbs", "d.VBS"] {
            let path = dir.path().join(name);
            fs::write(&path, "exit 0\n").unwrap();
            assert!(!file::is_spawnable(&path), "{name} must not be spawnable");
            assert!(
                file::is_executable(&path),
                "{name} should still satisfy the permissive predicate"
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn which_in_path_value_finds_a_binary_on_the_given_path() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("fnox-fixture");
        fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        let other = tempfile::tempdir().unwrap();
        let path = std::env::join_paths([other.path(), dir.path()]).unwrap();
        assert_eq!(
            which_in_path_value_no_shims_spawnable("fnox-fixture", &path),
            Some(bin)
        );
        assert_eq!(
            which_in_path_value_no_shims_spawnable("fnox-fixture", other.path().as_os_str()),
            None
        );
    }

    #[test]
    #[cfg(windows)]
    fn which_in_dirs_ignores_missing_candidates() {
        // Guards the is_file() composition in `is_spawnable`. `can_execute_directly` is
        // pure extension inspection on Windows, so without that guard the `tool.exe`
        // candidate answers true for a file that was never created. Removing the guard
        // breaks this test and the node-layout one above, both by returning a path to a
        // file that does not exist.
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            which_in_dirs(vec![dir.path().to_path_buf()], "tool", true),
            None
        );
        assert_eq!(
            which_in_dirs(vec![dir.path().to_path_buf()], "tool", false),
            None
        );
    }

    #[test]
    #[cfg(unix)]
    fn which_in_dirs_skips_directory_in_earlier_dir() {
        // A tool's bin dir can hold a mode-0755 directory named like another tool's
        // binary (hunk ships `skills/`). It passes the x-bit check, so the lookup must
        // reject it and keep walking instead of resolving to something unspawnable.
        use std::os::unix::fs::PermissionsExt;

        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        fs::create_dir(first.path().join("skills")).unwrap();
        let bin = second.path().join("skills");
        fs::write(&bin, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();

        for spawnable in [false, true] {
            assert_eq!(
                which_in_dirs(
                    vec![first.path().to_path_buf(), second.path().to_path_buf()],
                    "skills",
                    spawnable
                ),
                Some(bin.clone()),
                "spawnable={spawnable}"
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn is_spawnable_matches_is_executable_on_unix() {
        // "unix stays byte-identical" as a checked claim rather than a comment. The
        // directory case is the sharp one: `is_executable` answers true for a mode-0755
        // directory, so an ungated is_file() in `is_spawnable` would silently narrow every
        // unix lookup built on it.
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let tool = dir.path().join("tool");
        fs::write(&tool, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        let plain = dir.path().join("plain");
        fs::write(&plain, "not executable\n").unwrap();
        fs::set_permissions(&plain, fs::Permissions::from_mode(0o644)).unwrap();
        let subdir = dir.path().join("subdir");
        fs::create_dir(&subdir).unwrap();

        assert!(file::is_spawnable(&tool));
        assert!(!file::is_spawnable(&plain));
        assert_eq!(
            file::is_spawnable(&subdir),
            file::is_executable(&subdir),
            "a mode-0755 directory must be answered the same either way"
        );
        assert_eq!(
            which_in_dirs(vec![dir.path().to_path_buf()], "tool", true),
            which_in_dirs(vec![dir.path().to_path_buf()], "tool", false),
            "both predicates agree on unix"
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn which_in_dirs_spawnable_ignores_case_insensitive_match() {
        // aws-cli's pkg payload ships an executable-bit `Python` dylib; on a
        // case-insensitive volume a lookup for `python` must not resolve to it.
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let dylib = dir.path().join("Python");
        fs::write(&dylib, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&dylib, fs::Permissions::from_mode(0o755)).unwrap();
        let dirs = || vec![dir.path().to_path_buf()];
        assert_eq!(which_in_dirs(dirs(), "Python", true), Some(dylib));
        assert_eq!(which_in_dirs(dirs(), "python", true), None);
    }
}
