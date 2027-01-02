//! `mise bootstrap remote`: bootstrap other machines over SSH.

use std::sync::Arc;

use jdx_err::{Result, WrapErr, bail};

use super::parts::{BootstrapPartArg, bootstrap_part_name, warn_legacy_part_aliases};
use super::source::parse_repository_source;
use super::{bootstrap_hooks_enabled, no_dry_run};

use crate::config::Config;
use crate::system;
use crate::ui::table::MiseTable;

/// Bootstrap one or more machines over SSH
///
/// Packs a local project directory, copies it to each target, stages mise
/// there, and runs `mise bootstrap`. The directory is `--source`. Without it,
/// an inventory host uses its own `source`, then the one in
/// `[bootstrap.remote]`, then the current directory; a `--host` target uses
/// the current directory. Pick targets by name, `--tag`, or `--all` from
/// `[bootstrap.remote.hosts]`, or give any SSH destination with `--host`.
///
/// Targets need a POSIX shell plus `tar`, `mktemp`, `cksum`, and `uname`;
/// Windows targets are not supported. `--dry-run` still connects, uploads, and
/// inspects each target, but changes nothing there. With `--adopt`, each target
/// adopts the repository as `mise bootstrap --adopt` does, instead of receiving
/// a project directory.
///
/// The `--github-relay-*` flags let targets read private GitHub repositories
/// through this machine's credentials for the length of the run, without
/// copying a token to them. See https://mise.jdx.dev/bootstrap/github-relay.html.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise bootstrap remote --host devbox --dry-run",
        help = "Preview a run on a host that is not in the inventory"
    ),
    example("mise bootstrap remote cache", help = "Bootstrap one inventory host"),
    example(
        "mise bootstrap remote --tag canary --yes",
        help = "Bootstrap every inventory host tagged canary, without prompts"
    ),
    example(
        "mise bootstrap remote --all --fail-fast",
        help = "Bootstrap every inventory host and stop at the first failure"
    ),
    example(
        "mise bootstrap remote --tag ci --ask-sudo-password --parallel 4 --max-failures 2",
        help = "Ask each host's sudo password up front, then run four hosts at a time"
    ),
    example(
        "mise bootstrap remote web1 --initial-user root",
        help = "First run on a host that has only root: create the inventory user, then run as it"
    ),
    example(
        "mise bootstrap remote --host ubuntu@cache.example.com -i ~/.ssh/mise-cache --install-mise",
        help = "Leave mise installed on the host after the run"
    ),
    example(
        "mise bootstrap remote --host devbox --github-relay-read-only --github-relay-repo example/setup",
        help = "Let the host read one private GitHub repository during the run"
    )
)]
pub(super) struct BootstrapRemote {
    #[usage(subcommand)]
    command: Option<BootstrapRemoteCommands>,

    /// Adopt global configuration or shared dotfile history on each target
    #[usage(long, value_name = "GIT_URL|OWNER/REPO", conflicts = ["source", "copy_link", "copy_links", "exclude"])]
    adopt: Option<String>,

    /// Inventory host names from `[bootstrap.remote.hosts]`
    #[usage(value_name = "TARGET")]
    targets: Vec<String>,

    /// Select every inventory host
    #[usage(long)]
    all: bool,

    /// Ask for each target's sudo password once, before anything changes there
    ///
    /// mise checks each target's sudo first. For a target whose sudo needs a
    /// password, it asks here, one target at a time, checks the password on
    /// the target, and then answers every sudo of that target's run with it:
    /// hooks, steps, and task commands. Targets whose sudo needs no password
    /// are not asked. See https://mise.jdx.dev/bootstrap/remote-fleet.html#sudo.
    #[usage(long, conflicts = "sudo_askpass")]
    ask_sudo_password: bool,

    /// Shell command, run on each target, that installs mise and puts it on PATH
    #[usage(
        long,
        value_name = "COMMAND",
        conflicts = ["mise_bin", "remote_mise", "install_mise"]
    )]
    bootstrap_command: Option<String>,

    /// SSH connection timeout in seconds (default: 10)
    #[usage(long, value_name = "SECONDS")]
    connect_timeout: Option<u16>,

    /// Copy the target of this source-relative symbolic link instead of the link; repeat for more
    #[usage(long, value_name = "PATH", value_hint = usage_rs::ValueHint::AnyPath)]
    copy_link: Vec<std::path::PathBuf>,

    /// Copy the targets of every symbolic link in the source instead of the links
    #[usage(long)]
    copy_links: bool,

    /// Another pattern to leave out of the archive; repeat for more
    #[usage(long, value_name = "PATTERN")]
    exclude: Vec<String>,

    /// Stop after the first failed target (the same as `--max-failures 1`)
    #[usage(long, conflicts = "max_failures")]
    fail_fast: bool,

    /// Replace files on each target that conflict with whole-file dotfile entries, keeping backups if their mise makes them
    #[usage(long)]
    force_dotfiles: bool,

    /// Skip `restart_when` checks on each target: restart services that need it without waiting
    #[usage(long)]
    force_restart: bool,

    /// SSH destination that is not in the inventory (`[user@]host`); repeat for more
    #[usage(long, value_name = "[USER@]HOST")]
    host: Vec<String>,

    /// SSH identity file, overriding the inventory and SSH config
    #[usage(long, short = 'i', value_name = "PATH", value_hint = usage_rs::ValueHint::FilePath)]
    identity_file: Option<std::path::PathBuf>,

    /// Show what would change on each target without changing it
    ///
    /// It still connects to each target, uploads the project, stages mise, and
    /// inspects the target.
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Account to create the host's inventory user with, on a host that has only root
    ///
    /// For a host whose installer left only root (or an account with
    /// passwordless sudo). mise first connects as this account and applies
    /// only `[bootstrap.users]`, `[bootstrap.groups]` and
    /// `[bootstrap.ssh.authorized_keys]`. It then checks, over a new
    /// connection, that the host's own user can log in and sudo without a
    /// password, granting it sudo for the run in
    /// `/etc/sudoers.d/mise-first-run` if it cannot. Only then does it run the
    /// whole bootstrap as that user, and it removes the grant afterwards. If a
    /// check fails, the run stops and this account can still log in. When
    /// the host's own user can already log in and sudo, this does nothing. A
    /// grant a run could not remove is removed by the next `mise bootstrap`
    /// on the host. See
    /// https://mise.jdx.dev/bootstrap/remote-provisioning.html#hosts-that-start-with-only-root.
    #[usage(
        long,
        value_name = "USER",
        conflicts = ["adopt", "ask_sudo_password", "sudo_askpass"]
    )]
    initial_user: Option<String>,

    /// Install the provisioned mise on each host instead of only staging it
    ///
    /// Defaults to `~/.local/bin/mise`; pass `--install-mise=<PATH>` for another
    /// path.
    #[usage(
        long,
        value_name = "PATH",
        num_args = 0..=1,
        require_equals = true,
        default_missing = "~/.local/bin/mise",
        conflicts = ["remote_mise", "bootstrap_command", "no_install_mise"]
    )]
    install_mise: Option<String>,

    /// Keep the remote staging directory for debugging
    #[usage(long)]
    keep_staging: bool,

    /// Start no more targets once this many have failed
    ///
    /// Targets already running finish. Without it, every selected target runs
    /// whatever happens to the others. A failed sudo check before the run
    /// (`--ask-sudo-password`, `--sudo-askpass`) counts too; once those reach
    /// the limit, the targets that passed their check before then still run,
    /// and no more start after the first of them fails.
    #[usage(long, value_name = "N")]
    max_failures: Option<usize>,

    /// Upload this local mise executable, for platforms without an official release binary
    #[usage(
        long,
        value_name = "PATH",
        value_hint = usage_rs::ValueHint::FilePath,
        conflicts = ["remote_mise", "bootstrap_command"]
    )]
    mise_bin: Option<std::path::PathBuf>,

    /// Do not install mise on the host, even when the selected hosts configure it
    #[usage(long)]
    no_install_mise: bool,

    /// Run only these parts on each target
    ///
    /// Repeat the flag or separate parts with commas. Cannot be combined with
    /// `--skip`.
    #[usage(
        long,
        value_enum,
        value_name = "PART",
        delimiter = ',',
        conflicts = "skip"
    )]
    only: Vec<BootstrapPartArg>,

    /// Run up to this many targets at the same time (default: 1)
    ///
    /// Targets start in inventory order. With more than one target, each output
    /// line starts with the target's name.
    #[usage(long, value_name = "N")]
    parallel: Option<usize>,

    /// Apply in batches and stop at the first batch with a failure or an unhealthy target
    ///
    /// The default when `[bootstrap.remote.rollout]` is configured. Each
    /// target's health check must pass before the next batch starts. See
    /// https://mise.jdx.dev/bootstrap/remote-fleet.html#rolling-apply.
    #[usage(long, conflicts = ["no_rolling", "parallel", "max_failures", "fail_fast"])]
    rolling: bool,

    /// Turn off the rolling apply that `[bootstrap.remote.rollout]` configures
    ///
    /// Targets then run as without the table: one at a time, or as
    /// `--parallel` and `--max-failures` say.
    #[usage(long)]
    no_rolling: bool,

    /// Targets applied at the same time in each batch of a rolling apply (default: 1)
    #[usage(long, value_name = "N", conflicts = ["no_rolling", "parallel", "max_failures", "fail_fast"])]
    batch_size: Option<usize>,

    /// Health check command run here after each target's apply, in a rolling apply
    ///
    /// It runs with `sh -c` (`cmd /C` on Windows, which reads the variables as
    /// `%MISE_REMOTE_HOST%`), with `MISE_REMOTE_HOST` (the target's name) and
    /// `MISE_REMOTE_DESTINATION` (its `[user@]host`) set, and replaces every
    /// configured health check.
    #[usage(long, value_name = "COMMAND", conflicts = ["no_rolling", "parallel", "max_failures", "fail_fast", "health_check_host"])]
    health_check_local: Option<String>,

    /// Health check command run on each target over SSH after its apply, in a rolling apply
    #[usage(long, value_name = "COMMAND", conflicts = ["no_rolling", "parallel", "max_failures", "fail_fast"])]
    health_check_host: Option<String>,

    /// How long to retry a failing health check, such as `10m` (default: `5m`)
    #[usage(long, value_name = "DURATION", conflicts = ["no_rolling", "parallel", "max_failures", "fail_fast"])]
    health_check_timeout: Option<String>,

    /// Time between health check attempts, such as `15s` (default: `10s`)
    #[usage(long, value_name = "DURATION", conflicts = ["no_rolling", "parallel", "max_failures", "fail_fast"])]
    health_check_interval: Option<String>,

    /// SSH port, overriding the inventory and SSH config
    #[usage(long)]
    port: Option<u16>,

    /// Prompt securely for missing secret inputs on the remote host
    #[usage(long)]
    prompt_secrets: bool,

    /// Config environments to load on each target; repeat or separate with commas (for example, ci,dotfiles)
    #[usage(long, value_name = "ENV", delimiter = ',')]
    remote_env: Option<Vec<String>>,

    /// Existing mise executable name or path; relative paths use the staged project
    #[usage(
        long,
        value_name = "COMMAND",
        conflicts = ["mise_bin", "bootstrap_command", "install_mise"]
    )]
    remote_mise: Option<String>,

    /// Skip these parts on each target
    ///
    /// Repeat the flag or separate parts with commas. Cannot be combined with
    /// `--only`.
    #[usage(long, value_enum, value_name = "PART", delimiter = ',')]
    skip: Vec<BootstrapPartArg>,

    /// Local directory to archive and send to each target
    #[usage(long, value_name = "DIR", value_hint = usage_rs::ValueHint::DirPath)]
    source: Option<std::path::PathBuf>,

    /// OpenSSH client config file to read instead of `~/.ssh/config`, overriding the inventory
    ///
    /// Passed to OpenSSH with `-F`, which also leaves out the system-wide
    /// config. Defaults to `ssh_config` of the host, then of `[bootstrap.remote]`.
    #[usage(long, short = 'F', value_name = "PATH", value_hint = usage_rs::ValueHint::FilePath)]
    ssh_config: Option<std::path::PathBuf>,

    /// OpenSSH `-o` option; repeat for multiple options
    #[usage(long, value_name = "OPTION")]
    ssh_option: Vec<String>,

    /// Shell command, run here, that prints a target's sudo password
    ///
    /// Like `--ask-sudo-password`, but for runs without a terminal: the command
    /// runs once for each target whose sudo needs a password, with
    /// `MISE_REMOTE_HOST` set to the target's name and `MISE_REMOTE_DESTINATION`
    /// to its `[user@]host`, and the first line it prints is the password.
    #[usage(long, value_name = "COMMAND")]
    sudo_askpass: Option<String>,

    /// Select configured hosts with this tag; repeat to match any tag
    #[usage(long, value_name = "TAG")]
    tag: Vec<String>,

    /// Refresh package metadata and update repositories on each target
    #[usage(long)]
    update: bool,

    /// Skip confirmation prompts on each target
    #[usage(long, short = 'y')]
    yes: bool,

    /// Borrow read-only GitHub access for this run (Linux and macOS only)
    ///
    /// Needs exactly one of `--github-relay-repo` or `--github-relay-all-repos`.
    #[usage(long)]
    github_relay_read_only: bool,

    /// Repository the targets may read through the relay; repeat for more (needs `--github-relay-read-only`)
    #[usage(long, value_name = "OWNER/REPO")]
    github_relay_repo: Vec<String>,

    /// Let targets read every repository your local credentials can read (needs `--github-relay-read-only`)
    #[usage(long)]
    github_relay_all_repos: bool,

    /// Log sanitized relay requests on local stderr (needs `--github-relay-read-only`)
    #[usage(long, conflicts = "github_relay_no_log_requests")]
    github_relay_log_requests: bool,

    /// Turn off request logging, overriding the `github_relay` settings (needs `--github-relay-read-only`)
    #[usage(long)]
    github_relay_no_log_requests: bool,

    /// Relay log and summary format, `text` or `jsonl` (needs `--github-relay-read-only`)
    #[usage(long, value_name = "FORMAT")]
    github_relay_log_format: Option<String>,

    /// End borrowed access after a duration such as `1h`; `0s` lasts the whole run (needs `--github-relay-read-only`)
    #[usage(long, value_name = "DURATION")]
    github_relay_max_duration: Option<String>,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapRemoteCommands {
    Status(BootstrapRemoteStatus),
    Exec(BootstrapRemoteExec),
}

/// Run one command on inventory hosts over SSH
///
/// Selects hosts from `[bootstrap.remote.hosts]` the same way
/// `mise bootstrap remote` does (by name, `--tag`, or `--all`, plus any
/// `--host` destination) and connects with the same SSH settings: the host's
/// user, port, identity file, `ssh_config`, and `ssh_options`. Nothing is uploaded
/// and mise is not needed on the host.
///
/// Each word after `--` reaches the remote shell quoted, so arguments arrive as
/// given; pipes or redirection need an explicit `sh -c '...'`. Stdin is
/// forwarded, so a secret can be piped in without appearing in the command.
///
/// Hosts run one after another unless `--parallel` is given. With more than
/// one host, each output line starts with the host's name (except with `-t`,
/// where output goes straight to the terminal), piped stdin is sent to every
/// host, and a summary lists each host's exit status. With one host, mise exits
/// with the command's status.
///
/// `exec` is a subcommand name, so `mise bootstrap remote exec` never
/// bootstraps an inventory host named `exec`.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise bootstrap remote exec mac1 -- uptime",
        help = "Run a command on one inventory host"
    ),
    example(
        "mise bootstrap remote exec --tag mac-ci --sudo -- launchctl print system/dev.mise.ci.actions-runner",
        help = "Inspect a LaunchDaemon on every host tagged mac-ci"
    ),
    example(
        "mise bootstrap remote exec mac1 --sudo -t -- softwareupdate --install --all",
        help = "Allocate a terminal so sudo can ask for a password"
    ),
    example(
        "gh auth token | mise bootstrap remote exec mac1 -- sh -c 'umask 077; rm -f ~/.runner-token; cat > ~/.runner-token'",
        help = "Pipe a secret to the host without putting it in the command"
    ),
    example(
        "mise bootstrap remote exec --all --parallel -- sw_vers -productVersion",
        help = "Run on every inventory host at once"
    )
)]
struct BootstrapRemoteExec {
    /// Inventory host names from `[bootstrap.remote.hosts]`
    #[usage(value_name = "TARGET")]
    targets: Vec<String>,

    /// Command and arguments to run on each host, after `--`
    #[usage(double_dash = "required", required = true)]
    command: Vec<String>,

    /// Select every inventory host
    #[usage(long)]
    all: bool,

    /// Select configured hosts with this tag; repeat to match any tag
    #[usage(long, value_name = "TAG")]
    tag: Vec<String>,

    /// SSH destination that is not in the inventory (`[user@]host`); repeat for more
    #[usage(long, value_name = "[USER@]HOST")]
    host: Vec<String>,

    /// Run the command with `sudo` on each host
    #[usage(long)]
    sudo: bool,

    /// Allocate a terminal on the host, for prompts such as sudo's password
    ///
    /// Output is not prefixed with host names, since a prompt needs the
    /// terminal as it is. Only takes effect when stderr is a terminal.
    #[usage(long, short = 't', conflicts = "parallel")]
    tty: bool,

    /// Run on every selected host at once instead of one after another
    #[usage(long)]
    parallel: bool,

    /// SSH connection timeout in seconds
    #[usage(long, value_name = "SECONDS", default_value_t = 10, default = "10")]
    connect_timeout: u16,

    /// SSH identity file, overriding the inventory and SSH config
    #[usage(long, short = 'i', value_name = "PATH", value_hint = usage_rs::ValueHint::FilePath)]
    identity_file: Option<std::path::PathBuf>,

    /// SSH port, overriding the inventory and SSH config
    #[usage(long)]
    port: Option<u16>,

    /// OpenSSH client config file to read instead of `~/.ssh/config`, overriding the inventory
    ///
    /// Passed to OpenSSH with `-F`, which also leaves out the system-wide
    /// config. Defaults to `ssh_config` of the host, then of `[bootstrap.remote]`.
    #[usage(long, short = 'F', value_name = "PATH", value_hint = usage_rs::ValueHint::FilePath)]
    ssh_config: Option<std::path::PathBuf>,

    /// OpenSSH `-o` option; repeat for multiple options
    #[usage(long, value_name = "OPTION")]
    ssh_option: Vec<String>,
}

/// Check inventory hosts without changing them
///
/// For each host in `[bootstrap.remote.hosts]`, shows whether it answers over
/// SSH, its mise version next to this one, the record of its last successful
/// bootstrap (source commit, age, and who applied it), and whether it has
/// drifted from the config: a `mise bootstrap plan` taken on the host, with
/// the number of pending changes per resource kind.
///
/// Like `mise bootstrap remote`, it uploads the source and stages mise in a
/// temporary directory on each host, then removes them. It never asks for a
/// password: SSH runs in batch mode, and resources only root can inspect show
/// `unknown (needs sudo)` unless `sudo -n` works on the host. Hosts are
/// checked in parallel, up to `--jobs` at a time.
///
/// Selects hosts by name, `--tag`, or `--all`; with none of them, every
/// inventory host. Exits with status 1 when a host is unreachable, cannot be
/// checked, or has pending changes, unless `--no-fail` is given. A host with
/// only unknown resources does not fail.
///
/// The plan covers what `mise bootstrap plan` covers; dotfiles, tools, and the
/// other parts it does not plan are not checked for drift.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise bootstrap remote status", help = "Check every inventory host"),
    example(
        "mise bootstrap remote status --tag mac-ci",
        help = "Check the hosts tagged mac-ci"
    ),
    example(
        "mise bootstrap remote status mac2 --json",
        help = "Print one host's status as JSON"
    )
)]
struct BootstrapRemoteStatus {
    /// Inventory host names from `[bootstrap.remote.hosts]`
    #[usage(value_name = "TARGET")]
    targets: Vec<String>,

    /// Select every inventory host (the default when no host or tag is given)
    #[usage(long)]
    all: bool,

    /// Select configured hosts with this tag; repeat to match any tag
    #[usage(long, value_name = "TAG")]
    tag: Vec<String>,

    /// SSH connection timeout in seconds
    #[usage(long, value_name = "SECONDS", default_value_t = 10, default = "10")]
    connect_timeout: u16,

    /// How many hosts to check at once
    #[usage(
        long,
        short = 'j',
        value_name = "N",
        default_value_t = 4,
        default = "4"
    )]
    jobs: usize,

    /// Give up on a host after this many seconds, counted from connecting
    #[usage(long, value_name = "SECONDS", default_value_t = 600, default = "600")]
    timeout: u64,

    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit 0 even when a host is unreachable or has drifted
    #[usage(long)]
    no_fail: bool,
}

impl BootstrapRemote {
    /// `mise bootstrap --dry-run` before this command
    pub(super) fn inherit_dry_run(&mut self) -> Result<()> {
        match &self.command {
            None => self.dry_run = true,
            Some(BootstrapRemoteCommands::Exec(_)) => no_dry_run("bootstrap remote exec")?,
            Some(BootstrapRemoteCommands::Status(_)) => {}
        }
        Ok(())
    }

    pub(super) async fn run(self) -> Result<()> {
        if let Some(command) = &self.command {
            let name = match command {
                BootstrapRemoteCommands::Status(_) => "status",
                BootstrapRemoteCommands::Exec(_) => "exec",
            };
            let flags = self.flags_given();
            if !flags.is_empty() {
                bail!(
                    "{} cannot be used with `mise bootstrap remote {name}`; give host selection and SSH options after `{name}`",
                    flags.join(", ")
                );
            }
        }
        match self.command {
            Some(BootstrapRemoteCommands::Status(status)) => return status.run().await,
            Some(BootstrapRemoteCommands::Exec(exec)) => return exec.run().await,
            None => {}
        }
        warn_legacy_part_aliases(&self.only, &self.skip);
        crate::ui::ctrlc::exit_on_ctrl_c(false);
        let relay = crate::github_relay::Scope::from_flags(
            self.github_relay_read_only,
            &self.github_relay_repo,
            self.github_relay_all_repos,
        )?;
        let relay = crate::github_relay::configure(
            relay,
            self.github_relay_log_requests,
            self.github_relay_no_log_requests,
            self.github_relay_log_format.as_deref(),
            self.github_relay_max_duration.as_deref(),
        )?;
        if relay.is_some() && !cfg!(unix) {
            bail!("GitHub relay requires Linux or macOS");
        }
        let connect_timeout = self.connect_timeout.unwrap_or(10);
        if connect_timeout == 0 {
            bail!("--connect-timeout must be greater than zero");
        }
        let cli_rollout = self.rolling
            || self.batch_size.is_some()
            || self.health_check_local.is_some()
            || self.health_check_host.is_some()
            || self.health_check_timeout.is_some()
            || self.health_check_interval.is_some();
        let dry_run = self.dry_run;
        let attended = console::user_attended_stderr();
        let sudo_source = if self.ask_sudo_password {
            Some(system::remote_sudo::PasswordSource::Prompt)
        } else {
            self.sudo_askpass
                .clone()
                .map(system::remote_sudo::PasswordSource::Command)
        };
        if sudo_source.is_some() && !cfg!(unix) {
            bail!("answering sudo on remote hosts requires Linux or macOS");
        }
        let config = Config::get().await?;
        let rollout = if self.no_rolling {
            None
        } else {
            let configured = system::remote_rollout::rollout_from_config(&config);
            if configured.is_some()
                && (self.parallel.is_some() || self.max_failures.is_some() || self.fail_fast)
            {
                bail!(
                    "--parallel, --max-failures and --fail-fast do not apply to the rolling apply that [bootstrap.remote.rollout] configures; use --batch-size, or --no-rolling"
                );
            }
            configured.or_else(|| cli_rollout.then(Default::default))
        };
        let batch_size = rollout
            .as_ref()
            .map(|rollout| self.batch_size.or(rollout.batch_size).unwrap_or(1));
        let fleet = match batch_size {
            Some(0) => bail!("the rolling apply's batch size must be at least 1"),
            // the sudo checks stop at the first failure, and then nothing runs
            Some(size) => system::remote_fleet::Schedule {
                parallel: size,
                max_failures: Some(1),
            },
            None => remote_schedule(
                self.parallel.unwrap_or(1),
                self.max_failures,
                self.fail_fast,
            )?,
        };
        let config_excludes = system::remote::excludes_from_config(&config);
        let inventory = system::remote::hosts_from_config(&config, &config_excludes)?;
        let controller_hooks = system::remote_hooks::ControllerHooks::from_config(&config)?;
        let controller_hooks = if controller_hooks.is_empty() || bootstrap_hooks_enabled() {
            controller_hooks
        } else {
            warn!("skipping [bootstrap.remote.hooks]: hooks are off (MISE_NO_HOOKS or safe mode)");
            Default::default()
        };
        let mut selected = select_remote_inventory(&inventory, &self.targets, self.all, &self.tag)?;
        let ad_hoc_source = self.source.clone().unwrap_or(std::env::current_dir()?);
        let ad_hoc_ssh_config = system::remote::ssh_config_from_config(&config)?;
        for destination in &self.host {
            let mut host =
                system::remote::ad_hoc_host(destination, ad_hoc_source.clone(), &config_excludes)?;
            host.ssh_config.clone_from(&ad_hoc_ssh_config);
            if selected.insert(host.name.clone(), host).is_some() {
                bail!("remote target '{destination}' was selected more than once");
            }
        }
        if selected.is_empty() {
            if inventory.is_empty() {
                bail!(
                    "no remote targets configured; pass --host [user@]host or add [bootstrap.remote.hosts]"
                );
            }
            bail!(
                "select a remote target by name, --tag, or --all (configured: {})",
                inventory.keys().cloned().collect::<Vec<_>>().join(", ")
            );
        }
        // the same rule as the output prefixes below: these hosts get no terminal
        if self.prompt_secrets
            && selected.len() > 1
            && (fleet.parallel > 1 || sudo_source.is_some() || !attended)
        {
            bail!(
                "--prompt-secrets needs the terminal on each target; with several targets, it needs an attended run without --parallel, --ask-sudo-password, or --sudo-askpass"
            );
        }

        // the first run applies accounts and authorized keys before anything
        // the selection could leave out, so it needs both parts selected
        if self.initial_user.is_some() {
            use super::parts::BootstrapPart;
            for (part, name) in [
                (BootstrapPart::Accounts, "accounts"),
                (BootstrapPart::Ssh, "ssh"),
            ] {
                let left_out = self.skip.iter().any(|arg| arg.part == part)
                    || (!self.only.is_empty() && !self.only.iter().any(|arg| arg.part == part));
                if left_out {
                    bail!(
                        "--initial-user applies the {name} part as the initial user before anything else, so --only and --skip must keep it"
                    );
                }
            }
        }

        let overrides = system::remote::RemoteOverrides {
            from_git: self.adopt.is_some(),
            source: self.source,
            mise_env: self.remote_env,
            copy_links: self.copy_links,
            copy_link: self.copy_link,
            port: self.port,
            identity_file: self.identity_file,
            ssh_config: self.ssh_config,
            exclude: self.exclude,
            ssh_options: self.ssh_option,
            install_mise: self.install_mise,
            no_install_mise: self.no_install_mise,
            mise_bin: self.mise_bin,
            remote_mise: self.remote_mise,
            bootstrap_command: self.bootstrap_command,
        };
        let mut options = system::remote::RemoteRunOptions {
            conf_d: Default::default(),
            relay,
            dry_run: self.dry_run,
            yes: self.yes,
            update: self.update,
            prompt_secrets: self.prompt_secrets,
            force_dotfiles: self.force_dotfiles,
            force_restart: self.force_restart,
            skip: self
                .skip
                .iter()
                .map(|arg| bootstrap_part_name(&arg.part))
                .collect(),
            only: self
                .only
                .iter()
                .map(|arg| bootstrap_part_name(&arg.part))
                .collect(),
            keep_staging: self.keep_staging,
            connect_timeout,
            forwarded_secrets: system::secrets::ForwardedSecrets::from_config(
                config.clone() as Arc<dyn system::host::BootstrapConfig>,
                self.prompt_secrets,
            )?,
            initial_user: self.initial_user.clone(),
        };
        if !self.dry_run {
            // before the first connection, so a missing value cannot leave
            // other hosts half bootstrapped
            options.forwarded_secrets.check_available()?;
        }
        let mut configuration_errors = vec![];
        for host in selected.values_mut() {
            let checked = host.apply_overrides(&overrides).and_then(|()| {
                if let Some(initial_user) = &self.initial_user {
                    system::remote_first_run::check(host, initial_user)?;
                }
                // before the first connection, so one bad source cannot leave
                // other hosts half bootstrapped
                if overrides.from_git || self.yes {
                    Ok(())
                } else {
                    host.check_source()
                }
            });
            if let Err(error) = checked {
                configuration_errors.push(format!("{}: {error:#}", host.name));
            }
        }
        if !configuration_errors.is_empty() {
            bail!(
                "remote bootstrap configuration is invalid for {} target(s):\n  {}",
                configuration_errors.len(),
                configuration_errors.join("\n  ")
            );
        }
        // each host's health check, checked before the first connection
        let checks = match &rollout {
            Some(rollout) => {
                let cli = system::remote_rollout::RemoteHealthCheckTomlConfig {
                    local: self.health_check_local.clone(),
                    host: self.health_check_host.clone(),
                    timeout: self.health_check_timeout.clone(),
                    interval: self.health_check_interval.clone(),
                };
                system::remote_rollout::HealthCheck::resolve_all(
                    &cli,
                    selected
                        .values()
                        .map(|host| (host.name.as_str(), host.health_check.as_ref())),
                    rollout.health_check.as_ref(),
                )?
            }
            None => vec![None; selected.len()],
        };
        let repository = self
            .adopt
            .as_deref()
            .map(parse_repository_source)
            .transpose()?;
        if let Some((origin, _)) = &repository {
            system::remote_repository::validate_origin(origin)?;
        }
        // a dry run fetches and transfers like a real one: the preview comes
        // from the target, which inspects itself and the repository
        let repository = if let Some((origin, branch)) = repository {
            Some(
                system::remote::interruptible(system::remote_repository::Source::fetch(
                    origin, branch,
                ))
                .await?,
            )
        } else {
            None
        };
        let hosts = selected.values().collect::<Vec<_>>();
        options.conf_d =
            super::conf_d::archives(&hosts, repository.as_ref(), self.yes, self.update)?;
        let several = hosts.len() > 1;
        if let Some(size) = batch_size {
            let names = hosts
                .iter()
                .map(|host| host.name.clone())
                .collect::<Vec<_>>();
            for line in system::remote_rollout::plan_lines(&names, size, &checks) {
                info!("{line}");
            }
        }
        // other hosts may write to the screen at the same time, a password
        // answers sudo, or nobody is there: the hosts do not get the terminal
        let prefixed = several && (fleet.parallel > 1 || !attended || sudo_source.is_some());
        // Sudo is checked on every host, one at a time, before any host starts.
        // A host that fails the check counts towards --max-failures at once.
        // Once the limit is reached no later host is asked or started; hosts
        // checked before then still run (see `remaining_schedule`).
        let mut prepared = Vec::with_capacity(hosts.len());
        let mut prepare_failures = 0;
        for host in &hosts {
            if fleet
                .max_failures
                .is_some_and(|max| prepare_failures >= max)
            {
                prepared.push(None);
                continue;
            }
            let access = match &sudo_source {
                // a dry run changes nothing, so it needs no sudo
                Some(source) if !self.dry_run => {
                    match system::remote::prepare_sudo(host, connect_timeout, source).await {
                        Ok(system::remote_sudo::Access::Password(password)) => Ok(Some(password)),
                        Ok(system::remote_sudo::Access::NoPassword) => Ok(None),
                        Err(error) if is_interrupt(&error) => return Err(error),
                        Err(error) => {
                            error!("remote bootstrap failed on {}: {error:#}", host.name);
                            prepare_failures += 1;
                            Err(format!("{error:#}"))
                        }
                    }
                }
                _ => Ok(None),
            };
            prepared.push(Some(access));
        }
        let remaining = system::remote_fleet::remaining_schedule(fleet, prepare_failures);
        if batch_size.is_some() && prepare_failures > 0 {
            // a rollout that cannot reach every host does not start
            for access in &mut prepared {
                if matches!(access, Some(Ok(_))) {
                    *access = None;
                }
            }
        }
        // the hosts that run, the checked password of each, and its health check
        let mut run_hosts = vec![];
        let mut passwords = vec![];
        let mut run_checks = vec![];
        for ((host, access), check) in hosts.iter().zip(&mut prepared).zip(&checks) {
            if let Some(Ok(password)) = access {
                run_hosts.push(*host);
                passwords.push(std::sync::Mutex::new(password.take()));
                run_checks.push(check.as_ref());
            }
        }
        let names = hosts
            .iter()
            .map(|host| host.name.clone())
            .collect::<Vec<_>>();
        let run_names = run_hosts
            .iter()
            .map(|host| host.name.clone())
            .collect::<Vec<_>>();
        let width = system::remote_fleet::prefix_width(names.iter().map(String::as_str));
        let controller_hooks = controller_hooks.for_run(self.dry_run, names.clone());
        let artifacts = tokio::sync::Mutex::new(system::remote::RemoteArtifactResolver::default());
        // with several hosts at once, an SSH prompt (a key passphrase, an
        // unknown host key) would mix with the others' on this terminal
        let batch_mode = several && fleet.parallel > 1;
        // the pre-run hook runs once a host is about to start, and from then on
        // the post-run hook runs however the run ends
        let started = !run_hosts.is_empty();
        if started && let Err(error) = controller_hooks.pre_run().await {
            // hosts that failed their sudo check failed; the rest never started
            let (failed, skipped) = hosts.iter().zip(&prepared).fold(
                (vec![], vec![]),
                |(mut failed, mut skipped), (host, access)| {
                    match access {
                        Some(Err(_)) => failed.push(host.name.clone()),
                        _ => skipped.push(host.name.clone()),
                    }
                    (failed, skipped)
                },
            );
            // after an interrupt the lists are empty, as when one stops the hosts
            let outcome = if is_interrupt(&error) {
                system::remote_hooks::RunOutcome::default()
            } else {
                system::remote_hooks::RunOutcome {
                    success: false,
                    failed,
                    skipped,
                }
            };
            let error = error.wrap_err("no remote target was started");
            return match controller_hooks.post_run(&outcome).await {
                // an interrupt in post-run keeps its exit code
                Err(post) if !is_interrupt(&error) && is_interrupt(&post) => {
                    error!("{error:#}");
                    Err(post)
                }
                Err(post) => {
                    error!("{post:#}");
                    Err(error)
                }
                Ok(()) => Err(error),
            };
        }
        let apply = |index: usize| {
            let host = run_hosts[index];
            let sudo_password = passwords[index].lock().unwrap().take();
            let (options, artifacts, repository, controller_hooks) =
                (&options, &artifacts, repository.as_ref(), &controller_hooks);
            async move {
                let prefix = prefixed.then(|| system::remote_fleet::host_prefix(&host.name, width));
                let run = system::remote::HostRun {
                    prefix: prefix.clone(),
                    sudo_password,
                    batch_mode,
                };
                let result = controller_hooks
                    .around_host(
                        host,
                        prefix.as_deref(),
                        system::remote::run(host, options, artifacts, repository, run),
                    )
                    .await;
                if let Err(error) = &result
                    && !is_interrupt(error)
                {
                    error!("remote bootstrap failed on {}: {error:#}", host.name);
                }
                result
            }
        };
        let mut stopped = None;
        let ran = match batch_size {
            Some(size) => system::remote_rollout::run_rollout(
                &run_names,
                size,
                // a dry run changes nothing, so it previews every batch
                dry_run,
                is_interrupt,
                |index| {
                    let applied = apply(index);
                    let (host, check) = (run_hosts[index], run_checks[index]);
                    async move {
                        let report = applied.await?;
                        let health = match check {
                            Some(check) if !dry_run => {
                                let progress =
                                    mise_ui::activity::Activity::start("Health check", None);
                                let result = system::remote_rollout::wait_healthy(
                                    host,
                                    check,
                                    connect_timeout,
                                    batch_mode,
                                )
                                .await?;
                                if let Some(progress) = progress {
                                    progress.finish(result.is_ok());
                                }
                                result
                            }
                            _ => Ok(()),
                        };
                        if let Err(why) = &health {
                            error!("{} is unhealthy after its apply: {why}", host.name);
                        }
                        Ok(system::remote_rollout::Checked { report, health })
                    }
                },
            )
            .await
            .map(|rolled| {
                stopped = system::remote_rollout::stopped_message(&rolled);
                rolled.outcomes
            }),
            None => {
                let fleet =
                    system::remote_fleet::FleetProgress::new(run_names.len(), remaining.parallel);
                let result =
                    system::remote_fleet::run_hosts(&run_names, remaining, is_interrupt, |index| {
                        fleet.track(&run_names[index], None, Box::pin(apply(index)), |result| {
                            result.is_ok()
                        })
                    })
                    .await;
                fleet.finish(result.as_ref().is_ok_and(|hosts| {
                    hosts
                        .iter()
                        .all(|host| host.result == system::remote_fleet::HostResult::Ok)
                }));
                result
            }
        };
        let mut ran = match ran {
            Ok(ran) => ran.into_iter(),
            Err(error) => {
                // interrupted: which hosts finished is not known here
                if started
                    && let Err(post) = controller_hooks
                        .post_run(&system::remote_hooks::RunOutcome::default())
                        .await
                {
                    error!("{post:#}");
                }
                return Err(error);
            }
        };
        // every host in order: those that ran, those that failed the sudo
        // check, and those that never started
        let outcomes = hosts
            .iter()
            .zip(prepared)
            .map(|(host, access)| match access {
                Some(Ok(_)) => ran.next().expect("one outcome per run host"),
                Some(Err(error)) => system::remote_fleet::HostOutcome {
                    name: host.name.clone(),
                    result: system::remote_fleet::HostResult::Failed(error),
                    duration: std::time::Duration::ZERO,
                    report: None,
                },
                _ => system::remote_fleet::HostOutcome {
                    name: host.name.clone(),
                    result: system::remote_fleet::HostResult::Skipped,
                    duration: std::time::Duration::ZERO,
                    report: None,
                },
            })
            .collect::<Vec<_>>();
        let printed = if several {
            let mut table = MiseTable::new(false, &["Host", "Result", "Duration", "Changes"]);
            info!("Fleet · {}", system::remote_fleet::totals(&outcomes));
            let displayed = &outcomes;
            #[cfg(unix)]
            let selected;
            #[cfg(unix)]
            let displayed = if outcomes.len() > 8
                && mise_ui::terminal_host::enabled()
                && !crate::config::Settings::get().verbose
            {
                info!("Showing the two slowest successes and all failed or skipped hosts");
                selected = system::remote_fleet::highlights(&outcomes);
                &selected
            } else {
                displayed
            };
            for row in system::remote_fleet::summary_rows(displayed, |changes| {
                changes.map(|changes| changes.to_string())
            }) {
                table.add_row(row.to_vec());
            }
            // printed or not, the post-run hook still has to run
            table.print()
        } else {
            Ok(())
        };
        let failures = outcomes
            .iter()
            .filter_map(|outcome| match &outcome.result {
                system::remote_fleet::HostResult::Failed(error)
                | system::remote_fleet::HostResult::Unhealthy(error) => {
                    Some(format!("{}: {error}", outcome.name))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let names_where = |result: fn(&system::remote_fleet::HostResult) -> bool| {
            outcomes
                .iter()
                .filter(|outcome| result(&outcome.result))
                .map(|outcome| outcome.name.clone())
                .collect::<Vec<_>>()
        };
        let skipped = names_where(|result| *result == system::remote_fleet::HostResult::Skipped);
        // failures are reported with the hosts' errors
        let post_run = if started {
            let outcome = system::remote_hooks::RunOutcome {
                success: failures.is_empty(),
                failed: names_where(|result| {
                    matches!(
                        result,
                        system::remote_fleet::HostResult::Failed(_)
                            | system::remote_fleet::HostResult::Unhealthy(_)
                    )
                }),
                skipped: skipped.clone(),
            };
            controller_hooks.post_run(&outcome).await
        } else {
            Ok(())
        };
        let summary = if let Some(stopped) = stopped {
            Some(stopped)
        } else if batch_size.is_some() && prepare_failures > 0 {
            Some(format!(
                "rolling apply not started: the sudo check failed on {}",
                failures.join("; ")
            ))
        } else if failures.is_empty() {
            None
        } else {
            let skipped = if skipped.is_empty() {
                String::new()
            } else {
                format!(" ({} target(s) not started)", skipped.len())
            };
            Some(format!(
                "remote bootstrap failed on {} target(s){skipped}:\n  {}",
                failures.len(),
                failures.join("\n  ")
            ))
        };
        if let Some(summary) = summary {
            match post_run {
                Ok(()) => bail!("{summary}"),
                // an interrupt in post-run keeps its exit code
                Err(error) if is_interrupt(&error) => {
                    error!("{summary}");
                    return Err(error);
                }
                Err(error) => bail!("{summary}\n{error:#}"),
            }
        }
        post_run?;
        printed?;
        info!("remote bootstrap completed on {} target(s)", selected.len());
        Ok(())
    }
}

impl BootstrapRemote {
    /// The flags and targets given to `bootstrap remote` itself, for the
    /// subcommands, which take none of them. The destructuring is exhaustive,
    /// so a new field has to be listed here.
    fn flags_given(&self) -> Vec<&'static str> {
        let Self {
            command: _,
            adopt,
            targets,
            all,
            ask_sudo_password,
            bootstrap_command,
            connect_timeout,
            copy_link,
            copy_links,
            exclude,
            fail_fast,
            force_dotfiles,
            force_restart,
            host,
            identity_file,
            dry_run,
            initial_user,
            install_mise,
            keep_staging,
            max_failures,
            mise_bin,
            no_install_mise,
            only,
            parallel,
            rolling,
            no_rolling,
            batch_size,
            health_check_local,
            health_check_host,
            health_check_timeout,
            health_check_interval,
            port,
            prompt_secrets,
            remote_env,
            remote_mise,
            skip,
            source,
            ssh_config,
            ssh_option,
            sudo_askpass,
            tag,
            update,
            yes,
            github_relay_read_only,
            github_relay_repo,
            github_relay_all_repos,
            github_relay_log_requests,
            github_relay_no_log_requests,
            github_relay_log_format,
            github_relay_max_duration,
        } = self;
        [
            ("--adopt", adopt.is_some()),
            ("TARGET", !targets.is_empty()),
            ("--all", *all),
            ("--ask-sudo-password", *ask_sudo_password),
            ("--bootstrap-command", bootstrap_command.is_some()),
            ("--connect-timeout", connect_timeout.is_some()),
            ("--copy-link", !copy_link.is_empty()),
            ("--copy-links", *copy_links),
            ("--exclude", !exclude.is_empty()),
            ("--fail-fast", *fail_fast),
            ("--force-dotfiles", *force_dotfiles),
            ("--force-restart", *force_restart),
            ("--host", !host.is_empty()),
            ("--identity-file", identity_file.is_some()),
            ("--dry-run", *dry_run),
            ("--initial-user", initial_user.is_some()),
            ("--install-mise", install_mise.is_some()),
            ("--keep-staging", *keep_staging),
            ("--max-failures", max_failures.is_some()),
            ("--mise-bin", mise_bin.is_some()),
            ("--no-install-mise", *no_install_mise),
            ("--only", !only.is_empty()),
            ("--parallel", parallel.is_some()),
            ("--rolling", *rolling),
            ("--no-rolling", *no_rolling),
            ("--batch-size", batch_size.is_some()),
            ("--health-check-local", health_check_local.is_some()),
            ("--health-check-host", health_check_host.is_some()),
            ("--health-check-timeout", health_check_timeout.is_some()),
            ("--health-check-interval", health_check_interval.is_some()),
            ("--port", port.is_some()),
            ("--prompt-secrets", *prompt_secrets),
            ("--remote-env", remote_env.is_some()),
            ("--remote-mise", remote_mise.is_some()),
            ("--skip", !skip.is_empty()),
            ("--source", source.is_some()),
            ("--ssh-config", ssh_config.is_some()),
            ("--ssh-option", !ssh_option.is_empty()),
            ("--sudo-askpass", sudo_askpass.is_some()),
            ("--tag", !tag.is_empty()),
            ("--update", *update),
            ("--yes", *yes),
            ("--github-relay-read-only", *github_relay_read_only),
            ("--github-relay-repo", !github_relay_repo.is_empty()),
            ("--github-relay-all-repos", *github_relay_all_repos),
            ("--github-relay-log-requests", *github_relay_log_requests),
            (
                "--github-relay-no-log-requests",
                *github_relay_no_log_requests,
            ),
            (
                "--github-relay-log-format",
                github_relay_log_format.is_some(),
            ),
            (
                "--github-relay-max-duration",
                github_relay_max_duration.is_some(),
            ),
        ]
        .into_iter()
        .filter_map(|(flag, given)| given.then_some(flag))
        .collect()
    }
}

impl BootstrapRemoteExec {
    async fn run(self) -> Result<()> {
        crate::ui::ctrlc::exit_on_ctrl_c(false);
        if self.connect_timeout == 0 {
            bail!("--connect-timeout must be greater than zero");
        }
        if self.command.is_empty() {
            bail!("give the command to run after `--`");
        }
        let config = Config::get().await?;
        let inventory = system::remote::hosts_from_config(&config, &[])?;
        let mut selected = select_remote_inventory(&inventory, &self.targets, self.all, &self.tag)?;
        let cwd = std::env::current_dir()?;
        let ad_hoc_ssh_config = system::remote::ssh_config_from_config(&config)?;
        for destination in &self.host {
            let mut host = system::remote::ad_hoc_host(destination, cwd.clone(), &[])?;
            host.ssh_config.clone_from(&ad_hoc_ssh_config);
            if selected.insert(host.name.clone(), host).is_some() {
                bail!("remote target '{destination}' was selected more than once");
            }
        }
        if selected.is_empty() {
            if inventory.is_empty() {
                bail!(
                    "no remote targets configured; pass --host [user@]host or add [bootstrap.remote.hosts]"
                );
            }
            bail!(
                "select a remote target by name, --tag, or --all (configured: {})",
                inventory.keys().cloned().collect::<Vec<_>>().join(", ")
            );
        }
        let overrides = system::remote_exec::SshOverrides {
            port: self.port,
            identity_file: self.identity_file,
            ssh_config: self.ssh_config,
            ssh_options: self.ssh_option,
        };
        let mut hosts = vec![];
        for mut host in selected.into_values() {
            // only what the connection uses: a bootstrap-only setting such as a
            // missing `mise_bin` does not stop a command
            system::remote_exec::apply_ssh_overrides(&mut host, &overrides)
                .wrap_err_with(|| format!("remote host '{}' is invalid", host.name))?;
            hosts.push(host);
        }
        let options = system::remote_exec::ExecOptions {
            command: self.command,
            sudo: self.sudo,
            tty: self.tty,
            parallel: self.parallel,
            connect_timeout: self.connect_timeout,
        };
        let report = system::remote_exec::exec(&hosts, &options).await?;
        let outcomes = &report.outcomes;
        if let ([outcome], None) = (outcomes.as_slice(), &report.input_error) {
            if let Some(error) = &outcome.error {
                bail!("{}: {error}", outcome.name);
            }
            return match outcome.code {
                Some(0) => Ok(()),
                Some(code) => Err(crate::exit::request(code)),
                None => bail!("ssh to {} was ended by a signal", outcome.name),
            };
        }
        let failed = outcomes.iter().filter(|o| !o.success()).count();
        for outcome in outcomes {
            let status = match (&outcome.error, outcome.code) {
                (Some(error), _) => error.clone(),
                (None, Some(0)) => "ok".to_string(),
                (None, Some(255)) => "exit 255 (ssh failed, or the command exited 255)".to_string(),
                (None, Some(code)) => format!("exit {code}"),
                (None, None) => "ended by a signal".to_string(),
            };
            if outcome.success() {
                info!("{}: {status}", outcome.name);
            } else {
                error!("{}: {status}", outcome.name);
            }
        }
        if let Some(error) = &report.input_error {
            bail!("{error}; the hosts may have received incomplete input");
        }
        if failed > 0 {
            bail!("command failed on {failed} of {} host(s)", outcomes.len());
        }
        Ok(())
    }
}

impl BootstrapRemoteStatus {
    async fn run(self) -> Result<()> {
        mise_util::output::ignore_closed_if(!self.no_fail);
        use futures_util::StreamExt as _;

        crate::ui::ctrlc::exit_on_ctrl_c(false);
        if self.connect_timeout == 0 {
            bail!("--connect-timeout must be greater than zero");
        }
        if self.jobs == 0 {
            bail!("--jobs must be greater than zero");
        }
        if self.timeout == 0 {
            bail!("--timeout must be greater than zero");
        }
        let config = Config::get().await?;
        let config_excludes = system::remote::excludes_from_config(&config);
        let inventory = system::remote::hosts_from_config(&config, &config_excludes)?;
        if inventory.is_empty() {
            bail!("no remote hosts configured; add [bootstrap.remote.hosts]");
        }
        let all = self.all || (self.targets.is_empty() && self.tag.is_empty());
        let selected = select_remote_inventory(&inventory, &self.targets, all, &self.tag)?;
        if selected.is_empty() {
            bail!("no inventory host has the tag {}", self.tag.join(" or "));
        }
        // the same refusal as a run without --yes: a source such as the home
        // directory is never uploaded by a check nobody confirms
        let refused = selected
            .values()
            .filter_map(|host| {
                host.check_source()
                    .err()
                    .map(|error| format!("{}: {error:#}", host.name))
            })
            .collect::<Vec<_>>();
        if !refused.is_empty() {
            bail!(
                "remote status will not send the source for {} host(s):\n  {}",
                refused.len(),
                refused.join("\n  ")
            );
        }
        let connect_timeout = self.connect_timeout;
        let timeout = std::time::Duration::from_secs(self.timeout);
        // one download of the official mise per platform, shared by every host
        let artifacts = tokio::sync::Mutex::new(system::remote::RemoteArtifactResolver::default());
        let statuses = futures_util::stream::iter(selected.values())
            .map(|host| system::remote::status(host, connect_timeout, timeout, &artifacts))
            .buffered(self.jobs)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>>>()?;
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&statuses)?);
        } else {
            let now = jiff::Timestamp::now();
            let mut table =
                MiseTable::new(false, &["Host", "SSH", "mise", "Last applied", "Drift"]);
            for status in &statuses {
                table.add_row(status.row(now));
            }
            table.print()?;
        }
        if !self.no_fail && statuses.iter().any(|status| status.is_failure()) {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

/// An exit the user asked for (Ctrl-C, TERM, HUP): it ends the whole run
/// instead of counting as one host's failure.
fn is_interrupt(error: &jdx_err::Report) -> bool {
    matches!(
        crate::exit::requested_exit_code(error),
        Some(129 | 130 | 143)
    )
}

/// The schedule `--parallel`, `--max-failures`, and `--fail-fast` ask for.
fn remote_schedule(
    parallel: usize,
    max_failures: Option<usize>,
    fail_fast: bool,
) -> Result<system::remote_fleet::Schedule> {
    if parallel == 0 {
        bail!("--parallel must be at least 1");
    }
    if max_failures == Some(0) {
        bail!(
            "--max-failures must be at least 1; use --max-failures 1 to stop at the first failure"
        );
    }
    Ok(system::remote_fleet::Schedule {
        parallel,
        max_failures: if fail_fast { Some(1) } else { max_failures },
    })
}

pub(super) fn select_remote_inventory(
    inventory: &indexmap::IndexMap<String, system::remote::RemoteHost>,
    targets: &[String],
    all: bool,
    tags: &[String],
) -> Result<indexmap::IndexMap<String, system::remote::RemoteHost>> {
    let mut selected = indexmap::IndexMap::new();
    for target in targets {
        let host = inventory.get(target).ok_or_else(|| {
            jdx_err::err!(
                "remote inventory target '{target}' not found; configured targets: {}",
                inventory.keys().cloned().collect::<Vec<_>>().join(", ")
            )
        })?;
        selected
            .entry(target.clone())
            .or_insert_with(|| host.clone());
    }
    if all {
        for (name, host) in inventory {
            selected.entry(name.clone()).or_insert_with(|| host.clone());
        }
    }
    if !tags.is_empty() {
        for (name, host) in inventory {
            if tags.iter().any(|tag| host.tags.contains(tag)) {
                selected.entry(name.clone()).or_insert_with(|| host.clone());
            }
        }
    }
    Ok(selected)
}

#[cfg(test)]
mod tests {
    use indexmap::{IndexMap, IndexSet};
    use std::ffi::OsStr;

    use super::{remote_schedule, select_remote_inventory};
    use crate::cli::{Cli, Commands};
    use crate::system::remote;

    #[test]
    fn remote_schedule_reads_parallel_and_failure_limits() {
        let schedule = remote_schedule(1, None, false).unwrap();
        assert_eq!((schedule.parallel, schedule.max_failures), (1, None));
        let schedule = remote_schedule(4, Some(2), false).unwrap();
        assert_eq!((schedule.parallel, schedule.max_failures), (4, Some(2)));
        // --fail-fast is --max-failures 1
        assert_eq!(
            remote_schedule(1, None, true).unwrap().max_failures,
            Some(1)
        );
        assert!(remote_schedule(0, None, false).is_err());
        assert!(remote_schedule(1, Some(0), false).is_err());
    }

    #[test]
    fn remote_adopt_parses_and_conflicts_with_source() {
        let flag = "--adopt";
        let argv = [
            "mise",
            "bootstrap",
            "remote",
            "--host",
            "devbox",
            flag,
            "jdx/dotfiles",
            "--github-relay-read-only",
            "--github-relay-repo",
            "jdx/dotfiles",
        ]
        .map(OsStr::new);
        assert!(Cli::parse_from_argv(&argv).is_ok());
        let conflict = [
            "mise",
            "bootstrap",
            "remote",
            "--host",
            "devbox",
            flag,
            "jdx/dotfiles",
            "--source",
            ".",
        ]
        .map(OsStr::new);
        assert!(Cli::parse_from_argv(&conflict).is_err());
        for archive_flag in ["--copy-link=link", "--copy-links", "--exclude=pattern"] {
            let repository_flag = format!("{flag}=jdx/dotfiles");
            let argv = [
                "mise",
                "bootstrap",
                "remote",
                "--host=devbox",
                &repository_flag,
                archive_flag,
            ]
            .map(OsStr::new);
            assert!(Cli::parse_from_argv(&argv).is_err(), "{archive_flag}");
        }
    }

    #[test]
    fn adopt_parses_locally_and_remotely() {
        for remote in [false, true] {
            for equals in [false, true] {
                let mut args = vec!["mise".to_string(), "bootstrap".to_string()];
                if remote {
                    args.extend(["remote", "--host", "devbox"].map(String::from));
                }
                if equals {
                    args.push("--adopt=jdx/dotfiles".to_string());
                } else {
                    args.extend(["--adopt", "jdx/dotfiles"].map(String::from));
                }
                let argv = args.iter().map(OsStr::new).collect::<Vec<_>>();
                let cli = Cli::parse_from_argv(&argv).unwrap();
                let Some(Commands::Bootstrap(parsed)) = cli.command else {
                    panic!("expected bootstrap");
                };
                let adopt = if remote {
                    let Some(super::super::Commands::Remote(parsed)) = parsed.command else {
                        panic!("expected remote bootstrap");
                    };
                    parsed.adopt
                } else {
                    parsed.adopt
                };
                assert_eq!(adopt.as_deref(), Some("jdx/dotfiles"));
            }
        }
    }

    #[test]
    fn explicit_remote_targets_precede_all_and_tag_expansion() {
        let source = std::env::current_dir().unwrap();
        let mut inventory = IndexMap::new();
        for (name, tags) in [
            ("alpha", &[][..]),
            ("beta", &["selected"][..]),
            ("gamma", &["selected"][..]),
        ] {
            let mut host = remote::ad_hoc_host(name, source.clone(), &[]).unwrap();
            host.tags = tags
                .iter()
                .map(|tag| (*tag).to_string())
                .collect::<IndexSet<_>>();
            inventory.insert(name.to_string(), host);
        }

        let selected = select_remote_inventory(
            &inventory,
            &["gamma".to_string(), "alpha".to_string()],
            true,
            &["selected".to_string()],
        )
        .unwrap();

        assert_eq!(
            selected.keys().map(String::as_str).collect::<Vec<_>>(),
            ["gamma", "alpha", "beta"]
        );
    }
}
