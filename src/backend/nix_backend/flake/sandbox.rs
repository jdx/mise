//! Whether this system can run the sandbox of flake shells and local builds, and what to do if it
//! can't.
use jdix_core::host_program;
use jdix_nix_build::{SandboxCheck, SandboxError, SandboxHint, check_sandbox};
use jdx_err::{Result, err};
use std::io::ErrorKind;

const APPARMOR_PROFILE: &str =
    "https://github.com/jdx/jdix/tree/main/crates/jdix-nix-build/apparmor#readme";

/// [check_sandbox], with an error that says what the user can do.
pub(super) fn check() -> Result<SandboxCheck> {
    check_sandbox().map_err(|error| {
        debug!("{error}");
        err!("{}", explain(&error, &Host::current()))
    })
}

/// What is wrong with the sandbox that flake shells need, for `mise doctor`.
pub fn problem() -> Option<String> {
    check().err().map(|error| error.to_string())
}

/// What the advice depends on.
struct Host {
    linux: bool,
    nixos: bool,
    root: bool,
    /// The ID of the distribution, then those of the ones that it is like.
    distros: Vec<String>,
}

impl Host {
    fn current() -> Self {
        Self {
            linux: cfg!(target_os = "linux"),
            nixos: host_program::is_nixos(),
            root: rustix::process::geteuid().is_root(),
            distros: crate::platform::linux_os_release()
                .map(|release| release.ids().map(str::to_owned).collect())
                .unwrap_or_default(),
        }
    }

    /// The command that installs Bubblewrap, which every distribution calls `bubblewrap`.
    fn install(&self) -> Option<String> {
        let command = self.distros.iter().find_map(|id| {
            Some(match id.as_str() {
                "debian" | "ubuntu" => "apt install",
                "fedora" | "rhel" | "centos" => "dnf install",
                "arch" => "pacman -S",
                "suse" | "opensuse" => "zypper install",
                "alpine" => "apk add",
                _ => return None,
            })
        })?;
        let sudo = if self.root { "" } else { "sudo " };
        Some(format!("{sudo}{command} bubblewrap"))
    }
}

fn explain(error: &SandboxError, host: &Host) -> String {
    if !host.linux {
        return format!("mise can't run flake shells or build packages here: {error}");
    }
    const NEED: &str = "flake shells and local builds on Linux need Bubblewrap";
    match error {
        SandboxError::Launch(cause) if cause.kind() == ErrorKind::NotFound && !host.nixos => {
            let install = match host.install() {
                Some(command) => format!("Install it with `{command}`"),
                None => "Install the package `bubblewrap` of your distribution".to_owned(),
            };
            format!(
                "{NEED}, which runs their code without access to your files. {} is missing. \
                 {install}",
                host_program::BUBBLEWRAP.path()
            )
        }
        SandboxError::Setup { message, hint } => {
            let Some(advice) = advice(*hint) else {
                return format!("{NEED}, and it doesn't work here: {error}");
            };
            let message = super::lock::shown(message);
            format!("{NEED}, which is installed but can't start here ({message}). {advice}")
        }
        // jdix names what NixOS needs, or which version is too old.
        _ => format!("{NEED}: {error}"),
    }
}

/// What to change for a common `hint`. Those of jdix for the others are kept.
fn advice(hint: SandboxHint) -> Option<String> {
    Some(match hint {
        SandboxHint::AppArmor => format!(
            "AppArmor only lets programs with a profile for it start a sandbox. Ubuntu 25.04 and \
             later have such a profile for Bubblewrap in the package `apparmor`. For Ubuntu \
             24.04, an administrator can add the one from {APPARMOR_PROFILE}"
        ),
        SandboxHint::UserNamespacesDisabled => {
            "It needs user namespaces, and this system allows no more of them. An administrator \
             can look at `sysctl user.max_user_namespaces kernel.unprivileged_userns_clone`: \
             neither may be 0. In another sandbox, run mise outside it"
                .to_owned()
        }
        SandboxHint::Docker => {
            "Docker blocks it. The options `--security-opt seccomp=unconfined --security-opt \
             apparmor=unconfined --security-opt systempaths=unconfined` of `docker run` allow \
             it, but they separate the container less from its host"
                .to_owned()
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(distros: &[&str]) -> Host {
        Host {
            linux: true,
            nixos: false,
            root: false,
            distros: distros.iter().map(|id| (*id).to_owned()).collect(),
        }
    }

    fn missing(host: &Host) -> String {
        explain(&SandboxError::Launch(ErrorKind::NotFound.into()), host)
    }

    #[test]
    fn names_the_command_that_installs_bubblewrap() {
        for (distros, command) in [
            (&["ubuntu", "debian"][..], "sudo apt install"),
            (&["linuxmint", "ubuntu", "debian"], "sudo apt install"),
            (&["rocky", "rhel", "centos", "fedora"], "sudo dnf install"),
            (&["manjaro", "arch"], "sudo pacman -S"),
            (
                &["opensuse-tumbleweed", "opensuse", "suse"],
                "sudo zypper install",
            ),
            (&["alpine"], "sudo apk add"),
        ] {
            let text = missing(&host(distros));
            assert!(
                text.contains(&format!("Install it with `{command} bubblewrap`")),
                "{text}"
            );
        }
        let root = Host {
            root: true,
            ..host(&["debian"])
        };
        assert!(missing(&root).contains("with `apt install bubblewrap`"));
        assert!(missing(&host(&["void"])).contains("Install the package `bubblewrap` of"));
        let nixos = Host {
            nixos: true,
            ..host(&["nixos"])
        };
        assert!(!missing(&nixos).contains("your distribution"));
    }

    #[test]
    fn says_why_an_installed_bubblewrap_cannot_start() {
        let setup = |hint| {
            let message = "bwrap: no\u{1b}[31m".to_owned();
            explain(&SandboxError::Setup { message, hint }, &host(&["ubuntu"]))
        };
        for (hint, advice) in [
            (SandboxHint::AppArmor, "Ubuntu 24.04"),
            (
                SandboxHint::UserNamespacesDisabled,
                "user.max_user_namespaces",
            ),
            (SandboxHint::Docker, "--security-opt seccomp=unconfined"),
            // The text of jdix.
            (SandboxHint::Nested, "outside that sandbox"),
            (SandboxHint::Unknown, "bwrap: no"),
        ] {
            let text = setup(hint);
            assert!(text.contains(advice), "{text}");
            assert!(!text.contains("Install it"), "{text}");
            assert!(!text.contains('\u{1b}'), "{text}");
        }
    }
}
