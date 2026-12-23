//! Connecting and disconnecting the ordinary setup repository. Connecting
//! previews tracked paths and synchronization mode before publication, and
//! validates the repository format without replacing unrelated histories.

use std::collections::BTreeMap;
use std::path::PathBuf;

use eyre::{Result, bail};
use toml_edit::{Item, Value};

use super::SyncMode;
use super::format::{self, RepoState};
use super::layout::{Roots, is_configuration};
use super::network::{Remote, UPSTREAM_REF};
use super::run::{self, SyncRequest};
use super::share;
use crate::history::checkpoint::Store;
use crate::history::tracked::TrackedSet;
use mise_ui::prompt;
use mise_util::file::display_path;

/// Each sync runs git from whatever directory mise is in, so a relative path
/// to a local repository is saved as an absolute one.
pub fn absolute_local_path(url: &str) -> Result<String> {
    let path = std::path::Path::new(url);
    // to git, a `:` before the first `/` makes it a URL or `host:path`, and a
    // leading `~` is a home directory
    let remote = url
        .split('/')
        .next()
        .is_some_and(|first| first.contains(':'));
    if remote || url.starts_with('~') || path.is_absolute() || !path.exists() {
        return Ok(url.to_string());
    }
    std::path::absolute(path)?
        .into_os_string()
        .into_string()
        .map_err(|path| eyre::eyre!("the repository path is not valid UTF-8: {path:?}"))
}

/// Whether the saved origin `stored` may name `url`. An older mise saved a
/// relative path as typed, without the directory it was typed in, so when the
/// two differ only [`holds_synced_history`] says whether they are one
/// repository. The deadline for reading those paths is `relative-origin-path`
/// in mise's `src/migrate.rs`.
pub(super) fn may_be_saved_as(stored: &str, url: &str) -> Result<bool> {
    Ok(absolute_local_path(stored)? == url)
}

/// Whether `branch` of the repository at `url` holds the commit `store` last
/// fetched from its connection. Fetches over [`UPSTREAM_REF`]: the caller
/// restores it, or passes a preview store.
pub(super) fn holds_synced_history(store: &Store, url: &str, branch: &str) -> Result<bool> {
    let repo = store
        .repo()
        .ok_or_else(|| eyre::eyre!("connecting a setup repository requires git"))?;
    let Some(synced) = repo.ref_oid(UPSTREAM_REF)? else {
        return Ok(false);
    };
    // as a ref, so a fetch that converts the object format converts it too
    let previous = repo.ref_oid(PREVIOUS_UPSTREAM_REF)?;
    repo.update_ref(PREVIOUS_UPSTREAM_REF, &synced, previous.as_deref())?;
    if !crate::history::convert::fetch(store, &Remote::new(repo, url), branch, false)? {
        return Ok(false);
    }
    let (Some(synced), Some(fetched)) = (
        repo.ref_oid(PREVIOUS_UPSTREAM_REF)?,
        repo.ref_oid(UPSTREAM_REF)?,
    ) else {
        return Ok(false);
    };
    Ok(repo.merge_bases(&synced, &fetched)?.contains(&synced))
}

pub struct SetOptions {
    pub url: String,
    /// The branch asked for; `None` takes the repository's own default branch.
    pub branch: Option<String>,
    pub mode: SyncMode,
    /// Whether the user chose `mode` for this connection (`--sync`, or the
    /// prompt's answer) instead of taking the `history.sync` setting. A
    /// chosen mode is written beside the origin whatever the setting says.
    pub mode_chosen: bool,
}

/// The connected repository's fetched branch while another is previewed.
const PREVIOUS_UPSTREAM_REF: &str = "refs/mise/previous-upstream";

/// Only for a repository that lists no branches at all.
const DEFAULT_BRANCH: &str = "main";

/// Connects the setup repository.
pub async fn set(store: &Store, tracked: &TrackedSet, opts: &SetOptions) -> Result<()> {
    super::network::validate_url(&opts.url)?;
    let mut preview_lock = Some(run::lock(store)?);
    let repo = store
        .repo()
        .ok_or_else(|| eyre::eyre!("connecting requires git"))?;
    // Kept as a ref, so converting the history's object format while
    // previewing carries it to its new id.
    match repo.ref_oid(UPSTREAM_REF)? {
        Some(oid) => repo.update_ref(PREVIOUS_UPSTREAM_REF, &oid, None)?,
        None => repo.delete_ref(PREVIOUS_UPSTREAM_REF)?,
    }
    let mut accepted = false;
    let result = set_inner(store, tracked, opts, &mut accepted, &mut preview_lock).await;
    let previous_upstream = repo.ref_oid(PREVIOUS_UPSTREAM_REF);
    let _ = repo.delete_ref(PREVIOUS_UPSTREAM_REF);
    if !accepted {
        // Preview fetches must not change the active connection, even when
        // validation or privacy checks fail before the prompt.
        let mut cleanup_errors = Vec::new();
        let restored = match previous_upstream {
            Ok(Some(oid)) => repo
                .ref_oid(UPSTREAM_REF)
                .and_then(|current| repo.update_ref(UPSTREAM_REF, &oid, current.as_deref())),
            Ok(None) => repo.delete_ref(UPSTREAM_REF),
            Err(err) => Err(err),
        };
        if let Err(err) = restored {
            cleanup_errors.push(format!("{UPSTREAM_REF}: {err:#}"));
        }
        if !cleanup_errors.is_empty() {
            let message = format!(
                "could not completely restore setup preview refs: {}; retry connecting before syncing",
                cleanup_errors.join("; ")
            );
            return Err(match result {
                Err(err) => err.wrap_err(message),
                Ok(()) => eyre::eyre!(message),
            });
        }
    }
    result
}

async fn set_inner(
    store: &Store,
    tracked: &TrackedSet,
    opts: &SetOptions,
    accepted: &mut bool,
    preview_lock: &mut Option<fslock::LockFile>,
) -> Result<()> {
    if opts.url.trim().is_empty() {
        bail!("a repository url is required");
    }
    let repo = store
        .repo()
        .ok_or_else(|| eyre::eyre!("connecting a setup repository requires git"))?;
    let state_dir = store.state_dir();
    // the connection as it was: another repository or branch starts from a
    // clean slate, and a scheme change on the same one replaces its refs
    let status_before = run::read_status(state_dir)?;
    // This is the disposable preview repository. The connected repository's
    // remote-tracking ref remains untouched unless the connection is confirmed.
    let remote = Remote::new(repo, &opts.url);
    // re-running the same connection keeps the branch it already has, so an
    // unattended `origin set <url> --yes` stays idempotent when the
    // repository's default branch is not the one this machine follows
    let same_url = match (&status_before.origin_url, &status_before.origin_branch) {
        (Some(stored), _) if *stored == opts.url => true,
        (Some(stored), Some(branch)) if may_be_saved_as(stored, &opts.url)? => {
            // only the history can tell whether this is the connected
            // repository, so without it neither answer may be assumed
            let held = holds_synced_history(store, &opts.url, branch)?;
            if !held && !status_before.disconnected {
                bail!(
                    "cannot confirm that {} is the repository connected as {stored}: its branch `{branch}` does not hold the history last synced. \
                     `mise dot origin --remove` disconnects, so that it can be connected as another repository (local checkpoints are kept)",
                    opts.url
                );
            }
            held
        }
        _ => false,
    };
    let connected = (!status_before.disconnected && same_url)
        .then_some(status_before.origin_branch.as_deref())
        .flatten();
    let branch = resolve_branch(&remote, opts.branch.as_deref(), connected)?;
    if !crate::history::convert::fetch(store, &remote, &branch, false)? {
        refuse_missing_branch(&remote, &branch, &opts.url)?;
        if repo.ref_oid(UPSTREAM_REF)?.is_some() {
            repo.delete_ref(UPSTREAM_REF)?;
        }
    }
    let upstream = repo.ref_oid(UPSTREAM_REF)?;
    let repo_state = format::detect(repo, upstream.as_deref())?;
    repo_state.check()?;

    run::capture_now(store, tracked);
    let shared = share::current(repo, tracked)?;
    let connected_before = status_before.origin_url.is_some();
    let same_origin = same_url && status_before.origin_branch.as_deref() == Some(branch.as_str());
    miseprintln!("Every committed tracked-file version is eligible for origin synchronization.");
    // disclosure
    miseprintln!("Setup repository: {} (branch {})", opts.url, branch);
    miseprintln!("Sync mode {}", opts.mode.disclosure());
    crate::history::notify::warn_if_release_signing_unavailable();
    match &repo_state {
        RepoState::Empty => miseprintln!(
            "The repository is empty: the first publication creates `{branch}` with the mise marker."
        ),
        RepoState::Marked(_) => {
            miseprintln!("The repository is a mise setup repository; continuing.")
        }
        RepoState::Unmarked => {
            miseprintln!(
                "This repository has content but no mise enrollment metadata. Connecting does not import its files.\n\
                 A machine with no checkpoints adopts branch `{branch}` as its history. Existing checkpoints can synchronize only if they share Git ancestry with that branch.\n\
                 To keep unrelated local checkpoints, connect an empty repository with `mise dot origin set <url>`. \
                 Alternatively, use Git to push the local history (the repository `mise dot status` lists as Local history) to a new remote branch, then connect it with `mise dot origin set <url> --branch <name>`.\n\
                 To use the repository as bootstrap configuration without enabling history sharing, use `mise bootstrap --from <url>` or `mise bootstrap --adopt <url>`."
            );
        }
    }
    let mut streams: BTreeMap<String, usize> = BTreeMap::new();
    for branch_path in shared.files.keys() {
        let stream = if is_configuration(branch_path) {
            "configuration".to_string()
        } else {
            format!(
                "tracked ({})",
                branch_path.split('/').next().unwrap_or("home")
            )
        };
        *streams.entry(stream).or_default() += 1;
    }
    miseprintln!("Tracked files in the current commit:");
    if streams.is_empty() {
        miseprintln!("  (no tracked files yet)");
    }
    for (stream, count) in &streams {
        miseprintln!("  {stream}: {count} file(s)");
    }
    setup_requirements(tracked).await?;
    if let Some(upstream) = &upstream {
        let upstream_files = super::reconcile::upstream(repo, Some(upstream))?;
        let mut present = 0;
        let mut differing = vec![];
        let mut incoming = 0;
        let roots = Roots::current();
        let exclude = tracked.exclude_set()?;
        for (branch_path, file) in &shared.files {
            match upstream_files.files.get(branch_path) {
                Some((_, oid)) if *oid == file.oid => present += 1,
                Some(_) => differing.push(branch_path.clone()),
                None => {}
            }
        }
        for branch_path in upstream_files.files.keys() {
            if !shared.files.contains_key(branch_path)
                && roots.locate(branch_path).path().is_some()
                && run::eligible(&roots, tracked, &exclude, branch_path)
            {
                incoming += 1;
            }
        }
        miseprintln!(
            "Against the repository: {present} identical, {} differing (decided with `mise dot pull --take-remote` or `--keep-local`), {incoming} incoming to apply.",
            differing.len()
        );
        for path in differing.iter().take(10) {
            miseprintln!("  differs: {path}");
        }
    }
    miseprintln!(
        "All committed versions of explicitly tracked files are eligible for synchronization. Untracking does not erase earlier versions."
    );
    let config_dir = crate::history::tracked::global_config_dir();
    if config_dir.join(".git").exists() {
        miseprintln!(
            "{} is a git checkout: enabling history does not convert or migrate it; applied files appear there as ordinary working-tree changes.",
            display_path(&config_dir)
        );
    }
    // A history that holds no tracked file (a baseline of a path that does not
    // exist yet) has nothing to keep: the origin's history replaces it. Any
    // other unrelated history is refused here, before the connection is
    // written, so a refused connect leaves nothing behind.
    if upstream.is_some() {
        discard_contentless_history(repo)?;
        super::graph::Heads::read(repo)?;
    }
    let mut status = run::read_status(state_dir)?;
    *accepted = true;

    // A mode the user chose is recorded beside the origin even when the
    // settings already say it: the file that says so may be another one (a
    // `conf.d` drop-in, say), and removing that file later must not change
    // the mode of this connection. `mise settings set history.sync …` writes
    // the same file, so it keeps working afterwards. A mode taken from the
    // settings is theirs to keep.
    let differs = opts.mode.as_str() != mise_settings::Settings::get().history.sync;
    let mode = (opts.mode_chosen || differs).then_some(opts.mode);
    write_config(&opts.url, &branch, mode)?;
    // another repository or branch starts from a clean slate: the previous
    // one's per-path state, pending changes, and conflicts would read its
    // absence of a file as a deletion
    if connected_before && !same_origin {
        reset_sync_state(repo)?;
        status = run::SyncStatus::default();
        info!(
            "history: a different setup repository; the previous one's sync state is discarded (local checkpoints are kept)"
        );
    }
    status.origin_url = Some(opts.url.clone());
    status.origin_branch = Some(branch.clone());
    status.disconnected = false;
    status.adopted = repo_state == RepoState::Unmarked || status.adopted;
    run::write_status(state_dir, &status)?;
    info!(
        "history: connected {} ({}); {} written to {}",
        opts.url,
        opts.mode.as_str(),
        if mode.is_some() {
            "[history.origin] and history.sync"
        } else {
            "[history.origin]"
        },
        display_path(origin_file()?)
    );

    // the first synchronization
    drop(preview_lock.take());
    crate::host::reload_config().await?;
    let tracked = TrackedSet::effective().await?;
    let store = Store::open_in(state_dir)?;
    // the mode just chosen decides, not the settings loaded before it was
    // written: fetch-only connects without publishing anything
    let outcome = run::sync(&store, &tracked, &SyncRequest::new(!opts.mode.publishes()))?;
    report(&outcome);
    Ok(())
}

/// Drops a local history that shares no ancestry with the origin's and has
/// never held a tracked file, so the machine adopts the origin's history as a
/// machine with no checkpoints does. Only the repository's own metadata
/// (`.mise-history/`) is ever in such a history.
pub(super) fn discard_contentless_history(
    repo: &crate::history::shadow::HistoryRepo,
) -> Result<()> {
    use crate::history::shadow::HistoryRepo;
    let (Some(local), Some(remote)) = (
        repo.ref_oid(HistoryRepo::HISTORY_REF)?,
        repo.ref_oid(UPSTREAM_REF)?,
    ) else {
        return Ok(());
    };
    if !repo.merge_bases(&local, &remote)?.is_empty() {
        return Ok(());
    }
    for commit in repo.rev_list(&local, usize::MAX)? {
        let held = repo
            .ls_tree(&commit)?
            .iter()
            .any(|entry| !entry.path.starts_with(".mise-history/"));
        if held {
            return Ok(());
        }
    }
    // a save made since the check may hold files: leave the history alone
    // then, and the unrelated-histories refusal that follows reports it
    if repo.ref_oid(HistoryRepo::HISTORY_REF)?.as_deref() != Some(local.as_str()) {
        return Ok(());
    }
    info!("history: the local checkpoints hold no files; adopting the setup repository's history");
    repo.delete_history_head(&local)
}

/// The setup branch: the one asked for, else the branch this machine already
/// follows on the same repository, else the repository's own default branch.
/// Assuming `main` reads a repository that does not have it as empty, and
/// publishes an unrelated root branch beside its real history.
fn resolve_branch(
    remote: &Remote<'_>,
    requested: Option<&str>,
    connected: Option<&str>,
) -> Result<String> {
    if let Some(branch) = requested {
        let branch = branch.trim();
        if branch.is_empty() {
            bail!("a branch name is required");
        }
        return Ok(branch.to_string());
    }
    if let Some(branch) = connected {
        return Ok(branch.to_string());
    }
    // an unreachable repository is reported by the fetch that follows
    Ok(super::onboard::default_branch(remote)?.unwrap_or_else(|| DEFAULT_BRANCH.to_string()))
}

/// A missing branch is only an empty repository when the repository has no
/// branches at all; otherwise connecting would publish an unrelated root
/// branch beside the history that is already there.
pub(super) fn refuse_missing_branch(remote: &Remote<'_>, branch: &str, url: &str) -> Result<()> {
    // a listing that fails must not read as an empty repository: that is the
    // path this check exists to prevent
    let refs = remote.ls_remote()?;
    let heads: Vec<&str> = refs
        .iter()
        .filter_map(|(_, name)| name.strip_prefix("refs/heads/"))
        .collect();
    if heads.is_empty() || heads.contains(&branch) {
        return Ok(());
    }
    let mut listed: Vec<&str> = heads.iter().copied().take(10).collect();
    listed.sort_unstable();
    let more = heads.len().saturating_sub(listed.len());
    let suffix = if more > 0 {
        format!(" (and {more} more)")
    } else {
        String::new()
    };
    bail!(
        "{url} has no branch `{branch}`; it has: {}{suffix}. Connect with `--branch <name>`, or push `{branch}` there first.",
        listed.join(", ")
    );
}

pub fn report(outcome: &run::SyncOutcome) {
    match &outcome.published {
        Some(commit) => info!("history: published {}", crate::history::short(commit)),
        None => info!("history: nothing new to publish"),
    }
    // a directory whose permissions change is a change here, though no
    // file is written
    let here = outcome
        .pending
        .saturating_sub(usize::from(outcome.pending_repository))
        + outcome.pending_directories;
    if here > 0 {
        info!("history: {here} incoming change(s) pending; `mise dot pull` applies them");
    } else if outcome.pending_repository {
        // another machine's own versions, or enrollment: nothing to write
        // here, but this machine publishes only on top of it
        info!(
            "history: incoming history changes no files here; `mise dot pull` records it before this machine publishes again"
        );
    }
    if outcome.conflicts > 0 {
        warn!(
            "history: {} conflict(s) need a decision; `mise dot status` lists them",
            outcome.conflicts
        );
    }
}

/// Confirmation for an operation that cannot be undone: with nobody to
/// ask it fails and names `--yes`.
pub(crate) fn confirmed_destructive(yes: bool, question: &str, command: &str) -> Result<bool> {
    if yes || mise_settings::Settings::get().yes {
        return Ok(true);
    }
    prompt::confirm_destructive(question, command)
}

/// Where the connection is declared: `config.local.toml` next to the
/// global configuration. Machine-local, so it is never published (each
/// machine names the repository the way it reaches it) and a fresh
/// machine's own declaration never conflicts with the configuration it
/// pulls.
fn origin_file() -> Result<PathBuf> {
    crate::host::declaration_file(true)
}

/// Writes the ordinary repository connection.
pub(super) fn write_config(url: &str, branch: &str, mode: Option<SyncMode>) -> Result<()> {
    let global = origin_file()?;
    if let Some(parent) = global.parent() {
        mise_util::file::create_dir_all(parent)?;
    }
    let mut doc = crate::host::read_document(&global)?;
    let history = doc
        .entry("history")
        .or_insert(Item::Table(toml_edit::Table::new()));
    let Some(history) = history.as_table_mut() else {
        bail!("[history] in {} is not a table", display_path(&global));
    };
    history.set_implicit(true);
    let origin = history
        .entry("origin")
        .or_insert(Item::Table(toml_edit::Table::new()));
    let Some(origin) = origin.as_table_mut() else {
        bail!(
            "[history.origin] in {} is not a table",
            display_path(&global)
        );
    };
    origin.set_implicit(false);
    origin.insert("url", Item::Value(Value::from(url)));
    origin.insert("branch", Item::Value(Value::from(branch)));
    let Some(mode) = mode else {
        mise_util::file::write(&global, doc.to_string())?;
        return Ok(());
    };
    if let Err(table) = set_sync_mode(&mut doc, mode) {
        bail!("{table} in {} is not a table", display_path(&global));
    }
    mise_util::file::write(&global, doc.to_string())?;
    Ok(())
}

/// Sets `settings.history.sync` in `doc`, keeping the file's layout: a
/// `[settings.history]` table, dotted keys, or an inline table already there
/// is written into as it is. Fails with the name of what is not a table.
fn set_sync_mode(
    doc: &mut toml_edit::DocumentMut,
    mode: SyncMode,
) -> std::result::Result<(), &'static str> {
    let settings = table_in(doc.as_item_mut(), "settings").ok_or("[settings]")?;
    if let Some(settings) = settings.as_table_mut() {
        settings.set_implicit(true);
    }
    let history = table_in(settings, "history").ok_or("[settings.history]")?;
    if let Some(history) = history.as_table_mut() {
        history.set_implicit(false);
    }
    let inline = history.is_inline_table();
    let history = history.as_table_like_mut().ok_or("[settings.history]")?;
    let added = !history.contains_key("sync");
    history.insert("sync", Item::Value(Value::from(mode.as_str())));
    if inline && added {
        // a key added to an inline table takes its spacing from the rest
        history.fmt();
    }
    Ok(())
}

/// The table `key` names in the table `parent` holds, added when missing:
/// inline inside an inline table, as a `[table]` otherwise. `None` when
/// either is not a table.
fn table_in<'a>(parent: &'a mut Item, key: &str) -> Option<&'a mut Item> {
    let inline = parent.is_inline_table();
    let parent = parent.as_table_like_mut()?;
    if !parent.contains_key(key) {
        let table = if inline {
            Item::Value(Value::InlineTable(toml_edit::InlineTable::new()))
        } else {
            Item::Table(toml_edit::Table::new())
        };
        parent.insert(key, table);
        if inline {
            parent.fmt();
        }
    }
    parent.get_mut(key).filter(|item| item.is_table_like())
}

/// Offer enrollment explicitly; connecting origin must not enroll prerequisites.
async fn setup_requirements(tracked: &TrackedSet) -> Result<()> {
    use crate::files::FileMode;
    let config = crate::host::config().await?;
    let mut required = std::collections::BTreeSet::new();
    let shared_config = crate::host::global_shared_config_path();
    if shared_config.is_file() {
        required.insert(shared_config);
    }
    for request in crate::files::composed_files_from_config(&config)? {
        if request.enabled
            && crate::files::declaration_is_global(&config, &request)
            && matches!(
                request.mode,
                FileMode::Symlink | FileMode::SymlinkEach | FileMode::Copy | FileMode::Template
            )
        {
            required.insert(request.source);
        }
    }
    let roots = Roots::current();
    for path in required {
        let resolved = crate::history::tracked::normalize_target(&path);
        if !tracked.would_capture(&resolved)? {
            let display = display_path(&path);
            if roots.branch_path(&resolved, None).is_some() {
                miseprintln!(
                    "Not enrolled for recreating this setup: {display}. To include it explicitly: mise dot track {}",
                    shell_escape::escape(display.as_str().into())
                );
            } else {
                miseprintln!(
                    "Not portable for setup sharing: {display}. Place this prerequisite under your home or mise config directory before enrolling it."
                );
            }
        }
    }
    Ok(())
}

/// Forget operational state when switching to a different origin.
fn reset_sync_state(repo: &crate::history::shadow::HistoryRepo) -> Result<()> {
    super::state::clear(repo)?;
    Ok(())
}

/// Disconnects: the declaration is removed; local refs, state, and
/// checkpoints stay.
pub fn remove() -> Result<()> {
    let state_dir: &std::path::Path = &super::super::local::root();
    let _sync_lock = run::lock_wait(state_dir, run::STATUS_LOCK_WAIT)?;
    let mut status = run::read_status(state_dir)?;
    remove_locked(state_dir, &mut status)
}

/// The caller holds the sync lock across both configuration and state writes.
fn remove_locked(state_dir: &std::path::Path, status: &mut run::SyncStatus) -> Result<()> {
    let mut removed = vec![];
    // the machine-local file, and the shared one for a declaration written
    // there by hand or by an earlier mise
    for file in [origin_file()?, crate::host::global_shared_config_path()] {
        if !file.exists() {
            continue;
        }
        let mut doc = crate::host::read_document(&file)?;
        let mut changed = false;
        if let Some(history) = doc.get_mut("history").and_then(Item::as_table_mut) {
            changed = history.remove("origin").is_some();
        }
        if changed {
            mise_util::file::write(&file, doc.to_string())?;
            removed.push(display_path(&file));
        }
    }
    // the recorded connection no longer stands in for a declaration
    let mut disconnected = false;
    if status.origin_url.is_some() && !status.disconnected {
        status.disconnected = true;
        disconnected = true;
    }
    run::write_status(state_dir, status)?;
    if disconnected && removed.is_empty() {
        removed.push("the recorded connection".to_string());
    }
    if removed.is_empty() {
        info!("history: no setup repository was connected");
    } else {
        info!(
            "history: disconnected; [history.origin] removed from {} (local checkpoints and fetched refs are kept)",
            removed.join(" and ")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::shadow::HistoryRepo;

    #[test]
    fn the_sync_mode_is_written_in_the_layout_the_file_has() {
        let written = |text: &str| {
            let mut doc: toml_edit::DocumentMut = text.parse().unwrap();
            set_sync_mode(&mut doc, SyncMode::Manual).map(|()| doc.to_string())
        };
        assert_eq!(
            written("").unwrap(),
            "[settings.history]\nsync = \"manual\"\n"
        );
        assert_eq!(
            written("[settings.history]\nsync = \"sync\"\nlock_wait = \"5s\"\n").unwrap(),
            "[settings.history]\nsync = \"manual\"\nlock_wait = \"5s\"\n"
        );
        assert_eq!(
            written("[settings]\nhistory.sync = \"sync\"\n").unwrap(),
            "[settings]\nhistory.sync = \"manual\"\n"
        );
        // an inline table stays inline, whether it sets the mode or not
        assert_eq!(
            written("[settings]\nhistory = { sync = \"manual\", lock_wait = \"5s\" }\n").unwrap(),
            "[settings]\nhistory = { sync = \"manual\", lock_wait = \"5s\" }\n"
        );
        assert_eq!(
            written("[settings]\nhistory = { lock_wait = \"5s\" }\n").unwrap(),
            "[settings]\nhistory = { lock_wait = \"5s\", sync = \"manual\" }\n"
        );
        assert_eq!(
            written("settings = { yes = true }\n").unwrap(),
            "settings = { yes = true, history = { sync = \"manual\" } }\n"
        );
        assert_eq!(written("settings = 1\n").unwrap_err(), "[settings]");
        assert_eq!(
            written("[settings]\nhistory = \"on\"\n").unwrap_err(),
            "[settings.history]"
        );
    }

    /// A bare repository whose only branch is `name`, advertised through
    /// `HEAD` the way a hosted repository advertises its default branch.
    fn origin_with_branch(dir: &std::path::Path, name: &str) -> (HistoryRepo, String) {
        let repo = HistoryRepo::open_or_init_in(dir).unwrap().unwrap();
        let tree = repo.empty_object("tree").unwrap();
        let commit = repo.commit_tree(&tree, vec![], "setup").unwrap();
        repo.update_ref(&format!("refs/heads/{name}"), &commit, None)
            .unwrap();
        std::fs::write(repo.dir().join("HEAD"), format!("ref: refs/heads/{name}\n")).unwrap();
        let url = url::Url::from_file_path(repo.dir()).unwrap().to_string();
        (repo, url)
    }

    fn local_repo(dir: &std::path::Path) -> HistoryRepo {
        HistoryRepo::open_or_init_in(dir).unwrap().unwrap()
    }

    #[test]
    fn an_unrequested_branch_follows_the_repository_default() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        for name in ["master", "main", "trunk"] {
            let (_origin, url) = origin_with_branch(&temp.path().join(name), name);
            let local = local_repo(&temp.path().join(format!("{name}-local")));
            let remote = Remote::new(&local, &url);
            assert_eq!(resolve_branch(&remote, None, None).unwrap(), name);
        }
    }

    #[test]
    fn a_requested_branch_is_taken_as_given() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let (_origin, url) = origin_with_branch(&temp.path().join("origin"), "master");
        let local = local_repo(&temp.path().join("local"));
        let remote = Remote::new(&local, &url);
        assert_eq!(
            resolve_branch(&remote, Some("release"), None).unwrap(),
            "release"
        );
        assert_eq!(
            resolve_branch(&remote, Some(" release "), None).unwrap(),
            "release"
        );
        assert!(resolve_branch(&remote, Some("  "), None).is_err());
        // an explicit branch still wins over the one already followed
        assert_eq!(
            resolve_branch(&remote, Some("release"), Some("main")).unwrap(),
            "release"
        );
    }

    #[test]
    fn a_live_connection_keeps_the_branch_it_follows() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let (_origin, url) = origin_with_branch(&temp.path().join("origin"), "master");
        let local = local_repo(&temp.path().join("local"));
        let remote = Remote::new(&local, &url);
        // re-running the connection does not move it to the default branch
        assert_eq!(resolve_branch(&remote, None, Some("main")).unwrap(), "main");
        // a connection that was removed detects again
        assert_eq!(resolve_branch(&remote, None, None).unwrap(), "master");
    }

    #[test]
    fn a_repository_without_branches_takes_the_default_name() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let empty = local_repo(&temp.path().join("empty"));
        let url = url::Url::from_file_path(empty.dir()).unwrap().to_string();
        let local = local_repo(&temp.path().join("local"));
        let remote = Remote::new(&local, &url);
        assert_eq!(resolve_branch(&remote, None, None).unwrap(), DEFAULT_BRANCH);
    }

    #[test]
    fn a_missing_branch_is_not_reported_as_an_empty_repository() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let (_origin, url) = origin_with_branch(&temp.path().join("origin"), "master");
        let local = local_repo(&temp.path().join("local"));
        let remote = Remote::new(&local, &url);
        assert!(!remote.fetch("main").unwrap());
        let error = refuse_missing_branch(&remote, "main", &url)
            .unwrap_err()
            .to_string();
        assert!(error.contains("no branch `main`"), "{error}");
        assert!(error.contains("master"), "{error}");
        // the repository's own default branch connects without complaint
        assert!(remote.fetch("master").unwrap());
        assert!(refuse_missing_branch(&remote, "master", &url).is_ok());
    }

    #[test]
    fn an_empty_repository_still_reads_as_empty() {
        if mise_util::git::plumbing_binary().is_none() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let empty = local_repo(&temp.path().join("empty"));
        let url = url::Url::from_file_path(empty.dir()).unwrap().to_string();
        let local = local_repo(&temp.path().join("local"));
        let remote = Remote::new(&local, &url);
        assert!(!remote.fetch(DEFAULT_BRANCH).unwrap());
        assert!(refuse_missing_branch(&remote, DEFAULT_BRANCH, &url).is_ok());
    }
}
