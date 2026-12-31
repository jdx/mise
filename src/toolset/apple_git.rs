//! Apple's `git` in a flake shell.
//!
//! `/usr/bin/git` starts the real one through `xcrun` in `DEVELOPER_DIR`. A shell made with
//! `mkShell` sets that to nixpkgs' SDK, whose own `xcrun` finds Apple's programs only through
//! the links that `xcode-select -s` leaves. A Mac where nobody ran that has none, and there
//! `git` stops with `tool 'git' not found`, as it does in `nix develop`.
//!
//! mise keeps the shell as the flake has it and says how to select a developer folder.
use super::FlakeEnv;
use crate::config::env_directive::EnvDirective;
use std::path::{Path, PathBuf};

#[cfg(all(nix_store, target_os = "macos"))]
const HINT: &str = "flake_apple_git";
/// Its own, since whoever installs the tools has to select them after that.
#[cfg(all(nix_store, target_os = "macos"))]
const NO_TOOLS_HINT: &str = "flake_apple_git_missing";

/// What `xcode-select -s` leaves, where nixpkgs' `xcrun` looks.
const SELECTED: [&str; 2] = ["var/select/developer_dir", "var/db/xcode_select_link"];

/// What there is to select, the first being what macOS uses by itself, each with its `git`.
const DEVELOPER_DIRS: [(&str, &str); 2] = [
    ("Applications/Xcode.app", "Contents/Developer/usr/bin/git"),
    ("Library/Developer/CommandLineTools", "usr/bin/git"),
];

/// Whether [hint] could have something to say, before the environment is composed for it.
/// Once a developer folder is selected, it also forgets that the hint was shown, so that the
/// problem is named again if it comes back.
#[cfg(all(nix_store, target_os = "macos"))]
pub fn may_hint(flake: &FlakeEnv) -> bool {
    if !(flake.variables.get("DEVELOPER_DIR")).is_some_and(|sdk| is_without_git(sdk)) {
        return false;
    }
    if is_selected(Path::new("/")) {
        crate::hint::forget(HINT);
        crate::hint::forget(NO_TOOLS_HINT);
        return false;
    }
    [HINT, NO_TOOLS_HINT]
        .into_iter()
        .any(crate::hint::hint_would_display)
}

/// Whether mise needn't resolve the project's `[env]` to know the `PATH` and `DEVELOPER_DIR` of
/// its shell: nothing there can change them, or runs or reads something to find out.
#[cfg(all(nix_store, target_os = "macos"))]
pub fn is_plain_env(config: &crate::config::Config) -> jdx_err::Result<bool> {
    use crate::config::{Settings, SettingsExt};
    let mut entries = vec![];
    for file in config.config_files.values() {
        entries.extend(file.env_entries()?);
    }
    Ok(Settings::get().env_files().is_empty() && entries.iter().all(is_plain))
}

fn is_plain(entry: &EnvDirective) -> bool {
    use EnvDirective::*;
    let (Val(key, ..) | Default(key, ..) | Rm(key, _) | Required(key, _)) = entry else {
        return false;
    };
    // A template can start commands.
    let is_template =
        matches!(entry, Val(_, value, _) | Default(_, value, _) if value.contains('{'));
    !is_template && !entry.options().tools && !["PATH", "DEVELOPER_DIR"].contains(&key.as_str())
}

/// Show the hint, once, if Apple's `git` cannot start in a command's environment: with this
/// `path` and `developer_dir`, the last word of every layer.
#[cfg(all(nix_store, target_os = "macos"))]
pub fn hint(
    flake: &FlakeEnv,
    path: impl IntoIterator<Item = PathBuf>,
    developer_dir: Option<&str>,
) {
    match missing(Path::new("/"), flake, path, developer_dir) {
        Some(Missing::Selection(dir)) => crate::hint!(
            HINT,
            "Apple's git can't start in this flake shell until a developer folder is selected on this Mac, see https://mise.jdx.dev/dev-tools/backends/nix.html#apple-git. To select one, run",
            format!("sudo xcode-select -s {}", dir.display())
        ),
        Some(Missing::Tools) => crate::hint!(
            NO_TOOLS_HINT,
            "this flake shell has no git, and Apple's isn't installed. Add pkgs.git to the shell, or install Apple's Command Line Tools with",
            "xcode-select --install"
        ),
        None => {}
    }
}

/// Why Apple's `git` cannot start in a flake shell.
#[cfg_attr(test, derive(Debug, PartialEq))]
enum Missing {
    /// This developer folder is there and not selected.
    Selection(PathBuf),
    /// There is none. Then `git` doesn't work without the shell either, but there macOS offers
    /// to install it.
    Tools,
}

/// Whether this is an SDK of nixpkgs. A shell can also name a real Xcode, which has its git. And
/// without an `xcrun`, selecting a folder doesn't help.
fn is_without_git(developer_dir: &str) -> bool {
    let bin = Path::new(developer_dir).join("usr/bin");
    !bin.join("git").exists() && bin.join("xcrun").exists()
}

fn is_selected(root: &Path) -> bool {
    SELECTED
        .iter()
        .any(|link| root.join(link).symlink_metadata().is_ok())
}

/// What Apple's `git` lacks. None if it starts already or if `git` is another one. `root` is `/`
/// except in tests. This only looks at files: starting `/usr/bin/git` can take long or open a
/// dialog.
fn missing(
    root: &Path,
    flake: &FlakeEnv,
    path: impl IntoIterator<Item = PathBuf>,
    developer_dir: Option<&str>,
) -> Option<Missing> {
    // `[env]` can set another one, or none.
    let sdk = developer_dir.filter(|dir| {
        !dir.is_empty() && flake.variables.get("DEVELOPER_DIR").map(String::as_str) == Some(*dir)
    })?;
    if !is_without_git(sdk) || is_selected(root) {
        return None;
    }
    let cwd = crate::dirs::CWD.clone().unwrap_or_default();
    let path = std::env::join_paths(path).ok()?;
    // `xcrun` takes any other `git` on `PATH`, also one after `/usr/bin` such as Homebrew's.
    let apple = root.join("usr/bin/git");
    let mut gits = which::which_in_all("git", Some(path), cwd).ok()?.peekable();
    if gits.peek().is_none() || gits.any(|git| git != apple) {
        return None;
    }
    let installed = DEVELOPER_DIRS
        .iter()
        .find(|(dir, git)| root.join(dir).join(git).exists());
    Some(match installed {
        Some((dir, _)) => Missing::Selection(root.join(dir)),
        None => Missing::Tools,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::config::config_file::{ConfigFile, mise_toml::MiseToml};
    use crate::toolset::FlakePosition;
    use pretty_assertions::assert_eq;

    /// A Mac with Command Line Tools and nothing selected, and a shell of `mkShell`.
    struct Mac {
        root: tempfile::TempDir,
        flake: FlakeEnv,
    }

    impl Mac {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let sdk = root.path().join("nix/apple-sdk");
            let mac = Self {
                flake: FlakeEnv {
                    root: root.path().join("project"),
                    shell: "shell.drv".into(),
                    variables: [("DEVELOPER_DIR".into(), sdk.to_str().unwrap().into())].into(),
                    trusted: false,
                    inputs: root.path().join("nix"),
                    position: FlakePosition::Top,
                },
                root,
            };
            mac.program("usr/bin/git");
            mac.program("nix/apple-sdk/usr/bin/xcrun");
            mac.program("nix/clang/bin/clang");
            mac.program("Library/Developer/CommandLineTools/usr/bin/git");
            mac
        }

        fn at(&self, path: &str) -> PathBuf {
            self.root.path().join(path)
        }

        fn program(&self, path: &str) {
            use std::os::unix::fs::PermissionsExt;
            let path = self.at(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        fn select(&self, link: &str, target: &str) {
            let link = self.at(link);
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(self.at(target), link).unwrap();
        }

        fn with(&self, path: &[&str], developer_dir: Option<&str>) -> Option<Missing> {
            let path = path.iter().map(|dir| self.at(dir));
            missing(self.root.path(), &self.flake, path, developer_dir)
        }

        /// In the shell's environment, with nothing over it.
        fn found(&self) -> Option<Missing> {
            let sdk = self.flake.variables.get("DEVELOPER_DIR");
            self.with(&["nix/clang/bin", "usr/bin"], sdk.map(String::as_str))
        }
    }

    #[test]
    fn a_mac_without_a_selected_folder_is_told_what_to_select() {
        let mac = Mac::new();
        let select = |dir| Some(Missing::Selection(mac.at(dir)));
        assert_eq!(mac.found(), select("Library/Developer/CommandLineTools"));
        // macOS uses Xcode.app if there is one: selecting the tools would take xcodebuild away.
        mac.program("Applications/Xcode.app/Contents/Developer/usr/bin/git");
        assert_eq!(mac.found(), select("Applications/Xcode.app"));
        std::fs::remove_dir_all(mac.at("Library")).unwrap();
        assert_eq!(mac.found(), select("Applications/Xcode.app"));
        std::fs::remove_dir_all(mac.at("Applications")).unwrap();
        assert_eq!(mac.found(), Some(Missing::Tools));
    }

    #[test]
    fn either_link_is_a_selected_folder() {
        for link in SELECTED {
            let mac = Mac::new();
            mac.select(link, "Library/Developer/CommandLineTools");
            assert_eq!(mac.found(), None, "{link}");
        }
        // It is selected, only gone: that is another problem.
        let mac = Mac::new();
        mac.select(SELECTED[1], "Applications/Gone.app");
        assert_eq!(mac.found(), None);
    }

    #[test]
    fn another_git_is_no_problem() {
        let mac = Mac::new();
        let sdk = mac.flake.variables["DEVELOPER_DIR"].clone();
        mac.program("tools/git/bin/git");
        assert_eq!(mac.with(&["tools/git/bin", "usr/bin"], Some(&sdk)), None);
        assert_eq!(mac.with(&["usr/bin", "tools/git/bin"], Some(&sdk)), None);
        // Such as mise's shim of a tool without a version. That ends at /usr/bin/git, whose
        // xcrun starts the shim again: selecting a folder doesn't help.
        mac.program("shims/git");
        assert_eq!(mac.with(&["shims", "usr/bin"], Some(&sdk)), None);
        assert_eq!(mac.with(&["usr/bin", "shims"], Some(&sdk)), None);
        assert!(mac.with(&["usr/bin", "usr/bin"], Some(&sdk)).is_some());
        // No git at all, as in the sandbox of `mise nix dev`.
        assert_eq!(mac.with(&["nix/clang/bin"], Some(&sdk)), None);
    }

    #[test]
    fn only_the_shells_own_sdk_is_the_problem() {
        let mut mac = Mac::new();
        let path = ["nix/clang/bin", "usr/bin"];
        // `[env]` removes, empties or replaces it.
        assert_eq!(mac.with(&path, None), None);
        assert_eq!(mac.with(&path, Some("")), None);
        assert_eq!(mac.with(&path, Some("/another")), None);
        // The shell names a real Xcode, or an SDK without an xcrun.
        mac.program("nix/apple-sdk/usr/bin/git");
        assert_eq!(mac.found(), None);
        std::fs::remove_dir_all(mac.at("nix/apple-sdk/usr/bin")).unwrap();
        assert_eq!(mac.found(), None);
        // A shell of `mkShellNoCC`.
        mac.flake.variables.clear();
        assert_eq!(mac.found(), None);
    }

    #[test]
    fn only_plain_variables_need_no_environment() {
        let all_plain = |env: &str| {
            let file = tempfile::Builder::new().suffix(".toml").tempfile().unwrap();
            std::fs::write(file.path(), format!("[env]\n{env}")).unwrap();
            let config = MiseToml::from_file(file.path()).unwrap();
            let entries = config.env_entries().unwrap();
            assert!(!entries.is_empty(), "{env}");
            entries.iter().all(is_plain)
        };
        for env in [
            "A = 'plain'",
            "A = 1",
            "A = false",
            "A = { default = 'x' }",
            "A = { required = true }",
        ] {
            assert!(all_plain(env), "{env}");
        }
        for env in [
            "_.source = 'env.sh'",
            "_.source = { path = 'env.sh', tools = true }",
            "_.path = 'bin'",
            "_.file = '.env'",
            "_.python.venv = '.venv'",
            "_.my-plugin = { a = 1 }",
            "A = \"{{ exec(command='touch x') }}\"",
            "A = { default = \"{{ exec(command='touch x') }}\" }",
            "A = { value = 'x', tools = true }",
            "PATH = '/x'",
            "DEVELOPER_DIR = '/x'",
            "DEVELOPER_DIR = false",
            "A = 'plain'\n_.source = 'env.sh'",
        ] {
            assert!(!all_plain(env), "{env}");
        }
    }
}
