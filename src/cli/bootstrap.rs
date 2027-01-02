use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use jdx_err::{Result, WrapErr, bail};

use super::dotfiles::{
    ConfigPass, Dotfiles, apply_config_entries, prune_orphans, write_and_reload_with,
};
use super::install::Install;
use super::run;
use super::system::install;
use super::upgrade::Upgrade;
use crate::config::{self, Config, Settings, SettingsExt};
use crate::dirs;
use crate::path::PathExt;
use crate::system;
use crate::system::driver::{self, Action, DriverOpts};
use crate::system::history::OperationScope;
use crate::system::history::store::Summary;
use crate::system::hooks::{self, BootstrapHookPhase};

mod as_user;
mod conf_d;
pub(super) use conf_d::folder_state;
mod config_roots;
mod dotfiles;
mod fleet;
mod health;
mod internal;
mod last_applied_record;
mod linux;
mod live;
mod macos;
mod packages;
mod pairing;
mod parts;
mod plan;
mod pull;
mod remote;
mod repos;
mod resources;
mod restart_report;
mod review;
mod settings;
mod shell;
mod source;
mod status;

use config_roots::BootstrapConfigRoots;
pub(crate) use dotfiles::run_dotfiles_apply;
use dotfiles::{DryRunTexts, declined, is_config_target, is_declined, simulate_dotfiles_dry_run};
use internal::{
    BootstrapAccountToolsPlan, BootstrapApplyAccountPlan, BootstrapApplyFirewallPlan,
    BootstrapApplyServicePlan, BootstrapApplySystemPlan, BootstrapInspectFirewallPlan,
    BootstrapInspectSystemFiles, BootstrapInstallCommandLineTools, BootstrapReadAuthorizedKeys,
    BootstrapServiceExec, BootstrapSshHardwareKey,
};
use linux::{BootstrapLinux, BootstrapSystemdCompat};
use macos::{BootstrapLaunchdCompat, BootstrapMacos, BootstrapMacosDefaultsCompat};
use packages::{
    BootstrapPackages, BootstrapPackagesCommands, BootstrapPlugins, apply_bootstrap_plugins,
};
pub(in crate::cli) use packages::{named_plugins, plugin_updates, upgrade_plugin};
use parts::{
    BootstrapPart, BootstrapPartArg, bootstrap_part_name, bootstrap_prediction_has_skipped_change,
    warn_legacy_part_aliases,
};
use plan::{BootstrapPlan, BootstrapUnapply};
use remote::BootstrapRemote;
use repos::BootstrapRepos;
use resources::{
    BootstrapAccounts, BootstrapCompose, BootstrapFiles, BootstrapFirewall, BootstrapSecrets,
    BootstrapServices, BootstrapSsh, apply_user_services,
};
use settings::{BootstrapSettings, apply_bootstrap_settings};
use shell::{BootstrapShell, BootstrapUser};
use source::global_config_checkout;
use status::BootstrapStatus;

/// Set up this machine from your mise config
///
/// Applies each part your config declares, in this order. Each step names its
/// parts as `--only` and `--skip` accept them, followed by any condition.
///
/// 1. `accounts`, then `plugins` (package manager plugins)
/// 2. `files` with `phase = "pre-packages"`, then built-in `packages`
/// 3. The remaining `files`, then `ssh`, `windows-environment`, `services`,
///    `firewall`, and `compose`
/// 4. `repos`, then `dotfiles`
/// 5. `mise-shell-activate`, `macos-defaults`, `macos-launchd-agents`, and
///    `macos-launchd-daemons`
/// 6. `linux-systemd-units`, then `user` (the login shell)
/// 7. `tools`, then `[bootstrap.tools]` for other accounts
/// 8. `dotfiles` with `requires_tools = true`, plugin `packages`, then user
///    `services` with `requires_tools = true`
/// 9. `task` (the `bootstrap` task, if defined), then `final-hook`
///
/// Hooks run before and after packages, repos, dotfiles, macOS defaults, the
/// login shell, and tools. The post-packages hook runs right after built-in
/// packages, or after plugin packages when any are configured. See
/// https://mise.jdx.dev/bootstrap.html#how-it-runs.
///
/// Parts that already match the config are left alone, but hooks and the
/// `bootstrap` task run every time, so make them safe to repeat. Checking
/// dotfile state can render templates, which may run `exec()`.
///
/// Preview with `--dry-run`. To inspect without applying, use
/// `mise bootstrap status` for current state or `mise bootstrap plan` for
/// resource-level changes.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise bootstrap --dry-run", help = "Preview every configured part"),
    example("mise bootstrap", help = "Apply every configured part"),
    example(
        "mise bootstrap --only dotfiles,tools",
        help = "Apply only dotfiles and tools"
    ),
    example(
        "mise bootstrap --skip tools,task",
        help = "Apply everything except tools and the bootstrap task"
    ),
    example(
        "mise bootstrap --force-dotfiles",
        help = "Replace files that conflict with whole-file dotfile entries"
    ),
    example(
        "mise bootstrap --from git@github.com:example/workstation.git",
        help = "Clone a bootstrap project and apply it"
    ),
    example(
        "mise -E work bootstrap --from git@github.com:example/workstation.git",
        help = "Do the same and also load the project's mise.work.toml"
    ),
    example(
        "mise bootstrap --from https://github.com/example/dotfiles.git --from-dir ~/.dotfiles --config-dir .config/mise",
        help = "Clone a dotfiles repository and link ~/.config/mise to its .config/mise"
    ),
    example(
        "mise bootstrap --adopt example/mise-config",
        help = "Clone global config into ~/.config/mise, then apply it"
    ),
    example(
        "mise bootstrap --adopt example/setup --replace-history --yes",
        help = "Use a setup repository's dotfile history instead of this machine's"
    ),
    example(
        "mise bootstrap --adopt example/setup --replace-history --take-remote-all --keep-local ~/.zshrc --yes",
        help = "Take the repository's version of every differing file except ~/.zshrc"
    ),
    example(
        "mise bootstrap --adopt example/setup --dry-run --json",
        help = "Print the dotfile plan of an adoption as JSON"
    ),
    example(
        "mise bootstrap --update",
        help = "Refresh package metadata and fast-forward repositories first"
    )
)]
pub(crate) struct Bootstrap {
    #[usage(subcommand)]
    command: Option<Commands>,

    /// Clone a bootstrap project (a Git repository with a mise.toml) and apply it
    ///
    /// The checkout is reused on later runs; add `--update` to fast-forward it
    /// first. `OWNER/REPO` is short for `https://github.com/OWNER/REPO.git`. To
    /// check out a branch, tag or commit instead of the default branch, append
    /// `@<ref>` to `OWNER/REPO` or `?ref=<ref>` to a URL, for example
    /// `example/workstation@v1`. See
    /// https://mise.jdx.dev/bootstrap/from-repository.html.
    #[usage(long, value_name = "GIT_URL|OWNER/REPO")]
    from: Option<String>,

    /// Clone a repository of global mise config or dotfile history, then apply it
    ///
    /// A repository of global config (`config.toml`, `conf.d/`, `tasks/`) is
    /// cloned into the global config directory, normally ~/.config/mise. A setup
    /// repository shared with `mise dotfiles origin set` restores its tracked
    /// files instead. `OWNER/REPO` is short for
    /// `https://github.com/OWNER/REPO.git`. Append `@<branch>` to it, or
    /// `?ref=<branch>` to a URL, to adopt a branch other than the default branch.
    #[usage(long, value_name = "GIT_URL|OWNER/REPO", conflicts = "from")]
    adopt: Option<String>,

    /// Discard this machine's dotfile history and adopt the repository's
    ///
    /// Use it with `--adopt` when the two histories are unrelated. Files that
    /// differ from the repository still stop the adoption until you resolve them,
    /// or add `--take-remote-all` to take the repository's version of each,
    /// with `--keep-local` for the ones to keep as they are here.
    #[usage(long, requires = "adopt")]
    replace_history: bool,

    /// Take the setup repository's version of every existing file that differs while adopting
    ///
    /// The replaced versions are saved first, so `mise dot undo` restores them.
    /// Paths named by `--keep-local` keep this machine's version instead.
    #[usage(long, requires = "adopt")]
    take_remote_all: bool,

    /// Keep this machine's version of a file that differs while adopting
    ///
    /// Repeat it for each file. The file is not written: it is saved on top of
    /// the adopted history, and the next `mise dot sync` shares it, as with
    /// `mise dot pull --keep-local`. Every other file that differs takes the
    /// repository's version, so it needs `--take-remote-all`. A path that
    /// does not differ from the repository is an error.
    #[usage(long, value_name = "PATH", requires = "take_remote_all")]
    keep_local: Vec<PathBuf>,

    /// With `--adopt` and `--dry-run`, print the dotfile plan as JSON
    ///
    /// Prints `{"paths": [...]}` on stdout, one object per path with its
    /// `path`, its `action` (`write`, `create`, `delete`, `keep`,
    /// `permissions`, `skipped`, or `held`), the `reason` a path is held or
    /// skipped, the `conflict` kind of a path held for a conflict (such as
    /// `needs-adoption`), and its `group`. The rest of the preview goes to
    /// stderr, and the bootstrap of the incoming configuration is not
    /// previewed. Only for a setup repository shared with `mise dot origin
    /// set`.
    #[usage(long, requires = ["adopt", "dry_run"])]
    json: bool,

    /// Directory for the `--from` checkout (default: `$MISE_DATA_DIR/bootstrap-repo`)
    #[usage(long, value_name = "DIR", requires = "from")]
    from_dir: Option<PathBuf>,

    /// Link the global config directory to this directory of the `--from` checkout
    ///
    /// mise links its config directory, normally ~/.config/mise, to the
    /// directory, then bootstraps from it, so its `config.toml`,
    /// `config.<env>.toml`, `conf.d/`, and `miserc.toml` are the global config
    /// from this run on. The directory must exist in the checkout, and the
    /// path to it is relative to the checkout and must stay inside it; `.` is
    /// the checkout itself. mise's config directory, where the link goes,
    /// must be missing, empty, or already this link. See
    /// https://mise.jdx.dev/bootstrap/from-repository.html#global-config-elsewhere.
    #[usage(long, value_name = "DIR", requires = "from")]
    config_dir: Option<PathBuf>,

    /// Show the `--from` repository and what it would change, and ask before each step
    ///
    /// mise clones the repository, then shows it, its commit, who signed the
    /// commit according to GitHub, and the role, and asks before it loads any
    /// configuration from it or updates an existing checkout. It then shows what
    /// would change and asks again, or stops there with `--dry-run`. A role is an
    /// environment or a set from `[env_sets]`. Without `-E`, `MISE_ENV` or a
    /// default in the repository or your global config, mise offers those the
    /// repository has. One given with `-E` that neither it nor your own config
    /// has is an error. `--yes` does not answer these questions, and without a
    /// terminal nothing runs. See
    /// https://mise.jdx.dev/bootstrap/from-repository.html#review.
    #[usage(long, requires = "from")]
    review: bool,

    /// Show what would change without changing anything
    ///
    /// Hooks and the `bootstrap` task are printed instead of run. Before a
    /// subcommand, it is the same as that subcommand's own `--dry-run`; a
    /// subcommand that makes changes and cannot preview them fails.
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Skip confirmation prompts
    #[usage(long, short = 'y')]
    yes: bool,

    /// Skip configured repositories with local changes instead of failing
    #[usage(long)]
    skip_dirty: bool,

    /// Replace files that conflict with whole-file dotfile entries, keeping backups in the state directory
    #[usage(long)]
    force_dotfiles: bool,

    /// Skip `restart_when` checks: restart services that need it without waiting
    ///
    /// A service entry with `restart_when` is restarted or stopped only once
    /// its check exits 0, such as one that says it has no work in progress.
    /// With this flag, a service that this run has to restart or stop is
    /// changed right away, interrupting whatever the check waits for. A
    /// service that needs no change is not restarted. See
    /// https://mise.jdx.dev/bootstrap/services.html#restart-when.
    #[usage(long)]
    force_restart: bool,

    /// Remove files that dotfile groups and directory copies deployed but no
    /// active entry deploys now
    ///
    /// The same pruning as `mise dot apply --prune`, run at the end of the
    /// dotfiles phase before its post hook, or after the tools when entries
    /// with `requires_tools` wait for them: files of a group that is no longer
    /// selected or declared, of a directory `copy` entry removed from its config
    /// file, and files that either stopped deploying because of a new `exclude`
    /// or a deleted source. Changed copies stay in place, as do all copies of a
    /// `copy` entry outside of a group whose source directory has no files, and
    /// mise asks before removing anything unless `--yes` is given or there is
    /// no terminal. With `--dry-run`, nothing is removed.
    #[usage(long)]
    prune_dotfiles: bool,

    /// Run only these parts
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

    /// Prompt securely for missing bootstrap secret inputs
    #[usage(long)]
    prompt_secrets: bool,

    /// Environment variables `mise bootstrap remote` forwarded to this run
    ///
    /// Their values are redacted from mise's own output, such as hook command
    /// lines, from the start; what a hook or task prints itself is not. A mise
    /// too old to know the flag refuses it before running anything, so a
    /// forwarded secret never reaches a mise that would print it.
    #[usage(long, hide = true, value_name = "NAME")]
    forwarded_env: Vec<String>,

    /// Ask for `[vars]` entries that declare a `prompt` and have no saved answer
    ///
    /// mise saves each answer under `$MISE_STATE_DIR`, not in any config file,
    /// and never asks for it again. Without a terminal, a var keeps its default. A
    /// `--dry-run` still saves the answers it asks for.
    #[usage(long)]
    prompt_vars: bool,

    /// Save the environments of `-E` or `MISE_ENV` to `miserc.local.toml`
    ///
    /// Writes `env` in the `miserc.local.toml` of mise's config directory, so
    /// later runs, including `mise bootstrap --update`, select the same
    /// environments without `-E`. Names may be sets from `[env_sets]` in
    /// `miserc.toml`. Other keys in the file are kept. Needs `-E` or
    /// `MISE_ENV`, and a `--dry-run` writes nothing.
    #[usage(long)]
    save_env: bool,

    /// Skip these parts
    ///
    /// Repeat the flag or separate parts with commas. Cannot be combined with
    /// `--only`.
    #[usage(long, value_enum, value_name = "PART", delimiter = ',')]
    skip: Vec<BootstrapPartArg>,

    /// Refresh package metadata and update repositories before applying
    ///
    /// Also fast-forwards a checkout that `--from` or `--adopt` reuses. Without
    /// either, fast-forwards the global config when it is a Git checkout with
    /// an upstream, as `--adopt` makes, or links into one, as `--config-dir`
    /// makes, then bootstraps from the new commit. Without `--update`, a
    /// checkout stays at its current commit.
    #[usage(long)]
    update: bool,

    /// Upgrade installed packages and tools as well as installing missing ones
    ///
    /// In the packages phase, runs the equivalent of `mise bootstrap packages
    /// upgrade` after installing; in the tools phase, runs `mise upgrade`
    /// (without `--bump`) after installing. Package pins and tool version
    /// ranges are respected. Tools in `[bootstrap.tools]` for other accounts
    /// get no `mise upgrade` pass; they go through `mise install`, which
    /// installs a newer release of a version such as `latest`. Does not update mise itself, repositories, or
    /// container images, and does not restart services; see `--update` for
    /// repositories and `mise self-update` for mise.
    #[usage(long)]
    upgrade: bool,

    /// Update mise itself first, then run the bootstrap with the new version
    ///
    /// Runs `mise self-update`, then runs this bootstrap again in a new
    /// process, so every phase uses the new mise. If the update fails, nothing
    /// is applied. Combine it with `--upgrade` to update mise, then every
    /// package and tool (`[bootstrap.tools]` gets no `mise upgrade` pass). Skipped by `--dry-run`, and for a subcommand.
    #[usage(long)]
    self_update: bool,
}

/// Warn about `mise bootstrap launchd`, `systemd` and `macos-defaults`, the
/// spellings from before the commands moved under `macos` and `linux`.
fn warn_legacy_bootstrap_command(id: &'static str, legacy: &str, replacement: &str) {
    deprecated_at!(
        "2026.10.4",
        "2027.10.4",
        id,
        "`mise bootstrap {legacy}` is deprecated. Use `mise bootstrap {replacement}` instead."
    );
}

/// Set for a bootstrap that runs after the global config was fast-forwarded,
/// so that run does not fast-forward it again.
const CONFIG_UPDATED_ENV: &str = "__MISE_BOOTSTRAP_CONFIG_UPDATED";
/// Set on the bootstrap `--self-update` starts, which must not update again.
const SELF_UPDATED_ENV: &str = "__MISE_BOOTSTRAP_SELF_UPDATED";

/// Runs this `mise bootstrap` again, after the global config moved to a new
/// commit, so it reads that commit's config from the start. It starts in the
/// directory this one started in, where a relative `--cd` or `MISE_CD`
/// resolves as it did here.
/// Write `env` to the `miserc.local.toml` of mise's config directory, keeping
/// the file's other keys and comments.
fn save_env(names: &[String], dry_run: bool) -> Result<()> {
    if names.is_empty() {
        bail!("--save-env needs the environments to save: pass -E or set MISE_ENV");
    }
    if let Some(name) = names.iter().find(|name| name.contains(['/', '\\'])) {
        bail!("--save-env: {name:?} is not an environment name: it contains a path separator");
    }
    let path = dirs::CONFIG.join("miserc.local.toml");
    if dry_run {
        info!("would save env = {names:?} to {}", path.display_user());
        return Ok(());
    }
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err).wrap_err_with(|| format!("reading {}", path.display_user())),
    };
    let mut doc = content
        .parse::<toml_edit::DocumentMut>()
        .wrap_err_with(|| format!("parsing {}", path.display_user()))?;
    let mut list = toml_edit::Array::new();
    list.extend(names.iter().map(String::as_str));
    doc["env"] = toml_edit::value(list);
    if let Some(parent) = path.parent() {
        crate::file::create_dir_all(parent)?;
    }
    crate::file::write_atomic(&path, doc.to_string())?;
    info!("saved env = {names:?} to {}", path.display_user());
    Ok(())
}

fn rerun_bootstrap_after_config_update() -> Result<()> {
    let args = crate::env::ARGS.read().unwrap().clone();
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(args.iter().skip(1))
        .env(CONFIG_UPDATED_ENV, "1");
    if let Some(cwd) = crate::env::original_cwd() {
        command.current_dir(cwd);
    }
    let status = command.status()?;
    if !status.success() {
        bail!("bootstrap from the updated global config failed with {status}");
    }
    Ok(())
}

fn rerun_bootstrap_with_new_mise() -> Result<()> {
    let args = crate::env::ARGS.read().unwrap().clone();
    let mut command = Command::new(&*crate::env::MISE_BIN);
    command.args(args.iter().skip(1)).env(SELF_UPDATED_ENV, "1");
    if let Some(cwd) = crate::env::original_cwd() {
        command.current_dir(cwd);
    }
    let status = command.status()?;
    if !status.success() {
        bail!("bootstrap with the updated mise failed with {status}");
    }
    Ok(())
}

/// `config`, once every `[bootstrap.repeat]` block in it expands. A block that
/// does not would otherwise declare nothing, so the full run checks the first
/// config and each one a dotfiles pass reloads or simulates before using it.
fn checked(config: Arc<Config>) -> Result<Arc<Config>> {
    system::repeat::check(&*config)?;
    Ok(config)
}

/// Whole-file `[dotfiles]` entries, and edits.
type DotfileEntries = (
    Vec<system::files::FileRequest>,
    Vec<system::edits::EditRequest>,
);

/// The entries that wait for the tools. A dry run can ask this of a
/// configuration it simulates.
fn waiting_entries(config: &Config) -> Result<DotfileEntries> {
    Ok(split_entries(config)?.late)
}

/// The entries of a configuration, which a dry run may have simulated, by
/// whether they wait for the tools.
fn split_entries(config: &Config) -> Result<system::files::SplitByTools> {
    system::files::skipping_unresolved(|| {
        Ok(system::files::split_by_tools(
            system::files::files_from_config(config)?,
            system::edits::edits_from_config(config)?,
        ))
    })
}

/// The configuration that a dry run of the dotfiles step before the tools
/// arrives at, and the entries it applies. As there, mise's own configuration
/// is written first, and then what the new one declares.
fn simulate_early_dotfiles(
    config: &Arc<Config>,
    texts: &mut DryRunTexts,
) -> Result<(Arc<Config>, DotfileEntries)> {
    let early = |config: &Config| -> Result<DotfileEntries> { Ok(split_entries(config)?.early) };
    // both passes read the files into the configuration on disk, as that step does
    let mut simulate = |base: &Config, (files, edits): &DotfileEntries| {
        let simulated = simulate_dotfiles_dry_run(base, files, edits, texts)?;
        checked(config.with_bootstrap_dry_run_config_files(simulated, &texts.changes)?)
    };
    let (files, mut edits) = early(config)?;
    let files =
        system::files::with_dependencies(&files, |req| is_config_target(config, &req.target));
    edits.retain(|req| is_config_target(config, &req.path));
    let first = (files, edits);
    let base = simulate(config, &first)?;
    let done = first
        .0
        .iter()
        .map(|req| format!("{req:?}"))
        .chain(first.1.iter().map(|req| format!("{req:?}")))
        .collect::<HashSet<_>>();
    let mut rest = early(&base)?;
    rest.0.retain(|req| !done.contains(&format!("{req:?}")));
    rest.1.retain(|req| !done.contains(&format!("{req:?}")));
    let simulated = simulate(&base, &rest)?;
    let entries = ([first.0, rest.0].concat(), [first.1, rest.1].concat());
    Ok((simulated, entries))
}

/// Which `[dotfiles]` entries a dotfiles step applies.
enum DotfilesStep {
    /// all but the ones that wait for `[tools]`
    BeforeTools,
    /// the ones with `requires_tools`, what waits with them, and any other that
    /// is not among those the first step applied. An account's part reads which
    /// they are from a file, as the first step was another process.
    AfterTools(Option<DotfileEntries>),
}

/// The configuration after a dotfiles step.
struct AppliedDotfiles {
    config: Arc<Config>,
    /// the files a dry run simulates it from
    dry_run_config_files: Option<config::ConfigMap>,
    /// the secrets read for a configuration that the step wrote
    secrets: Option<system::secrets::SecretValues>,
    entries: DotfileEntries,
    /// whether the prune was left to the step after the tools
    prune_pending: bool,
    /// Entries wait for the tools.
    waiting: bool,
}

impl Bootstrap {
    /// `mise bootstrap dotfiles watch`, the watcher under its other name.
    ///
    /// A setup source alongside a subcommand is rejected by `run`, so an
    /// invocation carrying one is not a watcher starting, whatever it names.
    /// The dotfile watcher, and the launcher a Windows user service's task
    /// starts. Both are started by a service manager with nobody reading
    /// their output, and on Windows both are handed a console whose window
    /// has to go before anything slow happens — the window can be closed,
    /// and closing it kills the process behind it.
    pub(crate) fn runs_unattended(&self) -> bool {
        self.from.is_none()
            && self.adopt.is_none()
            && match &self.command {
                Some(Commands::Dotfiles(cmd)) => cmd.is_watch(),
                Some(Commands::ServiceExec(_)) => true,
                _ => false,
            }
    }
}

#[derive(Debug, usage_rs::Subcommands)]
enum Commands {
    #[usage(name = "__apply-account-plan", hide = true)]
    ApplyAccountPlan(BootstrapApplyAccountPlan),
    #[usage(name = "__account-tools-plan", hide = true)]
    AccountToolsPlan(BootstrapAccountToolsPlan),
    #[usage(name = "__apply-service-plan", hide = true)]
    ApplyServicePlan(BootstrapApplyServicePlan),
    #[usage(name = "__apply-firewall-plan", hide = true)]
    ApplyFirewallPlan(BootstrapApplyFirewallPlan),
    #[usage(name = "__apply-system-plan", hide = true)]
    ApplySystemPlan(BootstrapApplySystemPlan),
    #[usage(name = "__inspect-system-files", hide = true)]
    InspectSystemFiles(BootstrapInspectSystemFiles),
    #[usage(name = "__inspect-firewall-plan", hide = true)]
    InspectFirewallPlan(BootstrapInspectFirewallPlan),
    #[usage(name = "__read-authorized-keys", hide = true)]
    ReadAuthorizedKeys(BootstrapReadAuthorizedKeys),
    #[usage(name = "__ssh-hardware-key", hide = true)]
    SshHardwareKey(BootstrapSshHardwareKey),
    #[usage(name = "__install-command-line-tools", hide = true)]
    InstallCommandLineTools(BootstrapInstallCommandLineTools),
    #[usage(name = "__service-exec", hide = true)]
    ServiceExec(BootstrapServiceExec),
    #[usage(name = "__as-user", hide = true)]
    AsUser(as_user::BootstrapAsUser),
    #[usage(name = "__run-hook", hide = true)]
    RunHook(as_user::BootstrapRunHook),
    Accounts(BootstrapAccounts),
    #[usage(hide = true)]
    ConfigRoots(BootstrapConfigRoots),
    Compose(BootstrapCompose),
    // The same commands as `mise dotfiles`, which is the documented spelling.
    #[usage(hide = true)]
    Dotfiles(Dotfiles),
    Files(BootstrapFiles),
    Firewall(BootstrapFirewall),
    Health(health::Health),
    #[usage(hide = true)]
    Launchd(BootstrapLaunchdCompat),
    Linux(BootstrapLinux),
    Macos(BootstrapMacos),
    #[usage(hide = true)]
    MacosDefaults(BootstrapMacosDefaultsCompat),
    #[usage(name = "mise-shell-activate", alias = "shell")]
    MiseShellActivate(BootstrapShell),
    Offer(pairing::Offer),
    Packages(BootstrapPackages),
    Plan(BootstrapPlan),
    Plugins(BootstrapPlugins),
    Pull(pull::BootstrapPull),
    Remote(Box<BootstrapRemote>),
    Repos(BootstrapRepos),
    Secrets(BootstrapSecrets),
    Services(BootstrapServices),
    Settings(BootstrapSettings),
    Setup(pairing::Setup),
    Ssh(BootstrapSsh),
    Status(BootstrapStatus),
    #[usage(hide = true)]
    Systemd(BootstrapSystemdCompat),
    Unapply(BootstrapUnapply),
    User(BootstrapUser),
}

impl Bootstrap {
    /// Identify local lookup so dispatch can bypass bootstrap configuration and hooks.
    pub(super) fn is_packages_where(&self) -> bool {
        matches!(
            self.command,
            Some(Commands::Packages(BootstrapPackages {
                command: BootstrapPackagesCommands::Where(_),
            }))
        )
    }

    /// Whether this is the query completion starts, which nobody typed.
    pub(super) fn is_completion_query(&self) -> bool {
        matches!(
            &self.command,
            Some(Commands::Packages(BootstrapPackages {
                command: BootstrapPackagesCommands::Status(status),
            })) if status.complete
        )
    }

    pub(super) fn is_dry_run(&self) -> bool {
        self.dry_run
    }

    pub(super) fn inherit_root_flags(&mut self, dry_run: bool, yes: bool) {
        self.dry_run |= dry_run;
        self.yes |= yes;
    }

    #[cfg(test)]
    pub(super) fn inherited_root_flags(&self) -> (bool, bool) {
        (self.dry_run, self.yes)
    }

    pub(crate) async fn run(self) -> Result<()> {
        system::restart_gate::set_force(self.force_restart);
        // Dotfiles subcommands handle their own notices; in particular,
        // a background watcher must leave them for a foreground command.
        let deliver_notices = self.command.is_none();
        if deliver_notices {
            system::history::notices::drain();
        }
        let result = self.run_with_notices().await;
        if deliver_notices {
            system::history::notices::drain();
        }
        result
    }

    async fn run_with_notices(mut self) -> Result<()> {
        // read as early as this command can, ahead of a config another apply may outdate
        let pending_on_change = system::on_change::snapshot();
        // `--from` and `--adopt` hand the flag to the full run they start in the
        // checkout, so only a subcommand can't use it.
        if self.prompt_vars && self.command.is_some() {
            bail!("--prompt-vars only applies to a full `mise bootstrap` run, not a subcommand");
        }
        if self.save_env && self.command.is_some() {
            bail!("--save-env only applies to a full `mise bootstrap` run, not a subcommand");
        }
        // before an update of mise too: without a terminal nothing happens
        if self.review {
            review::require_terminal()?;
        }
        // The new mise runs everything, so this process updates it and hands
        // the whole command over. The binary is started by its path: this
        // process's own executable has just been replaced.
        if self.self_update
            && self.command.is_none()
            && !self.dry_run
            && std::env::var_os(SELF_UPDATED_ENV).is_none()
        {
            super::self_update::update_now().await?;
            return rerun_bootstrap_with_new_mise();
        }
        // A full run with --update first fast-forwards a global config that is
        // a Git checkout, or links into one. New commits can change miserc.toml
        // and the environments, which this process has already read, so the
        // bootstrap then runs again in a process of its own.
        if self.update
            && self.from.is_none()
            && self.adopt.is_none()
            && self.command.is_none()
            && std::env::var_os(CONFIG_UPDATED_ENV).is_none()
            && let Some(checkout) = global_config_checkout()?
            && self.update_global_config_checkout(&checkout).await?
        {
            return rerun_bootstrap_after_config_update();
        }
        // Every subcommand, not just the full run, applies less than project
        // config declares in safe mode; say so up front.
        if Settings::safe_mode()
            && let Ok(config) = Config::get().await
        {
            super::dotfiles::warn_if_ignored_in_safe_mode(&config);
        }
        warn_legacy_part_aliases(&self.only, &self.skip);
        if self.from.is_some() || self.adopt.is_some() {
            if self.command.is_some() {
                let flag = if self.adopt.is_some() {
                    "--adopt"
                } else {
                    "--from"
                };
                bail!("{flag} cannot be used with a bootstrap subcommand");
            }
            return self.run_from().await;
        }
        if let Some(mut command) = self.command.take() {
            // The initial SSH account applies just accounts and authorized
            // keys. Let both see the staged folders without publishing them
            // into that account's own configuration.
            let _handover = if matches!(&command, Commands::Accounts(_) | Commands::Ssh(_))
                && std::env::var_os(system::remote::CONF_D_PACKAGE).is_some()
            {
                conf_d::prepare(true, false, self.yes).await?
            } else {
                None
            };
            if self.dry_run {
                command.inherit_dry_run()?;
            }
            if let Commands::Files(files) = &mut command {
                files.set_pending_on_change(pending_on_change);
            }
            return command.run().await;
        }
        if self.save_env {
            let args = crate::env::ARGS.read().unwrap().clone();
            save_env(
                &crate::env::explicit_environment(&args).unwrap_or_default(),
                self.dry_run,
            )?;
        }
        if self.prompt_vars {
            crate::config::env_directive::prompt::enable();
        }
        let folders = conf_d::prepare(self.dry_run, self.update, self.yes).await?;
        if self.prompt_vars && folders.is_none() {
            // Anything that ran before this point (such as tool purgatory cleanup)
            // may have cached config whose vars never had the chance to prompt.
            Config::reset().await?;
        }
        let restart_result = restart_report::claim()?;
        let generation = OperationScope::begin("bootstrap", self.dry_run).await?;
        let mut result = self.run_phases(pending_on_change).await;
        if !system::bootstrap_user::running_as_user() {
            // a sudo grant an interrupted `bootstrap remote --initial-user`
            // run could not remove goes at the end, however the run went: it
            // may be the only sudo this run had to do its work with. A run
            // that leaves it in place has not succeeded
            if let Err(error) = system::first_run_grant::clean_up(self.dry_run) {
                if result.is_ok() {
                    result = Err(error);
                } else {
                    warn!("{error:#}");
                }
            }
        }
        generation.refresh_tracked().await;
        // while the operation lock is held, so a run that starts after this
        // one never has its record overwritten by this one's.
        // A declined prompt (Compose, say) lets the run go on without that
        // work, so the record would claim changes that were never made
        if let Ok(summary) = &result
            && !self.dry_run
            && !is_declined(summary)
            && !crate::ui::prompt::any_declined()
        {
            last_applied_record::write(
                self.only
                    .iter()
                    .map(|arg| bootstrap_part_name(&arg.part))
                    .collect(),
                self.skip
                    .iter()
                    .map(|arg| bootstrap_part_name(&arg.part))
                    .collect(),
            )
            .await;
        }
        if result.is_err() && !self.dry_run && folders.is_some() {
            warn!(
                "the prepared conf.d selection remains active in {}",
                crate::config::conf_d::index_path().display()
            );
        }
        let error = result.as_ref().err().map(|err| format!("{err:#}"));
        generation.finish(error, result.as_ref().ok().cloned());
        // a complete run applied the declarations that arrived through
        // sync; a declined, partial, or dry run did not
        if let Ok(summary) = &result
            && !self.dry_run
            && !is_declined(summary)
            && self.only.is_empty()
            && self.skip.is_empty()
        {
            system::history::sync::run::bootstrap_completed();
        }
        result?;
        restart_report::finish(restart_result)
    }

    /// Every bootstrap part in order. Returns what ran for the generation
    /// record; declined prompts end the run early with a note.
    async fn run_phases(&self, pending_on_change: system::on_change::Snapshot) -> Result<Summary> {
        let mut config = checked(Config::get().await?)?;
        let mut hooks = system::hooks_from_config(&config);
        let skip = self.skip_parts();
        if self.prune_dotfiles && !skip.contains(&BootstrapPart::Dotfiles) {
            // before any phase changes anything, like `mise dot apply --prune`
            super::dotfiles::ensure_prune_sees_every_group(&config)?;
        }
        let summary = Summary { message: None };
        // as root on behalf of an account (pull mode's `user`), the account's
        // parts run as the account; in the mise running one of them, only the
        // account's share of a part applies
        let as_user = system::bootstrap_user::BootstrapUser::from_env()?;
        let in_user_part = system::bootstrap_user::running_as_user();
        if bootstrap_hooks_enabled() {
            let run = |hook: &&hooks::BootstrapHook| !skip.contains(&hook_part(hook.phase));
            hooks::check_accounts(hooks.iter().filter(run))?;
        }
        let part_flags = as_user::PartFlags {
            dry_run: self.dry_run,
            update: self.update,
            upgrade: self.upgrade,
            skip_dirty: self.skip_dirty,
            prune_dotfiles: self.prune_dotfiles,
            after_tools: false,
        };
        let accounts_enabled = !skip.contains(&BootstrapPart::Accounts);
        let files_enabled = !skip.contains(&BootstrapPart::Files);
        let configured_accounts =
            if accounts_enabled || (system::accounts::SUPPORTED && files_enabled) {
                Some(system::accounts::prepare_requests_from_config(&config)?)
            } else {
                None
            };
        let managed_accounts = accounts_enabled.then(|| {
            configured_accounts
                .as_ref()
                .expect("enabled accounts were prepared")
        });
        system::secrets::redact_forwarded(&config, &self.forwarded_env);
        let secrets = system::secrets::resolve(&config, self.prompt_secrets)?;
        if !self.dry_run {
            last_applied_record::capture_steps(&config, &secrets, &skip).await;
        }
        // rendered once, here, and applied after every check below
        let host_settings = if skip.contains(&BootstrapPart::Settings) || in_user_part {
            None
        } else {
            Some(system::host_settings::from_config(&config)?).filter(|host| !host.is_empty())
        };
        // an account's part after the tools checks only its own entries, there
        if !self.dry_run
            && !skip.contains(&BootstrapPart::Dotfiles)
            && !(in_user_part && as_user::after_tools())
        {
            // what waits for the tools is checked once they are installed
            let files = system::files::files_from_config(&config)?;
            system::files::validate_composed_file_footprints(&files)?;
            let (files, _) = system::files::split_by_tools(files, vec![]).early;
            // dotfiles are rendered after the host step, so check them with the name it sets
            match host_settings
                .as_ref()
                .and_then(system::host_settings::planned_hostname)
            {
                Some(hostname) => system::host_context::with_hostname(&hostname, || {
                    system::files::preflight_templates(&config, &files, &secrets)
                })?,
                None => system::files::preflight_templates(&config, &files, &secrets)?,
            }
        }
        // the files phases run `on_change` only when they have entries, so drop
        // the pending commands of removed declarations here
        if files_enabled && !self.dry_run {
            system::on_change::forget_undeclared_entries(&config, &pending_on_change);
        }
        // a dry run changes nothing, so a template whose secret is unavailable
        // is reported as not inspected, as `mise bootstrap plan` does
        let mut not_inspected_files = vec![];
        let managed_system_files = if !files_enabled {
            None
        } else if self.dry_run {
            let (files, directories, unavailable) =
                system::managed_files::prepare_status_requests_from_config(&config, &secrets)?;
            not_inspected_files = unavailable;
            Some((files, directories))
        } else {
            Some(system::managed_files::prepare_requests_from_config(
                &config, &secrets,
            )?)
        };
        let (pre_packages_not_inspected, post_packages_not_inspected): (Vec<_>, Vec<_>) =
            not_inspected_files.into_iter().partition(|resource| {
                resource.phase == Some(system::managed_files::ManagedFilePhase::PrePackages)
            });
        // Whether an owner or group exists is checked by the files step, after
        // the accounts, packages, and hooks that run before it may create it.
        // A bootstrap account that cannot exist by then fails now.
        if let Some((files, directories)) = &managed_system_files {
            system::managed_files::validate_account_principals(
                files,
                directories,
                configured_accounts.as_ref(),
                accounts_enabled,
            )?;
        }
        let services_enabled = !skip.contains(&BootstrapPart::Services);
        let notifications_configured =
            managed_system_files
                .as_ref()
                .is_some_and(|(files, directories)| {
                    files.iter().any(|file| !file.notify.is_empty())
                        || directories
                            .iter()
                            .any(|directory| !directory.notify.is_empty())
                });
        let configured_services = if services_enabled || notifications_configured {
            Some(system::services::prepare_requests_from_config(&config)?)
        } else {
            None
        };
        // applied after the plugin packages and settings, from the config as it is then, but a
        // mistake in them is reported before anything changes
        let plugin_services = if services_enabled || notifications_configured {
            system::plugin_services::requests_from_config(&config)?
        } else {
            vec![]
        };
        if services_enabled && !in_user_part {
            system::plugin_services::ensure_enabled(&plugin_services)?;
        }
        if notifications_configured {
            let (files, directories) = managed_system_files
                .as_ref()
                .expect("configured notifications came from managed files");
            let services = configured_services
                .as_ref()
                .expect("configured notifications prepared services");
            let user_services = system::services_common::user_service_names(&config)?;
            system::services::validate_notifications(
                files,
                directories,
                services,
                &plugin_services,
                &user_services,
            )?;
        }
        let mut managed_services =
            services_enabled.then_some(configured_services.unwrap_or_default());
        let user_services = if services_enabled {
            system::user_services::requests_from_config(&config)?
        } else {
            vec![]
        };
        let windows_environment =
            if skip.contains(&BootstrapPart::WindowsEnvironment) || in_user_part {
                None
            } else {
                Some(system::windows_environment::from_config(&config)?)
                    .filter(|environment| !environment.is_empty())
            };
        let mut managed_firewall = if skip.contains(&BootstrapPart::Firewall) {
            None
        } else {
            system::firewall::prepare_request_from_config(&config)?
        };
        // Refuse a lockout-prone firewall before applying anything else.
        // A dry run reports it as unknown instead.
        if !self.dry_run
            && let Some(firewall) = &managed_firewall
        {
            system::firewall::validate_request(firewall)?;
        }
        let mut managed_compose = if skip.contains(&BootstrapPart::Compose) {
            None
        } else {
            let projects = system::compose::prepare_requests_from_config(&config)?;
            if !self.dry_run {
                system::compose::preflight_secrets(&config, &secrets, &projects)?;
            }
            Some(projects)
        };
        let dry_run_compose_actions = if self.dry_run
            && managed_compose
                .as_ref()
                .is_some_and(|projects| !projects.is_empty())
        {
            let plan = system::resources::plan(
                &config,
                &secrets,
                system::resources::PlanParts {
                    firewall: !skip.contains(&BootstrapPart::Firewall),
                    host: !skip.contains(&BootstrapPart::Settings) && !in_user_part,
                    windows_environment: !skip.contains(&BootstrapPart::WindowsEnvironment)
                        && !in_user_part,
                    compose: true,
                    on_change: false,
                    plugin_services: false,
                },
                system::managed_files::PlannedPrincipals::CheckedByFilesStep,
            )
            .await?;
            let output = plan.output()?;
            let resources = output
                .resources
                .iter()
                .map(|resource| {
                    (
                        resource.id.clone(),
                        (resource.action, resource.depends_on.clone()),
                    )
                })
                .collect::<HashMap<_, _>>();
            output
                .resources
                .into_iter()
                .filter(|resource| resource.id.kind == "compose")
                .filter(|resource| {
                    !bootstrap_prediction_has_skipped_change(
                        &resource.id,
                        &resources,
                        &skip,
                        &mut HashSet::new(),
                    )
                })
                .map(|resource| (resource.id.name.clone(), resource.action))
                .collect()
        } else {
            HashMap::new()
        };
        let mut follow_up = BootstrapFollowUp::new(self.dry_run);
        // failed `[bootstrap.settings.macos.expect]` checks, and settings mise
        // could not write: reported once everything else has run, since they
        // take a person to fix
        let mut host_check_error = None;
        let mut notified_services = system::services::ServiceNotifications::default();
        let mut dry_run_config_files = None;
        let mut simulated_bodies = DryRunTexts::default();
        let mut post_packages_ran = false;

        // first of the changes, after every check above, so the rest of the run, its logs, and the
        // services it starts see the machine's own name and timezone. Files, services and Compose
        // prepared above were rendered with the name the run started with; dotfiles and hooks
        // render when they run, after this.
        if skip.contains(&BootstrapPart::Settings) {
            debug!("bootstrap: host settings skipped");
        } else if in_user_part {
            debug!("bootstrap: host settings are applied by the root bootstrap");
        } else if let Some(host) = &host_settings {
            info!("bootstrap: host");
            system::host_settings::apply(host, self.dry_run)?;
        }

        // turned off at the end of the run, which may still need the user managers
        let mut linger_off = system::accounts::HeldLinger::default();
        let allow_pending_accounts = if let Some(accounts) = managed_accounts {
            if accounts.groups.is_empty() && accounts.users.is_empty() {
                debug!("bootstrap: no [bootstrap.groups] or [bootstrap.users] configured");
                true
            } else {
                info!("bootstrap: accounts");
                let mut accounts = accounts.clone();
                if !self.dry_run {
                    linger_off = accounts.hold_linger_off();
                }
                system::accounts::apply(&accounts, self.dry_run, self.yes)?
            }
        } else {
            debug!("bootstrap: accounts skipped");
            false
        };

        // before plugins and packages: brew taps clone with git, and formulae
        // that build from source need clang
        if skip.contains(&BootstrapPart::Packages) {
            debug!("bootstrap: command line tools skipped with packages");
        } else if in_user_part {
            debug!("bootstrap: command line tools are installed by the root bootstrap");
        } else if cfg!(target_os = "macos") && system::command_line_tools_from_config(&config) {
            info!("bootstrap: xcode command line tools");
            system::command_line_tools::apply(self.dry_run)?;
        }

        if skip.contains(&BootstrapPart::Plugins) {
            debug!("bootstrap: package plugins skipped");
        } else {
            apply_bootstrap_plugins(&config, self.dry_run).await?;
        }

        if let Some((files, directories)) = &managed_system_files {
            let mut files = files
                .iter()
                .filter(|file| file.phase == system::managed_files::ManagedFilePhase::PrePackages)
                .cloned()
                .collect::<Vec<_>>();
            let mut directories = directories
                .iter()
                .filter(|directory| {
                    directory.phase == system::managed_files::ManagedFilePhase::PrePackages
                })
                .cloned()
                .collect::<Vec<_>>();
            if !files.is_empty()
                || !directories.is_empty()
                || !pre_packages_not_inspected.is_empty()
            {
                info!("bootstrap: system files (pre-packages)");
                system::managed_files::inspect_requests(&mut files, &mut directories)?;
                let report = system::managed_files::apply_with_accounts(
                    &files,
                    &directories,
                    configured_accounts.as_ref(),
                    allow_pending_accounts,
                    system::managed_files::MissingPrincipals::Fail,
                    system::managed_files::ApplyMode::new(
                        self.dry_run,
                        &pre_packages_not_inspected,
                    ),
                    self.yes,
                )?;
                system::on_change::run(
                    &config,
                    &files,
                    &directories,
                    &report,
                    self.dry_run,
                    bootstrap_hooks_enabled(),
                    &pending_on_change,
                )
                .await?;
                notified_services.extend(report.notified_services);
            }
        }

        // Installing a package or running a hook can create an account that
        // a post-packages file is owned by. A dry run does neither, so it
        // cannot tell a typo from such an account and only warns.
        let mut packages_may_create_accounts = false;
        if skip.contains(&BootstrapPart::Packages) {
            debug!("bootstrap: system packages skipped");
        } else {
            self.run_hooks(&config, &hooks, BootstrapHookPhase::PrePackages)
                .await?;
            let all_mgrs = system::packages_from_config(&config)?;
            let has_plugin_packages = all_mgrs
                .iter()
                .any(|mp| mp.manager.is_plugin() && !mp.disabled)
                || (self.dry_run
                    && !system::pending_plugin_packages_from_config(&config).is_empty());
            let (user_mgrs, mgrs): (Vec<_>, Vec<_>) = all_mgrs
                .into_iter()
                .filter(|mp| !mp.manager.is_plugin())
                .partition(|mp| {
                    (as_user.is_some() || in_user_part)
                        && system::bootstrap_user::is_user_manager(mp.manager.name())
                });
            // the account's managers run as the account, root's as root
            let (mgrs, user_mgrs) = if in_user_part {
                (user_mgrs, vec![])
            } else {
                (mgrs, user_mgrs)
            };
            let has_system_packages = mgrs.iter().chain(&user_mgrs).any(|mp| !mp.disabled);
            if mgrs.is_empty() && user_mgrs.is_empty() {
                debug!("bootstrap: no [bootstrap.packages] configured, skipping");
            }
            if !mgrs.is_empty() {
                info!("bootstrap: system packages");
                follow_up.add_package_skips(&mgrs).await;
                self.run_package_actions(mgrs).await?;
            }
            if let Some(user) = &as_user
                && user_mgrs.iter().any(|mp| !mp.disabled)
            {
                as_user::run_part(user, BootstrapPart::Packages, part_flags)?;
            }
            if !has_plugin_packages {
                self.run_hooks(&config, &hooks, BootstrapHookPhase::PostPackages)
                    .await?;
                post_packages_ran = true;
            }
            packages_may_create_accounts = has_system_packages
                || bootstrap_hooks_enabled()
                    && hooks.iter().any(|hook| {
                        hook.phase == BootstrapHookPhase::PrePackages
                            || (post_packages_ran && hook.phase == BootstrapHookPhase::PostPackages)
                    });
        }

        if skip.contains(&BootstrapPart::Files) {
            debug!("bootstrap: system files skipped");
        } else {
            let (mut files, mut directories) = managed_system_files
                .as_ref()
                .expect("system files were preflighted when not skipped")
                .clone();
            files
                .retain(|file| file.phase == system::managed_files::ManagedFilePhase::PostPackages);
            directories.retain(|directory| {
                directory.phase == system::managed_files::ManagedFilePhase::PostPackages
            });
            system::managed_files::inspect_requests(&mut files, &mut directories)?;
            if files.is_empty() && directories.is_empty() && post_packages_not_inspected.is_empty()
            {
                debug!("bootstrap: no [bootstrap.files] or [bootstrap.directories] configured");
            } else {
                info!("bootstrap: system files");
                let missing_principals = if self.dry_run && packages_may_create_accounts {
                    system::managed_files::MissingPrincipals::MayBeCreatedEarlier
                } else {
                    system::managed_files::MissingPrincipals::Fail
                };
                let report = system::managed_files::apply_with_accounts(
                    &files,
                    &directories,
                    configured_accounts.as_ref(),
                    allow_pending_accounts,
                    missing_principals,
                    system::managed_files::ApplyMode::new(
                        self.dry_run,
                        &post_packages_not_inspected,
                    ),
                    self.yes,
                )?;
                system::on_change::run(
                    &config,
                    &files,
                    &directories,
                    &report,
                    self.dry_run,
                    bootstrap_hooks_enabled(),
                    &pending_on_change,
                )
                .await?;
                notified_services.extend(report.notified_services);
            }
        }

        if skip.contains(&BootstrapPart::Ssh) {
            debug!("bootstrap: ssh skipped");
        } else if system::ssh::configured(&config)? {
            info!("bootstrap: ssh");
            let requests = system::ssh::requests_from_config(&config)?;
            system::ssh::apply(&requests, self.dry_run, self.yes, false)?;
        } else {
            debug!("bootstrap: no [bootstrap.ssh] configured");
        }

        // after packages, whose installers may add Path entries of their own, and before services
        if skip.contains(&BootstrapPart::WindowsEnvironment) {
            debug!("bootstrap: Windows environment skipped");
        } else if in_user_part {
            debug!("bootstrap: the Windows environment is applied by the root bootstrap");
        } else if let Some(environment) = &windows_environment {
            info!("bootstrap: windows-environment");
            system::windows_environment::apply(environment, self.dry_run)?;
        } else {
            debug!("bootstrap: no [bootstrap.windows.environment] configured");
        }

        if let Some(services) = &mut managed_services {
            let mut gated_services = system::services::GatedServices::default();
            // what the account's own service manager runs is the account's
            let mut account_units = 0;
            if as_user.is_some() || in_user_part {
                let all = services.len();
                services.retain(|service| service.is_user_unit() == in_user_part);
                account_units = all - services.len();
            }
            if in_user_part && as_user::after_tools() {
                services.clear();
            }
            system::services::inspect_requests(services);
            if services.is_empty() {
                debug!("bootstrap: no [bootstrap.services] configured");
            } else {
                if in_user_part {
                    info!("bootstrap: existing user units");
                } else {
                    info!("bootstrap: system services");
                }
                let mut activity = mise_ui::activity::Activity::start("System services", None);
                gated_services = system::services::apply_with_notifications(
                    services,
                    &notified_services,
                    self.dry_run,
                    self.yes,
                )
                .inspect_err(|_| {
                    if let Some(activity) = activity.take() {
                        activity.finish(false);
                    }
                })?
                .on_complete(move |success| {
                    if let Some(activity) = activity {
                        activity.finish(success);
                    }
                });
            }
            let early = user_services
                .iter()
                .filter(|request| !request.requires_tools)
                .cloned()
                .collect::<Vec<_>>();
            // System services that wait for `restart_when` are applied after
            // the user services, so that a busy one holds none of them up.
            let user = if let Some(user) = &as_user {
                let count = account_units + early.len();
                as_user::run_service_part(
                    user,
                    BootstrapPart::Services,
                    part_flags,
                    count,
                    &mut follow_up,
                )
            } else if in_user_part && as_user::after_tools() {
                debug!("bootstrap: only the user services that wait for tools");
                Ok(())
            } else {
                apply_user_services(&early, self.dry_run, self.yes, Some(&mut follow_up)).await
            };
            gated_services.wait_after(user)?;
        } else {
            debug!("bootstrap: services skipped");
        }

        if skip.contains(&BootstrapPart::Firewall) {
            debug!("bootstrap: firewall skipped");
        } else if let Some(firewall) = &mut managed_firewall {
            system::firewall::inspect_request(firewall)?;
            info!("bootstrap: firewall");
            system::firewall::apply(firewall, self.dry_run, self.yes)?;
        } else {
            debug!("bootstrap: no firewall configured");
        }

        if let Some(projects) = &mut managed_compose {
            system::compose::inspect_requests(&config, &secrets, projects);
            if projects.is_empty() {
                debug!("bootstrap: no [bootstrap.compose] configured");
            } else {
                info!("bootstrap: compose projects");
                system::compose::apply_with_dry_run_actions(
                    projects,
                    &dry_run_compose_actions,
                    self.dry_run,
                    self.yes,
                )?;
            }
        } else {
            debug!("bootstrap: compose projects skipped");
        }

        // a repository cloned into the account's copy of the checkout can hold
        // mise configuration, which root does not see
        let mut cloned_into_copy = false;
        if skip.contains(&BootstrapPart::Repos) {
            debug!("bootstrap: repos skipped");
        } else {
            self.run_hooks(&config, &hooks, BootstrapHookPhase::PreRepos)
                .await?;
            let repos = system::repos_from_config(&config);
            if let Some(user) = as_user.as_ref().filter(|_| !repos.is_empty()) {
                as_user::run_part(user, BootstrapPart::Repos, part_flags)?;
                let checkout = std::env::current_dir()?;
                cloned_into_copy =
                    !self.dry_run && repos.iter().any(|repo| repo.path.starts_with(&checkout));
            } else if repos.is_empty() {
                debug!("bootstrap: no [bootstrap.repos] configured, skipping");
            } else {
                info!("bootstrap: repos");
                if self.update {
                    install::update_repos(repos, self.dry_run, self.yes, self.skip_dirty).await?;
                } else {
                    install::apply_repos(repos, self.dry_run, self.yes, self.skip_dirty).await?;
                }
            }
            self.run_hooks(&config, &hooks, BootstrapHookPhase::PostRepos)
                .await?;
        }

        let mut dotfile_secrets = None;
        let mut early_entries = None;
        // the account's configuration has dotfiles that wait for the tools,
        // which root's may not
        let mut account_waits = false;
        // entries waited for the tools, even if a hook has since changed that:
        // the step before the tools left them out
        let mut waited = in_user_part && as_user::after_tools();
        let mut prune_pending = self.prune_dotfiles && in_user_part && as_user::after_tools();
        if skip.contains(&BootstrapPart::Dotfiles) {
            debug!("bootstrap: dotfiles skipped");
            if !self.dry_run {
                config = checked(Config::reset().await?)?;
                hooks = system::hooks_from_config(&config);
            }
        } else if let Some(user) = &as_user {
            self.run_hooks(&config, &hooks, BootstrapHookPhase::PreDotfiles)
                .await?;
            let (files, edits) = system::files::split_by_tools(
                system::files::files_from_config(&config)?,
                system::edits::edits_from_config(&config)?,
            )
            .early;
            // a prune removes the account's dotfiles that are no longer declared
            // and an apply drops what mise recorded for merges that are gone
            if files.is_empty()
                && edits.is_empty()
                && !self.prune_dotfiles
                && !cloned_into_copy
                && (self.dry_run || !as_user::has_merge_records(user))
            {
                debug!("bootstrap: no [dotfiles] entries configured, skipping");
            } else {
                account_waits = as_user::run_early_dotfiles(user, part_flags)?;
            }
            // as in the branch below: a hook may have changed root's config
            if !self.dry_run {
                config = checked(Config::reset().await?)?;
                hooks = system::hooks_from_config(&config);
                // the account's part leaves the prune to the step after the tools
                // when entries wait for them, even if a hook then drops those
                let (files, edits) = system::files::split_by_tools(
                    system::files::files_from_config(&config)?,
                    system::edits::edits_from_config(&config)?,
                )
                .late;
                prune_pending = self.prune_dotfiles && !(files.is_empty() && edits.is_empty());
            }
            self.run_hooks(&config, &hooks, BootstrapHookPhase::PostDotfiles)
                .await?;
        } else if in_user_part && as_user::after_tools() {
            debug!("bootstrap: only the dotfiles that wait for tools");
        } else {
            self.run_hooks(&config, &hooks, BootstrapHookPhase::PreDotfiles)
                .await?;
            let Some(applied) = Box::pin(self.dotfiles_step(
                &config,
                &secrets,
                &mut simulated_bodies,
                DotfilesStep::BeforeTools,
            ))
            .await?
            else {
                return Ok(declined());
            };
            config = applied.config;
            dotfile_secrets = applied.secrets;
            early_entries = Some(applied.entries);
            prune_pending = applied.prune_pending;
            waited = applied.waiting;
            hooks = system::hooks_from_config(&config);
            dry_run_config_files = applied.dry_run_config_files;
            self.run_hooks(&config, &hooks, BootstrapHookPhase::PostDotfiles)
                .await?;
        }

        if skip.contains(&BootstrapPart::Shell) {
            debug!("bootstrap: shell activation skipped");
        } else {
            let activations = dry_run_config_files
                .as_ref()
                .map(|files| {
                    system::shell_activation_from_config_files(
                        &system::bootstrap_host::view_map_of(&config, files),
                    )
                })
                .unwrap_or_else(|| system::shell_activation_from_config(&config));
            if activations.is_empty() {
                debug!("bootstrap: no [bootstrap.mise_shell_activate] configured, skipping");
            } else if let Some(user) = &as_user {
                as_user::run_part(user, BootstrapPart::Shell, part_flags)?;
            } else {
                info!("bootstrap: shell activation");
                install::apply_shell_activation(&config, activations, self.dry_run, self.yes)?;
            }
        }

        if skip.contains(&BootstrapPart::Defaults) {
            debug!("bootstrap: system defaults skipped");
        } else {
            self.run_hooks(&config, &hooks, BootstrapHookPhase::PreDefaults)
                .await?;
            let mut defaults = system::defaults_from_config(&config);
            let login_items = system::login_items_from_config(&config);
            // tables named for macOS are inert elsewhere: no step header, no
            // follow-up item
            let macos = cfg!(target_os = "macos");
            // per-user preferences and login items are the account's;
            // machine-wide preferences, Spotlight and the host settings root's
            let mut user_share = false;
            if as_user.is_some() || in_user_part {
                let all = defaults.len();
                defaults.retain(|request| request.is_system() != in_user_part);
                user_share =
                    macos && !in_user_part && (defaults.len() < all || !login_items.is_empty());
            }
            if defaults.is_empty() {
                debug!("bootstrap: no [bootstrap.settings.macos] preferences configured, skipping");
            } else if !macos {
                debug!("bootstrap: system defaults skipped (only available on macos)");
            } else {
                info!("bootstrap: system defaults");
                let (report, write_error) =
                    install::apply_defaults_with_report(defaults, self.dry_run, self.yes, false)
                        .await?;
                if let Some(hint) = report.follow_up {
                    follow_up.add_macos_defaults(hint);
                }
                host_check_error = write_error;
            }
            if let Some(user) = as_user.as_ref().filter(|_| user_share) {
                let deferred =
                    as_user::run_part_deferring(user, BootstrapPart::Defaults, part_flags)?;
                host_check_error = install::join_errors(host_check_error.take(), deferred);
            }
            if !login_items.is_empty() && as_user.is_none() {
                if macos {
                    info!("bootstrap: login items");
                }
                install::apply_login_items(login_items, self.dry_run, self.yes).await?;
            }
            if !in_user_part {
                install::apply_spotlight(&config, self.dry_run, self.yes)?;
                let host = install::apply_macos_host(&config, self.dry_run, self.yes)?;
                host_check_error = install::join_errors(host_check_error.take(), host.check_error);
            }
            self.run_hooks(&config, &hooks, BootstrapHookPhase::PostDefaults)
                .await?;
        }

        if skip.contains(&BootstrapPart::Launchd) {
            debug!("bootstrap: launchd agents skipped");
        } else {
            let agents = system::launchd_from_config(&config);
            if agents.is_empty() {
                debug!("bootstrap: no [bootstrap.macos.launchd.agents] configured, skipping");
            } else if !cfg!(target_os = "macos") {
                debug!("bootstrap: launchd agents skipped (only available on macos)");
            } else if let Some(user) = &as_user {
                as_user::run_part(user, BootstrapPart::Launchd, part_flags)?;
            } else {
                info!("bootstrap: launchd agents");
                let requested = agents.len();
                let identities = agents
                    .iter()
                    .map(|req| format!("launchd: {req}"))
                    .collect::<Vec<_>>();
                let report =
                    install::apply_launchd_with_report(agents, self.dry_run, self.yes).await?;
                if let Some(reason) = report.skipped_reason {
                    for id in identities {
                        restart_report::unchecked(&id);
                    }
                    follow_up
                        .add_skipped(format!("launchd: {requested} agent(s) skipped ({reason})"));
                }
            }
        }

        if skip.contains(&BootstrapPart::LaunchdDaemons) {
            debug!("bootstrap: launchd daemons skipped");
        } else {
            let daemons = system::launchd_daemons_from_config(&config);
            if daemons.is_empty() {
                debug!("bootstrap: no [bootstrap.macos.launchd.daemons] configured, skipping");
            } else if !cfg!(target_os = "macos") {
                debug!("bootstrap: launchd daemons skipped (only available on macos)");
            } else {
                info!("bootstrap: launchd daemons");
                let requested = daemons.len();
                let identities = daemons
                    .iter()
                    .map(|req| format!("launchd: {req}"))
                    .collect::<Vec<_>>();
                // A daemon's user may come from [bootstrap.users], which
                // step 1 created, or will create when this is a dry run.
                let report = install::apply_launchd_daemons_with_report(
                    daemons,
                    configured_accounts.as_ref(),
                    allow_pending_accounts,
                    self.dry_run,
                    self.yes,
                )
                .await?;
                if let Some(reason) = report.skipped_reason {
                    for id in identities {
                        restart_report::unchecked(&id);
                    }
                    follow_up
                        .add_skipped(format!("launchd: {requested} daemon(s) skipped ({reason})"));
                }
            }
        }

        if skip.contains(&BootstrapPart::Systemd) {
            debug!("bootstrap: systemd user services skipped");
        } else {
            let units = system::systemd_from_config(&config)?;
            if units.is_empty() {
                debug!("bootstrap: no [bootstrap.linux.systemd.units] configured, skipping");
            } else if !cfg!(target_os = "linux") {
                debug!("bootstrap: systemd user services skipped (only available on linux)");
            } else if let Some(user) = &as_user {
                as_user::run_service_part(
                    user,
                    BootstrapPart::Systemd,
                    part_flags,
                    units.len(),
                    &mut follow_up,
                )?;
            } else {
                info!("bootstrap: systemd user services");
                let requested = units.len();
                let identities = system::systemd::resolve_absent(&units)
                    .iter()
                    .map(|req| format!("systemd: {req}"))
                    .collect::<Vec<_>>();
                let report =
                    install::apply_systemd_with_report(units, self.dry_run, self.yes).await?;
                if let Some(reason) = report.skipped_reason {
                    for id in identities {
                        restart_report::unchecked(&id);
                    }
                    follow_up
                        .add_skipped(format!("systemd: {requested} unit(s) skipped ({reason})"));
                }
            }
        }

        if skip.contains(&BootstrapPart::User) {
            debug!("bootstrap: login shell skipped");
        } else {
            self.run_hooks(&config, &hooks, BootstrapHookPhase::PreUser)
                .await?;
            let login_shell = system::login_shell_from_config(&config);
            if login_shell.is_none() {
                debug!("bootstrap: no [bootstrap.user].login_shell configured, skipping");
            } else {
                let shell = login_shell.as_ref().map(|r| r.shell.clone());
                info!("bootstrap: login shell");
                let report = install::apply_login_shell_with_report(
                    login_shell,
                    self.dry_run,
                    self.yes,
                    false,
                )?;
                if report.needs_follow_up
                    && let Some(shell) = shell.as_ref()
                {
                    follow_up.add_login_shell(shell);
                }
                if let Some(reason) = report.skipped_reason
                    && let Some(shell) = shell
                {
                    follow_up.add_skipped(format!("login shell {shell}: skipped ({reason})"));
                }
            }
            self.run_hooks(&config, &hooks, BootstrapHookPhase::PostUser)
                .await?;
        }

        if skip.contains(&BootstrapPart::Tools) {
            debug!("bootstrap: tools skipped");
        } else {
            self.run_hooks(&config, &hooks, BootstrapHookPhase::PreTools)
                .await?;
            if let Some(user) = &as_user {
                as_user::run_part(user, BootstrapPart::Tools, part_flags)?;
            } else {
                info!("bootstrap: tools");
                Install::new_bare(self.dry_run, self.yes).run().await?;
                if self.upgrade {
                    info!("bootstrap: upgrading tools");
                    Upgrade::new_bare(self.dry_run, self.yes)
                        .skip_plugins(skip.contains(&BootstrapPart::Plugins))
                        .run()
                        .await?;
                }
            }
            let account_tools = system::account_tools::requests_from_config(&config)?;
            if !account_tools.is_empty() && !in_user_part {
                info!("bootstrap: tools for other accounts");
                system::account_tools::apply(&account_tools, self.dry_run)?;
            }
            if !self.dry_run {
                config = checked(Config::reset().await?)?;
                hooks = system::hooks_from_config(&config);
            }
            self.run_hooks(&config, &hooks, BootstrapHookPhase::PostTools)
                .await?;
            let hooked = hooks
                .iter()
                .any(|hook| hook.phase == BootstrapHookPhase::PostTools);
            if hooked && !self.dry_run {
                // one may have changed what the dotfiles after the tools are
                config = checked(Config::reset().await?)?;
                hooks = system::hooks_from_config(&config);
            }
        }

        // in an account's part, the root bootstrap starts another one for these
        // after the account's tools
        if !skip.contains(&BootstrapPart::Dotfiles) && (!in_user_part || as_user::after_tools()) {
            if self.dry_run && in_user_part {
                // the step before the tools was another process: start from the
                // configuration that it would have written
                let (simulated, entries) = simulate_early_dotfiles(&config, &mut simulated_bodies)?;
                config = simulated;
                early_entries = Some(entries);
            }
            let (files, edits) = waiting_entries(&config)?;
            let waits = waited || account_waits || prune_pending;
            if files.is_empty() && edits.is_empty() && !waits {
                debug!("bootstrap: no [dotfiles] entries wait for tools");
            } else {
                if skip.contains(&BootstrapPart::Tools) && !in_user_part {
                    info!("bootstrap: tools skipped; dotfiles with requires_tools still apply");
                }
                if let Some(user) = &as_user {
                    let flags = as_user::PartFlags {
                        after_tools: true,
                        ..part_flags
                    };
                    as_user::run_part(user, BootstrapPart::Dotfiles, flags)?;
                    if !self.dry_run {
                        config = checked(Config::reset().await?)?;
                    }
                } else {
                    system::secrets::redact_forwarded(&config, &self.forwarded_env);
                    let mut secrets = system::secrets::resolve(&config, self.prompt_secrets)?
                        .reusing(&secrets)?;
                    if let Some(earlier) = &dotfile_secrets {
                        secrets = secrets.reusing(earlier)?;
                    }
                    if !self.dry_run {
                        system::files::preflight_templates(&config, &files, &secrets)?;
                    }
                    let Some(applied) = Box::pin(self.dotfiles_step(
                        &config,
                        &secrets,
                        &mut simulated_bodies,
                        DotfilesStep::AfterTools(early_entries),
                    ))
                    .await?
                    else {
                        return Ok(declined());
                    };
                    config = applied.config;
                }
                hooks = system::hooks_from_config(&config);
            }
        }

        if !skip.contains(&BootstrapPart::Packages) && !in_user_part {
            let mgrs = system::packages_from_config(&config)?
                .into_iter()
                .filter(|mp| mp.manager.is_plugin())
                .collect::<Vec<_>>();
            if !mgrs.is_empty() {
                info!("bootstrap: plugin packages");
                follow_up.add_package_skips(&mgrs).await;
                self.run_package_actions(mgrs).await?;
            }
            if self.dry_run {
                for (name, requests) in system::pending_plugin_packages_from_config(&config) {
                    let packages = requests
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", ");
                    info!("{name}: would install {packages}");
                }
            }
            if !post_packages_ran {
                self.run_hooks(&config, &hooks, BootstrapHookPhase::PostPackages)
                    .await?;
            }
        }

        // The hint `mise install` ends with, once no package step is left: what is
        // missing now stays missing, such as a package a dotfile just declared. A
        // dry run that covers packages has already listed the missing ones. A
        // bootstrap acting for an account never hints: root and the account each
        // see only their own packages, and pull mode runs it without a terminal.
        let packages_previewed = self.dry_run && !skip.contains(&BootstrapPart::Packages);
        let for_account = as_user.is_some() || in_user_part;
        if !skip.contains(&BootstrapPart::Tools) && !for_account && !packages_previewed {
            Install::hint_missing_system_packages().await;
        }

        // Settings plugins run after tools, like package plugins: a plugin's `requires` may be a
        // tool this run just installed.
        if skip.contains(&BootstrapPart::Settings) {
            debug!("bootstrap: settings plugins skipped");
        } else {
            for item in apply_bootstrap_settings(&config, &[], &[], false, self.dry_run).await? {
                follow_up.add_skipped(item);
            }
        }

        // After the plugin packages and settings, whose changes can leave a service needing a
        // restart. What goes wrong here concerns only these services, so the rest of the run
        // goes on and the error is reported at its end.
        if services_enabled && !in_user_part {
            let applied = Box::pin(self.apply_plugin_services(&config, &notified_services)).await;
            host_check_error = install::join_errors(host_check_error.take(), applied.err());
        }

        // resolved again: the run may have installed a durable mise since
        // the requests were first built (a remote-staged bootstrap)
        let late = if services_enabled && (!in_user_part || as_user::after_tools()) {
            system::user_services::requests_from_config(&config)?
                .into_iter()
                .filter(|request| request.requires_tools)
                .collect::<Vec<_>>()
        } else {
            vec![]
        };
        if !late.is_empty() {
            if skip.contains(&BootstrapPart::Tools) && !in_user_part {
                info!("bootstrap: tools skipped; user services with requires_tools still converge");
            }
            if let Some(user) = &as_user {
                let flags = as_user::PartFlags {
                    after_tools: true,
                    ..part_flags
                };
                as_user::run_service_part(
                    user,
                    BootstrapPart::Services,
                    flags,
                    late.len(),
                    &mut follow_up,
                )?;
            } else {
                apply_user_services(&late, self.dry_run, self.yes, Some(&mut follow_up)).await?;
            }
        }

        if skip.contains(&BootstrapPart::Task) {
            debug!("bootstrap: `bootstrap` task skipped");
        } else {
            let tasks = config.tasks().await?;
            // The name `mise run` is given. A bare `bootstrap` resolves relative to the working
            // directory, so a monorepo root task is named in full to keep a sub-project's own
            // `bootstrap` from running in its place.
            let task_name = if tasks.iter().any(|(_, t)| {
                t.aliases.iter().any(|a| a == "bootstrap")
                    || (!t.name.contains(':') && t.is_match("bootstrap"))
            }) {
                Some("bootstrap")
            } else if tasks.iter().any(|(_, t)| t.name == "//:bootstrap") {
                Some("//:bootstrap")
            } else {
                None
            };
            if let Some(task_name) = task_name {
                // The task `mise run bootstrap` below starts, found the way it finds it, so an
                // exact name wins over an alias another task declares.
                let skip_deps = Settings::get().task.skip_depends;
                let roots = crate::task::task_list::get_task_lists(
                    &config,
                    &[task_name.to_string()],
                    false,
                    skip_deps,
                    None,
                    Default::default(),
                )
                .await?;
                // Tasks-only config and template-free task files load without trust because
                // their tasks are inert until `mise run` names one. Nobody named this one, and a
                // project task replaces a global one of the same name, so the `bootstrap` task
                // and every task it reaches have to come from config the user trusts. Tasks it
                // does not reach may come from anywhere. Safe mode refuses to run tasks below.
                if !Settings::safe_mode()
                    && let Some(task) =
                        config::untrusted_task_reached(&config, roots, skip_deps).await?
                {
                    bail!(
                        "bootstrap: not running the `bootstrap` task: it would run `{}` from {}, which is not trusted; review it and run `mise trust {}`, or pass `--skip task`",
                        task.name,
                        task.config_source.display_user(),
                        config::config_file::config_trust_root(&task.config_source).display_user()
                    );
                }
                // The check above follows the names as written; the executor checks the
                // tasks it actually resolves, templated `run` entries included.
                config::run_only_trusted_tasks();
                info!("bootstrap: running `bootstrap` task");
                self.run_task(task_name, skip.contains(&BootstrapPart::Tools))
                    .await?;
            } else {
                debug!("bootstrap: no `bootstrap` task defined, skipping");
            }
        }
        if skip.contains(&BootstrapPart::FinalHook) {
            debug!("bootstrap: final hook skipped");
        } else {
            self.run_hooks(&config, &hooks, BootstrapHookPhase::Final)
                .await?;
        }
        let held = system::restart_gate::take_held();
        let any_held = !held.is_empty();
        for (identity, held) in held {
            restart_report::pending(&identity);
            follow_up.add_skipped(held);
        }
        if any_held && let Some(hint) = restart_report::not_retried_by_pull() {
            follow_up.add_skipped(hint.to_string());
        }
        follow_up.print()?;
        if let Some(err) = host_check_error {
            if in_user_part {
                // the root bootstrap this part runs for reports it at its end
                error!("{err:#}");
                return Err(crate::request_exit(as_user::DEFERRED_EXIT_CODE));
            }
            return Err(err);
        }
        // last, because the task and the hooks may use the user managers too, and
        // a run that fails must not stop them
        if allow_pending_accounts && !linger_off.is_empty() {
            info!("bootstrap: turning lingering off");
            linger_off.turn_off(self.yes)?;
        }
        Ok(summary)
    }

    /// The dotfiles phase's whole-file entries, then its edits, appending
    /// each written target to `written`. Returns `false` when a prompt was
    /// declined.
    /// Applies the `[dotfiles]` entries of one `step`, and those that a mise
    /// configuration it writes adds. `None` when a prompt was declined.
    async fn dotfiles_step(
        &self,
        config: &Arc<Config>,
        secrets: &system::secrets::SecretValues,
        simulated_bodies: &mut DryRunTexts,
        step: DotfilesStep,
    ) -> Result<Option<AppliedDotfiles>> {
        // what the step before the tools has applied: a config that this
        // step writes can add entries which that one did not know
        let after_tools = matches!(step, DotfilesStep::AfterTools(_));
        let (before, before_edits) = match step {
            DotfilesStep::BeforeTools => Default::default(),
            DotfilesStep::AfterTools(Some(entries)) => entries,
            DotfilesStep::AfterTools(None) => {
                let split = system::files::split_by_tools(
                    system::files::files_from_config(config)?,
                    system::edits::edits_from_config(config)?,
                );
                let (mut files, mut edits) = split.early;
                // a dry run wrote nothing that could change the split
                if !self.dry_run {
                    let applied = as_user::applied();
                    files.retain(|req| applied(&format!("{req:?}")));
                    edits.retain(|req| applied(&format!("{req:?}")));
                }
                (files, edits)
            }
        };
        let known = before
            .iter()
            .map(|req| format!("{req:?}"))
            .chain(before_edits.iter().map(|req| format!("{req:?}")))
            .collect::<HashSet<_>>();
        // edits are loaded before any file is written: this also refuses
        // an edit on a file an absent entry removes
        let select = |config: &Config| -> Result<_> {
            let (files, all_edits) = system::files::skipping_unresolved(|| {
                Ok((
                    system::files::files_from_config(config)?,
                    system::edits::edits_from_config(config)?,
                ))
            })?;
            // each step checks only its own entries for two that claim a path
            system::files::validate_composed_file_footprints(&files)?;
            let split = system::files::split_by_tools(files, all_edits);
            let (mut files, mut edits) = split.early;
            if after_tools {
                files.retain(|req| !known.contains(&format!("{req:?}")));
                edits.retain(|req| !known.contains(&format!("{req:?}")));
                files.extend(split.late.0);
                edits.extend(split.late.1);
            }
            Ok((files, edits))
        };
        let (files, edits) = select(config)?;
        if files.is_empty() {
            debug!("bootstrap: no whole-file [dotfiles] entries configured, skipping");
        }
        if edits.is_empty() {
            debug!("bootstrap: no edit [dotfiles] entries configured, skipping");
        }
        // the same [history.reload] commands `mise dot apply` runs, for
        // the targets this phase writes. Resolved once, before anything
        // is written, so neither the apply nor the prune can change
        // which commands run
        let reload = system::history::config::reload_commands()?;
        // mise's own configuration is written first and read again, so a
        // rule it adds applies in this run instead of the next one, as in
        // `mise dot apply`. A dry run previews that write, then plans the
        // rest against the sources it would write.
        // the config a dry run simulates after the first pass; the second
        // pass is simulated on top of it, in the order a real run writes
        let mut dry_run_base = None;
        let mut files = files;
        let mut edits = edits;
        let config_pass_files =
            system::files::with_dependencies(&files, |req| is_config_target(config, &req.target));
        let config_edits = edits
            .iter()
            .filter(|req| is_config_target(config, &req.path))
            .cloned()
            .collect::<Vec<_>>();
        // a dry run reads the live file to check an edit, which the copy
        // about to replace it may have changed; the edits the new config
        // keeps are previewed against the simulated one instead
        let config_pass_edits = if self.dry_run {
            vec![]
        } else {
            config_edits.clone()
        };
        let mut new_secrets = None;
        if !config_pass_files.is_empty() || !config_edits.is_empty() {
            let pass = ConfigPass {
                reload: &reload,
                earlier: &before,
                dry_run: self.dry_run,
                files: system::files::ApplyOpts {
                    dry_run: self.dry_run,
                    verbose: false,
                    force: self.force_dotfiles,
                    force_hint: "use --force-dotfiles or run `mise dot apply --force`",
                    yes: self.yes,
                },
                edits: system::edits::ApplyOpts {
                    part: "dotfiles",
                    dry_run: self.dry_run,
                    verbose: false,
                    yes: self.yes,
                },
                secrets,
            };
            let Some(done) =
                apply_config_entries(config, &config_pass_files, &config_pass_edits, &pass)?
            else {
                return Ok(None);
            };
            let apply_config = if self.dry_run {
                let simulated =
                    simulate_dotfiles_dry_run(config, &files, &edits, simulated_bodies)?;
                let simulated =
                    checked(config.with_bootstrap_dry_run_config_files(
                        simulated,
                        &simulated_bodies.changes,
                    )?)?;
                dry_run_base = Some(simulated.clone());
                simulated
            } else {
                checked(Config::reset().await?)?
            };
            (files, edits) = select(&apply_config)?;
            // a file the first pass wrote is not written again: a config
            // edit that pass made would otherwise be copied back over.
            // A dry run wrote nothing, so a planned file that a remaining
            // entry depends on stays in the plan
            if self.dry_run {
                let pending = files
                    .iter()
                    .map(|req| format!("{req:?}"))
                    .filter(|req| !done.contains(req))
                    .collect::<HashSet<_>>();
                files = system::files::with_dependencies(&files, |req| {
                    pending.contains(&format!("{req:?}"))
                });
            } else {
                files.retain(|req| !done.contains(&format!("{req:?}")));
            }
            if !files.is_empty() || !edits.is_empty() {
                let apply_config = &apply_config;
                // the new config may declare secrets and templates that the
                // first one did not
                system::secrets::redact_forwarded(apply_config, &self.forwarded_env);
                let secrets = system::secrets::resolve(apply_config, self.prompt_secrets)?
                    .reusing(secrets)?;
                if !self.dry_run {
                    system::files::preflight_templates(apply_config, &files, &secrets)?;
                }
                if !write_and_reload_with(&reload, self.dry_run, |written| {
                    system::files::skipping_unresolved(|| {
                        self.apply_dotfiles(
                            apply_config,
                            &files,
                            &edits,
                            &before,
                            &secrets,
                            written,
                        )
                    })
                })? {
                    return Ok(None);
                }
                new_secrets = Some(secrets);
            }
        } else if (!files.is_empty() || !edits.is_empty())
            && !write_and_reload_with(&reload, self.dry_run, |written| {
                system::files::skipping_unresolved(|| {
                    self.apply_dotfiles(config, &files, &edits, &before, secrets, written)
                })
            })?
        {
            return Ok(None);
        }
        let mut dry_run_config_files = None;
        let config = if self.dry_run {
            // on top of the first pass's simulation, so what it would write
            // counts even when the new config no longer lists it, and an
            // edit it applied is not replayed over a later copy
            let config_files = simulate_dotfiles_dry_run(
                dry_run_base.as_ref().unwrap_or(config),
                &files,
                &edits,
                simulated_bodies,
            )?;
            dry_run_config_files = Some(config_files.clone());
            checked(
                config
                    .with_bootstrap_dry_run_config_files(config_files, &simulated_bodies.changes)?,
            )?
        } else {
            checked(Config::reset().await?)?
        };
        // after the reload, so a configuration entry that deselects a group
        // releases that group's files in this run
        // (declining its prompt skips the prune, as in `mise dot apply`)
        // Once, in the last step: what waits for the tools can still write
        // configuration that declares or releases a file.
        let last = after_tools || {
            let (files, edits) = waiting_entries(&config)?;
            files.is_empty() && edits.is_empty()
        };
        if last && !self.dry_run {
            system::edits::forget_undeclared_keys(&config)?;
        }
        if self.prune_dotfiles && last && self.dry_run && system::files::skips_unresolved(&config)?
        {
            warn!(
                "bootstrap: pruning is not previewed, as the path of an entry reads a var that needs a command"
            );
        } else if self.prune_dotfiles && last {
            write_and_reload_with(&reload, self.dry_run, |written| {
                info!("bootstrap: pruning dotfiles");
                prune_orphans(&config, self.dry_run, false, self.yes, written)?;
                Ok(true)
            })?;
        }
        let entries = (
            [config_pass_files, files].concat(),
            [config_edits, edits].concat(),
        );
        if !after_tools {
            let (files, edits) = &entries;
            as_user::record_applied(
                files
                    .iter()
                    .map(|req| format!("{req:?}"))
                    .chain(edits.iter().map(|req| format!("{req:?}"))),
                !last,
            )?;
        }
        Ok(Some(AppliedDotfiles {
            config,
            dry_run_config_files,
            secrets: new_secrets,
            entries,
            prune_pending: self.prune_dotfiles && !last,
            waiting: !last,
        }))
    }

    /// `earlier` are the entries a previous step of this run applied.
    fn apply_dotfiles(
        &self,
        config: &Config,
        files: &[system::files::FileRequest],
        edits: &[system::edits::EditRequest],
        earlier: &[system::files::FileRequest],
        secrets: &system::secrets::SecretValues,
        written: &mut Vec<PathBuf>,
    ) -> Result<bool> {
        if !files.is_empty() {
            info!("bootstrap: dotfiles");
            let opts = system::files::ApplyOpts {
                dry_run: self.dry_run,
                verbose: false,
                force: self.force_dotfiles,
                force_hint: "use --force-dotfiles or run `mise dot apply --force`",
                yes: self.yes,
            };
            if !system::files::apply_layers(
                config,
                files,
                earlier,
                &opts,
                secrets,
                written,
                |_| true,
            )? {
                return Ok(false);
            }
        }
        if !edits.is_empty() {
            info!("bootstrap: dotfile edits");
            let opts = system::edits::ApplyOpts {
                part: "dotfiles",
                dry_run: self.dry_run,
                verbose: false,
                yes: self.yes,
            };
            if !system::edits::apply(config, edits, &opts, secrets, written)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Installs missing packages, then with `--upgrade` upgrades installed ones.
    /// `Action::Upgrade` skips packages that are not installed and refreshes
    /// metadata itself, so it needs neither a prior install nor `update`.
    async fn run_package_actions(&self, mgrs: Vec<system::ManagerPackages>) -> Result<()> {
        let opts = |update: bool| DriverOpts {
            manager: None,
            explicit: false,
            allow_unavailable_manager: false,
            dry_run: self.dry_run,
            update,
            yes: self.yes,
            install_previewed: false,
        };
        if self.upgrade {
            driver::run(mgrs.clone(), Action::Install, &opts(self.update)).await?;
            info!("bootstrap: upgrading packages");
            let upgrade_opts = DriverOpts {
                install_previewed: self.dry_run,
                ..opts(false)
            };
            return driver::run(mgrs, Action::Upgrade, &upgrade_opts).await;
        }
        driver::run(mgrs, Action::Install, &opts(self.update)).await
    }

    async fn run_hooks(
        &self,
        config: &Config,
        hooks: &[hooks::BootstrapHook],
        phase: BootstrapHookPhase,
    ) -> Result<()> {
        // Recorded before the hooks run: a hook that fails may still have
        // changed the machine.
        run_bootstrap_hooks(config, hooks, phase, self.dry_run).await
    }

    fn skip_parts(&self) -> HashSet<BootstrapPart> {
        if self.only.is_empty() {
            self.skip.iter().map(|arg| arg.part).collect()
        } else {
            let only = self.only.iter().map(|arg| arg.part).collect::<HashSet<_>>();
            BootstrapPart::ALL
                .into_iter()
                .filter(|part| !only.contains(part))
                .collect()
        }
    }

    async fn run_task(&self, task: &str, skip_tools: bool) -> Result<()> {
        run::Run {
            task: Some(task.into()),
            args: vec![],
            args_last: vec![],
            all: false,
            global: false,
            no_global: false,
            multi: false,
            at: None,
            at_setup: None,
            affected: false,
            affected_base: None,
            affected_head: None,
            affected_explain: false,
            affected_json: false,
            affected_committed: false,
            affected_uncommitted: false,
            affected_untracked: false,
            tag: vec![],
            cd: None,
            continue_on_error: false,
            dry_run: self.dry_run,
            force: false,
            is_linear: false,
            jobs: None,
            no_timings: false,
            output: None,
            shell: None,
            quiet: false,
            silent: false,
            raw: false,
            timings: false,
            tmpdir: Default::default(),
            tool: Default::default(),
            matrix: vec![],
            matrix_json: false,
            output_handler: None,
            context_builder: Default::default(),
            flake: Default::default(),
            executor: None,
            telemetry: None,
            task_history: None,
            stop_after: Default::default(),
            secrets_denied: Some(crate::secrets::SecretsDenied::Bootstrap),
            cli_secrets: None,
            secrets: vec![],
            secrets_all: false,
            no_cache: Default::default(),
            task_cache: crate::task::TaskCacheMode::from_env()?,
            task_cache_explain: false,
            task_cache_explain_json: false,
            task_cache_stats: false,
            on: None,
            outputs_archive: None,
            remote_worker: false,
            report_file: None,
            run_report: None,
            timeout: None,
            shard: None,
            retry: None,
            lock_timeout: None,
            skip_deps: false,
            // a dry run must not auto-install tools before the (not actually
            // run) task, and --skip tools must keep the task runner from
            // installing them implicitly before bootstrap tasks
            skip_tools: self.dry_run || skip_tools,
            no_deps: false,
            fresh_env: false,
            deny_all: false,
            deny_read: false,
            deny_write: false,
            deny_net: false,
            deny_unix: false,
            deny_env: false,
            allow_read: vec![],
            allow_write: vec![],
            allow_net: vec![],
            allow_unix: vec![],
            allow_env: vec![],
        }
        .run()
        .await
    }
}

struct BootstrapFollowUp {
    dry_run: bool,
    items: Vec<String>,
    printed: bool,
}

impl BootstrapFollowUp {
    fn new(dry_run: bool) -> Self {
        Self {
            dry_run,
            items: vec![],
            printed: false,
        }
    }

    async fn add_package_skips(&mut self, mgrs: &[system::ManagerPackages]) {
        for mp in mgrs {
            let name = mp.manager.name();
            let reason = if mp.disabled {
                Some("excluded by the system_packages.managers setting".to_string())
            } else {
                mp.manager.unavailable_reason_async().await
            };
            if let Some(reason) = reason {
                self.add_skipped(format!(
                    "{name}: {} package(s) skipped ({reason})",
                    mp.requests.len()
                ));
            }
        }
    }

    fn add_macos_defaults(&mut self, hint: String) {
        self.items.push(hint);
    }

    fn add_login_shell(&mut self, shell: &str) {
        self.items.push(format!(
            "start a new login session for {shell} to take effect"
        ));
    }

    fn add_skipped(&mut self, message: String) {
        self.items.push(message);
    }

    fn print(&mut self) -> Result<()> {
        self.printed = true;
        self.print_inner()
    }

    fn print_best_effort(&mut self) {
        if self.printed {
            return;
        }
        self.printed = true;
        if let Err(err) = self.print_inner() {
            debug!("bootstrap: failed to print follow-up after error: {err}");
        }
    }

    fn print_inner(&self) -> Result<()> {
        if self.items.is_empty() {
            return Ok(());
        }
        if self.dry_run {
            miseprintln!("bootstrap: follow-up if applied");
        } else {
            miseprintln!("bootstrap: follow-up");
        }
        for item in &self.items {
            miseprintln!("  - {item}");
        }
        Ok(())
    }
}

impl Drop for BootstrapFollowUp {
    fn drop(&mut self) {
        self.print_best_effort();
    }
}

impl Commands {
    /// Hands `mise bootstrap --dry-run` to the subcommand it was given before.
    ///
    /// Neither this match nor the ones it calls have a `_` arm, so a new
    /// subcommand has to choose: take the flag, ignore it because it changes
    /// nothing, or refuse it with [`no_dry_run`] rather than make changes
    /// someone asked only to see. `every_subcommand_handles_the_root_dry_run`
    /// checks the choice against the usage spec.
    fn inherit_dry_run(&mut self) -> Result<()> {
        match self {
            Self::Accounts(cmd) => cmd.inherit_dry_run()?,
            Self::Compose(cmd) => cmd.inherit_dry_run()?,
            Self::Dotfiles(cmd) => cmd.inherit_dry_run()?,
            Self::Files(cmd) => cmd.inherit_dry_run()?,
            Self::Firewall(cmd) => cmd.inherit_dry_run()?,
            Self::Launchd(cmd) => cmd.inherit_dry_run()?,
            Self::Linux(cmd) => cmd.inherit_dry_run()?,
            Self::Macos(cmd) => cmd.inherit_dry_run()?,
            Self::MacosDefaults(cmd) => cmd.inherit_dry_run()?,
            Self::MiseShellActivate(cmd) => cmd.inherit_dry_run()?,
            Self::Packages(cmd) => cmd.inherit_dry_run()?,
            Self::Plugins(cmd) => cmd.inherit_dry_run()?,
            Self::Pull(cmd) => cmd.inherit_dry_run()?,
            Self::Remote(cmd) => cmd.inherit_dry_run()?,
            Self::Repos(cmd) => cmd.inherit_dry_run()?,
            Self::Secrets(cmd) => cmd.inherit_dry_run()?,
            Self::Services(cmd) => cmd.inherit_dry_run()?,
            Self::Settings(cmd) => cmd.inherit_dry_run()?,
            Self::Ssh(cmd) => cmd.inherit_dry_run()?,
            Self::Systemd(cmd) => cmd.inherit_dry_run()?,
            Self::User(cmd) => cmd.inherit_dry_run()?,
            Self::Setup(cmd) => cmd.dry_run = true,
            Self::Offer(_) => bail!("--dry-run belongs on the computer running setup"),
            Self::AsUser(cmd) => cmd.dry_run = true,
            Self::RunHook(cmd) => cmd.dry_run = true,
            Self::Unapply(cmd) => cmd.dry_run = true,
            Self::Health(_) => no_dry_run("bootstrap health")?,
            Self::ConfigRoots(_)
            | Self::InspectFirewallPlan(_)
            | Self::InspectSystemFiles(_)
            | Self::Plan(_)
            | Self::ReadAuthorizedKeys(_)
            | Self::Status(_) => {}
            Self::AccountToolsPlan(_) => no_dry_run("bootstrap __account-tools-plan")?,
            Self::ApplyAccountPlan(_) => no_dry_run("bootstrap __apply-account-plan")?,
            Self::ApplyFirewallPlan(_) => no_dry_run("bootstrap __apply-firewall-plan")?,
            Self::ApplyServicePlan(_) => no_dry_run("bootstrap __apply-service-plan")?,
            Self::ApplySystemPlan(_) => no_dry_run("bootstrap __apply-system-plan")?,
            Self::InstallCommandLineTools(_) => {
                no_dry_run("bootstrap __install-command-line-tools")?
            }
            Self::ServiceExec(_) => no_dry_run("bootstrap __service-exec")?,
            Self::SshHardwareKey(_) => no_dry_run("bootstrap __ssh-hardware-key")?,
        }
        Ok(())
    }

    /// Boxed rather than `async` to keep debug builds' main stack small;
    /// see `cli::Commands::run`.
    fn run(self) -> LocalBoxFuture<'static, Result<()>> {
        match self {
            Self::ApplyAccountPlan(cmd) => Box::pin(async move { cmd.run() }),
            Self::ApplyServicePlan(cmd) => Box::pin(async move { cmd.run() }),
            Self::ApplyFirewallPlan(cmd) => Box::pin(async move { cmd.run() }),
            Self::ApplySystemPlan(cmd) => Box::pin(async move { cmd.run() }),
            Self::InspectSystemFiles(cmd) => Box::pin(async move { cmd.run() }),
            Self::InspectFirewallPlan(cmd) => Box::pin(async move { cmd.run() }),
            Self::ReadAuthorizedKeys(cmd) => Box::pin(async move { cmd.run() }),
            Self::SshHardwareKey(cmd) => Box::pin(async move { cmd.run() }),
            Self::AccountToolsPlan(cmd) => Box::pin(async move { cmd.run() }),
            Self::InstallCommandLineTools(cmd) => Box::pin(async move { cmd.run() }),
            Self::ServiceExec(cmd) => Box::pin(cmd.run()),
            Self::AsUser(cmd) => Box::pin(async move { cmd.run() }),
            Self::RunHook(cmd) => Box::pin(cmd.run()),
            Self::Accounts(cmd) => Box::pin(cmd.run()),
            Self::ConfigRoots(cmd) => Box::pin(cmd.run()),
            Self::Compose(cmd) => Box::pin(cmd.run()),
            Self::Dotfiles(cmd) => Box::pin(cmd.run()),
            Self::Files(cmd) => Box::pin(cmd.run()),
            Self::Firewall(cmd) => Box::pin(cmd.run()),
            Self::Launchd(cmd) => {
                warn_legacy_bootstrap_command(
                    "bootstrap.launchd",
                    "launchd",
                    "macos launchd-agents",
                );
                Box::pin(cmd.run())
            }
            Self::Linux(cmd) => Box::pin(cmd.run()),
            Self::Macos(cmd) => Box::pin(cmd.run()),
            Self::MacosDefaults(cmd) => {
                warn_legacy_bootstrap_command(
                    "bootstrap.macos-defaults",
                    "macos-defaults",
                    "macos defaults",
                );
                Box::pin(cmd.run())
            }
            Self::MiseShellActivate(cmd) => Box::pin(cmd.run()),
            Self::Packages(cmd) => Box::pin(cmd.run()),
            Self::Plan(cmd) => Box::pin(cmd.run()),
            Self::Plugins(cmd) => Box::pin(cmd.run()),
            Self::Offer(cmd) => Box::pin(cmd.run()),
            Self::Setup(cmd) => Box::pin(cmd.run()),
            Self::Pull(cmd) => Box::pin(cmd.run()),
            Self::Remote(cmd) => Box::pin(cmd.run()),
            Self::Repos(cmd) => Box::pin(cmd.run()),
            Self::Secrets(cmd) => Box::pin(cmd.run()),
            Self::Ssh(cmd) => Box::pin(cmd.run()),
            Self::Services(cmd) => Box::pin(cmd.run()),
            Self::Settings(cmd) => Box::pin(cmd.run()),
            Self::Health(cmd) => Box::pin(cmd.run()),
            Self::Status(cmd) => Box::pin(cmd.run()),
            Self::Systemd(cmd) => {
                warn_legacy_bootstrap_command(
                    "bootstrap.systemd",
                    "systemd",
                    "linux systemd-units",
                );
                Box::pin(cmd.run())
            }
            Self::Unapply(cmd) => Box::pin(cmd.run()),
            Self::User(cmd) => Box::pin(cmd.run()),
        }
    }
}

/// Refuses `mise bootstrap --dry-run` for a subcommand that makes changes and
/// cannot preview them.
pub(super) fn no_dry_run(command: &str) -> Result<()> {
    bail!("`mise {command}` has no dry run, so nothing was done; run it without --dry-run")
}

fn bootstrap_hooks_enabled() -> bool {
    // a part run as the bootstrap user: the root bootstrap runs the hooks
    !(system::bootstrap_user::running_as_user()
        || config::Settings::no_hooks()
        || config::Settings::get().no_hooks.unwrap_or(false)
        || config::Settings::get().safe)
}

/// The part a hook runs with: it is skipped when that is.
fn hook_part(phase: BootstrapHookPhase) -> BootstrapPart {
    use BootstrapHookPhase as Phase;
    match phase {
        Phase::PrePackages | Phase::PostPackages => BootstrapPart::Packages,
        Phase::PreRepos | Phase::PostRepos => BootstrapPart::Repos,
        Phase::PreDotfiles | Phase::PostDotfiles => BootstrapPart::Dotfiles,
        Phase::PreDefaults | Phase::PostDefaults => BootstrapPart::Defaults,
        Phase::PreUser | Phase::PostUser => BootstrapPart::User,
        Phase::PreTools | Phase::PostTools => BootstrapPart::Tools,
        Phase::Final => BootstrapPart::FinalHook,
    }
}

async fn run_bootstrap_hooks(
    config: &Config,
    hooks: &[hooks::BootstrapHook],
    phase: BootstrapHookPhase,
    dry_run: bool,
) -> Result<()> {
    if !bootstrap_hooks_enabled() {
        debug!("bootstrap: {phase} hooks disabled");
        return Ok(());
    }
    let active = !dry_run && hooks.iter().any(|hook| hook.phase == phase);
    let activity = active
        .then(|| mise_ui::activity::Activity::start(&format!("{phase} hooks"), None))
        .flatten();
    let result = hooks::run_phase(config, hooks, phase, dry_run, as_user::run_hook).await;
    if let Some(activity) = activity {
        activity.finish(result.is_ok());
    }
    if active {
        // a hook may have installed a tool, which this mise did not see
        crate::toolset::install_state::reset_tools();
    }
    result
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use usage::SpecCommandEffect;
    use usage::spec::arg::SpecDoubleDashChoices;

    use crate::cli::{Cli, Commands};

    #[test]
    fn bootstrap_preserves_dry_run_and_yes_flags() {
        let argv: Vec<&OsStr> = ["mise", "bootstrap", "--dry-run", "--yes", "status"]
            .iter()
            .map(OsStr::new)
            .collect();
        let cli = Cli::parse_from_argv(&argv).unwrap();
        let Some(Commands::Bootstrap(parsed)) = cli.command else {
            panic!("bootstrap should be the resolved command");
        };
        assert!(parsed.dry_run);
        assert!(parsed.yes);
    }

    /// Every subcommand in the usage spec, hidden ones included, either takes
    /// `mise bootstrap --dry-run`, only reads, or refuses it.
    #[test]
    fn every_subcommand_handles_the_root_dry_run() {
        fn visit(cmd: &usage::SpecCommand, path: &mut Vec<String>, checked: &mut Vec<String>) {
            if !path.is_empty() && !cmd.subcommand_required {
                check(cmd, path);
                checked.push(path.join(" "));
            }
            for (name, sub) in &cmd.subcommands {
                path.push(name.clone());
                visit(sub, path, checked);
                path.pop();
            }
        }

        fn check(cmd: &usage::SpecCommand, path: &[String]) {
            let name = path.join(" ");
            let mut argv: Vec<String> = ["mise", "bootstrap", "--dry-run"].map(String::from).into();
            argv.extend(path.iter().cloned());
            // without `--remove` it only shows the origin
            if name == "dotfiles origin" {
                argv.push("--remove".into());
            }
            for flag in cmd
                .flags
                .iter()
                .filter(|flag| flag.required || !flag.required_unless.is_empty())
            {
                let long = flag.long.first().expect("a required flag has a long name");
                argv.push(format!("--{long}"));
                argv.extend(flag.arg.as_ref().map(value));
            }
            for arg in cmd.args.iter().filter(|arg| arg.required) {
                if matches!(arg.double_dash, SpecDoubleDashChoices::Required) {
                    argv.push("--".into());
                }
                argv.push(value(arg));
            }
            let argv: Vec<&OsStr> = argv.iter().map(OsStr::new).collect();
            let cli = Cli::parse_from_argv(&argv).unwrap_or_else(|err| panic!("{argv:?}: {err:?}"));
            let Some(Commands::Bootstrap(bootstrap)) = cli.command else {
                panic!("{argv:?} should be a bootstrap command");
            };
            let mut command = bootstrap.command.expect("a subcommand");
            let result = command.inherit_dry_run();
            let parsed = format!("{command:?}");
            if cmd
                .flags
                .iter()
                .any(|flag| flag.long.iter().any(|long| long == "dry-run"))
            {
                result.unwrap_or_else(|err| panic!("`{name}` has --dry-run: {err}"));
                assert!(
                    parsed.contains("dry_run: true"),
                    "`mise bootstrap --dry-run {name}` would make changes: {parsed}"
                );
            } else if cmd.effect == Some(SpecCommandEffect::Read) {
                result.unwrap_or_else(|err| panic!("`{name}` only reads: {err}"));
            } else {
                // `ssh agent` has a dry run that only the root flag asks for
                assert!(
                    result.is_err() || parsed.contains("dry_run: true"),
                    "`mise bootstrap --dry-run {name}` neither previews nor fails: {parsed}"
                );
            }
        }

        fn value(arg: &usage::SpecArg) -> String {
            arg.choices
                .as_ref()
                .and_then(|choices| choices.choices.first().cloned())
                .unwrap_or_else(|| "x".into())
        }

        let spec = crate::cli::usage::spec();
        let mut checked = vec![];
        visit(
            &spec.cmd.subcommands["bootstrap"],
            &mut vec![],
            &mut checked,
        );
        // guards against the walk silently finding nothing
        for name in ["repos apply", "systemd apply", "dotfiles sync", "remote"] {
            assert!(
                checked.iter().any(|path| path == name),
                "{name} not checked"
            );
        }
    }
}
