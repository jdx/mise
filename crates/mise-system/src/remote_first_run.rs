//! The first run of `mise bootstrap remote --initial-user`, for a host whose
//! installer left only root (or another account with passwordless sudo).
//!
//! The inventory names the account the host is maintained as, such as `jdx`,
//! and the configuration usually creates it, authorizes its keys and closes
//! sshd to everyone else (`PermitRootLogin no`, `AllowUsers jdx`). Applied as
//! root in one run, that run puts every per-user part (tools, user services,
//! `~` paths) in root's home, and any failure after sshd reloads leaves a host
//! nobody can log in to.
//!
//! So the first run hands over instead:
//!
//! 1. Connect as the inventory user. When it can log in and sudo without a
//!    password, there is nothing to hand over and the run goes on as usual.
//! 2. Connect as the initial user and apply only `[bootstrap.users]`,
//!    `[bootstrap.groups]` and `[bootstrap.ssh.authorized_keys]`. None of
//!    these touches sshd, the firewall, or root's own keys in a way that could
//!    refuse root (an `exact` entry for the login user keeps its own guard).
//! 3. Check, over a new connection, that the inventory user can log in, and
//!    that it can use sudo without a password. If it has no sudo yet, grant it
//!    for this run in a sudoers drop-in, checked with `visudo`, and check
//!    again. If anything here fails, stop: the initial user still works.
//! 4. Run the whole bootstrap as the inventory user, then remove the
//!    temporary grant. A sudo rule the configuration declares itself, such as
//!    `/etc/sudoers.d/90-jdx`, is in place by then.
//!
//! The grant never outlives the run on purpose: every error after it is
//! written, an interrupt included, removes it, and the main run removes it
//! however it ends. If the connection is lost first, the next `mise bootstrap`
//! on the host removes it ([`crate::first_run_grant::clean_up`]).

use eyre::{Result, bail, eyre};

use crate::first_run_grant::{self, PATH as GRANT_PATH, is_account_name};
use crate::remote::{
    RemoteArtifactResolver, RemoteHost, RemoteRunOptions, SshSession, bootstrap_env,
    finish_session, interruptible, provision_mise, staging_creation_script, upload_source,
    validate_ssh_atom, validate_staging_path,
};

/// What the first-run step decided for the main run.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FirstRun {
    /// The inventory user can already log in: run as usual
    NotNeeded,
    /// A dry run showed the first-run step; the inventory user does not exist
    /// yet, so the rest cannot be previewed
    Previewed,
    /// The inventory user can log in and sudo. `grant` is the content of the
    /// temporary sudoers file to remove after the run, when one was written.
    HandedOver { grant: Option<String> },
}

/// Check, before any connection, that `host` can be handed over from
/// `initial_user`: the inventory names its user, and that user is another
/// account with a name sudoers can hold as written.
pub fn check(host: &RemoteHost, initial_user: &str) -> Result<()> {
    validate_ssh_atom("initial user", initial_user)?;
    let Some(user) = host.user.as_deref() else {
        bail!(
            "--initial-user needs the user the host is maintained as: set `user` in [bootstrap.remote.hosts.{}], or pass --host user@host",
            host.name
        );
    };
    if user == initial_user {
        bail!(
            "--initial-user {initial_user} is the host's own user; pass the account the host starts with, such as root"
        );
    }
    if !is_account_name(user) {
        bail!(
            "--initial-user needs a plain account name as the host's user, got '{user}': letters, digits, `_`, `.` and `-`, starting with a letter or `_`"
        );
    }
    Ok(())
}

/// A connection to `host` as `user` that shares nothing with another one:
/// no control connection of mise's, none from the SSH config, and no prompt.
fn fresh_host(host: &RemoteHost, user: &str) -> RemoteHost {
    let mut fresh = host.clone();
    fresh.user = Some(user.to_string());
    fresh.ssh_options.extend([
        "ControlMaster=no".to_string(),
        "ControlPath=none".to_string(),
    ]);
    fresh
}

fn fresh_session<'a>(
    ssh: std::path::PathBuf,
    host: &'a RemoteHost,
    connect_timeout: u16,
) -> SshSession<'a> {
    SshSession {
        ssh,
        host,
        relay: false,
        connect_timeout,
        control_path: None,
        quiet: true,
        prefix: None,
        batch_mode: true,
    }
}

fn ssh_command() -> Result<std::path::PathBuf> {
    mise_util::file::which_spawnable("ssh").ok_or_else(|| eyre!("required command 'ssh' not found"))
}

/// Exits 0 when the account can sudo without a password, or is root.
const SUDO_CHECK_SCRIPT: &str = r#"[ "$(id -u)" = 0 ] && exit 0; command -v sudo >/dev/null 2>&1 || exit 1; sudo -k -n true </dev/null"#;

/// Writes `$1`, the grant's content, to [`GRANT_PATH`], checked by `visudo`
/// before sudo can read it. Run as root.
const GRANT_SCRIPT: &str = r#"set -eu
content=$1
dir=/etc/sudoers.d
command -v visudo >/dev/null 2>&1 || { echo "visudo was not found; install sudo on the host" >&2; exit 1; }
test -d "$dir" || { echo "$dir does not exist, so no sudo rule can be added" >&2; exit 1; }
tmp=$(mktemp "$dir/.mise-first-run.XXXXXX")
trap 'rm -f "$tmp"' EXIT
printf '%s' "$content" >"$tmp"
chmod 0440 "$tmp"
visudo -c -q -f "$tmp" >&2
mv -f "$tmp" "$dir/mise-first-run"
trap - EXIT"#;

/// Removes the file `$1` when it holds exactly `$2`, the grant mise wrote,
/// and refuses (exit 3) to remove anything else. Run as root.
const REVOKE_SCRIPT: &str = r#"f=$1
test -e "$f" || exit 0
current=$(cat -- "$f" && echo x) || exit 1
if test "$current" != "${2}x"; then
  echo "$f is not the grant mise wrote; leaving it" >&2
  exit 3
fi
rm -f -- "$f""#;

/// Hand `host` over from `initial_user` to its inventory user; see the
/// module documentation.
pub(crate) async fn hand_over(
    host: &RemoteHost,
    initial_user: &str,
    options: &RemoteRunOptions,
    artifacts: &tokio::sync::Mutex<RemoteArtifactResolver>,
    prefix: Option<&str>,
    batch_mode: bool,
) -> Result<FirstRun> {
    check(host, initial_user)?;
    let user = host.user.as_deref().expect("checked above");
    let ssh = ssh_command()?;
    let as_user = fresh_host(host, user);
    // logging in is not enough: after a run that failed once the grant was
    // gone, the user exists but has no sudo, and the run needs one again
    let probe = fresh_session(ssh.clone(), &as_user, options.connect_timeout);
    if interruptible(probe.output_async(&["sh", "-c", SUDO_CHECK_SCRIPT]))
        .await
        .is_ok()
    {
        info!(
            "{}: {} can log in and sudo already; no first run as {initial_user} needed",
            host.name,
            host.destination()
        );
        return Ok(FirstRun::NotNeeded);
    }
    let mut initial = host.clone();
    initial.user = Some(initial_user.to_string());
    // the first run only uploads a mise for itself: one installed or run from
    // a command would be root's, not the inventory user's
    initial.install_mise = None;
    initial.remote_mise = None;
    initial.bootstrap_command = None;
    let control_directory = if cfg!(unix) {
        Some(
            tempfile::Builder::new()
                .prefix("mise-ssh-")
                .tempdir_in("/tmp")?,
        )
    } else {
        None
    };
    let session = SshSession {
        ssh: ssh.clone(),
        host: &initial,
        relay: false,
        connect_timeout: options.connect_timeout,
        control_path: control_directory
            .as_ref()
            .map(|directory| directory.path().join("control")),
        quiet: false,
        prefix: prefix.map(str::to_string),
        batch_mode,
    };
    info!(
        "{}: first run as {}: accounts and authorized keys, then {} for the rest",
        host.name,
        initial.destination(),
        host.destination()
    );
    let mut staging = None;
    let grant = first_run_grant::content(user);
    let mut granted = false;
    let mut is_root = true;
    let result = interruptible(async {
        let path = session
            .output_async(&["sh", "-c", staging_creation_script()])
            .await?
            .trim()
            .to_string();
        validate_staging_path(&path)?;
        staging = Some(path.clone());
        is_root = session.output_async(&["id", "-u"]).await?.trim() == "0";
        if !is_root
            && session
                .output_async(&["sh", "-c", SUDO_CHECK_SCRIPT])
                .await
                .is_err()
        {
            bail!(
                "{} is neither root nor allowed to sudo without a password, so it cannot create {user}",
                initial.destination()
            );
        }
        let project = format!("{path}/project");
        session.output_async(&["mkdir", "-p", &project]).await?;
        let tar = mise_util::file::which_spawnable("tar")
            .ok_or_else(|| eyre!("required command 'tar' not found"))?;
        upload_source(&session, &tar, &project).await?;
        let provisioned = provision_mise(&session, &path, &project, options.dry_run, artifacts).await?;
        let env = bootstrap_env(&session, host, &path, &project, true, &[])?;
        for part in [&["accounts", "apply"][..], &["ssh", "apply", "--authorized-keys"]] {
            let mut argv = env.clone();
            argv.extend([
                provisioned.path.clone(),
                "--cd".to_string(),
                project.clone(),
                "bootstrap".to_string(),
            ]);
            argv.extend(part.iter().map(|word| word.to_string()));
            if options.dry_run {
                argv.push("--dry-run".to_string());
            }
            if options.yes {
                argv.push("--yes".to_string());
            }
            let argv = argv.iter().map(String::as_str).collect::<Vec<_>>();
            info!("{}: running mise bootstrap {}", host.name, part.join(" "));
            session.status_async(&argv, true).await?;
        }
        if options.dry_run {
            miseprintln!(
                "Would then check that {} can log in and sudo without a password (granting it sudo in {GRANT_PATH} for the run if it has none), run mise bootstrap as {user}, and remove that grant",
                host.destination()
            );
            return Ok(FirstRun::Previewed);
        }
        let verify = fresh_session(ssh.clone(), &as_user, options.connect_timeout);
        if let Err(error) = verify.output_async(&["true"]).await {
            bail!(
                "{} still cannot log in, so the rest of the run did not start and {} can still log in: check that [bootstrap.users.{user}] and [bootstrap.ssh.authorized_keys.{user}] declare the account and a key this machine logs in with\n{error:#}",
                host.destination(),
                initial.destination()
            );
        }
        if verify
            .output_async(&["sh", "-c", SUDO_CHECK_SCRIPT])
            .await
            .is_ok()
        {
            info!("{}: {} can log in and sudo", host.name, host.destination());
            return Ok(FirstRun::HandedOver { grant: None });
        }
        info!(
            "{}: letting {user} sudo without a password for this run ({GRANT_PATH})",
            host.name
        );
        // from here on, every way out of this step removes the grant again
        granted = true;
        session
            .output_async(&elevated(is_root, &["sh", "-c", GRANT_SCRIPT, "sh", &grant]))
            .await
            .map_err(|error| {
                error.wrap_err(format!(
                    "could not let {user} sudo for the run, so it did not start; {} can still log in",
                    initial.destination()
                ))
            })?;
        if let Err(error) = verify.output_async(&["sh", "-c", SUDO_CHECK_SCRIPT]).await {
            bail!(
                "{user} still cannot sudo after mise added {GRANT_PATH} (does the host's sudoers read /etc/sudoers.d?), so the run did not start; {} can still log in\n{error:#}",
                initial.destination()
            );
        }
        Ok(FirstRun::HandedOver {
            grant: Some(grant.clone()),
        })
    })
    .await;
    // the staging directory is the initial user's, so it goes now: after the
    // run, that account may no longer log in
    let result = finish_session(&session, staging.as_deref(), options.keep_staging, result).await;
    if granted && result.is_err() {
        // nothing has changed sshd yet, so the initial user still logs in
        let removed = session
            .output_async(&elevated(
                is_root,
                &["sh", "-c", REVOKE_SCRIPT, "sh", GRANT_PATH, &grant],
            ))
            .await;
        session.close().await;
        if let Err(error) = removed {
            warn!(
                "{}: could not remove {GRANT_PATH}, which lets {user} sudo without a password; the next `mise bootstrap` there removes it, or remove it by hand: {error:#}",
                host.name
            );
        }
    }
    result
}

/// `argv`, through `sudo -n` unless the account is root.
fn elevated<'a>(is_root: bool, argv: &[&'a str]) -> Vec<&'a str> {
    let sudo: &[&str] = if is_root { &[] } else { &["sudo", "-n"] };
    sudo.iter().chain(argv).copied().collect()
}

/// Remove the temporary sudo grant [`hand_over`] wrote, whose content is
/// `grant`, as the inventory user.
pub(crate) async fn revoke(host: &RemoteHost, connect_timeout: u16, grant: &str) -> Result<()> {
    let user = host.user.as_deref().unwrap_or_default();
    let as_user = fresh_host(host, user);
    let session = fresh_session(ssh_command()?, &as_user, connect_timeout);
    session
        .output_async(&elevated(
            false,
            &["sh", "-c", REVOKE_SCRIPT, "sh", GRANT_PATH, grant],
        ))
        .await
        .map_err(|error| {
            error.wrap_err(format!(
                "could not remove {GRANT_PATH} from {}, which lets {user} sudo without a password; the next `mise bootstrap` there removes it, or remove it by hand",
                host.name
            ))
        })?;
    info!(
        "{}: removed the first run's sudo grant ({GRANT_PATH})",
        host.name
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(user: Option<&str>) -> RemoteHost {
        crate::remote::ad_hoc_host(
            &match user {
                Some(user) => format!("{user}@box.test"),
                None => "box.test".to_string(),
            },
            std::env::temp_dir(),
            &[],
        )
        .unwrap()
    }

    #[test]
    fn check_needs_another_named_user() {
        assert!(check(&host(Some("jdx")), "root").is_ok());
        let error = check(&host(None), "root").unwrap_err().to_string();
        assert!(
            error.contains("needs the user the host is maintained as"),
            "{error}"
        );
        let error = check(&host(Some("root")), "root").unwrap_err().to_string();
        assert!(error.contains("is the host's own user"), "{error}");
        assert!(check(&host(Some("jdx")), "-oProxyCommand=x").is_err());
    }

    #[test]
    fn grant_is_written_where_sudo_ignores_it_until_checked() {
        assert!(GRANT_SCRIPT.contains("mktemp \"$dir/.mise-first-run.XXXXXX\""));
        assert!(GRANT_SCRIPT.contains("visudo -c -q -f \"$tmp\""));
        let checked = GRANT_SCRIPT.find("visudo -c").unwrap();
        let moved = GRANT_SCRIPT.find("mv -f").unwrap();
        assert!(checked < moved);
        assert_eq!(GRANT_PATH, "/etc/sudoers.d/mise-first-run");
        // the content goes in whole, as written by first_run_grant::content
        assert!(GRANT_SCRIPT.contains("printf '%s' \"$content\" >\"$tmp\""));
    }

    /// Runs [`REVOKE_SCRIPT`] on `file`, expecting `content`.
    #[cfg(unix)]
    fn revoke_locally(file: &std::path::Path, content: &str) -> Option<i32> {
        std::process::Command::new("sh")
            .args(["-c", REVOKE_SCRIPT, "sh"])
            .arg(file)
            .arg(content)
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .code()
    }

    #[cfg(unix)]
    #[test]
    fn revoke_removes_only_the_grant_mise_wrote() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("mise-first-run");
        let grant = first_run_grant::content("ops");
        // already gone
        assert_eq!(revoke_locally(&file, &grant), Some(0));
        // exactly mise's
        std::fs::write(&file, &grant).unwrap();
        assert_eq!(revoke_locally(&file, &grant), Some(0));
        assert!(!file.exists());
        // the same rule with a line someone added, or for another account
        for other in [
            format!("{grant}root ALL=(ALL) NOPASSWD:ALL\n"),
            first_run_grant::content("admin"),
            grant.trim_end().to_string(),
        ] {
            std::fs::write(&file, &other).unwrap();
            assert_eq!(revoke_locally(&file, &grant), Some(3), "{other:?}");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), other);
        }
    }

    #[test]
    fn fresh_connections_share_no_control_socket() {
        let fresh = fresh_host(&host(Some("root")), "jdx");
        assert_eq!(fresh.destination(), "jdx@box.test");
        let session = fresh_session("ssh".into(), &fresh, 5);
        let args = session.args(false, &["true"]);
        assert!(args.contains(&"ControlPath=none".to_string()), "{args:?}");
        assert!(args.contains(&"BatchMode=yes".to_string()), "{args:?}");
    }
}
