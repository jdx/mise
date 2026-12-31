//! The `on_change` commands of `[bootstrap.files]` and
//! `[bootstrap.directories]` entries, which run after an apply that changed
//! their entry.
//!
//! Once a changed entry matches, a later run sees nothing to do, so a command
//! that failed or never ran would be lost. The files stage writes down each
//! entry with `on_change` that it is about to change, before it changes it, and
//! the entry is dropped once all of its commands have succeeded.
//!
//! Only the entry's target and the config declaring it are written down, never
//! a command. What runs is what that config declares for the target now, so a
//! command that was since edited or removed cannot run from the record, and
//! another config's declaration of the same target does not take it over.
//!
//! Each write is stamped with an id of its own, so a run drops only what it
//! read: an entry changed again in the meantime stays for a later run.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

use jdx_err::{Result, WrapErr};
use serde::{Deserialize, Serialize};

use mise_settings::Settings;
use mise_util::file;

use crate::hooks;
use crate::host::Config;
use crate::managed_files::{
    ApplyBatches, ApplyReport, ManagedDirectoryRequest, ManagedFilePhase, ManagedFileRequest,
    ManagedState, OnChange, preview_on_change,
};
use crate::resources::{ON_CHANGE_KIND, ResourceAction, ResourceId, ResourceOrigin, ResourcePlan};

const VERSION: u32 = 1;

/// An entry with `on_change`: the config that declares it and its target.
///
/// `config` is relative for a project that `mise bootstrap remote` sent: each
/// run unpacks it into a new directory, and an entry recorded under that
/// directory would never be found again.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Entry {
    config: PathBuf,
    path: PathBuf,
}

impl Entry {
    pub(crate) fn new(config: &Path, path: &Path) -> Self {
        let config = crate::remote::path_in_staged_project(config).unwrap_or(config);
        Self {
            config: config.to_path_buf(),
            path: path.to_path_buf(),
        }
    }

    /// Whether a project that `mise bootstrap remote` sent declares it.
    fn is_from_remote_project(&self) -> bool {
        self.config.is_relative()
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Record {
    version: u32,
    pending: Vec<Stored>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Stored {
    config: PathBuf,
    path: PathBuf,
    /// the write that recorded it
    id: String,
}

type Pending = BTreeMap<Entry, String>;

/// What was pending when this command started.
///
/// Only those are retried or pruned. A later write belongs to an apply running
/// meanwhile, whose config may be newer than the one loaded here.
#[derive(Debug)]
pub struct Snapshot(Pending);

/// Take a [`Snapshot`], as early in the command as possible.
pub fn snapshot() -> Snapshot {
    Snapshot(read(&default_path()))
}

#[cfg(test)]
thread_local! {
    /// Where [`default_path`] points in this test thread.
    pub(crate) static TEST_PATH: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Where the record is kept.
pub(crate) fn default_path() -> PathBuf {
    #[cfg(test)]
    if let Some(path) = TEST_PATH.with_borrow(Clone::clone) {
        return path;
    }
    mise_util::dirs::STATE
        .join("bootstrap")
        .join("pending-on-change.toml")
}

/// Keeps the record locked while the entries [`record`] wrote down are changed.
#[must_use = "the record is unlocked as soon as the guard is dropped"]
pub(crate) struct RecordGuard {
    /// the id the entries were recorded under, if they were
    pub(crate) id: Option<String>,
    _lock: Option<fslock::LockFile>,
}

/// Write down `entries` before they are changed. An error means nothing may
/// be changed: an entry that matches without a record would never have its
/// commands retried.
pub(crate) fn record(path: &Path, entries: &[Entry]) -> Result<RecordGuard> {
    if entries.is_empty() {
        return Ok(RecordGuard {
            id: None,
            _lock: None,
        });
    }
    let id = mise_util::rand::random_string(12);
    let lock = lock(path)
        .and_then(|lock| {
            change_locked(path, |pending| {
                pending.extend(entries.iter().map(|entry| (entry.clone(), id.clone())));
            })?;
            Ok(lock)
        })
        .wrap_err_with(|| {
            format!(
                "on_change: could not record pending commands in {}",
                path.display()
            )
        })?;
    Ok(RecordGuard {
        id: Some(id),
        _lock: Some(lock),
    })
}

/// Run the `on_change` commands of the entries among `files` and `directories`
/// that `report` says were changed, and of those an earlier apply changed
/// without finishing their commands.
///
/// With `enabled` false, as under `--no-hooks`, nothing runs and the entries
/// stay recorded.
pub async fn run(
    config: &Config,
    files: &[ManagedFileRequest],
    directories: &[ManagedDirectoryRequest],
    report: &ApplyReport,
    dry_run: bool,
    enabled: bool,
    before: &Snapshot,
) -> Result<()> {
    if report.declined {
        return Ok(());
    }
    let path = default_path();
    // a record that cannot be stated is not known to be absent
    if matches!(path.try_exists(), Ok(false)) && report.changed.is_empty() {
        return Ok(());
    }
    if !dry_run {
        forget_undeclared(config, &path, before);
    }
    let mut pending = read_after_writes(&path, dry_run);
    // an unreadable record may hide pending commands, so do not report success
    if !dry_run && declares(files, directories) {
        load(&path).wrap_err_with(|| {
            format!(
                "on_change: cannot tell which commands are pending in {}",
                path.display()
            )
        })?;
    }
    // a target the writer left alone is not known to be as declared
    pending.retain(|entry, id| before.0.get(entry) == Some(id) && !report.skipped.contains(entry));
    let due = due(
        files,
        directories,
        &report.changed,
        report.recorded.as_deref(),
        &pending,
    );
    if due.is_empty() {
        return Ok(());
    }
    if !enabled {
        if !dry_run {
            info!("on_change: hooks are disabled; the commands stay pending");
        }
        return Ok(());
    }

    // render everything first, so a broken template runs nothing
    let rendered = render(config, &due, dry_run)?;
    let shell = hooks::inline_shell()?;
    let order = merge(&rendered);
    if dry_run {
        for command in order {
            miseprintln!("{} {}", shell.join(" "), shell_words::quote(&command));
        }
        return Ok(());
    }
    let mut succeeded = BTreeSet::new();
    for command in order {
        let settings = Settings::get();
        info!(
            "{}",
            hooks::hook_header(
                None,
                &command,
                settings.verbose,
                hooks::truncate_width(&settings)
            )
        );
        hooks::execute(&shell, &command)
            .await
            .wrap_err("on_change command failed; it runs again on the next apply")?;
        succeeded.insert(command);
        let done = due
            .iter()
            .zip(&rendered)
            .filter(|(_, commands)| commands.iter().all(|c| succeeded.contains(c)))
            .filter_map(|(due, _)| Some((&due.entry, due.id.as_ref()?)))
            .collect::<Vec<_>>();
        update(&path, |pending| {
            pending.retain(|entry, id| !done.contains(&(entry, id)));
        });
    }
    Ok(())
}

/// The commands [`run`] would run for `files` and `directories` as they are
/// now, in order, as resources of the kind [`ON_CHANGE_KIND`]. There are none
/// when nothing is due, or when `enabled` is false.
pub fn plans(
    config: &Config,
    files: &[ManagedFileRequest],
    directories: &[ManagedDirectoryRequest],
    batches: ApplyBatches,
    enabled: bool,
) -> Result<Vec<ResourcePlan>> {
    if !enabled || !declares(files, directories) {
        return Ok(vec![]);
    }
    let path = default_path();
    let recorded = match load(&path) {
        Ok(recorded) => recorded,
        // the apply fails on it too
        Err(err) => {
            return Ok(vec![ResourcePlan::new(
                ResourceId::new(ON_CHANGE_KIND, "pending"),
                format!("unknown ({}: {err:#})", path.display()),
                "no pending commands",
                ResourceAction::Unknown,
            )]);
        }
    };
    let phases = match batches {
        ApplyBatches::One => vec![None],
        ApplyBatches::PerPhase => vec![
            Some(ManagedFilePhase::PrePackages),
            Some(ManagedFilePhase::PostPackages),
        ],
    };
    let mut plans = vec![];
    for phase in phases {
        let in_batch = |entry: ManagedFilePhase| phase.is_none_or(|phase| phase == entry);
        let files = files
            .iter()
            .filter(|file| in_batch(file.phase))
            .cloned()
            .collect::<Vec<_>>();
        let directories = directories
            .iter()
            .filter(|directory| in_batch(directory.phase))
            .cloned()
            .collect::<Vec<_>>();
        let report = preview_on_change(&files, &directories)?;
        let mut pending = recorded.clone();
        pending.retain(|entry, _| !report.skipped.contains(entry));
        let due = due(&files, &directories, &report.changed, None, &pending);
        let rendered = render(config, &due, true)?;
        for (index, command) in merge(&rendered).into_iter().enumerate() {
            let sources = due
                .iter()
                .zip(&rendered)
                .filter(|(_, commands)| commands.contains(&command))
                .map(|(due, _)| due)
                .collect::<Vec<_>>();
            let current = if sources
                .iter()
                .any(|due| report.changed.contains(&due.entry))
            {
                "not run"
            } else {
                "failed or not run earlier"
            };
            let name = match phase {
                Some(phase) => format!("{}:{}", phase.as_str(), index + 1),
                None => (index + 1).to_string(),
            };
            let mut plan = ResourcePlan::new(
                ResourceId::new(ON_CHANGE_KIND, name),
                current,
                command,
                ResourceAction::Run,
            );
            plan.phase = phase;
            plan.origin = sources.first().map(|due| due.origin.clone());
            plan.depends_on = sources
                .iter()
                .map(|due| ResourceId::new(due.kind, due.entry.path.to_string_lossy()))
                .collect();
            plans.push(plan);
        }
    }
    Ok(plans)
}

/// Whether any entry has `on_change`.
fn declares(files: &[ManagedFileRequest], directories: &[ManagedDirectoryRequest]) -> bool {
    files.iter().any(|file| !file.on_change.commands.is_empty())
        || directories
            .iter()
            .any(|directory| !directory.on_change.commands.is_empty())
}

/// The commands of each of `due`, with their templates rendered.
fn render(config: &Config, due: &[Due<'_>], dry_run: bool) -> Result<Vec<Vec<String>>> {
    due.iter()
        .map(|due| {
            let what = format!("[{}].\"{}\" on_change", due.table, due.entry.path.display());
            due.on_change
                .commands
                .iter()
                .map(|command| {
                    if due.on_change.rendered {
                        return Ok(command.clone());
                    }
                    hooks::render_command(config, command, &due.origin.config, dry_run, &what)
                })
                .collect()
        })
        .collect()
}

struct Due<'a> {
    table: &'static str,
    /// the resource kind of the entry
    kind: &'static str,
    entry: Entry,
    origin: &'a ResourceOrigin,
    on_change: &'a OnChange,
    /// the write to drop once the commands succeed: this apply's own for an
    /// entry it changed, so another apply's later write stays
    id: Option<String>,
}

/// The entries whose commands are to run, in the order apply changes them.
fn due<'a>(
    files: &'a [ManagedFileRequest],
    directories: &'a [ManagedDirectoryRequest],
    changed: &[Entry],
    recorded: Option<&str>,
    pending: &Pending,
) -> Vec<Due<'a>> {
    let depth = |directory: &&ManagedDirectoryRequest| directory.path.components().count();
    let mut present = directories
        .iter()
        .filter(|directory| directory.state == ManagedState::Present)
        .collect::<Vec<_>>();
    present.sort_by_key(depth);
    let mut absent = directories
        .iter()
        .filter(|directory| directory.state == ManagedState::Absent)
        .collect::<Vec<_>>();
    absent.sort_by_key(|directory| std::cmp::Reverse(depth(directory)));
    let directory = |directory: &'a ManagedDirectoryRequest| {
        (
            ("bootstrap.directories", "directory"),
            &directory.origin,
            &directory.path,
            &directory.on_change,
        )
    };
    present
        .into_iter()
        .map(directory)
        .chain(files.iter().map(|file| {
            (
                ("bootstrap.files", "file"),
                &file.origin,
                &file.path,
                &file.on_change,
            )
        }))
        .chain(absent.into_iter().map(directory))
        .filter(|(_, _, _, on_change)| !on_change.commands.is_empty())
        .filter_map(|((table, kind), origin, path, on_change)| {
            let entry = Entry::new(&origin.config, path);
            let changed = changed.contains(&entry);
            let id = recorded
                .filter(|_| changed)
                .map(str::to_string)
                .or_else(|| pending.get(&entry).cloned());
            (changed || pending.contains_key(&entry)).then_some(Due {
                table,
                kind,
                entry,
                origin,
                on_change,
                id,
            })
        })
        .collect()
}

/// Each command of `lists` once, keeping the order within every list where the
/// lists agree on one: `[a, reload]` and `[b, reload]` run `a`, `b`, `reload`.
fn merge(lists: &[Vec<String>]) -> Vec<String> {
    let mut lists = lists
        .iter()
        .map(|list| {
            // a repeat within a list must not make its command look like it
            // has to wait for itself
            let mut seen = BTreeSet::new();
            list.iter()
                .filter(|command| seen.insert(*command))
                .collect::<VecDeque<_>>()
        })
        .collect::<Vec<_>>();
    let mut out: Vec<String> = vec![];
    loop {
        for list in &mut lists {
            while list.front().is_some_and(|command| out.contains(command)) {
                list.pop_front();
            }
        }
        let heads = || lists.iter().filter_map(|list| list.front().copied());
        let waits = |head: &String| {
            lists
                .iter()
                .any(|list| list.iter().skip(1).any(|c| *c == head))
        };
        // two lists in opposite orders leave no head that is free: take the first
        let Some(next) = heads().find(|head| !waits(head)).or_else(|| heads().next()) else {
            return out;
        };
        out.push(next.clone());
    }
}

/// Drop the entries of loaded configs that no longer declare `on_change` for
/// them. Entries of configs this run did not load, or whose `[bootstrap]` safe
/// mode hides, are kept. So are those of a project that `mise bootstrap remote`
/// sent, since another project can have a config at the same relative path.
///
/// [`run`] does this, and `mise bootstrap` also does it when neither files
/// phase has an entry left to apply.
pub fn forget_undeclared_entries(config: &Config, before: &Snapshot) {
    forget_undeclared(config, &default_path(), before);
}

fn forget_undeclared(config: &Config, path: &Path, before: &Snapshot) {
    let mut loaded = BTreeSet::new();
    let mut declared = BTreeSet::new();
    for config_files in config.bootstrap_config_maps() {
        for cf in config_files.values() {
            let config = cf.get_path().to_path_buf();
            // a `[bootstrap.repeat]` block that does not expand declares nothing,
            // which is not the same as its entries having been removed
            if crate::host::safe_mode_ignores_bootstrap(&config)
                || cf.check_bootstrap_config().is_err()
            {
                continue;
            }
            if let Some(bootstrap) = cf.bootstrap_config() {
                let files = bootstrap
                    .files
                    .into_iter()
                    .filter(|(_, file)| !file.on_change.is_empty())
                    .map(|(target, _)| target);
                let directories = bootstrap
                    .directories
                    .into_iter()
                    .filter(|(_, directory)| !directory.on_change.is_empty())
                    .map(|(target, _)| target);
                for target in files.chain(directories) {
                    // a target this OS cannot resolve is one it never records
                    if let Ok(path) = crate::managed_files::absolute_target(&target) {
                        declared.insert(Entry::new(&config, &path));
                    }
                }
            }
            loaded.insert(config);
        }
    }
    update(path, |pending| {
        pending.retain(|entry, id| {
            before.0.get(entry) != Some(id)
                || entry.is_from_remote_project()
                || !loaded.contains(&entry.config)
                || declared.contains(entry)
        });
    });
}

/// The record, waiting for an apply that has written down its entries and is
/// still changing them. A dry run reads it as it is.
fn read_after_writes(path: &Path, dry_run: bool) -> Pending {
    if dry_run || !path.exists() {
        return read(path);
    }
    let _lock = lock(path)
        .inspect_err(|err| warn!("on_change: could not lock {}: {err:#}", path.display()));
    read(path)
}

/// The record, or none when there is no record or it cannot be read.
fn read(path: &Path) -> Pending {
    load(path).unwrap_or_else(|err| {
        warn!("on_change: ignoring {}: {err:#}", path.display());
        Pending::new()
    })
}

/// The record, or none when there is no record.
fn load(path: &Path) -> Result<Pending> {
    let record: Record = match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).wrap_err("it could not be parsed")?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Record::default(),
        Err(err) => return Err(err).wrap_err("it could not be read"),
    };
    Ok(record
        .pending
        .into_iter()
        .map(|stored| {
            // an older mise recorded the directory a remote run was unpacked in
            (Entry::new(&stored.config, &stored.path), stored.id)
        })
        .collect())
}

fn lock(path: &Path) -> Result<fslock::LockFile> {
    let parent = path.parent().unwrap_or(Path::new("."));
    file::create_dir_all(parent)?;
    mise_util::lock_file::LockFile::at(&path.with_extension("lock")).lock()
}

/// Change the record under its lock. A failure is reported, not fatal.
fn update(path: &Path, change: impl FnOnce(&mut Pending)) {
    if !path.exists() {
        return;
    }
    if let Err(err) = lock(path).and_then(|_lock| change_locked(path, change)) {
        warn!("on_change: could not update {}: {err:#}", path.display());
    }
}

/// Change the record at `path`, whose lock the caller holds.
fn change_locked(path: &Path, change: impl FnOnce(&mut Pending)) -> Result<()> {
    // an error leaves the file alone, rather than replacing what it holds
    let mut pending = load(path)?;
    change(&mut pending);
    if pending.is_empty() {
        if path.exists() {
            file::remove_file(path)?;
        }
        return Ok(());
    }
    let record = Record {
        version: VERSION,
        pending: pending
            .into_iter()
            .map(|(entry, id)| Stored {
                config: entry.config,
                path: entry.path,
                id,
            })
            .collect(),
    };
    file::write_atomic(path, toml::to_string_pretty(&record)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lists(lists: &[&[&str]]) -> Vec<String> {
        merge(
            &lists
                .iter()
                .map(|list| list.iter().map(|c| c.to_string()).collect())
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn identical_commands_run_once_after_what_each_entry_runs_first() {
        assert_eq!(lists(&[&["r"], &["r"]]), ["r"]);
        assert_eq!(lists(&[&["a", "r"], &["b", "r"]]), ["a", "b", "r"]);
        assert_eq!(lists(&[&["r", "r"], &["a", "a", "r"]]), ["a", "r"]);
        assert_eq!(lists(&[&["a", "b"], &["a", "c"]]), ["a", "b", "c"]);
        assert_eq!(lists(&[&["r"], &["a", "r"]]), ["a", "r"]);
        // lists that disagree still run everything once
        assert_eq!(lists(&[&["a", "b"], &["b", "a"]]), ["a", "b"]);
    }

    fn entry(path: &str) -> Entry {
        Entry {
            config: "/c/mise.toml".into(),
            path: path.into(),
        }
    }

    #[test]
    fn the_record_keeps_entries_until_they_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bootstrap").join("pending.toml");
        drop(record(&path, &[]).unwrap());
        assert!(!path.parent().unwrap().exists());

        drop(record(&path, &[entry("/etc/a"), entry("/etc/b")]).unwrap());
        let first = read(&path);
        assert_eq!(first.len(), 2);
        assert!(!std::fs::read_to_string(&path).unwrap().contains("command"));

        // changed again: a run that read the first write does not drop it
        drop(record(&path, &[entry("/etc/a")]).unwrap());
        update(&path, |pending| {
            pending.retain(|entry, id| first.get(entry) != Some(id));
        });
        assert_eq!(
            read(&path).into_keys().collect::<Vec<_>>(),
            [entry("/etc/a")]
        );
        update(&path, |pending| pending.clear());
        assert!(!path.exists());
    }

    #[test]
    fn a_project_sent_to_this_host_is_the_same_in_every_run() {
        let entry = |config: &str| Entry::new(Path::new(config), Path::new("/etc/a"));
        let sent = entry("/tmp/mise-bootstrap.aaaaaaaaaa/project/sub/mise.toml");
        assert!(sent.is_from_remote_project());
        assert_eq!(sent.config, Path::new("sub/mise.toml"));
        // another run, and one on macOS
        for staging in ["/tmp/mise-bootstrap.b", "/private/tmp/mise-bootstrap.c"] {
            assert_eq!(entry(&format!("{staging}/project/sub/mise.toml")), sent);
        }
        for local in [
            "/c/mise.toml",
            "/tmp/project/mise.toml",
            "/tmp/mise-bootstrap.a/mise.toml",
            "/srv/mise-bootstrap.a/project/mise.toml",
        ] {
            assert_eq!(entry(local).config, Path::new(local));
        }

        // what an older mise recorded for two runs is one entry
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.toml");
        std::fs::write(
            &path,
            ["a", "b"]
                .map(|run| {
                    format!(
                        "[[pending]]\nconfig = \"/tmp/mise-bootstrap.{run}/project/mise.toml\"\n\
                         path = \"/etc/a\"\nid = \"{run}\"\n"
                    )
                })
                .concat(),
        )
        .unwrap();
        assert_eq!(
            load(&path).unwrap().into_keys().collect::<Vec<_>>(),
            [Entry::new(Path::new("mise.toml"), Path::new("/etc/a"))]
        );
    }

    #[test]
    fn an_unreadable_record_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.toml");
        std::fs::write(&path, "not = [toml").unwrap();
        assert!(read(&path).is_empty());
        // and is never written over, so nothing changes without a record
        assert!(record(&path, &[entry("/etc/a")]).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not = [toml");
    }
}
