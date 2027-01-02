//! The account a root bootstrap acts for.
//!
//! `mise bootstrap pull` runs the bootstrap as root, from a checkout only root
//! can read. With `user` in `pull.toml` it names the account that plays the
//! part of whoever runs `mise bootstrap` under `mise bootstrap remote`: the
//! bootstrap sees it in [`USER_ENV`] and in `SUDO_USER`, as if that account
//! had run `sudo mise bootstrap`, and the parts that belong to the account run
//! as the account instead of as root.
//!
//! Such a part runs in a mise started as the account: with its IDs and
//! groups, an environment built from its passwd entry, and `/` as its working
//! directory ([`BootstrapUser::command`]). Root never writes into the
//! account's files or reads what the account could redirect. It streams a
//! copy of the configuration to that mise on stdin ([`write_tree`]), and the
//! account's mise unpacks it into a private directory of its own
//! ([`unpack_tree`]) and applies the part from there. The account cannot read
//! root's checkout, which keeps root's only, and nothing the account's mise
//! does reaches root: root only waits for it to exit.

use std::path::{Path, PathBuf};

use jdx_err::{Result, WrapErr, bail};

/// The account the bootstrap acts for, set by pull mode. Honored only when
/// mise runs as root; also what hooks, tasks and templates read
/// (`{{ env.MISE_BOOTSTRAP_USER }}`).
pub const USER_ENV: &str = "MISE_BOOTSTRAP_USER";

/// Set in the mise that runs a part as the account. That mise runs no hooks,
/// since root runs them, and applies only the account's share of a part that
/// root and the account split.
pub const AS_USER_ENV: &str = "__MISE_BOOTSTRAP_AS_USER";

/// The package managers whose packages belong to the account: Homebrew keeps
/// its prefix, which a normal account owns, and refuses to run as root.
pub const USER_MANAGERS: [&str; 2] = ["brew", "brew-cask"];

/// Whether `manager`'s packages are installed as the account.
pub fn is_user_manager(manager: &str) -> bool {
    USER_MANAGERS.contains(&manager)
}

/// Whether this mise was started to run a part as the bootstrap user.
pub fn running_as_user() -> bool {
    std::env::var_os(AS_USER_ENV).is_some_and(|value| !value.is_empty())
}

/// Whether this mise is a root bootstrap acting for an account, whose own
/// services it cannot see: the account's parts manage those.
pub(crate) fn acting_for_account() -> bool {
    !running_as_user()
        && crate::sudo::is_root()
        && std::env::var_os(USER_ENV).is_some_and(|name| !name.is_empty())
}

/// Checks that `name` can be a login name, and that it is not root's: root
/// runs the bootstrap already.
pub fn validate_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && !name.starts_with(['-', '.'])
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
    if !valid {
        bail!("{name:?} is not an account name");
    }
    if name == "root" {
        bail!("the bootstrap user cannot be root, which runs the bootstrap already");
    }
    Ok(())
}

/// An account the bootstrap acts for, as its passwd entry describes it.
#[derive(Debug, Clone)]
pub struct BootstrapUser {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: PathBuf,
    pub shell: PathBuf,
    #[cfg(unix)]
    groups: Vec<nix::libc::gid_t>,
}

impl BootstrapUser {
    /// Looks `name` up. The account must exist and must not be root, by name
    /// or by uid.
    #[cfg(unix)]
    pub fn lookup(name: &str) -> Result<Self> {
        validate_name(name)?;
        let Some(user) = mise_util::unix_accounts::user_by_name(name)? else {
            bail!("the bootstrap user {name:?} does not exist on this host");
        };
        if user.uid.is_root() {
            bail!("the bootstrap user {name:?} has uid 0, so it is root");
        }
        let groups = crate::account_tools::supplementary_groups(name, user.gid.as_raw())?;
        Ok(Self {
            name: user.name,
            uid: user.uid.as_raw(),
            gid: user.gid.as_raw(),
            home: user.dir,
            shell: user.shell,
            groups,
        })
    }

    #[cfg(not(unix))]
    pub fn lookup(name: &str) -> Result<Self> {
        validate_name(name)?;
        bail!("a bootstrap user needs macOS or Linux")
    }

    /// The account [`USER_ENV`] names, when mise runs as root and is not
    /// itself running a part as that account.
    pub fn from_env() -> Result<Option<Self>> {
        if running_as_user() || !crate::sudo::is_root() {
            return Ok(None);
        }
        match std::env::var(USER_ENV) {
            Ok(name) if !name.is_empty() => Self::lookup(&name)
                .wrap_err_with(|| format!("{USER_ENV}={name}"))
                .map(Some),
            _ => Ok(None),
        }
    }

    /// What a root bootstrap acting for this account sees, as under
    /// `sudo mise bootstrap` run by the account: [`USER_ENV`], `SUDO_USER`,
    /// `SUDO_UID` and `SUDO_GID`.
    pub fn sudo_env(&self) -> Vec<(&'static str, String)> {
        vec![
            (USER_ENV, self.name.clone()),
            ("SUDO_USER", self.name.clone()),
            ("SUDO_UID", self.uid.to_string()),
            ("SUDO_GID", self.gid.to_string()),
        ]
    }

    /// The account's `XDG_RUNTIME_DIR`, which exists while its systemd user
    /// manager runs: during a login session, or always with lingering.
    #[cfg(unix)]
    pub(crate) fn runtime_dir(&self) -> Option<PathBuf> {
        cfg!(target_os = "linux")
            .then(|| runtime_dir_in(Path::new("/run/user"), self.uid))
            .flatten()
    }

    #[cfg(not(unix))]
    pub(crate) fn runtime_dir(&self) -> Option<PathBuf> {
        None
    }

    /// `exe` as this account: its IDs and groups, an environment built from
    /// its passwd entry with mise's display settings and `PATH`, and `/` as
    /// the working directory. On Linux it reaches the account's systemd user
    /// manager if that runs. Needs root.
    #[cfg(unix)]
    pub fn command(&self, exe: &Path) -> Result<std::process::Command> {
        use std::os::unix::process::CommandExt;

        if !crate::sudo::is_root() {
            bail!("running a part as {} needs root", self.name);
        }
        let mut cmd = std::process::Command::new(exe);
        cmd.env_clear();
        let shell = if self.shell.as_os_str().is_empty() {
            Path::new("/bin/sh")
        } else {
            self.shell.as_path()
        };
        cmd.env("HOME", &self.home)
            .env("USER", &self.name)
            .env("LOGNAME", &self.name)
            .env("SHELL", shell)
            .env("MISE_YES", "1")
            // what root's run sees, so templates read the same in both
            .env(USER_ENV, &self.name)
            .env(AS_USER_ENV, &self.name);
        for key in PASSED_ENV {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        if let Some(dir) = self.runtime_dir() {
            cmd.env("XDG_RUNTIME_DIR", dir);
        }
        cmd.current_dir("/");
        let uid = nix::unistd::Uid::from_raw(self.uid);
        let gid = nix::unistd::Gid::from_raw(self.gid);
        let groups = self.groups.clone();
        // SAFETY: only async-signal-safe syscalls run between fork and exec.
        // The group list was built before the fork.
        unsafe {
            cmd.pre_exec(move || crate::account_tools::drop_privileges(uid, gid, &groups));
        }
        Ok(cmd)
    }

    #[cfg(not(unix))]
    pub fn command(&self, _exe: &Path) -> Result<std::process::Command> {
        bail!("a bootstrap user needs macOS or Linux")
    }
}

/// `base/<uid>`, if it is a directory that `uid` owns.
#[cfg(unix)]
fn runtime_dir_in(base: &Path, uid: u32) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;

    let dir = base.join(uid.to_string());
    let meta = std::fs::symlink_metadata(&dir).ok()?;
    (meta.is_dir() && meta.uid() == uid).then_some(dir)
}

/// What the account's mise keeps from root's environment: the search path,
/// so it finds the same programs, and how mise displays and logs.
#[cfg(unix)]
const PASSED_ENV: &[&str] = &[
    "PATH",
    "TERM",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "NO_COLOR",
    "CLICOLOR",
    "CLICOLOR_FORCE",
    "MISE_DEBUG",
    "MISE_TRACE",
    "MISE_LOG_LEVEL",
    "MISE_QUIET",
    "MISE_JOBS",
    // which project the copy of the configuration is of
    crate::merge_records::PROJECT_ENV,
    // where pull mode is, for the note about restarts it does not retry
    crate::pull::DIR_ENV,
];

/// Writes `root` as a tar stream to `out`, without its top-level `.git`.
/// Links are kept as links, and anything that is not a file, a directory or
/// a link is left out.
#[cfg(unix)]
pub fn write_tree(root: &Path, out: impl std::io::Write) -> Result<()> {
    let mut builder = jdx_tar::Builder::new(out);
    append_dir(&mut builder, root, Path::new(""))?;
    builder.into_inner()?.flush()?;
    Ok(())
}

#[cfg(unix)]
fn append_dir<W: std::io::Write>(
    builder: &mut jdx_tar::Builder<W>,
    root: &Path,
    rel: &Path,
) -> Result<()> {
    use jdx_tar::{EntryType, Header};
    use std::os::unix::fs::PermissionsExt;

    let dir = root.join(rel);
    let mut entries = std::fs::read_dir(&dir)
        .wrap_err_with(|| format!("reading {}", dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name();
        if rel.as_os_str().is_empty() && name == ".git" {
            continue;
        }
        let path = entry.path();
        let rel = rel.join(&name);
        let meta = std::fs::symlink_metadata(&path)?;
        let mode = meta.permissions().mode() & 0o7777;
        let file_type = meta.file_type();
        if file_type.is_dir() {
            let mut header = Header::new_gnu(EntryType::Directory);
            header.set_mode(mode);
            let mut name = rel.as_os_str().to_os_string();
            name.push("/");
            builder.append_data(&mut header, name, std::io::empty())?;
            append_dir(builder, root, &rel)?;
        } else if file_type.is_symlink() {
            let mut header = Header::new_gnu(EntryType::Symlink);
            header.set_mode(0o777);
            builder.append_link(&mut header, &rel, std::fs::read_link(&path)?)?;
        } else if file_type.is_file() {
            let mut header = Header::new_gnu(EntryType::File);
            header.set_mode(mode);
            header.set_size(meta.len());
            let file = std::fs::File::open(&path)
                .wrap_err_with(|| format!("copying {}", path.display()))?;
            builder.append_data(&mut header, &rel, file)?;
        }
    }
    Ok(())
}

/// Unpacks a stream [`write_tree`] wrote into `dest`, keeping modes.
#[cfg(unix)]
pub fn unpack_tree(input: impl std::io::Read, dest: &Path) -> Result<()> {
    let mut options = jdx_tar::UnpackOptions::default();
    options.overwrite = false;
    jdx_tar::Archive::new(input)
        .unpack(dest, &mut options)
        .wrap_err_with(|| format!("unpacking the configuration into {}", dest.display()))?;
    Ok(())
}

/// The `sudo` pull mode puts first on the bootstrap's `PATH` when it acts
/// for an account. The bootstrap already runs as root, so `sudo command`
/// runs the command directly: it keeps `SUDO_USER` and the rest of the
/// environment, as `sudo` run by the account would have. A real sudo, run by
/// root, would set `SUDO_USER` to root. Any option other than `-E`, `-H`,
/// `-n` and their long forms, or a caller that is not root, goes to `real`.
pub fn sudo_shim(real: Option<&Path>) -> String {
    let real = match real {
        Some(real) => format!(
            "exec {} \"$@\"",
            shell_escape::unix::escape(real.to_string_lossy())
        ),
        None => "echo 'sudo: no sudo found on a root-owned PATH' >&2\nexit 1".to_string(),
    };
    format!(
        r#"#!/bin/sh
# Written by `mise bootstrap pull run`, which runs the bootstrap as root on
# behalf of its bootstrap user. `sudo command` runs the command directly and
# keeps SUDO_USER; anything else goes to the real sudo.
plain=1
count=0
for arg in "$@"; do
  case "$arg" in
    --) count=$((count + 1)); break ;;
    --preserve-env | --preserve-env=* | --set-home | --non-interactive) count=$((count + 1)) ;;
    --*) plain=0; break ;;
    -?*)
      case "${{arg#-}}" in
        *[!EHn]*) plain=0; break ;;
      esac
      count=$((count + 1))
      ;;
    *) break ;;
  esac
done
if [ "$plain" = 1 ] && [ "$#" -gt "$count" ] && [ "$(/usr/bin/id -u)" = 0 ]; then
  shift "$count"
  exec /usr/bin/env -- "$@"
fi
{real}
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_login_names_and_never_root() {
        for name in ["admin", "jdx", "mise-ci", "a.b_c"] {
            validate_name(name).unwrap();
        }
        for name in ["", "root", "-u", ".x", "a b", "a/b", "a:b", &"x".repeat(65)] {
            assert!(validate_name(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn homebrew_belongs_to_the_account() {
        assert!(is_user_manager("brew"));
        assert!(is_user_manager("brew-cask"));
        assert!(!is_user_manager("apt"));
        assert!(!is_user_manager("macos-app"));
    }

    #[test]
    fn sudo_env_names_the_account_as_sudo_would() {
        let user = BootstrapUser {
            name: "admin".into(),
            uid: 501,
            gid: 20,
            home: "/Users/admin".into(),
            shell: "/bin/zsh".into(),
            #[cfg(unix)]
            groups: vec![],
        };
        assert_eq!(
            user.sudo_env(),
            [
                (USER_ENV, "admin".to_string()),
                ("SUDO_USER", "admin".to_string()),
                ("SUDO_UID", "501".to_string()),
                ("SUDO_GID", "20".to_string()),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_runtime_dir_is_a_directory_of_the_account() {
        let base = tempfile::tempdir().unwrap();
        let uid = nix::unistd::geteuid().as_raw();
        let dir = base.path().join(uid.to_string());
        assert_eq!(runtime_dir_in(base.path(), uid), None);
        std::os::unix::fs::symlink(base.path(), &dir).unwrap();
        assert_eq!(runtime_dir_in(base.path(), uid), None);
        std::fs::remove_file(&dir).unwrap();
        std::fs::create_dir(&dir).unwrap();
        assert_eq!(runtime_dir_in(base.path(), uid), Some(dir));
        // one that another account owns
        std::fs::create_dir(base.path().join((uid + 1).to_string())).unwrap();
        assert_eq!(runtime_dir_in(base.path(), uid + 1), None);
    }

    #[cfg(unix)]
    #[test]
    fn trees_round_trip_without_git() {
        use std::os::unix::fs::PermissionsExt;
        let src = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("mise.toml"), "[tools]\n").unwrap();
        std::fs::create_dir_all(src.path().join("macos/scripts")).unwrap();
        let script = src.path().join("macos/scripts/run.sh");
        std::fs::write(&script, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("run.sh", src.path().join("macos/scripts/link")).unwrap();
        std::fs::create_dir_all(src.path().join(".git/objects")).unwrap();
        std::fs::write(src.path().join(".git/config"), "secret").unwrap();

        let mut stream = vec![];
        write_tree(src.path(), &mut stream).unwrap();
        let dest = tempfile::tempdir().unwrap();
        unpack_tree(stream.as_slice(), dest.path()).unwrap();

        assert_eq!(
            std::fs::read_to_string(dest.path().join("mise.toml")).unwrap(),
            "[tools]\n"
        );
        let copied = dest.path().join("macos/scripts/run.sh");
        assert_eq!(
            std::fs::metadata(&copied).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            std::fs::read_link(dest.path().join("macos/scripts/link")).unwrap(),
            Path::new("run.sh")
        );
        assert!(!dest.path().join(".git").exists());
    }

    #[cfg(unix)]
    #[test]
    fn the_sudo_shim_runs_plain_commands_directly() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real-sudo");
        std::fs::write(&real, "#!/bin/sh\necho \"real $*\"\n").unwrap();
        let shim = dir.path().join("sudo");
        std::fs::write(&shim, sudo_shim(Some(&real))).unwrap();
        use std::os::unix::fs::PermissionsExt;
        for path in [&real, &shim] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let run = |args: &[&str]| {
            let output = std::process::Command::new(&shim)
                .args(args)
                .env("SUDO_USER", "admin")
                .output()
                .unwrap();
            String::from_utf8(output.stdout).unwrap()
        };
        if nix::unistd::geteuid().is_root() {
            assert_eq!(run(&["sh", "-c", "echo $SUDO_USER"]), "admin\n");
            assert_eq!(run(&["-E", "-n", "--", "echo", "hi"]), "hi\n");
            assert_eq!(run(&["FOO=bar", "sh", "-c", "echo $FOO"]), "bar\n");
        } else {
            // not root: everything goes to the real sudo
            assert_eq!(run(&["echo", "hi"]), "real echo hi\n");
        }
        // options it does not know always go to the real sudo
        assert_eq!(run(&["-u", "nobody", "id"]), "real -u nobody id\n");
        assert_eq!(run(&["-v"]), "real -v\n");
        assert_eq!(run(&["--login"]), "real --login\n");
        // only options, no command
        assert_eq!(run(&["-n"]), "real -n\n");
    }
}
