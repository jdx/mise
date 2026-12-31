use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use crate::args::{BackendArg, ToolArg};
use crate::config::tracking::Tracker;
use crate::config::{Config, ReadProblem, Settings};
use crate::file::display_path;
use crate::hooks::{self, Hooks, UninstalledToolInfo};
use crate::install_leftovers::{self, Leftovers, Removal};
use crate::runtime_symlinks;
use crate::tool_uninstall_hooks;
use crate::toolset::{
    NeededVersions, PrunableTools, PruneScope, RunningProcess, ToolVersion, keep_runtimes_of_kept,
    needed_key, prunable_tools_with_sources,
};
use crate::ui::install_progress::removal_progress;
use crate::ui::multi_progress_report::MultiProgressReport;
use crate::ui::progress_report::ProgressIcon;
use crate::ui::prompt::{self, Confirmation};
use crate::{backend::Backend, config, exit};
use console::style;
use jdx_err::Result;

use super::trust::Trust;

/// Delete tool versions that nothing uses
///
/// mise records each config file it loads (in ~/.local/state/mise/tracked-configs)
/// and each tool stub it runs (in ~/.local/state/mise/tracked-stubs). `mise prune`
/// deletes installed versions that none of them selects. A config that requests
/// `node = "20"` keeps only the 20.x version it resolves to. Versions installed
/// only for `mise exec <TOOL>@<VERSION>` or through `MISE_<TOOL>_VERSION` are
/// deleted. Versions that a running process was started from are kept, so a
/// long-running program keeps its files.
///
/// It also deletes partial installations in your installs directory: what an install
/// or uninstall that did not finish left behind, for example because a program in it
/// was still running. Only directories that mise marked as unfinished are deleted, and
/// they stay when `always_keep_install` is set.
///
/// It also forgets tracked, trusted, and ignored config files that no longer
/// exist; without it, mise forgets a missing tracked file a week after its last
/// use, and one unused for `prune.forget_unused_after`. Pass `--tools` or `--configs` to do only one of the two. List the
/// versions it would delete with `mise ls --prunable`.
///
/// Versions in the system installs directory (see `mise install --system`) are
/// left alone unless you pass `--system`, which prunes that directory instead of
/// your own. mise only knows the config files your user has loaded, so preview
/// with `--dry-run` first: another user's project may need a version that none
/// of them names.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        r###"mise prune --dry-run
mise node@20.0.0 is prunable: node is required at 20.19.5 by ~/src/app/mise.toml
mise node@20.0.0 [dryrun]  remove ~/.local/share/mise/installs/node/20.0.0, ~/.cache/mise/node/20.0.0"###,
        help = "Preview what would be deleted and why"
    ),
    example("mise prune --tools node", help = "Delete unused node versions only"),
    example(
        "mise prune --system --dry-run",
        help = "Preview unused versions in the system installs directory"
    )
)]
pub(crate) struct Prune {
    /// Prune only these tools
    #[usage()]
    pub installed_tool: Option<Vec<ToolArg>>,

    /// Show what would change without changing anything
    #[usage(long, short = 'n')]
    pub dry_run: bool,

    /// Only forget tracked, trusted, and ignored config files that no longer exist
    #[usage(long, conflicts = ["system"])]
    pub configs: bool,

    /// Like --dry-run, but exit with code 1 if tool versions or partial installations would be deleted
    ///
    /// Use it in scripts that check whether tools need pruning. Config files that no
    /// longer exist do not change the exit code.
    #[usage(long)]
    pub dry_run_code: bool,

    /// Placeholder for future monorepo pruning; `mise prune --monorepo` is not implemented yet.
    #[usage(long, hide = true, verbatim_doc_comment)]
    pub monorepo: bool,

    /// Delete unused versions from the system installs directory instead of your own
    ///
    /// A version is kept when a config file your user has loaded, such as the
    /// system config, still selects it, or when a process you can inspect runs
    /// from it. Config files of other users are not known. mise uses `sudo`
    /// when it cannot write to the directory. Implies `--tools`.
    #[usage(long)]
    pub system: bool,

    /// Only delete unused tool versions
    #[usage(long)]
    pub tools: bool,
}

impl Prune {
    pub(super) fn is_dry_run(&self) -> bool {
        self.dry_run || self.dry_run_code
    }

    pub(crate) async fn run(self) -> Result<()> {
        if self.monorepo {
            jdx_err::bail!("--monorepo is not supported by mise prune yet");
        }
        // Prune inspects the project it runs in from whatever environment it was
        // started in, including when it rebuilds shims afterwards; none of that is
        // a use of the project, so it must not replace the project's snapshots.
        let _suspended = crate::install_layout::snapshots::suspend();
        let _preview = self
            .is_dry_run()
            .then(crate::config::tracked_needs::preview);
        let mut config = Config::get().await?;
        let tools_only = self.tools || self.system;
        if self.configs || !tools_only {
            self.prune_configs()?;
        }
        if tools_only || !self.configs {
            let backends = self
                .installed_tool
                .as_ref()
                .map(|it| it.iter().map(|ta| ta.ba.as_ref()).collect());
            let tools: Vec<&BackendArg> = backends.unwrap_or_default();
            let scope = if self.system {
                PruneScope::System
            } else {
                PruneScope::User
            };
            let PrunableTools {
                mut to_delete,
                needed,
                running,
                remembered,
            } = scan_prunable(&config, tools.clone(), scope).await?;
            keep_unremovable(&mut to_delete);
            explain_remembered(&remembered);
            explain_running(&running);
            // Partial ones in the system installs directory can belong to other users.
            let leftovers = if self.system {
                Leftovers::default()
            } else {
                install_leftovers::find(&tools)?
            };
            for (path, processes) in &leftovers.running {
                info!(
                    "{} is kept: still running as {}",
                    display_path(path),
                    held_by(processes)
                );
            }
            let has_work = !to_delete.is_empty() || !leftovers.found.is_empty();
            if self.system && has_work {
                warn!(
                    "mise only knows the config files your user has loaded; other users must reinstall a removed version they still use"
                );
            }
            let explain = self.is_dry_run().then_some(&needed);
            // The shim directory to rebuild follows the installs directory the
            // removed versions were in.
            let removed_paths = delete(
                &config,
                self.is_dry_run(),
                to_delete,
                explain,
                UnavailableConfirmation::Error,
            )
            .await?;
            let leftovers_removed = remove_leftovers(&leftovers, self.is_dry_run());
            if self.dry_run_code && has_work {
                return Err(exit::request(1));
            }
            if self.is_dry_run() {
                return leftovers_removed;
            }
            config = Config::reset().await?;
            let ts = config.get_toolset().await?;
            config::rebuild_shims_and_runtime_symlinks_after_removal(&config, ts, &removed_paths)
                .await?;
            // Said last, so what could be removed has its links and shims rebuilt.
            leftovers_removed?;
        }
        Ok(())
    }

    fn prune_configs(&self) -> Result<()> {
        if self.is_dry_run() {
            info!("pruned configuration links {}", style("[dryrun]").bold());
        } else {
            Tracker::clean()?;
            Trust::clean()?;
            crate::install_layout::snapshots::clean()?;
            info!("pruned configuration links");
        }
        Ok(())
    }
}

/// Prune every unused version of `tools`, plus the unused ones among `versions`.
///
/// A version in `versions` is one the caller was asked to remove by name, so its
/// siblings are none of its business: they stay even when nothing uses them. When
/// such a version is kept because something still needs it, say what, since
/// otherwise the command that was asked to remove it appears to do nothing.
pub(super) async fn prune_scoped(
    config: &Arc<Config>,
    tools: Vec<&BackendArg>,
    versions: Vec<ToolVersion>,
    dry_run: bool,
) -> Result<()> {
    let _suspended = crate::install_layout::snapshots::suspend();
    let scanned = tools
        .iter()
        .copied()
        .chain(versions.iter().map(|tv| tv.ba()))
        .collect::<Vec<_>>();
    let PrunableTools {
        mut to_delete,
        mut needed,
        running,
        remembered,
    } = scan_prunable(config, scanned, PruneScope::User).await?;
    let selected = versions.iter().map(needed_key).collect::<BTreeSet<_>>();
    let mut left_out = vec![];
    to_delete.retain(|(_, tv)| {
        let asked = tools.contains(&tv.ba()) || selected.contains(&needed_key(tv));
        if !asked {
            left_out.push(tv.clone());
        }
        asked
    });
    keep_runtimes_of_kept(&left_out, &mut to_delete)?;
    keep_unremovable(&mut to_delete);
    // These only matter for what this call could have removed.
    let asked = |tv: &ToolVersion| tools.contains(&tv.ba()) || selected.contains(&needed_key(tv));
    let running = running
        .into_iter()
        .filter(|(tv, _)| asked(tv))
        .collect::<Vec<_>>();
    let remembered = remembered
        .into_iter()
        .filter(|(tv, _)| asked(tv))
        .collect::<Vec<_>>();
    for (tv, _) in &remembered {
        needed.remove(&needed_key(tv));
    }
    explain_remembered(&remembered);
    explain_kept(&versions, &needed);
    explain_running(&running);
    delete(
        config,
        dry_run,
        to_delete,
        None,
        UnavailableConfirmation::Decline,
    )
    .await?;
    Ok(())
}

/// Say which of the versions that were asked for stay, and what needs them.
fn explain_kept(versions: &[ToolVersion], needed: &NeededVersions) {
    for tv in versions {
        if let Some(sources) = needed.get(&needed_key(tv)) {
            let sources = sources.iter().map(display_path).collect::<Vec<_>>();
            info!("{} is kept: required by {}", tv.style(), sources.join(", "));
        }
    }
}

/// Find the prunable versions behind a progress line, since resolving every
/// tracked config can take a while and nothing else is on screen yet.
async fn scan_prunable(
    config: &Arc<Config>,
    tools: Vec<&BackendArg>,
    scope: PruneScope,
) -> Result<PrunableTools> {
    let pr = MultiProgressReport::get().add("scanning tracked configs");
    let result = prunable_tools_with_sources(config, tools, scope, Some(pr.as_ref())).await;
    match &result {
        Ok(_) => pr.finish(),
        Err(_) => pr.finish_with_icon(String::new(), ProgressIcon::Error),
    }
    result
}

/// Drop what this build can't remove, once the caller has narrowed the list
/// to what it asked for and before the dry run, its exit code and the
/// confirmations see it. Without the Nix backend that is every Nix install.
fn keep_unremovable(to_delete: &mut Vec<(Arc<dyn Backend>, ToolVersion)>) {
    #[cfg(all(nix_platform, not(nix_store)))]
    for tv in crate::toolset::keep_nix_installs(to_delete) {
        warn!(
            "keeping {}: removing it requires mise's Nix backend (Linux or macOS, built with the `nix` feature)",
            tv.style()
        );
    }
    #[cfg(not(all(nix_platform, not(nix_store))))]
    let _ = to_delete;
}

/// Confirms and deletes partial installations. One that cannot be deleted, for example
/// because it is in use, does not keep the others.
fn remove_leftovers(leftovers: &Leftovers, dry_run: bool) -> Result<()> {
    const WHAT: &str = "an install or uninstall that did not finish";
    let mut failed = 0;
    for leftover in &leftovers.found {
        let path = display_path(&leftover.path);
        if dry_run {
            info!("{} remove {path}: {WHAT}", style("[dryrun]").bold());
            continue;
        }
        if !Settings::get().yes {
            match prompt::confirm_with_all(format!("remove {path} ({WHAT}) ?"))? {
                Confirmation::Yes => {}
                Confirmation::No | Confirmation::Unanswered => continue,
                Confirmation::Unavailable => jdx_err::bail!(CONFIRMATION_UNAVAILABLE),
            }
        }
        match install_leftovers::remove(leftover) {
            Ok(Removal::Removed) => info!("removed {path}: {WHAT}"),
            Ok(Removal::Taken) => info!("{path} is kept: it is being installed"),
            Ok(Removal::Running(processes)) => {
                info!("{path} is kept: still running as {}", held_by(&processes));
            }
            Ok(Removal::Unknown) => {
                warn!("{path} is kept: some of your running processes are hidden from mise");
            }
            Err(err) => {
                warn!("{err:#}");
                failed += 1;
            }
        }
    }
    if failed > 0 {
        jdx_err::bail!("failed to remove {failed} partial installation(s)");
    }
    Ok(())
}

const CONFIRMATION_UNAVAILABLE: &str = "mise prune requires confirmation but there was nobody to ask; pass --yes to prune non-interactively";

/// How a caller wants to handle a confirmation prompt that nobody can answer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum UnavailableConfirmation {
    Error,
    Decline,
}

/// Confirms and removes the supplied versions according to the caller's prompt policy.
async fn delete(
    config: &Arc<Config>,
    dry_run: bool,
    to_delete: Vec<(Arc<dyn Backend>, ToolVersion)>,
    explain: Option<&NeededVersions>,
    unavailable: UnavailableConfirmation,
) -> Result<Vec<PathBuf>> {
    let mpr = MultiProgressReport::get();
    if dry_run {
        let uninstalling = to_delete
            .iter()
            .map(|(_, tv)| UninstalledToolInfo::from(tv))
            .collect::<Vec<_>>();
        hooks::run_uninstall_hooks(config, Hooks::Preuninstall, &uninstalling, true).await;
        for (p, tv) in to_delete {
            if let Some(needed) = explain {
                explain_removal(&tv, needed);
            }
            let prefix = format!("{} {} ", tv.style(), style("[dryrun]").bold());
            let pr = mpr.add(&prefix);
            tool_uninstall_hooks::uninstall_version(&p, config, &tv, pr.as_ref(), true).await?;
            pr.finish();
        }
        hooks::run_uninstall_hooks(config, Hooks::Postuninstall, &uninstalling, true).await;
        return Ok(vec![]);
    }

    // Ask about everything first, then remove. A prompt in the middle of a
    // live region has to pause it, and the answers are the same either way.
    let mut confirmed = Vec::with_capacity(to_delete.len());
    let mut declined = vec![];
    for (p, tv) in to_delete {
        if let Some(needed) = explain {
            explain_removal(&tv, needed);
        }
        if Settings::get().yes {
            confirmed.push((p, tv));
            continue;
        }
        match prompt::confirm_with_all(format!("remove {} ?", tv))? {
            Confirmation::Yes => confirmed.push((p, tv)),
            Confirmation::No | Confirmation::Unanswered => declined.push(tv),
            Confirmation::Unavailable if unavailable == UnavailableConfirmation::Decline => {
                // No command for this version alone: its name and version may stand for
                // several installs, and an unused tool may still run on it.
                info!(
                    "{} is kept: nobody was there to confirm its removal. `mise prune --tools` removes all versions that nothing uses; add `--yes` if nobody can confirm that either",
                    tv.style()
                );
                declined.push(tv)
            }
            Confirmation::Unavailable => jdx_err::bail!(CONFIRMATION_UNAVAILABLE),
        }
    }

    keep_runtimes_of_kept(&declined, &mut confirmed)?;
    // Environments and gems go before the Pythons and Rubies they run on, so a
    // removal that fails part way does not leave one without its interpreter.
    confirmed.sort_by_key(|(_, tv)| !crate::toolset::runs_on_another_tool(tv));

    for (backend, tv) in &confirmed {
        backend.check_install_resources(tv)?;
    }
    let uninstalling = confirmed
        .iter()
        .map(|(_, tv)| UninstalledToolInfo::from(tv))
        .collect::<Vec<_>>();
    hooks::run_uninstall_hooks(config, Hooks::Preuninstall, &uninstalling, false).await;

    let mut removed = Vec::with_capacity(confirmed.len());
    let mut uninstalled = Vec::with_capacity(confirmed.len());
    let mut failure = None;
    let mut progress = removal_progress(
        &mpr,
        confirmed
            .iter()
            .map(|(_, tv)| (removal_key(tv), tv.style())),
    );
    for ((p, tv), info) in confirmed.into_iter().zip(uninstalling) {
        let tool = progress
            .as_ref()
            .and_then(|progress| progress.start_tool(&removal_key(&tv)));
        let pr = match &tool {
            Some(tool) => tool.reporter(),
            None => mpr.add(&tv.style()),
        };
        // Checked before removal: the helper may remove the tool directory too.
        let removed_with_sudo = crate::tool_purgatory::needs_sudo_to_remove(&tv.install_path());
        let result =
            tool_uninstall_hooks::uninstall_version(&p, config, &tv, pr.as_ref(), false).await;
        if let Some(tool) = &tool {
            tool.complete(result.as_ref().err().map(|e| e.to_string()).as_deref());
        }
        if let Err(err) = result {
            failure = Some(err);
            if info.is_removed() {
                uninstalled.push(info);
            }
            break;
        }
        uninstalled.push(info);
        removed.push(tv.install_path());
        if let Err(err) = crate::tool_purgatory::forget_path(&tv.install_path()) {
            warn!("failed to clear tool purgatory entry: {err:#}");
        }
        // In a root-owned system installs directory the privileged helper has
        // already dropped the links the removal left dangling, and this user
        // cannot. The system links are rebuilt after the loop.
        if !removed_with_sudo && let Err(err) = runtime_symlinks::remove_missing_symlinks(p) {
            failure = Some(err);
            break;
        }
        if tool.is_none() {
            pr.finish();
        }
    }
    if let Some(progress) = progress.as_mut() {
        progress.finish(vec![]);
    }
    // Runs for what was removed even when a later removal failed.
    hooks::run_uninstall_hooks(config, Hooks::Postuninstall, &uninstalled, false).await;
    if let Some(err) = failure {
        return Err(err);
    }
    Ok(removed)
}

/// The session key for a version being removed: the same `short@version`
/// shape the install scheduler uses.
pub(crate) fn removal_key(tv: &ToolVersion) -> String {
    match crate::install_layout::resolver::dir_name_of(&tv.install_path()) {
        // Variants of one version are separate rows.
        Some(dir) => format!("{}@{}#{dir}", tv.ba().short, tv.version),
        None => format!("{}@{}", tv.ba().short, tv.version),
    }
}

/// Say which versions are kept for a config that does not say now that it needs them.
fn explain_remembered(remembered: &[(ToolVersion, BTreeMap<PathBuf, ReadProblem>)]) {
    for (tv, sources) in remembered {
        let sources = sources
            .iter()
            .map(|(path, problem)| format!("{} ({problem})", display_path(path)))
            .collect::<Vec<_>>();
        info!(
            "{} is kept: needed before by {}",
            tv.style(),
            sources.join(", ")
        );
    }
}

/// Say which versions are kept because processes are still running from them.
/// Nothing tracked needs these, so without this a version left behind after a
/// prune would look like a mistake.
fn explain_running(running: &[(ToolVersion, Vec<RunningProcess>)]) {
    for (tv, processes) in running {
        info!(
            "{} is kept: still running as {}",
            tv.style(),
            held_by(processes)
        );
    }
}

/// The first few of `processes`, and how many more there are.
fn held_by(processes: &[RunningProcess]) -> String {
    const SHOWN: usize = 3;
    let mut held_by = processes
        .iter()
        .take(SHOWN)
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    if processes.len() > SHOWN {
        held_by.push_str(&format!(" and {} more", processes.len() - SHOWN));
    }
    held_by
}

/// Say why `tv` is up for removal.
///
/// Pruning decides by absence — a version goes because nothing among the
/// tracked configs and stubs resolved to it — so there is no file to point at
/// as the cause, and the output leaves the user nothing to check against.
/// Report the other side instead: the versions of the same tool that were kept
/// and the files that kept them. An empty list is itself the answer, and the
/// common one: nothing tracked mentions this tool at all.
fn explain_removal(tv: &ToolVersion, needed: &NeededVersions) {
    let short = &tv.ba().short;
    // `needed` is a HashMap; collect into a BTreeMap so the order is stable.
    let layout_dir = crate::install_layout::resolver::dir_name_of(&tv.install_path());
    let kept: BTreeMap<String, &BTreeSet<PathBuf>> = needed
        .iter()
        .filter_map(|((s, name), sources)| {
            if s.is_empty() {
                // An identity-layout key: the same tool when its receipt says so.
                if layout_dir.as_deref() == Some(name) {
                    return None;
                }
                crate::install_layout::resolver::sibling_version(tv, name)
                    .map(|version| (version, sources))
            } else {
                (s == short).then(|| (name.clone(), sources))
            }
        })
        .collect();
    // Match the short form the progress line below uses, not the fully
    // qualified `backend:name@version` that `Display` renders.
    let style = tv.style();
    if kept.is_empty() {
        info!("{style} is prunable: no tracked config or tool stub requires {short}");
        return;
    }
    let kept = kept
        .into_iter()
        .map(|(version, sources)| {
            let sources = sources.iter().map(display_path).collect::<Vec<_>>();
            format!("{version} by {}", sources.join(", "))
        })
        .collect::<Vec<_>>();
    info!(
        "{style} is prunable: {short} is required at {}",
        kept.join("; ")
    );
}
