//! `mise bootstrap pull`: keep a host converged by fetching a configuration
//! repository on a timer and applying verified commits as root. The formats,
//! the verification decision and the Git operations are in
//! `mise_system::pull`; this module runs the bootstrap and the service
//! manager.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use jdx_err::{Result, WrapErr, bail, err};
use serde_json::json;

use super::{live, no_dry_run};
use crate::system::pull::{
    self, ApplyRecord, Decision, ErrorRecord, LastApplied, Observed, Outcome, Paths, Pin,
    RunRecord, SelfUpdateCheck, State,
};

#[cfg(any(unix, windows))]
mod destination;
#[cfg(any(unix, windows))]
#[cfg_attr(windows, path = "pull/executable_windows.rs")]
pub(super) mod executable;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows::install as install_service;

const DISABLED: &str = "Commit signature verification disabled";

/// Keep this host converged with a configuration repository as root or SYSTEM
///
/// By default, `install` pins a repository URL, a ref, and the SSH keys allowed to sign
/// its commits, then installs a LaunchDaemon (macOS), a systemd timer (Linux)
/// or a scheduled task (Windows) that runs `mise bootstrap pull run`. Each run
/// fetches the ref from the pinned URL and applies its commit with
/// `mise bootstrap --yes` only if the commit's SSH signature verifies against
/// the pinned signers and it fast-forwards the last commit that applied.
/// Unsigned commits, other signers, rewound or rewritten history, and a
/// checkout whose origin changed are refused and reported by `status`.
/// `install --skip-signature-verification` disables only the signature check.
///
/// See https://mise.jdx.dev/bootstrap/pull.html.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
pub(super) struct BootstrapPull {
    #[usage(subcommand)]
    command: BootstrapPullCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapPullCommands {
    Key(BootstrapPullKey),
    Install(Box<BootstrapPullInstall>),
    Run(BootstrapPullRun),
    Status(BootstrapPullStatus),
    Uninstall(BootstrapPullUninstall),
}

/// Create or show the public half of a repository-specific GitHub deploy key
///
/// Run as root before installing the service. Register the printed key as
/// read-only in the repository's Settings > Deploy keys. Repeating this
/// command prints the same key. The private key stays in the pull directory.
#[derive(Debug, usage_rs::Args)]
struct BootstrapPullKey {
    /// GitHub repository name without the .git suffix
    #[usage(long, value_name = "OWNER/REPO")]
    repo: String,
    /// Pull directory
    #[usage(long)]
    dir: Option<PathBuf>,
}

impl BootstrapPullKey {
    fn run(self) -> Result<()> {
        let paths = paths(self.dir.as_deref())?;
        let url = pull::deploy::github_url(&self.repo)?;
        pull::create_dir(&paths)?;
        let _lock = wait_for_runs(&paths, None)?;
        let key = pull::deploy::DeployKey::generate(&paths, &url)?;
        miseprintln!("{}", key.public_key);
        Ok(())
    }
}

/// Pin a repository and its signers, and install the service that applies it
///
/// Run as root or as Administrator on Windows. Copies `--allowed-signers` into the pull directory and writes
/// `pull.toml` there with the URL, ref, environments and interval; nothing in
/// the repository can change them later. Then writes
/// `/Library/LaunchDaemons/dev.mise.bootstrap-pull.plist` and loads it, or
/// writes `mise-bootstrap-pull.service` and `.timer` to `/etc/systemd/system`
/// and enables the timer. On Windows, registers a scheduled task as SYSTEM
/// at startup and on the interval. The first run starts right away.
///
/// The service runs the mise executable that first ran `install`, or
/// `--mise-bin`. It must be owned by root and writable only by root, as must every
/// directory above it. On Windows, only administrators and SYSTEM
/// may be able to change them. When an executable does not qualify, as in a
/// home directory, `install` prints the commands that install a copy that does.
/// On Windows, omit `--user`.
///
/// Installing again changes only what it is given and keeps the rest of the
/// pin, including its signers, so `sudo mise bootstrap pull install
/// --self-update` turns on self-update alone. `--no-env`, `--no-user` and
/// `--no-self-update` clear a value. A different `--repo` or `--ref` also
/// discards the checkout and the run state, so the new ref starts from its
/// head. Different `--env` or `--user` values apply the current commit again.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "sudo mise bootstrap pull install --repo https://github.com/example/fleet.git --allowed-signers ./allowed_signers --env mac-ci",
        help = "Apply the main branch of a fleet repository every 30 minutes"
    ),
    example(
        "sudo mise bootstrap pull install --repo git@github.com:example/fleet.git --ref refs/tags/live --allowed-signers ./allowed_signers --interval 10m",
        help = "Follow a tag instead of a branch"
    ),
    example(
        "sudo mise bootstrap pull install --self-update",
        help = "Turn on self-update and keep the rest of the pin"
    )
)]
struct BootstrapPullInstall {
    /// The repository to apply: an HTTPS or SSH URL, or a local path
    ///
    /// Required the first time; installing again keeps the pinned one.
    #[usage(long, value_name = "GIT_URL")]
    repo: Option<String>,

    /// Use the identity created by mise bootstrap pull key for this GitHub SSH URL
    #[usage(long)]
    deploy_key: bool,

    /// GitHub deploy key ID to show in status and removal instructions
    #[usage(long, requires = "deploy_key")]
    deploy_key_id: Option<u64>,

    /// Preview a new installation and ask before enabling the service on Linux or macOS
    ///
    /// Requires --deploy-key and conflicts with --no-service.
    /// Verifies commit signatures unless explicitly disabled.
    #[usage(long, requires = "deploy_key", conflicts = "no_service")]
    review: bool,

    /// The branch to follow, or a full ref such as `refs/tags/live`
    ///
    /// `main` the first time; installing again keeps the pinned one.
    #[usage(long = "ref", value_name = "REF")]
    git_ref: Option<String>,

    /// File of SSH keys allowed to sign applied commits
    ///
    /// The format of Git's `gpg.ssh.allowedSignersFile` and of `ssh-keygen -Y
    /// verify`: one `principal [options] key-type key` per line. Required the
    /// first time unless skipping signature verification. Reinstalling keeps the policy.
    #[usage(long, value_name = "FILE")]
    allowed_signers: Option<PathBuf>,

    /// Apply commits without checking their signatures
    ///
    /// Anyone who can advance the pinned ref can run code as root, even with
    /// --user. Switching from signed mode requires confirmation at a terminal.
    /// Restore verification by installing with --allowed-signers.
    #[usage(long, conflicts = "allowed_signers")]
    skip_signature_verification: bool,

    /// Config environments for the bootstrap, as `MISE_ENV`
    ///
    /// Repeat the flag or separate names with commas. Without it, the host's
    /// own miserc chooses. Installing again keeps the pinned ones.
    #[usage(
        long,
        short = 'E',
        value_name = "ENV",
        delimiter = ',',
        conflicts = "--no-env"
    )]
    env: Vec<String>,

    /// Clear the pinned environments, so the host's own miserc chooses
    #[usage(long)]
    no_env: bool,

    /// How often to fetch, such as `30m` or `1h` (at least one minute)
    ///
    /// `30m` the first time; installing again keeps the pinned one.
    #[usage(long, value_name = "DURATION")]
    interval: Option<String>,

    /// The mise executable the service runs
    ///
    /// The first time, the one that runs `install`; installing again keeps
    /// the pinned one.
    #[usage(long, value_name = "PATH")]
    mise_bin: Option<PathBuf>,

    /// The account the bootstrap acts for, such as the one that owns Homebrew
    ///
    /// The bootstrap still runs as root, but sees this account as `SUDO_USER`
    /// and `MISE_BOOTSTRAP_USER`, as if the account had run
    /// `sudo mise bootstrap`, and `sudo` in a hook or task keeps it. Homebrew
    /// packages, per-user macOS preferences, LaunchAgents, systemd user units,
    /// user services, dotfiles, shell activation, repositories and tools are
    /// applied as the account. Without it, root acts for itself. Installing
    /// again keeps the pinned one.
    #[usage(long, value_name = "NAME", conflicts = "--no-user")]
    user: Option<String>,

    /// Clear the pinned account, so root acts for itself
    #[usage(long)]
    no_user: bool,

    /// Keep the mise executable at the newest release
    ///
    /// Runs the bootstrap with `--self-update`, which installs the newest
    /// eligible signed mise release (see `self_update.minimum_release_age`)
    /// over the executable the service runs, then applies the commit with
    /// it. Runs with no new commit also check for a new release every
    /// `--self-update-interval`, and apply the current commit again with a
    /// mise they installed. A failed update fails the run, which is retried
    /// like a failed apply. Installing again keeps it on.
    #[usage(long, overrides = "--no-self-update")]
    self_update: bool,

    /// Stop updating the mise executable
    #[usage(long, overrides = "--self-update")]
    no_self_update: bool,

    /// How often `--self-update` checks for a new release without a new commit
    ///
    /// Such as `12h` or `7d`; `1d` when self-update is turned on, and
    /// installing again keeps the pinned one. When a run installs a new
    /// release, it applies the current commit again with it. `0` updates mise
    /// only with an apply: of a new commit, or with `pull run --force`.
    #[usage(long, value_name = "DURATION")]
    self_update_interval: Option<String>,

    /// Directory for the pin, state, log and checkout
    ///
    /// Defaults to /var/db/mise/bootstrap-pull on macOS, /var/lib/mise/bootstrap-pull
    /// on Linux or %ProgramData%/mise-bootstrap-pull on Windows. Override with
    /// `MISE_BOOTSTRAP_PULL_DIR`.
    #[usage(long, value_name = "DIR")]
    dir: Option<PathBuf>,

    /// Write the pin, but no service; run `mise bootstrap pull run` yourself
    #[usage(long)]
    no_service: bool,

    /// Show what would be written without writing it
    #[usage(long, short = 'n')]
    dry_run: bool,
}

/// Fetch, verify and apply the pinned repository once
///
/// What the service runs. Fetches the pinned ref from the pinned URL and
/// applies its commit only if it meets the installed signature policy and
/// fast-forwards the last good commit. The bootstrap runs non-interactively,
/// from the checkout, with its output appended to `pull.log`.
///
/// When the bootstrap fails, the checkout goes back to the last good commit
/// and the failing commit is retried with a growing backoff: on the next run,
/// then after waiting twice as long each time, up to a day. A new commit is
/// tried at once. Exits with status 1 when the run fetched nothing, refused
/// the commit, or failed to apply it.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "sudo mise bootstrap pull run",
        help = "Fetch, verify, and apply the pinned repository once"
    ),
    example(
        "sudo mise bootstrap pull run --force",
        help = "Re-apply the verified commit even if already applied"
    )
)]
struct BootstrapPullRun {
    /// Directory pull mode uses (see `install --dir`)
    #[usage(long, value_name = "DIR")]
    dir: Option<PathBuf>,

    /// Apply even when the commit already applied or is backing off
    ///
    /// The commit is verified as usual.
    #[usage(long)]
    force: bool,
}

/// Show the pinned repository, the applied commit, the last run and the last error
///
/// Needs no root. `last apply` describes the last run that started the
/// bootstrap: whether it applied or failed, how long it took, the mise
/// version that ran it and the one `--self-update` replaced, and the
/// resource counts the bootstrap recorded. The bootstrap's output stays in
/// the root-only `pull.log`.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise bootstrap pull status", help = "Show the state of pull mode"),
    example(
        "mise bootstrap pull status --json",
        help = "Print the pin, state and last-applied record as JSON"
    )
)]
struct BootstrapPullStatus {
    /// Directory pull mode uses (see `install --dir`)
    #[usage(long, value_name = "DIR")]
    dir: Option<PathBuf>,

    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,
}

/// Stop and remove the pull service
///
/// Removes the LaunchDaemon, systemd units or Windows scheduled task. The pull
/// directory stays unless `--purge` is given. What the bootstrap applied
/// stays on the host either way.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "sudo mise bootstrap pull uninstall",
        help = "Stop and remove the pull service while keeping the pull directory"
    ),
    example(
        "sudo mise bootstrap pull uninstall --purge",
        help = "Remove the pull service and delete the pull directory"
    )
)]
struct BootstrapPullUninstall {
    /// Directory pull mode uses (see `install --dir`)
    #[usage(long, value_name = "DIR")]
    dir: Option<PathBuf>,

    /// Remove only an unused local deploy key, leaving the service alone
    #[usage(long, value_name = "OWNER/REPO", conflicts = "purge")]
    deploy_key: Option<String>,

    /// Also delete the pull directory: the pin, state, log and checkout
    #[usage(long)]
    purge: bool,
}

impl BootstrapPull {
    /// `mise bootstrap --dry-run` before this command
    pub(super) fn inherit_dry_run(&mut self) -> Result<()> {
        match &mut self.command {
            BootstrapPullCommands::Key(_) => no_dry_run("bootstrap pull key")?,
            BootstrapPullCommands::Install(cmd) => cmd.dry_run = true,
            BootstrapPullCommands::Run(_) => no_dry_run("bootstrap pull run")?,
            BootstrapPullCommands::Uninstall(_) => no_dry_run("bootstrap pull uninstall")?,
            BootstrapPullCommands::Status(_) => {}
        }
        Ok(())
    }

    pub(super) async fn run(self) -> Result<()> {
        match self.command {
            BootstrapPullCommands::Key(cmd) => cmd.run(),
            BootstrapPullCommands::Install(cmd) => cmd.run(),
            BootstrapPullCommands::Run(cmd) => cmd.run(),
            BootstrapPullCommands::Status(cmd) => cmd.run(),
            BootstrapPullCommands::Uninstall(cmd) => cmd.run(),
        }
    }
}

fn paths(dir: Option<&Path>) -> Result<Paths> {
    let dir = dir.map(Path::to_path_buf).unwrap_or_else(pull::default_dir);
    let dir = if dir.is_absolute() {
        dir
    } else {
        std::env::current_dir()?.join(dir)
    };
    Ok(Paths::new(dir))
}

#[cfg(unix)]
// The systemd units or launchd plist are shared by every --dir. Keep
// this lock across the review, pin write and service manager calls, even
// when the per-directory lock is released for the service's first run.
fn lock_service() -> Result<fslock::LockFile> {
    pull::try_service_lock()?.ok_or_else(|| err!("another pull service change is in progress"))
}

impl BootstrapPullInstall {
    fn run(self) -> Result<()> {
        let paths = paths(self.dir.as_deref())?;
        let privileged = pull::is_privileged()?;
        #[cfg(windows)]
        if !self.no_service && !self.dry_run && !privileged {
            bail!("installing the pull task requires an administrator terminal or --no-service");
        }
        #[cfg(windows)]
        if privileged {
            pull::windows::check_existing(&paths)?;
        }
        #[cfg(windows)]
        if self.review {
            bail!("--review requires Linux or macOS");
        }
        #[cfg(unix)]
        let _service = (privileged && !self.no_service && !self.dry_run)
            .then(lock_service)
            .transpose()?;
        // the pin as found, trusted or not, so a change while waiting for a
        // run is caught even when this install replaces a pin it did not keep
        let snapshot = read_pin_bytes(&paths);
        #[cfg(unix)]
        if self.review && (paths.pin().try_exists()? || !pull::installed_service_files().is_empty())
        {
            bail!(
                "automatic updates are already configured; use mise bootstrap pull install to change them"
            );
        }
        let previous = load_previous_pin(
            &paths,
            self.repo.is_some() && self.allowed_signers.is_some(),
        )?;
        if let Some(pin) = &previous
            && pin.skip_signature_verification
            && self.allowed_signers.is_none()
        {
            pin.validate()?;
        }
        let skip = self.skip_signature_verification
            || (self.allowed_signers.is_none()
                && previous
                    .as_ref()
                    .is_some_and(|p| p.skip_signature_verification));
        if skip {
            warn!(
                "{DISABLED}. Anyone who can advance the pinned ref can execute code as root, even with --user."
            );
            if !self.dry_run
                && previous
                    .as_ref()
                    .is_some_and(|p| !p.skip_signature_verification)
                && !crate::ui::prompt::confirm_on_terminal(
                    "Disable signature verification for this signed installation?",
                    false,
                )?
                .is_yes()
            {
                bail!("disabling signature verification requires confirmation at a terminal");
            }
        }
        // the signers to pin: the given file, or the copy the previous pin
        // names, checked against its digest
        let signers = if skip {
            None
        } else {
            let (content, path) = match (&self.allowed_signers, &previous) {
                (Some(file), _) => (
                    std::fs::read_to_string(file)
                        .wrap_err_with(|| format!("reading {}", file.display()))?,
                    file.clone(),
                ),
                (None, Some(previous)) => {
                    let content = pull::check_signers_root_owned(&paths, previous)
                        .and_then(|()| pull::load_allowed_signers(&paths, previous))
                        .wrap_err(
                            "cannot keep the pinned allowed signers; pass --allowed-signers",
                        )?;
                    (content, paths.allowed_signers(previous))
                }
                (None, None) => bail!(
                    "pull mode is not set up in {}: pass --repo and --allowed-signers",
                    paths.dir.display()
                ),
            };
            let entries = pull::validate_allowed_signers(&content)
                .wrap_err_with(|| format!("checking {}", path.display()))?;
            Some((content, path, entries))
        };
        let mut pin = self
            .update(signers.as_ref().map(|(s, _, _)| s.as_str()))?
            .apply(previous.as_ref(), || Ok(std::env::current_exe()?))?;
        if self.deploy_key {
            let mut key = pull::deploy::DeployKey::load(&paths, &pin.repository)
                .wrap_err("run mise bootstrap pull key --repo OWNER/REPO first")?;
            key.github_id = self.deploy_key_id.or_else(|| {
                pin.deploy_key
                    .as_ref()
                    .filter(|old| old.public_key == key.public_key)
                    .and_then(|old| old.github_id)
            });
            pin.deploy_key = Some(key);
        }
        pin.validate()?;
        // a run cannot act for an account this host does not have
        if let Some(user) = &pin.user {
            crate::system::bootstrap_user::BootstrapUser::lookup(user)?;
        }

        #[cfg(windows)]
        if !self.no_service {
            // Reject an unrepresentable schedule before changing the pin.
            pull::windows_task_xml(&pin, &paths)?;
        }
        #[cfg(not(windows))]
        if !self.no_service {
            if !cfg!(any(target_os = "macos", target_os = "linux")) {
                bail!("pull mode can install a service only on macOS and Linux; pass --no-service");
            }
            if !privileged && !self.dry_run {
                bail!(
                    "installing the pull service needs root: run it with sudo, or pass --no-service"
                );
            }
        }
        // The service runs this executable as root, so another user who could
        // replace it could run anything as root.
        if privileged || !self.no_service {
            let dir = (self.dir.is_some() || std::env::var_os(pull::DIR_ENV).is_some())
                .then_some(paths.dir.as_path());
            executable::check(&pin.mise_bin, dir, |bin| {
                executable::install_command(&crate::env::ARGS.read().unwrap(), bin, &paths)
            })?;
        }
        if pin.self_update_interval_secs.is_some() {
            check_install_flag(
                &pin.mise_bin,
                "--self-update-interval",
                "a self-update interval",
            )?;
        }
        if skip {
            check_install_flag(
                &pin.mise_bin,
                "--skip-signature-verification",
                "a pin without signers",
            )?;
        }

        if pin.deploy_key.is_some() {
            check_install_flag(&pin.mise_bin, "--deploy-key", "a managed deploy key")?;
        }
        let pin_toml = toml::to_string(&pin)?;
        let changes = previous
            .as_ref()
            .map(|previous| pin_changes(previous, &pin));
        if self.dry_run {
            // a checkout this user cannot read counts as matching
            let new_repository =
                replaces_repository(&paths, &pin, previous.as_ref()).unwrap_or(false);
            miseprintln!("would write {}:", paths.pin().display());
            miseprintln!("{pin_toml}");
            if let Some((_, signers_source, entries)) = &signers {
                if self.allowed_signers.is_some() {
                    miseprintln!(
                        "would copy {} ({entries} signer(s)) to {}",
                        signers_source.display(),
                        paths.allowed_signers(&pin).display()
                    );
                } else {
                    miseprintln!(
                        "would keep the pinned {} ({entries} signer(s))",
                        signers_source.display()
                    );
                }
            } else {
                miseprintln!("{DISABLED}");
            }
            for change in changes.iter().flatten() {
                miseprintln!("would change {change}");
            }
            if new_repository {
                miseprintln!(
                    "would discard the checkout and run state of {}",
                    previous.map(|p| p.repository).unwrap_or_default()
                );
            }
            if !self.no_service {
                print_service(&pin, &paths)?;
            }
            return Ok(());
        }

        pull::create_dir(&paths)?;
        // a run in progress would keep using the old pin, and could save its
        // state over the reset below
        let lock = wait_for_runs(&paths, None)?;
        // Recheck both the pin and the key under the lock. Removing or
        // replacing an unused key leaves the pin snapshot unchanged.
        if let Some(key) = &pin.deploy_key
            && pull::deploy::DeployKey::load(&paths, &pin.repository)?.public_key != key.public_key
        {
            bail!("the deploy key does not match the pinned public key");
        }
        if read_pin_bytes(&paths) != snapshot {
            bail!(
                "{} changed while waiting for the run in progress; run install again",
                paths.pin().display()
            );
        }
        #[cfg(unix)]
        if self.review {
            if paths.checkout().try_exists()?
                || paths.state().try_exists()?
                || !pull::installed_service_files().is_empty()
            {
                bail!("pull state already exists; use mise bootstrap pull install to change it");
            }
            review_install(&pin, &paths, signers.as_ref().map(|(s, _, _)| s.as_str()))?;
        }
        let new_repository = replaces_repository(&paths, &pin, previous.as_ref())?;
        // A skipped apply leaves a null signer in state.json even after
        // restoring verification. Check under the run lock, before writing
        // the signed pin, so an old executable cannot strand that state.
        if !new_repository
            && !skip
            && State::load(&paths)?
                .good_record
                .is_some_and(|r| r.signer.is_none())
        {
            check_install_flag(
                &pin.mise_bin,
                "--skip-signature-verification",
                "a record without a signer",
            )?;
        }
        // the signers file is named by its digest and written first, so
        // replacing the pin switches the repository and its signers at once
        if let Some((content, _, _)) = &signers {
            pull::write_file(&paths.allowed_signers(&pin), content, 0o644)?;
        }
        pull::write_file(
            &paths.pin(),
            format!("# Written by `mise bootstrap pull install`.\n{pin_toml}"),
            0o644,
        )?;
        let after_pin = |result: Result<()>| {
            if self.review {
                result.wrap_err_with(|| review_recovery(&pin, &paths))
            } else {
                result
            }
        };
        after_pin(pull::remove_stale_signers(&paths, &pin))?;
        // only once the new pin is in place: if writing it failed, the old
        // repository keeps its last good commit and its rewind check. If
        // this fails instead, the checkout's origin no longer matches the
        // pin: runs refuse it, and running install again resets it.
        if new_repository {
            info!(
                "bootstrap pull: {} ({}) replaces {}; discarding the checkout and run state",
                pin.repository,
                pin.full_ref(),
                previous
                    .as_ref()
                    .map(|p| format!("{} ({})", p.repository, p.full_ref()))
                    .unwrap_or_default()
            );
            // the state goes first, so whatever is left behind is a checkout
            // whose origin the next install sees is not the pinned one
            after_pin(remove_path(&paths.state()))?;
            // the old repository's record would report a commit this host
            // no longer follows
            after_pin(remove_path(&paths.last_applied()))?;
            after_pin(remove_path(&paths.checkout()))?;
        }
        match &changes {
            Some(changes) if changes.is_empty() => {
                info!("bootstrap pull: the pin is unchanged");
            }
            Some(changes) => {
                for change in changes {
                    info!("bootstrap pull: changed {change}");
                }
            }
            None => {}
        }
        let policy = signers
            .as_ref()
            .map(|(_, _, entries)| format!("with {entries} allowed signer(s)"))
            .unwrap_or_else(|| DISABLED.to_string());
        info!(
            "bootstrap pull: pinned {} ({}) {policy} in {}",
            pin.repository,
            pin.git_ref,
            paths.dir.display()
        );
        // the service's first run must find the lock free, or it would
        // skip its apply until the next interval
        drop(lock);
        if self.no_service {
            miseprintln!(
                "Apply it with `mise bootstrap pull run --dir {}`",
                paths.dir.display()
            );
            return Ok(());
        }
        after_pin(install_service(&pin, &paths))?;
        if self.review {
            miseprintln!(
                "Check on it with {}",
                review_command(&pin, &paths, "status")
            );
        } else {
            miseprintln!("Check on it with `mise bootstrap pull status`");
        }
        Ok(())
    }
}

impl BootstrapPullInstall {
    /// What this install changes in the pin, with each flag resolved as the
    /// pin stores it.
    fn update(&self, signers: Option<&str>) -> Result<PinUpdate> {
        let interval_secs = match &self.interval {
            Some(interval) => Some(
                mise_util::duration::parse_duration(interval)
                    .wrap_err_with(|| format!("--interval {interval:?}"))?
                    .as_secs(),
            ),
            None => None,
        };
        let mise_bin = match &self.mise_bin {
            Some(bin) => Some(
                dunce::canonicalize(bin).wrap_err_with(|| format!("finding {}", bin.display()))?,
            ),
            None => None,
        };
        let env = if self.no_env {
            Some(None)
        } else if self.env.is_empty() {
            None
        } else {
            Some(Some(self.env.clone()))
        };
        let user = if self.no_user {
            Some(None)
        } else {
            self.user.clone().map(Some)
        };
        let self_update = if self.self_update {
            Some(true)
        } else if self.no_self_update {
            Some(false)
        } else {
            None
        };
        let self_update_interval_secs = match &self.self_update_interval {
            Some(value) => Some(
                mise_util::duration::parse_duration(value)
                    .and_then(pull::self_update_interval_secs)
                    .wrap_err_with(|| format!("--self-update-interval {value:?}"))?,
            ),
            None => None,
        };
        Ok(PinUpdate {
            repository: self.repo.as_deref().map(repository).transpose()?,
            git_ref: self.git_ref.clone(),
            env,
            interval_secs,
            mise_bin,
            user,
            self_update,
            self_update_interval_secs,
            allowed_signers_sha256: signers.map(pull::signers_digest).unwrap_or_default(),
            skip_signature_verification: signers.is_none(),
        })
    }
}

/// The pin file's bytes, or `None` when it cannot be read. Compared before
/// and after waiting for a run, it tells whether another install replaced
/// the pin, whether or not this one trusted what it found.
fn read_pin_bytes(paths: &Paths) -> Option<Vec<u8>> {
    std::fs::read(paths.pin()).ok()
}

/// The pin `install` replaces, if there is one. As root, it must be root's
/// alone, like everything a run trusts, because `install` keeps what it
/// says. Only a full signed configuration can replace an unreadable pin.
/// Otherwise we could silently downgrade a previously signed installation.
fn load_previous_pin(paths: &Paths, complete: bool) -> Result<Option<Pin>> {
    match std::fs::symlink_metadata(paths.pin()) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).wrap_err("cannot inspect the existing pin"),
        Ok(_) => {}
    }
    match pull::check_root_owned(paths).and_then(|()| Pin::load(paths)) {
        Ok(pin) => Ok(Some(pin)),
        Err(err) if complete => {
            warn!("bootstrap pull: replacing a pin that cannot be kept: {err:#}");
            Ok(None)
        }
        Err(err) => Err(err.wrap_err(
            "cannot keep the existing pin; pass --repo and --allowed-signers to replace it",
        )),
    }
}

/// The pin values one `install` sets. `None` keeps what the previous pin
/// has, or the default on a first install; `Some(None)` clears an optional
/// value.
#[derive(Debug, Default)]
struct PinUpdate {
    repository: Option<String>,
    git_ref: Option<String>,
    env: Option<Option<Vec<String>>>,
    interval_secs: Option<u64>,
    mise_bin: Option<PathBuf>,
    user: Option<Option<String>>,
    self_update: Option<bool>,
    self_update_interval_secs: Option<u64>,
    skip_signature_verification: bool,
    /// Empty only when verification is explicitly disabled.
    allowed_signers_sha256: String,
}

/// How often a first install fetches.
const DEFAULT_INTERVAL_SECS: u64 = 30 * 60;

impl PinUpdate {
    /// The pin this update makes of `previous`, or of the defaults when there
    /// is none. `current_exe` gives the mise executable a first install pins.
    fn apply(
        self,
        previous: Option<&Pin>,
        current_exe: impl FnOnce() -> Result<PathBuf>,
    ) -> Result<Pin> {
        let mut pin = match previous {
            Some(previous) => previous.clone(),
            None => {
                let Some(repository) = self.repository.clone() else {
                    bail!("pull mode is not set up: pass --repo and --allowed-signers");
                };
                let mise_bin = match &self.mise_bin {
                    Some(bin) => bin.clone(),
                    None => {
                        let bin = current_exe()?;
                        dunce::canonicalize(&bin)
                            .wrap_err_with(|| format!("finding {}", bin.display()))?
                    }
                };
                Pin {
                    repository,
                    git_ref: "main".to_string(),
                    env: None,
                    interval_secs: DEFAULT_INTERVAL_SECS,
                    mise_bin,
                    user: None,
                    self_update: false,
                    self_update_interval_secs: None,
                    allowed_signers_sha256: self.allowed_signers_sha256.clone(),
                    deploy_key: None,
                    skip_signature_verification: self.skip_signature_verification,
                }
            }
        };
        if let Some(repository) = self.repository {
            if pin.repository != repository {
                pin.deploy_key = None;
            }
            pin.repository = repository;
        }
        if let Some(git_ref) = self.git_ref {
            pin.git_ref = git_ref;
        }
        if let Some(env) = self.env {
            pin.env = env;
        }
        if let Some(interval_secs) = self.interval_secs {
            pin.interval_secs = interval_secs;
        }
        if let Some(mise_bin) = self.mise_bin {
            pin.mise_bin = mise_bin;
        }
        if let Some(user) = self.user {
            pin.user = user;
        }
        if let Some(self_update) = self.self_update {
            pin.self_update = self_update;
        }
        // the interval belongs to self-update: given, kept, and gone when
        // self-update is off. The default is left out of the pin, which an
        // older pinned mise, which refuses keys it does not know, can then
        // still read
        pin.self_update_interval_secs = match (pin.self_update, self.self_update_interval_secs) {
            (false, Some(_)) => bail!("--self-update-interval needs --self-update"),
            (false, None) => None,
            (true, Some(secs)) => Some(secs),
            (true, None) => pin.self_update_interval_secs,
        }
        .filter(|secs| *secs != pull::DEFAULT_SELF_UPDATE_INTERVAL.as_secs());
        pin.allowed_signers_sha256 = self.allowed_signers_sha256;
        pin.skip_signature_verification = self.skip_signature_verification;
        Ok(pin)
    }
}

/// Refuses a pin with `self_update_interval_secs` for a pinned mise too old
/// to read it: the pin refuses keys it does not know, so every run of that
/// mise would fail. Asks the pinned mise whether `install` takes
/// `--self-update-interval` rather than comparing versions.
fn check_install_flag(mise_bin: &Path, flag: &str, feature: &str) -> Result<()> {
    let this = std::env::current_exe().and_then(dunce::canonicalize).ok();
    if this.is_some() && dunce::canonicalize(mise_bin).ok() == this {
        return Ok(());
    }
    let output = Command::new(mise_bin)
        .args(["bootstrap", "pull", "install", "--help"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .wrap_err_with(|| format!("running {}", mise_bin.display()))?;
    if !output.status.success() || !String::from_utf8_lossy(&output.stdout).contains(flag) {
        bail!(
            "{} is a mise too old to read {feature}; update it first",
            mise_bin.display()
        );
    }
    Ok(())
}

/// What differs between two pins, one `key: old -> new` line per value,
/// keyed as `pull.toml` names them.
fn pin_changes(old: &Pin, new: &Pin) -> Vec<String> {
    let none = || "(none)".to_string();
    let env = |env: &Option<Vec<String>>| env.as_ref().map(|e| e.join(",")).unwrap_or_else(none);
    let user = |user: &Option<String>| user.clone().unwrap_or_else(none);
    [
        ("repository", old.repository.clone(), new.repository.clone()),
        ("ref", old.git_ref.clone(), new.git_ref.clone()),
        (
            "deploy_key",
            format!("{:?}", old.deploy_key),
            format!("{:?}", new.deploy_key),
        ),
        ("env", env(&old.env), env(&new.env)),
        (
            "interval",
            format_interval(old.interval_secs),
            format_interval(new.interval_secs),
        ),
        (
            "mise_bin",
            old.mise_bin.display().to_string(),
            new.mise_bin.display().to_string(),
        ),
        ("user", user(&old.user), user(&new.user)),
        (
            "self_update",
            old.self_update.to_string(),
            new.self_update.to_string(),
        ),
        (
            "self_update_interval",
            self_update_interval(old),
            self_update_interval(new),
        ),
        (
            "skip_signature_verification",
            old.skip_signature_verification.to_string(),
            new.skip_signature_verification.to_string(),
        ),
        (
            "allowed_signers_sha256",
            old.allowed_signers_sha256.clone(),
            new.allowed_signers_sha256.clone(),
        ),
    ]
    .into_iter()
    .filter(|(_, old, new)| old != new)
    .map(|(key, old, new)| format!("{key}: {old} -> {new}"))
    .collect()
}

fn review_command(pin: &Pin, paths: &Paths, action: &str) -> String {
    format!(
        "sudo {} bootstrap pull {action} --dir {}",
        shell_words::quote(&pin.mise_bin.to_string_lossy()),
        shell_words::quote(&paths.dir.to_string_lossy())
    )
}

fn review_recovery(pin: &Pin, paths: &Paths) -> String {
    let status = review_command(pin, paths, "status");
    let purge = review_command(pin, paths, "uninstall --purge");
    format!(
        "the new pin was written but installation did not finish. Inspect the installation with\n  {status}\nTo discard this installation before retrying setup, delete all pull state in that directory with\n  {purge}"
    )
}

// A preview can execute arbitrary project code. Fetch and verify in a
// disposable checkout before loading anything. The service independently
// verifies the current tip at its first run, including if the ref advanced.
#[cfg(unix)]
fn review_install(pin: &Pin, paths: &Paths, signers: Option<&str>) -> Result<()> {
    let staging = tempfile::tempdir_in(&paths.dir)?;
    let preview = Paths::new(staging.path().to_owned());
    pull::init_checkout(&preview, pin)?;
    let commit = pull::fetch_with_identity(&preview, pin, paths)?;
    if let Some(content) = signers {
        pull::write_file(&preview.allowed_signers(pin), content, 0o600)?;
        match pull::verify(&preview, pin, &commit)? {
            pull::Signature::Good { principal } => miseprintln!(
                "Verified {commit} signed by {}",
                super::review::printable(&principal)
            ),
            _ => {
                bail!("the current commit is not signed by a trusted SSH key; no service installed")
            }
        }
    } else {
        miseprintln!("{DISABLED}. Anyone who can update this ref can run code as root.");
    }
    miseprintln!(
        "Repository   {} ({})",
        pin.repository,
        super::review::printable(&pin.full_ref())
    );
    miseprintln!("Account      {}", pin.user.as_deref().unwrap_or("root"));
    miseprintln!(
        "Environment  {}",
        super::review::printable(
            &pin.env
                .as_ref()
                .map(|names| names.join(", "))
                .unwrap_or_else(|| "host defaults".to_owned())
        )
    );
    miseprintln!("Schedule     every {}", format_interval(pin.interval_secs));
    miseprintln!("Commit       {commit}");
    if !crate::ui::prompt::confirm_on_terminal(
        "Load this commit for preview? This can run code as root.",
        false,
    )?
    .is_yes()
    {
        bail!("preview cancelled");
    }
    pull::check_out(&preview, &commit)?;
    let mut command = Command::new(&pin.mise_bin);
    command.args(["bootstrap", "--dry-run"]);
    preview_environment(&mut command, pin, &preview)?;
    if !command.status()?.success() {
        bail!("preview failed; no service installed");
    }
    if !crate::ui::prompt::confirm_on_terminal(
        "Install automatic updates? This runs bootstrap now and on future updates as root.",
        false,
    )?
    .is_yes()
    {
        bail!("installation cancelled");
    }
    Ok(())
}

/// The self-update interval a pin checks on, which is the default when it
/// records none, for `pin_changes`.
fn self_update_interval(pin: &Pin) -> String {
    if !pin.self_update {
        return "(none)".to_string();
    }
    format_interval(
        pin.self_update_interval_secs
            .unwrap_or(pull::DEFAULT_SELF_UPDATE_INTERVAL.as_secs()),
    )
}

/// An interval in its largest whole unit, as `--interval` takes it.
fn format_interval(secs: u64) -> String {
    if secs > 0 && secs.is_multiple_of(3600) {
        format!("{}h", secs / 3600)
    } else if secs > 0 && secs.is_multiple_of(60) {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

/// Whether installing `pin` discards the checkout and run state: the
/// previous pin named another repository or ref, or what is left from it
/// does not match the pin (the checkout's origin is missing or another URL,
/// or the last good commit came from another repository or ref), so an
/// install that stopped after writing the new pin finishes the reset when
/// run again.
fn replaces_repository(paths: &Paths, pin: &Pin, previous: Option<&Pin>) -> Result<bool> {
    // a new ref need not descend from the old one's last good commit, which
    // every later commit would otherwise have to fast-forward
    if previous.is_some_and(|p| p.repository != pin.repository || p.full_ref() != pin.full_ref()) {
        return Ok(true);
    }
    if State::load(paths)?.good_record.is_some_and(|record| {
        record.repository != pin.repository || record.git_ref != pin.full_ref()
    }) {
        return Ok(true);
    }
    // a missing origin counts too: runs refuse it, and install is how an
    // operator recovers
    Ok(paths.checkout().join(".git").exists()
        && pull::checkout_origin(paths)?.as_deref() != Some(pin.repository.as_str()))
}

/// `--repo` as the pin stores it: a local path becomes absolute, because the
/// service does not run from the directory `install` ran in. URLs and
/// scp-style addresses such as `git@host:repo` stay as given.
fn repository(repo: &str) -> Result<String> {
    let path = Path::new(repo);
    // Git reads `host:path` as scp-style when the colon comes before any slash
    let scp = repo
        .split_once(':')
        .is_some_and(|(host, _)| !host.contains('/'));
    if repo.contains("://") || path.is_absolute() || scp {
        return Ok(repo.to_string());
    }
    let path = if path.exists() {
        dunce::canonicalize(path).wrap_err_with(|| format!("finding {repo}"))?
    } else {
        std::env::current_dir()?.join(path.strip_prefix(".").unwrap_or(path))
    };
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| err!("{} is not valid UTF-8", path.display()))
}

/// Holds the run lock, waiting for a run in progress to finish first, for
/// at most `limit` when one is given.
fn wait_for_runs(paths: &Paths, limit: Option<std::time::Duration>) -> Result<fslock::LockFile> {
    if let Some(lock) = pull::try_lock(paths)? {
        return Ok(lock);
    }
    info!("bootstrap pull: waiting for the run in progress to finish");
    let Some(limit) = limit else {
        return pull::lock(paths);
    };
    let deadline = std::time::Instant::now() + limit;
    loop {
        std::thread::sleep(std::time::Duration::from_millis(500));
        if let Some(lock) = pull::try_lock(paths)? {
            return Ok(lock);
        }
        if std::time::Instant::now() >= deadline {
            if cfg!(windows) {
                bail!(
                    "No scheduled task remains for {}. A pull run is still active after {}s, so the pull files were kept. To finish cleanup, retry the original uninstall command with the same options after the run ends.",
                    paths.dir.display(),
                    limit.as_secs()
                );
            }
            bail!(
                "a pull run has held {} for over {}s; stop it, for example by killing the `mise bootstrap pull run` process, and try again. Nothing was removed",
                paths.lock().display(),
                limit.as_secs()
            );
        }
    }
}

/// How long `uninstall` waits for a run in progress.
const UNINSTALL_WAIT: std::time::Duration = std::time::Duration::from_secs(300);

#[cfg(windows)]
fn check_executable_is_root_owned(bin: &Path) -> Result<()> {
    pull::windows::check_executable(bin).wrap_err_with(|| {
        format!("the pull task runs {} as SYSTEM; run `mise bootstrap pull install` in an administrator terminal to get the commands for a protected copy", bin.display())
    })
}

fn remove_path(path: &Path) -> Result<()> {
    let result = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => Err(err),
    };
    result.wrap_err_with(|| format!("removing {}", path.display()))
}

fn print_service(pin: &Pin, paths: &Paths) -> Result<()> {
    if cfg!(windows) {
        miseprintln!(
            "would register and start scheduled task {} as SYSTEM:\n{}",
            pull::windows_task_name(paths),
            pull::windows_task_xml(pin, paths)?
        );
    } else if cfg!(target_os = "macos") {
        miseprintln!("would write {}:", pull::launchd_plist_path().display());
        miseprintln!(
            "{}",
            String::from_utf8_lossy(&pull::launchd_plist(pin, paths)?)
        );
        miseprintln!(
            "would run: launchctl bootstrap system {}",
            pull::launchd_plist_path().display()
        );
    } else {
        let (service, timer) = pull::systemd_units(pin, paths);
        let (service_path, timer_path) = pull::systemd_unit_paths();
        miseprintln!("would write {}:\n{service}", service_path.display());
        miseprintln!("would write {}:\n{timer}", timer_path.display());
        miseprintln!(
            "would run: systemctl daemon-reload && systemctl enable --now {}.timer",
            pull::SYSTEMD_UNIT
        );
    }
    Ok(())
}

/// How long a command that stops or queries the service may take. A unit
/// can set `TimeoutStopSec=infinity`, so `uninstall` does not leave this to
/// the service manager.
const STOP_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);

/// A service-manager command that finished within [`STOP_DEADLINE`].
struct Finished {
    status: std::process::ExitStatus,
    output: String,
}

/// Runs a service-manager command, killing it after [`STOP_DEADLINE`]. Not
/// finishing in time, or not starting, is an error; a non-zero exit is not.
fn run_bounded(program: &str, args: &[&str]) -> Result<Finished> {
    use std::io::Read;
    debug!("bootstrap pull: {program} {}", args.join(" "));
    // Different service managers use different streams for diagnostics.
    // Drain both while the process runs so a full pipe cannot stall it.
    let (mut output, writer) = std::io::pipe()?;
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(writer.try_clone()?)
        .stderr(writer)
        .spawn()
        .wrap_err_with(|| format!("running {program}"))?;
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = output.read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    });
    let deadline = std::time::Instant::now() + STOP_DEADLINE;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "{program} {} did not finish within {}s",
                args.join(" "),
                STOP_DEADLINE.as_secs()
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    Ok(Finished {
        status,
        output: reader.join().unwrap_or_default(),
    })
}

#[cfg(unix)]
fn run_command(program: &str, args: &[&str]) -> Result<()> {
    debug!("bootstrap pull: {program} {}", args.join(" "));
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .wrap_err_with(|| format!("running {program}"))?;
    if !output.status.success() {
        bail!(
            "{program} {} failed ({}): {}",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// Whether the pull daemon is loaded in launchd's system domain. `print`
/// exits 113 for a service launchd does not have; any other failure leaves
/// the state unknown, which is an error rather than "not loaded".
#[cfg(unix)]
fn launchd_loaded() -> Result<bool> {
    let target = format!("system/{}", pull::LAUNCHD_LABEL);
    let status = run_bounded("launchctl", &["print", &target])?.status;
    match status.code() {
        Some(0) => Ok(true),
        Some(113) => Ok(false),
        _ => bail!("launchctl print {target} failed with {status}"),
    }
}

/// Unloads the pull daemon if it is loaded. `bootout` can exit non-zero,
/// for example with 36 (operation now in progress), for a job it did
/// unload, and the unload can finish just after it returns, so success is
/// the daemon no longer being loaded.
#[cfg(unix)]
fn launchd_bootout() -> Result<()> {
    if !launchd_loaded()? {
        return Ok(());
    }
    let target = format!("system/{}", pull::LAUNCHD_LABEL);
    // a bootout that did not finish in time is a failure whatever launchd
    // reports afterwards
    let finished = run_bounded("launchctl", &["bootout", &target])?;
    for _ in 0..50 {
        if !launchd_loaded()? {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    if !finished.status.success() {
        bail!(
            "launchctl bootout {target} failed ({}): {}",
            finished.status,
            finished.output.trim()
        );
    }
    bail!("{target} is still loaded after launchctl bootout")
}

#[cfg(unix)]
fn install_service(pin: &Pin, paths: &Paths) -> Result<()> {
    if cfg!(target_os = "macos") {
        let plist = pull::launchd_plist_path();
        // a loaded daemon keeps its old definition until it is booted out
        launchd_bootout()?;
        pull::write_file(&plist, pull::launchd_plist(pin, paths)?, 0o644)?;
        run_command(
            "launchctl",
            &["bootstrap", "system", &plist.to_string_lossy()],
        )?;
        info!(
            "bootstrap pull: loaded {} from {}",
            pull::LAUNCHD_LABEL,
            plist.display()
        );
    } else {
        let (service, timer) = pull::systemd_units(pin, paths);
        let (service_path, timer_path) = pull::systemd_unit_paths();
        pull::write_file(&service_path, service, 0o644)?;
        pull::write_file(&timer_path, timer, 0o644)?;
        run_command("systemctl", &["daemon-reload"])?;
        let timer_unit = format!("{}.timer", pull::SYSTEMD_UNIT);
        run_command("systemctl", &["enable", "--now", &timer_unit])?;
        // the timer's first run is a minute after boot, which has passed
        let service_unit = format!("{}.service", pull::SYSTEMD_UNIT);
        run_command("systemctl", &["start", "--no-block", &service_unit])?;
        info!("bootstrap pull: enabled {timer_unit}");
    }
    Ok(())
}

/// Refuses to remove the files of an installed service without root.
#[cfg(unix)]
fn check_may_remove(service_files: &[PathBuf], privileged: bool) -> Result<()> {
    if !service_files.is_empty() && !privileged {
        bail!("removing the pull service needs root: run it with sudo");
    }
    Ok(())
}

impl BootstrapPullUninstall {
    fn run(self) -> Result<()> {
        let paths = paths(self.dir.as_deref())?;
        if let Some(name) = &self.deploy_key {
            let url = pull::deploy::github_url(name)?;
            if !paths.dir.is_dir() {
                bail!("no pull directory in {}", paths.dir.display());
            }
            pull::create_dir(&paths)?;
            let _lock = wait_for_runs(&paths, Some(UNINSTALL_WAIT))?;
            let notice = pull::deploy::DeployKey::remove_unused(&paths, &url)?;
            miseprintln!("Removed the local deploy key. {notice}");
            return Ok(());
        }
        #[cfg(unix)]
        let _service = pull::is_privileged()?.then(lock_service).transpose()?;
        // --purge deletes a whole directory, so it must be one that install
        // wrote, not a mistyped --dir
        if self.purge && paths.dir.exists() && !paths.pin().is_file() {
            bail!(
                "{} has no {}, so it is not a pull directory; nothing was removed",
                paths.dir.display(),
                paths
                    .pin()
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
            );
        }
        #[cfg(windows)]
        windows::uninstall(&paths)?;
        #[cfg(windows)]
        let _lock = Self::wait_for_idle(&paths)?;
        #[cfg(unix)]
        let _lock = Self::uninstall_service(&paths)?;
        if let Ok(pin) = Pin::load(&paths)
            && let Some(key) = pin.deploy_key
            && let Ok(notice) = key.notice(&pin.repository)
        {
            miseprintln!("Removing the service does not revoke GitHub access. {notice}");
        }
        if self.purge && paths.dir.exists() {
            remove_path(&paths.dir)?;
            info!("bootstrap pull: removed {}", paths.dir.display());
        }
        Ok(())
    }

    fn wait_for_idle(paths: &Paths) -> Result<Option<fslock::LockFile>> {
        if paths.dir.is_dir() {
            Ok(Some(wait_for_runs(paths, Some(UNINSTALL_WAIT))?))
        } else {
            Ok(None)
        }
    }

    #[cfg(unix)]
    fn uninstall_service(paths: &Paths) -> Result<Option<fslock::LockFile>> {
        let files = pull::installed_service_files();
        check_may_remove(&files, pull::is_privileged()?)?;
        let mut problems = vec![];
        if cfg!(target_os = "macos")
            && let Err(err) = launchd_bootout()
        {
            warn!("bootstrap pull: {err:#}");
            problems.push(format!("launchctl bootout system/{}", pull::LAUNCHD_LABEL));
        }
        // A unit that systemd reports as not active, such as one whose file
        // a stopped install never wrote, counts as stopped. `is-active`
        // exits 3 for that; any other failure, such as no connection to
        // systemd, leaves the state unknown and keeps the files.
        // A command that did not finish in time is a failure whatever
        // systemd reports afterwards.
        let mut stop = |unit: &str, args: &[&str]| {
            let failure = match run_bounded("systemctl", args) {
                Ok(finished) if finished.status.success() => return,
                Ok(finished) => {
                    let inactive = run_bounded("systemctl", &["is-active", "--quiet", unit])
                        .is_ok_and(|query| query.status.code() == Some(3));
                    if inactive {
                        debug!("bootstrap pull: {unit} is not active");
                        return;
                    }
                    format!(
                        "systemctl {} failed ({}): {}",
                        args.join(" "),
                        finished.status,
                        finished.output.trim()
                    )
                }
                Err(err) => format!("{err:#}"),
            };
            warn!("bootstrap pull: {failure}");
            problems.push(format!("systemctl {}", args.join(" ")));
        };
        let (service_path, timer_path) = pull::systemd_unit_paths();
        let systemd = service_path.exists() || timer_path.exists();
        if systemd {
            let timer_unit = format!("{}.timer", pull::SYSTEMD_UNIT);
            let service_unit = format!("{}.service", pull::SYSTEMD_UNIT);
            stop(&timer_unit, &["disable", "--now", &timer_unit]);
            stop(&service_unit, &["stop", &service_unit]);
        }
        // a service that may still be running keeps its files and its
        // directory, so uninstall can be run again once it stops
        if !problems.is_empty() {
            bail!(
                "stopping the pull service failed, so nothing was removed: {}",
                problems.join("; ")
            );
        }
        // The service is stopped first, which ends a run it started even
        // when that run hangs, and starts no more. A run started by hand
        // still finishes before the files go.
        let lock = Self::wait_for_idle(paths)?;
        for file in &files {
            remove_path(file)?;
            info!("bootstrap pull: removed {}", file.display());
        }
        if systemd && let Err(err) = run_command("systemctl", &["daemon-reload"]) {
            warn!("bootstrap pull: {err:#}");
        }
        if files.is_empty() {
            info!("bootstrap pull: no service is installed");
        }
        Ok(lock)
    }
}

/// How long a run may take. launchd has no limit of its own, and a hung
/// fetch or bootstrap would hold the lock, so every later run would skip.
#[cfg(unix)]
const RUN_LIMIT: std::time::Duration = std::time::Duration::from_secs(4 * 60 * 60);

/// Ends the run once `limit` has passed. It records the timeout in the state
/// and the log, and stops a running bootstrap, which the run then handles
/// like any failed one. If the run still has not finished, it kills the
/// run's process group, which holds the run and the commands it started.
/// The lock goes with the process.
#[cfg(unix)]
fn stop_after(limit: std::time::Duration, paths: &Paths, log: &RunLog, started: u64) {
    use nix::unistd::Pid;
    // a service run leads its own process group. Started from a pipeline or
    // another program, the run starts one, so the timeout stops exactly the
    // run and the commands it started, never the program that started it
    if getpgrp() != getpid()
        && let Err(err) = start_process_group()
    {
        warn!("bootstrap pull: could not start a process group: {err}");
    }
    // without a group of its own, a group kill would reach whatever started
    // the run
    let own_group = getpgrp() == getpid();
    let paths = paths.clone();
    let log = log.file.try_clone().ok().map(|file| RunLog {
        file,
        progress: None,
    });
    std::thread::spawn(move || {
        std::thread::sleep(limit);
        TIMED_OUT.store(true, std::sync::atomic::Ordering::SeqCst);
        let message = timeout_message();
        if let Some(mut log) = log {
            log.line(&message);
        }
        if let Ok(mut state) = State::load(&paths) {
            let now = pull::now_secs();
            state.last_run = Some(RunRecord {
                started_at: pull::rfc3339(started),
                finished_at: pull::rfc3339(now),
                outcome: Outcome::Failed,
                commit: None,
            });
            state.last_error = Some(ErrorRecord {
                at: pull::rfc3339(now),
                outcome: Outcome::Failed,
                commit: None,
                message,
            });
            let _ = state.save(&paths);
        }
        use nix::sys::signal::{Signal, kill, killpg};
        // the bootstrap runs each task in a process group of its own and
        // stops them when it gets SIGTERM, which a group kill cannot do
        let pid = BOOTSTRAP_PID.load(std::sync::atomic::Ordering::SeqCst);
        if pid != 0 {
            let pid = Pid::from_raw(pid as i32);
            if kill(pid, Signal::SIGTERM).is_ok() {
                let deadline = std::time::Instant::now() + BOOTSTRAP_STOP_WAIT;
                // the run's main thread reaps it, so it stops existing
                while kill(pid, None).is_ok() && std::time::Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
                let _ = kill(pid, Signal::SIGKILL);
            }
            // a stopped bootstrap is a failed one: the run checks out the
            // last good commit, starts the backoff, records the timeout and
            // exits, which ends this thread too
            std::thread::sleep(RUN_FINISH_WAIT);
        }
        // the run is stuck, in a fetch or in Git: this record stands, and
        // nothing was checked out that needs restoring
        let _ = if own_group {
            killpg(getpgrp(), Signal::SIGKILL)
        } else {
            kill(getpid(), Signal::SIGKILL)
        };
    });
}

/// The run's process ID.
#[cfg(unix)]
fn getpid() -> nix::unistd::Pid {
    nix::unistd::Pid::from_raw(std::process::id() as i32)
}

/// The run's process group.
#[cfg(unix)]
fn getpgrp() -> nix::unistd::Pid {
    // SAFETY: getpgrp takes no arguments and cannot fail
    nix::unistd::Pid::from_raw(unsafe { nix::libc::getpgrp() })
}

/// Makes the run the leader of a new process group.
#[cfg(unix)]
fn start_process_group() -> std::io::Result<()> {
    // SAFETY: setpgid(0, 0) only changes this process's own group
    if unsafe { nix::libc::setpgid(0, 0) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Set once the run has passed its time limit.
#[cfg(unix)]
static TIMED_OUT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(unix)]
fn timeout_message() -> String {
    format!(
        "the run did not finish within {} hours, so it was stopped",
        RUN_LIMIT.as_secs() / 3600
    )
}

/// The `mise bootstrap` a run started, or 0, for the timeout to stop.
static BOOTSTRAP_PID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// How long the timeout waits for the bootstrap to stop its tasks.
#[cfg(unix)]
const BOOTSTRAP_STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// How long the timeout then lets the run handle the failed bootstrap.
#[cfg(unix)]
const RUN_FINISH_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Set for the `pull run` that continues a run with the mise it installed, to
/// the Unix time that run started. A run that has it does not update mise, so
/// a run is handed over at most once.
const HANDED_OVER_ENV: &str = "__MISE_BOOTSTRAP_PULL_HANDED_OVER";

/// When the run that handed over to this one started, however long ago: one
/// that has used up its time must stop or finish, not start afresh. Nothing
/// that a run starts sees the variable, so it is never left over.
fn handed_over_since(value: Option<&str>) -> Option<u64> {
    value?.parse().ok()
}

/// Takes the run lock, or returns `None` when another run holds it. A run that
/// was handed over waits a moment for the process that started it to let go.
fn lock_run(paths: &Paths, handed_over: bool) -> Result<Option<fslock::LockFile>> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let lock = pull::try_lock(paths)?;
        if lock.is_some() || !handed_over || std::time::Instant::now() >= deadline {
            return Ok(lock);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// How an attempt ended without an error.
enum Attempt {
    Finished(Outcome, String),
    /// The pinned mise was updated to `version` and has yet to apply `commit`.
    HandOver {
        commit: String,
        version: String,
    },
}

/// Writes timestamped lines to `pull.log` and to stderr.
struct RunLog {
    #[cfg(unix)]
    progress: Option<live::Observer>,
    file: std::fs::File,
}

impl RunLog {
    fn line(&mut self, message: &str) {
        let line = format!("{} {message}\n", pull::rfc3339(pull::now_secs()));
        let _ = self.file.write_all(line.as_bytes());
        eprintln!("mise bootstrap pull: {message}");
    }
}

impl BootstrapPullRun {
    fn run(self) -> Result<()> {
        let paths = paths(self.dir.as_deref())?;
        if !paths.pin().exists() {
            // the same error as loading it, before the lock needs the directory
            Pin::load(&paths)?;
        }
        pull::check_root_owned(&paths)?;
        let handed_over = handed_over_since(std::env::var(HANDED_OVER_ENV).ok().as_deref());
        // the lock comes first, so `install` cannot change the pin mid-run
        let mut lock = lock_run(&paths, handed_over.is_some())?;
        if lock.is_none() {
            // the run this one continues has not applied its commit
            if handed_over.is_some() {
                let message = format!(
                    "another process holds {}, so this run could not go on after updating mise; the next run applies the commit",
                    paths.lock().display()
                );
                // only added to: rotating the log or saving the state is for
                // whoever holds the lock
                if let Ok(file) = std::fs::OpenOptions::new().append(true).open(paths.log()) {
                    RunLog {
                        file,
                        #[cfg(unix)]
                        progress: None,
                    }
                    .line(&message);
                }
                bail!("{message}");
            }
            info!("bootstrap pull: another run is in progress");
            return Ok(());
        }
        let pin = Pin::load(&paths)?;
        pin.validate()?;
        #[cfg(windows)]
        if pull::is_privileged()? {
            check_executable_is_root_owned(&pin.mise_bin)?;
        }
        if !pin.skip_signature_verification {
            pull::check_signers_root_owned(&paths, &pin)?;
            pull::load_allowed_signers(&paths, &pin)?;
        }
        let mut log = RunLog {
            file: pull::open_log(&paths)?,
            #[cfg(unix)]
            progress: live::Observer::start(&paths).ok(),
        };
        if pin.skip_signature_verification {
            log.line(DISABLED);
        }
        let mut state = State::load(&paths)?;
        let started = handed_over.unwrap_or_else(pull::now_secs);
        log.line(&format!(
            "run {}: {} {}",
            if handed_over.is_some() {
                concat!("continued by mise ", env!("CARGO_PKG_VERSION"))
            } else {
                "started"
            },
            pin.repository,
            pin.full_ref()
        ));
        #[cfg(unix)]
        if !pull::is_privileged()? {
            log.line(
                "not running as root: parts that need root will try sudo, which fails without a terminal",
            );
        }
        #[cfg(unix)]
        stop_after(
            // the service manager counts both halves of a handed-over run as one
            RUN_LIMIT.saturating_sub(std::time::Duration::from_secs(
                pull::now_secs().saturating_sub(started),
            )),
            &paths,
            &log,
            started,
        );
        let result = match self.attempt(&pin, &paths, &mut state, &mut log, handed_over.is_some()) {
            Ok(Attempt::Finished(outcome, commit)) => Ok((outcome, Some(commit))),
            Ok(Attempt::HandOver { commit, version }) => {
                log.line(&format!("handing this run over to mise {version}"));
                // the new mise reports its own
                #[cfg(unix)]
                {
                    log.progress = None;
                }
                match self.hand_over(&pin, &paths, started, &mut lock) {
                    // the new mise has recorded how the run ended
                    Ok(result) => return result,
                    Err(error) => {
                        state.record_failure(&commit, pin.interval(), pull::now_secs());
                        Err(RunFailure {
                            outcome: Outcome::Failed,
                            commit: Some(commit),
                            error,
                        })
                    }
                }
            }
            Err(failure) => Err(failure),
        };
        let (outcome, commit, error) = match &result {
            Ok((outcome, commit)) => (*outcome, commit.clone(), None),
            Err(failure) => (
                failure.outcome,
                failure.commit.clone(),
                Some(format!("{:#}", failure.error)),
            ),
        };
        // the bootstrap the timeout stopped reports only that it failed
        #[cfg(unix)]
        let error = match error {
            Some(message) if TIMED_OUT.load(std::sync::atomic::Ordering::SeqCst) => {
                Some(format!("{}: {message}", timeout_message()))
            }
            error => error,
        };
        let finished = pull::now_secs();
        state.last_run = Some(RunRecord {
            started_at: pull::rfc3339(started),
            finished_at: pull::rfc3339(finished),
            outcome,
            commit: commit.clone(),
        });
        if let Some(message) = &error {
            state.last_error = Some(ErrorRecord {
                at: pull::rfc3339(finished),
                outcome,
                commit,
                message: pull::truncate_error(message),
            });
            log.line(&format!("{outcome}: {message}"));
        } else {
            log.line(&outcome.to_string());
        }
        state.save(&paths)?;
        match result {
            Ok(_) => Ok(()),
            Err(failure) => Err(failure.error),
        }
    }

    /// Runs the rest of this run with the pinned mise, which this run updated.
    ///
    /// The new mise starts over from `state.json`: it takes the lock, fetches,
    /// and verifies the commit itself. It then applies the commit and writes
    /// the record, so a newer bootstrap never reports to an older pull, which
    /// would drop what it does not know. What is left to do is on disk before
    /// this is called, so the next scheduled run picks it up if this one stops.
    ///
    /// On Unix the new mise replaces this process, which keeps the process the
    /// service manager watches, and this returns only when that failed.
    /// Elsewhere it returns how the new mise exited. `lock` is let go only once
    /// the new mise has started, so the caller can still record a failure.
    fn hand_over(
        &self,
        pin: &Pin,
        paths: &Paths,
        started: u64,
        lock: &mut Option<fslock::LockFile>,
    ) -> Result<Result<()>> {
        let mut command = Command::new(&pin.mise_bin);
        command
            .args(["bootstrap", "pull", "run", "--dir"])
            .arg(&paths.dir)
            // this process is already in that directory, which may be relative
            .env_remove("MISE_CD")
            .env(HANDED_OVER_ENV, started.to_string());
        if self.force {
            command.arg("--force");
        }
        let starting = || format!("starting the updated mise at {}", pin.mise_bin.display());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // `exec` runs no destructors
            crate::http::release_invocation_downloads();
            // the lock's descriptor closes on exec, which releases it
            debug_assert!(lock.is_some());
            Err(command.exec()).wrap_err_with(starting)
        }
        #[cfg(not(unix))]
        {
            let mut child = command.spawn().wrap_err_with(starting)?;
            drop(lock.take());
            let status = child.wait()?;
            Ok(if status.success() {
                Ok(())
            } else {
                Err(crate::request_exit(status.code().unwrap_or(1)))
            })
        }
    }

    fn attempt(
        &self,
        pin: &Pin,
        paths: &Paths,
        state: &mut State,
        log: &mut RunLog,
        handed_over: bool,
    ) -> std::result::Result<Attempt, RunFailure> {
        let fetch_failed = |error| RunFailure {
            outcome: Outcome::FetchFailed,
            commit: None,
            error,
        };
        // recorded like a failed fetch, so a repository that went missing
        // or changed hands shows in `status`
        pull::check_local_repository_root_owned(pin).map_err(fetch_failed)?;
        pull::init_checkout(paths, pin).map_err(fetch_failed)?;
        let origin = pull::checkout_origin(paths).map_err(fetch_failed)?;
        let commit = pull::fetch(paths, pin).map_err(fetch_failed)?;
        let rejected = |error| RunFailure {
            outcome: Outcome::Rejected,
            commit: Some(commit.clone()),
            error,
        };
        let signature = if pin.skip_signature_verification {
            pull::Signature::Skipped
        } else {
            #[cfg(unix)]
            if let Some(progress) = &log.progress {
                progress.set(live::Phase::Verify);
            }
            pull::verify(paths, pin, &commit).map_err(rejected)?
        };
        let relation =
            pull::relation(paths, state.good_commit.as_deref(), &commit).map_err(rejected)?;
        // a slow fetch must not stretch a backoff that ran out meanwhile
        let now = pull::now_secs();
        let decide = |force| {
            pull::decide(&Observed {
                pinned_url: &pin.repository,
                // a checkout without an origin was not made by pull mode
                checkout_origin: Some(origin.as_deref().unwrap_or("")),
                commit: &commit,
                signature: &signature,
                relation,
                state,
                now,
                force,
            })
        };
        let mut decision = decide(self.force);
        // `install` changed the environments since this commit applied: the
        // commit applies again with them, unless that already failed and its
        // retry is not due
        let env_changed = state.good_record.as_ref().is_some_and(|record| {
            record.env != pin.env
                || record.user != pin.user
                || (!pin.skip_signature_verification && record.signer.is_none())
        });
        // A successful apply can leave a busy service on its old definition.
        // Reverify the commit and respect backoff just as for a changed pin.
        if matches!(decision, Decision::UpToDate)
            && (env_changed || !state.pending_restarts.is_empty())
        {
            decision = match state.retry_after {
                Some(until)
                    if until > now && state.failed_commit.as_deref() == Some(commit.as_str()) =>
                {
                    Decision::BackOff { until }
                }
                _ => decide(true),
            };
        }
        // whether to update mise before the apply: a new commit does, an
        // apply after a scheduled update, or in a run handed over, already did
        let mut self_update = pin.self_update && !handed_over;
        // whether the bootstrap runs the pinned executable rather than this
        // one: an update replaces it, and an apply after one must run the mise
        // it installed, on every path: a forced apply, a new commit, or a
        // changed pin too, even if `install` has turned self-update off since
        // the update
        let mut pinned_exe = pin.self_update || state.reapply_pending.is_some();
        // what is left to do is on disk before the new mise starts: a run
        // stopped during it must still leave the re-apply due
        let hand_over = |state: &State, version| {
            state.save(paths).map_err(|error| RunFailure {
                outcome: Outcome::Failed,
                commit: Some(commit.clone()),
                error,
            })?;
            Ok(Attempt::HandOver {
                commit: commit.clone(),
                version,
            })
        };
        let principal = match decision {
            Decision::UpToDate => {
                repair_last_applied(paths, state, &commit).map_err(rejected)?;
                // verified now, as for `--force`: the signers may have changed
                // since the commit applied
                let reapply = decide(true);
                let mut check = state.self_update_check(pin, &commit, pull::now_secs());
                // a run stopped after saving the re-apply but before the
                // update replaced mise left the same mise: check again
                // rather than apply with it and wait a whole interval. A
                // version that cannot be read keeps the re-apply
                if check == SelfUpdateCheck::Reapply
                    && let Some(from) = &state.reapply_from
                    && version_of(&pin.mise_bin).is_ok_and(|now| now == *from)
                {
                    log.line("the last mise update did not replace mise; checking again");
                    state.reapply_pending = None;
                    state.reapply_from = None;
                    state.self_update_checked_at = None;
                    check = state.self_update_check(pin, &commit, pull::now_secs());
                }
                if matches!(check, SelfUpdateCheck::Off | SelfUpdateCheck::NotDue)
                    || (handed_over && check == SelfUpdateCheck::Due)
                {
                    return Ok(Attempt::Finished(Outcome::UpToDate, commit));
                }
                if let SelfUpdateCheck::BackOff { until } = check {
                    log.line(&format!(
                        "updating mise for {commit}, or applying it with the new mise, failed {} time(s); retrying after {}",
                        state.failures,
                        pull::rfc3339(until)
                    ));
                    return Ok(Attempt::Finished(Outcome::BackingOff, commit));
                }
                // the update reads its settings, such as
                // `self_update.minimum_release_age`, from the checkout, so
                // the commit must still verify; and the new mise applies it.
                // One that no longer does, as after the signers changed,
                // backs off like a failed update rather than failing every
                // run until a new commit lands
                let principal = match reapply {
                    Decision::Apply { principal } => principal,
                    Decision::Reject(reason) => {
                        state.record_failure(&commit, pin.interval(), pull::now_secs());
                        return Err(rejected(err!("{commit}: {reason}")));
                    }
                    Decision::UpToDate | Decision::BackOff { .. } => {
                        unreachable!("a forced decision applies or rejects")
                    }
                };
                if check == SelfUpdateCheck::Due {
                    return match update_mise(pin, paths, state, &commit, log, true)? {
                        Some(version) => hand_over(state, version),
                        None => Ok(Attempt::Finished(Outcome::UpToDate, commit)),
                    };
                }
                log.line(&format!(
                    "applying {commit} again with the mise a scheduled update installed"
                ));
                // the new mise applies the current commit again, so config
                // that needs it takes effect without a new commit. That is
                // the pinned executable, even if `install` has turned
                // self-update off since the update
                self_update = false;
                pinned_exe = true;
                principal
            }
            Decision::BackOff { until } => {
                log.line(&format!(
                    "{commit} failed {} time(s); retrying after {}",
                    state.failures,
                    pull::rfc3339(until)
                ));
                return Ok(Attempt::Finished(Outcome::BackingOff, commit));
            }
            Decision::Reject(reason) => return Err(rejected(err!("{commit}: {reason}"))),
            Decision::Apply { principal } => principal,
        };
        if self_update && let Some(version) = update_mise(pin, paths, state, &commit, log, false)? {
            return hand_over(state, version);
        }
        #[cfg(unix)]
        if let Some(progress) = &log.progress {
            progress.set(live::Phase::Apply);
        }
        match &principal {
            Some(name) => log.line(&format!("applying {commit}, signed by {name}")),
            None => log.line(&format!("applying {commit}, signature not checked")),
        }
        let failed = |error: jdx_err::Report| RunFailure {
            outcome: Outcome::Failed,
            commit: Some(commit.clone()),
            error,
        };
        let apply_started = pull::now_secs();
        // after an update, the mise it replaced: the pinned one is already
        // the new mise, including when a failed apply is retried
        let version_before = match &state.reapply_from {
            Some(from) if state.reapply_pending.is_some() => Some(from.clone()),
            _ => bootstrap_mise_version(pin, pinned_exe),
        };
        let run_id = format!("{}-{}", std::process::id(), apply_nanos());
        let mut spawned = false;
        let applied = pull::check_out(paths, &commit).and_then(|()| {
            run_bootstrap(
                pin,
                paths,
                log,
                Bootstrap {
                    pinned_exe,
                    run_id: &run_id,
                    spawned: &mut spawned,
                },
            )
        });
        // a bootstrap that never started did nothing, so the last one that
        // did stays; the setup failure is the run's error
        let mut applied_version = None;
        if spawned {
            let apply = apply_record(
                pin,
                pinned_exe,
                &commit,
                apply_started,
                version_before,
                applied.as_ref().ok().map(|_| run_id.as_str()),
                log,
            );
            applied_version = apply.mise_version.clone();
            state.last_apply = Some(apply);
        }
        let report = match applied {
            Ok(report) => report,
            Err(error) => {
                // counted from when the bootstrap stopped, not from when the run began
                state.record_failure(&commit, pin.interval(), pull::now_secs());
                // the files on disk stay those of the last good commit
                if let Some(good) = state.good_commit.clone()
                    && let Err(err) = pull::check_out(paths, &good)
                {
                    log.line(&format!(
                        "could not restore the checkout to {good}: {err:#}"
                    ));
                }
                return Err(failed(error));
            }
        };
        // An older pinned mise cannot confirm that a pending restart cleared.
        let pending = match report {
            Some(report) => report.pending_after(&state.pending_restarts),
            None => state.pending_restarts.clone(),
        };
        pull::mark_good(paths, &commit).map_err(failed)?;
        if !pending.is_empty() {
            if pending.iter().any(|id| state.pending_restarts.contains(id)) {
                log.line("warning: a service restart is still pending after repeated applies");
            }
            log.line(&format!(
                "pending restarts: {}; the next pull will retry",
                pending.len()
            ));
        }
        state.pending_restarts = pending;
        state.good_commit = Some(commit.clone());
        state.good_at = Some(pull::rfc3339(pull::now_secs()));
        state.failed_commit = None;
        state.failures = 0;
        state.retry_after = None;
        state.last_error = None;
        state.reapply_pending = None;
        state.reapply_from = None;
        let record = last_applied(
            pin,
            &commit,
            principal,
            pull::rfc3339(pull::now_secs()),
            applied_version,
        );
        // kept first, so a run after a failed write can still repair it
        state.good_record = Some(record.clone());
        record.save(paths).map_err(failed)?;
        Ok(Attempt::Finished(Outcome::Applied, commit))
    }
}

fn last_applied(
    pin: &Pin,
    commit: &str,
    signer: Option<String>,
    applied_at: String,
    mise_version: Option<String>,
) -> LastApplied {
    LastApplied {
        format: 2,
        source: "pull".into(),
        repository: pin.repository.clone(),
        git_ref: pin.full_ref(),
        commit: commit.to_string(),
        signer,
        env: pin.env.clone(),
        user: pin.user.clone(),
        applied_at,
        // the mise that applied, which a self-update may have replaced. A
        // pinned executable whose version cannot be read is `unknown`, never
        // this process's version, which did not apply the commit
        mise_version: mise_version.unwrap_or_else(|| "unknown".to_string()),
        hostname: pull::hostname(),
    }
}

/// The version of the mise that runs the bootstrap: this one, or the pinned
/// executable, which may be newer, when the bootstrap runs it. `None` when
/// the pinned executable's version cannot be read, which is never this
/// process's version, since this process did not apply the commit.
fn bootstrap_mise_version(pin: &Pin, pinned_exe: bool) -> Option<String> {
    if !pinned_exe {
        return Some(env!("CARGO_PKG_VERSION").to_string());
    }
    version_of(&pin.mise_bin).ok()
}

/// What `mise --version` reports for `bin`.
pub(super) fn version_of(bin: &Path) -> Result<String> {
    let output = Command::new(bin)
        .arg("--version")
        // this process is already in that directory, which may be relative
        .env_remove("MISE_CD")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .wrap_err_with(|| format!("running {} --version", bin.display()))?;
    match pull::parse_version_output(&String::from_utf8_lossy(&output.stdout)) {
        Some(version) if output.status.success() => Ok(version),
        _ => bail!("{} --version failed with {}", bin.display(), output.status),
    }
}

/// Checks for a new mise release and installs it over the pinned executable:
/// before an apply, or, when `scheduled`, on the pin's self-update interval in
/// a run with nothing new to apply. The update runs from the verified commit's
/// checkout with the pinned environments, so the repository's settings, such
/// as `self_update.minimum_release_age`, apply to it. Returns the new version
/// when mise changed, in which case the new mise takes over the run. A failed
/// update is a failed run, retried with the same backoff as a failed apply.
fn update_mise(
    pin: &Pin,
    paths: &Paths,
    state: &mut State,
    commit: &str,
    log: &mut RunLog,
    scheduled: bool,
) -> std::result::Result<Option<String>, RunFailure> {
    log.line(&format!(
        "checking for a new mise release for {}",
        pin.mise_bin.display()
    ));
    // the commit to apply again should the ref still name it later. A new
    // commit needs no such mark: it applies until it succeeds
    let applied = state
        .good_commit
        .clone()
        .unwrap_or_else(|| commit.to_string());
    let updated = (|| {
        // this commit was verified this run
        pull::check_out(paths, commit)?;
        let before = version_of(&pin.mise_bin)?;
        let mut command = Command::new(&pin.mise_bin);
        command.args(["self-update", "--yes"]);
        if scheduled {
            // only mise: a check must not change plugins or run their hooks
            // outside an apply
            command.arg("--no-plugins");
        }
        // the bootstrap's environment: config that reads the pinned account
        // from it would otherwise not load, and its settings with it
        let path = std::env::var_os("PATH").unwrap_or_else(|| pull::SERVICE_PATH.into());
        bootstrap_environment(&mut command, pin, paths, &path)?;
        // The re-apply is on disk before the update can replace mise: a run
        // stopped after the swap, by a restart or the service stopping,
        // must still leave the commit to apply with the new mise, which a
        // later check would find already up to date. The interval counts
        // from this attempt, however it ends: a failure is retried on the
        // backoff, not because the check stays due
        // Saved from a copy, so a save that fails leaves the run's state as
        // it was rather than claiming a check and a re-apply that never ran.
        let mut pending = state.clone();
        // an earlier update may still wait for its apply
        let waiting = state.reapply_pending.as_ref() == Some(&applied);
        if !waiting {
            pending.reapply_pending = Some(applied.clone());
            pending.reapply_from = Some(before.clone());
        }
        pending.self_update_checked_at = Some(pull::now_secs());
        pending.save(paths)?;
        *state = pending;
        let ran = run_logged(command, paths, log, "mise self-update", &mut false);
        // An update that failed can still have replaced the executable, and
        // one that succeeded may leave a version that cannot be read: unless
        // the executable is known to be unchanged, the commit must apply
        // with it, and that stays due until an apply succeeds.
        let after = version_of(&pin.mise_bin);
        let changed = after.as_ref().map_or(true, |after| *after != before);
        if !changed && !waiting {
            state.reapply_pending = None;
            state.reapply_from = None;
        }
        if let Ok(after) = &after
            && changed
        {
            log.line(&format!("updated mise from {before} to {after}"));
        }
        ran?;
        let after = after?;
        Ok::<_, jdx_err::Report>(changed.then_some(after))
    })();
    // until a new commit applies, the files on disk stay those of the last
    // good one, whoever goes on from here
    if applied != commit
        && let Err(err) = pull::check_out(paths, &applied)
    {
        log.line(&format!(
            "could not restore the checkout to {applied}: {err:#}"
        ));
    }
    match updated {
        Ok(updated) => {
            state.self_update_checked_at = Some(pull::now_secs());
            // an update that failed before is over, whether or not this one
            // changed mise, so an apply with a new mise that fails starts
            // its own count. `reapply_pending` stays: only the apply
            // succeeding clears it. Before an apply, the count is that of
            // the commit's own failures, which the update says nothing about
            if scheduled && state.failed_commit.as_deref() == Some(commit) {
                state.failed_commit = None;
                state.failures = 0;
                state.retry_after = None;
                state.last_error = None;
            }
            Ok(updated)
        }
        Err(error) => {
            state.record_failure(commit, pin.interval(), pull::now_secs());
            Err(RunFailure {
                outcome: Outcome::Failed,
                commit: Some(commit.to_string()),
                error: error.wrap_err("updating mise failed"),
            })
        }
    }
}

/// What the bootstrap a run started did, for `status`: how long it took,
/// which mise ran it and whether a self-update changed that, and, when it
/// finished, the resource counts from the record it wrote. Never its output.
/// `succeeded` is the run ID of a bootstrap that finished, whose record
/// holds the resource counts; `None` for one that failed.
fn apply_record(
    pin: &Pin,
    pinned_exe: bool,
    commit: &str,
    started: u64,
    version_before: Option<String>,
    succeeded: Option<&str>,
    log: &mut RunLog,
) -> ApplyRecord {
    let finished = pull::now_secs();
    let mise_version = if pinned_exe {
        bootstrap_mise_version(pin, pinned_exe)
    } else {
        version_before.clone()
    };
    let mise_updated_from = match (&version_before, &mise_version) {
        (Some(before), Some(after)) if before != after => {
            log.line(&format!("mise self-updated from {before} to {after}"));
            Some(before.clone())
        }
        _ => None,
    };
    // only the record this run's bootstrap wrote: another bootstrap, by hand
    // or from another pull directory, may have finished meanwhile
    let steps = succeeded
        .and_then(crate::system::last_applied::read_for_run)
        .map(|record| record.steps)
        .unwrap_or_default();
    ApplyRecord {
        started_at: pull::rfc3339(started),
        finished_at: pull::rfc3339(finished),
        outcome: if succeeded.is_some() {
            Outcome::Applied
        } else {
            Outcome::Failed
        },
        commit: commit.to_string(),
        mise_version,
        mise_updated_from,
        steps,
    }
}

/// Nanoseconds since the epoch, to tell this run's bootstrap from others.
fn apply_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default()
}

/// Rewrites `last-applied.json` for the commit that is already applied when
/// a crash or a deleted file left it missing or naming another commit. The
/// record kept in the state says what that apply ran with, which the
/// current pin may not, so with none kept nothing is written.
fn repair_last_applied(paths: &Paths, state: &State, commit: &str) -> Result<()> {
    if LastApplied::load(paths).is_some_and(|record| record.commit == commit) {
        return Ok(());
    }
    match &state.good_record {
        Some(record) if record.commit == commit => record.save(paths),
        _ => Ok(()),
    }
}

/// How `run_bootstrap` runs the bootstrap.
struct Bootstrap<'a> {
    /// Run the pinned executable rather than this one.
    pinned_exe: bool,
    run_id: &'a str,
    spawned: &'a mut bool,
}

struct RunFailure {
    outcome: Outcome,
    commit: Option<String>,
    error: jdx_err::Report,
}

/// Runs `mise bootstrap --yes` from the checkout, trusted, with nobody to
/// answer a prompt: stdin is closed and the output goes to the log. As root,
/// steps that need root run directly instead of through sudo.
///
/// With a `user` pinned, the bootstrap acts for that account: it sees the
/// account as `SUDO_USER` and `MISE_BOOTSTRAP_USER`, finds a `sudo` first on
/// `PATH` that keeps them, and applies the account's parts as the account.
///
/// `how` says which executable runs it, the run ID that goes into the record
/// the bootstrap writes, and the flag set once the bootstrap has started.
fn run_bootstrap(
    pin: &Pin,
    paths: &Paths,
    log: &mut RunLog,
    how: Bootstrap<'_>,
) -> Result<Option<super::restart_report::Report>> {
    let Bootstrap {
        pinned_exe,
        run_id,
        spawned,
    } = how;
    // with self-update, the executable the service runs, which is the one
    // that was updated, even when someone runs `pull run` with another mise
    let exe = if pinned_exe {
        pin.mise_bin.clone()
    } else {
        std::env::current_exe()?
    };
    let mut command = Command::new(exe);
    command.args(["bootstrap", "--yes"]);
    let path = std::env::var_os("PATH").unwrap_or_else(|| pull::SERVICE_PATH.into());
    bootstrap_environment(&mut command, pin, paths, &path)?;
    if let Some(name) = &pin.user {
        let user = crate::system::bootstrap_user::BootstrapUser::lookup(name)?;
        log.line(&format!("acting for {name} (uid {})", user.uid));
    }
    command.env(crate::system::last_applied::RUN_ID_ENV, run_id);
    let result = tempfile::tempdir_in(&paths.dir)?;
    command.env(super::restart_report::DIR, result.path());
    #[cfg(unix)]
    if let Some(progress) = &log.progress {
        progress.attach(&mut command);
    }
    run_logged(command, paths, log, "mise bootstrap", spawned)?;
    log.line("bootstrap finished");
    super::restart_report::Report::read(result.path())
}

#[cfg(unix)]
fn preview_environment(command: &mut Command, pin: &Pin, paths: &Paths) -> Result<()> {
    // Start from the launchd or systemd definition. Inheriting the installer's
    // XDG or mise settings can load different config or expose credentials.
    let home = if cfg!(target_os = "macos") {
        "/var/root"
    } else {
        "/root"
    };
    command.env_clear().env("HOME", home);
    bootstrap_environment(command, pin, paths, pull::SERVICE_PATH.as_ref())?;
    limit_config_search(command, paths)
}

fn bootstrap_environment(
    command: &mut Command,
    pin: &Pin,
    paths: &Paths,
    path: &std::ffi::OsStr,
) -> Result<()> {
    let checkout = dunce::canonicalize(paths.checkout())?;
    command
        .env(crate::config::conf_d::PULL, "1")
        .env("PATH", path);
    // whatever the service's environment says, root acts for the pinned
    // account or for itself
    for key in [
        crate::system::bootstrap_user::USER_ENV,
        crate::system::bootstrap_user::AS_USER_ENV,
        "SUDO_USER",
        "SUDO_UID",
        "SUDO_GID",
        "SUDO_COMMAND",
    ] {
        command.env_remove(key);
    }
    if let Some(name) = &pin.user {
        let user = crate::system::bootstrap_user::BootstrapUser::lookup(name)?;
        command.envs(user.sudo_env());
        let bin = pull::write_sudo_shim(paths)?;
        let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(path)))?;
        command.env("PATH", path);
    }
    in_checkout(command, pin, &checkout);
    Ok(())
}

/// Runs `command` from the verified checkout, trusted, with the pinned
/// config environments.
fn in_checkout(command: &mut Command, pin: &Pin, checkout: &Path) {
    command
        .current_dir(checkout)
        .env_remove(HANDED_OVER_ENV)
        .env("MISE_TRUSTED_CONFIG_PATHS", checkout);
    match &pin.env {
        Some(env) => command.env("MISE_ENV", env.join(",")),
        None => command.env_remove("MISE_ENV"),
    };
}

fn limit_config_search(command: &mut Command, paths: &Paths) -> Result<()> {
    // config search walks up from the canonical checkout, so the ceiling must
    // be canonical too: macOS's /var is a link to /private/var
    let ceiling = dunce::canonicalize(&paths.dir)?;
    if command.get_current_dir().is_none() {
        command.current_dir(&ceiling);
    }
    command
        .env("MISE_CEILING_PATHS", &ceiling)
        .env_remove("MISE_CD")
        .env_remove("MISE_PROFILE")
        .env_remove("MISE_ENVIRONMENT");
    Ok(())
}

/// Runs a mise command for the run with nobody to answer a prompt: stdin is
/// closed, the output goes to the log, and config search stops at the pull
/// directory. The run's timeout stops it like the bootstrap. `spawned` is set
/// once the command has started.
fn run_logged(
    mut command: Command,
    paths: &Paths,
    log: &RunLog,
    what: &str,
    spawned: &mut bool,
) -> Result<()> {
    limit_config_search(&mut command, paths)?;
    command
        .stdin(Stdio::null())
        .stdout(log.file.try_clone()?)
        .stderr(log.file.try_clone()?)
        .env("MISE_YES", "1");
    let mut child = command
        .spawn()
        .wrap_err_with(|| format!("running {what}"))?;
    *spawned = true;
    BOOTSTRAP_PID.store(child.id(), std::sync::atomic::Ordering::SeqCst);
    let status = child.wait().wrap_err_with(|| format!("running {what}"));
    BOOTSTRAP_PID.store(0, std::sync::atomic::Ordering::SeqCst);
    let status = status?;
    // a task that handled the timeout's SIGTERM may have stopped early and
    // still exited zero: the commit did not apply, so a later run retries it
    #[cfg(unix)]
    if TIMED_OUT.load(std::sync::atomic::Ordering::SeqCst) {
        bail!("{what} was stopped before it finished ({status})");
    }
    if !status.success() {
        bail!(
            "{what} failed with {status}; its output is in {}",
            paths.log().display()
        );
    }
    Ok(())
}

impl BootstrapPullStatus {
    fn run(self) -> Result<()> {
        let paths = paths(self.dir.as_deref())?;
        let pin = Pin::load(&paths)?;
        pin.validate()?;
        let state = State::load(&paths)?;
        let last_applied = std::fs::read_to_string(paths.last_applied())
            .ok()
            .and_then(|s| serde_json::from_str::<LastApplied>(&s).ok());
        #[cfg(windows)]
        let service = windows::installed(&paths)?;
        #[cfg(not(windows))]
        let service = pull::installed_service_files();
        let progress = live::Progress::read(&paths);
        if self.json {
            miseprintln!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "dir": paths.dir,
                    "pin": pin,
                    "signature_verification": !pin.skip_signature_verification,
                    "state": state,
                    "last_applied": last_applied,
                    "service": service,
                    "progress": progress,
                }))?
            );
            return Ok(());
        }
        let none = || "none".to_string();
        if let Some(progress) = progress {
            miseprintln!("progress:    {}", progress.describe());
        }
        miseprintln!("repository:  {} ({})", pin.repository, pin.full_ref());
        if let Some(key) = &pin.deploy_key {
            miseprintln!("{}", key.notice(&pin.repository)?);
        }
        miseprintln!(
            "{}",
            if pin.skip_signature_verification {
                DISABLED
            } else {
                "Commit signature verification required"
            }
        );
        if let Some(env) = &pin.env {
            miseprintln!("environment: {}", env.join(","));
        }
        if let Some(user) = &pin.user {
            miseprintln!("user:        {user}");
        }
        if pin.self_update {
            miseprintln!(
                "self-update: {}{}",
                match pin.self_update_interval() {
                    // friendly units, such as `24h`
                    Some(every) => format!(
                        "with each apply, and every {:#}",
                        jiff::SignedDuration::try_from(every).unwrap_or(jiff::SignedDuration::MAX)
                    ),
                    None => "with each apply".to_string(),
                },
                state
                    .self_update_checked_at
                    .map(|at| format!("; last checked at {}", pull::rfc3339(at)))
                    .unwrap_or_default()
            );
        }
        miseprintln!(
            "interval:    {}",
            mise_util::time::format_duration(pin.interval())
        );
        miseprintln!(
            "service:     {}",
            if service.is_empty() {
                "not installed".to_string()
            } else {
                service
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        );
        miseprintln!(
            "applied:     {}",
            match (&state.good_commit, &state.good_at) {
                (Some(commit), Some(at)) => format!(
                    "{commit} at {at}{}",
                    last_applied
                        .as_ref()
                        .filter(|r| &r.commit == commit)
                        .map(|r| r
                            .signer
                            .as_ref()
                            .map(|s| format!(", signed by {s}"))
                            .unwrap_or_else(|| ", signature not checked".to_string()))
                        .unwrap_or_default()
                ),
                (Some(commit), None) => commit.clone(),
                _ => none(),
            }
        );
        miseprintln!(
            "last run:    {}",
            state
                .last_run
                .as_ref()
                .map(|r| format!(
                    "{} at {}{}",
                    r.outcome,
                    r.finished_at,
                    r.commit
                        .as_ref()
                        .map(|c| format!(" ({c})"))
                        .unwrap_or_default()
                ))
                .unwrap_or_else(none)
        );
        if !state.pending_restarts.is_empty() {
            miseprintln!(
                "pending restarts: {} (retry on next pull)",
                state.pending_restarts.len()
            );
        }
        if let Some(apply) = &state.last_apply {
            miseprintln!("last apply:  {}", apply.describe());
            if let Some(steps) = apply.describe_steps() {
                miseprintln!("changes:     {steps}");
            }
        }
        if let (Some(commit), Some(until)) = (&state.failed_commit, state.retry_after) {
            miseprintln!(
                "retry:       {commit} failed {} time(s); next try after {}",
                state.failures,
                pull::rfc3339(until)
            );
        }
        miseprintln!(
            "last error:  {}",
            state
                .last_error
                .as_ref()
                .map(|e| format!("{} at {}: {}", e.outcome, e.at, e.message))
                .unwrap_or_else(none)
        );
        miseprintln!("log:         {}", paths.log().display());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn uninstall_timeout_reports_that_scheduling_has_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().to_path_buf());
        let _running = pull::lock(&paths).unwrap();
        let Err(error) = wait_for_runs(&paths, Some(std::time::Duration::ZERO)) else {
            panic!("the active run still holds the lock");
        };
        let message = error.to_string();
        assert!(message.contains("No scheduled task remains"));
        assert!(message.contains("files were kept"));
        assert!(message.contains("same options"));
        assert!(!message.contains("--purge"));
    }

    #[cfg(unix)]
    #[test]
    fn removing_an_installed_service_needs_root() {
        let installed = [PathBuf::from("/service")];
        let error = check_may_remove(&installed, false).unwrap_err();
        assert!(error.to_string().contains("needs root"));
        assert!(check_may_remove(&installed, true).is_ok());
        assert!(check_may_remove(&[], false).is_ok());
    }

    #[test]
    fn a_handed_over_run_keeps_its_start() {
        assert_eq!(handed_over_since(None), None);
        assert_eq!(handed_over_since(Some("")), None);
        // also one that is long out of time, which must not update mise again
        assert_eq!(handed_over_since(Some("1")), Some(1));
        assert_eq!(handed_over_since(Some("1799999000")), Some(1_799_999_000));
    }

    #[test]
    fn service_failure_keeps_both_output_streams() {
        #[cfg(windows)]
        let result = run_bounded(
            "cmd.exe",
            &["/d", "/c", "echo first & echo second 1>&2 & exit /b 1"],
        );
        #[cfg(unix)]
        let result = run_bounded("sh", &["-c", "echo first; echo second >&2; exit 1"]);
        let finished = result.unwrap();
        assert!(!finished.status.success());
        assert!(finished.output.contains("first"));
        assert!(finished.output.contains("second"));
    }

    #[test]
    fn review_recovery_targets_the_selected_directory() {
        let paths = Paths::new("/srv/pull config".into());
        let mut pin = pinned();
        pin.mise_bin = "/opt/mise tools/mise".into();
        let message = review_recovery(&pin, &paths);
        assert_eq!(
            message
                .matches("sudo '/opt/mise tools/mise' bootstrap")
                .count(),
            2
        );
        assert!(message.contains("pull status --dir '/srv/pull config'"));
        assert!(message.contains("pull uninstall --purge --dir '/srv/pull config'"));
    }

    #[cfg(unix)]
    #[test]
    fn preview_and_service_stay_in_the_verified_checkout() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths::new(dir.path().to_owned());
        std::fs::create_dir(paths.checkout())?;
        let mut command = Command::new("mise");
        let mut pin = pinned();
        pin.user = None;
        command
            .env("HOME", "/installer")
            .env("XDG_CONFIG_HOME", "/installer/xdg")
            .env("MISE_CONFIG_DIR", "/installer/mise")
            .env("MISE_ENV", "installer");
        preview_environment(&mut command, &pin, &paths)?;
        let env = command
            .get_envs()
            .collect::<std::collections::HashMap<_, _>>();
        use std::ffi::OsStr;
        assert_eq!(
            env[OsStr::new("PATH")],
            Some(OsStr::new(pull::SERVICE_PATH))
        );
        assert_eq!(
            command.get_current_dir(),
            Some(dunce::canonicalize(paths.checkout())?.as_path())
        );
        assert_eq!(
            env[OsStr::new("MISE_CEILING_PATHS")],
            Some(dunce::canonicalize(dir.path())?.as_os_str())
        );
        #[cfg(target_os = "macos")]
        let home = "/var/root";
        #[cfg(not(target_os = "macos"))]
        let home = "/root";
        assert_eq!(env[OsStr::new("HOME")], Some(OsStr::new(home)));
        assert_eq!(env[OsStr::new("MISE_ENV")], Some(OsStr::new("mac-ci")));
        for name in [
            "MISE_CD",
            "MISE_PROFILE",
            "MISE_ENVIRONMENT",
            "XDG_CONFIG_HOME",
            "MISE_CONFIG_DIR",
        ] {
            assert_eq!(env.get(OsStr::new(name)).copied().flatten(), None);
        }
        Ok(())
    }

    fn pinned() -> Pin {
        Pin {
            repository: "git@github.com:example/fleet.git".to_string(),
            git_ref: "main".to_string(),
            env: Some(vec!["mac-ci".to_string()]),
            interval_secs: 1800,
            mise_bin: PathBuf::from("/usr/local/libexec/mise"),
            user: Some("admin".to_string()),
            self_update: false,
            self_update_interval_secs: None,
            deploy_key: None,
            skip_signature_verification: false,
            allowed_signers_sha256: "a".repeat(64),
        }
    }

    fn update() -> PinUpdate {
        PinUpdate {
            allowed_signers_sha256: "a".repeat(64),
            ..Default::default()
        }
    }

    fn no_exe() -> Result<PathBuf> {
        panic!("only a first install without --mise-bin pins the running executable")
    }

    #[test]
    fn reinstall_keeps_what_is_not_given() {
        let previous = pinned();
        let pin = PinUpdate {
            self_update: Some(true),
            ..update()
        }
        .apply(Some(&previous), no_exe)
        .unwrap();
        assert_eq!(
            pin,
            Pin {
                self_update: true,
                // the default is left out, for an older pinned mise
                self_update_interval_secs: None,
                ..pinned()
            }
        );
        assert_eq!(
            pin_changes(&previous, &pin),
            [
                "self_update: false -> true",
                "self_update_interval: (none) -> 24h"
            ]
        );
        assert!(pin_changes(&previous, &previous).is_empty());
    }

    #[test]
    fn the_self_update_interval_follows_self_update() {
        let previous = Pin {
            self_update: true,
            self_update_interval_secs: Some(43200),
            ..pinned()
        };
        // kept when not given
        let kept = update().apply(Some(&previous), no_exe).unwrap();
        assert_eq!(kept.self_update_interval_secs, Some(43200));
        // replaced when given, with self-update already on
        let set = PinUpdate {
            self_update_interval_secs: Some(0),
            ..update()
        }
        .apply(Some(&previous), no_exe)
        .unwrap();
        assert_eq!(set.self_update_interval_secs, Some(0));
        // gone with self-update
        let off = PinUpdate {
            self_update: Some(false),
            ..update()
        }
        .apply(Some(&previous), no_exe)
        .unwrap();
        assert_eq!(off.self_update_interval_secs, None);
        // and refused without it
        let err = PinUpdate {
            self_update_interval_secs: Some(3600),
            ..update()
        }
        .apply(Some(&pinned()), no_exe)
        .unwrap_err();
        assert!(err.to_string().contains("--self-update"), "{err}");
        // the default is never written, given or not, so a pin an older
        // mise can read stays readable
        let old = Pin {
            self_update: true,
            ..pinned()
        };
        assert_eq!(
            update()
                .apply(Some(&old), no_exe)
                .unwrap()
                .self_update_interval_secs,
            None
        );
        let default = PinUpdate {
            self_update_interval_secs: Some(pull::DEFAULT_SELF_UPDATE_INTERVAL.as_secs()),
            ..update()
        }
        .apply(Some(&previous), no_exe)
        .unwrap();
        assert_eq!(default.self_update_interval_secs, None);
        assert_eq!(
            pin_changes(&previous, &default),
            ["self_update_interval: 12h -> 24h"]
        );
    }

    #[test]
    fn reinstall_clears_optional_values() {
        let previous = Pin {
            self_update: true,
            ..pinned()
        };
        let pin = PinUpdate {
            env: Some(None),
            user: Some(None),
            self_update: Some(false),
            ..update()
        }
        .apply(Some(&previous), no_exe)
        .unwrap();
        assert_eq!(pin.env, None);
        assert_eq!(pin.user, None);
        assert!(!pin.self_update);
        assert_eq!(
            pin_changes(&previous, &pin),
            [
                "env: mac-ci -> (none)",
                "user: admin -> (none)",
                "self_update: true -> false",
                "self_update_interval: 24h -> (none)"
            ]
        );
    }

    #[test]
    fn reinstall_replaces_given_values() {
        let previous = pinned();
        let pin = PinUpdate {
            git_ref: Some("refs/tags/live".to_string()),
            env: Some(Some(vec!["a".to_string(), "b".to_string()])),
            interval_secs: Some(3600),
            user: Some(Some("ci".to_string())),
            allowed_signers_sha256: "b".repeat(64),
            ..update()
        }
        .apply(Some(&previous), no_exe)
        .unwrap();
        assert_eq!(pin.repository, previous.repository);
        assert_eq!(pin.mise_bin, previous.mise_bin);
        assert_eq!(
            pin_changes(&previous, &pin),
            [
                "ref: main -> refs/tags/live".to_string(),
                "env: mac-ci -> a,b".to_string(),
                "interval: 30m -> 1h".to_string(),
                "user: admin -> ci".to_string(),
                format!(
                    "allowed_signers_sha256: {} -> {}",
                    "a".repeat(64),
                    "b".repeat(64)
                ),
            ]
        );
    }

    #[test]
    fn first_install_uses_the_defaults() {
        let pin = PinUpdate {
            repository: Some("https://example.com/fleet.git".to_string()),
            mise_bin: Some(PathBuf::from("/usr/local/libexec/mise")),
            ..update()
        }
        .apply(None, no_exe)
        .unwrap();
        assert_eq!(pin.git_ref, "main");
        assert_eq!(pin.interval_secs, DEFAULT_INTERVAL_SECS);
        assert_eq!(pin.env, None);
        assert_eq!(pin.user, None);
        assert!(!pin.self_update);
        // a first install needs a repository
        let err = update().apply(None, no_exe).unwrap_err();
        assert!(err.to_string().contains("--repo"), "{err}");
    }

    #[test]
    fn pins_from_older_versions_are_kept() {
        // written before `user` and `self_update` existed
        let pin: Pin = toml::from_str(&format!(
            "repository = \"https://example.com/fleet.git\"\nref = \"main\"\ninterval_secs = 1800\nmise_bin = \"/usr/local/libexec/mise\"\nallowed_signers_sha256 = \"{}\"\n",
            "a".repeat(64)
        ))
        .unwrap();
        assert_eq!(update().apply(Some(&pin), no_exe).unwrap(), pin);
    }

    #[test]
    fn a_replaced_pin_that_was_not_kept_is_not_a_concurrent_change() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().to_path_buf());
        assert_eq!(read_pin_bytes(&paths), None);
        // a pin install does not keep, as root's check refuses an untrusted
        // one: replacing it must not look like another install's change
        std::fs::write(paths.pin(), "not a pin").unwrap();
        let snapshot = read_pin_bytes(&paths);
        assert_eq!(load_previous_pin(&paths, true).unwrap(), None);
        assert!(load_previous_pin(&paths, false).is_err());
        assert_eq!(read_pin_bytes(&paths), snapshot);
        // another install writing the pin meanwhile is
        std::fs::write(paths.pin(), "repository = \"elsewhere\"").unwrap();
        assert_ne!(read_pin_bytes(&paths), snapshot);
    }

    #[test]
    fn intervals_print_in_whole_units() {
        assert_eq!(format_interval(1800), "30m");
        assert_eq!(format_interval(7200), "2h");
        assert_eq!(format_interval(90), "90s");
    }
}
