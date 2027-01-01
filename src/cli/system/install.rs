use jdx_err::Result;

use crate::config::{Config, Settings};
use crate::system;
use crate::system::driver::{self, Action, DriverOpts};
use crate::system::history::OperationScope;

#[derive(Debug, Default)]
pub(crate) struct BootstrapApplyReport {
    /// Whether top-level `mise bootstrap` should print a user follow-up item
    /// for this phase after a successful apply or dry-run.
    pub needs_follow_up: bool,
    pub skipped_reason: Option<String>,
    /// The follow-up item to print, when it depends on what was applied.
    pub follow_up: Option<String>,
}

/// What [`apply_macos_host`] did.
#[derive(Debug, Default)]
pub(crate) struct MacosHostReport {
    /// The `[bootstrap.settings.macos.expect]` checks that failed, and a
    /// power setting that could not be read or set. The caller
    /// reports it after the rest of the run, so a host that needs a hand fix
    /// still converges everything else.
    pub check_error: Option<jdx_err::Report>,
}

/// Apply `[bootstrap.settings.macos.power]` and run the
/// `[bootstrap.settings.macos.expect]` checks. Inert off-macOS.
pub(crate) fn apply_macos_host(
    config: &Config,
    dry_run: bool,
    yes: bool,
) -> Result<MacosHostReport> {
    use crate::system::{expect, power};
    let mut report = MacosHostReport::default();
    let settings = power::requests_from_config(config)?;
    if !settings.is_empty() {
        if power::is_available() {
            // a power setting mise cannot read or write is reported with the
            // host checks, after the rest of bootstrap has converged
            if let Err(err) = power::apply(&settings, dry_run, yes) {
                if dry_run {
                    warn!("power: {err}");
                } else {
                    report.check_error = Some(err.wrap_err("macOS power settings"));
                }
            }
        } else {
            debug!("power: skipping, {}", power::unavailable_reason());
        }
    }
    let checks = expect::from_config(config)?;
    if !checks.is_empty() {
        if expect::is_available() {
            // a check that cannot run is reported like a failed one, after
            // the rest of bootstrap has converged
            let result = expect::status(&checks).and_then(|statuses| {
                let ok = statuses.iter().filter(|status| status.ok).count();
                if ok > 0 {
                    info!("host checks: {ok} passed");
                }
                expect::ensure(&statuses)
            });
            if let Err(err) = result {
                if dry_run {
                    warn!("{err}");
                } else {
                    report.check_error = join_errors(report.check_error.take(), Some(err));
                }
            }
        } else {
            debug!("host checks: skipping, {}", expect::unavailable_reason());
        }
    }
    Ok(report)
}

/// Install or remove packages to match `[bootstrap.packages]`
///
/// Installs each configured package that is missing or does not match its
/// declared version, and removes packages declared `state = "absent"` on the
/// managers that support removal (apt, macports, pacman, scoop, snap,
/// windows-capability, zypper, and dnf when it layers packages with rpm-ostree). On other
/// managers, an installed package declared absent is left in place with a
/// warning; `apply` fails for it only when you pass `--manager` or name the
/// package.
/// Built-in managers may use sudo when not running as root (see the
/// `system_packages.sudo` setting); package plugins never do. Managers that
/// are not available on this machine are skipped.
///
/// Name packages as `manager:package`, for example `apt:curl` or `brew:jq`, to
/// install them without adding them to config; use
/// `mise bootstrap packages use` to record them as well. When you name packages
/// or pass `--manager`, an unavailable manager is an error instead of a skip.
#[derive(Debug, usage_rs::Args)]
#[usage(
    visible_alias = "i",
    verbatim_doc_comment,
    example(
        "mise bootstrap packages apply",
        help = "Install missing packages and remove ones declared absent"
    ),
    example(
        "mise bootstrap packages apply --dry-run",
        help = "Show what would change"
    ),
    example(
        "mise bootstrap packages apply --manager apt --yes",
        help = "Apply only apt packages, without a prompt"
    ),
    example(
        "mise bootstrap packages apply apt:curl",
        help = "On Debian or Ubuntu, install one package without adding it to config"
    ),
    example(
        "mise bootstrap packages apply brew:jq brew-cask:firefox",
        help = "On macOS, install a formula and a cask without adding them to config"
    )
)]
pub(crate) struct SystemInstall {
    /// Packages as `manager:package`; defaults to every package in `[bootstrap.packages]`
    #[usage(value_name = "PACKAGE", complete = complete_packages)]
    packages: Vec<String>,

    /// Only apply packages for this built-in or plugin manager
    #[usage(long, short)]
    manager: Option<String>,

    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    pub(crate) dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,

    /// Refresh package manager metadata first, where the manager supports it
    ///
    /// For example, apt runs `apt-get update` and dnf adds `--refresh`. brew,
    /// brew-cask, choco, flatpak, flatpak-user, macos-app, mas, snap, and
    /// windows-capability ignore this flag.
    #[usage(long)]
    update: bool,
}

fn complete_packages(
    partial: &<SystemInstall as usage_rs::spec::CommandArgs>::Partial,
    ctx: &usage_rs::complete::CompleteCtx<'_>,
) -> Vec<usage_rs::complete::Candidate<'static>> {
    super::complete_configured_packages(ctx, partial.manager.as_deref())
}

impl SystemInstall {
    pub(crate) async fn run(self) -> Result<()> {
        OperationScope::wrap("bootstrap packages apply", self.dry_run, self.run_inner()).await
    }

    async fn run_inner(self) -> Result<()> {
        let mgrs = if self.packages.is_empty() {
            let config = Config::get().await?;
            system::packages_from_config(&config)?
        } else {
            let config = Config::get().await?;
            system::packages_from_specs_with_config(&self.packages, Some(&config))?
        };
        let opts = DriverOpts {
            manager: self.manager.clone(),
            explicit: !self.packages.is_empty(),
            allow_unavailable_manager: false,
            dry_run: self.dry_run,
            update: self.update,
            yes: self.yes,
            install_previewed: false,
        };
        driver::run(mgrs, Action::Install, &opts).await
    }
}

/// Apply `[bootstrap.macos.defaults]` entries that are unset or differ.
/// Inert off-macOS. Returns the sandboxed apps' preferences that could not be
/// written, for the caller to report once it has done the rest.
pub(crate) async fn apply_defaults(
    defaults: Vec<system::defaults::DefaultsRequest>,
    dry_run: bool,
    yes: bool,
) -> Result<Option<jdx_err::Report>> {
    apply_defaults_with_report(defaults, dry_run, yes, true)
        .await
        .map(|(_, write_error)| write_error)
}

pub(crate) async fn apply_defaults_with_report(
    defaults: Vec<system::defaults::DefaultsRequest>,
    dry_run: bool,
    yes: bool,
    print_follow_up: bool,
) -> Result<(BootstrapApplyReport, Option<jdx_err::Report>)> {
    use crate::system::defaults::{self, DefaultsState};
    if defaults.is_empty() {
        return Ok(Default::default());
    }
    if !defaults::is_available() {
        // cross-platform config: [bootstrap.macos.defaults] is simply inert off-macOS
        debug!("defaults: skipping, {}", defaults::unavailable_reason());
        return Ok(Default::default());
    }
    let statuses = defaults::status(&defaults).await?;
    let targets: Vec<_> = statuses
        .iter()
        .filter(|s| s.state != DefaultsState::Set)
        .map(|s| s.request.clone())
        .collect();
    let set = statuses.len() - targets.len();
    if set > 0 {
        info!("defaults: {set} value(s) already set");
    }
    if targets.is_empty() {
        return Ok(Default::default());
    }
    let list = targets.iter().map(|r| r.to_string()).collect::<Vec<_>>();
    if !dry_run && crate::ui::prompt::should_ask(yes) {
        let msg = format!("defaults: write {}?", list.join(", "));
        if !crate::ui::prompt::confirm_or_fail(msg, "mise system install")? {
            info!("defaults: skipped");
            return Ok(Default::default());
        }
    }
    let unwritten = defaults::apply(&targets, dry_run).await?;
    let written: Vec<_> = targets
        .into_iter()
        .filter(|r| !unwritten.iter().any(|u| u.covers(r)))
        .collect();
    let list = written.iter().map(|r| r.to_string()).collect::<Vec<_>>();
    let hint = defaults::relaunch_hint(&written);
    if !dry_run && !written.is_empty() {
        match hint.as_deref().filter(|_| print_follow_up) {
            Some(hint) => info!("defaults: wrote {}; {hint}", list.join(", ")),
            None => info!("defaults: wrote {}", list.join(", ")),
        }
    }
    let report = BootstrapApplyReport {
        needs_follow_up: hint.is_some(),
        skipped_reason: None,
        follow_up: hint,
    };
    Ok((report, unwritten_error(&unwritten)))
}

fn unwritten_error(unwritten: &[system::defaults::UnwrittenDomain]) -> Option<jdx_err::Report> {
    let lines: Vec<_> = unwritten
        .iter()
        .map(|u| format!("{:#} (not written: {})", u.error, u.keys.join(", ")))
        .collect();
    (!lines.is_empty()).then(|| jdx_err::err!("{}", lines.join("\n")))
}

/// Join two failures that are reported together after the rest of a run.
pub(crate) fn join_errors(
    first: Option<jdx_err::Report>,
    second: Option<jdx_err::Report>,
) -> Option<jdx_err::Report> {
    match (first, second) {
        (Some(first), Some(second)) => Some(jdx_err::err!("{first:#}\n{second:#}")),
        (first, second) => first.or(second),
    }
}

/// Apply `[bootstrap.settings.macos.spotlight]`. Inert off-macOS.
pub(crate) fn apply_spotlight(config: &Config, dry_run: bool, yes: bool) -> Result<()> {
    use crate::system::spotlight;
    if !spotlight::is_declared(config) {
        return Ok(());
    }
    // off macOS the section is skipped, so roots that disagree do not matter
    if !spotlight::is_available() {
        debug!("spotlight: skipping, {}", spotlight::unavailable_reason());
        return Ok(());
    }
    let Some(indexing) = spotlight::indexing_from_config(config)? else {
        return Ok(());
    };
    spotlight::apply(indexing, dry_run, yes)?;
    Ok(())
}

/// Apply `[bootstrap.macos.login_items]`: add the declared apps that are not
/// login items and, with `exclusive`, remove the undeclared ones. Inert
/// off-macOS.
pub(crate) async fn apply_login_items(
    request: system::login_items::LoginItemsRequest,
    dry_run: bool,
    yes: bool,
) -> Result<BootstrapApplyReport> {
    use crate::system::login_items;
    if request.is_empty() {
        return Ok(BootstrapApplyReport::default());
    }
    if !login_items::is_available() {
        debug!(
            "login items: skipping, {}",
            login_items::unavailable_reason()
        );
        return Ok(BootstrapApplyReport::default());
    }
    let targets: Vec<_> = login_items::status(&request)
        .await?
        .into_iter()
        .filter(|s| s.state.needs_apply())
        .collect();
    if targets.is_empty() {
        info!("login items: already set");
        return Ok(BootstrapApplyReport::default());
    }
    let list = targets
        .iter()
        .map(|s| match s.state {
            login_items::LoginItemState::Undeclared => format!("remove {}", s.path.display()),
            _ => format!("add {}", s.path.display()),
        })
        .collect::<Vec<_>>();
    if !dry_run && crate::ui::prompt::should_ask(yes) {
        let msg = format!("login items: {}?", list.join(", "));
        if !crate::ui::prompt::confirm_or_fail(msg, "mise system install")? {
            info!("login items: skipped");
            return Ok(BootstrapApplyReport::default());
        }
    }
    let not_added = login_items::apply(&targets, dry_run).await?;
    if dry_run {
        return Ok(BootstrapApplyReport::default());
    }
    let list = targets
        .iter()
        .zip(list)
        .filter(|(s, _)| !not_added.contains(&s.path))
        .map(|(_, action)| action)
        .collect::<Vec<_>>();
    if !list.is_empty() {
        info!("login items: {}", list.join(", "));
    }
    for path in &not_added {
        warn!(
            "login items: macOS did not add {} to your Open at Login list. \
             If your organization manages it, it is still a login item, but \
             mise cannot see it and reports it as missing.",
            path.display()
        );
    }
    Ok(BootstrapApplyReport::default())
}

/// Apply `[bootstrap.user].login_shell` when it differs for `mise bootstrap`.
/// Inert off-Unix or when `chsh` is missing, which Termux does not need.
pub(crate) fn apply_login_shell(
    request: Option<system::login_shell::LoginShellRequest>,
    dry_run: bool,
    yes: bool,
) -> Result<()> {
    apply_login_shell_with_report(request, dry_run, yes, true).map(|_| ())
}

pub(crate) fn apply_login_shell_with_report(
    request: Option<system::login_shell::LoginShellRequest>,
    dry_run: bool,
    yes: bool,
    print_follow_up: bool,
) -> Result<BootstrapApplyReport> {
    use crate::system::login_shell::{self, LoginShellState};
    let Some(request) = request else {
        return Ok(BootstrapApplyReport::default());
    };
    if !login_shell::is_available() {
        let reason = login_shell::unavailable_reason();
        debug!("login_shell: skipping, {reason}");
        return Ok(BootstrapApplyReport {
            needs_follow_up: false,
            skipped_reason: Some(reason),
            follow_up: None,
        });
    }
    let status = login_shell::status(&request)?;
    let shell = status.resolved.clone().unwrap_or(request.shell.clone());
    if status.state == LoginShellState::Set {
        info!("login_shell: already set to {shell}");
        return Ok(BootstrapApplyReport::default());
    }
    let needs_follow_up = status.state != LoginShellState::Set;
    // an unresolved name skips the prompt so `apply` reports the error
    if !dry_run && crate::ui::prompt::should_ask(yes) && status.state != LoginShellState::Unresolved
    {
        let msg = login_shell::prompt(&shell);
        if !crate::ui::prompt::confirm_or_fail(msg, "mise system install")? {
            info!("login_shell: skipped");
            return Ok(BootstrapApplyReport::default());
        }
    }

    login_shell::apply(&request, dry_run)?;
    if !dry_run {
        if print_follow_up {
            info!("login_shell: set to {shell} - start a new login session for it to take effect");
        } else {
            info!("login_shell: set to {shell}");
        }
    }
    Ok(BootstrapApplyReport {
        needs_follow_up,
        skipped_reason: None,
        follow_up: None,
    })
}

/// Apply `[bootstrap.mise_shell_activate]` entries using dotfile edit blocks.
pub(crate) fn apply_shell_activation(
    config: &Config,
    requests: Vec<system::shell_activation::ShellActivationRequest>,
    dry_run: bool,
    yes: bool,
) -> Result<()> {
    if requests.is_empty() {
        return Ok(());
    }
    let edits = requests
        .into_iter()
        .map(|request| request.edit)
        .collect::<Vec<_>>();
    let opts = system::edits::ApplyOpts {
        part: "mise-shell-activate",
        dry_run,
        verbose: Settings::get().verbose,
        yes,
    };
    // shell activation blocks hold no `secret()` calls
    let secrets = system::secrets::SecretValues::default();
    system::edits::apply(config, &edits, &opts, &secrets, &mut vec![]).map(|_| ())
}

/// Apply `[bootstrap.repos]` entries that are missing or differ.
pub(crate) async fn apply_repos(
    repos: Vec<system::repos::RepoRequest>,
    dry_run: bool,
    yes: bool,
    skip_dirty: bool,
) -> Result<()> {
    mutate_repos(
        repos,
        dry_run,
        yes,
        skip_dirty,
        RepoMutation {
            prompt_verb: "apply",
            completed_verb: "applied",
            report_current_count: true,
            report_all_current: false,
        },
        |status| !status.state.is_current(),
        system::repos::apply_statuses,
    )
    .await
}

/// Update `[bootstrap.repos]` entries, including unpinned repos.
pub(crate) async fn update_repos(
    repos: Vec<system::repos::RepoRequest>,
    dry_run: bool,
    yes: bool,
    skip_dirty: bool,
) -> Result<()> {
    mutate_repos(
        repos,
        dry_run,
        yes,
        skip_dirty,
        RepoMutation {
            prompt_verb: "update",
            completed_verb: "updated",
            report_current_count: false,
            report_all_current: true,
        },
        |status| !status.state.is_current() || status.request.git_ref.is_none(),
        system::repos::update_statuses,
    )
    .await
}

struct RepoMutation {
    prompt_verb: &'static str,
    completed_verb: &'static str,
    report_current_count: bool,
    report_all_current: bool,
}

async fn mutate_repos(
    repos: Vec<system::repos::RepoRequest>,
    dry_run: bool,
    yes: bool,
    skip_dirty: bool,
    mutation: RepoMutation,
    is_target: impl Fn(&system::repos::RepoStatus) -> bool,
    mutate: impl FnOnce(&[system::repos::RepoStatus], bool) -> Result<Vec<std::path::PathBuf>>,
) -> Result<()> {
    use crate::system::repos;
    if repos.is_empty() {
        return Ok(());
    }
    let mut statuses = repos::status(&repos).await?;
    let mut skipped_dirty = false;
    if skip_dirty {
        statuses.retain(|status| {
            if matches!(status.state, system::repos::RepoState::Dirty) {
                warn!("repos: {} has local changes, skipping", status.request);
                skipped_dirty = true;
                false
            } else {
                true
            }
        });
    }
    repos::preflight_statuses(&statuses)?;
    let eligible = statuses.len();
    let targets: Vec<_> = statuses.into_iter().filter(is_target).collect();
    let current = eligible - targets.len();
    if mutation.report_current_count && current > 0 {
        info!("repos: {current} repo(s) already current");
    }
    if targets.is_empty() {
        if mutation.report_all_current && !skipped_dirty {
            info!("repos: all repo(s) already current");
        }
        return Ok(());
    }
    let list = targets
        .iter()
        .map(|s| s.request.to_string())
        .collect::<Vec<_>>();
    if !dry_run && crate::ui::prompt::should_ask(yes) {
        let msg = format!("repos: {} {}?", mutation.prompt_verb, list.join(", "));
        if !crate::ui::prompt::confirm_or_fail(msg, "mise system install")? {
            info!("repos: skipped");
            return Ok(());
        }
    }
    let skipped = mutate(&targets, dry_run)?;
    let done = targets
        .iter()
        .filter(|s| !skipped.contains(&s.request.path))
        .map(|s| s.request.to_string())
        .collect::<Vec<_>>();
    if !dry_run && !done.is_empty() {
        info!("repos: {} {}", mutation.completed_verb, done.join(", "));
    }
    Ok(())
}

/// The entries of `list` that were applied: those a timed-out `restart_when`
/// check did not leave as they were. `None` when there are none.
fn applied_list(list: Vec<String>, outcome: &system::restart_gate::Outcome) -> Option<String> {
    let applied = list
        .into_iter()
        .filter(|entry| !outcome.held.contains(entry))
        .collect::<Vec<_>>();
    (!applied.is_empty()).then(|| applied.join(", "))
}

/// Apply `[bootstrap.macos.launchd.agents]` entries that are missing, changed,
/// or not loaded. Inert off-macOS.
pub(crate) async fn apply_launchd(
    agents: Vec<system::launchd::LaunchdRequest>,
    dry_run: bool,
    yes: bool,
) -> Result<()> {
    apply_launchd_with_report(agents, dry_run, yes)
        .await
        .map(|_| ())
}

pub(crate) async fn apply_launchd_with_report(
    agents: Vec<system::launchd::LaunchdRequest>,
    dry_run: bool,
    yes: bool,
) -> Result<BootstrapApplyReport> {
    use crate::system::launchd::{self, LaunchdState};
    if agents.is_empty() {
        return Ok(BootstrapApplyReport::default());
    }
    if !launchd::is_available() {
        let reason = launchd::unavailable_reason();
        debug!("launchd: skipping, {reason}");
        return Ok(BootstrapApplyReport {
            needs_follow_up: false,
            skipped_reason: Some(reason),
            follow_up: None,
        });
    }
    let statuses = launchd::status(&agents).await?;
    let targets: Vec<_> = statuses
        .iter()
        .filter(|s| s.state != LaunchdState::Loaded)
        .map(|s| s.request.clone())
        .collect();
    let loaded = statuses.len() - targets.len();
    if loaded > 0 {
        info!("launchd: {loaded} agent(s) already loaded");
    }
    if targets.is_empty() {
        return Ok(BootstrapApplyReport::default());
    }
    let list = targets.iter().map(|r| r.to_string()).collect::<Vec<_>>();
    if !dry_run && crate::ui::prompt::should_ask(yes) {
        let msg = format!("launchd: install/load {}?", list.join(", "));
        if !crate::ui::prompt::confirm_or_fail(msg, "mise system install")? {
            info!("launchd: skipped");
            return Ok(BootstrapApplyReport::default());
        }
    }
    let outcome = launchd::apply(&targets, dry_run).await?;
    if !dry_run && let Some(list) = applied_list(list, &outcome) {
        info!("launchd: installed/loaded {list}");
    }
    Ok(BootstrapApplyReport {
        needs_follow_up: false,
        skipped_reason: None,
        follow_up: None,
    })
}

/// Apply `[bootstrap.macos.launchd.daemons]` entries that are missing,
/// changed, or not loaded, leaving those that wait for a `requires_paths`
/// entry. Inert off-macOS. `accounts` and `allow_pending_accounts` decide
/// whether a daemon's `user` and `group` may be ones this run creates.
pub(crate) async fn apply_launchd_daemons_with_report(
    daemons: Vec<system::launchd_daemons::LaunchdDaemonRequest>,
    accounts: Option<&system::accounts::AccountRequests>,
    allow_pending_accounts: bool,
    dry_run: bool,
    yes: bool,
) -> Result<BootstrapApplyReport> {
    use crate::system::launchd;
    use crate::system::launchd_daemons::{self, LaunchdDaemonState};
    if daemons.is_empty() {
        return Ok(BootstrapApplyReport::default());
    }
    if !launchd::is_available() {
        let reason = launchd::unavailable_reason();
        debug!("launchd: skipping daemons, {reason}");
        return Ok(BootstrapApplyReport {
            needs_follow_up: false,
            follow_up: None,
            skipped_reason: Some(reason),
        });
    }
    launchd_daemons::validate_principals(&daemons, accounts, allow_pending_accounts)?;
    let statuses = launchd_daemons::status(&daemons).await?;
    let mut loaded = 0;
    let mut targets = vec![];
    for status in statuses {
        match &status.state {
            LaunchdDaemonState::Loaded => loaded += 1,
            LaunchdDaemonState::Waiting(path) => info!(
                "launchd: daemon {} waits for {}",
                status.request,
                path.display()
            ),
            _ => targets.push(status),
        }
    }
    if loaded > 0 {
        info!("launchd: {loaded} daemon(s) already loaded");
    }
    if targets.is_empty() {
        return Ok(BootstrapApplyReport::default());
    }
    let list = targets
        .iter()
        .map(|s| s.request.to_string())
        .collect::<Vec<_>>();
    if !dry_run && crate::ui::prompt::should_ask(yes) {
        let msg = format!("launchd: install/load daemons {}?", list.join(", "));
        if !crate::ui::prompt::confirm_or_fail(msg, "mise system install")? {
            info!("launchd: skipped");
            return Ok(BootstrapApplyReport::default());
        }
    }
    let outcome = launchd_daemons::apply(targets, dry_run).await?;
    if !dry_run && let Some(list) = applied_list(list, &outcome) {
        info!("launchd: installed/loaded daemons {list}");
    }
    Ok(BootstrapApplyReport::default())
}

/// Apply `[bootstrap.linux.systemd.units]` entries that are missing, changed,
/// or inactive. Inert off-Linux.
pub(crate) async fn apply_systemd(
    units: Vec<system::systemd::SystemdRequest>,
    dry_run: bool,
    yes: bool,
) -> Result<()> {
    apply_systemd_with_report(units, dry_run, yes)
        .await
        .map(|_| ())
}

pub(crate) async fn apply_systemd_with_report(
    units: Vec<system::systemd::SystemdRequest>,
    dry_run: bool,
    yes: bool,
) -> Result<BootstrapApplyReport> {
    use crate::system::systemd;
    if units.is_empty() {
        return Ok(BootstrapApplyReport::default());
    }
    if !systemd::is_available() {
        let reason = systemd::unavailable_reason();
        debug!("systemd: skipping, {reason}");
        return Ok(BootstrapApplyReport {
            needs_follow_up: false,
            skipped_reason: Some(reason),
            follow_up: None,
        });
    }
    let statuses = systemd::status(&units).await?;
    let targets: Vec<_> = statuses
        .iter()
        .filter(|s| !s.is_desired())
        .map(|s| s.request.clone())
        .collect();
    let applied = statuses.len() - targets.len();
    if applied > 0 {
        info!("systemd: {applied} unit(s) already applied");
    }
    if targets.is_empty() {
        return Ok(BootstrapApplyReport::default());
    }
    let list = targets.iter().map(|r| r.to_string()).collect::<Vec<_>>();
    if !dry_run && crate::ui::prompt::should_ask(yes) {
        let msg = format!("systemd: apply {}?", list.join(", "));
        if !crate::ui::prompt::confirm_or_fail(msg, "mise system install")? {
            info!("systemd: skipped");
            return Ok(BootstrapApplyReport::default());
        }
    }
    let outcome = systemd::apply(&targets, dry_run).await?;
    if !dry_run && let Some(list) = applied_list(list, &outcome) {
        info!("systemd: applied {list}");
    }
    Ok(BootstrapApplyReport {
        needs_follow_up: false,
        skipped_reason: None,
        follow_up: None,
    })
}
