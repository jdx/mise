//! The login shell in Termux on Android.
//!
//! Termux starts its sessions with `$PREFIX/bin/login`, a script that runs the
//! shell `~/.termux/shell` links to, or a default one without that link. The
//! account database is Android's: it names the same shell for every app and
//! nobody can change it. There is no `/etc/shells` either. Termux's own `chsh`
//! only writes the link, and before termux-tools 1.48 it takes nothing but the
//! name of a shell in `$PREFIX/bin` and exits with 0 when it refuses one, so
//! mise writes the link itself.

use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use jdx_err::{Result, WrapErr, bail};
use mise_util::file::display_path;

use super::{LoginShellRequest, LoginShellState, LoginShellStatus};

const DEFAULT_PREFIX: &str = "/data/data/com.termux/files/usr";

/// The link below the home directory, as Termux's `login` spells it.
const LINK: &str = ".termux/shell";

#[derive(Debug, Clone)]
pub(super) struct Termux {
    prefix: PathBuf,
    /// `~/.termux/shell`
    link: PathBuf,
    /// Before termux-tools 1.48, `login` starts a linked shell that belongs to
    /// the app's group, where later ones ask for a file they can execute.
    /// They also differ in what a relative link is relative to.
    checks_group: bool,
}

/// What is at `~/.termux/shell`.
#[derive(Debug, PartialEq, Eq)]
enum Link {
    Missing,
    To(PathBuf),
    /// A file or directory, which mise never replaces
    Unexpected,
}

impl Termux {
    /// Termux, when mise runs in it. The home directory is `$HOME`, as in
    /// Termux's scripts: the account database has none for an app.
    pub(super) fn detect() -> Option<Self> {
        if !cfg!(target_os = "android") {
            return None;
        }
        Self::at(std::env::var_os("PREFIX"), &mise_util::env::HOME)
    }

    /// The `login` in `prefix` has to be one that reads the link. Android has
    /// other environments, such as `adb shell`, and Nix-on-Droid, which is
    /// made from Termux and has a `login` that doesn't.
    fn at(prefix: Option<OsString>, home: &Path) -> Option<Self> {
        let prefix = prefix
            .filter(|prefix| !prefix.is_empty())
            .map_or_else(|| PathBuf::from(DEFAULT_PREFIX), PathBuf::from);
        let login = std::fs::read(prefix.join("bin/login")).ok()?;
        let has = |text: &str| login.windows(text.len()).any(|b| b == text.as_bytes());
        has(LINK).then(|| Self {
            prefix,
            link: home.join(LINK),
            checks_group: has("-G ~/.termux/shell"),
        })
    }

    pub(super) fn prompt(&self, shell: &str) -> String {
        format!("login_shell: link {} to {shell}?", display_path(&self.link))
    }

    pub(super) fn status(
        &self,
        request: &LoginShellRequest,
        user: String,
    ) -> Result<LoginShellStatus> {
        let link = self.link()?;
        let current = self.current(&link);
        // the same directory entry, which a relative link spells differently
        let relative = matches!(&link, Link::To(target) if target.is_relative());
        let starts = |shell: &Path| {
            let same = shell == current || (relative && place(shell) == place(&current));
            // apply then says what is wrong with a shell that is linked already
            same && (link == Link::Missing || self.problem_with(shell).is_none())
        };
        let resolved = self.resolve(request);
        let set = resolved.as_ref().is_some_and(|s| starts(Path::new(s)));
        let current = current.to_string_lossy().to_string();
        let state = match &resolved {
            None => LoginShellState::Unresolved,
            Some(_) if set => LoginShellState::Set,
            Some(_) => LoginShellState::Differs {
                current: current.clone(),
            },
        };
        Ok(LoginShellStatus {
            request: request.clone(),
            user,
            current,
            resolved,
            shell_listed: None,
            state,
        })
    }

    pub(super) fn apply(&self, request: &LoginShellRequest, dry_run: bool) -> Result<()> {
        let link = self.link()?;
        if link == Link::Unexpected {
            bail!(
                "login_shell: {} is not a symlink, leaving it and the login shell unchanged. Move it away to let mise set the login shell",
                display_path(&self.link)
            );
        }
        let Some(shell) = self.resolve(request) else {
            return super::apply_unresolved(request, dry_run);
        };
        let problem = self.problem_with(Path::new(&shell));
        let dir = self.link.parent().expect("the link is below home");
        if dry_run {
            if let Some(problem) = problem {
                // an earlier bootstrap step may still install it
                miseprintln!("# login_shell: {problem}, so this fails unless that changes first");
            }
            if !dir.is_dir() {
                miseprintln!(
                    "{}",
                    shell_words::join(["mkdir", "-p", &dir.to_string_lossy()])
                );
            }
            miseprintln!(
                "{}",
                shell_words::join(["ln", "-sfn", &shell, &self.link.to_string_lossy()])
            );
            return Ok(());
        }
        if let Some(problem) = problem {
            bail!("login_shell: {problem}, leaving the login shell unchanged");
        }
        mise_util::file::create_dir_all(dir)?;
        if link == Link::Missing {
            // fails if something was put there in the meantime
            std::os::unix::fs::symlink(&shell, &self.link)
                .wrap_err_with(|| format!("failed to create {}", display_path(&self.link)))?;
        } else {
            mise_util::file::make_symlink(Path::new(&shell), &self.link)?;
        }
        Ok(())
    }

    /// Absolute path to apply. A name is looked for on `PATH`, then in
    /// `$PREFIX/bin`: the other places package managers use elsewhere don't
    /// exist here, and `/bin` holds Android's own shell.
    fn resolve(&self, request: &LoginShellRequest) -> Option<String> {
        if Path::new(&request.shell).is_absolute() {
            return Some(request.shell.clone());
        }
        let mut dirs = mise_util::env::PATH.clone();
        dirs.push(self.prefix.join("bin"));
        dirs.retain(|dir| dir.is_absolute() && !mise_util::file::is_mise_shims_dir(dir));
        super::resolve_shell_name(&request.shell, &dirs)
            .map(|path| path.to_string_lossy().to_string())
    }

    fn link(&self) -> Result<Link> {
        let read = || format!("failed to read {}", display_path(&self.link));
        match std::fs::symlink_metadata(&self.link) {
            Ok(metadata) if metadata.is_symlink() => Ok(Link::To(
                std::fs::read_link(&self.link).wrap_err_with(read)?,
            )),
            Ok(_) => Ok(Link::Unexpected),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(Link::Missing),
            Err(err) => Err(err).wrap_err_with(read),
        }
    }

    /// The shell a new session starts. `login` passes over a link to something
    /// it can't run. A file in place of the link is shown as it is, because
    /// Termux's versions differ in what they do with one.
    fn current(&self, link: &Link) -> PathBuf {
        match link {
            Link::Unexpected => self.link.clone(),
            Link::To(target) => {
                let link_is_relative = target.is_relative();
                let mut target = self.link_base().join(target);
                let starts = if self.checks_group {
                    self.has_app_group(&target)
                } else {
                    super::account_can_execute(&target) && !self.is_login(&target)
                };
                if !starts {
                    return self.default_shell();
                }
                if link_is_relative {
                    target = place(&target).unwrap_or(target);
                }
                target
            }
            Link::Missing => self.default_shell(),
        }
    }

    /// What a relative link is relative to for `login`: its own directory, or
    /// since termux-tools 1.48 the directory a session starts in, which is
    /// home by default.
    fn link_base(&self) -> &Path {
        let dir = self.link.parent().expect("the link is below home");
        if self.checks_group {
            dir
        } else {
            dir.parent().expect("~/.termux is below home")
        }
    }

    /// Whether `path` belongs to the group of the app, which is the one that
    /// Termux's own files have. mise's own group is another when it is root.
    fn has_app_group(&self, path: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        let group = |path: &Path| std::fs::metadata(path).ok().map(|m| m.gid());
        group(path).is_some_and(|gid| group(&self.prefix.join("bin/login")) == Some(gid))
    }

    /// Whether `path` is `~/.termux/shell`, is below it, or is a link that
    /// leads to such a path.
    fn leads_through_link(&self, path: &Path) -> bool {
        let Some(link) = place(&self.link) else {
            return false;
        };
        let mut path = path.to_path_buf();
        // as many links as Linux follows
        for _ in 0..40 {
            if path.ancestors().any(|p| place(p).as_ref() == Some(&link)) {
                return true;
            }
            let Ok(target) = std::fs::read_link(&path) else {
                return false;
            };
            path = path.parent().unwrap_or(Path::new("/")).join(target);
        }
        false
    }

    /// Whether `path` is Termux's `login` script, under any name.
    fn is_login(&self, path: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        // a hard link has another path
        let id = |path: &Path| std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()));
        id(path).is_some_and(|file| id(&self.prefix.join("bin/login")) == Some(file))
    }

    /// What `login` starts without a link, in its order.
    fn default_shell(&self) -> PathBuf {
        ["bin/bash", "bin/sh"]
            .iter()
            .map(|shell| self.prefix.join(shell))
            .find(|shell| super::account_can_execute(shell))
            .unwrap_or_else(|| PathBuf::from("/system/bin/sh"))
    }

    /// Why Termux could not start `shell` through the link, if it couldn't.
    fn problem_with(&self, shell: &Path) -> Option<String> {
        if self.leads_through_link(shell) {
            return Some(format!(
                "{} is the link that names the login shell, not a shell",
                shell.display()
            ));
        }
        if !super::account_can_execute(shell) {
            return Some(format!(
                "{} is not a file that you can execute",
                shell.display()
            ));
        }
        if self.checks_group && !self.has_app_group(shell) {
            return Some(format!(
                "{} belongs to another group, and this version of Termux starts only a shell that belongs to your own",
                shell.display()
            ));
        }
        // it would start itself forever
        self.is_login(shell)
            .then(|| format!("{} is Termux's login script, not a shell", shell.display()))
    }
}

/// `path` with its directory resolved, but not a link in its last part.
fn place(path: &Path) -> Option<PathBuf> {
    let dir = path.parent()?.canonicalize().ok()?;
    Some(dir.join(path.file_name()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    /// A made-up prefix and home.
    struct Phone {
        root: tempfile::TempDir,
        termux: Termux,
    }

    impl Phone {
        fn new() -> Self {
            Self::with_login("SHELL_FILE=~/.termux/shell\n")
        }

        /// With the check of termux-tools before 1.48.
        fn old() -> Self {
            Self::with_login("if [ -G ~/.termux/shell ]; then\n")
        }

        fn with_login(login: &str) -> Self {
            let root = tempfile::tempdir().unwrap();
            let bin = root.path().join("usr/bin");
            std::fs::create_dir_all(&bin).unwrap();
            std::fs::create_dir(root.path().join("home")).unwrap();
            for shell in ["bash", "sh", "fish"] {
                executable(&bin.join(shell), "");
            }
            executable(&bin.join("login"), login);
            let termux = Termux::at(
                Some(root.path().join("usr").into()),
                &root.path().join("home"),
            )
            .unwrap();
            Self { root, termux }
        }

        fn path(&self, path: &str) -> String {
            self.root.path().join(path).to_string_lossy().to_string()
        }

        fn status(&self, shell: &str) -> LoginShellStatus {
            self.termux
                .status(&request(shell), "u0_a1".to_string())
                .unwrap()
        }

        fn link_to(&self, target: &str) {
            std::fs::create_dir_all(self.termux.link.parent().unwrap()).unwrap();
            symlink(target, &self.termux.link).unwrap();
        }

        fn target(&self) -> String {
            let target = std::fs::read_link(&self.termux.link).unwrap();
            target.to_string_lossy().to_string()
        }

        /// The names in `~/.termux`, to see leftovers.
        fn files(&self) -> Vec<String> {
            std::fs::read_dir(self.termux.link.parent().unwrap())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
                .collect()
        }
    }

    fn executable(path: &Path, contents: &str) {
        std::fs::write(path, contents).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn request(shell: &str) -> LoginShellRequest {
        LoginShellRequest {
            shell: shell.to_string(),
        }
    }

    fn differs(current: &str) -> LoginShellState {
        LoginShellState::Differs {
            current: current.to_string(),
        }
    }

    #[test]
    fn test_only_a_login_that_reads_the_link_is_termux() {
        let phone = Phone::new();
        let at = |prefix: &str| Termux::at(Some(prefix.into()), Path::new("/home/u"));
        assert!(at(&phone.path("usr")).is_some());
        assert!(at(&phone.path("nothing")).is_none());
        // Nix-on-Droid's starts the shell its own config names
        executable(
            &phone.root.path().join("usr/bin/login"),
            "exec /nix/store/x\n",
        );
        assert!(at(&phone.path("usr")).is_none());
        // this target is not Android, or its Android has no Termux
        if !cfg!(target_os = "android") {
            assert!(Termux::detect().is_none());
        }
    }

    #[test]
    fn test_status_reads_the_link() {
        let phone = Phone::new();
        let fish = phone.path("usr/bin/fish");
        phone.link_to(&fish);
        let status = phone.status(&fish);
        assert_eq!(status.state, LoginShellState::Set);
        assert_eq!(status.current, fish);
        assert_eq!(status.shell_listed, None);
        assert_eq!(
            phone.status(&phone.path("usr/bin/bash")).state,
            differs(&fish)
        );
    }

    #[test]
    fn test_status_without_a_link_is_the_default_shell() {
        let phone = Phone::new();
        let bash = phone.path("usr/bin/bash");
        let fish = phone.path("usr/bin/fish");
        assert_eq!(phone.status(&fish).state, differs(&bash));
        assert_eq!(phone.status(&bash).state, LoginShellState::Set);
        // login passes over a link to a shell that is gone
        phone.link_to(&phone.path("gone"));
        assert_eq!(phone.status(&fish).state, differs(&bash));
        assert_eq!(phone.status(&phone.path("gone")).state, differs(&bash));
        std::fs::remove_file(&bash).unwrap();
        assert_eq!(phone.status(&fish).current, phone.path("usr/bin/sh"));
        std::fs::remove_file(phone.path("usr/bin/sh")).unwrap();
        assert_eq!(phone.status(&fish).current, "/system/bin/sh");
    }

    #[test]
    fn test_status_follows_a_relative_link_as_login_does() {
        for (phone, target) in [
            (Phone::new(), "home/fish"),
            (Phone::old(), "home/.termux/fish"),
        ] {
            let bash = phone.path("usr/bin/bash");
            phone.link_to("fish");
            // nothing is there, so login starts the default
            assert_eq!(phone.status(&bash).state, LoginShellState::Set);
            let fish = phone.path(target);
            executable(Path::new(&fish), "");
            let current = place(Path::new(&fish)).unwrap();
            assert_eq!(
                phone.status(&bash).state,
                differs(&current.to_string_lossy())
            );
            assert_eq!(phone.status(&fish).state, LoginShellState::Set);
        }
        for (phone, target) in [
            (Phone::new(), "../usr/bin/fish"),
            (Phone::old(), "../../usr/bin/fish"),
        ] {
            phone.link_to(target);
            let fish = phone.path("usr/bin/fish");
            assert_eq!(phone.status(&fish).state, LoginShellState::Set);
        }
    }

    #[test]
    fn test_status_is_not_set_for_a_linked_shell_that_cannot_run() {
        // the old login tries to start it, a later one starts the default
        for (phone, current) in [(Phone::old(), "home/plain"), (Phone::new(), "usr/bin/bash")] {
            let plain = phone.path("home/plain");
            std::fs::write(&plain, "").unwrap();
            phone.link_to(&plain);
            assert_eq!(phone.status(&plain).state, differs(&phone.path(current)));
        }
    }

    #[test]
    fn test_status_passes_over_a_link_to_the_login_script() {
        let phone = Phone::new();
        let login = phone.path("usr/bin/login");
        let bash = phone.path("usr/bin/bash");
        phone.link_to(&login);
        assert_eq!(phone.status(&bash).state, LoginShellState::Set);
        assert_eq!(phone.status(&login).state, differs(&bash));
    }

    #[test]
    fn test_old_login_starts_only_a_shell_of_its_group() {
        let phone = Phone::old();
        let fish = phone.path("usr/bin/fish");
        phone.termux.apply(&request(&fish), false).unwrap();
        assert_eq!(phone.status(&fish).state, LoginShellState::Set);
        // the system's shell is root's, unless the tests are too
        if !phone.termux.has_app_group(Path::new("/bin/sh")) {
            let err = phone.termux.apply(&request("/bin/sh"), false).unwrap_err();
            assert!(err.to_string().contains("another group"), "{err}");
            assert_eq!(phone.target(), fish);
            std::fs::remove_file(&phone.termux.link).unwrap();
            phone.link_to("/bin/sh");
            assert_eq!(
                phone.status("/bin/sh").state,
                differs(&phone.path("usr/bin/bash"))
            );
        }
        let phone = Phone::new();
        phone.termux.apply(&request("/bin/sh"), false).unwrap();
        assert_eq!(phone.status("/bin/sh").state, LoginShellState::Set);
    }

    #[test]
    fn test_apply_never_links_the_link_to_itself() {
        let phone = Phone::new();
        let fish = phone.path("usr/bin/fish");
        phone.link_to(&fish);
        symlink("home", phone.path("home-link")).unwrap();
        symlink("home/.termux/shell", phone.path("indirect")).unwrap();
        for shell in ["home/.termux/shell", "home-link/.termux/shell", "indirect"] {
            let request = request(&phone.path(shell));
            let err = phone.termux.apply(&request, false).unwrap_err();
            assert!(err.to_string().contains("names the login shell"), "{err}");
            assert_eq!(phone.target(), fish);
        }
        // a link to a directory, and a shell below it
        std::fs::remove_file(&phone.termux.link).unwrap();
        phone.link_to(&phone.path("usr/bin"));
        let below = request(&phone.path("home/.termux/shell/fish"));
        assert!(phone.termux.apply(&below, false).is_err());
        assert_eq!(phone.target(), phone.path("usr/bin"));
        // another link to the shell is fine, as in mise's installs
        symlink("usr/bin/fish", phone.path("latest")).unwrap();
        let latest = phone.path("latest");
        phone.termux.apply(&request(&latest), false).unwrap();
        assert_eq!(phone.target(), latest);
    }

    #[test]
    fn test_apply_creates_the_link() {
        let phone = Phone::new();
        // a shell installed by mise, outside the prefix
        let fish = phone.path("home/fish");
        executable(Path::new(&fish), "");
        phone.termux.apply(&request(&fish), true).unwrap();
        assert!(!phone.termux.link.parent().unwrap().exists());
        phone.termux.apply(&request(&fish), false).unwrap();
        assert_eq!(phone.target(), fish);
        assert_eq!(phone.status(&fish).state, LoginShellState::Set);
        assert_eq!(phone.files(), ["shell"]);
    }

    #[test]
    fn test_apply_replaces_a_link() {
        let phone = Phone::new();
        let fish = phone.path("usr/bin/fish");
        for old in [
            phone.path("usr/bin/bash"),
            phone.path("gone"),
            "fish".into(),
        ] {
            let _ = std::fs::remove_file(&phone.termux.link);
            phone.link_to(&old);
            phone.termux.apply(&request(&fish), true).unwrap();
            assert_eq!(phone.target(), old);
            phone.termux.apply(&request(&fish), false).unwrap();
            assert_eq!(phone.target(), fish);
            // again, with the link already right
            phone.termux.apply(&request(&fish), false).unwrap();
            assert_eq!(phone.target(), fish);
            assert_eq!(phone.files(), ["shell"]);
        }
        // the shell that was linked is left alone
        assert!(Path::new(&phone.path("usr/bin/bash")).is_file());
    }

    #[test]
    fn test_apply_never_replaces_a_file_or_directory() {
        let phone = Phone::new();
        let link = &phone.termux.link;
        let fish = phone.path("usr/bin/fish");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        executable(link, "my wrapper");
        assert_eq!(
            phone.status(&fish).state,
            differs(&phone.path("home/.termux/shell"))
        );
        for dry_run in [true, false] {
            for shell in [&*fish, "mise-test-termux-shell"] {
                let err = phone.termux.apply(&request(shell), dry_run).unwrap_err();
                assert!(err.to_string().contains("is not a symlink"), "{err}");
            }
        }
        assert_eq!(std::fs::read_to_string(link).unwrap(), "my wrapper");

        std::fs::remove_file(link).unwrap();
        std::fs::create_dir(link).unwrap();
        assert!(phone.termux.apply(&request(&fish), false).is_err());
        assert!(link.is_dir());
    }

    #[test]
    fn test_apply_refuses_what_termux_cannot_start() {
        let phone = Phone::new();
        let bash = phone.path("usr/bin/bash");
        phone.link_to(&bash);
        let plain = phone.path("home/plain");
        std::fs::write(&plain, "").unwrap();
        std::fs::hard_link(phone.path("usr/bin/login"), phone.path("home/login")).unwrap();
        for (shell, problem) in [
            (phone.path("home/login"), "Termux's login script"),
            (phone.path("gone"), "not a file that you can execute"),
            (plain, "not a file that you can execute"),
            (phone.path("home"), "not a file that you can execute"),
            (phone.path("usr/bin/login"), "Termux's login script"),
        ] {
            let err = phone.termux.apply(&request(&shell), false).unwrap_err();
            assert!(err.to_string().contains(problem), "{err}");
            assert_eq!(phone.target(), bash);
            // an earlier step may install it, so a preview goes on
            phone.termux.apply(&request(&shell), true).unwrap();
        }
    }

    #[test]
    fn test_a_name_resolves_in_the_prefix() {
        let phone = Phone::new();
        let shell = "mise-test-termux-shell";
        assert_eq!(phone.status(shell).state, LoginShellState::Unresolved);
        assert!(phone.termux.apply(&request(shell), false).is_err());
        assert!(phone.termux.apply(&request(shell), true).is_ok());
        let path = phone.path(&format!("usr/bin/{shell}"));
        executable(Path::new(&path), "");
        assert_eq!(phone.status(shell).resolved.as_deref(), Some(&*path));
        phone.termux.apply(&request(shell), false).unwrap();
        assert_eq!(phone.target(), path);
    }
}
