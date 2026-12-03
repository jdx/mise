//! The record of the last successful `mise bootstrap` apply on this machine.
//!
//! A real (not `--dry-run`) bootstrap that finishes without an error writes a
//! small JSON file: who applied it and when, with which mise and environments,
//! a hash of the config it applied, how many resources each step changed, and,
//! for `mise bootstrap remote`, the commit of the source the controlling
//! machine sent. `mise bootstrap status` and `mise bootstrap remote status`
//! read it back. It holds no secrets: no file content, no secret input, and no
//! environment values beyond the names of the selected config environments.
//!
//! The record lives in a root-owned system location when mise can write there
//! without asking for a password (it runs as root, or `sudo -n` works because
//! the run just used sudo or a NOPASSWD rule allows it), and in the user's
//! state directory otherwise. Readers take whichever of the two is newer.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use eyre::{Result, WrapErr};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::resources::ResourceAction;

/// Bumped when a field changes meaning; new fields are added without a bump.
pub const SCHEMA: u32 = 1;

/// Environment variables `mise bootstrap remote` sets on the remote
/// `mise bootstrap`, describing the source on the controlling machine.
pub const SOURCE_COMMIT_ENV: &str = "__MISE_BOOTSTRAP_SOURCE_COMMIT";
pub const SOURCE_DIRTY_ENV: &str = "__MISE_BOOTSTRAP_SOURCE_DIRTY";
pub const SOURCE_CONTROLLER_ENV: &str = "__MISE_BOOTSTRAP_SOURCE_CONTROLLER";
/// An ID `mise bootstrap pull run` gives the bootstrap it starts, kept in the
/// record so the run reads back its own bootstrap's record and not one that
/// another bootstrap wrote meanwhile.
pub const RUN_ID_ENV: &str = "__MISE_BOOTSTRAP_RUN_ID";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastApplied {
    pub schema: u32,
    pub mise_version: String,
    /// RFC 3339, UTC.
    pub applied_at: String,
    /// The account that ran `mise bootstrap`.
    pub user: String,
    /// The config environments the run selected (`MISE_ENV` / `-E`).
    #[serde(default)]
    pub mise_env: Vec<String>,
    /// BLAKE3 of the paths and contents of the config files the run loaded.
    pub config_hash: String,
    /// Parts named by `--only`, when the run was limited to them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub only: Vec<String>,
    /// Parts named by `--skip`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skip: Vec<String>,
    /// Where the config came from, for a run started by `mise bootstrap remote`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    /// Resource counts by kind (`package`, `file`, `service`, ...), from the
    /// resource plan taken just before the run applied anything.
    #[serde(default)]
    pub steps: IndexMap<String, StepCounts>,
    /// The [`RUN_ID_ENV`] of the run that started this bootstrap, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// The file this record was read from; not stored.
    #[serde(skip)]
    pub path: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    /// The source directory's `HEAD` commit, when it is a Git checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// Whether the checkout had uncommitted changes when it was sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dirty: Option<bool>,
    /// `user@host` of the machine that ran `mise bootstrap remote`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepCounts {
    /// Resources the run created, updated, or removed.
    pub changed: usize,
    /// Resources that already matched the config.
    pub unchanged: usize,
    /// Resources whose state could not be determined before the run.
    pub unknown: usize,
}

impl LastApplied {
    pub fn new(
        mise_version: &str,
        applied_at: DateTime<Utc>,
        mise_env: Vec<String>,
        config_hash: String,
    ) -> Self {
        Self {
            schema: SCHEMA,
            mise_version: mise_version.to_string(),
            applied_at: applied_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            user: current_user(),
            mise_env,
            config_hash,
            ..Default::default()
        }
    }

    pub fn applied_at(&self) -> Option<DateTime<Utc>> {
        DateTime::parse_from_rfc3339(&self.applied_at)
            .ok()
            .map(|time| time.with_timezone(&Utc))
    }

    /// Who applied it: the controlling machine's user for a remote run, else
    /// the local account.
    pub fn applied_by(&self) -> &str {
        self.source
            .as_ref()
            .and_then(|source| source.controller.as_deref())
            .unwrap_or(&self.user)
    }

    /// The source commit, shortened, with `*` when the checkout was dirty.
    pub fn short_commit(&self) -> Option<String> {
        let source = self.source.as_ref()?;
        let commit = source.commit.as_deref()?;
        let short = commit.get(..7).unwrap_or(commit);
        Some(if source.dirty == Some(true) {
            format!("{short}*")
        } else {
            short.to_string()
        })
    }

    pub fn totals(&self) -> StepCounts {
        self.steps
            .values()
            .fold(StepCounts::default(), |total, step| StepCounts {
                changed: total.changed + step.changed,
                unchanged: total.unchanged + step.unchanged,
                unknown: total.unknown + step.unknown,
            })
    }

    /// One line for `mise bootstrap status`.
    pub fn describe(&self, now: DateTime<Utc>) -> String {
        let mut line = match self.applied_at() {
            Some(time) => format!(
                "{} ago ({})",
                age(time, now),
                time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
            ),
            None => self.applied_at.clone(),
        };
        line.push_str(&format!(
            " by {} with mise {}",
            self.applied_by(),
            self.mise_version
        ));
        if !self.mise_env.is_empty() {
            line.push_str(&format!(", env {}", self.mise_env.join(",")));
        }
        if let Some(commit) = self.short_commit() {
            line.push_str(&format!(", commit {commit}"));
        }
        if !self.only.is_empty() {
            line.push_str(&format!(", only {}", self.only.join(",")));
        }
        if !self.skip.is_empty() {
            line.push_str(&format!(", skip {}", self.skip.join(",")));
        }
        if self.steps.is_empty() {
            // a run that took no plan (it skipped files, or its templates may
            // run commands) or planned no resources, not one that changed nothing
            line.push_str(": no resource counts");
            return line;
        }
        let totals = self.totals();
        line.push_str(&format!(
            ": {} changed, {} unchanged",
            totals.changed, totals.unchanged
        ));
        if totals.unknown > 0 {
            line.push_str(&format!(", {} unknown", totals.unknown));
        }
        line
    }
}

impl Source {
    /// The source a controlling `mise bootstrap remote` described, if any.
    pub fn from_env() -> Option<Self> {
        let var = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        let source = Self {
            commit: var(SOURCE_COMMIT_ENV),
            dirty: var(SOURCE_DIRTY_ENV).map(|value| value == "1" || value == "true"),
            controller: var(SOURCE_CONTROLLER_ENV),
        };
        (source != Self::default()).then_some(source)
    }

    /// Describe a local source directory: its `HEAD` commit and whether it has
    /// uncommitted changes, when it is a Git checkout, and who is sending it.
    /// This source, with its commit and dirty state dropped when `later`
    /// read them differently: the files in between may be from either.
    pub fn unless_changed(self, later: &Self) -> Self {
        if self.commit == later.commit && self.dirty == later.dirty {
            return self;
        }
        Self {
            commit: None,
            dirty: None,
            ..self
        }
    }

    pub fn local(directory: &Path) -> Self {
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(directory)
                .args(args)
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .output()
                .ok()
                .filter(|output| output.status.success())
                .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        };
        let commit = git(&["rev-parse", "--verify", "HEAD"])
            .filter(|commit| !commit.is_empty() && commit.chars().all(|c| c.is_ascii_hexdigit()));
        let dirty = commit
            .as_ref()
            .and_then(|_| git(&["status", "--porcelain"]))
            .map(|status| !status.is_empty());
        Self {
            commit,
            dirty,
            controller: Some(controller()),
        }
    }

    /// The `NAME=VALUE` words that hand this source to a remote bootstrap.
    pub fn env_assignments(&self) -> Vec<String> {
        let mut words = vec![];
        if let Some(commit) = &self.commit {
            words.push(format!("{SOURCE_COMMIT_ENV}={commit}"));
        }
        if let Some(dirty) = self.dirty {
            words.push(format!("{SOURCE_DIRTY_ENV}={}", u8::from(dirty)));
        }
        if let Some(controller) = &self.controller {
            words.push(format!("{SOURCE_CONTROLLER_ENV}={controller}"));
        }
        words
    }
}

/// Count plan resources by kind and action.
pub fn steps_from_plan<'a>(
    resources: impl IntoIterator<Item = (&'a str, ResourceAction)>,
) -> IndexMap<String, StepCounts> {
    let mut steps: IndexMap<String, StepCounts> = IndexMap::new();
    for (kind, action) in resources {
        let step = steps.entry(kind.to_string()).or_default();
        match action {
            ResourceAction::Create | ResourceAction::Update | ResourceAction::Remove => {
                step.changed += 1
            }
            ResourceAction::Noop => step.unchanged += 1,
            ResourceAction::Unknown => step.unknown += 1,
            // hooks run every time and are not resources with a state
            ResourceAction::Run => {}
        }
    }
    steps
}

/// BLAKE3 of each config file's path and content, in load order.
pub fn config_hash<'a>(paths: impl IntoIterator<Item = &'a Path>) -> String {
    let mut hasher = blake3::Hasher::new();
    for path in paths {
        hasher.update(path.to_string_lossy().as_bytes());
        hasher.update(b"\0");
        match std::fs::read(path) {
            Ok(content) => {
                hasher.update(&(content.len() as u64).to_le_bytes());
                hasher.update(&content);
            }
            Err(_) => {
                hasher.update(b"unreadable");
            }
        }
        hasher.update(b"\0");
    }
    hasher.finalize().to_hex().to_string()
}

/// The root-owned record location: `/var/db/mise/bootstrap/last-applied.json`
/// on macOS and `/var/lib/mise/bootstrap/last-applied.json` on Linux and other
/// Unix systems. Windows has none.
pub fn system_path() -> Option<PathBuf> {
    system_directories().last().map(|dir| dir.join(FILE_NAME))
}

/// The per-user fallback: `$MISE_STATE_DIR/bootstrap/last-applied.json`.
pub fn user_path() -> PathBuf {
    mise_util::dirs::STATE.join("bootstrap").join(FILE_NAME)
}

const FILE_NAME: &str = "last-applied.json";
/// Replaces the root-owned directory of the record, for tests.
const SYSTEM_DIR_ENV: &str = "__MISE_BOOTSTRAP_LAST_APPLIED_SYSTEM_DIR";

/// The directories above [`system_path`] that mise creates, outermost first.
fn system_directories() -> Vec<PathBuf> {
    // tests point the system record at a directory of their own
    if let Some(dir) = std::env::var_os(SYSTEM_DIR_ENV).filter(|dir| !dir.is_empty()) {
        return vec![PathBuf::from(dir)];
    }
    let base = if cfg!(target_os = "macos") {
        "/var/db"
    } else if cfg!(unix) {
        "/var/lib"
    } else {
        return vec![];
    };
    let mise = Path::new(base).join("mise");
    vec![mise.clone(), mise.join("bootstrap")]
}

pub fn read(path: &Path) -> Result<Option<LastApplied>> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("failed to read {}", path.display()));
        }
    };
    let mut record: LastApplied = serde_json::from_str(&content)
        .wrap_err_with(|| format!("failed to parse {}", path.display()))?;
    record.path = Some(path.to_path_buf());
    Ok(Some(record))
}

/// The newer of the system and the per-user record. A record that cannot be
/// read is skipped with a warning.
pub fn read_latest() -> Option<LastApplied> {
    latest(
        system_path()
            .into_iter()
            .chain([user_path()])
            .filter_map(|path| match read(&path) {
                Ok(record) => record,
                Err(error) => {
                    warn!("{error:#}");
                    None
                }
            }),
    )
}

/// Like [`read_latest`], but a record that exists and cannot be read is an
/// error rather than skipped, so a reader can tell it from no record at all.
pub fn try_read_latest() -> Result<Option<LastApplied>> {
    let mut records = vec![];
    for path in system_path().into_iter().chain([user_path()]) {
        records.extend(read(&path)?);
    }
    Ok(latest(records))
}

/// The run ID the starting run passed in [`RUN_ID_ENV`], if any.
pub fn run_id_from_env() -> Option<String> {
    std::env::var(RUN_ID_ENV)
        .ok()
        .filter(|value| !value.is_empty())
}

/// The record the bootstrap started with `run_id` wrote, from either
/// location. `None` when neither holds it, for example because another
/// bootstrap has written its own since.
pub fn read_for_run(run_id: &str) -> Option<LastApplied> {
    find_run(system_path().into_iter().chain([user_path()]), run_id)
}

fn find_run(paths: impl IntoIterator<Item = PathBuf>, run_id: &str) -> Option<LastApplied> {
    paths
        .into_iter()
        .filter_map(|path| read(&path).ok().flatten())
        .find(|record| record.run_id.as_deref() == Some(run_id))
}

fn latest(records: impl IntoIterator<Item = LastApplied>) -> Option<LastApplied> {
    records.into_iter().max_by_key(LastApplied::applied_at)
}

/// Write the record, to the system location when that needs no password, and
/// to the user's state directory otherwise. Returns where it went.
pub fn write(record: &LastApplied) -> Result<PathBuf> {
    let mut content = serde_json::to_string_pretty(record)?;
    content.push('\n');
    #[cfg(unix)]
    if let Some(path) = system_path()
        && crate::sudo::elevates_without_prompt()
    {
        // `sudo -n true` working does not mean the helper is allowed too, so
        // the helper itself runs without a prompt and falls back on refusal.
        // Neither shows on the terminal: this comes after the run's follow-up
        match crate::managed_files::write_root_owned_file_quietly(
            &system_directories(),
            &path,
            &content,
        ) {
            Ok(()) => return Ok(path),
            Err(error) => debug!(
                "could not write {}: {error:#}; writing the per-user record",
                path.display()
            ),
        }
    }
    let path = user_path();
    let parent = path.parent().expect("the record path has a parent");
    std::fs::create_dir_all(parent)
        .wrap_err_with(|| format!("failed to create {}", parent.display()))?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    std::io::Write::write_all(&mut temp, content.as_bytes())?;
    temp.persist(&path)
        .wrap_err_with(|| format!("failed to write {}", path.display()))?;
    Ok(path)
}

/// A short age such as `45s`, `12m`, `3h`, or `2d`.
pub fn age(then: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let seconds = (now - then).num_seconds().max(0);
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        3600..86400 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86400),
    }
}

fn current_user() -> String {
    ["USER", "LOGNAME", "USERNAME"]
        .into_iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
        .or_else(|| {
            std::process::Command::new("id")
                .arg("-un")
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .output()
                .ok()
                .filter(|output| output.status.success())
                .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
                .filter(|name| !name.is_empty())
        })
        .unwrap_or_else(|| "unknown".to_string())
}

/// `user@host` of this machine, naming who ran `mise bootstrap remote`.
pub fn controller() -> String {
    let host = std::process::Command::new("hostname")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|host| !host.is_empty());
    match host {
        Some(host) => format!("{}@{host}", current_user()),
        None => current_user(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(time: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(time).unwrap().to_utc()
    }

    fn record() -> LastApplied {
        let mut record = LastApplied::new(
            "2026.11.5",
            at("2026-11-28T10:00:00Z"),
            vec!["mac-ci".to_string()],
            "abc".to_string(),
        );
        record.user = "admin".to_string();
        record.steps = steps_from_plan([
            ("package", ResourceAction::Create),
            ("package", ResourceAction::Noop),
            ("file", ResourceAction::Update),
            ("file", ResourceAction::Unknown),
            ("hook", ResourceAction::Run),
        ]);
        record
    }

    #[test]
    fn counts_steps_by_kind() {
        let record = record();
        assert_eq!(
            record.steps["package"],
            StepCounts {
                changed: 1,
                unchanged: 1,
                unknown: 0
            }
        );
        assert_eq!(
            record.steps["file"],
            StepCounts {
                changed: 1,
                unchanged: 0,
                unknown: 1
            }
        );
        assert_eq!(record.steps["hook"], StepCounts::default());
        assert_eq!(
            record.totals(),
            StepCounts {
                changed: 2,
                unchanged: 1,
                unknown: 1
            }
        );
    }

    #[test]
    fn round_trips_and_keeps_unknown_sources_out() {
        let mut record = record();
        let json = serde_json::to_value(&record).unwrap();
        assert!(json.get("source").is_none());
        assert!(json.get("only").is_none());
        assert!(json.get("path").is_none());
        assert_eq!(json["applied_at"], "2026-11-28T10:00:00.000Z");
        record.source = Some(Source {
            commit: Some("0123456789abcdef".to_string()),
            dirty: Some(true),
            controller: Some("jdx@laptop".to_string()),
        });
        let parsed: LastApplied =
            serde_json::from_str(&serde_json::to_string(&record).unwrap()).unwrap();
        assert_eq!(parsed, record);
    }

    #[test]
    fn finds_only_the_record_of_its_own_run() {
        let dir = tempfile::tempdir().unwrap();
        let system = dir.path().join("system.json");
        let user = dir.path().join("user.json");
        // a newer record from another bootstrap is not this run's
        let mut other = record();
        other.applied_at = "2026-11-28T11:00:00.000Z".to_string();
        other.run_id = Some("other".to_string());
        std::fs::write(&system, serde_json::to_string(&other).unwrap()).unwrap();
        let mut mine = record();
        mine.run_id = Some("mine".to_string());
        std::fs::write(&user, serde_json::to_string(&mine).unwrap()).unwrap();
        let paths = || {
            [
                system.clone(),
                user.clone(),
                dir.path().join("missing.json"),
            ]
        };
        let found = find_run(paths(), "mine").unwrap();
        assert_eq!(found.run_id.as_deref(), Some("mine"));
        assert_eq!(found.path.as_deref(), Some(user.as_path()));
        assert_eq!(find_run(paths(), "gone"), None);
        // a record from a bootstrap no run started has no ID to match
        assert!(
            serde_json::to_value(record())
                .unwrap()
                .get("run_id")
                .is_none()
        );
    }

    #[test]
    fn describes_a_remote_run() {
        let mut record = record();
        record.source = Some(Source {
            commit: Some("0123456789abcdef".to_string()),
            dirty: Some(true),
            controller: Some("jdx@laptop".to_string()),
        });
        assert_eq!(record.short_commit().as_deref(), Some("0123456*"));
        assert_eq!(record.applied_by(), "jdx@laptop");
        assert_eq!(
            record.describe(at("2026-11-28T13:30:00Z")),
            "3h ago (2026-11-28T10:00:00Z) by jdx@laptop with mise 2026.11.5, env mac-ci, commit 0123456*: 2 changed, 1 unchanged, 1 unknown"
        );
        record.source = None;
        assert_eq!(record.applied_by(), "admin");
        assert_eq!(record.short_commit(), None);
        record.steps.clear();
        assert!(
            record
                .describe(at("2026-11-28T13:30:00Z"))
                .ends_with(", env mac-ci: no resource counts")
        );
    }

    #[test]
    fn source_env_assignments() {
        let source = Source {
            commit: Some("abc".to_string()),
            dirty: Some(false),
            controller: None,
        };
        assert_eq!(
            source.env_assignments(),
            vec![
                format!("{SOURCE_COMMIT_ENV}=abc"),
                format!("{SOURCE_DIRTY_ENV}=0")
            ]
        );
    }

    #[test]
    fn a_source_that_changed_while_archived_is_unknown() {
        let source = |commit: &str, dirty| Source {
            commit: Some(commit.to_string()),
            dirty: Some(dirty),
            controller: Some("me@laptop".to_string()),
        };
        assert_eq!(
            source("a", false).unless_changed(&source("a", false)),
            source("a", false)
        );
        let unknown = Source {
            commit: None,
            dirty: None,
            controller: Some("me@laptop".to_string()),
        };
        assert_eq!(
            source("a", false).unless_changed(&source("b", false)),
            unknown
        );
        assert_eq!(
            source("a", false).unless_changed(&source("a", true)),
            unknown
        );
    }

    #[test]
    fn picks_the_newer_record() {
        let older = record();
        let mut newer = record();
        newer.applied_at = "2026-11-28T11:00:00Z".to_string();
        newer.user = "root".to_string();
        assert_eq!(latest([older.clone(), newer.clone()]), Some(newer.clone()));
        assert_eq!(latest([newer.clone(), older]), Some(newer));
        assert_eq!(latest([]), None);

        // two runs in the same second: the stored milliseconds still order
        // them, whichever location is read first
        let first = LastApplied::new("2026.11.5", at_millis(100), vec![], "h".into());
        let mut second = LastApplied::new("2026.11.5", at_millis(900), vec![], "h".into());
        second.user = "root".to_string();
        assert_eq!(
            latest([first.clone(), second.clone()]),
            Some(second.clone())
        );
        assert_eq!(latest([second.clone(), first]), Some(second));
    }

    fn at_millis(millis: u32) -> DateTime<Utc> {
        at("2026-11-28T10:00:00Z") + chrono::Duration::milliseconds(millis.into())
    }

    #[test]
    fn formats_ages() {
        let now = at("2026-11-28T12:00:00Z");
        assert_eq!(age(at("2026-11-28T11:59:15Z"), now), "45s");
        assert_eq!(age(at("2026-11-28T11:48:00Z"), now), "12m");
        assert_eq!(age(at("2026-11-28T09:00:00Z"), now), "3h");
        assert_eq!(age(at("2026-11-26T12:00:00Z"), now), "2d");
        assert_eq!(age(at("2026-11-28T12:00:05Z"), now), "0s");
    }

    #[test]
    fn config_hash_changes_with_content() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("mise.toml");
        std::fs::write(&path, "[tools]\n")?;
        let first = config_hash([path.as_path()]);
        assert_eq!(first, config_hash([path.as_path()]));
        std::fs::write(&path, "[tools]\njq = \"1\"\n")?;
        assert_ne!(first, config_hash([path.as_path()]));
        Ok(())
    }

    #[test]
    fn system_path_is_root_owned_location() {
        if cfg!(target_os = "macos") {
            assert_eq!(
                system_path(),
                Some(PathBuf::from("/var/db/mise/bootstrap/last-applied.json"))
            );
        } else if cfg!(unix) {
            assert_eq!(
                system_path(),
                Some(PathBuf::from("/var/lib/mise/bootstrap/last-applied.json"))
            );
        } else {
            assert_eq!(system_path(), None);
        }
    }
}
