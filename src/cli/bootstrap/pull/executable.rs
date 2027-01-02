//! The executable the pull service runs as root, and what to do when someone
//! other than root could replace it. mise prints the commands that install a
//! copy only root can change. It never runs them: they come from the official
//! installer, not from the executable that was refused, since whoever can
//! write that file chooses what a copy of it contains.

use std::path::{Path, PathBuf};

use jdx_err::{Result, WrapErr, bail, err};

use crate::system::pull::{self, Paths};

const GUIDE: &str = "https://mise.jdx.dev/bootstrap/pull.html#root-owned-mise";

/// Where a copy for the service can go, best first. Another is tried when
/// one is taken by something else or is in a directory that does not qualify.
const DESTINATIONS: [&str; 2] = ["/usr/local/libexec/mise", "/opt/mise/bin/mise"];

/// The executable, and every directory above it, must be root's alone.
/// `dir` is the pull directory, unless it is the default one, and `next` is
/// the command that continues with another executable.
pub(in crate::cli::bootstrap) fn check(
    bin: &Path,
    dir: Option<&Path>,
    next: impl FnOnce(&Path) -> String,
) -> Result<()> {
    pull::check_root_only_path(bin).wrap_err_with(|| {
        let host = Host {
            check: &pull::check_root_only_path,
            identify: &identify,
            // `sudo mise` runs as root from the shell of someone who is not
            sudo: !crate::system::sudo::is_root() || std::env::var_os("SUDO_USER").is_some(),
            macos: cfg!(target_os = "macos"),
        };
        let refused = pull::first_not_root_only(bin);
        let candidates = DESTINATIONS.map(PathBuf::from);
        explain(bin, refused.as_deref(), &candidates, &host, dir, next)
    })
}

/// The version of the mise at `bin`, which only root can change. An error
/// says why the service cannot use it.
fn identify(bin: &Path) -> Result<String> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(bin)?.permissions().mode();
    if mode & 0o001 == 0 && !crate::system::sudo::is_root() {
        bail!("you cannot run it (mode {:o})", mode & 0o7777);
    }
    // any program can print a number for --version
    super::check_install_flag(bin, "--mise-bin", "pull mode options")
        .map_err(|_| err!("it is not a mise with pull mode"))?;
    super::version_of(bin)
}

/// The directory `--cd` or `MISE_CD` moved mise to. sudo does not pass
/// `MISE_CD` on.
pub(in crate::cli::bootstrap) fn moved_to() -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    (crate::env::original_cwd()? != cwd).then_some(cwd)
}

/// The command that repeats this `install` with `bin` as the executable.
pub(super) fn install_command(args: &[String], bin: &Path, paths: &Paths) -> String {
    let dir = std::env::var_os(pull::DIR_ENV).map(|_| paths.dir.as_path());
    repeat_install(args, bin, dir, moved_to().as_deref())
}

/// `dir` is a pull directory that came from the environment, which sudo does
/// not pass on. `cwd` is the directory mise moved to, which the arguments may
/// already name.
fn repeat_install(args: &[String], bin: &Path, dir: Option<&Path>, cwd: Option<&Path>) -> String {
    let mut words = vec![bin.to_string_lossy().into_owned()];
    let has_cd = args
        .iter()
        .any(|arg| arg == "--cd" || arg.starts_with("--cd=") || arg.starts_with("-C"));
    if let Some(cwd) = cwd.filter(|_| !has_cd) {
        words.extend(["--cd".into(), cwd.to_string_lossy().into_owned()]);
    }
    let mut args = args.iter().skip(1);
    let mut has_dir = false;
    while let Some(arg) = args.next() {
        if arg == "--mise-bin" {
            args.next();
            continue;
        }
        if arg.starts_with("--mise-bin=") {
            continue;
        }
        has_dir |= arg == "--dir" || arg.starts_with("--dir=");
        words.push(arg.clone());
    }
    // needed when a pin already names another executable
    words.extend(["--mise-bin".into(), bin.to_string_lossy().into_owned()]);
    if let Some(dir) = dir.filter(|_| !has_dir) {
        words.extend(["--dir".into(), dir.to_string_lossy().into_owned()]);
    }
    format!("sudo {}", shell_words::join(words))
}

/// What the choice of a destination asks of this machine.
struct Host<'a> {
    check: &'a dyn Fn(&Path) -> Result<()>,
    /// The version of a mise the service can use, or why it cannot.
    identify: &'a dyn Fn(&Path) -> Result<String>,
    sudo: bool,
    macos: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Destination {
    /// A mise that only root can change is already there.
    Ready { bin: PathBuf, version: String },
    /// Nothing is there; these directories have to be created first.
    Install { bin: PathBuf, missing: Vec<PathBuf> },
}

/// The first candidate that is free or already holds a mise the service can
/// run, and why each one before it was passed over.
fn choose(candidates: &[PathBuf], host: &Host) -> (Option<Destination>, Vec<String>) {
    let mut skipped = vec![];
    for bin in candidates {
        match std::fs::symlink_metadata(bin) {
            Ok(_) => {
                // run it only after the check
                match (host.check)(bin).and_then(|()| (host.identify)(bin)) {
                    Ok(version) => {
                        let bin = bin.clone();
                        return (Some(Destination::Ready { bin, version }), skipped);
                    }
                    Err(err) => skipped.push(format!(
                        "{} already exists, so leave it alone: {err:#}",
                        bin.display()
                    )),
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                match missing_directories(bin, host) {
                    Ok(missing) => {
                        let bin = bin.clone();
                        return (Some(Destination::Install { bin, missing }), skipped);
                    }
                    Err(err) => skipped.push(format!("{} is not safe: {err:#}", bin.display())),
                }
            }
            Err(err) => skipped.push(format!("cannot check {}: {err}", bin.display())),
        }
    }
    (None, skipped)
}

/// The directories above `bin` that do not exist, outermost first. The ones
/// that do must be root's alone.
fn missing_directories(bin: &Path, host: &Host) -> Result<Vec<PathBuf>> {
    let mut missing = vec![];
    for dir in bin.ancestors().skip(1) {
        match std::fs::symlink_metadata(dir) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => missing.push(dir.into()),
            Err(err) => return Err(err).wrap_err_with(|| format!("checking {}", dir.display())),
            Ok(_) => {
                (host.check)(dir)?;
                if !dir.is_dir() {
                    bail!("{} is not a directory", dir.display());
                }
                break;
            }
        }
    }
    missing.reverse();
    Ok(missing)
}

fn quote(path: &Path) -> String {
    shell_words::quote(&path.to_string_lossy()).into_owned()
}

fn explain(
    bin: &Path,
    refused: Option<&Path>,
    candidates: &[PathBuf],
    host: &Host,
    dir: Option<&Path>,
    next: impl FnOnce(&Path) -> String,
) -> String {
    let problem = match refused {
        Some(path) if path == bin => "the file itself does not qualify".to_string(),
        Some(path) => format!(
            "the problem is {}, which is on the way to it",
            path.display()
        ),
        None => "it could not be checked".to_string(),
    };
    let mut lines = vec![format!(
        "the pull service runs mise as root, so only root may be able to change {}: {problem}",
        bin.display()
    )];
    let (destination, skipped) = choose(candidates, host);
    lines.extend(skipped);

    let this = env!("CARGO_PKG_VERSION");
    let sudo = if host.sudo { "sudo " } else { "" };
    let dest = match destination {
        None => {
            lines.push(format!(
                "Install mise where only root can change it, and pass it with --mise-bin. See {GUIDE}"
            ));
            return lines.join("\n");
        }
        Some(Destination::Ready { bin: dest, version }) => {
            lines.push(format!(
                "\nmise {version} is already installed at {}, where only root can change it.",
                dest.display()
            ));
            if version.trim_end_matches("-DEBUG") != this {
                lines.push(format!(
                    "This is mise {this}. To bring that copy to the same version:\n\n  {sudo}{} self-update {this}",
                    quote(&dest)
                ));
            }
            dest
        }
        Some(Destination::Install { bin: dest, missing }) => {
            lines.push(format!(
                "\nInstall a separate copy for the service. The official installer downloads mise {this} and checks its SHA-256, so nothing is copied from the file above:\n"
            ));
            // macOS keeps the user's PATH under sudo, and Homebrew's
            // directories belong to a user. sudo finds its command there
            // too, so the commands have full paths. NixOS has only env there
            let (install, path) = if host.macos {
                ("/usr/bin/install", "PATH=/usr/bin:/bin:/usr/sbin:/sbin ")
            } else {
                ("install", "")
            };
            if !missing.is_empty() {
                let dirs: Vec<_> = missing.iter().map(|dir| quote(dir)).collect();
                lines.push(format!(
                    "  {sudo}{install} -d -o root -g 0 -m 755 {}",
                    dirs.join(" ")
                ));
            }
            let quoted = quote(&dest);
            lines.push(format!(
                "  curl -fsSL https://mise.run | {sudo}/usr/bin/env {path}MISE_VERSION=v{this} MISE_INSTALL_PATH={quoted} MISE_INSTALL_HELP=0 sh"
            ));
            lines.push(format!(
                "\nCheck that root owns it with mode -rwxr-xr-x, and that it is {this}:\n\n  ls -l {quoted}\n  {quoted} --version"
            ));
            dest
        }
    };
    let next = next(&dest);
    let next = if host.sudo {
        next.as_str()
    } else {
        next.strip_prefix("sudo ").unwrap_or(&next)
    };
    lines.push(format!("\nThen continue with it:\n\n  {next}"));
    let dest = quote(&dest);
    let dir = dir.map_or_else(String::new, |dir| format!(" --dir {}", quote(dir)));
    lines.push(format!(
        "\nYour own mise stays as it is, and updating it does not update the service's copy. Update that with `{sudo}{dest} self-update`, or let the service do it with `{sudo}{dest} bootstrap pull install --self-update{dir}`.\nTo install and update the copy from a bootstrap config, see {GUIDE}"
    ));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    /// A directory with a space in its name, and a check that refuses what
    /// is group- or world-writable in it. The real one needs root.
    fn sandbox() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        // a umask of 002 makes the temporary directory group-writable
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let base = tmp.path().canonicalize().unwrap().join("with space");
        directory(&base, 0o755);
        (tmp, base)
    }

    fn directory(path: &Path, mode: u32) {
        std::fs::create_dir(path).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn file(path: &Path, mode: u32) {
        std::fs::write(path, "").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn check_mode(path: &Path) -> Result<()> {
        for path in [path, path.parent().unwrap()] {
            if std::fs::metadata(path)?.permissions().mode() & 0o022 != 0 {
                bail!("refusing {}", path.display());
            }
        }
        Ok(())
    }

    fn no_mise(_: &Path) -> Result<String> {
        bail!("it is not a mise with pull mode")
    }

    fn host<'a>(identify: &'a dyn Fn(&Path) -> Result<String>) -> Host<'a> {
        Host {
            check: &check_mode,
            identify,
            sudo: true,
            macos: false,
        }
    }

    fn message(candidates: &[PathBuf], host: &Host) -> String {
        let bin = Path::new("/home/a b/bin/mise");
        explain(
            bin,
            Some(Path::new("/home/a b")),
            candidates,
            host,
            Some(Path::new("/srv/pull dir")),
            |dest| format!("sudo {} continue", quote(dest)),
        )
    }

    #[test]
    fn prints_commands_with_quoted_paths() {
        let (_tmp, base) = sandbox();
        let dest = base.join("opt/libexec/mise");
        let message = message(std::slice::from_ref(&dest), &host(&no_mise));
        let q = |path: &str| quote(&base.join(path));
        let version = env!("CARGO_PKG_VERSION");
        assert!(
            message.contains("the problem is /home/a b, which"),
            "{message}"
        );
        for line in [
            format!(
                "  sudo install -d -o root -g 0 -m 755 {} {}",
                q("opt"),
                q("opt/libexec")
            ),
            format!(
                "  curl -fsSL https://mise.run | sudo /usr/bin/env MISE_VERSION=v{version} MISE_INSTALL_PATH={} MISE_INSTALL_HELP=0 sh",
                quote(&dest)
            ),
            format!("  {} --version", quote(&dest)),
            format!("  sudo {} continue", quote(&dest)),
        ] {
            assert!(message.lines().any(|l| l == line), "{line}\n---\n{message}");
        }
        // turning on self-update must not change another pin
        let update = format!(
            "`sudo {} bootstrap pull install --self-update --dir '/srv/pull dir'`",
            quote(&dest)
        );
        assert!(message.contains(&update), "{message}");
        // nothing copies the executable that was refused
        assert!(!message.contains("'/home/a b/bin/mise'"), "{message}");
    }

    #[test]
    fn root_needs_no_sudo_and_macos_gets_the_system_path() {
        let (_tmp, base) = sandbox();
        let mut host = host(&no_mise);
        host.sudo = false;
        host.macos = true;
        let message = message(&[base.join("mise")], &host);
        assert!(!message.contains("sudo"), "{message}");
        assert!(
            message.contains("| /usr/bin/env PATH=/usr/bin:/bin:"),
            "{message}"
        );
        // and not its PATH to find the commands that run as root
        let message_for_new = self::message(&[base.join("new/mise")], &host);
        assert!(
            message_for_new.contains("\n  /usr/bin/install -d"),
            "{message_for_new}"
        );
        // the directory is there already, so its mode is left alone
        assert!(!message.contains("install -d"), "{message}");
    }

    #[test]
    fn leaves_what_already_exists_alone() {
        let (_tmp, base) = sandbox();
        let unrelated = base.join("unrelated");
        file(&unrelated, 0o755);
        let writable = base.join("writable");
        file(&writable, 0o777);
        let dangling = base.join("dangling");
        symlink(base.join("nowhere"), &dangling).unwrap();
        directory(&base.join("open"), 0o777);
        let parent = base.join("open/bin/mise");
        let not_a_directory = unrelated.join("mise");
        let free = base.join("free");
        let taken = [unrelated, writable, dangling, parent, not_a_directory];

        let candidates: Vec<_> = taken.iter().cloned().chain([free.clone()]).collect();
        let (destination, skipped) = choose(&candidates, &host(&no_mise));
        assert_eq!(
            destination,
            Some(Destination::Install {
                bin: free,
                missing: vec![]
            })
        );
        assert_eq!(skipped.len(), taken.len(), "{skipped:#?}");
        for (path, reason) in taken.iter().zip(&skipped) {
            assert!(reason.contains(&path.display().to_string()), "{reason}");
        }
        assert!(skipped[0].contains("leave it alone: it is not a mise with pull mode"));

        let message = message(&taken, &host(&no_mise));
        assert!(!message.contains("curl"), "{message}");
        assert!(message.contains("pass it with --mise-bin"), "{message}");
    }

    #[test]
    fn uses_a_mise_that_is_already_there() {
        let (_tmp, base) = sandbox();
        let target = base.join("mise-1");
        file(&target, 0o755);
        let dest = base.join("mise");
        symlink(&target, &dest).unwrap();
        let candidates = [dest.clone()];

        let same = |_: &Path| Ok(format!("{}-DEBUG", env!("CARGO_PKG_VERSION")));
        let text = message(&candidates, &host(&same));
        assert!(!text.contains("curl"), "{text}");
        assert!(!text.contains("to the same version"), "{text}");
        assert!(text.contains(&format!("sudo {} continue", quote(&dest))));

        let old = |_: &Path| Ok("2020.1.1".to_string());
        let text = message(&candidates, &host(&old));
        let update = format!(
            "  sudo {} self-update {}",
            quote(&dest),
            env!("CARGO_PKG_VERSION")
        );
        assert!(text.lines().any(|l| l == update), "{text}");
    }

    #[test]
    fn repeats_install_with_the_new_executable() {
        let args = [
            "/home/a b/mise",
            "-C",
            "x",
            "bootstrap",
            "pull",
            "install",
            "--mise-bin",
            "/old",
            "--repo",
            "/srv/a b",
            "--mise-bin=/older",
            "--env",
            "$x",
        ]
        .map(String::from);
        let bin = Path::new("/opt/mise/bin/mise");
        let repeated = "sudo /opt/mise/bin/mise -C x bootstrap pull install --repo '/srv/a b' --env '$x' --mise-bin /opt/mise/bin/mise";
        assert_eq!(repeat_install(&args, bin, None, None), repeated);
        let cwd = Some(Path::new("/srv/c d"));
        assert_eq!(repeat_install(&args, bin, None, cwd), repeated);
        let dir = Some(Path::new("/srv/p q"));
        assert_eq!(
            repeat_install(&args, bin, dir, None),
            format!("{repeated} --dir '/srv/p q'")
        );
        let args = ["mise", "--dir=/given"].map(String::from);
        assert_eq!(
            repeat_install(&args, bin, dir, cwd),
            "sudo /opt/mise/bin/mise --cd '/srv/c d' '--dir=/given' --mise-bin /opt/mise/bin/mise"
        );
    }

    #[test]
    fn a_number_for_a_version_does_not_make_it_mise() {
        let (_tmp, base) = sandbox();
        let bin = base.join("mise");
        std::fs::write(&bin, "#!/bin/sh\necho 1.2.3\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = identify(&bin).unwrap_err().to_string();
        assert!(err.contains("not a mise with pull mode"), "{err}");
        if !crate::system::sudo::is_root() {
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o750)).unwrap();
            let err = identify(&bin).unwrap_err().to_string();
            assert!(err.contains("you cannot run it"), "{err}");
        }
    }
}
