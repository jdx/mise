//! `[bootstrap.settings.macos.expect]`: macOS host state that bootstrap checks
//! but cannot set, because changing it needs the user's password or a person
//! at the screen. Status reports drift, and apply fails with how to fix it by
//! hand.

use std::fmt;

use jdx_err::{Result, bail};
use serde::Serialize;

pub use mise_config::bootstrap::{MacosAutoLogin, MacosExpectTomlConfig};

use crate::host::Config;
use crate::resources::{ResourceAction, ResourceId, ResourcePlan};

/// The result of one check.
#[derive(Clone, Debug, Serialize)]
pub struct ExpectStatus {
    /// The check's key, such as `filevault`.
    pub name: &'static str,
    pub expected: String,
    pub current: String,
    pub ok: bool,
    /// What to do by hand when the check fails.
    pub fix: String,
}

impl ExpectStatus {
    pub fn state_str(&self) -> &'static str {
        if self.ok { "ok" } else { "differs" }
    }

    /// The check as a plan resource: nothing to do, or an unknown state that
    /// bootstrap cannot converge.
    pub fn plan(&self) -> ResourcePlan {
        ResourcePlan::new(
            ResourceId::new("expect", self.name),
            self.current.clone(),
            self.expected.clone(),
            if self.ok {
                ResourceAction::Noop
            } else {
                ResourceAction::Unknown
            },
        )
    }
}

pub fn is_available() -> bool {
    cfg!(target_os = "macos")
}

pub fn unavailable_reason() -> String {
    "only available on macos".to_string()
}

/// The merged `[bootstrap.settings.macos.expect]`: a more local config sets
/// each check it declares.
pub fn from_config(config: &Config) -> Result<MacosExpectTomlConfig> {
    let mut merged = MacosExpectTomlConfig::default();
    for config_files in config.bootstrap_config_maps() {
        let mut root = MacosExpectTomlConfig::default();
        // config_files is ordered local -> global; take the most local value
        for cf in config_files.values() {
            if let Some(sys) = cf.bootstrap_config() {
                root.fill(sys.macos.expect);
            }
        }
        let strict = is_available();
        if strict {
            // `true` means the user running bootstrap, so a root that names
            // that user expects the same thing
            root.auto_login = resolve_auto_login(root.auto_login, current_user().ok().as_deref());
        }
        merge_root(&mut merged, root, strict)?;
    }
    Ok(merged)
}

/// `auto_login = true` as the name of `user`, the user running bootstrap,
/// when it is known.
fn resolve_auto_login(
    auto_login: Option<MacosAutoLogin>,
    user: Option<&str>,
) -> Option<MacosAutoLogin> {
    match (auto_login, user) {
        (Some(MacosAutoLogin::Enabled(true)), Some(user)) => {
            Some(MacosAutoLogin::User(user.to_string()))
        }
        (auto_login, _) => auto_login,
    }
}

/// Adds one independent bootstrap root's checks. Roots that expect different
/// states of one check cannot both pass, so that is an error on macOS.
/// Elsewhere the checks are skipped, so the first root's value is kept.
fn merge_root(
    merged: &mut MacosExpectTomlConfig,
    root: MacosExpectTomlConfig,
    strict: bool,
) -> Result<()> {
    fn one<T: PartialEq + fmt::Debug>(
        name: &str,
        merged: &mut Option<T>,
        root: Option<T>,
        strict: bool,
    ) -> Result<()> {
        match (merged.as_ref(), root) {
            (Some(existing), Some(value)) if strict && *existing != value => bail!(
                "[bootstrap.settings.macos.expect]: bootstrap config roots expect different values for {name}: {existing:?} and {value:?}"
            ),
            (None, Some(value)) => *merged = Some(value),
            _ => {}
        }
        Ok(())
    }
    one("filevault", &mut merged.filevault, root.filevault, strict)?;
    one(
        "auto_login",
        &mut merged.auto_login,
        root.auto_login,
        strict,
    )?;
    one(
        "screen_lock",
        &mut merged.screen_lock,
        root.screen_lock,
        strict,
    )?;
    Ok(())
}

/// The checks `expect` declares, in a fixed order, without their results.
pub fn names(expect: &MacosExpectTomlConfig) -> Vec<&'static str> {
    let mut names = vec![];
    if expect.filevault.is_some() {
        names.push("filevault");
    }
    if expect.auto_login.is_some() {
        names.push("auto_login");
    }
    if expect.screen_lock.is_some() {
        names.push("screen_lock");
    }
    names
}

/// Each declared check and the state it expects, without probing the host.
pub fn expected(expect: &MacosExpectTomlConfig) -> Vec<(&'static str, String)> {
    let mut out = vec![];
    if let Some(expected) = expect.filevault {
        out.push(("filevault", on_off(expected).to_string()));
    }
    if let Some(auto_login) = &expect.auto_login {
        let expected = match auto_login {
            MacosAutoLogin::Enabled(true) => {
                current_user().unwrap_or_else(|_| "the user running bootstrap".to_string())
            }
            MacosAutoLogin::Enabled(false) => "off".to_string(),
            MacosAutoLogin::User(user) => user.clone(),
        };
        out.push(("auto_login", expected));
    }
    if let Some(expected) = expect.screen_lock {
        out.push(("screen_lock", on_off(expected).to_string()));
    }
    out
}

/// Run every declared check. Side-effect free.
pub fn status(expect: &MacosExpectTomlConfig) -> Result<Vec<ExpectStatus>> {
    let probe = SystemProbe;
    status_with(expect, &probe)
}

/// The checks that failed, as one error that says how to fix each, or Ok.
pub fn ensure(statuses: &[ExpectStatus]) -> Result<()> {
    let failed = statuses
        .iter()
        .filter(|status| !status.ok)
        .collect::<Vec<_>>();
    if failed.is_empty() {
        return Ok(());
    }
    let lines = failed
        .iter()
        .map(|status| {
            format!(
                "  {}: expected {}, found {}; fix by hand: {}",
                status.name, status.expected, status.current, status.fix
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    bail!(
        "{} macOS host check(s) in [bootstrap.settings.macos.expect] failed; mise cannot change these:\n{lines}",
        failed.len()
    )
}

/// What the checks read from the host, so tests can supply it.
trait Probe {
    /// `fdesetup status`, its lines joined with spaces.
    fn filevault(&self) -> Result<String>;
    /// `autoLoginUser` in /Library/Preferences/com.apple.loginwindow.
    fn auto_login_user(&self) -> Result<Option<String>>;
    /// Whether /etc/kcpassword exists.
    fn kcpassword(&self) -> bool;
    /// The user running bootstrap.
    fn user(&self) -> Result<String>;
    /// `sysadminctl -screenLock status`, without its log prefix.
    fn screen_lock(&self) -> Result<String>;
}

/// Runs every declared check. A probe that fails gives that check an unknown,
/// failed status, so the other checks still report.
fn status_with(expect: &MacosExpectTomlConfig, probe: &impl Probe) -> Result<Vec<ExpectStatus>> {
    let mut out = vec![];
    let expected = expected(expect);
    let mut push = |name: &'static str, result: Result<ExpectStatus>| {
        out.push(result.unwrap_or_else(|err| {
            ExpectStatus {
                name,
                expected: expected
                    .iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, e)| e.clone())
                    .unwrap_or_default(),
                current: format!("unknown ({err})"),
                ok: false,
                fix: "find out why mise cannot read this state, then run bootstrap again".into(),
            }
        }));
    };
    if let Some(expected) = expect.filevault {
        push("filevault", filevault_status(expected, probe));
    }
    if let Some(auto_login) = &expect.auto_login {
        push("auto_login", auto_login_status(auto_login, probe));
    }
    if let Some(expected) = expect.screen_lock {
        push("screen_lock", screen_lock_status(expected, probe));
    }
    Ok(out)
}

fn filevault_status(expected: bool, probe: &impl Probe) -> Result<ExpectStatus> {
    let current = probe.filevault()?;
    let on = filevault_is_on(&current);
    Ok(ExpectStatus {
        name: "filevault",
        expected: on_off(expected).into(),
        current,
        ok: on == expected,
        fix: if expected {
            "turn FileVault on in System Settings > Privacy & Security > FileVault, or run `sudo fdesetup enable`".into()
        } else {
            "turn FileVault off in System Settings > Privacy & Security > FileVault, or run `sudo fdesetup disable`, then wait for decryption to finish".into()
        },
    })
}

/// Automatic login needs `autoLoginUser`, `/etc/kcpassword`, and FileVault
/// off, since FileVault asks for a password before macOS logs anyone in.
fn auto_login_status(auto_login: &MacosAutoLogin, probe: &impl Probe) -> Result<ExpectStatus> {
    let expected_user = match auto_login {
        MacosAutoLogin::Enabled(true) => Some(probe.user()?),
        MacosAutoLogin::Enabled(false) => None,
        MacosAutoLogin::User(user) => Some(user.clone()),
    };
    let current_user = probe.auto_login_user()?;
    let kcpassword = probe.kcpassword();
    let filevault_on = match (&expected_user, &current_user) {
        (Some(_), Some(_)) => filevault_is_on(&probe.filevault()?),
        _ => false,
    };
    let current = match (&current_user, kcpassword) {
        (Some(user), _) if filevault_on => format!("{user} (blocked by FileVault)"),
        (Some(user), true) => user.clone(),
        (Some(user), false) => format!("{user} (no /etc/kcpassword)"),
        (None, _) => "off".to_string(),
    };
    let (expected, ok, fix) = match expected_user {
        Some(user) => (
            user.clone(),
            current_user.as_deref() == Some(user.as_str()) && kcpassword && !filevault_on,
            format!(
                "in System Settings > Users & Groups, set \"Automatically log in as\" to {user} and enter its password (FileVault must be off)"
            ),
        ),
        None => (
            "off".to_string(),
            current_user.is_none(),
            "in System Settings > Users & Groups, set \"Automatically log in as\" to Off"
                .to_string(),
        ),
    };
    Ok(ExpectStatus {
        name: "auto_login",
        expected,
        current,
        ok,
        fix,
    })
}

fn screen_lock_status(expected: bool, probe: &impl Probe) -> Result<ExpectStatus> {
    let reported = probe.screen_lock()?;
    let on = screen_lock_is_on(&reported);
    let current = match on {
        Some(_) => reported,
        None if reported.is_empty() => "unknown (no output from sysadminctl)".to_string(),
        None => format!("unknown ({reported})"),
    };
    Ok(ExpectStatus {
        name: "screen_lock",
        expected: on_off(expected).into(),
        current,
        ok: on == Some(expected),
        fix: if expected {
            "run `sysadminctl -screenLock immediate -password -` as this user, or turn on \"Require password after screen saver begins or display is turned off\" in System Settings > Lock Screen".into()
        } else {
            "run `sysadminctl -screenLock off -password -` as this user, or set \"Require password after screen saver begins or display is turned off\" to Never in System Settings > Lock Screen".into()
        },
    })
}

fn on_off(value: bool) -> &'static str {
    if value { "on" } else { "off" }
}

/// FileVault counts as on unless `fdesetup` says it is off and will stay off.
/// Encryption or decryption in progress, and enablement deferred to the next
/// login or restart, count as on.
fn filevault_is_on(status: &str) -> bool {
    !status.starts_with("FileVault is Off")
        || status.contains("in progress")
        || status.contains("will be enabled")
        || status.contains("Deferred enablement")
}

/// `sysadminctl` says "screenLock is off" when no password is required, and
/// "screenLock delay is ..." when one is. Anything else is unknown, which
/// passes neither expectation.
fn screen_lock_is_on(status: &str) -> Option<bool> {
    if status.contains("screenLock is off") {
        Some(false)
    } else if status.contains("screenLock delay is") {
        Some(true)
    } else {
        None
    }
}

struct SystemProbe;

impl Probe for SystemProbe {
    fn filevault(&self) -> Result<String> {
        // keep every line: a deferred enablement is reported on the line
        // after "FileVault is Off."
        let output = command("/usr/bin/fdesetup", &["status"])?;
        Ok(output
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join(" "))
    }

    fn auto_login_user(&self) -> Result<Option<String>> {
        Ok(
            match crate::defaults::read_system("com.apple.loginwindow", "autoLoginUser")? {
                Some(plist::Value::String(user)) if !user.is_empty() => Some(user),
                _ => None,
            },
        )
    }

    fn kcpassword(&self) -> bool {
        std::path::Path::new("/etc/kcpassword").exists()
    }

    fn user(&self) -> Result<String> {
        current_user()
    }

    fn screen_lock(&self) -> Result<String> {
        // sysadminctl reports the screen lock of the login session it runs
        // in, not of the user it runs as: run as the account from pull mode's
        // LaunchDaemon, outside any login session, it reports the default
        // ("screenLock delay is immediate"). So a root bootstrap acting for an
        // account (pull mode's `--user`) runs it in the account's session
        // with `launchctl asuser`, which needs root. It logs to stderr, with
        // an NSLog prefix ending in "] ".
        let output = match crate::bootstrap_user::BootstrapUser::from_env()? {
            Some(user) => command(
                "/bin/launchctl",
                &[
                    "asuser",
                    &user.uid.to_string(),
                    "/usr/sbin/sysadminctl",
                    "-screenLock",
                    "status",
                ],
            )?,
            None => command("/usr/sbin/sysadminctl", &["-screenLock", "status"])?,
        };
        let line = output
            .lines()
            .find(|line| line.contains("screenLock"))
            .unwrap_or_default();
        Ok(line
            .rsplit_once("] ")
            .map(|(_, status)| status)
            .unwrap_or(line)
            .trim()
            .to_string())
    }
}

/// A command's stdout and stderr together; the tools above report on either.
fn command(program: &str, args: &[&str]) -> Result<String> {
    let mut cmd = std::process::Command::new(program);
    cmd.args(args);
    run(cmd, program, args)
}

fn run(mut cmd: std::process::Command, program: &str, args: &[&str]) -> Result<String> {
    let output = cmd.output()?;
    if !output.status.success() {
        bail!(
            "{program} {} failed with {}: {}",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    Ok(text)
}

/// The user running bootstrap: the account a root bootstrap acts for (pull
/// mode's `--user`), as `bootstrap remote` would run as that account, or else
/// the user mise runs as.
#[cfg(unix)]
fn current_user() -> Result<String> {
    if let Some(user) = crate::bootstrap_user::BootstrapUser::from_env()? {
        return Ok(user.name);
    }
    let uid = nix::unistd::getuid();
    mise_util::unix_accounts::user_by_uid(uid)?
        .map(|user| user.name)
        .ok_or_else(|| jdx_err::err!("no user name for uid {uid}"))
}

#[cfg(not(unix))]
fn current_user() -> Result<String> {
    std::env::var("USERNAME").map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeProbe {
        filevault: &'static str,
        auto_login_user: Option<&'static str>,
        kcpassword: bool,
        screen_lock: &'static str,
    }

    impl Probe for FakeProbe {
        fn filevault(&self) -> Result<String> {
            Ok(self.filevault.into())
        }
        fn auto_login_user(&self) -> Result<Option<String>> {
            Ok(self.auto_login_user.map(Into::into))
        }
        fn kcpassword(&self) -> bool {
            self.kcpassword
        }
        fn user(&self) -> Result<String> {
            Ok("runner".into())
        }
        fn screen_lock(&self) -> Result<String> {
            if self.screen_lock == "ERR" {
                jdx_err::bail!("sysadminctl failed");
            }
            Ok(self.screen_lock.into())
        }
    }

    fn unattended() -> MacosExpectTomlConfig {
        MacosExpectTomlConfig {
            filevault: Some(false),
            auto_login: Some(MacosAutoLogin::Enabled(true)),
            screen_lock: Some(false),
        }
    }

    #[test]
    fn auto_login_needs_filevault_off() {
        let probe = FakeProbe {
            filevault: "FileVault is On.",
            auto_login_user: Some("runner"),
            kcpassword: true,
            screen_lock: "screenLock is off",
        };
        let expect = MacosExpectTomlConfig {
            auto_login: Some(MacosAutoLogin::Enabled(true)),
            ..Default::default()
        };
        let statuses = status_with(&expect, &probe).unwrap();
        assert!(!statuses[0].ok);
        assert_eq!(statuses[0].current, "runner (blocked by FileVault)");
    }

    #[test]
    fn a_failed_probe_keeps_the_other_results() {
        let probe = FakeProbe {
            filevault: "FileVault is On.",
            auto_login_user: None,
            kcpassword: false,
            screen_lock: "ERR",
        };
        let statuses = status_with(&unattended(), &probe).unwrap();
        assert_eq!(statuses.len(), 3);
        assert!(statuses.iter().all(|status| !status.ok));
        assert_eq!(statuses[0].current, "FileVault is On.");
        assert_eq!(statuses[2].expected, "off");
        assert!(
            statuses[2].current.contains("sysadminctl failed"),
            "{}",
            statuses[2].current
        );
        let err = ensure(&statuses).unwrap_err().to_string();
        assert!(err.starts_with("3 macOS host check(s)"), "{err}");
    }

    #[test]
    fn an_unattended_host_passes() {
        let probe = FakeProbe {
            filevault: "FileVault is Off.",
            auto_login_user: Some("runner"),
            kcpassword: true,
            screen_lock: "screenLock is off",
        };
        let statuses = status_with(&unattended(), &probe).unwrap();
        assert!(statuses.iter().all(|status| status.ok), "{statuses:?}");
        assert!(ensure(&statuses).is_ok());
    }

    #[test]
    fn a_default_host_fails_every_check() {
        let probe = FakeProbe {
            filevault: "FileVault is On.",
            auto_login_user: None,
            kcpassword: false,
            screen_lock: "screenLock delay is immediate",
        };
        let statuses = status_with(&unattended(), &probe).unwrap();
        assert!(statuses.iter().all(|status| !status.ok), "{statuses:?}");
        let err = ensure(&statuses).unwrap_err().to_string();
        assert!(err.contains("3 macOS host check(s)"), "{err}");
        assert!(
            err.contains("filevault: expected off, found FileVault is On."),
            "{err}"
        );
        assert!(
            err.contains("auto_login: expected runner, found off"),
            "{err}"
        );
        assert!(err.contains("fix by hand: "), "{err}");
    }

    #[test]
    fn auto_login_needs_kcpassword() {
        let probe = FakeProbe {
            filevault: "FileVault is Off.",
            auto_login_user: Some("runner"),
            kcpassword: false,
            screen_lock: "screenLock is off",
        };
        let expect = MacosExpectTomlConfig {
            auto_login: Some(MacosAutoLogin::User("runner".into())),
            ..Default::default()
        };
        let statuses = status_with(&expect, &probe).unwrap();
        assert!(!statuses[0].ok);
        assert_eq!(statuses[0].current, "runner (no /etc/kcpassword)");
    }

    #[test]
    fn auto_login_true_matches_the_user_running_bootstrap() {
        let mut merged = MacosExpectTomlConfig::default();
        for auto_login in [
            MacosAutoLogin::Enabled(true),
            MacosAutoLogin::User("runner".into()),
        ] {
            let root = MacosExpectTomlConfig {
                auto_login: resolve_auto_login(Some(auto_login), Some("runner")),
                ..Default::default()
            };
            merge_root(&mut merged, root, true).unwrap();
        }
        assert_eq!(
            merged.auto_login,
            Some(MacosAutoLogin::User("runner".into()))
        );
        assert_eq!(
            resolve_auto_login(Some(MacosAutoLogin::Enabled(true)), None),
            Some(MacosAutoLogin::Enabled(true))
        );
    }

    #[test]
    fn config_roots_agree_or_conflict() {
        let mut merged = MacosExpectTomlConfig::default();
        merge_root(
            &mut merged,
            MacosExpectTomlConfig {
                filevault: Some(false),
                ..Default::default()
            },
            true,
        )
        .unwrap();
        merge_root(
            &mut merged,
            MacosExpectTomlConfig {
                filevault: Some(false),
                screen_lock: Some(false),
                ..Default::default()
            },
            true,
        )
        .unwrap();
        assert_eq!(merged.filevault, Some(false));
        assert_eq!(merged.screen_lock, Some(false));
        let err = merge_root(
            &mut merged,
            MacosExpectTomlConfig {
                screen_lock: Some(true),
                ..Default::default()
            },
            true,
        )
        .unwrap_err();
        assert!(err.to_string().contains("screen_lock"), "{err}");
        // off macOS the checks are skipped, so a conflict is not an error
        merge_root(
            &mut merged,
            MacosExpectTomlConfig {
                screen_lock: Some(true),
                ..Default::default()
            },
            false,
        )
        .unwrap();
        assert_eq!(merged.screen_lock, Some(false));
    }

    #[test]
    fn filevault_in_transition() {
        assert!(filevault_is_on("FileVault is On."));
        assert!(filevault_is_on(
            "FileVault is Off, but will be enabled after the next restart."
        ));
        assert!(filevault_is_on(
            "Decryption in progress: Percent completed = 40"
        ));
        // `fdesetup status` lines as the probe joins them
        assert!(filevault_is_on(
            "FileVault is Off. Decryption in progress: Percent completed = 40"
        ));
        assert!(filevault_is_on(
            "FileVault is On. Encryption in progress: Percent completed = 3"
        ));
        assert!(filevault_is_on(
            "FileVault is Off. Deferred enablement appears to be active for user 'unknown'"
        ));
        assert!(!filevault_is_on("FileVault is Off."));
    }

    #[test]
    fn unrecognized_screen_lock_output_passes_nothing() {
        assert_eq!(screen_lock_is_on("screenLock is off"), Some(false));
        assert_eq!(
            screen_lock_is_on("screenLock delay is immediate"),
            Some(true)
        );
        assert_eq!(screen_lock_is_on(""), None);
        for expected in [true, false] {
            let probe = FakeProbe {
                filevault: "FileVault is Off.",
                auto_login_user: None,
                kcpassword: false,
                screen_lock: "",
            };
            let expect = MacosExpectTomlConfig {
                screen_lock: Some(expected),
                ..Default::default()
            };
            let statuses = status_with(&expect, &probe).unwrap();
            assert!(!statuses[0].ok);
            assert_eq!(statuses[0].current, "unknown (no output from sysadminctl)");
        }
    }
}
