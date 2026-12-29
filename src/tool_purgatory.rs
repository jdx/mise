use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jdx_err::{Result, WrapErr, bail};
use serde::{Deserialize, Serialize};

use crate::args::BackendArg;
use crate::config::{Config, Settings, SettingsExt};
use crate::file::display_path;
use crate::hooks::{self, Hooks, UninstalledToolInfo};
use crate::toolset::{ResolveOptions, ToolVersion, ToolsetBuilder};
use crate::ui::multi_progress_report::MultiProgressReport;

const STATE_SCHEMA_VERSION: u8 = 1;

/// How long a due receipt waits before it is evaluated again after pruning
/// kept it. Deciding whether a version is still in use loads every tracked
/// config and scans installed versions, which is far too slow to repeat on
/// every command while a tracked config keeps referencing the version.
const RECHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// How long an invocation that cannot see all processes waits before it checks again
/// whether to warn about that.
const HIDDEN_CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Deserialize, Serialize)]
struct PurgatoryState {
    schema_version: u8,
    entries: BTreeMap<String, PurgatoryEntry>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct PurgatoryEntry {
    install_path: PathBuf,
    display: String,
    remove_after: u64,
    /// The tool directory with the links to it, for an identity-layout installation, whose
    /// path does not say it. A receipt an older mise wrote has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    installs_dir: Option<PathBuf>,
}

impl PurgatoryEntry {
    /// The directory of the tool it belongs to, in the user's or the system installs
    /// directory, if known.
    fn tool_installs_dir(&self) -> Option<PathBuf> {
        tool_installs_dir(&self.install_path).or_else(|| {
            self.installs_dir.clone().filter(|dir| {
                installs_roots()
                    .iter()
                    .any(|root| dir.parent() == Some(root))
            })
        })
    }
}

impl PurgatoryState {
    fn empty() -> Self {
        Self {
            schema_version: STATE_SCHEMA_VERSION,
            entries: BTreeMap::new(),
        }
    }

    /// The entries to look at now. Without its installs directory, for example in a
    /// container that shares only the state directory, nothing is known about a version.
    fn due(&self, now: u64) -> impl Iterator<Item = (&String, &PurgatoryEntry)> {
        self.entries
            .iter()
            .filter(move |(_, entry)| entry.remove_after <= now)
            .filter(|(_, entry)| !installs_root_is_missing(&entry.install_path))
    }

    fn has_due(&self, now: u64) -> bool {
        self.due(now).next().is_some()
    }

    /// Applies the outcome of a pruning pass. Entries that changed since the
    /// pass read them (for example, a newer upgrade rescheduled the same path)
    /// are left alone so the newer receipt wins.
    fn apply_prune_outcome(
        &mut self,
        removed: Vec<(String, PurgatoryEntry)>,
        kept: Vec<(String, PurgatoryEntry)>,
        recheck_after: u64,
    ) {
        for (key, entry) in removed {
            if self.entries.get(&key) == Some(&entry) {
                self.entries.remove(&key);
            }
        }
        for (key, entry) in kept {
            if let Some(current) = self.entries.get_mut(&key)
                && *current == entry
            {
                current.remove_after = recheck_after;
            }
        }
    }
}

fn state_path() -> &'static Path {
    &crate::dirs::TOOL_PURGATORY
}

fn now_epoch_seconds() -> Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .wrap_err("system clock is before the Unix epoch")?
        .as_secs())
}

fn entry_key(path: &Path) -> String {
    crate::hash::hash_sha256_to_str(&path.to_string_lossy())
}

fn load_state() -> Result<PurgatoryState> {
    let path = state_path();
    if !path.exists() {
        return Ok(PurgatoryState::empty());
    }
    let state: PurgatoryState = serde_json::from_str(&crate::file::read_to_string(path)?)
        .wrap_err_with(|| format!("failed to read tool purgatory state {}", display_path(path)))?;
    if state.schema_version != STATE_SCHEMA_VERSION {
        bail!(
            "unsupported tool purgatory state version {} in {}",
            state.schema_version,
            display_path(path)
        );
    }
    Ok(state)
}

fn save_state(state: &PurgatoryState) -> Result<()> {
    let path = state_path();
    if state.entries.is_empty() {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        return Ok(());
    }
    crate::file::create_dir_all(path.parent().expect("tool purgatory state parent"))?;
    let mut contents = serde_json::to_vec_pretty(state)?;
    contents.push(b'\n');
    crate::file::write_atomic(path, contents)
}

pub fn scheduled_removals() -> Result<BTreeMap<PathBuf, u64>> {
    if !state_path().exists() {
        return Ok(BTreeMap::new());
    }
    let _lock = crate::lock_file::get(state_path(), false)?;
    Ok(load_state()?
        .entries
        .into_values()
        .map(|entry| (entry.install_path, entry.remove_after))
        .collect())
}

pub fn schedule(tv: &ToolVersion, after: Duration) -> Result<()> {
    let _lock = crate::lock_file::get(state_path(), false)?;
    let mut state = load_state()?;
    let install_path = tv.install_path();
    let installs_dir = crate::install_layout::resolver::is_primary_install(&install_path)
        .then(|| tv.ba().installs_path().to_path_buf());
    state.entries.insert(
        entry_key(&install_path),
        PurgatoryEntry {
            install_path,
            display: tv.to_string(),
            remove_after: now_epoch_seconds()?.saturating_add(after.as_secs()),
            installs_dir,
        },
    );
    save_state(&state)
}

/// Whether removing the installation at `install_path` needs sudo, as one in a
/// root-owned system installs directory does for a normal user.
pub fn needs_sudo_to_remove(install_path: &Path) -> bool {
    #[cfg(unix)]
    {
        install_path
            .parent()
            .is_some_and(crate::system_install::needs_elevation)
    }
    #[cfg(not(unix))]
    {
        let _ = install_path;
        false
    }
}

/// Whether pruning the installation at `install_path` needs sudo: to remove it,
/// or to rebuild the system shims that removing a system version changes, which
/// can be root-owned when the installs directory is not.
pub fn needs_sudo_to_prune(install_path: &Path) -> bool {
    #[cfg(unix)]
    {
        needs_sudo_to_remove(install_path)
            || (crate::env::install_path_category(install_path)
                == crate::env::InstallPathCategory::System
                && crate::system_install::needs_elevation(&crate::dirs::system_shims()))
    }
    #[cfg(not(unix))]
    {
        needs_sudo_to_remove(install_path)
    }
}

pub fn forget_path(path: &Path) -> Result<()> {
    if !state_path().exists() {
        return Ok(());
    }
    let _lock = crate::lock_file::get(state_path(), false)?;
    let mut state = load_state()?;
    state.entries.remove(&entry_key(path));
    save_state(&state)
}

/// Deferred pruning runs inside whatever command came next, which must not wait on the
/// network for it. It only concerns installed versions, so it never needs to know which
/// versions are available.
fn offline_resolve_options() -> ResolveOptions {
    ResolveOptions {
        offline: true,
        ..Default::default()
    }
}

pub async fn auto_prune() -> Result<()> {
    if !state_path().exists() {
        return Ok(());
    }
    // This runs on nearly every command, so check for due receipts without
    // taking either lock. Saves are atomic renames, so an unlocked read sees
    // a complete state. A failed read falls through to the locked path.
    let now = now_epoch_seconds()?;
    let due = load_state().map(|state| state.has_due(now));
    if matches!(due, Ok(false)) {
        return Ok(());
    }
    let hidden = due.is_ok() && crate::toolset::hides_processes();
    // Config resolution below may execute trusted templates. If one of those
    // templates invokes mise, the child reaches auto-prune before the parent
    // has removed the due receipt. Serialize the whole cleanup separately
    // from the short state-file lock so nested and concurrent invocations can
    // skip it without blocking commands that legitimately update the state.
    let cleanup_lock_path = state_path().with_extension("auto-prune");
    let cleanup_lock = crate::lock_file::LockFile::new(&cleanup_lock_path).try_lock();
    let cleanup_lock = if hidden {
        // A sandbox that cannot create the lock would fail on every command.
        cleanup_lock.unwrap_or_default()
    } else {
        cleanup_lock?
    };
    let Some(_cleanup_lock) = cleanup_lock else {
        debug!("skipping deferred pruning because another invocation is handling it");
        return Ok(());
    };
    let due = {
        let _lock = crate::lock_file::get(state_path(), false)?;
        let state = load_state()?;
        state
            .due(now)
            .map(|(key, entry)| (key.clone(), entry.clone()))
            .collect::<Vec<_>>()
    };
    if due.is_empty() {
        return Ok(());
    }
    if hidden {
        return prune_with_hidden_processes(due, now).await;
    }

    // This cleanup builds the current directory's toolset from whatever
    // environment the command that triggered it runs in. That is not a use of the
    // project, and recording it would replace what the project's snapshots say.
    let _suspended = crate::install_layout::snapshots::suspend();
    // The command uses this config as well, so its remote includes are refreshed as usual.
    let config = Config::get().await?;
    // The user did not ask for this, so a tracked config that cannot be loaded here
    // is summarized in one line instead of warned about file by file.
    let offline = mise_util::network::suspend();
    let (prunable, skipped) =
        crate::config::with_quiet_tracked_config_errors(crate::toolset::prunable_tools(
            &config,
            Vec::<&BackendArg>::new(),
            crate::toolset::PruneScope::UserAndSystem,
        ))
        .await;
    crate::config::warn_quiet_tracked_problems(skipped, "deferred prune");
    let mut prunable = match prunable {
        Ok(prunable) => prunable,
        Err(err) => {
            // What failed now fails again on the next command, after the same scan.
            finish_pass(vec![], due)?;
            return Err(err);
        }
    };
    // Only the due versions go now. What stays keeps the Python or Ruby it runs on.
    let going = due
        .iter()
        .filter(|(_, entry)| !needs_sudo_to_prune(&entry.install_path))
        .map(|(_, entry)| entry.install_path.clone())
        .collect::<HashSet<_>>();
    let staying = prunable
        .iter()
        .map(|(_, tv)| tv)
        .filter(|tv| !going.contains(&tv.install_path()))
        .cloned()
        .collect::<Vec<_>>();
    crate::toolset::keep_runtimes_of_kept(&staying, &mut prunable)?;
    let prunable_by_path = prunable
        .into_iter()
        .map(|(backend, tv)| (tv.install_path(), (backend, tv)))
        .collect::<BTreeMap<_, _>>();
    // Reported above already, for the same directory.
    let (installed, _) = crate::config::with_quiet_tracked_config_errors(async {
        ToolsetBuilder::new()
            .with_resolve_options(offline_resolve_options())
            .build(&config)
            .await?
            .list_installed_versions(&config)
            .await
    })
    .await;
    let installed_paths = installed?
        .into_iter()
        .map(|(_, tv)| tv.install_path())
        .collect::<HashSet<_>>();
    // Uninstalling runs the user's hooks, which may use the network.
    drop(offline);

    // Environments and gems go before Pythons and Rubies, so a failure partway
    // leaves none of them without its interpreter.
    let mut due = due;
    due.sort_by_key(|(_, entry)| {
        prunable_by_path
            .get(&entry.install_path)
            .is_some_and(|(_, tv)| crate::toolset::is_env_runtime(tv.ba()))
    });

    // What each due version runs on, read while it is still whole. If it stays
    // after all, so do those.
    let mut runs_on = BTreeMap::new();
    for (_, entry) in &due {
        if let Some((_, tv)) = prunable_by_path.get(&entry.install_path) {
            let candidates = prunable_by_path.values().map(|(_, tv)| tv);
            runs_on.insert(
                entry.install_path.clone(),
                crate::toolset::runtimes_run_by(tv, candidates)?,
            );
        }
    }
    let mut held = HashSet::new();
    let due_envs = due
        .iter()
        .filter_map(|(_, entry)| prunable_by_path.get(&entry.install_path))
        .map(|(_, tv)| tv)
        .filter(|tv| !crate::toolset::is_env_runtime(tv.ba()))
        .collect::<Vec<_>>();
    // An environment or gem that was installed again can run on another one than before.
    let still_runs_an_env = |tv: &ToolVersion| -> Result<bool> {
        if !crate::toolset::is_env_runtime(tv.ba()) {
            return Ok(false);
        }
        for env in due_envs.iter().filter(|env| !is_gone(&env.install_path())) {
            if !crate::toolset::runtimes_run_by(env, [tv])?.is_empty() {
                return Ok(true);
            }
        }
        Ok(false)
    };

    // Keep blocked versions out of both the hook batch and the removal
    // loop, and retry their receipts on the usual recheck interval.
    let mut uninstalling = Vec::new();
    let (due, mut entries_to_recheck): (Vec<_>, Vec<_>) =
        due.into_iter().partition(|(_, entry)| {
            if !needs_sudo_to_prune(&entry.install_path)
                && let Some((backend, tv)) = prunable_by_path.get(&entry.install_path)
            {
                if let Err(err) = backend.check_install_resources(tv) {
                    warn!("failed to prune deferred {}: {err:#}", entry.display);
                    held.extend(
                        runs_on
                            .get(&entry.install_path)
                            .into_iter()
                            .flatten()
                            .cloned(),
                    );
                    return false;
                }
                uninstalling.push(UninstalledToolInfo::from(tv));
            }
            true
        });
    hooks::run_uninstall_hooks(&config, Hooks::Preuninstall, &uninstalling, false).await;
    let mut uninstalled = Vec::with_capacity(uninstalling.len());

    let mpr = MultiProgressReport::get();
    let mut install_state_changed = false;
    let mut entries_awaiting_reconciliation = vec![];
    // They say which install roots lost a version, so a system version's shims are rebuilt
    // as well as the user's.
    let mut removed_paths = vec![];
    let mut entries_to_remove = vec![];
    for (key, entry) in due {
        let install_path = &entry.install_path;
        let display = &entry.display;
        // An identity-layout installation is a direct child of the install store; the
        // directory holding its version links is its tool's own directory, known only
        // while the tool is still listed.
        let layout_install = crate::install_layout::resolver::is_primary_install(install_path);
        let installs_dir: Option<PathBuf> = if layout_install {
            prunable_by_path
                .get(install_path)
                .map(|(_, tv)| tv.ba().installs_path().to_path_buf())
                .or_else(|| entry.tool_installs_dir())
        } else if let Some(installs_dir) = entry.tool_installs_dir() {
            Some(installs_dir)
        } else {
            warn!(
                "ignoring tool purgatory entry outside the user and system installs directories: {}",
                display_path(install_path)
            );
            entries_to_remove.push((key, entry));
            continue;
        };
        // Deferred pruning runs inside whatever command came next, which must
        // not stop to ask for a sudo password. `upgrade` does not schedule a
        // version that needs sudo, but a receipt can still get here: the
        // directory may have become root-owned since, or the receipt was
        // written by a mise from before that check. A version that is already
        // gone still has its system shims rebuilt below, which can need sudo too.
        if needs_sudo_to_prune(install_path) {
            if install_path.exists() {
                warn!(
                    "not removing {display} automatically because it needs sudo; remove it with `mise prune --system`"
                );
            } else {
                warn!(
                    "{display} was removed, but updating the system shims needs sudo; run `mise reshim --system`"
                );
            }
            entries_to_remove.push((key, entry));
            continue;
        }
        let remove_missing_links = |dir: &Option<PathBuf>| match dir {
            Some(dir) => crate::runtime_symlinks::remove_missing_symlinks_in_dir(dir),
            None => Ok(true),
        };
        if held.contains(install_path) {
            debug!("keeping deferred {display} because an environment still runs on it");
            entries_to_recheck.push((key, entry));
        } else if let Some((backend, tv)) = prunable_by_path.get(install_path) {
            let info = UninstalledToolInfo::from(tv);
            let pr = mpr.add(&format!("uninstall {display}"));
            // An install since the pass began, also by one of the hooks, cancels the removal.
            let wanted =
                || Ok(load_state()?.entries.get(&key) == Some(&entry) && !still_runs_an_env(tv)?);
            match crate::tool_uninstall_hooks::uninstall_version_if(
                backend,
                &config,
                tv,
                pr.as_ref(),
                &wanted,
            )
            .await
            {
                Ok(false) => {
                    pr.finish_with_message("kept, it is needed again".into());
                    held.extend(runs_on.get(install_path).into_iter().flatten().cloned());
                    // Without effect on a receipt that is cancelled already.
                    entries_to_recheck.push((key, entry));
                }
                Ok(true) => {
                    pr.finish();
                    // A `postuninstall` hook can put it straight back.
                    if !info.is_removed() {
                        held.extend(runs_on.get(install_path).into_iter().flatten().cloned());
                    }
                    uninstalled.push(info);
                    install_state_changed = true;
                    // Its shims are due now, also when links beside it have to wait.
                    removed_paths.push(install_path.clone());
                    match remove_missing_links(&installs_dir) {
                        Ok(true) => entries_awaiting_reconciliation.push((key, entry)),
                        Ok(false) => debug!(
                            "keeping deferred {display} because a version beside it is being installed"
                        ),
                        Err(err) => {
                            warn!(
                                "failed to remove missing runtime symlinks for {display}: {err:#}"
                            );
                        }
                    }
                }
                Err(err) => {
                    warn!("failed to prune deferred {display}: {err:#}");
                    if info.is_removed() {
                        uninstalled.push(info);
                    } else {
                        held.extend(runs_on.get(install_path).into_iter().flatten().cloned());
                    }
                }
            }
        } else if is_gone(install_path) {
            // A missing version is already gone, but backend discovery may no
            // longer find its install directory. Retry that cleanup directly
            // from the receipt before allowing reconciliation to clear it.
            match remove_links_to_missing(install_path, installs_dir.as_deref()) {
                Ok(true) => {
                    install_state_changed = true;
                    removed_paths.push(install_path.clone());
                    entries_awaiting_reconciliation.push((key, entry));
                }
                Ok(false) => debug!(
                    "leaving deferred {display} because it or a version beside it is being installed"
                ),
                Err(err) => {
                    warn!("failed to remove missing runtime symlinks for {display}: {err:#}");
                }
            }
        } else if installed_paths.contains(install_path) {
            // Keep the receipt while a tracked config or tool stub needs this
            // version, or a process is still running from it. It may become
            // prunable again after that reference goes away or the process
            // exits, without another upgrade to create a fresh receipt.
            debug!("keeping deferred {display} because it is still in use");
            entries_to_recheck.push((key, entry));
        } else {
            warn!(
                "keeping unrecognized tool purgatory entry {}",
                display_path(install_path)
            );
            entries_to_recheck.push((key, entry));
        }
    }
    mpr.finish_progress();
    hooks::run_uninstall_hooks(&config, Hooks::Postuninstall, &uninstalled, false).await;
    if install_state_changed {
        match reconcile(&removed_paths).await {
            Ok(()) => {
                entries_to_remove.extend(entries_awaiting_reconciliation);
            }
            Err(err) => {
                // Keep the due receipts so a later invocation retries
                // reconciliation. The versions are already missing, so the
                // retry will not attempt to uninstall them again.
                warn!(
                    "failed to reconcile runtime symlinks and shims after deferred pruning: {err:#}"
                );
            }
        }
    }
    if !entries_to_remove.is_empty() || !entries_to_recheck.is_empty() {
        finish_pass(entries_to_remove, entries_to_recheck)?;
    }
    Ok(())
}

/// The part of [`auto_prune`] for an invocation that cannot see every process, for
/// example inside a sandbox. It cannot show that a version is unused, so it leaves the
/// receipts of installed versions as they are, for the next one that can. What an
/// interrupted pass removed already still gets its links and shims cleaned up.
async fn prune_with_hidden_processes(due: Vec<(String, PurgatoryEntry)>, now: u64) -> Result<()> {
    let (gone, installed): (Vec<_>, Vec<_>) = due
        .into_iter()
        .filter(|(_, entry)| !needs_sudo_to_prune(&entry.install_path))
        .partition(|(_, entry)| is_gone(&entry.install_path));
    // As for the full pass.
    let _suspended = crate::install_layout::snapshots::suspend();
    // The sandbox may not allow it, and then it would fail on every command.
    if let Err(err) = finish_removals(gone).await {
        debug!("failed to finish deferred pruning: {err:#}");
    }
    if installed.is_empty()
        || !claim_hidden_check(&state_path().with_extension("hidden-check"), now)
    {
        return Ok(());
    }
    // Warn if hidden processes are what keeps one of them. One that a config still needs
    // stays anyway.
    let paths = installed
        .into_iter()
        .map(|(_, entry)| entry.install_path)
        .collect::<HashSet<_>>();
    let config = Config::get().await?;
    let _offline = mise_util::network::suspend();
    let (result, skipped) = crate::config::with_quiet_tracked_config_errors(
        crate::toolset::warn_if_hidden_processes_keep(&config, &paths),
    )
    .await;
    crate::config::warn_quiet_tracked_problems(skipped, "deferred prune");
    result
}

/// Cleans up after versions that are gone already, and drops their receipts. What fails
/// is only logged: a sandbox may not allow it, and then it would warn on every command.
async fn finish_removals(gone: Vec<(String, PurgatoryEntry)>) -> Result<()> {
    let mut finished = vec![];
    for (key, entry) in gone {
        let path = &entry.install_path;
        let installs_dir = entry.tool_installs_dir();
        let known =
            installs_dir.is_some() || crate::install_layout::resolver::is_primary_install(path);
        if !known {
            continue;
        }
        // One that fails stays due and must not keep the others from being finished.
        match remove_links_to_missing(path, installs_dir.as_deref()) {
            Ok(true) => finished.push((key, entry)),
            Ok(false) => {}
            Err(err) => debug!(
                "failed to remove missing runtime symlinks for {}: {err:#}",
                entry.display
            ),
        }
    }
    if finished.is_empty() {
        return Ok(());
    }
    // Before the offline reload, so the command gets its remote includes refreshed.
    Config::get().await?;
    let paths = finished
        .iter()
        .map(|(_, entry)| entry.install_path.clone())
        .collect::<Vec<_>>();
    reconcile(&paths).await?;
    finish_pass(finished, vec![])
}

/// Whether there is no installation at `path`. One that may not be looked at is not known
/// to be gone.
fn is_gone(path: &Path) -> bool {
    matches!(path.try_exists(), Ok(false))
}

/// The directory of the tool that `<tool>/<version>` belongs to, in the user's or the
/// system installs directory. `None` for a path elsewhere or in the identity layout.
fn tool_installs_dir(install_path: &Path) -> Option<PathBuf> {
    if crate::install_layout::resolver::is_primary_install(install_path) {
        return None;
    }
    let parent = install_path.parent()?;
    installs_roots()
        .iter()
        .any(|root| parent.starts_with(root) && parent != root)
        .then(|| parent.to_path_buf())
}

/// The user's and the system installs directory.
fn installs_roots() -> [PathBuf; 2] {
    let system_installs = Settings::get().system_installs_dir().to_path_buf();
    [crate::dirs::INSTALLS.to_path_buf(), system_installs]
}

/// Whether the directory that holds all installations like the one at `install_path` is
/// missing. False for a path that is in none.
fn installs_root_is_missing(install_path: &Path) -> bool {
    if crate::install_layout::resolver::is_primary_install(install_path) {
        return install_path.parent().is_some_and(is_gone);
    }
    installs_roots()
        .iter()
        .find(|root| install_path.starts_with(root))
        .is_some_and(|root| is_gone(root))
}

/// Removes the links to an installation that is gone. Returns false, to be tried again
/// later, if it is there again or being installed, or if links beside it were kept because
/// what they name is being installed: that install may fail and leave them behind.
fn remove_links_to_missing(install_path: &Path, installs_dir: Option<&Path>) -> Result<bool> {
    let Some(_lock) = crate::toolset::install_state::try_lock_install_path(install_path)? else {
        return Ok(false);
    };
    if !is_gone(install_path) {
        return Ok(false);
    }
    // Several tool directories can link an identity-layout installation, so its version
    // links are found by the installation they name.
    if crate::install_layout::resolver::is_primary_install(install_path) {
        crate::install_layout::resolver::unlink_installation(install_path);
    }
    match installs_dir {
        Some(dir) => {
            crate::runtime_symlinks::remove_missing_symlinks_in_dir_holding(dir, &[install_path])
        }
        None => Ok(true),
    }
}

/// Rebuilds the links and shims after `removed_paths` are gone.
async fn reconcile(removed_paths: &[PathBuf]) -> Result<()> {
    // Also for the reload, which would fetch remote includes a second time. The
    // command goes on with this config, and its copies are from the first load.
    let _offline = mise_util::network::suspend();
    let config = Config::reset().await?;
    // Resolved here and not through `get_toolset`, which would cache a
    // toolset on the config that nothing recorded, and the rest of the
    // command would reuse it instead of resolving (and recording) its own.
    let mut ts = crate::toolset::Toolset::from(config.get_tool_request_set().await?.clone());
    crate::config::with_quiet_tracked_config_errors(async {
        ts.resolve_with_opts(&config, &offline_resolve_options())
            .await?;
        // Removing a replaced version changes nothing a lockfile records.
        crate::config::rebuild_links_and_shims(&config, &ts, removed_paths, removed_paths).await
    })
    .await
    .0
}

/// Whether to check now, which loads every tracked config. `stamp` records when that
/// was last the case. If it cannot be written, every command would check and warn
/// again, so none does.
fn claim_hidden_check(stamp: &Path, now: u64) -> bool {
    let last = std::fs::read_to_string(stamp)
        .ok()
        .and_then(|last| last.trim().parse::<u64>().ok());
    // A time in the future is from before the clock was set back.
    let quiet = |last| last <= now && now - last < HIDDEN_CHECK_INTERVAL.as_secs();
    !last.is_some_and(quiet) && crate::file::write_atomic(stamp, now.to_string()).is_ok()
}

/// Drops the receipts in `removed` and looks at the ones in `kept` again in a day.
fn finish_pass(
    removed: Vec<(String, PurgatoryEntry)>,
    kept: Vec<(String, PurgatoryEntry)>,
) -> Result<()> {
    let recheck_after = now_epoch_seconds()?.saturating_add(RECHECK_INTERVAL.as_secs());
    let _lock = crate::lock_file::get(state_path(), false)?;
    let mut state = load_state()?;
    state.apply_prune_outcome(removed, kept, recheck_after);
    save_state(&state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_keys_are_stable_and_path_specific() {
        assert_eq!(entry_key(Path::new("/a")), entry_key(Path::new("/a")));
        assert_ne!(entry_key(Path::new("/a")), entry_key(Path::new("/b")));
    }

    fn entry(path: &str, remove_after: u64) -> (String, PurgatoryEntry) {
        (
            entry_key(Path::new(path)),
            PurgatoryEntry {
                install_path: PathBuf::from(path),
                display: path.to_string(),
                remove_after,
                installs_dir: None,
            },
        )
    }

    #[cfg(unix)]
    #[test]
    fn cleans_up_after_a_missing_version_only_while_it_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let tool = format!("purgatory-test-{}", std::process::id());
        let installs_dir = dir.path().join(&tool);
        let install_path = installs_dir.join("1.0.0");
        let link = installs_dir.join("1.0");
        std::fs::create_dir_all(installs_dir.join("2.0.0")).unwrap();
        std::os::unix::fs::symlink("./1.0.0", &link).unwrap();
        let clean_up = || remove_links_to_missing(&install_path, Some(&installs_dir)).unwrap();

        // Another mise is installing it again.
        let ba = BackendArg::from(tool.as_str());
        let installing = crate::toolset::install_state::lock_tool_version(&ba, "1.0.0").unwrap();
        assert!(!clean_up());
        assert!(link.is_symlink());
        drop(installing);

        // It is there again.
        std::fs::create_dir(&install_path).unwrap();
        assert!(!clean_up());
        assert!(link.exists() && install_path.exists());

        std::fs::remove_dir(&install_path).unwrap();
        assert!(clean_up());
        assert!(!link.is_symlink());
        assert!(installs_dir.join("2.0.0").exists());
    }

    #[cfg(unix)]
    #[test]
    fn cleaning_up_after_a_missing_version_keeps_links_to_one_being_installed() {
        let dir = tempfile::tempdir().unwrap();
        let tool = format!("purgatory-sibling-test-{}", std::process::id());
        let installs_dir = dir.path().join(&tool);
        std::fs::create_dir(&installs_dir).unwrap();
        let (gone, sibling) = (installs_dir.join("1.0"), installs_dir.join("2.0"));
        std::os::unix::fs::symlink("./1.0.0", &gone).unwrap();
        std::os::unix::fs::symlink("./2.0.0", &sibling).unwrap();

        let ba = BackendArg::from(tool.as_str());
        let installing = crate::toolset::install_state::lock_tool_version(&ba, "2.0.0").unwrap();
        let clean_up =
            || remove_links_to_missing(&installs_dir.join("1.0.0"), Some(&installs_dir)).unwrap();
        assert!(!clean_up());
        assert!(!gone.is_symlink());
        assert!(sibling.is_symlink());

        // That install failed. The cleanup is still due, so the next one collects its link.
        drop(installing);
        assert!(clean_up());
        assert!(!sibling.is_symlink());
    }

    #[test]
    fn knows_the_tool_directory_of_an_identity_layout_installation() {
        let installs = crate::dirs::INSTALLS.to_path_buf();
        // As an older mise wrote it.
        let mut entry: PurgatoryEntry = serde_json::from_value(serde_json::json!({
            "install_path": installs.join("0123456789abcdef"),
            "display": "node@22.0.0",
            "remove_after": 1,
        }))
        .unwrap();
        assert_eq!(entry.installs_dir, None);

        entry.installs_dir = Some(installs.join("node"));
        assert_eq!(entry.tool_installs_dir(), Some(installs.join("node")));
        // Only a tool directory is cleaned up.
        entry.installs_dir = Some(installs.join("node/22.0.0"));
        assert_eq!(entry.tool_installs_dir(), None);

        let (_, legacy) = self::entry(installs.join("node/22.0.0").to_str().unwrap(), 1);
        assert_eq!(legacy.tool_installs_dir(), Some(installs.join("node")));
    }

    #[test]
    fn checks_for_a_warning_about_hidden_processes_once_a_day() {
        let dir = tempfile::tempdir().unwrap();
        let stamp = dir.path().join("stamp");
        let day = HIDDEN_CHECK_INTERVAL.as_secs();
        let now = 10 * day;
        assert!(claim_hidden_check(&stamp, now));
        assert!(!claim_hidden_check(&stamp, now));
        assert!(!claim_hidden_check(&stamp, now + day - 1));
        assert!(claim_hidden_check(&stamp, now + day));
        // The clock was set back.
        assert!(claim_hidden_check(&stamp, now));
        std::fs::write(&stamp, "not a time").unwrap();
        assert!(claim_hidden_check(&stamp, now));

        let missing = dir.path().join("missing/stamp");
        assert!(!claim_hidden_check(&missing, now));
    }

    #[test]
    fn kept_receipts_back_off_until_the_recheck_interval() {
        let (removed_key, removed) = entry("/installs/a/1", 100);
        let (kept_key, kept) = entry("/installs/b/1", 100);
        let (future_key, future) = entry("/installs/c/1", u64::MAX);
        let mut state = PurgatoryState::empty();
        for (key, entry) in [
            (removed_key.clone(), removed.clone()),
            (kept_key.clone(), kept.clone()),
            (future_key.clone(), future.clone()),
        ] {
            state.entries.insert(key, entry);
        }
        assert!(state.has_due(100));

        let recheck_after = 100 + RECHECK_INTERVAL.as_secs();
        state.apply_prune_outcome(
            vec![(removed_key.clone(), removed)],
            vec![(kept_key.clone(), kept)],
            recheck_after,
        );

        assert!(!state.entries.contains_key(&removed_key));
        // The kept receipt stays, so the version becomes prunable again once
        // nothing references it, but it is not due again until the interval
        // passes. Receipts that were not evaluated are untouched.
        assert_eq!(state.entries[&kept_key].remove_after, recheck_after);
        assert_eq!(state.entries[&future_key], future);
        assert!(!state.has_due(recheck_after - 1));
        assert!(state.has_due(recheck_after));
    }

    #[test]
    fn prune_outcome_skips_receipts_rescheduled_during_the_pass() {
        let (key, stale) = entry("/installs/a/1", 100);
        let (_, rescheduled) = entry("/installs/a/1", 200);
        let mut state = PurgatoryState::empty();
        state.entries.insert(key.clone(), rescheduled.clone());
        state.apply_prune_outcome(vec![], vec![(key.clone(), stale.clone())], 9_999);
        assert_eq!(state.entries[&key], rescheduled);
        state.apply_prune_outcome(vec![(key.clone(), stale)], vec![], 9_999);
        assert_eq!(state.entries[&key], rescheduled);
    }
}
