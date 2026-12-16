use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use eyre::{Result, WrapErr, bail};
use futures_util::future::LocalBoxFuture;
use heck::ToKebabCase;
use serde::Serialize;
use serde_json::{Value, json};
use usage_rs::spec::ValueEnum;

use super::dotfiles::{
    ConfigPass, Dotfiles, DotfilesApply, apply_config_entries, prune_orphans, write_and_reload_with,
};
use super::install::Install;
use super::plugins::install::install_plugin;
use super::run;
use super::system::{export, import, install, prune, status, upgrade, r#use};
use super::upgrade::Upgrade;
use crate::config::{self, Config, Settings, SettingsExt};
use crate::dirs;
use crate::path::PathExt;
use crate::system;
use crate::system::defaults::DefaultsState;
use crate::system::driver::{self, Action, DriverOpts};
use crate::system::files::{FileMode, FileRequest, FileState};
use crate::system::history::store::Summary;
use crate::system::history::{OperationScope, journal};
use crate::system::hooks::{self, BootstrapHookPhase};
use crate::system::launchd::LaunchdState;
use crate::system::login_shell::LoginShellState;
use crate::system::packages::{PackageDesiredState, PackageState};
use crate::system::repos::RepoState;
use crate::system::resources::{ResourceAction, ResourceId};
use crate::toolset::ResolveOptions;
use crate::ui::prompt::Confirmation;
use crate::ui::table::MiseTable;

mod as_user;
mod pull;

/// Set up this machine from your mise config
///
/// Applies each part your config declares, in this order. Each step names its
/// parts as `--only` and `--skip` accept them, followed by any condition.
///
/// 1. `accounts`, then `plugins` (package manager plugins)
/// 2. `files` with `phase = "pre-packages"`, then built-in `packages`
/// 3. The remaining `files`, then `ssh`, `services`, `firewall`, and `compose`
/// 4. `repos`, then `dotfiles`
/// 5. `mise-shell-activate`, `macos-defaults`, `macos-launchd-agents`, and
///    `macos-launchd-daemons`
/// 6. `linux-systemd-units`, then `user` (the login shell)
/// 7. `tools`, then `[bootstrap.tools]` for other accounts
/// 8. Plugin `packages`, then user `services` with `requires_tools = true`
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
    /// first. Append `?ref=<branch|tag|commit>` to check out a ref instead of the
    /// default branch, for example
    /// `https://github.com/example/workstation.git?ref=v1`. See
    /// https://mise.jdx.dev/bootstrap/from-repository.html.
    #[usage(long, value_name = "GIT_URL")]
    from: Option<String>,

    /// Clone a repository of global mise config or dotfile history, then apply it
    ///
    /// A repository of global config (`config.toml`, `conf.d/`, `tasks/`) is
    /// cloned into the global config directory, normally ~/.config/mise. A setup
    /// repository shared with `mise dotfiles origin set` restores its tracked
    /// files instead. `OWNER/REPO` is short for
    /// `https://github.com/OWNER/REPO.git`. Append `?ref=<branch>` to adopt a
    /// branch other than the default branch.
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

    /// Show what would change without changing anything
    ///
    /// Hooks and the `bootstrap` task are printed instead of run.
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Skip confirmation prompts
    #[usage(long, short = 'y')]
    yes: bool,

    /// Skip configured repositories with local changes instead of failing
    #[usage(long)]
    skip_dirty: bool,

    /// Overwrite existing files that conflict with whole-file dotfile entries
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

    /// Remove files that dotfile groups deployed but no active entry deploys
    /// now
    ///
    /// The same pruning as `mise dot apply --prune`, run at the end of the
    /// dotfiles phase before its post hook: files of a group that is no longer
    /// selected or declared, and files a group stopped deploying because of a
    /// new `exclude` or a deleted source. Changed copies stay in place, and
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

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, usage_rs::ValueEnum)]
enum BootstrapPart {
    Plugins,
    Packages,
    Accounts,
    Files,
    Ssh,
    Services,
    Firewall,
    Compose,
    Repos,
    Dotfiles,
    #[usage(name = "mise-shell-activate", alias = "shell")]
    Shell,
    #[usage(name = "macos-defaults", alias = "defaults")]
    Defaults,
    Settings,
    #[usage(name = "macos-launchd-agents", alias = "launchd")]
    Launchd,
    #[usage(name = "macos-launchd-daemons")]
    LaunchdDaemons,
    #[usage(name = "linux-systemd-units", alias = "systemd")]
    Systemd,
    User,
    Tools,
    Task,
    FinalHook,
}

impl BootstrapPart {
    // Keep this in sync with every enum variant. `--only` computes a
    // complement from ALL, so an omitted variant would always run.
    const ALL: [Self; 20] = [
        Self::Plugins,
        Self::Packages,
        Self::Accounts,
        Self::Files,
        Self::Ssh,
        Self::Services,
        Self::Firewall,
        Self::Compose,
        Self::Repos,
        Self::Dotfiles,
        Self::Shell,
        Self::Defaults,
        Self::Settings,
        Self::Launchd,
        Self::LaunchdDaemons,
        Self::Systemd,
        Self::User,
        Self::Tools,
        Self::Task,
        Self::FinalHook,
    ];
}

/// One `--only`/`--skip` word: the part it names, and the legacy alias it
/// was spelled with, if any. The aliases parse to the same part, so the
/// word is kept here to warn about the old spelling.
#[derive(Clone, Copy, Debug)]
struct BootstrapPartArg {
    part: BootstrapPart,
    alias: Option<&'static str>,
}

impl ValueEnum for BootstrapPartArg {
    const CHOICES: &'static [&'static str] = BootstrapPart::CHOICES;
    const ACCEPTED_CHOICES: &'static [&'static str] = BootstrapPart::ACCEPTED_CHOICES;
    const ALIASES: &'static [(&'static str, &'static str)] = BootstrapPart::ALIASES;
    const DETAILS: &'static [usage_rs::spec::ChoiceMeta<'static>] = BootstrapPart::DETAILS;
    const IGNORE_CASE: bool = BootstrapPart::IGNORE_CASE;

    fn from_choice(value: &str) -> Option<Self> {
        let part = BootstrapPart::from_choice(value)?;
        let alias = BootstrapPart::ALIASES
            .iter()
            .find(|(_, alias)| *alias == value)
            .map(|&(_, alias)| alias);
        Some(Self { part, alias })
    }
}

/// Warn about the part names `--only` and `--skip` accepted before the
/// parts were renamed, such as `launchd` for `macos-launchd-agents`.
fn warn_legacy_part_aliases(only: &[BootstrapPartArg], skip: &[BootstrapPartArg]) {
    let renames = only
        .iter()
        .chain(skip)
        .filter_map(|arg| {
            let alias = arg.alias?;
            Some(format!(
                "`{alias}` with `{}`",
                bootstrap_part_name(&arg.part)
            ))
        })
        .collect::<indexmap::IndexSet<_>>();
    if renames.is_empty() {
        return;
    }
    deprecated_at!(
        "2026.10.4",
        "2027.10.4",
        "bootstrap.part_aliases",
        "Legacy bootstrap part names in --only/--skip are deprecated. Replace {}.",
        renames.into_iter().collect::<Vec<_>>().join(", ")
    );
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

type BootstrapPredictionGraph = HashMap<ResourceId, (ResourceAction, Vec<ResourceId>)>;

/// Set for a bootstrap that runs after the global config was fast-forwarded,
/// so that run does not fast-forward it again.
const CONFIG_UPDATED_ENV: &str = "__MISE_BOOTSTRAP_CONFIG_UPDATED";
/// Set on the bootstrap `--self-update` starts, which must not update again.
const SELF_UPDATED_ENV: &str = "__MISE_BOOTSTRAP_SELF_UPDATED";

/// The Git checkout that `mise bootstrap --update` fast-forwards for the
/// global config: the config directory itself when it is the top of a
/// checkout (`--adopt`), or the checkout it links into (`--config-dir`).
/// A config directory that merely sits inside a larger repository, such as
/// a home directory kept in Git, is not one. A branch without an upstream,
/// or a detached HEAD, has nothing to fast-forward from.
fn global_config_checkout() -> Result<Option<PathBuf>> {
    let dir = system::history::tracked::global_config_dir();
    let Ok(resolved) = dunce::canonicalize(&dir) else {
        return Ok(None);
    };
    let Some(top) = git_stdout(&resolved, ["rev-parse", "--show-toplevel"]) else {
        return Ok(None);
    };
    let top = dunce::canonicalize(top)?;
    if top != resolved && !crate::file::is_symlink_or_junction(&dir) {
        return Ok(None);
    }
    if !has_upstream(&top) {
        debug!(
            "bootstrap: {} has no upstream to fast-forward from",
            top.display_user()
        );
        return Ok(None);
    }
    Ok(Some(top))
}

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

/// Whether the branch checked out in `top` has an upstream whose ref exists,
/// as `git rev-parse @{upstream}` would resolve it. The braces of that
/// spelling would reach MSYS2's git expanded away, so this reads
/// `%(upstream)` instead.
fn has_upstream(top: &Path) -> bool {
    // a detached HEAD has no branch
    let Some(branch) = git_stdout(top, ["symbolic-ref", "-q", "HEAD"]) else {
        return false;
    };
    // the pattern also matches branches below this one (`main/x`), so the
    // branch's own line is picked out
    let Some(refs) = git_stdout(
        top,
        ["for-each-ref", "--format=%(refname) %(upstream)", &branch],
    ) else {
        return false;
    };
    let upstream = refs.lines().find_map(|line| {
        line.split_once(' ')
            .filter(|(name, _)| *name == branch)
            .map(|(_, upstream)| upstream.to_string())
    });
    // empty for a branch with no upstream; a configured upstream whose ref
    // was pruned has nothing to fast-forward from either
    upstream.is_some_and(|upstream| {
        !upstream.is_empty()
            && git_stdout(top, ["rev-parse", "--verify", "--quiet", &upstream]).is_some()
    })
}

/// A git command's trimmed output, or `None` when it fails.
fn git_stdout<const N: usize>(dir: &Path, args: [&str; N]) -> Option<String> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(dir)
        .args(args)
        .stderr(std::process::Stdio::null());
    crate::git::sanitize_git_command(&mut command);
    let output = command.output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn run_bootstrap_git<const N: usize>(checkout: &Path, args: [&str; N]) -> Result<()> {
    let mut command = Command::new("git");
    command.arg("-C").arg(checkout).args(args);
    crate::git::sanitize_git_command(&mut command);
    let status = command.status()?;
    if !status.success() {
        bail!("git command failed with {status}");
    }
    Ok(())
}

fn validate_bootstrap_checkout(checkout: &Path, url: &str) -> Result<()> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(checkout)
        .args(["config", "--get", "remote.origin.url"]);
    crate::git::sanitize_git_command(&mut command);
    let output = command.output()?;
    if !output.status.success() {
        bail!(
            "{} exists but is not a git checkout with an origin remote",
            checkout.display_user()
        );
    }
    let origin = String::from_utf8(output.stdout)?.trim().to_string();
    if origin != url {
        bail!(
            "{} has origin {origin:?}, expected {url:?}",
            checkout.display_user()
        );
    }
    Ok(())
}

/// The repository `--adopt` names, expanded from `OWNER/REPO`, and the branch
/// its `?ref=` selects.
fn parse_adopt_source(value: &str) -> Result<(String, Option<String>)> {
    let (repository, branch) = mise_util::remote_source::RemoteSource::parse_git_repo(value)?;
    Ok((crate::github_relay::expand_repository(&repository)?, branch))
}

/// `--adopt` keeps following what it adopts, by pulling into the global
/// config checkout or by syncing dotfile history, so its `?ref=` must name a
/// branch on the repository rather than a tag or a commit.
fn require_adopt_branch(url: &str, branch: &str) -> Result<()> {
    let head = format!("refs/heads/{branch}");
    let mut command = Command::new("git");
    // the same credentials the setup repository's history fetch uses
    command.args([
        "-c",
        &crate::git::github_credential_config("github.com"),
        "-c",
        &crate::git::github_credential_config("github.com:443"),
    ]);
    command.args(["ls-remote", "--", url, &head]);
    crate::git::sanitize_git_command(&mut command);
    let output = command.output()?;
    if !output.status.success() {
        bail!(
            "could not look up branch {branch:?} on {url}: git ls-remote failed with {}",
            output.status
        );
    }
    let listed = String::from_utf8_lossy(&output.stdout);
    if !listed
        .lines()
        .any(|l| l.split('\t').nth(1) == Some(head.as_str()))
    {
        bail!("--adopt takes a branch, and {branch:?} is not a branch of {url}");
    }
    Ok(())
}

/// An existing global config checkout must already be on the branch `?ref=`
/// names: mise only ever fast-forwards the branch a checkout is on, and never
/// moves it to another one.
fn require_checkout_on_branch(checkout: &Path, branch: &str) -> Result<()> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(checkout)
        .args(["symbolic-ref", "--quiet", "HEAD"]);
    crate::git::sanitize_git_command(&mut command);
    let output = command.output()?;
    // the full name: `--short` prints `heads/<name>` when a tag shares it
    let head = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let Some(current) = head
        .strip_prefix("refs/heads/")
        .filter(|_| output.status.success())
    else {
        bail!(
            "{} is not on a branch; switch it to {branch:?} with git, then run this again",
            checkout.display_user()
        );
    };
    if current != branch {
        bail!(
            "{} is on branch {current:?}, not {branch:?}; switch it with git, then run this again",
            checkout.display_user()
        );
    }
    Ok(())
}

/// The last-applied record a successful `mise bootstrap` apply writes; see
/// [`system::last_applied`].
mod last_applied_record {
    use super::*;
    use system::last_applied::{LastApplied, Source, StepCounts};

    struct Captured {
        steps: indexmap::IndexMap<String, StepCounts>,
        config_hash: String,
    }

    static CAPTURED: std::sync::Mutex<Option<Captured>> = std::sync::Mutex::new(None);

    /// Before the run changes anything: count resources by kind from the
    /// resource plan, which never asks for a password here, and hash the
    /// config files being applied.
    pub(super) async fn capture_steps(
        config: &Arc<Config>,
        secrets: &system::secrets::SecretValues,
        skip: &HashSet<BootstrapPart>,
    ) {
        let config_hash = bootstrap_config_hash(config);
        // the plan renders templates ([bootstrap.files] templates, Compose
        // fields), which the run then renders again: a command a template runs
        // with exec() must not run twice, and a run that skips files must not
        // run it at all
        if skip.contains(&BootstrapPart::Files) || templates_may_run_commands(config) {
            *CAPTURED.lock().unwrap() = Some(Captured {
                steps: Default::default(),
                config_hash,
            });
            return;
        }
        crate::ui::sudo::set_inspection_without_prompt(true);
        // accounts the run creates may not exist yet; the files step checks
        // owners when it runs, as for the run's own plan
        let mut plan = system::resources::plan(
            config,
            secrets,
            !skip.contains(&BootstrapPart::Firewall),
            system::managed_files::PlannedPrincipals::CheckedByFilesStep,
        )
        .await;
        if !skip.contains(&BootstrapPart::Repos)
            && let Ok(plan) = &mut plan
            && let Err(error) = system::resources::add_repos_and_hooks(plan, config, false).await
        {
            debug!("bootstrap: no repository counts for the last-applied record: {error:#}");
        }
        crate::ui::sudo::set_inspection_without_prompt(false);
        let steps = plan.and_then(|plan| {
            let output = plan.output()?;
            Ok(system::last_applied::steps_from_plan(
                output
                    .resources
                    .iter()
                    .filter(|resource| !bootstrap_resource_is_skipped(&resource.id, skip))
                    .map(|resource| (resource.id.kind.as_str(), resource.action)),
            ))
        });
        let steps = steps.unwrap_or_else(|error| {
            debug!("bootstrap: no resource counts for the last-applied record: {error:#}");
            Default::default()
        });
        *CAPTURED.lock().unwrap() = Some(Captured { steps, config_hash });
    }

    /// After a successful apply. A failure to write is a warning: the run
    /// itself succeeded.
    pub(super) async fn write(only: Vec<String>, skip: Vec<String>) {
        let Some(captured) = CAPTURED.lock().unwrap().take() else {
            return;
        };
        // the dotfiles step can write config files and reload them; hash the
        // config the later steps applied, as it is now
        let config_hash = match Config::get().await {
            Ok(config) => bootstrap_config_hash(&config),
            Err(_) => captured.config_hash,
        };
        let mut record = LastApplied::new(
            env!("CARGO_PKG_VERSION"),
            jiff::Timestamp::now(),
            crate::env::MISE_ENV.clone(),
            config_hash,
        );
        record.only = only;
        record.skip = skip;
        record.source = Source::from_env();
        record.run_id = system::last_applied::run_id_from_env();
        record.steps = captured.steps;
        match system::last_applied::write(&record) {
            Ok(path) => debug!("bootstrap: recorded this run in {}", path.display()),
            Err(error) => warn!("could not record this bootstrap run: {error:#}"),
        }
    }
}

/// Whether rendering the config's templates could run a command: a config
/// file that calls `exec()`, or a `[bootstrap.files]` template, whose source
/// file is not part of the config.
fn templates_may_run_commands(config: &Config) -> bool {
    bootstrap_config_paths(config)
        .into_iter()
        .any(|path| std::fs::read_to_string(path).map_or(true, |text| text.contains("exec(")))
        || system::managed_files::has_template_files(config).unwrap_or(true)
}

/// `config`, once every `[bootstrap.repeat]` block in it expands. A block that
/// does not would otherwise declare nothing, so the full run checks the first
/// config and each one a dotfiles pass reloads or simulates before using it.
fn checked(config: Arc<Config>) -> Result<Arc<Config>> {
    system::repeat::check(&*config)?;
    Ok(config)
}

/// Every config file bootstrap reads: the loaded config and the files of each
/// selected `[bootstrap].config_roots` root.
fn bootstrap_config_paths(config: &Config) -> indexmap::IndexSet<&Path> {
    let mut paths = config
        .config_files
        .keys()
        .map(PathBuf::as_path)
        .collect::<indexmap::IndexSet<_>>();
    for (_, files) in config.selected_bootstrap_config_maps() {
        paths.extend(files.keys().map(PathBuf::as_path));
    }
    paths
}

fn bootstrap_config_hash(config: &Config) -> String {
    system::last_applied::config_hash(bootstrap_config_paths(config))
}

fn bootstrap_resource_is_skipped(resource: &ResourceId, skip: &HashSet<BootstrapPart>) -> bool {
    let part = match resource.kind.as_str() {
        "package" => BootstrapPart::Packages,
        "file" | "directory" => BootstrapPart::Files,
        "ssh-authorized-keys" | "ssh-config" => BootstrapPart::Ssh,
        "service" | "user-service" => BootstrapPart::Services,
        "compose" => BootstrapPart::Compose,
        "firewall" | "firewall-rule" => BootstrapPart::Firewall,
        "user" | "group" => BootstrapPart::Accounts,
        "repo" => BootstrapPart::Repos,
        "spotlight" => BootstrapPart::Defaults,
        _ => return false,
    };
    skip.contains(&part)
}

fn bootstrap_prediction_has_skipped_change(
    resource: &ResourceId,
    resources: &BootstrapPredictionGraph,
    skip: &HashSet<BootstrapPart>,
    visited: &mut HashSet<ResourceId>,
) -> bool {
    if !visited.insert(resource.clone()) {
        return false;
    }
    let Some((_, dependencies)) = resources.get(resource) else {
        return false;
    };
    dependencies.iter().any(|dependency| {
        let dependency_changes = resources.get(dependency).is_some_and(|(action, _)| {
            matches!(
                action,
                ResourceAction::Create | ResourceAction::Update | ResourceAction::Remove
            )
        });
        (dependency_changes && bootstrap_resource_is_skipped(dependency, skip))
            || bootstrap_prediction_has_skipped_change(dependency, resources, skip, visited)
    })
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
    #[usage(name = "__install-command-line-tools", hide = true)]
    InstallCommandLineTools(BootstrapInstallCommandLineTools),
    #[usage(name = "__service-exec", hide = true)]
    ServiceExec(BootstrapServiceExec),
    #[usage(name = "__as-user", hide = true)]
    AsUser(as_user::BootstrapAsUser),
    Accounts(BootstrapAccounts),
    #[usage(hide = true)]
    ConfigRoots(BootstrapConfigRoots),
    Compose(BootstrapCompose),
    // The same commands as `mise dotfiles`, which is the documented spelling.
    #[usage(hide = true)]
    Dotfiles(Dotfiles),
    Files(BootstrapFiles),
    Firewall(BootstrapFirewall),
    #[usage(hide = true)]
    Launchd(BootstrapLaunchdCompat),
    Linux(BootstrapLinux),
    Macos(BootstrapMacos),
    #[usage(hide = true)]
    MacosDefaults(BootstrapMacosDefaultsCompat),
    #[usage(name = "mise-shell-activate", alias = "shell")]
    MiseShellActivate(BootstrapShell),
    Packages(BootstrapPackages),
    Plan(BootstrapPlan),
    Plugins(BootstrapPlugins),
    Pull(pull::BootstrapPull),
    Remote(Box<BootstrapRemote>),
    Repos(BootstrapRepos),
    Secrets(BootstrapSecrets),
    Services(BootstrapServices),
    Settings(BootstrapSettings),
    Ssh(BootstrapSsh),
    Status(BootstrapStatus),
    #[usage(hide = true)]
    Systemd(BootstrapSystemdCompat),
    Unapply(BootstrapUnapply),
    User(BootstrapUser),
}

/// Show the state of every configured bootstrap part
///
/// Lists secret inputs, packages, accounts, files and directories, services,
/// the firewall, Compose projects, repositories, dotfiles, shell activation,
/// macOS defaults, LaunchAgents and LaunchDaemons, systemd user units, the
/// login shell, `[tools]`, and the system dependencies of those tools, without
/// changing anything.
/// Checking dotfiles can render trusted templates, which may run `exec()`.
/// `[bootstrap.settings]` is not checked yet: use `mise bootstrap settings status`.
///
/// `--missing` exits with status 1 if anything differs from the config; it
/// still lists every entry.
#[derive(Debug, usage_rs::Args)]
#[usage(
    visible_alias = "ls",
    verbatim_doc_comment,
    example(
        "mise bootstrap status",
        help = "List every configured part and its state"
    ),
    example(
        "mise bootstrap status --missing",
        help = "Exit with status 1 if anything differs from the config"
    ),
    example("mise bootstrap status --json", help = "Print the state as JSON"),
    example(
        "mise bootstrap status --last-applied",
        help = "Show only when bootstrap last applied, by whom, and what it changed"
    )
)]
struct BootstrapStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Show only the record of the last successful `mise bootstrap` apply
    ///
    /// Every apply that finishes without an error records the mise version,
    /// time, user, config environments, a hash of the loaded config files, the
    /// source commit for a `mise bootstrap remote` run, and resource counts per
    /// kind. The record is kept in `/var/db/mise/bootstrap/last-applied.json`
    /// (macOS) or `/var/lib/mise/bootstrap/last-applied.json` (Linux) when mise
    /// can write there without a password prompt, and in
    /// `$MISE_STATE_DIR/bootstrap/last-applied.json` otherwise; the newer is
    /// shown. With `--json`, prints `null` when there is none. No bootstrap
    /// configuration is read or checked.
    #[usage(long, verbatim_doc_comment)]
    last_applied: bool,

    /// Exit with status 1 if anything differs from the config (all entries are still listed)
    #[usage(long, verbatim_doc_comment)]
    missing: bool,

    /// Prompt securely for missing bootstrap secret inputs
    #[usage(long)]
    prompt_secrets: bool,
}

/// Show what applying bootstrap resources would change
///
/// Covers accounts, packages, files and directories, system and user services,
/// the firewall, Compose projects, Git repositories, and macOS Spotlight
/// indexing, in dependency order. Hooks are listed with the action `run`, since a command cannot be diffed;
/// they do not count as changes for `--detailed-exitcode`. Dotfiles, shell
/// activation, macOS defaults, LaunchAgents and LaunchDaemons, systemd user
/// units, the login shell, tools, and the `bootstrap` task are not planned;
/// preview the whole run with `mise bootstrap --dry-run`.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise bootstrap plan", help = "Show the planned changes"),
    example("mise bootstrap plan --json", help = "Print the plan as JSON"),
    example(
        "mise bootstrap plan --detailed-exitcode",
        help = "Exit with status 2 if anything would change"
    )
)]
struct BootstrapPlan {
    /// Output a stable machine-readable plan in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit 0 if nothing would change, 2 if something would, 1 on errors or unknown state
    ///
    /// A resource's state is unknown when mise cannot reach its declared state
    /// on its own, for example a package whose manager is not available on this
    /// machine or cannot install the pinned version, or a service whose unit
    /// does not exist.
    #[usage(long)]
    detailed_exitcode: bool,

    /// Prompt securely for missing bootstrap secret inputs
    #[usage(long)]
    prompt_secrets: bool,

    /// Never ask for a sudo password; report state only root can read as unknown
    ///
    /// Files, directories, and the firewall that only root can inspect show
    /// `unknown (needs sudo)` instead, unless mise runs as root or `sudo -n`
    /// already works (a NOPASSWD rule or cached credentials).
    /// `mise bootstrap remote status` plans hosts this way.
    #[usage(long)]
    unprivileged: bool,
}

/// Remove what a config environment's bootstrap sections created
///
/// Removes the files, directories, user services, systemd user units, and
/// dotfile entries and edits that the named environments declare. Each named
/// environment's config is loaded for this command even when `-E` or
/// `MISE_ENV` does not select it.
///
/// mise plans the removal from the current config, not from a record of past
/// runs, so keep the environment's config files until cleanup is done. Anything
/// another selected config still declares is kept, and so is anything changed
/// since it was applied unless you pass `--force`. A directory is removed only
/// if it is empty afterward. Dotfile sources and config entries are left in
/// place.
///
/// It asks before removing anything unless `--yes`, `MISE_YES`, or the `yes`
/// setting is set, and fails when there is no terminal to ask. mise turns on
/// the `yes` setting when `CI` is set.
///
/// Packages, repositories, and Compose projects are not removed; the output
/// says how to clean them up. Accounts, system services, the firewall, and
/// other sections are left alone.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise bootstrap unapply ssh --dry-run",
        help = "Preview what removing the `ssh` environment's resources would do"
    ),
    example(
        "mise bootstrap unapply ssh",
        help = "Remove them after a confirmation prompt"
    ),
    example(
        "mise bootstrap unapply ssh gpg --yes",
        help = "Remove the resources of two environments without a prompt"
    )
)]
struct BootstrapUnapply {
    /// Config environments whose resources should be removed
    #[usage(value_name = "ENV", required = true)]
    environment: Vec<String>,

    /// Remove targets that changed since they were applied
    #[usage(long, short)]
    force: bool,

    /// Show what would be removed without removing anything
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,

    /// Prompt securely for missing bootstrap secret inputs
    #[usage(long)]
    prompt_secrets: bool,
}

/// Show non-composed bootstrap declarations in each selected configuration root (deprecated)
///
/// Use this to locate the origin of declarations before composition. For the
/// combined desired state and its changes, use `mise bootstrap plan`.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
struct BootstrapConfigRoots {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,
}

#[derive(Debug, Serialize)]
struct BootstrapConfigRootsOutput {
    roots: Vec<BootstrapConfigRootOutput>,
}

#[derive(Debug, Serialize)]
struct BootstrapConfigRootOutput {
    #[serde(serialize_with = "system::resources::serialize_path")]
    config_root: PathBuf,
    environments: Vec<String>,
    declares: BootstrapConfigRootDeclarations,
}

#[derive(Debug, Default, Serialize)]
struct BootstrapConfigRootDeclarations {
    packages: BootstrapDeclarationSurface,
    repos: BootstrapDeclarationSurface,
    accounts: BootstrapDeclarationSurface,
    hooks: BootstrapHookDeclarationSurface,
}

#[derive(Debug, Default, Serialize)]
struct BootstrapDeclarationSurface {
    count: usize,
    provenance: Vec<BootstrapDeclarationOrigin>,
}

#[derive(Debug, Default, Serialize)]
struct BootstrapHookDeclarationSurface {
    count: usize,
    phases: Vec<String>,
    provenance: Vec<BootstrapDeclarationOrigin>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
struct BootstrapDeclarationOrigin {
    #[serde(serialize_with = "system::resources::serialize_path")]
    config: PathBuf,
    environment: Vec<String>,
}

#[derive(Debug, usage_rs::Args)]
struct BootstrapApplySystemPlan {}

#[derive(Debug, usage_rs::Args)]
struct BootstrapApplyAccountPlan {}

#[derive(Debug, usage_rs::Args)]
struct BootstrapApplyServicePlan {}

#[derive(Debug, usage_rs::Args)]
struct BootstrapApplyFirewallPlan {}

#[derive(Debug, usage_rs::Args)]
struct BootstrapInspectFirewallPlan {}

#[derive(Debug, usage_rs::Args)]
struct BootstrapAccountToolsPlan {}

#[derive(Debug, usage_rs::Args)]
struct BootstrapInstallCommandLineTools {}

#[derive(Debug, usage_rs::Args)]
struct BootstrapInspectSystemFiles {}

#[derive(Debug, usage_rs::Args)]
struct BootstrapReadAuthorizedKeys {}

/// Run a user service that carries an environment (Windows, internal)
///
/// Task Scheduler's task XML has no environment block, so a service that
/// sets `environment` registers this as its action instead of naming its
/// program directly. It applies the stored environment, starts the service,
/// and stays for its lifetime as the process Task Scheduler tracks.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
struct BootstrapServiceExec {
    /// The user service to run
    name: String,

    /// The stored launch to run it from
    #[usage(long, value_name = "PATH")]
    launch: String,

    /// The digest of the launch the task was registered with
    #[usage(long, value_name = "HASH")]
    digest: String,
}

/// Manage Linux and macOS users and groups
///
/// Creates, updates, or removes the local accounts declared in
/// `[bootstrap.users]` and `[bootstrap.groups]` on Linux and macOS. Run `status` or
/// `apply --dry-run` before changing user IDs, group memberships, or account
/// state.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
struct BootstrapAccounts {
    #[usage(subcommand)]
    command: BootstrapAccountsCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapAccountsCommands {
    Apply(BootstrapAccountsApply),
    Status(BootstrapAccountsStatus),
}

/// Create, update, or remove the configured Linux and macOS users and groups
#[derive(Debug, usage_rs::Args)]
struct BootstrapAccountsApply {
    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,
}

/// Show the state of the configured Linux and macOS users and groups
#[derive(Debug, usage_rs::Args)]
struct BootstrapAccountsStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if any account differs from the config (all are still listed)
    #[usage(long)]
    missing: bool,
}

/// Manage system files and directories declared in `[bootstrap]`
///
/// Applies `[bootstrap.files]` and `[bootstrap.directories]`: paths that need a
/// specific owner, group, or mode, or that must exist or be absent system-wide,
/// such as configuration under /etc. For files in your home directory that you
/// edit, use `[dotfiles]` and `mise dotfiles`.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise bootstrap files status --missing",
        help = "Exit with status 1 if any file or directory differs from the config"
    ),
    example(
        "mise bootstrap files apply --dry-run",
        help = "Show what would change"
    ),
    example("mise bootstrap files apply --yes", help = "Apply without a prompt")
)]
struct BootstrapFiles {
    #[usage(subcommand)]
    command: BootstrapFilesCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapFilesCommands {
    Apply(BootstrapFilesApply),
    Status(BootstrapFilesStatus),
}

/// Create, update, or remove the configured system files and directories
#[derive(Debug, usage_rs::Args)]
struct BootstrapFilesApply {
    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,

    /// Prompt securely for missing bootstrap secret inputs
    #[usage(long)]
    prompt_secrets: bool,
}

/// Show the state of the configured system files and directories
#[derive(Debug, usage_rs::Args)]
struct BootstrapFilesStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if any file or directory differs from the config (all are still listed)
    #[usage(long)]
    missing: bool,

    /// Prompt securely for missing bootstrap secret inputs
    #[usage(long)]
    prompt_secrets: bool,
}

/// Manage SSH trust from `[bootstrap.ssh]`
///
/// `[bootstrap.ssh.authorized_keys.<user>]` sets the public keys that may log
/// in as a user, in `~<user>/.ssh/authorized_keys`. `mode = "ensure"` adds the
/// declared keys and keeps the others; `mode = "exact"` removes every key the
/// config does not declare, after saving the old file next to it.
/// `[bootstrap.ssh.config]` keeps `Host` entries in a marked region of your
/// `~/.ssh/config` and leaves the rest of the file alone.
///
/// Over SSH, or under sudo, an exact entry for the user you log in as is
/// refused when none of its keys is authorized now (or, when sshd exposes it,
/// when the key this session used is not declared), since applying it could
/// lock you out. `--force` applies it anyway.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise bootstrap ssh status --missing",
        help = "Exit with status 1 if any SSH entry differs from the config"
    ),
    example(
        "mise bootstrap ssh apply --dry-run",
        help = "Show the changes, including every key an exact entry removes"
    ),
    example("mise bootstrap ssh apply --yes", help = "Apply without a prompt")
)]
struct BootstrapSsh {
    #[usage(subcommand)]
    command: BootstrapSshCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapSshCommands {
    Apply(BootstrapSshApply),
    Status(BootstrapSshStatus),
}

/// Write the configured authorized keys and ~/.ssh/config Host entries
#[derive(Debug, usage_rs::Args)]
struct BootstrapSshApply {
    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,

    /// Apply an exact authorized_keys entry even when it could lock you out
    #[usage(long)]
    force: bool,
}

/// Show the state of the configured authorized keys and ~/.ssh/config Host entries
#[derive(Debug, usage_rs::Args)]
struct BootstrapSshStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if any entry differs from the config (all are still listed)
    #[usage(long)]
    missing: bool,
}

/// Manage services from `[bootstrap.services]`
///
/// System-scope entries, the default for entries without `builtin`, start,
/// stop, enable, disable, or mask systemd units that already exist on Linux.
/// User-scope entries (`scope = "user"`, or any `builtin` service) define a
/// service for the current user on every platform: a systemd user unit on
/// Linux, a LaunchAgent on macOS, or a Scheduled Task on Windows. For options
/// that only one platform has, see `mise bootstrap linux systemd-units` and
/// `mise bootstrap macos launchd-agents`.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise bootstrap services status",
        help = "Show the state of every declared service"
    ),
    example(
        "mise bootstrap services apply --dry-run",
        help = "Show what would change"
    ),
    example(
        "mise bootstrap services remove mise-history",
        help = "Uninstall a user service"
    )
)]
struct BootstrapServices {
    #[usage(subcommand)]
    command: BootstrapServicesCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapServicesCommands {
    Apply(BootstrapServicesApply),
    Remove(BootstrapServicesRemove),
    Status(BootstrapServicesStatus),
}

/// Apply the service state declared in `[bootstrap.services]`
///
/// With no name, applies every declared service. With names, applies only
/// those and leaves every other declared service as it is.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise bootstrap services apply --dry-run",
        help = "Show what would change"
    ),
    example(
        "mise bootstrap services apply mise-history --yes",
        help = "Apply one service and leave the others as they are"
    )
)]
struct BootstrapServicesApply {
    /// Names of the services to apply, as declared in `[bootstrap.services]` (default: all)
    #[usage(value_name = "NAME")]
    names: Vec<String>,

    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,

    /// Skip `restart_when` checks: restart services that need it without waiting
    #[usage(long)]
    force_restart: bool,
}

/// Uninstall a user-scope service
///
/// Removing a user-scope entry from config does not uninstall its systemd
/// unit, LaunchAgent, or Scheduled Task. Use this command to uninstall it,
/// whether or not it is still declared. If the entry is still declared, the
/// next `mise bootstrap` installs it again.
///
/// It removes the dev.mise.NAME.service unit or dev.mise.NAME.plist agent, so it
/// also removes one that [bootstrap.linux.systemd.units] or
/// [bootstrap.macos.launchd.agents] wrote under that name. It does not remove
/// .timer units.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise bootstrap services remove mise-history --dry-run",
        help = "Preview uninstalling the user service named mise-history"
    )
)]
struct BootstrapServicesRemove {
    /// Name of the installed user service
    name: String,

    /// Show what would be removed without removing it
    #[usage(long, short = 'n')]
    dry_run: bool,
}

/// Show the state of services from `[bootstrap.services]`
#[derive(Debug, usage_rs::Args)]
struct BootstrapServicesStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if any service differs from the config (all are still listed)
    #[usage(long)]
    missing: bool,
}

/// Manage the host firewall from `[bootstrap.linux.firewall]` or `[bootstrap.macos.firewall]`
///
/// On Linux it works with nftables, firewalld, or UFW, and keeps mise's rules
/// separate from other host rules. On macOS it drives the Application Firewall
/// with `socketfilterfw`. Over SSH, mise refuses a policy that would block the
/// current connection unless the config sets `allow_lockout = true`. Check
/// `apply --dry-run` before applying a policy to a remote machine.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise bootstrap firewall status", help = "Show the firewall's state"),
    example(
        "mise bootstrap firewall apply --dry-run",
        help = "Show the policy and rules that would change"
    )
)]
struct BootstrapFirewall {
    #[usage(subcommand)]
    command: BootstrapFirewallCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapFirewallCommands {
    Apply(BootstrapFirewallApply),
    Status(BootstrapFirewallStatus),
}

/// Apply the firewall from `[bootstrap.linux.firewall]` or `[bootstrap.macos.firewall]`
#[derive(Debug, usage_rs::Args)]
struct BootstrapFirewallApply {
    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,
}

/// Show the state of the firewall from `[bootstrap.linux.firewall]` or `[bootstrap.macos.firewall]`
#[derive(Debug, usage_rs::Args)]
struct BootstrapFirewallStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if the firewall differs from the config
    #[usage(long)]
    missing: bool,
}

/// Manage Docker Compose projects from `[bootstrap.compose]`
///
/// Needs a running Docker engine and the Docker Compose command on this
/// machine.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise bootstrap compose status",
        help = "Show the state of every declared project"
    ),
    example(
        "mise bootstrap compose apply --dry-run",
        help = "Show what would change"
    )
)]
struct BootstrapCompose {
    #[usage(subcommand)]
    command: BootstrapComposeCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapComposeCommands {
    Apply(BootstrapComposeApply),
    Status(BootstrapComposeStatus),
}

/// Apply Docker Compose projects from `[bootstrap.compose]`
#[derive(Debug, usage_rs::Args)]
struct BootstrapComposeApply {
    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,
}

/// Show the state of Docker Compose projects from `[bootstrap.compose]`
#[derive(Debug, usage_rs::Args)]
struct BootstrapComposeStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if any Compose project differs from the config (all are still listed)
    #[usage(long)]
    missing: bool,
}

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
        "mise bootstrap remote --host ubuntu@cache.example.com -i ~/.ssh/mise-cache --install-mise",
        help = "Leave mise installed on the host after the run"
    ),
    example(
        "mise bootstrap remote --host devbox --github-relay-read-only --github-relay-repo example/setup",
        help = "Let the host read one private GitHub repository during the run"
    )
)]
struct BootstrapRemote {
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
    /// are not asked. See https://mise.jdx.dev/bootstrap/remote.html#sudo.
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

    /// Overwrite files on each target that conflict with whole-file dotfile entries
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
    /// https://mise.jdx.dev/bootstrap/remote.html#rolling-apply.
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
/// user, port, identity file, and `ssh_options`. Nothing is uploaded and mise is
/// not needed on the host.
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

/// Inspect bootstrap secret inputs without revealing their values
///
/// Secret inputs are values declared in `[bootstrap.secrets]` that file and
/// dotfile templates read with `secret()`. mise reads them from environment
/// variables, or prompts for missing ones with `--prompt-secrets`.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
struct BootstrapSecrets {
    #[usage(subcommand)]
    command: BootstrapSecretsCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapSecretsCommands {
    Status(BootstrapSecretsStatus),
}

/// Show whether declared bootstrap secret inputs are available
#[derive(Debug, usage_rs::Args)]
struct BootstrapSecretsStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if a declared secret input is unset, empty, or not valid Unicode
    #[usage(long)]
    missing: bool,
}

/// Manage packages from `[bootstrap.packages]`
///
/// Declare packages as `"manager:package" = "version"`. `apply` installs what
/// is missing and removes what is declared absent, `use` adds an entry and
/// installs it, and `upgrade` updates configured packages that are installed.
/// `prune` uninstalls Homebrew formulae, casks, or package plugin packages that
/// no config declares. `import` records installed Homebrew formulae, and
/// `status` shows what differs from the config. See
/// https://mise.jdx.dev/bootstrap/packages/ for each package manager.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
struct BootstrapPackages {
    #[usage(subcommand)]
    command: BootstrapPackagesCommands,
}

/// [experimental] Apply `[bootstrap.settings]` through bootstrap settings plugins
///
/// A bootstrap settings plugin reads and writes the settings of one program or
/// desktop, such as a Linux distro's appearance settings. mise compares the
/// values in `[bootstrap.settings.<plugin>]` with the values the plugin reports
/// and asks it to write only the ones that differ.
/// See https://mise.jdx.dev/bootstrap/settings-plugins.html
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
struct BootstrapSettings {
    #[usage(subcommand)]
    command: BootstrapSettingsCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapSettingsCommands {
    Apply(BootstrapSettingsApply),
    Status(BootstrapSettingsStatus),
}

/// Write the settings that differ from `[bootstrap.settings]`
///
/// It does not ask for confirmation.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
struct BootstrapSettingsApply {
    /// Plugins whose sections to apply; all of them by default
    #[usage(value_name = "PLUGIN")]
    plugins: Vec<String>,

    /// Show which settings would change without changing them
    #[usage(long, short = 'n')]
    dry_run: bool,
}

/// Show each setting in `[bootstrap.settings]` and its current value
#[derive(Debug, usage_rs::Args)]
struct BootstrapSettingsStatus {
    /// Plugins whose sections to show; all of them by default
    #[usage(value_name = "PLUGIN")]
    plugins: Vec<String>,

    /// Exit with status 1 if a setting differs from the config or its plugin cannot run
    #[usage(long)]
    missing: bool,

    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,
}

/// Manage package manager plugins declared in `[bootstrap.plugins]`
///
/// A package plugin adds a package manager, such as one for VS Code extensions,
/// that `[bootstrap.packages]` entries can use. `mise bootstrap` installs
/// plugins before packages; when you run the narrower commands, run
/// `plugins apply` before `packages apply`. Installing a plugin does not
/// install its packages.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
struct BootstrapPlugins {
    #[usage(subcommand)]
    command: BootstrapPluginsCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapPluginsCommands {
    Apply(BootstrapPluginsApply),
    Status(BootstrapPluginsStatus),
}

/// Install package manager plugins declared in `[bootstrap.plugins]`
///
/// It does not ask for confirmation.
#[derive(Debug, usage_rs::Args)]
struct BootstrapPluginsApply {
    /// Show which plugins would be installed without installing them
    #[usage(long, short = 'n')]
    dry_run: bool,
}

/// Show whether declared package manager plugins are installed
#[derive(Debug, usage_rs::Args)]
struct BootstrapPluginsStatus {
    /// Exit with status 1 if a declared plugin is not installed
    #[usage(long)]
    missing: bool,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapPackagesCommands {
    #[usage(alias = "install")]
    Apply(install::SystemInstall),
    #[cfg(unix)]
    Brew(super::system::brew::SystemBrew),
    Export(export::SystemExport),
    Import(import::SystemImport),
    Prune(prune::SystemPrune),
    Status(status::SystemStatus),
    Upgrade(upgrade::SystemUpgrade),
    Use(r#use::SystemUse),
    Where(super::system::r#where::SystemWhere),
}

/// Manage Git repositories from `[bootstrap.repos]`
///
/// A repository with uncommitted changes, a different origin, or something
/// other than a Git checkout at its path stops `apply` and `update` before
/// anything changes. Pass `--skip-dirty` to skip repositories with uncommitted
/// changes and continue with the rest.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
struct BootstrapRepos {
    #[usage(subcommand)]
    command: BootstrapReposCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapReposCommands {
    Apply(BootstrapReposApply),
    Exec(BootstrapReposExec),
    Status(BootstrapReposStatus),
    Update(BootstrapReposUpdate),
}

/// Clone missing Git repositories and check out configured refs
#[derive(Debug, usage_rs::Args)]
struct BootstrapReposApply {
    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,

    /// Skip repositories with local changes instead of failing
    #[usage(long)]
    skip_dirty: bool,
}

/// Clone missing Git repositories and fast-forward the rest
///
/// For a repository without a `ref`, fetches and fast-forwards the current
/// branch; one with a detached HEAD is skipped with a warning. A repository
/// with a `ref` is checked out at that ref.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise bootstrap repos update --dry-run",
        help = "Show the Git commands that would run"
    ),
    example(
        "mise bootstrap repos update ~/src/mise",
        help = "Update one repository"
    )
)]
struct BootstrapReposUpdate {
    /// Only update repositories at these paths, as written in config or expanded (for example ~/src/mise)
    #[usage(value_name = "PATH")]
    paths: Vec<String>,

    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,

    /// Skip repositories with local changes instead of failing
    #[usage(long)]
    skip_dirty: bool,
}

/// Run a command in each configured Git repository
///
/// Put the command and its arguments after `--`. Paths before `--` select
/// repositories. The command runs directly, without a shell, so pipes and `&&`
/// do not work. Missing or conflicting repositories are skipped with a
/// warning. Use `--continue-on-error` to visit the rest after a failure.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise bootstrap repos exec -- git status --short",
        help = "Show uncommitted changes in every repository"
    ),
    example(
        "mise bootstrap repos exec ~/src/mise -- git log -1",
        help = "Run a command in one repository"
    ),
    example(
        "mise bootstrap repos exec --continue-on-error -- git fetch",
        help = "Fetch every repository, even after one fails"
    )
)]
struct BootstrapReposExec {
    /// Run only in repositories at these paths, as written in config or expanded
    #[usage(value_name = "PATH")]
    paths: Vec<String>,

    /// Continue running in other repositories after a command fails
    #[usage(long, short = 'c')]
    continue_on_error: bool,

    /// Print the commands that would run without running them
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Command and arguments to run in each repository
    #[usage(double_dash = "required", required = true)]
    command: Vec<String>,
}

/// Show the state of Git repositories from `[bootstrap.repos]`
#[derive(Debug, usage_rs::Args)]
struct BootstrapReposStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if any repository differs from the config (all are still listed)
    #[usage(long, verbatim_doc_comment)]
    missing: bool,
}

/// Manage macOS preferences, LaunchAgents, LaunchDaemons, and the Xcode Command Line Tools
///
/// Preferences come from `[bootstrap.settings.macos]`, LaunchAgents and
/// LaunchDaemons from `[bootstrap.macos.launchd]`, and the Command Line Tools
/// from `[bootstrap.macos] command_line_tools`.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
struct BootstrapMacos {
    #[usage(subcommand)]
    command: BootstrapMacosCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapMacosCommands {
    CommandLineTools(BootstrapCommandLineTools),
    Defaults(BootstrapMacosDefaults),
    #[usage(name = "launchd-agents", alias = "launchd")]
    LaunchdAgents(BootstrapLaunchd),
    #[usage(name = "launchd-daemons")]
    LaunchdDaemons(BootstrapLaunchdDaemons),
}

/// Manage systemd user units from `[bootstrap.linux.systemd.units]`
///
/// The host firewall in `[bootstrap.linux.firewall]` is managed by
/// `mise bootstrap firewall`.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
struct BootstrapLinux {
    #[usage(subcommand)]
    command: BootstrapLinuxCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapLinuxCommands {
    #[usage(name = "systemd-units", alias = "systemd")]
    SystemdUnits(BootstrapSystemd),
}

/// Manage macOS preferences such as Dock, Finder, and keyboard settings
///
/// Applies `[bootstrap.settings.macos]`: its `defaults`, `dock`, `finder`,
/// `keyboard`, `trackpad`, and `login_items` tables, and its
/// `[[bootstrap.settings.macos.defaults_entries]]` array of tables.
/// Preferences are written the way `defaults write` writes them. mise does not
/// restart apps: Dock, Finder, and some others show a change only after they
/// relaunch. It also sets `[bootstrap.settings.macos.power]` with `pmset` and
/// `scope = "system"` preferences in /Library/Preferences, both with sudo,
/// turns Spotlight indexing on or off, as `[bootstrap.settings.macos.spotlight]`
/// declares, with `sudo mdutil -a`, for the volumes mounted when it runs that
/// Spotlight can index, and fails when a `[bootstrap.settings.macos.expect]`
/// check does not hold. Other `[bootstrap.settings.<plugin>]` sections are applied by
/// bootstrap settings plugins through `mise bootstrap settings`.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
struct BootstrapMacosDefaults {
    #[usage(subcommand)]
    command: BootstrapMacosDefaultsCommands,
}

/// Manage macOS preferences (use `mise bootstrap macos defaults`)
///
/// This older spelling keeps working.
#[derive(Debug, usage_rs::Args)]
struct BootstrapMacosDefaultsCompat {
    #[usage(subcommand)]
    command: BootstrapMacosDefaultsCompatCommands,
}

// The children of a hidden compatibility command are hidden too, so their
// reference pages are not generated a second time.
#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapMacosDefaultsCompatCommands {
    #[usage(hide = true)]
    Apply(BootstrapMacosDefaultsApply),
    #[usage(hide = true)]
    Status(BootstrapMacosDefaultsStatus),
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapMacosDefaultsCommands {
    Apply(BootstrapMacosDefaultsApply),
    Status(BootstrapMacosDefaultsStatus),
}

/// Write the configured macOS preferences
#[derive(Debug, usage_rs::Args)]
struct BootstrapMacosDefaultsApply {
    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,
}

/// Show the state of the configured macOS preferences
#[derive(Debug, usage_rs::Args)]
struct BootstrapMacosDefaultsStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if any preference differs from the config (all are still listed)
    #[usage(long, verbatim_doc_comment)]
    missing: bool,
}

/// Install the Xcode Command Line Tools without the GUI dialog
///
/// With `command_line_tools = true` in `[bootstrap.macos]`, `mise bootstrap`
/// installs the tools before system packages when they are missing. These
/// commands check or install them on their own, whatever the config says.
///
/// The tools count as installed when `xcode-select -p` succeeds and
/// /Library/Developer/CommandLineTools/usr/bin/git exists. mise installs them
/// with `softwareupdate`, as root, so it works over SSH where
/// `xcode-select --install` would open a dialog nobody can click.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
struct BootstrapCommandLineTools {
    #[usage(subcommand)]
    command: BootstrapCommandLineToolsCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapCommandLineToolsCommands {
    Apply(BootstrapCommandLineToolsApply),
    Status(BootstrapCommandLineToolsStatus),
}

/// Install the Xcode Command Line Tools if they are missing
#[derive(Debug, usage_rs::Args)]
#[usage(
    example(
        "mise bootstrap macos command-line-tools apply --dry-run",
        help = "Say whether the tools would be installed"
    ),
    example("mise bootstrap macos command-line-tools apply")
)]
struct BootstrapCommandLineToolsApply {
    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    dry_run: bool,
}

/// Show whether the Xcode Command Line Tools are installed
#[derive(Debug, usage_rs::Args)]
struct BootstrapCommandLineToolsStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if the tools are not installed
    #[usage(long, verbatim_doc_comment)]
    missing: bool,
}

/// Manage macOS LaunchAgents from `[bootstrap.macos.launchd.agents]`
///
/// Writes each agent to ~/Library/LaunchAgents/dev.mise.<name>.plist and loads
/// it into your GUI login session. Run it as the user who owns the agents; an
/// SSH session without a GUI login may not be able to load them. For a user
/// service that also works on Linux and Windows, use `[bootstrap.services]`
/// with `scope = "user"`.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
struct BootstrapLaunchd {
    #[usage(subcommand)]
    command: BootstrapLaunchdCommands,
}

/// Manage macOS LaunchAgents (use `mise bootstrap macos launchd-agents`)
///
/// This older spelling keeps working.
#[derive(Debug, usage_rs::Args)]
struct BootstrapLaunchdCompat {
    #[usage(subcommand)]
    command: BootstrapLaunchdCompatCommands,
}

// The children of a hidden compatibility command are hidden too, so their
// reference pages are not generated a second time.
#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapLaunchdCompatCommands {
    #[usage(hide = true)]
    Apply(BootstrapLaunchdApply),
    #[usage(hide = true)]
    Status(BootstrapLaunchdStatus),
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapLaunchdCommands {
    Apply(BootstrapLaunchdApply),
    Status(BootstrapLaunchdStatus),
}

/// Install and load LaunchAgents from `[bootstrap.macos.launchd.agents]`
#[derive(Debug, usage_rs::Args)]
struct BootstrapLaunchdApply {
    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,

    /// Skip `restart_when` checks: restart services that need it without waiting
    #[usage(long)]
    force_restart: bool,
}

/// Show the state of the configured LaunchAgents
#[derive(Debug, usage_rs::Args)]
struct BootstrapLaunchdStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if any LaunchAgent differs from the config (all are still listed)
    #[usage(long, verbatim_doc_comment)]
    missing: bool,
}

/// Manage macOS LaunchDaemons from `[bootstrap.macos.launchd.daemons]`
///
/// Writes each daemon to /Library/LaunchDaemons/dev.mise.<name>.plist, owned
/// by root:wheel with mode 0644, and loads it into the system domain, so it
/// runs at boot without anyone logged in. Writing the plist and running
/// `launchctl` need root, so mise asks for sudo, but only when a daemon has to
/// change. A loaded daemon whose plist matches is left alone.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
struct BootstrapLaunchdDaemons {
    #[usage(subcommand)]
    command: BootstrapLaunchdDaemonsCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapLaunchdDaemonsCommands {
    Apply(BootstrapLaunchdDaemonsApply),
    Status(BootstrapLaunchdDaemonsStatus),
}

/// Install and load LaunchDaemons from `[bootstrap.macos.launchd.daemons]`
#[derive(Debug, usage_rs::Args)]
struct BootstrapLaunchdDaemonsApply {
    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,

    /// Skip `restart_when` checks: restart services that need it without waiting
    #[usage(long)]
    force_restart: bool,
}

/// Show the state of the configured LaunchDaemons
#[derive(Debug, usage_rs::Args)]
struct BootstrapLaunchdDaemonsStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if any LaunchDaemon differs from the config (all are still listed)
    #[usage(long, verbatim_doc_comment)]
    missing: bool,
}

/// Manage systemd user units from `[bootstrap.linux.systemd.units]`
///
/// Writes unit files to ~/.config/systemd/user, then enables and starts them
/// as configured. An entry with `state = "absent"` is stopped, disabled, and
/// deleted instead. Units run with your permissions and need a reachable
/// systemd user manager. For system units, or a user service that also works
/// on macOS and Windows, use `[bootstrap.services]`.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
struct BootstrapSystemd {
    #[usage(subcommand)]
    command: BootstrapSystemdCommands,
}

/// Manage systemd user units (use `mise bootstrap linux systemd-units`)
///
/// This older spelling keeps working.
#[derive(Debug, usage_rs::Args)]
struct BootstrapSystemdCompat {
    #[usage(subcommand)]
    command: BootstrapSystemdCompatCommands,
}

// The children of a hidden compatibility command are hidden too, so their
// reference pages are not generated a second time.
#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapSystemdCompatCommands {
    #[usage(hide = true)]
    Apply(BootstrapSystemdApply),
    #[usage(hide = true)]
    Status(BootstrapSystemdStatus),
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapSystemdCommands {
    Apply(BootstrapSystemdApply),
    Status(BootstrapSystemdStatus),
}

/// Install and start the configured systemd user units
#[derive(Debug, usage_rs::Args)]
struct BootstrapSystemdApply {
    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,

    /// Skip `restart_when` checks: restart services that need it without waiting
    #[usage(long)]
    force_restart: bool,
}

/// Show the state of the configured systemd user units
#[derive(Debug, usage_rs::Args)]
struct BootstrapSystemdStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if any unit differs from the config (all are still listed)
    #[usage(long, verbatim_doc_comment)]
    missing: bool,
}

/// Manage mise shell activation from `[bootstrap.mise_shell_activate]`
///
/// Writes a managed activation block into each configured shell startup file.
/// It does not activate mise in the shell you run it from; open a new shell
/// afterward.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
struct BootstrapShell {
    #[usage(subcommand)]
    command: BootstrapShellCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapShellCommands {
    Apply(BootstrapShellApply),
    Status(BootstrapShellStatus),
}

/// Write mise activation into the configured shell startup files
#[derive(Debug, usage_rs::Args)]
struct BootstrapShellApply {
    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,
}

/// Show the state of the configured shell activation
#[derive(Debug, usage_rs::Args)]
struct BootstrapShellStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if any shell activation differs from the config (all are still listed)
    #[usage(long, verbatim_doc_comment)]
    missing: bool,
}

/// Manage your login shell from `[bootstrap.user]`
///
/// Run it as the user whose shell should change. The new shell applies to
/// future logins, not to the shell running this command.
#[derive(Debug, usage_rs::Args)]
#[usage(verbatim_doc_comment)]
struct BootstrapUser {
    #[usage(subcommand)]
    command: BootstrapUserCommands,
}

#[derive(Debug, usage_rs::Subcommands)]
enum BootstrapUserCommands {
    Apply(BootstrapUserApply),
    Status(BootstrapUserStatus),
}

/// Set your login shell from `[bootstrap.user]`
#[derive(Debug, usage_rs::Args)]
struct BootstrapUserApply {
    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,
}

/// Show whether your login shell matches `[bootstrap.user]`
#[derive(Debug, usage_rs::Args)]
struct BootstrapUserStatus {
    /// Output in JSON format
    #[usage(long, short = 'J')]
    json: bool,

    /// Exit with status 1 if your login shell differs from the config
    #[usage(long, verbatim_doc_comment)]
    missing: bool,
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
        // `--from` and `--adopt` hand the flag to the full run they start in the
        // checkout, so only a subcommand can't use it.
        if self.prompt_vars && self.command.is_some() {
            bail!("--prompt-vars only applies to a full `mise bootstrap` run, not a subcommand");
        }
        if self.save_env && self.command.is_some() {
            bail!("--save-env only applies to a full `mise bootstrap` run, not a subcommand");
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
            // `mise bootstrap --dry-run settings apply` must not write settings,
            // nor `mise bootstrap --dry-run macos launchd-daemons apply` system
            // files, nor `mise bootstrap --dry-run macos defaults apply`
            // preferences or Spotlight indexing, nor
            // `mise bootstrap --dry-run accounts apply` users and groups, nor
            // `--dry-run ssh apply` authorized keys.
            if self.dry_run {
                match &mut command {
                    Commands::Accounts(BootstrapAccounts {
                        command: BootstrapAccountsCommands::Apply(apply),
                    }) => apply.dry_run = true,
                    Commands::Settings(BootstrapSettings {
                        command: BootstrapSettingsCommands::Apply(apply),
                    }) => apply.dry_run = true,
                    Commands::MacosDefaults(BootstrapMacosDefaultsCompat {
                        command: BootstrapMacosDefaultsCompatCommands::Apply(apply),
                    })
                    | Commands::Macos(BootstrapMacos {
                        command:
                            BootstrapMacosCommands::Defaults(BootstrapMacosDefaults {
                                command: BootstrapMacosDefaultsCommands::Apply(apply),
                            }),
                    }) => apply.dry_run = true,
                    Commands::Macos(BootstrapMacos {
                        command:
                            BootstrapMacosCommands::LaunchdDaemons(BootstrapLaunchdDaemons {
                                command: BootstrapLaunchdDaemonsCommands::Apply(apply),
                            }),
                    }) => apply.dry_run = true,
                    Commands::Macos(BootstrapMacos {
                        command:
                            BootstrapMacosCommands::CommandLineTools(BootstrapCommandLineTools {
                                command: BootstrapCommandLineToolsCommands::Apply(apply),
                            }),
                    }) => apply.dry_run = true,
                    Commands::Ssh(BootstrapSsh {
                        command: BootstrapSshCommands::Apply(apply),
                    }) => apply.dry_run = true,
                    _ => {}
                }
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
            // Anything that ran before this point (such as tool purgatory cleanup)
            // may have cached config whose vars never had the chance to prompt.
            Config::reset().await?;
        }
        let generation = OperationScope::begin("bootstrap", self.dry_run).await?;
        let result = self.run_phases().await;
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
        result.map(|_| ())
    }

    /// Every bootstrap part in order. Returns what ran for the generation
    /// record; declined prompts end the run early with a note.
    async fn run_phases(&self) -> Result<Summary> {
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
        let part_flags = as_user::PartFlags {
            dry_run: self.dry_run,
            update: self.update,
            upgrade: self.upgrade,
            skip_dirty: self.skip_dirty,
            prune_dotfiles: self.prune_dotfiles,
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
        if !self.dry_run && !skip.contains(&BootstrapPart::Dotfiles) {
            let files = system::files::files_from_config(&config)?;
            system::files::preflight_templates(&config, &files, &secrets)?;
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
        if notifications_configured {
            let (files, directories) = managed_system_files
                .as_ref()
                .expect("configured notifications came from managed files");
            let services = configured_services
                .as_ref()
                .expect("configured notifications prepared services");
            let user_services = system::services_common::user_service_names(&config)?;
            system::services::validate_notifications(files, directories, services, &user_services)?;
        }
        let mut managed_services =
            services_enabled.then_some(configured_services.unwrap_or_default());
        let user_services = if services_enabled {
            system::user_services::requests_from_config(&config)?
        } else {
            vec![]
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
            Some(system::compose::prepare_requests_from_config(&config)?)
        };
        let dry_run_compose_actions = if self.dry_run
            && managed_compose
                .as_ref()
                .is_some_and(|projects| !projects.is_empty())
        {
            let plan = system::resources::plan(
                &config,
                &secrets,
                !skip.contains(&BootstrapPart::Firewall),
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
        let mut post_packages_ran = false;

        let allow_pending_accounts = if let Some(accounts) = managed_accounts {
            if accounts.groups.is_empty() && accounts.users.is_empty() {
                debug!("bootstrap: no [bootstrap.groups] or [bootstrap.users] configured");
                true
            } else {
                info!("bootstrap: accounts");
                system::accounts::apply(accounts, self.dry_run, self.yes)?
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

        if let Some(services) = &mut managed_services {
            let mut gated_services = system::services::GatedServices::default();
            system::services::inspect_requests(services);
            if services.is_empty() {
                debug!("bootstrap: no [bootstrap.services] configured");
            } else {
                info!("bootstrap: system services");
                gated_services = system::services::apply_with_notifications(
                    services,
                    &notified_services,
                    self.dry_run,
                    self.yes,
                )?;
            }
            let early = user_services
                .iter()
                .filter(|request| !request.requires_tools)
                .cloned()
                .collect::<Vec<_>>();
            // System services that wait for `restart_when` are applied after
            // the user services, so that a busy one holds none of them up.
            let user =
                apply_user_services(&early, self.dry_run, self.yes, Some(&mut follow_up)).await;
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
            debug!("bootstrap: no [bootstrap.linux.firewall] configured");
        }

        if let Some(projects) = &mut managed_compose {
            system::compose::inspect_requests(projects);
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

        if skip.contains(&BootstrapPart::Repos) {
            debug!("bootstrap: repos skipped");
        } else {
            self.run_hooks(&config, &hooks, BootstrapHookPhase::PreRepos)
                .await?;
            let repos = system::repos_from_config(&config);
            if let Some(user) = as_user.as_ref().filter(|_| !repos.is_empty()) {
                as_user::run_part(user, BootstrapPart::Repos, part_flags)?;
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

        if skip.contains(&BootstrapPart::Dotfiles) {
            debug!("bootstrap: dotfiles skipped");
            if !self.dry_run {
                config = checked(Config::reset().await?)?;
                hooks = system::hooks_from_config(&config);
            }
        } else if let Some(user) = &as_user {
            self.run_hooks(&config, &hooks, BootstrapHookPhase::PreDotfiles)
                .await?;
            let files = system::files::files_from_config(&config)?;
            let edits = system::edits::edits_from_config(&config)?;
            // a prune removes the account's dotfiles that are no longer declared
            if files.is_empty() && edits.is_empty() && !self.prune_dotfiles {
                debug!("bootstrap: no [dotfiles] entries configured, skipping");
            } else {
                as_user::run_part(user, BootstrapPart::Dotfiles, part_flags)?;
            }
            // as in the branch below: a hook may have changed root's config
            if !self.dry_run {
                config = checked(Config::reset().await?)?;
                hooks = system::hooks_from_config(&config);
            }
            self.run_hooks(&config, &hooks, BootstrapHookPhase::PostDotfiles)
                .await?;
        } else {
            self.run_hooks(&config, &hooks, BootstrapHookPhase::PreDotfiles)
                .await?;
            let files = system::files::files_from_config(&config)?;
            // loaded before any file is written: this also refuses an edit on
            // a file an absent entry removes
            let edits = system::edits::edits_from_config(&config)?;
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
            let mut simulated_bodies = DryRunTexts::default();
            let mut files = files;
            let mut edits = edits;
            let config_pass_files = system::files::with_dependencies(&files, |req| {
                is_config_target(&config, &req.target)
            });
            let config_edits = edits
                .iter()
                .filter(|req| is_config_target(&config, &req.path))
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
            if !config_pass_files.is_empty() || !config_edits.is_empty() {
                let pass = ConfigPass {
                    reload: &reload,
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
                    secrets: &secrets,
                };
                let Some(done) =
                    apply_config_entries(&config, &config_pass_files, &config_pass_edits, &pass)?
                else {
                    return Ok(declined());
                };
                let apply_config = if self.dry_run {
                    let simulated =
                        simulate_dotfiles_dry_run(&config, &files, &edits, &mut simulated_bodies)?;
                    let simulated =
                        checked(config.with_bootstrap_dry_run_config_files(simulated)?)?;
                    dry_run_base = Some(simulated.clone());
                    simulated
                } else {
                    checked(Config::reset().await?)?
                };
                files = system::files::files_from_config(&apply_config)?;
                edits = system::edits::edits_from_config(&apply_config)?;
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
                    let secrets = system::secrets::resolve(apply_config, self.prompt_secrets)?;
                    if !self.dry_run {
                        system::files::preflight_templates(apply_config, &files, &secrets)?;
                    }
                    if !write_and_reload_with(&reload, self.dry_run, |written| {
                        self.apply_dotfiles(apply_config, &files, &edits, &secrets, written)
                    })? {
                        return Ok(declined());
                    }
                }
            } else if (!files.is_empty() || !edits.is_empty())
                && !write_and_reload_with(&reload, self.dry_run, |written| {
                    self.apply_dotfiles(&config, &files, &edits, &secrets, written)
                })?
            {
                return Ok(declined());
            }
            if self.dry_run {
                // on top of the first pass's simulation, so what it would write
                // counts even when the new config no longer lists it, and an
                // edit it applied is not replayed over a later copy
                let config_files = simulate_dotfiles_dry_run(
                    dry_run_base.as_ref().unwrap_or(&config),
                    &files,
                    &edits,
                    &mut simulated_bodies,
                )?;
                config =
                    checked(config.with_bootstrap_dry_run_config_files(config_files.clone())?)?;
                hooks = system::hooks_from_config(&config);
                dry_run_config_files = Some(config_files);
            } else {
                config = checked(Config::reset().await?)?;
                hooks = system::hooks_from_config(&config);
            }
            // after the reload, so a configuration entry that deselects a group
            // releases that group's files in this run
            // (declining its prompt skips the prune, as in `mise dot apply`)
            if self.prune_dotfiles {
                write_and_reload_with(&reload, self.dry_run, |written| {
                    info!("bootstrap: pruning dotfiles");
                    prune_orphans(&config, self.dry_run, false, self.yes, written)?;
                    Ok(true)
                })?;
            }
            self.run_hooks(&config, &hooks, BootstrapHookPhase::PostDotfiles)
                .await?;
        }

        if skip.contains(&BootstrapPart::Shell) {
            debug!("bootstrap: shell activation skipped");
        } else {
            let activations = dry_run_config_files
                .as_ref()
                .map(|files| {
                    system::shell_activation_from_config_files(&system::bootstrap_host::view_map(
                        files,
                    ))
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
                let report =
                    install::apply_launchd_with_report(agents, self.dry_run, self.yes).await?;
                if let Some(reason) = report.skipped_reason {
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
                    follow_up
                        .add_skipped(format!("launchd: {requested} daemon(s) skipped ({reason})"));
                }
            }
        }

        if skip.contains(&BootstrapPart::Systemd) {
            debug!("bootstrap: systemd user services skipped");
        } else {
            let units = system::systemd_from_config(&config);
            if units.is_empty() {
                debug!("bootstrap: no [bootstrap.linux.systemd.units] configured, skipping");
            } else if !cfg!(target_os = "linux") {
                debug!("bootstrap: systemd user services skipped (only available on linux)");
            } else {
                info!("bootstrap: systemd user services");
                let requested = units.len();
                let report =
                    install::apply_systemd_with_report(units, self.dry_run, self.yes).await?;
                if let Some(reason) = report.skipped_reason {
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
                    Upgrade::new_bare(self.dry_run, self.yes).run().await?;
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

        // Settings plugins run after tools, like package plugins: a plugin's `requires` may be a
        // tool this run just installed.
        if skip.contains(&BootstrapPart::Settings) {
            debug!("bootstrap: settings plugins skipped");
        } else {
            for item in apply_bootstrap_settings(&config, &[], self.dry_run).await? {
                follow_up.add_skipped(item);
            }
        }

        // resolved again: the run may have installed a durable mise since
        // the requests were first built (a remote-staged bootstrap)
        let late = if services_enabled {
            system::user_services::requests_from_config(&config)?
                .into_iter()
                .filter(|request| request.requires_tools)
                .collect::<Vec<_>>()
        } else {
            vec![]
        };
        if !late.is_empty() {
            if skip.contains(&BootstrapPart::Tools) {
                info!("bootstrap: tools skipped; user services with requires_tools still converge");
            }
            apply_user_services(&late, self.dry_run, self.yes, Some(&mut follow_up)).await?;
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
        for held in system::restart_gate::take_held() {
            follow_up.add_skipped(held);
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
        Ok(summary)
    }

    async fn run_from(&self) -> Result<()> {
        let (expanded, adopt_branch) = match self.adopt.as_deref() {
            Some(adopt) => {
                let (url, branch) = parse_adopt_source(adopt)?;
                (Some(url), branch)
            }
            None => (None, None),
        };
        if let Some(dir) = self.config_dir.as_deref() {
            validate_config_dir_arg(dir)?;
        }
        if let Some(url) = expanded.as_deref() {
            system::git_prerequisites::ensure(url, self.yes, self.dry_run).await?;
            if let Some(branch) = adopt_branch.as_deref() {
                require_adopt_branch(url, branch)?;
            }
        }
        // A setup repository must not bypass the released checkout-origin
        // guard and install its files inside another repository's checkout.
        if let Some(url) = expanded.as_deref() {
            let config_dir = system::history::tracked::global_config_dir();
            if config_dir.join(".git").exists() {
                validate_bootstrap_checkout(&config_dir, url)?;
            }
        }
        // a history-managed setup repository is not cloned into the
        // configuration directory: its branch goes into mise's own store and
        // its files are written by the same recoverable pull as any other
        // incoming change; the ordinary bootstrap then runs from them
        if let Some(url) = expanded.as_deref()
            && let Some(outcome) =
                system::history::sync::onboard::from_git(system::history::sync::onboard::Adopt {
                    url,
                    branch: adopt_branch.as_deref(),
                    yes: self.yes,
                    dry_run: self.dry_run,
                    replace_history: self.replace_history,
                    take_remote_all: self.take_remote_all,
                    keep_local: self.keep_local.clone(),
                    json: self.json,
                })
                .await?
        {
            if self.json {
                miseprintln!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "paths": outcome.plan }))?
                );
                return Ok(());
            }
            if self.dry_run {
                if let Some(preview) = outcome.preview_config.as_ref() {
                    self.run_child_bootstrap(preview.path().to_path_buf())
                        .await?;
                }
                return Ok(());
            }
            // the configuration that arrived is what to bootstrap from; one
            // held for a decision leaves the existing one, whose tasks and
            // installations are not what was asked for
            if outcome.setup_held {
                bail!(
                    "the setup from {url} is paused; nothing was bootstrapped. `mise dot status` lists the paths that need attention. Existing files that differ are kept until you decide: `mise dot pull --take-remote-all` chooses the repository's version for every conflict, or `mise dot pull --take-remote <path>` and `mise dot pull --keep-local <path>` decide one at a time. A path held for another reason, such as a directory where the repository has a file, says so in `mise dot status` and needs that fix instead. Then run `mise bootstrap`"
                );
            }
            let config_dir = system::history::tracked::global_config_dir();
            self.run_child_bootstrap(config_dir).await?;
            if !outcome.durable_access {
                warn!("ongoing synchronization still needs credentials on this host (see above)");
            }
            return Ok(());
        }
        // an ordinary repository of global config is cloned, not merged
        // file by file: there is no plan to print and no conflict to keep
        if let Some(url) = expanded.as_deref()
            && (self.json || !self.keep_local.is_empty())
        {
            let flag = if self.json { "--json" } else { "--keep-local" };
            bail!(
                "{flag} needs a setup repository shared with `mise dot origin set`; {url} is an ordinary repository of global config"
            );
        }
        let (url, git_ref, checkout) = if let Some(url) = expanded.as_deref() {
            let checkout = crate::env::MISE_GLOBAL_CONFIG_FILE
                .as_deref()
                .map(|path| {
                    path.parent()
                        .filter(|parent| !parent.as_os_str().is_empty())
                        .unwrap_or_else(|| Path::new("."))
                })
                .unwrap_or(*dirs::CONFIG)
                .to_path_buf();
            (url.to_string(), adopt_branch.clone(), checkout)
        } else {
            let (url, git_ref) = mise_util::remote_source::RemoteSource::parse_git_repo(
                self.from.as_deref().expect("--from was provided"),
            )?;
            (
                url,
                git_ref,
                self.from_dir
                    .clone()
                    .unwrap_or_else(|| dirs::DATA.join("bootstrap-repo")),
            )
        };

        system::git_prerequisites::ensure(&url, self.yes, self.dry_run).await?;
        let checkout_is_empty = checkout.is_dir() && checkout.read_dir()?.next().is_none();
        let reuse_checkout = checkout.exists() && !checkout_is_empty;
        if reuse_checkout {
            validate_bootstrap_checkout(&checkout, &url)?;
            if let Some(branch) = adopt_branch.as_deref() {
                require_checkout_on_branch(&checkout, branch)?;
            }
        }
        // The clone or pull changes the config checkout before the child
        // process records the bootstrap itself, so it is a generation of its
        // own. A checkout reused as-is changes nothing and records nothing.
        let mutates_checkout = !reuse_checkout || self.update;
        // Opening the scope reads the config the existing checkout holds,
        // which a broken commit stops from loading; the pull is how the fix
        // arrives. So when only that config fails to load, pull without the
        // history record, but still under the operation lock. Any other
        // error opening the scope, such as a lock timeout, stops the run.
        let (generation, fallback_lock) = if !mutates_checkout {
            (None, None)
        } else if reuse_checkout && !self.dry_run && system::host::config().await.is_err() {
            debug!("bootstrap: pulling the source without a history record");
            (
                None,
                Some(system::history::scope::hold_operation_lock().await?),
            )
        } else {
            (
                Some(OperationScope::begin("bootstrap --from", self.dry_run).await?),
                None,
            )
        };
        let checked_out = checkout_bootstrap_repository(
            &url,
            git_ref.as_deref(),
            &checkout,
            reuse_checkout,
            self.update,
            self.dry_run,
        );
        // the record says why a pull or clone failed, not just that it did
        if let Some(generation) = generation {
            match &checked_out {
                Ok(_) => generation.finish(
                    None,
                    Some(Summary {
                        message: Some(format!("checkout of {url}")),
                    }),
                ),
                Err(err) => generation.finish(Some(format!("{err:#}")), None),
            }
        }
        // the child takes the operation lock for its own record, so the
        // fallback lock must not outlive the checkout
        drop(fallback_lock);
        if !checked_out? {
            return Ok(());
        }

        self.run_child_bootstrap(checkout).await
    }

    /// Fast-forwards the Git checkout of the global config. Returns whether
    /// it moved to a new commit.
    async fn update_global_config_checkout(&self, checkout: &Path) -> Result<bool> {
        if self.dry_run {
            miseprintln!(
                "Would run: git -C {} pull --ff-only",
                checkout.display_user()
            );
            return Ok(false);
        }
        let before = git_stdout(checkout, ["rev-parse", "HEAD"]);
        // Opening the scope reads the config the checkout holds now, which is
        // the very thing a broken commit stops from loading. The pull is how a
        // machine gets the fix, so when only that config fails to load, pull
        // without the history record, but still under the operation lock so
        // it cannot overlap an operation that holds it. A lock timeout, or any
        // other error opening the scope, stops the update.
        let (generation, _lock) = match system::host::config().await {
            Ok(_) => (
                Some(OperationScope::begin("bootstrap --update", false).await?),
                None,
            ),
            Err(err) => {
                debug!("bootstrap: pulling the global config without a history record: {err:#}");
                (
                    None,
                    Some(system::history::scope::hold_operation_lock().await?),
                )
            }
        };
        let pulled = run_bootstrap_git(checkout, ["pull", "--ff-only"]);
        match (&pulled, generation) {
            (Ok(()), Some(generation)) => {
                journal::note(format!(
                    "updated the checkout of the global config in {}",
                    checkout.display_user()
                ));
                generation.finish(
                    None,
                    Some(Summary {
                        message: Some("checkout of the global config".into()),
                    }),
                );
            }
            (Err(err), Some(generation)) => generation.finish(Some(format!("{err:#}")), None),
            (_, None) => {}
        }
        pulled.wrap_err_with(|| {
            format!(
                "could not fast-forward the global config in {}",
                checkout.display_user()
            )
        })?;
        Ok(git_stdout(checkout, ["rev-parse", "HEAD"]) != before)
    }

    /// Runs the bootstrap itself as a child process from `checkout` (the
    /// global configuration directory for `--adopt`), trusted for it.
    async fn run_child_bootstrap(&self, checkout: PathBuf) -> Result<()> {
        let checkout = dunce::canonicalize(&checkout)?;
        let mut command = Command::new(std::env::current_exe()?);
        // the checkout, and with it any config directory inside it, is
        // already where `--update` wanted it
        command.env(CONFIG_UPDATED_ENV, "1");
        command.args(bootstrap_from_child_args(
            &checkout,
            &crate::env::ARGS.read().unwrap(),
        ));
        if let Some(dir) = self.config_dir.as_deref() {
            let selected = checkout_config_dir(&checkout, dir)?;
            // a dry run changes nothing, so it previews from the directory itself
            let config_dir = if self.dry_run {
                selected
            } else {
                link_config_dir(&selected)?
            };
            command.env("MISE_CONFIG_DIR", config_dir);
            // MISE_GLOBAL_CONFIG_FILE, or its MISE_CONFIG_FILE fallback, would
            // make one file the whole global config, skipping the directory's
            // conf.d/ and config.<env>.toml
            command.env_remove("MISE_GLOBAL_CONFIG_FILE");
            command.env_remove("MISE_CONFIG_FILE");
        }
        if self.adopt.is_some() {
            // a dry run previews from `checkout` itself, which may be a staged
            // copy of a setup repository's configuration
            let config_dir = if self.dry_run {
                checkout.clone()
            } else {
                let config_dir = crate::env::MISE_CONFIG_DIR.as_path();
                if config_dir.is_absolute() {
                    config_dir.to_path_buf()
                } else {
                    std::env::current_dir()?.join(config_dir)
                }
            };
            command.env("MISE_CONFIG_DIR", config_dir);

            // only a global config file the user chose: setting one otherwise
            // would hide the directory's conf.d/ and config.<env>.toml
            if let Some(file_name) = crate::env::MISE_GLOBAL_CONFIG_FILE
                .as_deref()
                .and_then(Path::file_name)
            {
                command.env("MISE_GLOBAL_CONFIG_FILE", checkout.join(file_name));
            }
        }

        let mut trusted = std::env::split_paths(
            &std::env::var_os("MISE_TRUSTED_CONFIG_PATHS").unwrap_or_default(),
        )
        .collect::<Vec<_>>();
        trusted.push(checkout);
        command.env("MISE_TRUSTED_CONFIG_PATHS", std::env::join_paths(trusted)?);
        let status = command.status()?;
        if !status.success() {
            bail!("bootstrap from repository failed with {status}");
        }
        Ok(())
    }

    /// The dotfiles phase's whole-file entries, then its edits, appending
    /// each written target to `written`. Returns `false` when a prompt was
    /// declined.
    fn apply_dotfiles(
        &self,
        config: &Config,
        files: &[system::files::FileRequest],
        edits: &[system::edits::EditRequest],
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
            if !system::files::apply(config, files, &opts, secrets, written)? {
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
            executor: None,
            telemetry: None,
            task_history: None,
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

/// Re-run the original bootstrap invocation from the checkout, preserving
/// global controls such as `--no-hooks`. Remove only arguments that describe
/// the parent checkout operation and replace any original working directory.
fn bootstrap_from_child_args(checkout: &Path, args: &[String]) -> Vec<OsString> {
    let mut forwarded = vec![OsString::from("--cd"), checkout.as_os_str().to_owned()];
    let mut args = args.iter().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--replace-history" | "--take-remote-all" | "--json" => {}
            "--from" | "--adopt" | "--from-dir" | "--config-dir" | "--keep-local" | "--cd"
            | "-C" => {
                args.next();
            }
            _ if arg.starts_with("--from=")
                || arg.starts_with("--adopt=")
                || arg.starts_with("--keep-local=")
                || arg.starts_with("--from-dir=")
                || arg.starts_with("--config-dir=")
                || arg.starts_with("--cd=")
                || arg.starts_with("-C") && arg.len() > 2 => {}
            _ => {
                forwarded.push(arg.into());
                if global_option_takes_value(arg)
                    && let Some(value) = args.next()
                {
                    forwarded.push(value.into());
                }
            }
        }
    }
    forwarded
}

/// `--config-dir` names a directory of the checkout, so it must be relative and
/// never climb out of it. Checked before cloning, so a typo costs no clone.
fn validate_config_dir_arg(dir: &Path) -> Result<()> {
    let inside = dir
        .components()
        .all(|component| matches!(component, Component::Normal(_) | Component::CurDir));
    if !inside {
        bail!(
            "--config-dir {} must be a path inside the checkout, relative to it",
            dir.display()
        );
    }
    Ok(())
}

/// The global config directory `--config-dir` selects in `checkout`. A symlink
/// inside the repository must not point the global config outside it.
fn checkout_config_dir(checkout: &Path, dir: &Path) -> Result<PathBuf> {
    let joined = checkout.join(dir);
    if !joined.is_dir() {
        bail!(
            "--config-dir {} is not a directory in the checkout {}",
            dir.display(),
            checkout.display()
        );
    }
    let resolved = dunce::canonicalize(&joined)?;
    if !resolved.starts_with(checkout) {
        bail!(
            "--config-dir {} resolves to {}, outside the checkout {}",
            dir.display(),
            resolved.display(),
            checkout.display()
        );
    }
    Ok(resolved)
}

/// Links mise's config directory to `selected`, as `--adopt` clones into it,
/// so this bootstrap and every later command read it there, and
/// `{{ mise_config_dir }}` names the same place on every run. Whatever is
/// there already must be missing, an empty directory, or this link; anything
/// else is left alone.
fn link_config_dir(selected: &Path) -> Result<PathBuf> {
    let link = dirs::CONFIG.to_path_buf();
    let link = if link.is_absolute() {
        link
    } else {
        std::env::current_dir()?.join(link)
    };
    if crate::file::is_symlink_or_junction(&link) {
        if dunce::canonicalize(&link).is_ok_and(|resolved| resolved == selected) {
            return Ok(link);
        }
        bail!(
            "{} is already a link; remove it to use --config-dir {}",
            link.display_user(),
            selected.display_user()
        );
    }
    match link.read_dir() {
        Ok(mut entries) => {
            if entries.next().is_some() {
                bail!(
                    "{} already holds a global config; move it aside to use --config-dir {}",
                    link.display_user(),
                    selected.display_user()
                );
            }
            std::fs::remove_dir(&link)?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) if link.exists() => bail!(
            "{} is not a directory; move it aside to use --config-dir {}",
            link.display_user(),
            selected.display_user()
        ),
        Err(err) => return Err(err.into()),
    }
    if let Some(parent) = link.parent() {
        crate::file::create_dir_all(parent)?;
    }
    crate::file::make_dir_link(selected, &link)?;
    info!(
        "bootstrap: linked {} to {}",
        link.display_user(),
        selected.display_user()
    );
    Ok(link)
}

/// Re-run this invocation with `environments` selected, preserving every other
/// argument so options such as `--cd` and `--log-level` still apply.
fn unapply_child_args(environments: &str, args: &[String]) -> Vec<OsString> {
    let mut forwarded = vec![OsString::from("--env"), OsString::from(environments)];
    let mut args = args.iter().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            // The selection is replaced, and `--cd` already took effect in this
            // process: the child inherits that directory, and a relative path
            // would resolve a second time from it.
            "--env" | "-E" | "--profile" | "-P" | "--cd" | "-C" => {
                args.next();
            }
            _ if arg.starts_with("--env=")
                || arg.starts_with("--profile=")
                || arg.starts_with("--cd=")
                || (arg.starts_with("-E") || arg.starts_with("-P") || arg.starts_with("-C"))
                    && arg.len() > 2 => {}
            _ => {
                forwarded.push(arg.into());
                if global_option_takes_value(arg)
                    && let Some(value) = args.next()
                {
                    forwarded.push(value.into());
                }
            }
        }
    }
    forwarded
}

/// Whether a global option consumes the argument after it. Both child-argument
/// builders drop `--cd`/`-C` and the selection options before consulting this,
/// so those are listed for correctness rather than for a current caller.
fn global_option_takes_value(arg: &str) -> bool {
    matches!(
        arg,
        "--cd"
            | "-C"
            | "--env"
            | "-E"
            | "--jobs"
            | "-j"
            | "--profile"
            | "-P"
            | "--shell"
            | "-s"
            | "--tool"
            | "-t"
            | "--log-level"
            | "--output"
    )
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

fn config_files_after_dotfiles_dry_run(
    config: &Config,
    files: &[FileRequest],
    edits: &[system::edits::EditRequest],
) -> Result<config::ConfigMap> {
    simulate_dotfiles_dry_run(config, files, edits, &mut DryRunTexts::default())
}

/// What a dry-run simulation knows about each config target: the text it
/// would write, and the targets whose text is not known because a template
/// would have to be rendered.
#[derive(Default)]
struct DryRunTexts {
    bodies: indexmap::IndexMap<PathBuf, String>,
    unavailable: HashSet<PathBuf>,
}

/// Like `config_files_after_dotfiles_dry_run`, with the simulated text of each
/// config target kept in `bodies`, so a later pass edits what an earlier one
/// would have written rather than the file on disk.
fn simulate_dotfiles_dry_run(
    config: &Config,
    files: &[FileRequest],
    edits: &[system::edits::EditRequest],
    texts: &mut DryRunTexts,
) -> Result<config::ConfigMap> {
    let mut config_files = config.config_files.clone();
    let DryRunTexts {
        bodies,
        unavailable: unavailable_bodies,
    } = texts;
    for file in files {
        if !is_simulated_config_target(config, &file.target) {
            continue;
        }
        if file.mode == FileMode::Absent {
            // removed by the apply; a later edit starts from an empty file
            config_files.shift_remove(&file.target);
            unavailable_bodies.remove(&file.target);
            bodies.insert(file.target.clone(), String::new());
            continue;
        }
        if file.mode != FileMode::Content && !file.source.is_file() {
            continue;
        }
        // a template is rendered only with the renderer that cannot run
        // commands, read the environment or files, or resolve secrets, so a
        // preview has no side effects. A template that needs more is not
        // rendered: its target leaves the simulation, as the file on disk may
        // be stale
        let rendered = if file.mode == FileMode::Template {
            match system::files::render_template_for_oci(config, file) {
                Ok(body) => Some(body),
                Err(err) => {
                    config_files.shift_remove(&file.target);
                    unavailable_bodies.insert(file.target.clone());
                    debug!(
                        "bootstrap: template config target {} not rendered in dry-run config \
                         simulation: {err}",
                        file.target.display()
                    );
                    continue;
                }
            }
        } else {
            None
        };
        let contents = if let Some(body) = rendered {
            Ok(body)
        } else if file.mode == system::files::FileMode::Content {
            Ok(file.content.clone().expect("inline content"))
        } else {
            crate::file::read_to_string(&file.source)
        };
        match contents {
            Ok(body) => match parse_mise_config_body(&file.target, &body) {
                Ok(cf) => {
                    unavailable_bodies.remove(&file.target);
                    bodies.insert(file.target.clone(), body);
                    config_files.insert(file.target.clone(), cf);
                }
                Err(err) => {
                    warn!(
                        "[dotfiles].\"{}\": failed to parse config source {}: {err}",
                        file.target_raw,
                        file.source.display()
                    );
                }
            },
            Err(err) => {
                warn!(
                    "[dotfiles].\"{}\": failed to read config source {}: {err}",
                    file.target_raw,
                    file.source.display()
                );
            }
        }
    }
    for edit in edits {
        if !is_simulated_config_target(config, &edit.path) {
            continue;
        }
        if unavailable_bodies.contains(&edit.path) {
            debug!(
                "bootstrap: edit for config target {} skipped in dry-run config simulation \
                 because the preceding file template was not rendered",
                edit.path.display()
            );
            continue;
        }
        let body = match bodies.get(&edit.path) {
            Some(body) => body.clone(),
            None if edit.path.exists() => match crate::file::read_to_string(&edit.path) {
                Ok(body) => body,
                Err(err) => {
                    warn!(
                        "[dotfiles].\"{}\": failed to read config target {}: {err}",
                        edit.config_key(),
                        edit.path.display()
                    );
                    continue;
                }
            },
            None => String::new(),
        };
        match system::edits::apply_dry_run_to_string(config, edit, &body) {
            Ok(Some(body)) => match parse_mise_config_body(&edit.path, &body) {
                Ok(cf) => {
                    bodies.insert(edit.path.clone(), body);
                    config_files.insert(edit.path.clone(), cf);
                }
                Err(err) => {
                    warn!(
                        "[dotfiles].\"{}\": failed to parse edited config target {}: {err}",
                        edit.config_key(),
                        edit.path.display()
                    );
                }
            },
            Ok(None) => {
                debug!(
                    "bootstrap: edited config target {} skipped in dry-run config simulation \
                     because the edit requires template rendering",
                    edit.path.display()
                );
            }
            Err(err) => {
                warn!(
                    "[dotfiles].\"{}\": failed to simulate config edit for {}: {err}",
                    edit.config_key(),
                    edit.path.display()
                );
            }
        }
    }
    Ok(config_files)
}

fn parse_mise_config_body(
    path: &std::path::Path,
    body: &str,
) -> Result<Arc<dyn config::config_file::ConfigFile>> {
    Ok(Arc::new(
        config::config_file::mise_toml::MiseToml::from_str(body, path)?,
    ))
}

/// Whether a dotfile target is mise configuration: a conventional config path
/// or a file this run already loaded.
fn is_config_target(config: &Config, path: &std::path::Path) -> bool {
    is_mise_config_target(path) || config.config_files.contains_key(path)
}

/// A config target the dry-run simulation can parse as TOML: a loaded
/// `.tool-versions` or idiomatic version file is not.
fn is_simulated_config_target(config: &Config, path: &std::path::Path) -> bool {
    is_config_target(config, path)
        && (!is_miserc_filename(path) || config.config_files.contains_key(path))
        && (!config.config_files.contains_key(path)
            || path.extension().is_some_and(|ext| ext == "toml")
            || config::config_file::is_mise_toml_filename(path))
}

/// A miserc file has its own schema (`env` is a list there), so the preview
/// must not read it as a config file. `miserc.toml` is one only directly in a
/// config directory: in `conf.d/` it is an ordinary config fragment.
fn is_miserc_filename(path: &std::path::Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    match name {
        ".miserc.toml" | ".miserc.local.toml" => true,
        "miserc.toml" | "miserc.local.toml" => path.parent().is_some_and(|parent| {
            parent == *dirs::CONFIG || parent == *dirs::SYSTEM_CONFIG || parent.ends_with(".config")
        }),
        _ => false,
    }
}

fn is_mise_config_target(path: &std::path::Path) -> bool {
    [
        &*crate::env::MISE_GLOBAL_CONFIG_FILE,
        &*crate::env::MISE_SYSTEM_CONFIG_FILE,
    ]
    .into_iter()
    .any(|file| file.as_deref() == Some(path))
        || path.starts_with(*dirs::CONFIG)
        || path.starts_with(*dirs::SYSTEM_CONFIG)
        || config::DEFAULT_CONFIG_FILENAMES.iter().any(|filename| {
            filename.ends_with(".toml") && !filename.contains('*') && path.ends_with(filename)
        })
        || (path.extension().is_some_and(|ext| ext == "toml")
            && path
                .parent()
                .is_some_and(|parent| parent.ends_with(".config/mise/conf.d")))
}

const DECLINED: &str = "dotfiles apply declined";

fn declined() -> Summary {
    Summary {
        message: Some(DECLINED.into()),
    }
}

fn is_declined(summary: &Summary) -> bool {
    summary.message.as_deref() == Some(DECLINED)
}

impl Commands {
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
            Self::AccountToolsPlan(cmd) => Box::pin(async move { cmd.run() }),
            Self::InstallCommandLineTools(cmd) => Box::pin(async move { cmd.run() }),
            Self::ServiceExec(cmd) => Box::pin(cmd.run()),
            Self::AsUser(cmd) => Box::pin(async move { cmd.run() }),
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
            Self::Pull(cmd) => Box::pin(cmd.run()),
            Self::Remote(cmd) => Box::pin(cmd.run()),
            Self::Repos(cmd) => Box::pin(cmd.run()),
            Self::Secrets(cmd) => Box::pin(cmd.run()),
            Self::Ssh(cmd) => Box::pin(cmd.run()),
            Self::Services(cmd) => Box::pin(cmd.run()),
            Self::Settings(cmd) => Box::pin(cmd.run()),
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

impl BootstrapPlan {
    async fn run(self) -> Result<()> {
        if self.unprivileged {
            crate::ui::sudo::set_inspection_without_prompt(true);
        }
        let config = Config::get().await?;
        system::repeat::check(&*config)?;
        let secrets = system::secrets::resolve(&config, self.prompt_secrets)?;
        let mut plan = system::resources::plan(
            &config,
            &secrets,
            true,
            system::managed_files::PlannedPrincipals::MustExist,
        )
        .await?;
        system::resources::add_repos_and_hooks(&mut plan, &config, bootstrap_hooks_enabled())
            .await?;
        let output = plan.output()?;
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&output)?);
        } else if output.resources.is_empty() {
            info!("nothing configured for bootstrap planning");
        } else {
            let mut table = MiseTable::new(
                false,
                &[
                    "Action", "Resource", "Phase", "Current", "Desired", "Config",
                ],
            );
            for resource in &output.resources {
                table.add_row(vec![
                    resource.action.to_string(),
                    resource.id.to_string(),
                    resource
                        .phase
                        .map(|phase| phase.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    resource.current.clone(),
                    resource.desired.clone(),
                    resource
                        .origin
                        .as_ref()
                        .map(|origin| origin.config.display_user())
                        .unwrap_or_default(),
                ]);
            }
            table.print()?;
            miseprintln!(
                "Plan: {} create, {} update, {} unchanged, {} remove, {} run, {} unknown",
                output.summary.create,
                output.summary.update,
                output.summary.unchanged,
                output.summary.remove,
                output.summary.run,
                output.summary.unknown,
            );
        }
        if self.detailed_exitcode {
            if output.summary.has_unknown() {
                bail!("bootstrap plan contains resources with unknown state");
            }
            if output.summary.has_changes() {
                return Err(crate::request_exit(2));
            }
        }
        Ok(())
    }
}

impl BootstrapUnapply {
    async fn run(self) -> Result<()> {
        if let Some(status) = self.run_with_environments_selected()? {
            if !status.success() {
                bail!("bootstrap unapply failed with {status}");
            }
            return Ok(());
        }
        OperationScope::wrap("bootstrap unapply", self.dry_run, self.run_inner()).await
    }

    /// Re-run this command with the requested environments selected.
    ///
    /// Their config files are only loaded when they are part of the selection,
    /// and the rest of the selection has to stay in place so a resource another
    /// module still declares is visible. Returns `None` once nothing is missing.
    fn run_with_environments_selected(&self) -> Result<Option<std::process::ExitStatus>> {
        let selected = &*crate::env::MISE_ENV;
        if self
            .environment
            .iter()
            .all(|environment| selected.contains(environment))
        {
            return Ok(None);
        }
        let mut environments = selected.clone();
        for environment in &self.environment {
            if !environments.contains(environment) {
                environments.push(environment.clone());
            }
        }
        let mut command = Command::new(std::env::current_exe()?);
        command.args(unapply_child_args(
            &environments.join(","),
            &crate::env::ARGS.read().unwrap(),
        ));
        // The directory has already been entered, by `--cd` or by this variable.
        // The child inherits it, and a relative value would be applied a second
        // time, landing one level deeper or failing outright.
        command.env_remove("MISE_CD");
        Ok(Some(command.status()?))
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        let secrets = system::secrets::resolve(&config, self.prompt_secrets)?;
        let opts = system::unapply::UnapplyOpts {
            dry_run: self.dry_run,
            force: self.force,
            verbose: config::Settings::get().verbose,
        };
        let unapply = system::unapply::plan(&config, &self.environment, &secrets, &opts).await?;
        for skip in &unapply.skipped {
            warn!("{} {}: keeping it, {}", skip.kind, skip.name, skip.reason);
        }
        for uncovered in &unapply.uncovered {
            info!(
                "{} declaration(s) in [{}] are not removed by unapply: {}",
                uncovered.count, uncovered.section, uncovered.command
            );
        }
        if unapply.is_empty() {
            info!("nothing to remove for {}", self.environment.join(", "));
            return Ok(());
        }
        let mut table = MiseTable::new(false, &["Action", "Resource"]);
        for removal in &unapply.removals {
            table.add_row(vec![
                "remove".to_string(),
                format!("{}:{}", removal.kind, removal.name),
            ]);
        }
        table.print()?;
        // The global `--yes`, `MISE_YES`, and the `yes` setting answer this
        // question as much as the subcommand flag does.
        if !self.dry_run && !self.yes && !config::Settings::get().yes {
            let message = format!(
                "bootstrap: remove {} resource(s) contributed by {}?",
                unapply.removals.len(),
                self.environment.join(", ")
            );
            // Defaults to no: this removes resources, so neither an unanswered
            // prompt nor one nobody saw may be read as consent.
            match crate::ui::prompt::confirm_with_default(message, false)? {
                Confirmation::Yes => {}
                Confirmation::No | Confirmation::Unanswered => {
                    info!("bootstrap unapply: skipped");
                    return Ok(());
                }
                Confirmation::Unavailable => bail!(
                    "mise bootstrap unapply requires confirmation but there was nobody to ask; pass --yes to remove non-interactively"
                ),
            }
        }
        system::unapply::execute(&config, &unapply, &secrets, &opts).await
    }
}

impl BootstrapConfigRoots {
    async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let roots = config
            .selected_bootstrap_config_maps()
            .map(|(config_root, config_files)| {
                let mut environments = vec![];
                let mut declares = BootstrapConfigRootDeclarations::default();
                for cf in config_files.values().rev() {
                    let environment = config::environments_for_config_path(cf.get_path());
                    for name in &environment {
                        if !environments.contains(name) {
                            environments.push(name.clone());
                        }
                    }
                    let Some(bootstrap) = cf.bootstrap_config() else {
                        continue;
                    };
                    let origin = BootstrapDeclarationOrigin {
                        config: cf.get_path().to_path_buf(),
                        environment,
                    };
                    declares.packages.add(bootstrap.packages.len(), &origin);
                    declares.repos.add(bootstrap.repos.len(), &origin);
                    declares
                        .accounts
                        .add(bootstrap.users.len() + bootstrap.groups.len(), &origin);
                    declares.hooks.add(bootstrap.hooks.keys(), &origin);
                }
                BootstrapConfigRootOutput {
                    config_root: config_root.to_path_buf(),
                    environments,
                    declares,
                }
            })
            .collect();
        let output = BootstrapConfigRootsOutput { roots };

        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&output)?);
        } else if output.roots.is_empty() {
            info!("no [bootstrap].config_roots configured");
        } else {
            let mut table = MiseTable::new(
                false,
                &[
                    "Config Root",
                    "Environments",
                    "Packages",
                    "Repos",
                    "Accounts",
                    "Hooks",
                    "Hook Phases",
                ],
            );
            for root in output.roots {
                table.add_row(vec![
                    root.config_root.display_user().to_string(),
                    root.environments.join(", "),
                    root.declares.packages.count.to_string(),
                    root.declares.repos.count.to_string(),
                    root.declares.accounts.count.to_string(),
                    root.declares.hooks.count.to_string(),
                    root.declares.hooks.phases.join(", "),
                ]);
            }
            table.print()?;
        }
        Ok(())
    }
}

impl BootstrapDeclarationSurface {
    fn add(&mut self, count: usize, origin: &BootstrapDeclarationOrigin) {
        if count == 0 {
            return;
        }
        self.count += count;
        if !self.provenance.contains(origin) {
            self.provenance.push(origin.clone());
        }
    }
}

impl BootstrapHookDeclarationSurface {
    fn add<'a>(
        &mut self,
        phases: impl IntoIterator<Item = &'a String>,
        origin: &BootstrapDeclarationOrigin,
    ) {
        let mut count = 0;
        for phase in phases {
            count += 1;
            let phase = BootstrapHookPhase::parse(phase)
                .map(|phase| phase.to_string())
                .unwrap_or_else(|| phase.clone());
            if !self.phases.contains(&phase) {
                self.phases.push(phase);
            }
        }
        if count > 0 {
            self.count += count;
            if !self.provenance.contains(origin) {
                self.provenance.push(origin.clone());
            }
        }
    }
}

impl BootstrapApplySystemPlan {
    fn run(self) -> Result<()> {
        system::managed_files::apply_privileged_plan_from_stdin()
    }
}

impl BootstrapApplyAccountPlan {
    fn run(self) -> Result<()> {
        system::accounts::apply_privileged_plan_from_stdin()
    }
}

impl BootstrapApplyServicePlan {
    fn run(self) -> Result<()> {
        system::services::apply_privileged_plan_from_stdin()
    }
}

impl BootstrapApplyFirewallPlan {
    fn run(self) -> Result<()> {
        system::firewall::apply_privileged_plan_from_stdin()
    }
}

impl BootstrapAccountToolsPlan {
    fn run(self) -> Result<()> {
        system::account_tools::run_privileged_plan_from_stdin()
    }
}

impl BootstrapInspectFirewallPlan {
    fn run(self) -> Result<()> {
        system::firewall::inspect_privileged_plan_from_stdin()
    }
}

impl BootstrapInstallCommandLineTools {
    fn run(self) -> Result<()> {
        system::command_line_tools::install_privileged()
    }
}

impl BootstrapInspectSystemFiles {
    fn run(self) -> Result<()> {
        system::managed_files::inspect_privileged_files_from_stdin()
    }
}

impl BootstrapReadAuthorizedKeys {
    fn run(self) -> Result<()> {
        system::ssh::read_privileged_authorized_keys_from_stdin()
    }
}

impl BootstrapSsh {
    async fn run(self) -> Result<()> {
        match self.command {
            BootstrapSshCommands::Apply(command) => command.run().await,
            BootstrapSshCommands::Status(command) => command.run().await,
        }
    }
}

impl BootstrapSshApply {
    async fn run(self) -> Result<()> {
        OperationScope::wrap("bootstrap ssh apply", self.dry_run, self.run_inner()).await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        let requests = system::ssh::requests_from_config(&config)?;
        if requests.is_empty() {
            info!("no [bootstrap.ssh] entries configured");
            return Ok(());
        }
        system::ssh::apply(&requests, self.dry_run, self.yes, self.force)
    }
}

impl BootstrapSshStatus {
    async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let requests = system::ssh::requests_from_config(&config)?;
        system::ssh::warn_about_current(&requests);
        let resources = system::ssh::plans(&requests)?;
        let missing = resources
            .iter()
            .any(|resource| resource.action != ResourceAction::Noop);
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&resources)?);
        } else if resources.is_empty() {
            info!("no [bootstrap.ssh] entries configured");
        } else {
            let mut table = MiseTable::new(
                false,
                &["Action", "Resource", "Current", "Desired", "Config"],
            );
            for resource in resources {
                table.add_row(vec![
                    resource.action.to_string(),
                    resource.id.to_string(),
                    resource.current,
                    resource.desired,
                    resource
                        .origin
                        .map(|origin| origin.config.display_user())
                        .unwrap_or_default(),
                ]);
            }
            table.print()?;
        }
        if self.missing && missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

impl BootstrapAccounts {
    async fn run(self) -> Result<()> {
        match self.command {
            BootstrapAccountsCommands::Apply(command) => command.run().await,
            BootstrapAccountsCommands::Status(command) => command.run().await,
        }
    }
}

impl BootstrapAccountsApply {
    async fn run(self) -> Result<()> {
        OperationScope::wrap("bootstrap accounts apply", self.dry_run, self.run_inner()).await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        let requests = system::accounts::requests_from_config(&config)?;
        system::accounts::apply(&requests, self.dry_run, self.yes)?;
        Ok(())
    }
}

impl BootstrapAccountsStatus {
    async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let requests = system::accounts::requests_from_config(&config)?;
        let resources = system::accounts::plans(&requests);
        let missing = resources
            .iter()
            .any(|resource| resource.action != system::resources::ResourceAction::Noop);
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&resources)?);
        } else if resources.is_empty() {
            info!("no bootstrap users or groups configured");
        } else {
            let mut table = MiseTable::new(false, &["Action", "Resource", "Current", "Desired"]);
            for resource in resources {
                table.add_row(vec![
                    resource.action.to_string(),
                    resource.id.to_string(),
                    resource.current,
                    resource.desired,
                ]);
            }
            table.print()?;
        }
        if self.missing && missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

impl BootstrapFiles {
    async fn run(self) -> Result<()> {
        match self.command {
            BootstrapFilesCommands::Apply(command) => command.run().await,
            BootstrapFilesCommands::Status(command) => command.run().await,
        }
    }
}

impl BootstrapFilesApply {
    async fn run(self) -> Result<()> {
        OperationScope::wrap("bootstrap files apply", self.dry_run, self.run_inner()).await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        let secrets = system::secrets::resolve(&config, self.prompt_secrets)?;
        let (files, directories, not_inspected) = if self.dry_run {
            system::managed_files::status_requests_from_config(&config, &secrets)?
        } else {
            let (files, directories) =
                system::managed_files::requests_from_config(&config, &secrets)?;
            (files, directories, vec![])
        };
        let mut services = if files.iter().any(|file| !file.notify.is_empty())
            || directories
                .iter()
                .any(|directory| !directory.notify.is_empty())
        {
            let services = system::services::prepare_requests_from_config(&config)?;
            let user_services = system::services_common::user_service_names(&config)?;
            system::services::validate_notifications(
                &files,
                &directories,
                &services,
                &user_services,
            )?;
            Some(services)
        } else {
            None
        };
        let accounts = if system::accounts::SUPPORTED {
            Some(system::accounts::requests_from_config(&config)?)
        } else {
            None
        };
        let report = system::managed_files::apply_with_accounts(
            &files,
            &directories,
            accounts.as_ref(),
            false,
            system::managed_files::MissingPrincipals::Fail,
            system::managed_files::ApplyMode::new(self.dry_run, &not_inspected),
            self.yes,
        )?;
        if let Some(services) = &mut services {
            system::services::inspect_requests(services);
            system::services::apply_with_notifications(
                services,
                &report.notified_services,
                self.dry_run,
                self.yes,
            )?
            .wait()?;
        }
        Ok(())
    }
}

impl BootstrapFilesStatus {
    async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let secrets = system::secrets::resolve(&config, self.prompt_secrets)?;
        let (files, directories, mut unavailable) =
            system::managed_files::status_requests_from_config(&config, &secrets)?;
        let accounts = system::accounts::prepare_requests_from_config(&config)?;
        system::managed_files::validate_principals(
            &files,
            &directories,
            system::accounts::SUPPORTED.then_some(&accounts),
            // Report a file owned by an account bootstrap declares but has
            // not created yet as pending, as a dry run does.
            true,
        )?;
        let mut resources = directories
            .into_iter()
            .map(|request| request.plan())
            .collect::<Result<Vec<_>>>()?;
        resources.extend(
            files
                .into_iter()
                .map(|request| request.plan())
                .collect::<Result<Vec<_>>>()?,
        );
        resources.append(&mut unavailable);
        let missing = resources
            .iter()
            .any(|resource| resource.action != system::resources::ResourceAction::Noop);
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&resources)?);
        } else if resources.is_empty() {
            info!("no system files or directories configured");
        } else {
            let mut table = MiseTable::new(
                false,
                &["Action", "Resource", "Current", "Desired", "Config"],
            );
            for resource in resources {
                table.add_row(vec![
                    resource.action.to_string(),
                    resource.id.to_string(),
                    resource.current,
                    resource.desired,
                    resource
                        .origin
                        .map(|origin| origin.config.display_user())
                        .unwrap_or_default(),
                ]);
            }
            table.print()?;
        }
        if self.missing && missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

impl BootstrapServiceExec {
    async fn run(self) -> Result<()> {
        // The service outlives every other thing this process has to do, so
        // it is waited for off the runtime's workers rather than on one.
        let code = tokio::task::spawn_blocking(move || {
            system::service_exec::run(&self.name, std::path::Path::new(&self.launch), &self.digest)
        })
        .await??;
        match code {
            0 => Ok(()),
            code => Err(crate::exit::request(code)),
        }
    }
}

impl BootstrapServices {
    async fn run(self) -> Result<()> {
        match self.command {
            BootstrapServicesCommands::Apply(command) => command.run().await,
            BootstrapServicesCommands::Remove(command) => command.run().await,
            BootstrapServicesCommands::Status(command) => command.run().await,
        }
    }
}

impl BootstrapServicesRemove {
    async fn run(self) -> Result<()> {
        OperationScope::wrap("bootstrap services remove", self.dry_run, self.run_inner()).await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        // best effort: a broken declaration must not block removal, which is
        // the recovery path for exactly that state
        let declared = system::user_services::requests_from_config(&config)
            .map(|requests| requests.iter().any(|request| request.name == self.name))
            .unwrap_or(false);
        let removed = system::user_services::remove_named(&self.name, self.dry_run).await?;
        let manager = system::user_services::manager_name();
        if !removed {
            info!("user service {}: no {manager} installed", self.name);
        } else if self.dry_run {
            info!("user service {}: would remove its {manager}", self.name);
        } else {
            info!("user service {}: removed its {manager}", self.name);
        }
        if declared {
            info!(
                "user service {} is still declared in [bootstrap.services]; the next `mise bootstrap` recreates it",
                self.name
            );
        }
        Ok(())
    }
}

impl BootstrapServicesApply {
    async fn run(self) -> Result<()> {
        system::restart_gate::set_force(self.force_restart);
        OperationScope::wrap("bootstrap services apply", self.dry_run, self.run_inner()).await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        let (requests, user_requests) = if self.names.is_empty() {
            (
                system::services::requests_from_config(&config)?,
                system::user_services::requests_from_config(&config)?,
            )
        } else {
            self.named_requests(&config)?
        };
        let gated = if requests.is_empty() && !self.names.is_empty() {
            // nothing named is a system service: "already converged" would
            // speak for the ones left out
            system::services::GatedServices::default()
        } else {
            system::services::apply(&requests, self.dry_run, self.yes)?
        };
        // System services that wait for `restart_when` are applied after the
        // user services, so that a busy one holds none of them up.
        let user = apply_user_services(&user_requests, self.dry_run, self.yes, None).await;
        gated.wait_after(user)
    }

    /// The declared services `self.names` selects. Only those are inspected,
    /// and where systemd units are unsupported only a named one is rejected:
    /// the ones left out are not applied.
    fn named_requests(
        &self,
        config: &Config,
    ) -> Result<(
        Vec<system::services::ServiceRequest>,
        Vec<system::user_services::UserServiceRequest>,
    )> {
        let requests = system::services::declared_requests_from_config(config)?;
        let mut user_requests = system::user_services::requests_from_config(config)?;
        let declared = requests
            .iter()
            .map(|request| request.name.as_str())
            .chain(user_requests.iter().map(|request| request.name.as_str()));
        check_declared_services(&self.names, declared)?;
        let requests = system::services::select_requests(requests, &self.names, &user_requests)?;
        user_requests.retain(|request| self.names.contains(&request.name));
        Ok((requests, user_requests))
    }
}

/// Fails when `names` holds one that `[bootstrap.services]` does not declare:
/// a typo must not read as "nothing to apply".
fn check_declared_services<'a>(
    names: &[String],
    declared: impl Iterator<Item = &'a str>,
) -> Result<()> {
    let declared = declared.collect::<BTreeSet<_>>();
    let unknown = names
        .iter()
        .filter(|name| !declared.contains(name.as_str()))
        .map(|name| format!("'{name}'"))
        .collect::<Vec<_>>();
    if unknown.is_empty() {
        return Ok(());
    }
    let available = if declared.is_empty() {
        "no service is declared".to_string()
    } else {
        format!(
            "declared: {}",
            declared.into_iter().collect::<Vec<_>>().join(", ")
        )
    };
    bail!(
        "{} {} not declared in [bootstrap.services]; {available}",
        unknown.join(", "),
        if unknown.len() == 1 { "is" } else { "are" },
    )
}

/// Converge user-scope services, reporting an unavailable service manager as
/// a skipped follow-up instead of a failure.
async fn apply_user_services(
    requests: &[system::user_services::UserServiceRequest],
    dry_run: bool,
    yes: bool,
    follow_up: Option<&mut BootstrapFollowUp>,
) -> Result<()> {
    if requests.is_empty() {
        return Ok(());
    }
    info!("bootstrap: user services");
    if let Some(reason) = system::user_services::apply(requests, dry_run, yes).await? {
        let message = format!(
            "user services: {} service(s) skipped ({reason})",
            requests.len()
        );
        match follow_up {
            Some(follow_up) => follow_up.add_skipped(message),
            None => warn!("{message}"),
        }
    }
    Ok(())
}

impl BootstrapServicesStatus {
    async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let requests = system::services::requests_from_config(&config)?;
        let mut resources = system::services::plans_with_notifications(
            &requests,
            &system::services::ServiceNotifications::default(),
        );
        let user_requests = system::user_services::requests_from_config(&config)?;
        resources.extend(
            system::user_services::status(&user_requests)
                .await?
                .iter()
                .map(|status| status.plan()),
        );
        let missing = resources
            .iter()
            .any(|resource| resource.action != system::resources::ResourceAction::Noop);
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&resources)?);
        } else if resources.is_empty() {
            info!("no bootstrap services configured");
        } else {
            let mut table = MiseTable::new(false, &["Action", "Resource", "Current", "Desired"]);
            for resource in resources {
                table.add_row(vec![
                    resource.action.to_string(),
                    resource.id.to_string(),
                    resource.current,
                    resource.desired,
                ]);
            }
            table.print()?;
        }
        if self.missing && missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

impl BootstrapFirewall {
    async fn run(self) -> Result<()> {
        match self.command {
            BootstrapFirewallCommands::Apply(command) => command.run().await,
            BootstrapFirewallCommands::Status(command) => command.run().await,
        }
    }
}

impl BootstrapFirewallApply {
    async fn run(self) -> Result<()> {
        OperationScope::wrap("bootstrap firewall apply", self.dry_run, self.run_inner()).await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        let Some(request) = system::firewall::request_from_config(&config)? else {
            info!("no bootstrap firewall configured");
            return Ok(());
        };
        system::firewall::apply(&request, self.dry_run, self.yes)
    }
}

impl BootstrapFirewallStatus {
    async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let Some(request) = system::firewall::status_request_from_config(&config)? else {
            info!("no bootstrap firewall configured");
            return Ok(());
        };
        let resources = request.plans();
        let missing = resources
            .iter()
            .any(|resource| resource.action != system::resources::ResourceAction::Noop);
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&resources)?);
        } else {
            let mut table = MiseTable::new(false, &["Action", "Resource", "Current", "Desired"]);
            for resource in resources {
                table.add_row(vec![
                    resource.action.to_string(),
                    resource.id.to_string(),
                    resource.current,
                    resource.desired,
                ]);
            }
            table.print()?;
        }
        if self.missing && missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

impl BootstrapCompose {
    async fn run(self) -> Result<()> {
        match self.command {
            BootstrapComposeCommands::Apply(command) => command.run().await,
            BootstrapComposeCommands::Status(command) => command.run().await,
        }
    }
}

impl BootstrapComposeApply {
    async fn run(self) -> Result<()> {
        OperationScope::wrap("bootstrap compose apply", self.dry_run, self.run_inner()).await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        let requests = system::compose::requests_from_config(&config)?;
        system::compose::apply(&requests, self.dry_run, self.yes)
    }
}

impl BootstrapComposeStatus {
    async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let requests = system::compose::requests_from_config(&config)?;
        let resources = system::compose::plans(&requests, false);
        let missing = resources
            .iter()
            .any(|resource| resource.action != system::resources::ResourceAction::Noop);
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&resources)?);
        } else if resources.is_empty() {
            info!("no bootstrap compose projects configured");
        } else {
            let mut table = MiseTable::new(false, &["Action", "Resource", "Current", "Desired"]);
            for resource in resources {
                table.add_row(vec![
                    resource.action.to_string(),
                    resource.id.to_string(),
                    resource.current,
                    resource.desired,
                ]);
            }
            table.print()?;
        }
        if self.missing && missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

impl BootstrapSecrets {
    async fn run(self) -> Result<()> {
        match self.command {
            BootstrapSecretsCommands::Status(command) => command.run().await,
        }
    }
}

impl BootstrapRemote {
    async fn run(self) -> Result<()> {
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
        for destination in &self.host {
            let host =
                system::remote::ad_hoc_host(destination, ad_hoc_source.clone(), &config_excludes)?;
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

        let overrides = system::remote::RemoteOverrides {
            from_git: self.adopt.is_some(),
            source: self.source,
            mise_env: self.remote_env,
            copy_links: self.copy_links,
            copy_link: self.copy_link,
            port: self.port,
            identity_file: self.identity_file,
            exclude: self.exclude,
            ssh_options: self.ssh_option,
            install_mise: self.install_mise,
            no_install_mise: self.no_install_mise,
            mise_bin: self.mise_bin,
            remote_mise: self.remote_mise,
            bootstrap_command: self.bootstrap_command,
        };
        let options = system::remote::RemoteRunOptions {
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
        };
        if !self.dry_run {
            // before the first connection, so a missing value cannot leave
            // other hosts half bootstrapped
            options.forwarded_secrets.check_available()?;
        }
        let mut configuration_errors = vec![];
        for host in selected.values_mut() {
            let checked = host.apply_overrides(&overrides).and_then(|()| {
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
        let repository = self.adopt.as_deref().map(parse_adopt_source).transpose()?;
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
                                system::remote_rollout::wait_healthy(
                                    host,
                                    check,
                                    connect_timeout,
                                    batch_mode,
                                )
                                .await?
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
                system::remote_fleet::run_hosts(&run_names, remaining, is_interrupt, apply).await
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
            for row in system::remote_fleet::summary_rows(&outcomes, |changes| {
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
        for destination in &self.host {
            let host = system::remote::ad_hoc_host(destination, cwd.clone(), &[])?;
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
fn is_interrupt(error: &eyre::Report) -> bool {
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

fn select_remote_inventory(
    inventory: &indexmap::IndexMap<String, system::remote::RemoteHost>,
    targets: &[String],
    all: bool,
    tags: &[String],
) -> Result<indexmap::IndexMap<String, system::remote::RemoteHost>> {
    let mut selected = indexmap::IndexMap::new();
    for target in targets {
        let host = inventory.get(target).ok_or_else(|| {
            eyre::eyre!(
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

fn bootstrap_part_name(part: &BootstrapPart) -> String {
    match part {
        BootstrapPart::Shell => "mise-shell-activate".to_string(),
        BootstrapPart::Defaults => "macos-defaults".to_string(),
        BootstrapPart::Launchd => "macos-launchd-agents".to_string(),
        BootstrapPart::LaunchdDaemons => "macos-launchd-daemons".to_string(),
        BootstrapPart::Systemd => "linux-systemd-units".to_string(),
        part => format!("{part:?}").to_kebab_case(),
    }
}

impl BootstrapSecretsStatus {
    async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let statuses = system::secrets::statuses(&config)?;
        let unavailable = statuses
            .iter()
            .any(|status| status.state != system::secrets::SecretState::Available);
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&statuses)?);
        } else if statuses.is_empty() {
            info!("no bootstrap secret inputs configured");
        } else {
            let mut table = MiseTable::new(false, &["Secret", "Environment", "State"]);
            for status in statuses {
                table.add_row(vec![status.name, status.env, status.state.to_string()]);
            }
            table.print()?;
        }
        if self.missing && unavailable {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

struct BootstrapStatusReport {
    rows: Vec<Vec<String>>,
    json: serde_json::Map<String, Value>,
    any_missing: bool,
}

impl BootstrapStatusReport {
    fn new() -> Self {
        Self {
            rows: vec![],
            json: serde_json::Map::new(),
            any_missing: false,
        }
    }

    fn row(
        &mut self,
        part: impl Into<String>,
        item: impl Into<String>,
        current: impl Into<String>,
        state: impl Into<String>,
        missing: bool,
    ) {
        self.any_missing |= missing;
        self.rows
            .push(vec![part.into(), item.into(), current.into(), state.into()]);
    }

    fn append(&mut self, mut other: Self) {
        self.any_missing |= other.any_missing;
        self.rows.append(&mut other.rows);
        self.json.append(&mut other.json);
    }
}

impl BootstrapStatus {
    async fn run(self) -> Result<()> {
        if self.last_applied {
            // an unreadable record is an error, so `null` always means none;
            // `bootstrap remote status` relies on that
            let last_applied = system::last_applied::try_read_latest()?;
            if self.json {
                miseprintln!("{}", serde_json::to_string_pretty(&last_applied)?);
            } else if let Some(record) = &last_applied {
                miseprintln!("{}", record.describe(jiff::Timestamp::now()));
            } else {
                info!("bootstrap has not been applied on this machine");
            }
            return Ok(());
        }
        let last_applied = system::last_applied::read_latest();
        let config = Config::get().await?;
        system::repeat::check(&*config)?;
        let secrets = system::secrets::resolve(&config, self.prompt_secrets)?;
        let mut report = self.collect(&config, &secrets).await?;
        if self.json {
            report
                .json
                .insert("last_applied".to_string(), json!(last_applied));
            miseprintln!("{}", serde_json::to_string_pretty(&report.json)?);
        } else {
            if report.rows.is_empty() {
                info!("nothing configured for bootstrap");
            } else {
                let mut table = MiseTable::new(false, &["Part", "Item", "Current", "State"]);
                for row in report.rows {
                    table.add_row(row);
                }
                table.print()?;
            }
            match &last_applied {
                Some(record) => {
                    miseprintln!("Last applied {}", record.describe(jiff::Timestamp::now()))
                }
                None => miseprintln!("Last applied: never"),
            }
        }
        if self.missing && report.any_missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }

    async fn collect(
        &self,
        config: &Arc<Config>,
        secrets: &system::secrets::SecretValues,
    ) -> Result<BootstrapStatusReport> {
        let mut report = BootstrapStatusReport::new();
        let (files, directories, unavailable_files) =
            system::managed_files::status_requests_from_config(config, secrets)?;
        let accounts = system::accounts::prepare_requests_from_config(config)?;
        system::managed_files::validate_principals(
            &files,
            &directories,
            system::accounts::SUPPORTED.then_some(&accounts),
            // Report a file owned by an account bootstrap declares but has
            // not created yet as pending, as a dry run does.
            true,
        )?;
        let service_requests = system::services::status_requests_from_config(config)?;
        let firewall_request = system::firewall::status_request_from_config(config)?;
        let user_services = system::services_common::user_service_names(config)?;
        system::services::validate_notifications(
            &files,
            &directories,
            &service_requests,
            &user_services,
        )?;
        let notified_services = system::managed_files::pending_notifications(&files, &directories)?;
        let compose_requests = system::compose::requests_from_config(config)?;
        // Dotfile templates may consume bootstrap secrets. Inspect them before
        // reporting used secrets, but append their rows in the usual order.
        let mut dotfiles_report = BootstrapStatusReport::new();
        self.collect_dotfiles(config, secrets, &mut dotfiles_report)?;
        self.collect_secrets(&secrets.used_statuses()?, &mut report);
        self.collect_command_line_tools(config, &mut report);
        self.collect_packages(config, &mut report).await?;
        self.collect_accounts(&accounts, &mut report);
        self.collect_files(files, directories, unavailable_files, &mut report)?;
        self.collect_ssh(config, &mut report)?;
        self.collect_services(&service_requests, &notified_services, &mut report);
        self.collect_user_services(config, &mut report).await?;
        self.collect_firewall(firewall_request.as_ref(), &mut report);
        self.collect_compose(&compose_requests, &mut report);
        self.collect_repos(config, &mut report).await?;
        report.append(dotfiles_report);
        self.collect_shell(config, &mut report)?;
        self.collect_defaults(config, &mut report).await?;
        self.collect_launchd(config, &mut report).await?;
        self.collect_launchd_daemons(config, &mut report).await?;
        self.collect_systemd(config, &mut report).await?;
        self.collect_user(config, &mut report)?;
        self.collect_tools(config, &mut report).await?;
        self.collect_account_tools(config, &mut report)?;
        self.collect_plugin_deps(config, &mut report).await?;
        Ok(report)
    }

    fn collect_secrets(
        &self,
        statuses: &[system::secrets::SecretStatus],
        report: &mut BootstrapStatusReport,
    ) {
        for status in statuses {
            report.row(
                "secret",
                &status.name,
                status.state.to_string(),
                &status.env,
                status.state != system::secrets::SecretState::Available,
            );
        }
        report.json.insert("secrets".to_string(), json!(statuses));
    }

    /// Report the Xcode Command Line Tools only on macOS and only when the
    /// config asks for them, so an unset or false key adds no row.
    fn collect_command_line_tools(&self, config: &Arc<Config>, report: &mut BootstrapStatusReport) {
        if !cfg!(target_os = "macos") || !system::command_line_tools_from_config(config) {
            return;
        }
        let installed = system::command_line_tools::is_installed();
        let state = if installed { "installed" } else { "missing" };
        report.row(
            "command-line-tools",
            "Xcode Command Line Tools",
            system::command_line_tools::INSTALL_DIR,
            state,
            !installed,
        );
        report.json.insert(
            "command_line_tools".to_string(),
            json!({
                "installed": installed,
                "path": system::command_line_tools::INSTALL_DIR,
                "state": state,
            }),
        );
    }

    fn collect_accounts(
        &self,
        requests: &system::accounts::AccountRequests,
        report: &mut BootstrapStatusReport,
    ) {
        let resources = system::accounts::plans(requests);
        for resource in &resources {
            report.row(
                resource.id.kind.clone(),
                resource.id.name.clone(),
                resource.current.clone(),
                resource.action.to_string(),
                resource.action != system::resources::ResourceAction::Noop,
            );
        }
        report.json.insert("accounts".to_string(), json!(resources));
    }

    fn collect_ssh(&self, config: &Arc<Config>, report: &mut BootstrapStatusReport) -> Result<()> {
        let requests = system::ssh::requests_from_config(config)?;
        if requests.is_empty() {
            return Ok(());
        }
        system::ssh::warn_about_current(&requests);
        let resources = system::ssh::plans(&requests)?;
        for resource in &resources {
            report.row(
                resource.id.kind.clone(),
                resource.id.name.clone(),
                resource.current.clone(),
                resource.action.to_string(),
                resource.action != ResourceAction::Noop,
            );
        }
        report.json.insert("ssh".to_string(), json!(resources));
        Ok(())
    }

    fn collect_files(
        &self,
        files: Vec<system::managed_files::ManagedFileRequest>,
        directories: Vec<system::managed_files::ManagedDirectoryRequest>,
        mut unavailable: Vec<system::resources::ResourcePlan>,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        let mut resources = directories
            .into_iter()
            .map(|request| request.plan())
            .collect::<Result<Vec<_>>>()?;
        resources.extend(
            files
                .into_iter()
                .map(|request| request.plan())
                .collect::<Result<Vec<_>>>()?,
        );
        resources.append(&mut unavailable);
        for resource in &resources {
            report.row(
                resource.id.kind.clone(),
                resource.id.name.clone(),
                resource.current.clone(),
                resource.action.to_string(),
                resource.action != system::resources::ResourceAction::Noop,
            );
        }
        report.json.insert("files".to_string(), json!(resources));
        Ok(())
    }

    fn collect_services(
        &self,
        requests: &[system::services::ServiceRequest],
        notified_services: &system::services::ServiceNotifications,
        report: &mut BootstrapStatusReport,
    ) {
        let resources = system::services::plans_with_notifications(requests, notified_services);
        for resource in &resources {
            report.row(
                resource.id.kind.clone(),
                resource.id.name.clone(),
                resource.current.clone(),
                resource.action.to_string(),
                resource.action != system::resources::ResourceAction::Noop,
            );
        }
        report.json.insert("services".to_string(), json!(resources));
    }

    async fn collect_user_services(
        &self,
        config: &Arc<Config>,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        let requests = system::user_services::requests_from_config(config)?;
        let statuses = system::user_services::status(&requests).await?;
        for status in &statuses {
            let missing = status.action != system::resources::ResourceAction::Noop;
            report.row(
                "user-service",
                status.name.clone(),
                status.current.clone(),
                status.action.to_string(),
                missing,
            );
        }
        report
            .json
            .insert("user_services".to_string(), json!(statuses));
        Ok(())
    }

    fn collect_firewall(
        &self,
        request: Option<&system::firewall::FirewallRequest>,
        report: &mut BootstrapStatusReport,
    ) {
        let resources = request.map(|request| request.plans()).unwrap_or_default();
        for resource in &resources {
            report.row(
                resource.id.kind.clone(),
                resource.id.name.clone(),
                resource.current.clone(),
                resource.action.to_string(),
                resource.action != system::resources::ResourceAction::Noop,
            );
        }
        report.json.insert("firewall".to_string(), json!(resources));
    }

    fn collect_compose(
        &self,
        requests: &[system::compose::ComposeRequest],
        report: &mut BootstrapStatusReport,
    ) {
        let resources = system::compose::plans(requests, false);
        for resource in &resources {
            report.row(
                resource.id.kind.clone(),
                resource.id.name.clone(),
                resource.current.clone(),
                resource.action.to_string(),
                resource.action != system::resources::ResourceAction::Noop,
            );
        }
        report.json.insert("compose".to_string(), json!(resources));
    }

    async fn collect_plugin_deps(
        &self,
        config: &Arc<Config>,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        let trs = config.get_tool_request_set().await?;
        let mut seen = HashSet::new();
        let mut json_entries = vec![];
        for tr in trs.tools.values().flatten() {
            if !tr.is_os_supported() {
                continue;
            }
            let ba = tr.ba();
            if !seen.insert(ba.short.clone()) {
                continue;
            }
            let Some(backend) = crate::backend::get(ba) else {
                continue;
            };
            let deps = backend.system_dependencies();
            if deps.is_empty() {
                continue;
            }
            for status in crate::system::deps::detect(&deps).await {
                let optional = status.dep.optional.is_some();
                let (state, missing) = if status.satisfied {
                    ("satisfied".to_string(), false)
                } else if optional {
                    ("optional missing".to_string(), false)
                } else {
                    ("missing".to_string(), true)
                };
                report.row(
                    "plugin-deps",
                    format!("{}: {}", ba.tool_name, status.dep.label()),
                    status.found.clone().unwrap_or_default(),
                    state.clone(),
                    missing,
                );
                json_entries.push(json!({
                    "tool": ba.tool_name,
                    "dependency": status.dep.label(),
                    "found": status.found,
                    "optional": optional,
                    "state": state.replace(' ', "_"),
                }));
            }
        }
        report
            .json
            .insert("plugin_deps".to_string(), json!(json_entries));
        Ok(())
    }

    async fn collect_packages(
        &self,
        config: &Arc<Config>,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        let mut json_out = serde_json::Map::new();
        for mp in system::packages_from_config(config)? {
            let name = mp.manager.name();
            let reason = if mp.disabled {
                Some("excluded by the system_packages.managers setting".to_string())
            } else {
                mp.manager.unavailable_reason_async().await
            };
            if let Some(reason) = reason {
                for req in &mp.requests {
                    report.row(
                        "packages",
                        format!("{name}:{req}"),
                        "",
                        format!("skipped ({reason})"),
                        false,
                    );
                }
                json_out.insert(
                    name.to_string(),
                    json!({
                        "available": false,
                        "reason": reason,
                        "packages": mp.requests.iter().map(|req| {
                            json!({
                                "package": req.name,
                                "requested_version": req.version.clone().unwrap_or_else(|| "latest".to_string()),
                                "desired_state": match req.desired {
                                    PackageDesiredState::Present => "present",
                                    PackageDesiredState::Absent => "absent",
                                },
                                "state": "skipped",
                            })
                        }).collect::<Vec<_>>(),
                    }),
                );
                continue;
            }
            let statuses = mp
                .manager
                .installed_with_options(&mp.requests, &mp.options)
                .await?;
            let mut json_pkgs = vec![];
            for s in statuses {
                let auto_updates = s.state.auto_updates();
                let desired_absent = s.request.desired == PackageDesiredState::Absent;
                let (installed_version, state, reason, missing) = match (&s.state, desired_absent) {
                    (PackageState::Missing, true) => {
                        ("".to_string(), "absent", None::<&str>, false)
                    }
                    (PackageState::Installed { version }, true)
                    | (PackageState::NeedsRepair { installed: version }, true)
                    | (PackageState::VersionMismatch { installed: version }, true) => {
                        (version.clone(), "unexpectedly installed", None, true)
                    }
                    #[cfg(unix)]
                    (PackageState::InstalledAutoUpdates { version }, true)
                    | (PackageState::OptionsMismatch { installed: version }, true) => {
                        (version.clone(), "unexpectedly installed", None, true)
                    }
                    (PackageState::Installed { version }, false) => {
                        (version.clone(), "installed", None::<&str>, false)
                    }
                    #[cfg(unix)]
                    (PackageState::InstalledAutoUpdates { version }, false) => {
                        (version.clone(), "installed", None::<&str>, false)
                    }
                    (PackageState::Missing, false) => ("".to_string(), "missing", None, true),
                    #[cfg(unix)]
                    (PackageState::OptionsMismatch { installed }, false) => {
                        (installed.clone(), "options mismatch", None, true)
                    }
                    (PackageState::NeedsRepair { installed }, false) => {
                        (installed.clone(), "needs repair", None, true)
                    }
                    (PackageState::VersionMismatch { installed }, false) => {
                        (installed.clone(), "version mismatch", None, true)
                    }
                    #[cfg(unix)]
                    (PackageState::Unavailable { reason }, _) => {
                        ("".to_string(), "skipped", Some(reason.as_str()), false)
                    }
                    (PackageState::Unresolved { reason }, _) => {
                        ("".to_string(), "error", Some(reason.as_str()), true)
                    }
                };
                report.row(
                    "packages",
                    format!("{name}:{}", s.request),
                    installed_version.clone(),
                    if auto_updates {
                        format!("{state} (auto-updates)")
                    } else {
                        reason.map_or_else(
                            || state.to_string(),
                            |reason| format!("{state} ({reason})"),
                        )
                    },
                    missing,
                );
                let mut package = json!({
                    "package": s.request.name,
                    "requested_version": s.request.version.clone().unwrap_or_else(|| "latest".to_string()),
                    "desired_state": if desired_absent { "absent" } else { "present" },
                    "state": state.replace(' ', "_"),
                    "installed_version": installed_version,
                });
                if let Some(reason) = reason {
                    package["reason"] = json!(reason);
                }
                if auto_updates {
                    package["auto_updates"] = json!(true);
                }
                if self.json
                    && let Some(management) = mp.manager.management(&s, &mp.options).await
                {
                    package["managed_by"] = json!(management.as_str());
                }
                json_pkgs.push(package);
            }
            json_out.insert(
                name.to_string(),
                json!({ "available": true, "packages": json_pkgs }),
            );
        }
        report.json.insert("packages".to_string(), json!(json_out));
        Ok(())
    }

    async fn collect_repos(
        &self,
        config: &Arc<Config>,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        let repos = system::repos_from_config(config);
        let mut json_entries = vec![];
        for s in system::repos::status(&repos).await? {
            let state = s.state.as_str();
            let (row_state, reason, missing) = match &s.state {
                RepoState::Current => ("current".to_string(), "".to_string(), false),
                RepoState::Missing => ("missing".to_string(), "".to_string(), true),
                RepoState::Differs => ("differs".to_string(), "".to_string(), true),
                RepoState::Dirty => (
                    "dirty (local changes)".to_string(),
                    "local changes".to_string(),
                    true,
                ),
                RepoState::Conflict(reason) => {
                    (format!("conflict ({reason})"), reason.clone(), true)
                }
            };
            report.row(
                "repos",
                s.request.path_raw.clone(),
                s.current_ref.clone().unwrap_or_default(),
                row_state,
                missing,
            );
            json_entries.push(json!({
                "path": s.request.path,
                "path_raw": s.request.path_raw,
                "url": s.request.url,
                "ref": s.request.git_ref,
                "origin": s.origin,
                "current_ref": s.current_ref,
                "current_sha": s.current_sha,
                "state": state,
                "reason": reason,
            }));
        }
        report.json.insert("repos".to_string(), json!(json_entries));
        Ok(())
    }

    fn collect_dotfiles(
        &self,
        config: &Arc<Config>,
        secrets: &system::secrets::SecretValues,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        let mut json_files = vec![];
        let files = system::files::files_from_config(config)?;
        system::files::validate_composed_file_footprints(&files)?;
        for req in files {
            // an absent entry that cannot be checked (a directory at the
            // target, say) is an error, not a pending removal
            let (state, removable) = match system::files::check(config, &req, secrets) {
                Ok(state) => (state, true),
                Err(err) => (system::files::FileState::Differs(format!("{err}")), false),
            };
            let absent = req.mode == FileMode::Absent && removable;
            let (state_str, state_json, missing) = match &state {
                system::files::FileState::Applied if absent => {
                    ("absent".to_string(), "applied", false)
                }
                system::files::FileState::Applied => (
                    match system::files::permissions_target_absent(&req) {
                        Some(reason) => format!("applied ({reason})"),
                        None => "applied".to_string(),
                    },
                    "applied",
                    false,
                ),
                system::files::FileState::Missing => ("missing".to_string(), "missing", true),
                system::files::FileState::SourceMissing => {
                    ("source missing".to_string(), "source_missing", true)
                }
                system::files::FileState::Differs(reason) if absent => {
                    (format!("would remove ({reason})"), "differs", true)
                }
                system::files::FileState::Differs(reason) => {
                    (format!("differs ({reason})"), "differs", true)
                }
                system::files::FileState::Tracked => ("tracked".to_string(), "tracked", false),
            };
            report.row(
                "dotfiles",
                req.target_raw.clone(),
                match req.mode {
                    system::files::FileMode::Content => "content inline".to_string(),
                    system::files::FileMode::Permissions => {
                        format!("permissions {:04o}", req.permissions.unwrap_or_default())
                    }
                    system::files::FileMode::Absent => "absent".to_string(),
                    system::files::FileMode::Fnox => "fnox".to_string(),
                    _ => format!("{} {}", req.mode.name(), req.source.display_user()),
                },
                state_str,
                missing,
            );
            let mut entry = json!({
                "target": req.target_raw,
                "source": req.mode.has_source()
                    .then(|| req.source.display_user()),
                "mode": req.mode.name(),
                "state": state_json,
            });
            if let system::files::FileState::Differs(reason) = &state {
                entry["reason"] = json!(if absent {
                    format!("{reason}; will be removed")
                } else {
                    reason.clone()
                });
            }
            json_files.push(entry);
        }

        let mut json_edits = vec![];
        for req in system::edits::edits_from_config(config)? {
            let state = match system::edits::check(config, &req) {
                Ok(state) => state,
                Err(err) => system::files::FileState::Differs(format!("{err}")),
            };
            let (state_str, state_json, missing) = match &state {
                system::files::FileState::Applied => ("applied".to_string(), "applied", false),
                system::files::FileState::Missing => ("missing".to_string(), "missing", true),
                system::files::FileState::SourceMissing => {
                    ("source missing".to_string(), "source_missing", true)
                }
                system::files::FileState::Differs(reason) => {
                    (format!("differs ({reason})"), "differs", true)
                }
                system::files::FileState::Tracked => ("tracked".to_string(), "tracked", false),
            };
            report.row(
                "dotfiles",
                req.path_raw.clone(),
                req.describe_op(),
                state_str,
                missing,
            );
            json_edits.push(json!({
                "path": req.path_raw,
                "edit": req.describe_op(),
                "state": state_json,
            }));
        }
        report.json.insert(
            "dotfiles".to_string(),
            json!({ "files": json_files, "edits": json_edits }),
        );
        Ok(())
    }

    fn collect_shell(
        &self,
        config: &Arc<Config>,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        let activations = system::shell_activation_from_config(config);
        let mut json_entries = vec![];
        for request in &activations {
            let state = match system::edits::check(config, &request.edit) {
                Ok(state) => state,
                Err(err) => FileState::Differs(format!("{err}")),
            };
            let missing = !matches!(state, FileState::Applied | FileState::Tracked);
            report.row(
                "shell",
                request.target.name(),
                format!(
                    "{} {} {}",
                    request.shell.name(),
                    request.edit.path_raw,
                    request.mode.name()
                ),
                file_state_display(&state),
                missing,
            );
            let mut entry = json!({
                "target": request.target.name(),
                "shell": request.shell.name(),
                "path": request.edit.path_raw,
                "mode": request.mode.name(),
                "state": file_state_json(&state),
            });
            if let FileState::Differs(reason) = &state {
                entry["reason"] = json!(reason);
            }
            json_entries.push(entry);
        }
        report
            .json
            .insert("mise_shell_activate".to_string(), json!(json_entries));
        Ok(())
    }

    async fn collect_defaults(
        &self,
        config: &Arc<Config>,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        self.collect_login_items(config, report).await?;
        let (host_rows, power_json, expect_json) = macos_host_status(config)?;
        for row in host_rows {
            let part = match row.section {
                "power" => "power",
                _ => "host check",
            };
            let current = if row.current.is_empty() || row.state == "set" || row.state == "ok" {
                row.current
            } else {
                format!("{} (want {})", row.current, row.desired)
            };
            report.row(part, row.key, current, row.state, row.missing);
        }
        report.json.insert("macos_power".to_string(), power_json);
        report.json.insert("macos_expect".to_string(), expect_json);
        let (spotlight_row, spotlight_json) = spotlight_status(config)?;
        if let Some(row) = spotlight_row {
            let current = if row.missing {
                format!("{} (want {})", row.current, row.desired)
            } else {
                row.current
            };
            report.row("spotlight", "indexing", current, row.state, row.missing);
        }
        report
            .json
            .insert("macos_spotlight".to_string(), spotlight_json);
        let defaults = system::defaults_from_config(config);
        if defaults.is_empty() {
            report
                .json
                .insert("macos_defaults".to_string(), json!({ "entries": [] }));
            return Ok(());
        }
        if !system::defaults::is_available() {
            let reason = system::defaults::unavailable_reason();
            for req in &defaults {
                report.row(
                    "defaults",
                    format!("{} {}", req.display_domain(), req.display_key()),
                    "",
                    format!("skipped ({reason})"),
                    false,
                );
            }
            report.json.insert(
                "macos_defaults".to_string(),
                unavailable_defaults_json(&defaults, &reason),
            );
            return Ok(());
        }

        let mut json_entries = vec![];
        for s in system::defaults::status(&defaults).await? {
            let (current, state, missing) = match &s.state {
                DefaultsState::Set => (s.request.value.to_string(), "set", false),
                DefaultsState::Differs { current } => (current.clone(), "differs", true),
                DefaultsState::Unset => ("".to_string(), "unset", true),
            };
            report.row(
                "defaults",
                format!("{} {}", s.request.display_domain(), s.request.display_key()),
                current.clone(),
                state,
                missing,
            );
            json_entries.push(json!({
                "domain": s.request.domain,
                "host": s.request.host,
                "scope": s.request.scope,
                "path": s.request.path,
                "key": s.request.key,
                "value": s.request.value.to_json(),
                "current": current,
                "state": state,
            }));
        }
        report.json.insert(
            "macos_defaults".to_string(),
            json!({ "available": true, "entries": json_entries }),
        );
        Ok(())
    }

    async fn collect_login_items(
        &self,
        config: &Arc<Config>,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        use crate::system::login_items;
        let request = system::login_items_from_config(config);
        if request.is_empty() {
            report
                .json
                .insert("macos_login_items".to_string(), json!({ "entries": [] }));
            return Ok(());
        }
        if !login_items::is_available() {
            let reason = login_items::unavailable_reason();
            for app in &request.apps {
                report.row(
                    "login items",
                    app.display().to_string(),
                    "",
                    format!("skipped ({reason})"),
                    false,
                );
            }
            report.json.insert(
                "macos_login_items".to_string(),
                json!({ "available": false, "reason": reason }),
            );
            return Ok(());
        }
        let mut json_entries = vec![];
        for s in login_items::status(&request).await? {
            let path = s.path.display().to_string();
            report.row(
                "login items",
                path.clone(),
                "",
                s.state.as_str(),
                s.state.needs_apply(),
            );
            json_entries.push(json!({ "path": path, "state": s.state.as_str() }));
        }
        report.json.insert(
            "macos_login_items".to_string(),
            json!({ "available": true, "exclusive": request.exclusive, "entries": json_entries }),
        );
        Ok(())
    }

    async fn collect_launchd(
        &self,
        config: &Arc<Config>,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        let agents = system::launchd_from_config(config);
        if agents.is_empty() {
            report
                .json
                .insert("launchd".to_string(), json!({ "agents": [] }));
            return Ok(());
        }
        if !system::launchd::is_available() {
            let reason = system::launchd::unavailable_reason();
            for req in &agents {
                report.row(
                    "launchd",
                    req.name.clone(),
                    req.label.clone(),
                    format!("skipped ({reason})"),
                    false,
                );
            }
            report.json.insert(
                "launchd".to_string(),
                json!({
                    "available": false,
                    "reason": reason,
                    "agents": agents.iter().map(|req| {
                        json!({
                            "name": req.name,
                            "label": req.label,
                            "state": "skipped",
                        })
                    }).collect::<Vec<_>>(),
                }),
            );
            return Ok(());
        }

        let mut json_entries = vec![];
        for s in system::launchd::status(&agents).await? {
            let (state, missing) = match &s.state {
                LaunchdState::Loaded => ("loaded", false),
                LaunchdState::Unloaded => ("unloaded", true),
                LaunchdState::Differs => ("differs", true),
                LaunchdState::Missing => ("missing", true),
            };
            report.row(
                "launchd",
                s.request.name.clone(),
                s.path.display().to_string(),
                state,
                missing,
            );
            json_entries.push(json!({
                "name": s.request.name,
                "label": s.request.label,
                "path": s.path,
                "loaded": s.loaded,
                "state": state,
            }));
        }
        report.json.insert(
            "launchd".to_string(),
            json!({ "available": true, "agents": json_entries }),
        );
        Ok(())
    }

    async fn collect_launchd_daemons(
        &self,
        config: &Arc<Config>,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        let daemons = system::launchd_daemons_from_config(config);
        if daemons.is_empty() {
            report
                .json
                .insert("launchd_daemons".to_string(), json!({ "daemons": [] }));
            return Ok(());
        }
        if !system::launchd::is_available() {
            let reason = system::launchd::unavailable_reason();
            for req in &daemons {
                report.row(
                    "launchd-daemon",
                    req.name().to_string(),
                    req.label().to_string(),
                    format!("skipped ({reason})"),
                    false,
                );
            }
            report.json.insert(
                "launchd_daemons".to_string(),
                json!({
                    "available": false,
                    "reason": reason,
                    "daemons": daemons.iter().map(|req| {
                        json!({
                            "name": req.name(),
                            "label": req.label(),
                            "state": "skipped",
                        })
                    }).collect::<Vec<_>>(),
                }),
            );
            return Ok(());
        }
        let mut json_entries = vec![];
        for s in system::launchd_daemons::status(&daemons).await? {
            report.row(
                "launchd-daemon",
                s.request.name().to_string(),
                s.path.display().to_string(),
                s.state.to_string(),
                s.state.is_pending(),
            );
            json_entries.push(launchd_daemon_json(&s));
        }
        report.json.insert(
            "launchd_daemons".to_string(),
            json!({ "available": true, "daemons": json_entries }),
        );
        Ok(())
    }

    async fn collect_systemd(
        &self,
        config: &Arc<Config>,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        let units = system::systemd_from_config(config);
        if units.is_empty() {
            report
                .json
                .insert("systemd".to_string(), json!({ "units": [] }));
            return Ok(());
        }
        if !system::systemd::is_available() {
            let reason = system::systemd::unavailable_reason();
            let units = system::systemd::resolve_absent(&units);
            for req in &units {
                report.row(
                    "systemd",
                    req.name.clone(),
                    req.unit.clone(),
                    format!("skipped ({reason})"),
                    false,
                );
            }
            report.json.insert(
                "systemd".to_string(),
                json!({
                    "available": false,
                    "reason": reason,
                    "units": units.iter().map(|req| {
                        json!({
                            "name": req.name,
                            "unit": req.unit,
                            "state": "skipped",
                        })
                    }).collect::<Vec<_>>(),
                }),
            );
            return Ok(());
        }

        let mut json_entries = vec![];
        for s in system::systemd::status(&units).await? {
            let desired = s.is_desired();
            let state = s.label();
            let missing = !desired;
            report.row(
                "systemd",
                s.request.name.clone(),
                s.path.display().to_string(),
                state,
                missing,
            );
            json_entries.push(json!({
                "name": s.request.name,
                "unit": s.request.unit,
                "path": s.path,
                "active": s.active,
                "enabled": s.enabled,
                "desired": desired,
                "state": state,
            }));
        }
        report.json.insert(
            "systemd".to_string(),
            json!({ "available": true, "units": json_entries }),
        );
        Ok(())
    }

    fn collect_user(&self, config: &Arc<Config>, report: &mut BootstrapStatusReport) -> Result<()> {
        let Some(req) = system::login_shell_from_config(config) else {
            report.json.insert("login_shell".to_string(), json!(null));
            return Ok(());
        };
        if !system::login_shell::is_available() {
            let reason = system::login_shell::unavailable_reason();
            report.row(
                "user",
                "login_shell",
                "",
                format!("skipped ({reason})"),
                false,
            );
            report.json.insert(
                "login_shell".to_string(),
                json!({
                    "available": false,
                    "reason": reason,
                    "shell": req.shell,
                    "state": "skipped",
                }),
            );
            return Ok(());
        }

        let status = system::login_shell::status(&req)?;
        let (row_state, json_state, missing) = match &status.state {
            LoginShellState::Set => ("set", "set", false),
            LoginShellState::Unresolved => ("not installed", "unresolved", true),
            LoginShellState::Differs { .. } => ("differs", "differs", true),
            LoginShellState::MissingFromShells { .. } => {
                ("missing from /etc/shells", "missing_from_shells", true)
            }
        };
        report.row(
            "user",
            "login_shell",
            status.current.clone(),
            row_state,
            missing,
        );
        report.json.insert(
            "login_shell".to_string(),
            json!({
                "available": true,
                "shell": status.request.shell,
                "resolved": status.resolved,
                "user": status.user,
                "current": status.current,
                "shell_listed": status.shell_listed,
                "state": json_state,
            }),
        );
        Ok(())
    }

    fn collect_account_tools(
        &self,
        config: &Arc<Config>,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        let requests = system::account_tools::requests_from_config(config)?;
        if requests.is_empty() {
            return Ok(());
        }
        let statuses = system::account_tools::inspect(&requests);
        for status in &statuses {
            let state = match &status.reason {
                Some(reason) => format!("{} ({reason})", status.state),
                None => status.state.to_string(),
            };
            report.row(
                "account-tool",
                format!("{}: {}", status.account, status.tool),
                status.path.clone().unwrap_or_default(),
                state,
                status.state != system::account_tools::AccountToolState::Installed,
            );
        }
        report
            .json
            .insert("account_tools".to_string(), json!(statuses));
        Ok(())
    }

    async fn collect_tools(
        &self,
        config: &Arc<Config>,
        report: &mut BootstrapStatusReport,
    ) -> Result<()> {
        let trs = config.get_tool_request_set().await?;
        let mut json_tools = vec![];
        for ba in &trs.unknown_tools {
            report.row("tools", ba.to_string(), "", "unknown", true);
            json_tools.push(json!({
                "tool": ba.to_string(),
                "requested_version": null,
                "resolved_version": null,
                "state": "unknown",
                "installed": false,
            }));
        }
        for tr in trs.tools.values().flatten() {
            if !tr.is_os_supported() {
                continue;
            }
            let item = tr.to_string();
            let resolved = match tr.resolve(config, &ResolveOptions::default()).await {
                Ok(tv) => tv,
                Err(err) => {
                    let err = format!("{err:#}");
                    report.row(
                        "tools",
                        item.clone(),
                        "",
                        format!("resolve error ({err})"),
                        true,
                    );
                    json_tools.push(json!({
                        "tool": tr.ba().to_string(),
                        "requested_version": tr.version(),
                        "resolved_version": null,
                        "state": "resolve_error",
                        "installed": false,
                        "error": err,
                    }));
                    continue;
                }
            };
            let installed = {
                crate::backend::get(tr.ba())
                    .is_some_and(|backend| backend.is_version_installed(config, &resolved, true))
            };
            let resolved_version = resolved.version;
            let state = if installed { "installed" } else { "missing" };
            report.row(
                "tools",
                item.clone(),
                resolved_version.clone(),
                state,
                !installed,
            );
            json_tools.push(json!({
                "tool": tr.ba().to_string(),
                "requested_version": tr.version(),
                "resolved_version": resolved_version,
                "state": state,
                "installed": installed,
            }));
        }
        report.json.insert("tools".to_string(), json!(json_tools));
        Ok(())
    }
}

pub(crate) async fn run_dotfiles_apply(cmd: DotfilesApply) -> Result<()> {
    // one operation around both hook phases and the apply itself, so a
    // hook that edits a tracked file is inside the checkpoint pair
    let dry_run = cmd.dry_run();
    OperationScope::wrap("dotfiles apply", dry_run, async move {
        let mut config = Config::get().await?;
        let hooks = system::hooks_from_config(&config);
        run_bootstrap_hooks(&config, &hooks, BootstrapHookPhase::PreDotfiles, dry_run).await?;
        // mise's own configuration is written first and read again, so a
        // rule it adds applies in this run instead of the next one. A dry
        // run previews that write, then plans the rest against the sources
        // it would write.
        // resolved once, before either pass writes, so the first pass cannot
        // change which commands run
        let reload = system::history::config::reload_commands()?;
        let Some(done) =
            cmd.run_config_entries(&config, &reload, |path| is_config_target(&config, path))?
        else {
            return Ok(());
        };
        let mut first_pass_files = vec![];
        let apply_config = if dry_run {
            let (files, edits) = cmd.requests(&config)?;
            first_pass_files = files.clone();
            let config_files = config_files_after_dotfiles_dry_run(&config, &files, &edits)?;
            config.with_bootstrap_dry_run_config_files(config_files)?
        } else {
            Config::reset().await?
        };
        let (files, edits) = cmd.requests_after_config(&apply_config)?;
        if !cmd.run_inner(apply_config, &reload, Some(&done)).await? {
            return Ok(());
        }
        let hooks = if dry_run {
            // the files the first pass would write count too, even when the
            // new config no longer lists them
            first_pass_files.extend(files);
            let config_files =
                config_files_after_dotfiles_dry_run(&config, &first_pass_files, &edits)?;
            config = config.with_bootstrap_dry_run_config_files(config_files)?;
            system::hooks_from_config(&config)
        } else {
            config = Config::reset().await?;
            system::hooks_from_config(&config)
        };
        run_bootstrap_hooks(&config, &hooks, BootstrapHookPhase::PostDotfiles, dry_run).await
    })
    .await
}

/// Updates or clones the bootstrap repository. `Ok(false)` is a dry run
/// that stops here because there is no checkout to continue from.
fn bootstrap_git_succeeds<const N: usize>(checkout: &Path, args: [&str; N]) -> Result<bool> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(checkout)
        .args(args)
        .stdout(std::process::Stdio::null());
    crate::git::sanitize_git_command(&mut command);
    Ok(command.status()?.success())
}

/// Switches to the local branch `git_ref`, creating it from `origin/<ref>` when
/// it does not exist, even next to a same-named tag.
fn switch_to_bootstrap_branch(checkout: &Path, git_ref: &str) -> Result<()> {
    let branch = format!("refs/heads/{git_ref}");
    if bootstrap_git_succeeds(checkout, ["show-ref", "--verify", "--quiet", &branch])? {
        run_bootstrap_git(checkout, ["switch", git_ref])
    } else {
        // fully qualified so a local ref named `origin/<ref>` cannot shadow it
        let remote_branch = format!("refs/remotes/origin/{git_ref}");
        run_bootstrap_git(
            checkout,
            ["switch", "--create", git_ref, "--track", &remote_branch],
        )
    }
}

/// Checks out `git_ref` in a fresh clone, using the refs the clone fetched. A
/// branch wins over a tag of the same name.
fn checkout_bootstrap_ref(checkout: &Path, git_ref: &str) -> Result<()> {
    let remote_branch = format!("refs/remotes/origin/{git_ref}");
    if bootstrap_git_succeeds(
        checkout,
        ["show-ref", "--verify", "--quiet", &remote_branch],
    )? {
        switch_to_bootstrap_branch(checkout, git_ref)
    } else {
        run_bootstrap_git(checkout, ["checkout", git_ref, "--"])
    }
}

/// Moves an existing checkout to `git_ref` as origin now has it.
///
/// The ref is looked up on origin so that a name is never resolved from a
/// stale local copy: a branch on origin, which wins over a tag of the same
/// name, is switched to and fast-forwarded from `origin/<ref>`, and a tag on
/// origin is checked out as that tag. A branch or tag that only survives
/// locally, since fetching does not prune tags, is rejected. Anything else,
/// such as a commit, is checked out as given. Other local tags are left
/// alone, and a failing `ls-remote` is an error, not a deletion.
fn update_bootstrap_ref(checkout: &Path, git_ref: &str) -> Result<()> {
    // force tags so a moved one is not resolved from the stale local copy;
    // pruning removes only the remote-tracking branches deleted on origin
    run_bootstrap_git(
        checkout,
        ["fetch", "--force", "--tags", "--prune", "origin"],
    )?;
    let tag = format!("refs/tags/{git_ref}");
    let branch = format!("refs/heads/{git_ref}");
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(checkout)
        .args(["ls-remote", "origin", &tag, &branch]);
    crate::git::sanitize_git_command(&mut command);
    let output = command.output()?;
    if !output.status.success() {
        bail!(
            "could not look up {git_ref:?} on origin: git ls-remote failed with {}",
            output.status
        );
    }
    let listed = String::from_utf8_lossy(&output.stdout);
    let on_origin = |name: &str| listed.lines().any(|l| l.split('\t').nth(1) == Some(name));
    if on_origin(&branch) {
        switch_to_bootstrap_branch(checkout, git_ref)?;
        // from origin itself, whatever upstream the local branch tracks
        // fully qualified so a local ref named `origin/<ref>` cannot shadow it
        let remote_branch = format!("refs/remotes/origin/{git_ref}");
        run_bootstrap_git(checkout, ["merge", "--ff-only", &remote_branch])
    } else if on_origin(&tag) {
        run_bootstrap_git(checkout, ["checkout", &tag, "--"])
    } else if bootstrap_git_succeeds(checkout, ["show-ref", "--verify", "--quiet", &branch])?
        || bootstrap_git_succeeds(checkout, ["show-ref", "--verify", "--quiet", &tag])?
    {
        // a branch or tag that only survives locally would run stale
        // configuration, so it must not be picked up as a commit
        bail!("{git_ref:?} no longer exists on origin")
    } else {
        run_bootstrap_git(checkout, ["checkout", git_ref, "--"])
    }
}

fn checkout_bootstrap_repository(
    url: &str,
    git_ref: Option<&str>,
    checkout: &Path,
    reuse: bool,
    update: bool,
    dry_run: bool,
) -> Result<bool> {
    if reuse {
        if update {
            if dry_run {
                if let Some(git_ref) = git_ref {
                    miseprintln!(
                        "Would run: git -C {} fetch --force --tags --prune origin",
                        checkout.display_user()
                    );
                    miseprintln!(
                        "Would run: git -C {} checkout {git_ref} -- (or switch {git_ref} if it is a branch on origin)",
                        checkout.display_user()
                    );
                    miseprintln!(
                        "Would run: git -C {} merge --ff-only origin/{git_ref} (if it is a branch)",
                        checkout.display_user()
                    );
                } else {
                    miseprintln!(
                        "Would run: git -C {} pull --ff-only",
                        checkout.display_user()
                    );
                }
            } else {
                if let Some(git_ref) = git_ref {
                    update_bootstrap_ref(checkout, git_ref)?;
                } else {
                    run_bootstrap_git(checkout, ["pull", "--ff-only"])?;
                }
                journal::note(format!(
                    "updated the checkout of {url} in {}",
                    checkout.display_user()
                ));
            }
        }
        return Ok(true);
    }
    if dry_run {
        miseprintln!("Would run: git clone {} {}", url, checkout.display_user());
        if let Some(git_ref) = git_ref {
            miseprintln!(
                "Would run: git -C {} checkout {git_ref} --",
                checkout.display_user()
            );
        }
        return Ok(false);
    }
    if let Some(parent) = checkout
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut command = Command::new("git");
    command.arg("clone").arg(url).arg(checkout);
    crate::git::sanitize_git_command(&mut command);
    let status = command.status()?;
    if !status.success() {
        bail!("git clone failed with {status}");
    }
    if let Some(git_ref) = git_ref
        && let Err(err) = checkout_bootstrap_ref(checkout, git_ref)
    {
        // a clone left on the default branch would be reused as if it were
        // the requested ref by the next run
        let _ = std::fs::remove_dir_all(checkout);
        return Err(err.wrap_err(format!("could not check out {git_ref:?} from {url}")));
    }
    journal::note(match git_ref {
        Some(git_ref) => format!("cloned {url} at {git_ref} into {}", checkout.display_user()),
        None => format!("cloned {url} into {}", checkout.display_user()),
    });
    Ok(true)
}

fn bootstrap_hooks_enabled() -> bool {
    // a part run as the bootstrap user: the root bootstrap runs the hooks
    !(system::bootstrap_user::running_as_user()
        || config::Settings::no_hooks()
        || config::Settings::get().no_hooks.unwrap_or(false)
        || config::Settings::get().safe)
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
    hooks::run_phase(config, hooks, phase, dry_run).await
}

impl BootstrapPackages {
    async fn run(self) -> Result<()> {
        match self.command {
            BootstrapPackagesCommands::Apply(cmd) => cmd.run().await,
            #[cfg(unix)]
            BootstrapPackagesCommands::Brew(cmd) => cmd.run().await,
            BootstrapPackagesCommands::Export(cmd) => cmd.run().await,
            BootstrapPackagesCommands::Import(cmd) => cmd.run().await,
            BootstrapPackagesCommands::Prune(cmd) => cmd.run().await,
            BootstrapPackagesCommands::Status(cmd) => cmd.run().await,
            BootstrapPackagesCommands::Upgrade(cmd) => cmd.run().await,
            BootstrapPackagesCommands::Use(cmd) => cmd.run().await,
            BootstrapPackagesCommands::Where(cmd) => cmd.run().await,
        }
    }
}

/// The `[bootstrap.settings]` sections of `plugins`, or of every plugin when it is empty.
fn selected_settings_sections(
    config: &Config,
    plugins: &[String],
) -> Result<Vec<system::bootstrap_settings::SettingsSection>> {
    let sections = system::bootstrap_settings::sections_from_config(config)?;
    // sections are keyed by the plugin's kebab-case name, so any spelling selects one
    let ids: Vec<String> = plugins
        .iter()
        .map(|name| mise_system::plugin_identity(name))
        .collect();
    for (name, id) in plugins.iter().zip(&ids) {
        if !sections.iter().any(|section| &section.plugin == id) {
            bail!("no [bootstrap.settings.{name}] section is configured");
        }
    }
    Ok(sections
        .into_iter()
        .filter(|section| ids.is_empty() || ids.contains(&section.plugin))
        .collect())
}

/// Settings plugins are experimental; the built-in `[bootstrap.settings.git]` is not.
fn ensure_settings_experimental(
    sections: &[system::bootstrap_settings::SettingsSection],
) -> Result<()> {
    if sections.iter().any(|section| section.is_experimental()) {
        Settings::get().ensure_experimental(mise_config::experimental::BOOTSTRAP_SETTINGS.what)?;
    }
    Ok(())
}

/// Applies `[bootstrap.settings]`, limited to `plugins` unless it is empty. Returns the
/// follow-up items: steps a plugin asks the user to take, and each section that could not run.
async fn apply_bootstrap_settings(
    config: &Config,
    plugins: &[String],
    dry_run: bool,
) -> Result<Vec<String>> {
    let sections = selected_settings_sections(config, plugins)?;
    if sections.is_empty() {
        debug!("bootstrap: no [bootstrap.settings] configured, skipping");
        return Ok(vec![]);
    }
    ensure_settings_experimental(&sections)?;
    info!("bootstrap: settings");
    let mut follow_up = vec![];
    for section in sections {
        match system::bootstrap_settings::BootstrapSettingsPlugin::load(&section.plugin).await {
            Ok(plugin) => {
                let report = match plugin.apply(&section, dry_run).await {
                    Ok(report) => report,
                    // Earlier plugins already wrote their changes, which will match next time,
                    // so this is the only chance to report the steps they asked for.
                    Err(err) if !follow_up.is_empty() => {
                        return Err(err.wrap_err(format!(
                            "bootstrap settings failed; follow-up from the plugins before it:\n  {}",
                            follow_up.join("\n  ")
                        )));
                    }
                    Err(err) => return Err(err),
                };
                follow_up.extend(
                    report
                        .follow_up
                        .into_iter()
                        .map(|item| format!("{}: {item}", section.plugin)),
                );
            }
            Err(reason) => follow_up.push(format!(
                "[bootstrap.settings.{}]: skipped ({reason})",
                section.plugin
            )),
        }
    }
    Ok(follow_up)
}

impl BootstrapSettings {
    async fn run(self) -> Result<()> {
        match self.command {
            BootstrapSettingsCommands::Apply(cmd) => cmd.run().await,
            BootstrapSettingsCommands::Status(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapSettingsApply {
    async fn run(self) -> Result<()> {
        OperationScope::wrap("bootstrap settings apply", self.dry_run, self.run_inner()).await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        for item in apply_bootstrap_settings(&config, &self.plugins, self.dry_run).await? {
            info!("follow-up: {item}");
        }
        Ok(())
    }
}

impl BootstrapSettingsStatus {
    async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let sections = selected_settings_sections(&config, &self.plugins)?;
        ensure_settings_experimental(&sections)?;
        let mut any_missing = false;
        let mut rows = vec![];
        let mut entries = vec![];
        for section in &sections {
            match system::bootstrap_settings::BootstrapSettingsPlugin::load(&section.plugin).await {
                Ok(plugin) => {
                    for status in plugin.status(section).await? {
                        let differs = status.differs();
                        any_missing |= differs;
                        let state = if differs { "differs" } else { "set" };
                        rows.push(vec![
                            section.plugin.clone(),
                            status.key.clone(),
                            status.declared_display(),
                            status.current_display(),
                            state.to_string(),
                        ]);
                        entries.push(json!({
                            "plugin": section.plugin,
                            "key": status.key,
                            "value": status.declared,
                            "current": status.current,
                            "state": state,
                        }));
                    }
                }
                Err(reason) => {
                    // A section for another OS is not drift here, so a config can hold every
                    // platform's sections and still pass `--missing`.
                    any_missing |= !reason.other_platform;
                    for (key, value) in &section.values {
                        let state = format!("skipped ({reason})");
                        rows.push(vec![
                            section.plugin.clone(),
                            key.clone(),
                            value.to_string(),
                            String::new(),
                            state.clone(),
                        ]);
                        entries.push(json!({
                            "plugin": section.plugin,
                            "key": key,
                            "value": value,
                            "current": null,
                            "state": state,
                        }));
                    }
                }
            }
        }
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&entries)?);
        } else {
            let mut table = MiseTable::new(false, &["Plugin", "Key", "Value", "Current", "State"]);
            for row in rows {
                table.add_row(row);
            }
            table.print()?;
        }
        if self.missing && any_missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

impl BootstrapPlugins {
    async fn run(self) -> Result<()> {
        match self.command {
            BootstrapPluginsCommands::Apply(cmd) => cmd.run().await,
            BootstrapPluginsCommands::Status(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapPluginsApply {
    async fn run(self) -> Result<()> {
        OperationScope::wrap("bootstrap plugins apply", self.dry_run, self.run_inner()).await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        apply_bootstrap_plugins(&config, self.dry_run).await
    }
}

impl BootstrapPluginsStatus {
    async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let installed = crate::toolset::install_state::list_plugins();
        let mut any_missing = false;
        let mut table = MiseTable::new(false, &["Plugin", "URL", "State"]);
        for (name, url) in system::plugins_from_config(&config) {
            let present = matches!(
                installed.get(&name),
                Some(
                    crate::plugins::PluginType::Package
                        | crate::plugins::PluginType::BootstrapSettings
                )
            );
            any_missing |= !present;
            table.add_row(vec![
                name,
                url,
                if present { "installed" } else { "missing" }.into(),
            ]);
        }
        table.print()?;
        if self.missing && any_missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

async fn apply_bootstrap_plugins(config: &Arc<Config>, dry_run: bool) -> Result<()> {
    let plugins = system::plugins_from_config(config);
    if plugins.is_empty() {
        debug!("bootstrap: no [bootstrap.plugins] configured, skipping");
        return Ok(());
    }
    info!("bootstrap: package plugins");
    for (name, url) in plugins {
        install_plugin(
            config,
            &format!("package:{name}"),
            Some(url),
            false,
            dry_run,
        )
        .await?;
    }
    Ok(())
}

impl BootstrapRepos {
    async fn run(self) -> Result<()> {
        match self.command {
            BootstrapReposCommands::Apply(cmd) => cmd.run().await,
            BootstrapReposCommands::Exec(cmd) => cmd.run().await,
            BootstrapReposCommands::Status(cmd) => cmd.run().await,
            BootstrapReposCommands::Update(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapReposApply {
    async fn run(self) -> Result<()> {
        OperationScope::wrap("bootstrap repos apply", self.dry_run, self.run_inner()).await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        install::apply_repos(
            system::repos_from_config(&config),
            self.dry_run,
            self.yes,
            self.skip_dirty,
        )
        .await
    }
}

impl BootstrapReposUpdate {
    async fn run(self) -> Result<()> {
        OperationScope::wrap("bootstrap repos update", self.dry_run, self.run_inner()).await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        let repos = filter_repos(system::repos_from_config(&config), &self.paths)?;
        install::update_repos(repos, self.dry_run, self.yes, self.skip_dirty).await
    }
}

impl BootstrapReposExec {
    async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let repos = filter_repos(system::repos_from_config(&config), &self.paths)?;
        system::repos::exec(&repos, &self.command, self.dry_run, self.continue_on_error).await
    }
}

fn filter_repos(
    repos: Vec<system::repos::RepoRequest>,
    filters: &[String],
) -> Result<Vec<system::repos::RepoRequest>> {
    if filters.is_empty() {
        return Ok(repos);
    }
    for filter in filters {
        let expanded = crate::file::replace_path(filter);
        if !repos
            .iter()
            .any(|repo| repo.path_raw == *filter || repo.path == expanded)
        {
            eyre::bail!("no configured repo matched path: {filter}");
        }
    }
    Ok(repos
        .into_iter()
        .filter(|repo| {
            filters.iter().any(|filter| {
                repo.path_raw == *filter || repo.path == crate::file::replace_path(filter)
            })
        })
        .collect())
}

impl BootstrapReposStatus {
    async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let repos = system::repos_from_config(&config);
        let mut any_missing = false;
        let mut rows: Vec<Vec<String>> = vec![];
        let mut json_entries = vec![];
        for s in system::repos::status(&repos).await? {
            if !s.state.is_current() {
                any_missing = true;
            }
            let state = s.state.as_str();
            let reason = match &s.state {
                RepoState::Conflict(reason) => reason.clone(),
                RepoState::Dirty => "local changes".to_string(),
                RepoState::Current | RepoState::Missing | RepoState::Differs => "".to_string(),
            };
            if self.json {
                json_entries.push(json!({
                    "path": s.request.path,
                    "path_raw": s.request.path_raw,
                    "url": s.request.url,
                    "ref": s.request.git_ref,
                    "origin": s.origin,
                    "current_ref": s.current_ref,
                    "current_sha": s.current_sha,
                    "state": state,
                    "reason": reason,
                }));
            } else {
                rows.push(vec![
                    s.request.path_raw,
                    s.request.url,
                    s.request.git_ref.unwrap_or_default(),
                    state.to_string(),
                    reason,
                ]);
            }
        }
        if self.json {
            let mut json_out = serde_json::Map::new();
            json_out.insert("repos".to_string(), json!(json_entries));
            miseprintln!("{}", serde_json::to_string_pretty(&json_out)?);
        } else if rows.is_empty() {
            info!("nothing configured in [bootstrap.repos]");
        } else {
            let mut table = MiseTable::new(false, &["Path", "URL", "Ref", "State", "Reason"]);
            for row in rows {
                table.add_row(row);
            }
            table.print()?;
        }
        if self.missing && any_missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

impl BootstrapMacos {
    async fn run(self) -> Result<()> {
        match self.command {
            BootstrapMacosCommands::CommandLineTools(cmd) => cmd.run().await,
            BootstrapMacosCommands::Defaults(cmd) => cmd.run().await,
            BootstrapMacosCommands::LaunchdAgents(cmd) => cmd.run().await,
            BootstrapMacosCommands::LaunchdDaemons(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapCommandLineTools {
    async fn run(self) -> Result<()> {
        match self.command {
            BootstrapCommandLineToolsCommands::Apply(cmd) => cmd.run().await,
            BootstrapCommandLineToolsCommands::Status(cmd) => cmd.run(),
        }
    }
}

impl BootstrapCommandLineToolsApply {
    async fn run(self) -> Result<()> {
        if !cfg!(target_os = "macos") {
            bail!("the Xcode Command Line Tools can only be installed on macOS");
        }
        let dry_run = self.dry_run;
        OperationScope::wrap(
            "bootstrap macos command-line-tools apply",
            dry_run,
            async move { system::command_line_tools::apply(dry_run) },
        )
        .await
    }
}

impl BootstrapCommandLineToolsStatus {
    fn run(self) -> Result<()> {
        let installed = system::command_line_tools::is_installed();
        if self.json {
            miseprintln!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "installed": installed,
                    "path": system::command_line_tools::INSTALL_DIR,
                }))?
            );
        } else if installed {
            miseprintln!(
                "Xcode Command Line Tools: installed ({})",
                system::command_line_tools::INSTALL_DIR
            );
        } else {
            miseprintln!("Xcode Command Line Tools: not installed");
        }
        if self.missing && !installed {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

impl BootstrapLinux {
    async fn run(self) -> Result<()> {
        match self.command {
            BootstrapLinuxCommands::SystemdUnits(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapMacosDefaults {
    async fn run(self) -> Result<()> {
        match self.command {
            BootstrapMacosDefaultsCommands::Apply(cmd) => cmd.run().await,
            BootstrapMacosDefaultsCommands::Status(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapMacosDefaultsCompat {
    async fn run(self) -> Result<()> {
        match self.command {
            BootstrapMacosDefaultsCompatCommands::Apply(cmd) => cmd.run().await,
            BootstrapMacosDefaultsCompatCommands::Status(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapLaunchd {
    async fn run(self) -> Result<()> {
        match self.command {
            BootstrapLaunchdCommands::Apply(cmd) => cmd.run().await,
            BootstrapLaunchdCommands::Status(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapLaunchdCompat {
    async fn run(self) -> Result<()> {
        match self.command {
            BootstrapLaunchdCompatCommands::Apply(cmd) => cmd.run().await,
            BootstrapLaunchdCompatCommands::Status(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapLaunchdApply {
    async fn run(self) -> Result<()> {
        system::restart_gate::set_force(self.force_restart);
        OperationScope::wrap(
            "bootstrap macos launchd-agents apply",
            self.dry_run,
            self.run_inner(),
        )
        .await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        install::apply_launchd(system::launchd_from_config(&config), self.dry_run, self.yes).await
    }
}

impl BootstrapLaunchdStatus {
    async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let agents = system::launchd_from_config(&config);
        let mut any_missing = false;
        let mut rows: Vec<Vec<String>> = vec![];
        let mut json_out = serde_json::Map::new();
        if !agents.is_empty() {
            if !system::launchd::is_available() {
                let reason = system::launchd::unavailable_reason();
                if self.json {
                    json_out.insert(
                        "launchd".to_string(),
                        json!({ "available": false, "reason": reason }),
                    );
                } else {
                    for req in &agents {
                        rows.push(vec![
                            req.name.clone(),
                            req.label.clone(),
                            "".to_string(),
                            format!("skipped ({reason})"),
                        ]);
                    }
                }
            } else {
                let statuses = system::launchd::status(&agents).await?;
                let mut json_entries = vec![];
                for s in statuses {
                    let state = match &s.state {
                        LaunchdState::Loaded => "loaded",
                        LaunchdState::Unloaded => {
                            any_missing = true;
                            "unloaded"
                        }
                        LaunchdState::Differs => {
                            any_missing = true;
                            "differs"
                        }
                        LaunchdState::Missing => {
                            any_missing = true;
                            "missing"
                        }
                    };
                    if self.json {
                        json_entries.push(json!({
                            "name": s.request.name,
                            "label": s.request.label,
                            "path": s.path,
                            "loaded": s.loaded,
                            "state": state,
                        }));
                    } else {
                        rows.push(vec![
                            s.request.name.clone(),
                            s.request.label.clone(),
                            s.path.display().to_string(),
                            state.to_string(),
                        ]);
                    }
                }
                if self.json {
                    json_out.insert(
                        "launchd".to_string(),
                        json!({ "available": true, "agents": json_entries }),
                    );
                }
            }
        }
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&json_out)?);
        } else if rows.is_empty() {
            info!("nothing configured in [bootstrap.macos.launchd.agents]");
        } else {
            let mut table = MiseTable::new(false, &["Name", "Label", "Path", "State"]);
            for row in rows {
                table.add_row(row);
            }
            table.print()?;
        }
        if self.missing && any_missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

impl BootstrapLaunchdDaemons {
    async fn run(self) -> Result<()> {
        match self.command {
            BootstrapLaunchdDaemonsCommands::Apply(cmd) => cmd.run().await,
            BootstrapLaunchdDaemonsCommands::Status(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapLaunchdDaemonsApply {
    async fn run(self) -> Result<()> {
        system::restart_gate::set_force(self.force_restart);
        OperationScope::wrap(
            "bootstrap macos launchd-daemons apply",
            self.dry_run,
            self.run_inner(),
        )
        .await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        let daemons = system::launchd_daemons_from_config(&config);
        // This command does not create accounts, so a daemon's user must exist.
        let accounts = system::accounts::prepare_requests_from_config(&config)?;
        install::apply_launchd_daemons_with_report(
            daemons,
            Some(&accounts),
            false,
            self.dry_run,
            self.yes,
        )
        .await
        .map(|_| ())
    }
}

impl BootstrapLaunchdDaemonsStatus {
    async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let daemons = system::launchd_daemons_from_config(&config);
        let mut any_missing = false;
        let mut rows: Vec<Vec<String>> = vec![];
        let mut json_out = serde_json::Map::new();
        if !daemons.is_empty() {
            if !system::launchd::is_available() {
                let reason = system::launchd::unavailable_reason();
                if self.json {
                    json_out.insert(
                        "launchd_daemons".to_string(),
                        json!({ "available": false, "reason": reason }),
                    );
                } else {
                    for req in &daemons {
                        rows.push(vec![
                            req.name().to_string(),
                            req.label().to_string(),
                            "".to_string(),
                            format!("skipped ({reason})"),
                        ]);
                    }
                }
            } else {
                let mut json_entries = vec![];
                for s in system::launchd_daemons::status(&daemons).await? {
                    any_missing |= s.state.is_pending();
                    if self.json {
                        json_entries.push(launchd_daemon_json(&s));
                    } else {
                        rows.push(vec![
                            s.request.name().to_string(),
                            s.request.label().to_string(),
                            s.path.display().to_string(),
                            s.state.to_string(),
                        ]);
                    }
                }
                if self.json {
                    json_out.insert(
                        "launchd_daemons".to_string(),
                        json!({ "available": true, "daemons": json_entries }),
                    );
                }
            }
        }
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&json_out)?);
        } else if rows.is_empty() {
            info!("nothing configured in [bootstrap.macos.launchd.daemons]");
        } else {
            let mut table = MiseTable::new(false, &["Name", "Label", "Path", "State"]);
            for row in rows {
                table.add_row(row);
            }
            table.print()?;
        }
        if self.missing && any_missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

fn launchd_daemon_json(status: &system::launchd_daemons::LaunchdDaemonStatus) -> serde_json::Value {
    let waiting_for = match &status.state {
        system::launchd_daemons::LaunchdDaemonState::Waiting(path) => Some(path),
        _ => None,
    };
    json!({
        "name": status.request.name(),
        "label": status.request.label(),
        "path": status.path,
        "loaded": status.loaded,
        "state": status.state.as_str(),
        "waiting_for": waiting_for,
    })
}

impl BootstrapSystemd {
    async fn run(self) -> Result<()> {
        match self.command {
            BootstrapSystemdCommands::Apply(cmd) => cmd.run().await,
            BootstrapSystemdCommands::Status(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapSystemdCompat {
    async fn run(self) -> Result<()> {
        match self.command {
            BootstrapSystemdCompatCommands::Apply(cmd) => cmd.run().await,
            BootstrapSystemdCompatCommands::Status(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapSystemdApply {
    async fn run(self) -> Result<()> {
        system::restart_gate::set_force(self.force_restart);
        OperationScope::wrap(
            "bootstrap linux systemd-units apply",
            self.dry_run,
            self.run_inner(),
        )
        .await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        install::apply_systemd(system::systemd_from_config(&config), self.dry_run, self.yes).await
    }
}

impl BootstrapSystemdStatus {
    async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let units = system::systemd_from_config(&config);
        let mut any_missing = false;
        let mut rows: Vec<Vec<String>> = vec![];
        let mut json_out = serde_json::Map::new();
        if !units.is_empty() {
            if !system::systemd::is_available() {
                let reason = system::systemd::unavailable_reason();
                if self.json {
                    json_out.insert(
                        "systemd".to_string(),
                        json!({ "available": false, "reason": reason }),
                    );
                } else {
                    for req in &system::systemd::resolve_absent(&units) {
                        rows.push(vec![
                            req.name.clone(),
                            req.unit.clone(),
                            "".to_string(),
                            format!("skipped ({reason})"),
                        ]);
                    }
                }
            } else {
                let statuses = system::systemd::status(&units).await?;
                let mut json_entries = vec![];
                for s in statuses {
                    let desired = s.is_desired();
                    let state = s.label();
                    if !desired {
                        any_missing = true;
                    }
                    if self.json {
                        json_entries.push(json!({
                            "name": s.request.name,
                            "unit": s.request.unit,
                            "path": s.path,
                            "active": s.active,
                            "enabled": s.enabled,
                            "desired": desired,
                            "state": state,
                        }));
                    } else {
                        rows.push(vec![
                            s.request.name.clone(),
                            s.request.unit.clone(),
                            s.path.display().to_string(),
                            state.to_string(),
                        ]);
                    }
                }
                if self.json {
                    json_out.insert(
                        "systemd".to_string(),
                        json!({ "available": true, "units": json_entries }),
                    );
                }
            }
        }
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&json_out)?);
        } else if rows.is_empty() {
            info!("nothing configured in [bootstrap.linux.systemd.units]");
        } else {
            let mut table = MiseTable::new(false, &["Name", "Unit", "Path", "State"]);
            for row in rows {
                table.add_row(row);
            }
            table.print()?;
        }
        if self.missing && any_missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

impl BootstrapMacosDefaultsApply {
    async fn run(self) -> Result<()> {
        OperationScope::wrap(
            "bootstrap macos defaults apply",
            self.dry_run,
            self.run_inner(),
        )
        .await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        let write_error = install::apply_defaults(
            system::defaults_from_config(&config),
            self.dry_run,
            self.yes,
        )
        .await?;
        install::apply_login_items(
            system::login_items_from_config(&config),
            self.dry_run,
            self.yes,
        )
        .await?;
        install::apply_spotlight(&config, self.dry_run, self.yes)?;
        let host = install::apply_macos_host(&config, self.dry_run, self.yes)?;
        match install::join_errors(write_error, host.check_error) {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

/// The `[bootstrap.settings.macos.spotlight]` row of a status table.
struct SpotlightRow {
    desired: String,
    current: String,
    state: String,
    missing: bool,
}

/// The state of `[bootstrap.settings.macos.spotlight]`: a table row when it
/// is declared, and the `macos_spotlight` JSON object.
fn spotlight_status(config: &Arc<Config>) -> Result<(Option<SpotlightRow>, serde_json::Value)> {
    use crate::system::spotlight;
    if !spotlight::is_declared(config) {
        return Ok((None, json!({})));
    }
    if !spotlight::is_available() {
        // skipped here, so roots that disagree are not an error; show the
        // value only when they agree
        let indexing = spotlight::indexing_from_config(config).ok().flatten();
        let reason = spotlight::unavailable_reason();
        let row = SpotlightRow {
            desired: indexing
                .map(spotlight::on_off)
                .unwrap_or_default()
                .to_string(),
            current: String::new(),
            state: format!("skipped ({reason})"),
            missing: false,
        };
        let json = json!({
            "available": false,
            "reason": reason,
            "indexing": indexing,
            "state": "skipped",
        });
        return Ok((Some(row), json));
    }
    let Some(indexing) = spotlight::indexing_from_config(config)? else {
        return Ok((None, json!({})));
    };
    let status = spotlight::status(indexing)?;
    let row = SpotlightRow {
        desired: status.desired(),
        current: status.current(),
        state: status.state_str().to_string(),
        missing: !status.is_set(),
    };
    let json = json!({
        "available": true,
        "indexing": indexing,
        "current": status.current(),
        "state": status.state_str(),
        "volumes": status.volumes.iter().map(|volume| json!({
            "volume": volume.volume,
            "indexing": volume.indexing.describe(),
        })).collect::<Vec<_>>(),
    });
    Ok((Some(row), json))
}

fn unavailable_defaults_json(
    defaults: &[system::defaults::DefaultsRequest],
    reason: &str,
) -> serde_json::Value {
    json!({
        "available": false,
        "reason": reason,
        "entries": defaults.iter().map(|req| {
            json!({
                "domain": req.domain,
                "host": req.host,
                "scope": req.scope,
                "path": req.path,
                "key": req.key,
                "value": req.value.to_json(),
                "state": "skipped",
            })
        }).collect::<Vec<_>>(),
    })
}

/// One row of `[bootstrap.settings.macos.power]` or `.expect` status.
struct MacosHostRow {
    /// "power" or "expect"
    section: &'static str,
    key: String,
    desired: String,
    current: String,
    state: String,
    missing: bool,
}

/// The state of `[bootstrap.settings.macos.power]` and
/// `[bootstrap.settings.macos.expect]`: table rows, and the `macos_power` and
/// `macos_expect` JSON objects.
fn macos_host_status(
    config: &Arc<Config>,
) -> Result<(Vec<MacosHostRow>, serde_json::Value, serde_json::Value)> {
    use crate::system::{expect, power};
    let mut rows = vec![];
    let settings = power::requests_from_config(config)?;
    let power_json = if settings.is_empty() {
        json!({ "entries": [] })
    } else if !power::is_available() {
        let reason = power::unavailable_reason();
        for setting in &settings {
            rows.push(MacosHostRow {
                section: "power",
                key: setting.name.clone(),
                desired: setting.value.to_string(),
                current: String::new(),
                state: format!("skipped ({reason})"),
                missing: false,
            });
        }
        json!({
            "available": false,
            "reason": reason,
            "entries": settings.iter().map(|setting| json!({
                "name": setting.name,
                "value": setting.value,
                "state": "skipped",
            })).collect::<Vec<_>>(),
        })
    } else {
        match power::status(&settings) {
            Ok(statuses) => {
                let mut entries = vec![];
                for status in statuses {
                    let current = status.current();
                    rows.push(MacosHostRow {
                        section: "power",
                        key: status.setting.name.clone(),
                        desired: status.setting.value.to_string(),
                        current: current.clone(),
                        state: status.state_str().to_string(),
                        missing: status.state != power::PowerState::Set,
                    });
                    entries.push(json!({
                        "name": status.setting.name,
                        "value": status.setting.value,
                        "current": current,
                        "state": status.state_str(),
                    }));
                }
                json!({ "available": true, "entries": entries })
            }
            // a failed `pmset` read leaves each setting unknown; the host
            // checks below still report
            Err(err) => {
                let current = format!("unknown ({err})");
                for setting in &settings {
                    rows.push(MacosHostRow {
                        section: "power",
                        key: setting.name.clone(),
                        desired: setting.value.to_string(),
                        current: current.clone(),
                        state: "unknown".to_string(),
                        missing: true,
                    });
                }
                json!({
                    "available": true,
                    "error": err.to_string(),
                    "entries": settings.iter().map(|setting| json!({
                        "name": setting.name,
                        "value": setting.value,
                        "current": current,
                        "state": "unknown",
                    })).collect::<Vec<_>>(),
                })
            }
        }
    };
    let checks = expect::from_config(config)?;
    let expect_json = if checks.is_empty() {
        json!({ "entries": [] })
    } else if !expect::is_available() {
        let reason = expect::unavailable_reason();
        for name in expect::names(&checks) {
            rows.push(MacosHostRow {
                section: "expect",
                key: name.to_string(),
                desired: String::new(),
                current: String::new(),
                state: format!("skipped ({reason})"),
                missing: false,
            });
        }
        json!({
            "available": false,
            "reason": reason,
            "entries": expect::names(&checks).iter().map(|name| json!({
                "name": name,
                "state": "skipped",
            })).collect::<Vec<_>>(),
        })
    } else {
        let mut entries = vec![];
        for status in expect::status(&checks)? {
            rows.push(MacosHostRow {
                section: "expect",
                key: status.name.to_string(),
                desired: status.expected.clone(),
                current: status.current.clone(),
                state: status.state_str().to_string(),
                missing: !status.ok,
            });
            let mut entry = json!({
                "name": status.name,
                "expected": status.expected,
                "current": status.current,
                "state": status.state_str(),
            });
            if !status.ok {
                entry["fix"] = json!(status.fix);
            }
            entries.push(entry);
        }
        json!({ "available": true, "entries": entries })
    };
    Ok((rows, power_json, expect_json))
}

impl BootstrapMacosDefaultsStatus {
    async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let defaults = system::defaults_from_config(&config);
        let mut any_missing = false;
        let mut rows: Vec<Vec<String>> = vec![];
        let mut json_out = serde_json::Map::new();
        if !defaults.is_empty() {
            if !system::defaults::is_available() {
                let reason = system::defaults::unavailable_reason();
                if self.json {
                    json_out.insert(
                        "macos_defaults".to_string(),
                        unavailable_defaults_json(&defaults, &reason),
                    );
                } else {
                    for req in &defaults {
                        rows.push(vec![
                            req.display_domain(),
                            req.display_key(),
                            req.value.to_string(),
                            "".to_string(),
                            format!("skipped ({reason})"),
                        ]);
                    }
                }
            } else {
                let statuses = system::defaults::status(&defaults).await?;
                let mut json_entries = vec![];
                for s in statuses {
                    let (current, state) = match &s.state {
                        DefaultsState::Set => (s.request.value.to_string(), "set"),
                        DefaultsState::Differs { current } => {
                            any_missing = true;
                            (current.clone(), "differs")
                        }
                        DefaultsState::Unset => {
                            any_missing = true;
                            ("".to_string(), "unset")
                        }
                    };
                    if self.json {
                        json_entries.push(json!({
                                    "domain": s.request.domain,
                                    "host": s.request.host,
                        "scope": s.request.scope,
                                    "path": s.request.path,
                                    "key": s.request.key,
                                    "value": s.request.value.to_json(),
                                    "current": current,
                                    "state": state,
                                }));
                    } else {
                        rows.push(vec![
                            s.request.display_domain(),
                            s.request.display_key(),
                            s.request.value.to_string(),
                            current,
                            state.to_string(),
                        ]);
                    }
                }
                if self.json {
                    json_out.insert(
                        "macos_defaults".to_string(),
                        json!({ "available": true, "entries": json_entries }),
                    );
                }
            }
        }
        let (host_rows, power_json, expect_json) = macos_host_status(&config)?;
        for row in host_rows {
            any_missing |= row.missing;
            rows.push(vec![
                row.section.to_string(),
                row.key,
                row.desired,
                row.current,
                row.state,
            ]);
        }
        let (spotlight_row, spotlight_json) = spotlight_status(&config)?;
        if let Some(row) = spotlight_row {
            any_missing |= row.missing;
            rows.push(vec![
                "spotlight".to_string(),
                "indexing".to_string(),
                row.desired,
                row.current,
                row.state,
            ]);
            json_out.insert("macos_spotlight".to_string(), spotlight_json);
        }
        if self.json {
            json_out.insert("macos_power".to_string(), power_json);
            json_out.insert("macos_expect".to_string(), expect_json);
            miseprintln!("{}", serde_json::to_string_pretty(&json_out)?);
        } else if rows.is_empty() {
            info!(
                "no macOS defaults configured in [bootstrap.settings.macos]; `mise bootstrap status` shows login items"
            );
        } else {
            let mut table = MiseTable::new(false, &["Domain", "Key", "Value", "Current", "State"]);
            for row in rows {
                table.add_row(row);
            }
            table.print()?;
        }
        if self.missing && any_missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

impl BootstrapShell {
    async fn run(self) -> Result<()> {
        match self.command {
            BootstrapShellCommands::Apply(cmd) => cmd.run().await,
            BootstrapShellCommands::Status(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapShellApply {
    async fn run(self) -> Result<()> {
        OperationScope::wrap(
            "bootstrap mise-shell-activate apply",
            self.dry_run,
            self.run_inner(),
        )
        .await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        install::apply_shell_activation(
            &config,
            system::shell_activation_from_config(&config),
            self.dry_run,
            self.yes,
        )
    }
}

impl BootstrapShellStatus {
    async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let activations = system::shell_activation_from_config(&config);
        let mut any_missing = false;
        let mut rows: Vec<Vec<String>> = vec![];
        let mut json_entries = vec![];
        for request in &activations {
            let state = match system::edits::check(&config, &request.edit) {
                Ok(state) => state,
                Err(err) => FileState::Differs(format!("{err}")),
            };
            any_missing |= !matches!(state, FileState::Applied | FileState::Tracked);
            if self.json {
                let mut entry = json!({
                    "target": request.target.name(),
                    "shell": request.shell.name(),
                    "path": request.edit.path_raw,
                    "mode": request.mode.name(),
                    "state": file_state_json(&state),
                });
                if let FileState::Differs(reason) = &state {
                    entry["reason"] = json!(reason);
                }
                json_entries.push(entry);
            } else {
                rows.push(vec![
                    request.target.name().to_string(),
                    request.shell.name().to_string(),
                    request.edit.path_raw.clone(),
                    request.mode.name().to_string(),
                    file_state_display(&state),
                ]);
            }
        }
        if self.json {
            miseprintln!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "mise_shell_activate": json_entries,
                }))?
            );
        } else if rows.is_empty() {
            info!("nothing configured in [bootstrap.mise_shell_activate]");
        } else {
            let mut table = MiseTable::new(false, &["Target", "Shell", "Path", "Mode", "State"]);
            for row in rows {
                table.add_row(row);
            }
            table.print()?;
        }
        if self.missing && any_missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

impl BootstrapUser {
    async fn run(self) -> Result<()> {
        match self.command {
            BootstrapUserCommands::Apply(cmd) => cmd.run().await,
            BootstrapUserCommands::Status(cmd) => cmd.run().await,
        }
    }
}

impl BootstrapUserApply {
    async fn run(self) -> Result<()> {
        OperationScope::wrap("bootstrap user apply", self.dry_run, self.run_inner()).await
    }

    async fn run_inner(self) -> Result<()> {
        let config = Config::get().await?;
        install::apply_login_shell(
            system::login_shell_from_config(&config),
            self.dry_run,
            self.yes,
        )
    }
}

impl BootstrapUserStatus {
    async fn run(self) -> Result<()> {
        let config = Config::get().await?;
        let login_shell = system::login_shell_from_config(&config);
        let mut any_missing = false;
        let mut rows: Vec<Vec<String>> = vec![];
        let mut json_out = serde_json::Map::new();
        if let Some(req) = login_shell {
            if !system::login_shell::is_available() {
                let reason = system::login_shell::unavailable_reason();
                if self.json {
                    json_out.insert(
                        "login_shell".to_string(),
                        json!({
                            "available": false,
                            "reason": reason,
                            "shell": req.shell,
                        }),
                    );
                } else {
                    rows.push(vec![
                        req.shell,
                        "".to_string(),
                        format!("skipped ({reason})"),
                    ]);
                }
            } else {
                let status = system::login_shell::status(&req)?;
                let state = match &status.state {
                    LoginShellState::Set => "set",
                    LoginShellState::Unresolved => {
                        any_missing = true;
                        "not installed"
                    }
                    LoginShellState::Differs { .. } => {
                        any_missing = true;
                        "differs"
                    }
                    LoginShellState::MissingFromShells { .. } => {
                        any_missing = true;
                        "missing from /etc/shells"
                    }
                };
                if self.json {
                    json_out.insert(
                        "login_shell".to_string(),
                        json!({
                            "available": true,
                            "shell": status.request.shell,
                            "resolved": status.resolved,
                            "user": status.user,
                            "current": status.current,
                            "shell_listed": status.shell_listed,
                            "state": state,
                        }),
                    );
                } else {
                    rows.push(vec![
                        status.resolved.unwrap_or(status.request.shell),
                        status.current,
                        state.to_string(),
                    ]);
                }
            }
        }
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&json_out)?);
        } else if rows.is_empty() {
            info!("nothing configured in [bootstrap.user]");
        } else {
            let mut table = MiseTable::new(false, &["Shell", "Current", "State"]);
            for row in rows {
                table.add_row(row);
            }
            table.print()?;
        }
        if self.missing && any_missing {
            return Err(crate::request_exit(1));
        }
        Ok(())
    }
}

fn file_state_display(state: &FileState) -> String {
    match state {
        FileState::Applied => "applied".to_string(),
        FileState::Missing => "missing".to_string(),
        FileState::SourceMissing => "source missing".to_string(),
        FileState::Differs(reason) => format!("differs ({reason})"),
        FileState::Tracked => "tracked".to_string(),
    }
}

fn file_state_json(state: &FileState) -> &'static str {
    match state {
        FileState::Applied => "applied",
        FileState::Missing => "missing",
        FileState::SourceMissing => "source_missing",
        FileState::Differs(_) => "differs",
        FileState::Tracked => "tracked",
    }
}

#[cfg(test)]
mod tests {
    use indexmap::{IndexMap, IndexSet};
    use std::ffi::{OsStr, OsString};
    use std::path::Path;

    use super::{
        bootstrap_from_child_args, parse_adopt_source, remote_schedule, select_remote_inventory,
        unapply_child_args, validate_config_dir_arg,
    };
    use crate::cli::{Cli, Commands};
    use crate::system::remote;

    #[test]
    fn named_services_must_be_declared() {
        use super::check_declared_services;
        let names = |names: &[&str]| {
            names
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>()
        };
        let declared = ["mise-history", "agent"];
        assert!(check_declared_services(&names(&["agent"]), declared.into_iter()).is_ok());
        assert_eq!(
            check_declared_services(&names(&["agent", "nope"]), declared.into_iter())
                .unwrap_err()
                .to_string(),
            "'nope' is not declared in [bootstrap.services]; declared: agent, mise-history"
        );
        assert_eq!(
            check_declared_services(&names(&["a", "b"]), std::iter::empty())
                .unwrap_err()
                .to_string(),
            "'a', 'b' are not declared in [bootstrap.services]; no service is declared"
        );
    }

    #[test]
    fn skipped_parts_cover_compose_and_user_services() {
        use super::{BootstrapPart, bootstrap_resource_is_skipped};
        use crate::system::resources::ResourceId;
        let skip =
            std::collections::HashSet::from([BootstrapPart::Compose, BootstrapPart::Services]);
        for kind in ["compose", "service", "user-service"] {
            assert!(
                bootstrap_resource_is_skipped(&ResourceId::new(kind, "x"), &skip),
                "{kind}"
            );
        }
        assert!(!bootstrap_resource_is_skipped(
            &ResourceId::new("file", "/x"),
            &skip
        ));
        let spotlight = ResourceId::new("spotlight", "indexing");
        assert!(bootstrap_resource_is_skipped(
            &spotlight,
            &std::collections::HashSet::from([BootstrapPart::Defaults])
        ));
        assert!(!bootstrap_resource_is_skipped(&spotlight, &skip));
    }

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
    fn unavailable_defaults_json_retains_configured_entries() {
        use crate::system::defaults::{DefaultsRequest, DefaultsScope, DefaultsValue, HostScope};
        let request = DefaultsRequest {
            dock_apps: false,
            domain: "com.mise.test".into(),
            key: "Settings".into(),
            host: HostScope::Current,
            scope: DefaultsScope::User,
            path: Some(vec!["nested".into(), "enabled".into()]),
            value: DefaultsValue::Bool(false),
        };
        let output = super::unavailable_defaults_json(&[request], "macOS only");
        assert_eq!(
            output,
            serde_json::json!({
                "available": false,
                "reason": "macOS only",
                "entries": [{
                    "domain": "com.mise.test",
                    "key": "Settings",
                    "host": "current",
                    "scope": "user",
                    "path": ["nested", "enabled"],
                    "value": false,
                    "state": "skipped",
                }],
            })
        );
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
    fn adopt_source_separates_the_branch() {
        assert_eq!(
            parse_adopt_source("you/mise-config?ref=laptop").unwrap(),
            (
                "https://github.com/you/mise-config.git".to_string(),
                Some("laptop".to_string())
            )
        );
        assert_eq!(
            parse_adopt_source("git@github.com:you/setup.git?ref=history").unwrap(),
            (
                "git@github.com:you/setup.git".to_string(),
                Some("history".to_string())
            )
        );
        assert_eq!(
            parse_adopt_source("you/mise-config").unwrap(),
            ("https://github.com/you/mise-config.git".to_string(), None)
        );
        assert!(parse_adopt_source("you/mise-config?ref=HEAD").is_err());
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
                    let Some(super::Commands::Remote(parsed)) = parsed.command else {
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
    fn unapply_reexec_replaces_the_selection_and_keeps_other_arguments() {
        let args = [
            "mise",
            "--log-level",
            "debug",
            "-E",
            "gpg",
            "bootstrap",
            "unapply",
            "ssh",
            "--yes",
        ]
        .map(String::from);
        assert_eq!(
            unapply_child_args("gpg,ssh", &args),
            [
                "--env",
                "gpg,ssh",
                "--log-level",
                "debug",
                "bootstrap",
                "unapply",
                "ssh",
                "--yes"
            ]
            .map(OsString::from)
        );
    }

    #[test]
    fn unapply_reexec_drops_a_directory_this_process_already_entered() {
        // `--cd` took effect before the re-invocation, so the child inherits
        // that directory; forwarding a relative path would resolve it again.
        for directory in [
            vec!["--cd", "sub"],
            vec!["--cd=sub"],
            vec!["-C", "sub"],
            vec!["-Csub"],
        ] {
            let mut args = vec!["mise".to_string()];
            args.extend(directory.iter().map(|arg| arg.to_string()));
            args.extend(["bootstrap", "unapply", "ssh"].map(String::from));
            assert_eq!(
                unapply_child_args("ssh", &args),
                ["--env", "ssh", "bootstrap", "unapply", "ssh"].map(OsString::from)
            );
        }
    }

    #[test]
    fn unapply_reexec_removes_every_selection_spelling() {
        for selection in [
            vec!["--env", "work"],
            vec!["--env=work"],
            vec!["-E", "work"],
            vec!["-Ework"],
            vec!["--profile", "work"],
            vec!["--profile=work"],
            vec!["-P", "work"],
            vec!["-Pwork"],
        ] {
            let mut args = vec!["mise".to_string()];
            args.extend(selection.iter().map(|arg| arg.to_string()));
            args.extend(["bootstrap", "unapply", "ssh"].map(String::from));
            assert_eq!(
                unapply_child_args("work,ssh", &args),
                ["--env", "work,ssh", "bootstrap", "unapply", "ssh"].map(OsString::from)
            );
        }
    }

    #[test]
    fn bootstrap_reexec_removes_the_adoption_flag() {
        let flag = "--adopt";
        for equals in [false, true] {
            let mut args = vec!["mise".to_string(), "bootstrap".to_string()];
            if equals {
                args.push(format!("{flag}=jdx/dotfiles"));
            } else {
                args.extend([flag, "jdx/dotfiles"].map(String::from));
            }
            args.push("--replace-history".to_string());
            args.push("--take-remote-all".to_string());
            args.extend(["--keep-local", "~/.zshrc", "--keep-local=~/.bashrc"].map(String::from));
            args.push("--yes".to_string());
            assert_eq!(
                bootstrap_from_child_args(Path::new("/checkout"), &args),
                ["--cd", "/checkout", "bootstrap", "--yes"].map(OsString::from)
            );
        }
    }

    #[test]
    fn part_values_remember_a_legacy_alias() {
        use super::BootstrapPart;
        let argv = [
            "mise",
            "bootstrap",
            "--skip",
            "launchd,macos-defaults",
            "--skip=shell",
        ]
        .map(OsStr::new);
        let cli = Cli::parse_from_argv(&argv).unwrap();
        let Some(Commands::Bootstrap(parsed)) = cli.command else {
            panic!("bootstrap should be the resolved command");
        };
        let skip = parsed
            .skip
            .iter()
            .map(|arg| (arg.part, arg.alias))
            .collect::<Vec<_>>();
        assert_eq!(
            skip,
            [
                (BootstrapPart::Launchd, Some("launchd")),
                (BootstrapPart::Defaults, None),
                (BootstrapPart::Shell, Some("shell")),
            ]
        );
    }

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

    #[test]
    fn bootstrap_from_reexec_preserves_global_flags() {
        let args = [
            "mise",
            "--no-hooks",
            "-E",
            "work",
            "-C",
            "/old",
            "bootstrap",
            "--adopt=git@example.com:dotfiles.git",
            "--from-dir",
            "/old-checkout",
            "--config-dir",
            "mise",
            "--config-dir=other",
            "--yes",
            "--only",
            "dotfiles",
        ]
        .map(String::from);

        assert_eq!(
            bootstrap_from_child_args(Path::new("/new-checkout"), &args),
            [
                "--cd",
                "/new-checkout",
                "--no-hooks",
                "-E",
                "work",
                "bootstrap",
                "--yes",
                "--only",
                "dotfiles",
            ]
            .map(OsString::from)
        );
    }

    #[test]
    fn config_dir_must_stay_inside_the_checkout() {
        for dir in [".", "mise", "dotfiles/Mise/.config/mise", "./mise"] {
            assert!(validate_config_dir_arg(Path::new(dir)).is_ok(), "{dir}");
        }
        for dir in ["..", "../mise", "mise/../..", "/etc/mise"] {
            assert!(validate_config_dir_arg(Path::new(dir)).is_err(), "{dir}");
        }
    }

    #[test]
    fn bootstrap_from_reexec_preserves_flag_like_global_values() {
        let args = [
            "mise",
            "-E",
            "--cd",
            "bootstrap",
            "--from=git@example.com:dotfiles.git",
            "--yes",
        ]
        .map(String::from);

        assert_eq!(
            bootstrap_from_child_args(Path::new("/new-checkout"), &args),
            ["--cd", "/new-checkout", "-E", "--cd", "bootstrap", "--yes",].map(OsString::from)
        );
    }

    #[test]
    fn bootstrap_adopt_conflicts_with_project_checkout_options() {
        let flag = "--adopt";
        for args in [
            [
                "mise",
                "bootstrap",
                "--from",
                "project.git",
                flag,
                "global.git",
            ]
            .as_slice(),
            [
                "mise",
                "bootstrap",
                flag,
                "global.git",
                "--from-dir",
                "checkout",
            ]
            .as_slice(),
        ] {
            let argv = args.iter().map(OsStr::new).collect::<Vec<_>>();
            assert!(Cli::parse_from_argv(&argv).is_err(), "{args:?}");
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
