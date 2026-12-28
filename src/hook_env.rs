use std::collections::HashSet;
use std::io::prelude::*;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{collections::BTreeSet, sync::Arc};

use base64::prelude::*;
use eyre::{Result, bail};
use flate2::Compression;
use flate2::write::{ZlibDecoder, ZlibEncoder};
use indexmap::IndexSet;
use itertools::Itertools;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock as Lazy;

use crate::config::{
    Config, DEFAULT_CONFIG_FILENAMES, Settings, SettingsExt, config_file, config_is_on_share,
    moved_to_share, skip_config_on_share,
};
use crate::env::PATH_KEY;
use crate::env_diff::{
    ENV_STATE_VERSION, EnvDiffOperation, EnvDiffPatches, EnvMap, hash_env_value,
    legacy_env_state_version,
};
use crate::hash::hash_to_str;
use crate::shell::Shell;
use crate::{dirs, duration, env, file, hooks, watch_files};

pub mod replay;

/// Why the shell hook ran: before a prompt, or after a directory change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, usage_rs::ValueEnum)]
#[usage(rename_all = "lowercase")]
pub enum HookReason {
    Precmd,
    Chpwd,
}

/// Directory to store per-directory last check timestamps.
/// Timestamps are stored per-directory (using a hash of CWD) so that
/// multiple shells in different directories don't interfere with each other.
static LAST_CHECK_DIR: Lazy<PathBuf> = Lazy::new(|| dirs::STATE.join("hook-env-checks"));
const LAST_UNTRUSTED_CONFIG_WARNING_KEY_ENV: &str = "__MISE_LAST_UNTRUSTED_CONFIG_WARNING_KEY";

/// Get the path to the last check file for a specific directory.
fn last_check_file_for_dir(dir: &Path) -> PathBuf {
    let hash = hash_to_str(&dir.to_string_lossy());
    LAST_CHECK_DIR.join(hash)
}

/// Read the last full check timestamp from the state file for the current directory.
fn read_last_full_check() -> u128 {
    let Some(cwd) = &*dirs::CWD else {
        return 0;
    };
    std::fs::read_to_string(last_check_file_for_dir(cwd))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

/// Write the last full check timestamp to the state file for the current directory.
fn write_last_full_check(timestamp: u128) {
    let Some(cwd) = &*dirs::CWD else {
        return;
    };
    if let Err(e) = file::create_dir_all(&*LAST_CHECK_DIR) {
        trace!("failed to create last check dir: {e}");
        return;
    }
    if let Err(e) = std::fs::write(last_check_file_for_dir(cwd), timestamp.to_string()) {
        trace!("failed to write last check file: {e}");
    }
}

/// Set when [`should_exit_early_fast`] determines a full hook-env run is
/// required because something looks stale.
///
/// [`should_exit_early`] consults this so a run the fast path forced always
/// reaches [`build_session`], which is what rewrites `latest_update`. The two
/// checks are not identical — the fast path also compares config-search
/// directory mtimes, which the slow path has no equivalent for — so without
/// this the slow path could exit early on a run the fast path forced, leaving
/// `latest_update` stale and forcing another full run on the next prompt,
/// forever.
///
/// Both functions run in the same process for a given `mise hook-env`:
/// `should_exit_early_fast` from `cli::run` before config is loaded, and
/// `should_exit_early` from `cli::hook_env::HookEnv::run` after.
static FAST_PATH_FORCED_FULL_RUN: AtomicBool = AtomicBool::new(false);

/// Record that the fast path requires a full run and return `false`, so call
/// sites can `return force_full_run();` in place of a bare `return false`.
fn force_full_run() -> bool {
    FAST_PATH_FORCED_FULL_RUN.store(true, Ordering::Relaxed);
    false
}

/// Convert a SystemTime to milliseconds since Unix epoch
fn mtime_to_millis(mtime: SystemTime) -> u128 {
    mtime
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

pub fn should_show_untrusted_config_warning(config_paths: &[PathBuf]) -> bool {
    env::var(LAST_UNTRUSTED_CONFIG_WARNING_KEY_ENV).unwrap_or_default()
        != current_untrusted_warning_key(config_paths)
}

pub fn mark_untrusted_config_warning_seen(
    shell: &dyn Shell,
    config_paths: &[PathBuf],
) -> Result<()> {
    miseprint!(
        "{}",
        shell.set_env(
            LAST_UNTRUSTED_CONFIG_WARNING_KEY_ENV,
            &current_untrusted_warning_key(config_paths)
        )
    )?;
    Ok(())
}

pub fn clear_untrusted_config_warning(patches: &mut EnvDiffPatches) {
    if has_untrusted_config_warning_marker() {
        patches.push(EnvDiffOperation::Remove(
            LAST_UNTRUSTED_CONFIG_WARNING_KEY_ENV.into(),
        ));
    }
}

fn has_untrusted_config_warning_marker() -> bool {
    env::var(LAST_UNTRUSTED_CONFIG_WARNING_KEY_ENV).is_ok_and(|key| !key.is_empty())
}

/// Keyed on every skipped config, so a newly added or edited untrusted file in
/// the same directory warns again even when the first one is unchanged.
fn current_untrusted_warning_key(config_paths: &[PathBuf]) -> String {
    let cwd = dirs::CWD
        .as_ref()
        .map(|p| canonical_path_key(p))
        .unwrap_or_default();
    let configs = config_paths
        .iter()
        .map(|path| {
            let trust_root = canonical_path_key(&config_file::config_trust_root(path));
            let config_path = canonical_path_key(path);
            let mtime = config_path_mtime_millis(Path::new(&config_path));
            (trust_root, config_path, mtime)
        })
        .collect::<Vec<_>>();

    hash_to_str(&(cwd, configs))
}

fn canonical_path_key(path: &Path) -> String {
    path.canonicalize()
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .to_string()
}

fn config_path_mtime_millis(path: &Path) -> u128 {
    path.metadata()
        .and_then(|m| m.modified())
        .map(mtime_to_millis)
        .unwrap_or_default()
}

pub static PREV_SESSION: Lazy<HookEnvSession> = Lazy::new(|| {
    env::var("__MISE_SESSION")
        .ok()
        .and_then(|s| {
            deserialize(s)
                .map_err(|err| {
                    warn!("error deserializing __MISE_SESSION: {err}");
                    err
                })
                .ok()
        })
        .unwrap_or_default()
});

#[derive(Debug, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
pub struct WatchFilePattern {
    pub root: Option<PathBuf>,
    pub patterns: Vec<String>,
}

impl From<&Path> for WatchFilePattern {
    fn from(path: &Path) -> Self {
        Self {
            root: None,
            patterns: vec![path.to_string_lossy().to_string()],
        }
    }
}

impl From<PathBuf> for WatchFilePattern {
    fn from(path: PathBuf) -> Self {
        // A path is a literal file to watch, never a glob: a `root` would make
        // `get_watch_files` expand it, and a config dir name like `**` (from
        // `conf.d/*/mise.toml` in an untrusted checkout) then walks forever.
        path.as_path().into()
    }
}

/// Fast-path early exit check that can be called BEFORE loading config/tools.
/// This checks basic conditions using only the previous session data.
/// Returns true if we can definitely skip hook-env, false if we need to continue.
pub fn should_exit_early_fast() -> bool {
    // `main` asks before starting the async runtime, and `cli::run` asks again
    // when that answer was no; the second must not repeat the filesystem checks.
    static RESULT: OnceLock<bool> = OnceLock::new();
    *RESULT.get_or_init(check_exit_early_fast)
}

fn check_exit_early_fast() -> bool {
    let args = env::ARGS.read().unwrap();
    if args.len() < 2 || args[1] != "hook-env" {
        return false;
    }
    if has_preclap_logging_flag(&args) {
        return false;
    }
    // Can't exit early if no previous session
    // Check for dir being set as a proxy for "has valid session"
    // (loaded_configs can be empty if there are no config files)
    if PREV_SESSION.dir.is_none() {
        return false;
    }
    // Can't exit early if --force flag is present
    if args.iter().any(|a| a == "--force" || a == "-f") {
        return false;
    }
    if has_untrusted_config_warning_marker() {
        return false;
    }
    // An opted-in tool's update check is due: the full run starts it.
    if crate::tool_update::prompt_check_due() {
        return false;
    }
    // Check if running from precmd for the first time
    // Handle both "--reason=precmd" and "--reason precmd" forms
    let is_precmd = args.iter().any(|a| a == "--reason=precmd")
        || args
            .windows(2)
            .any(|w| w[0] == "--reason" && w[1] == "precmd");
    if is_precmd && !*env::__MISE_ZSH_PRECMD_RUN {
        return false;
    }

    // hook_env.chpwd_only and hook_env.cache_ttl are the only settings this
    // check reads, and loading settings costs more than the rest of it. When
    // the full run that wrote the session found neither set, skip the load:
    // turning either on edits a config file or a MISE_* variable, which the
    // checks below catch, and the resulting full run refreshes the session.
    // Otherwise read them live, so turning one off applies on the next prompt,
    // as it does for a session written before this was recorded.
    let (chpwd_only, cache_ttl_ms) = if PREV_SESSION.hook_env_shortcuts_unset {
        (false, 0)
    } else {
        let settings = Settings::get();
        let cache_ttl_ms = duration::parse_duration(&settings.hook_env.cache_ttl)
            .map(|d| d.as_millis())
            .inspect_err(|e| warn!("invalid hook_env.cache_ttl setting: {e}"))
            .unwrap_or(0);
        (settings.hook_env.chpwd_only, cache_ttl_ms)
    };

    // Compute TTL window check only if cache_ttl is enabled (avoid unnecessary file read)
    let (now, within_ttl_window) = if cache_ttl_ms > 0 {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let last_full_check = read_last_full_check();
        (now, now.saturating_sub(last_full_check) < cache_ttl_ms)
    } else {
        (0, false)
    };

    // Can't exit early if directory changed
    if dir_change().is_some() || shell_setup_pending() {
        return false;
    }
    // Can't exit early if MISE_ env vars changed (cheap in-memory hash comparison)
    if have_mise_env_vars_been_modified() {
        return false;
    }

    // chpwd_only mode: skip on precmd if directory hasn't changed
    // This significantly reduces stat operations on slow filesystems like NFS
    // Note: We check this AFTER env var check since that's cheap (no I/O)
    if chpwd_only && is_precmd {
        trace!("chpwd_only enabled, skipping precmd hook-env");
        return true;
    }

    // Cache TTL check: if within the TTL window, skip all stat operations
    // This is useful for slow filesystems like NFS where stat calls are expensive
    if within_ttl_window {
        trace!("within cache TTL, skipping filesystem checks");
        return true;
    }

    // A stale session returns via force_full_run() so the slow path knows this
    // run must reach build_session and refresh the session. A file moved in
    // keeps its old mtime, so the slow path would not see it as modified;
    // record it so its watch_files hook still runs.
    if PREV_SESSION.files_changed(watch_files::add_modified_file)
        || PREV_SESSION.deps_sources_changed()
        || PREV_SESSION.flake_changed()
        || PREV_SESSION.deps_reminder_due()
    {
        return force_full_run();
    }
    // Filesystem checks passed - update the last check timestamp so subsequent
    // prompts can benefit from the TTL cache without repeating these checks
    if cache_ttl_ms > 0 {
        write_last_full_check(now);
    }
    true
}

/// Whether the session the shell exported still describes this process: the
/// same directory, the same `MISE_*` variables, and nothing it was built from
/// changed on disk. The environment `hook-env` gave the shell is then the one
/// mise would build here. Unlike the `hook-env` fast path this always checks
/// the files: `hook_env.chpwd_only` and `hook_env.cache_ttl` trade freshness
/// for fewer stats at the prompt, and a caller that would otherwise load the
/// whole config saves time either way.
pub fn session_is_current() -> bool {
    PREV_SESSION.dir.is_some()
        && PREV_SESSION.dir == *dirs::CWD
        && !have_mise_env_vars_been_modified()
        && !has_untrusted_config_warning_marker()
        && !PREV_SESSION.files_changed(drop)
        && !PREV_SESSION.flake_changed()
}

/// Check if hook-env can exit early after config is loaded.
/// This is called after the fast-path check and handles cases that need
/// the full config (watch_files, hook scheduling).
pub fn should_exit_early(
    watch_files: impl IntoIterator<Item = WatchFilePattern>,
    reason: Option<HookReason>,
) -> bool {
    // Force hook-env to run at least once from precmd after activation
    // This catches PATH modifications from shell initialization (e.g., path_helper in zsh)
    if reason == Some(HookReason::Precmd) && !*env::__MISE_ZSH_PRECMD_RUN {
        trace!("__MISE_ZSH_PRECMD_RUN=0 and reason=precmd, forcing hook-env to run");
        return false;
    }
    if has_untrusted_config_warning_marker() {
        return false;
    }
    // Schedule hooks on directory change (can't do this in fast-path)
    if schedule_dir_change_hooks() || shell_setup_pending() {
        return false;
    }
    // Check full watch_files list from config (may include more than config files)
    let watch_files = match get_watch_files(watch_files) {
        Ok(w) => w,
        Err(e) => {
            warn!("error getting watch files: {e}");
            return false;
        }
    };
    if have_files_been_modified(watch_files) {
        return false;
    }
    if have_mise_env_vars_been_modified() {
        return false;
    }
    if PREV_SESSION.skipped_include_readable()
        || PREV_SESSION.deps_sources_changed()
        || PREV_SESSION.flake_changed()
        || PREV_SESSION.deps_reminder_due()
    {
        return false;
    }
    // The fast path already decided this run is necessary. Check it only after
    // the slow-path checks above, since they also record modified watch files
    // and schedule hooks as side effects.
    if FAST_PATH_FORCED_FULL_RUN.load(Ordering::Relaxed) {
        trace!("fast-path forced a full run, not exiting early");
        return false;
    }
    trace!("early-exit");
    true
}

/// Schedules the leave, cd, and enter hooks when the directory differs from the
/// previous session's, including the first run after activation. Returns whether
/// it scheduled them.
pub fn schedule_dir_change_hooks() -> bool {
    if dir_change().is_none() {
        return false;
    }
    hooks::schedule_hook(hooks::Hooks::Leave);
    hooks::schedule_hook(hooks::Hooks::Cd);
    hooks::schedule_hook(hooks::Hooks::Enter);
    true
}

/// Whether this run has to set up what `hook-env --env-only` left out.
fn shell_setup_pending() -> bool {
    PREV_SESSION.env_only && !replay::env_only_requested()
}

/// Starts a `hook-env` that sets up aliases and hooks too, with what `--env-only` runs before it
/// left to do.
pub fn start_whole_shell_run() {
    replay::set_up_whole_shell();
    for file in &PREV_SESSION.pending_files {
        watch_files::add_modified_file(file.clone());
    }
}

/// The configs the shell was last set up for, which this run compares its own with to find the
/// hooks to run.
pub(crate) fn previous_configs() -> &'static IndexSet<PathBuf> {
    if shell_setup_pending() {
        &PREV_SESSION.entered_configs
    } else {
        &PREV_SESSION.loaded_configs
    }
}

pub(crate) fn dir_change() -> Option<(Option<PathBuf>, PathBuf)> {
    let previous = if shell_setup_pending() {
        &PREV_SESSION.entered
    } else {
        &PREV_SESSION.dir
    };
    match (previous, &*dirs::CWD) {
        (Some(old), Some(new)) if old != new => {
            trace!("dir change: {:?} -> {:?}", old, new);
            Some((Some(old.clone()), new.clone()))
        }
        (None, Some(new)) => {
            trace!("dir change: None -> {:?}", new);
            Some((None, new.clone()))
        }
        _ => None,
    }
}

fn have_files_been_modified(watch_files: BTreeSet<PathBuf>) -> bool {
    if let Some(p) = PREV_SESSION
        .loaded_configs
        .iter()
        .find(|p| PREV_SESSION.moved_to_share(p) || !p.exists())
    {
        trace!("config deleted: {}", p.display());
        return true;
    }
    // check the files to see if they've been altered
    let mut modified = false;
    let known: HashSet<&PathBuf> = PREV_SESSION.files().collect();
    for fp in &watch_files {
        // Gone, as far as safe mode is concerned, and looking at it would contact the server.
        if PREV_SESSION.moved_to_share(fp) {
            trace!("file moved to a network share: {:?}", fp);
            modified = true;
            watch_files::add_modified_file(fp.clone());
            continue;
        }
        if let Ok(mtime) = fp.metadata().and_then(|m| m.modified()) {
            if mtime_to_millis(mtime) > PREV_SESSION.latest_update {
                trace!("file modified: {:?}", fp);
                modified = true;
                watch_files::add_modified_file(fp.clone());
            }
        } else if known.contains(fp) && !fp.exists() {
            // One the session does not know was not there then either.
            trace!("file deleted: {:?}", fp);
            modified = true;
            watch_files::add_modified_file(fp.clone());
        }
    }
    // A file named before it existed counts once it is there, whatever its time is.
    for fp in PREV_SESSION
        .watch_patterns
        .iter()
        .filter(|pattern| pattern.root.is_none())
        .flat_map(|pattern| pattern.new_matches(&known))
    {
        trace!("file added: {:?}", fp);
        modified = true;
        watch_files::add_modified_file(fp);
    }
    if !modified {
        trace!("watch files unmodified");
    }
    modified
}

fn has_preclap_logging_flag(args: &[String]) -> bool {
    args.iter().any(|arg| {
        matches!(arg.as_str(), "-q" | "--quiet" | "--silent" | "--log-level")
            || arg.starts_with("--log-level=")
    })
}

fn have_mise_env_vars_been_modified() -> bool {
    get_mise_env_vars_hashed() != PREV_SESSION.env_var_hash
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct HookEnvSession {
    /// See [`ENV_STATE_VERSION`]. Decides how `env` is compared.
    #[serde(default = "legacy_env_state_version")]
    pub v: u32,
    pub loaded_tools: IndexSet<String>,
    #[serde(with = "session_paths")]
    pub loaded_configs: IndexSet<PathBuf>,
    #[serde(with = "session_paths")]
    pub config_paths: IndexSet<PathBuf>,
    /// Env var name to [`hash_env_value`] digest (plaintext in a version 1 session). Values
    /// are only compared, so they are not stored.
    pub env: EnvMap,
    #[serde(default)]
    pub aliases: indexmap::IndexMap<String, String>,
    /// Files accessed by tera template functions (read_file, hash_file, etc.)
    /// that should be watched for changes.
    #[serde(default, with = "session_paths")]
    pub tera_files: Vec<PathBuf>,
    /// Resolved file paths from [[watch_files]] config patterns and env plugin watch_files.
    /// Stored so the fast-path can detect changes without loading config.
    #[serde(default, with = "session_paths")]
    pub watch_files: Vec<PathBuf>,
    /// Which of the files above led to a network share when the session was written, in safe
    /// mode on Windows. See [`HookEnvSession::moved_to_share`].
    #[serde(default, with = "session_paths", skip_serializing_if = "Vec::is_empty")]
    pub(crate) on_share: Vec<PathBuf>,
    /// The [[watch_files]] patterns behind `watch_files`. The fast path matches
    /// them again, so a file created later is noticed wherever it appears,
    /// without comparing directory mtimes that unrelated files would also change.
    #[serde(default)]
    pub watch_patterns: Vec<WatchPattern>,
    /// The local includes that safe mode skipped, whose files may still appear. A session from
    /// an older mise lists only the missing ones here.
    #[serde(default, with = "session_paths")]
    missing_includes: Vec<PathBuf>,
    /// The sources of the `auto = true` deps providers that the staleness
    /// warning checked, so a change to one warns at the next prompt.
    #[serde(default)]
    deps_sources: Option<DepsSources>,
    /// What decides whether the flake shell in the environment still holds.
    #[serde(default)]
    pub flake: Option<crate::flake::Watch>,
    /// Directories of the original PATH that the flake shell put in its own order.
    #[serde(default, with = "session_paths")]
    pub flake_moved: Vec<PathBuf>,
    /// When to repeat the stale deps warning, in milliseconds since the epoch.
    #[serde(default)]
    deps_reminder_at: Option<u128>,
    #[serde(default, with = "session_paths::option")]
    dir: Option<PathBuf>,
    env_var_hash: String,
    latest_update: u128,
    /// Whether the last run was `hook-env --env-only`, which leaves the shell's aliases and
    /// hooks for the next normal run.
    #[serde(default)]
    env_only: bool,
    /// With `env_only`, the directory of the last normal run, if the shell had one.
    #[serde(default, with = "session_paths::option")]
    entered: Option<PathBuf>,
    /// With `env_only`, the configs of that run, whose hooks the shell ran.
    #[serde(default, with = "session_paths")]
    entered_configs: IndexSet<PathBuf>,
    /// With `env_only`, the files that changed since that run, whose `[[watch_files]]` tasks the
    /// next normal run has to run.
    #[serde(default, with = "session_paths")]
    pending_files: BTreeSet<PathBuf>,
    /// Whether the full run that wrote this session found `hook_env.chpwd_only`
    /// off and `hook_env.cache_ttl` unset, which lets the fast path skip
    /// loading settings. False in sessions from older mise versions.
    #[serde(default)]
    hook_env_shortcuts_unset: bool,
}

impl HookEnvSession {
    /// The files the session was built from: the loaded configs, the files a template read and
    /// the `[[watch_files]]` matches.
    fn files(&self) -> impl Iterator<Item = &PathBuf> {
        self.loaded_configs
            .iter()
            .chain(&self.tera_files)
            .chain(&self.watch_files)
    }

    /// The identity of each file the session was built from, as it is now.
    ///
    /// [`Self::files_changed`] knows an edited file by a modification time later than the
    /// session's. A file put in place with an earlier one (`cp -p`, a restored backup, an
    /// unpacked archive) passes that check, and the prompt would not load it either, but a run
    /// that has no session does. What stands in for such a run is therefore tied to the files
    /// it was made from. The change time is included because writing a file always moves it,
    /// whatever the modification time is set to afterwards.
    pub fn file_signatures(&self) -> String {
        hash_to_str(
            &self
                .files()
                .map(|path| {
                    // Not looked at once it leads to a network share, see `moved_to_share`.
                    let stat = (!self.moved_to_share(path))
                        .then(|| path.metadata().ok())
                        .flatten();
                    (path, stat.map(|stat| file_identity(path, &stat)))
                })
                .collect::<Vec<_>>(),
        )
    }

    /// Records that this run set no aliases and ran no hooks, so the next normal run has to.
    pub fn leave_setup_pending(&mut self) {
        self.env_only = true;
        let (dir, configs) = if PREV_SESSION.env_only {
            (&PREV_SESSION.entered, &PREV_SESSION.entered_configs)
        } else {
            (&PREV_SESSION.dir, &PREV_SESSION.loaded_configs)
        };
        self.entered.clone_from(dir);
        self.entered_configs.clone_from(configs);
        self.pending_files = watch_files::modified_files();
        self.pending_files
            .extend(PREV_SESSION.pending_files.iter().cloned());
    }

    /// When the newest of the session's files last changed, in milliseconds since the epoch.
    /// On unix that includes a change that kept the file's modification time.
    fn last_change(&self) -> u128 {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            self.files()
                .filter(|path| !self.moved_to_share(path))
                .filter_map(|path| path.metadata().ok())
                .map(|stat| {
                    let secs = u128::try_from(stat.ctime()).unwrap_or(0);
                    let nanos = u128::try_from(stat.ctime_nsec()).unwrap_or(0);
                    secs * 1000 + nanos / 1_000_000
                })
                .fold(self.latest_update, u128::max)
        }
        #[cfg(not(unix))]
        self.latest_update
    }

    /// Whether the files the session was built from have changed since: a loaded
    /// config, a file a template read, a `[[watch_files]]` match, the trust state,
    /// the data directory, or a place a config file could appear. `new_watch_match`
    /// gets each file that now matches a `[[watch_files]]` pattern and did not
    /// when the session was written.
    fn files_changed(&self, mut new_watch_match: impl FnMut(PathBuf)) -> bool {
        // A stale file must not skip the new-match check below, or a file moved in
        // at the same time would never be recorded for its hook.
        let stale = self.files().any(|path| self.file_changed(path));
        if !self.watch_patterns.is_empty() {
            let known: HashSet<&PathBuf> = self.watch_files.iter().collect();
            let new_matches: Vec<PathBuf> = self
                .watch_patterns
                .iter()
                .flat_map(|p| p.new_matches(&known))
                .collect();
            if !new_matches.is_empty() {
                new_matches.into_iter().for_each(&mut new_watch_match);
                return true;
            }
        }
        if stale || self.skipped_include_readable() || self.trust_state_dirs_modified() {
            return true;
        }
        // Check if data dir has been modified (new tools installed, etc.)
        // The session lists it as a watch file when it existed, so `stale` covers one that
        // was deleted. One that never existed is not a change: nothing is installed yet.
        if let Ok(metadata) = dirs::DATA.metadata()
            && let Ok(modified) = metadata.modified()
            && mtime_to_millis(modified) > self.latest_update
        {
            return true;
        }
        // Check if any directory in the config search path has been modified
        // This catches new config files created anywhere in the hierarchy.
        // The slow path has no equivalent check, which is exactly why the
        // FAST_PATH_FORCED_FULL_RUN handshake exists.
        config_search_mtimes()
            .into_iter()
            .any(|(_, modified)| mtime_to_millis(modified) > self.latest_update)
    }

    /// Whether an include that safe mode skipped can be read now, also through a link that was
    /// changed.
    fn skipped_include_readable(&self) -> bool {
        self.missing_includes
            .iter()
            .any(|path| crate::config::include_is_readable_now(path))
    }

    /// Whether the files behind the deps sources the session recorded changed:
    /// one was edited, added or removed. They are fingerprinted rather than
    /// compared with `latest_update`, so a source dated in the future cannot
    /// hide a later edit to a config file.
    fn deps_sources_changed(&self) -> bool {
        let Some(deps) = &self.deps_sources else {
            return false;
        };
        let changed =
            crate::deps::source_fingerprint(&deps.paths, &deps.patterns) != deps.fingerprint;
        if changed {
            trace!("deps sources changed");
        }
        changed
    }

    /// Whether the project's flake shell was prepared again, or a file it was made
    /// from changed. Compares file stamps only.
    fn flake_changed(&self) -> bool {
        let changed = self.flake.as_ref().is_some_and(|flake| flake.changed());
        if changed {
            trace!("flake shell changed");
        }
        changed
    }

    /// Whether it is time to repeat the stale deps warning, which takes a full run
    /// to check that a provider is still stale.
    fn deps_reminder_due(&self) -> bool {
        self.deps_reminder_at
            .is_some_and(|at| mtime_to_millis(SystemTime::now()) >= at)
    }

    fn trust_state_dirs_modified(&self) -> bool {
        for path in [&*dirs::TRUSTED_CONFIGS, &*dirs::IGNORED_CONFIGS] {
            if self.watch_files.iter().any(|p| p == path) {
                continue;
            }
            if let Ok(metadata) = path.metadata()
                && let Ok(modified) = metadata.modified()
                && mtime_to_millis(modified) > self.latest_update
            {
                trace!("trust state dir modified: {:?}", path);
                return true;
            }
        }
        false
    }

    /// Whether `path`, one of the files the session was built from, was edited or removed since.
    fn file_changed(&self, path: &Path) -> bool {
        self.moved_to_share(path)
            || match path.metadata() {
                Ok(metadata) => metadata
                    .modified()
                    .is_ok_and(|modified| mtime_to_millis(modified) > self.latest_update),
                Err(_) => !path.exists(),
            }
    }

    /// Whether safe mode must not look at `path` because it became a link to a network share
    /// since the session was written, say by a checkout. That is a change like any other: the
    /// full run it leads to skips the file. A file that was on a share already is one the
    /// user's own config names, and counting it would make every prompt run in full.
    pub(crate) fn moved_to_share(&self, path: &Path) -> bool {
        config_is_on_share(path) && !self.on_share.iter().any(|known| known == path)
    }
}

/// Tells a file from the one that was at its path before.
#[cfg(unix)]
fn file_identity(_path: &Path, stat: &std::fs::Metadata) -> impl std::hash::Hash + use<> {
    use std::os::unix::fs::MetadataExt;
    (
        stat.ino(),
        stat.size(),
        (stat.mtime(), stat.mtime_nsec()),
        (stat.ctime(), stat.ctime_nsec()),
    )
}

/// Windows has a change time too, but the standard library does not offer it, so a file is
/// known by what it holds. Config, dotenv and script files are small; a larger watched file
/// goes by its times and size alone.
#[cfg(not(unix))]
fn file_identity(path: &Path, stat: &std::fs::Metadata) -> impl std::hash::Hash + use<> {
    const MAX_READ: u64 = 1024 * 1024;
    let content = (stat.is_file() && stat.len() <= MAX_READ)
        .then(|| std::fs::read(path).ok())
        .flatten();
    (
        stat.len(),
        stat.modified().ok(),
        stat.created().ok(),
        content,
    )
}

/// Deps sources as configured, which stay few however many files they cover,
/// and a fingerprint of the files they covered when the session was written.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct DepsSources {
    #[serde(with = "session_paths")]
    paths: Vec<PathBuf>,
    patterns: Vec<String>,
    fingerprint: String,
}

/// A [[watch_files]] pattern, and the directory it is relative to if it has one.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchPattern {
    #[serde(default, with = "session_paths::option")]
    root: Option<PathBuf>,
    pattern: String,
}

impl WatchPattern {
    /// The files the pattern now matches that the session did not know about.
    fn new_matches(&self, known: &HashSet<&PathBuf>) -> Vec<PathBuf> {
        match &self.root {
            Some(root) => watch_files::glob(root, std::slice::from_ref(&self.pattern))
                .map(|matches| matches.into_iter().filter(|m| !known.contains(m)).collect())
                .unwrap_or_default(),
            None => {
                let path = PathBuf::from(&self.pattern);
                // A known path is not looked at: it can lead to a network share by now.
                if !known.contains(&path) && path.exists() {
                    vec![path]
                } else {
                    Vec::new()
                }
            }
        }
    }
}

/// A path in `__MISE_SESSION`. serde refuses a path that is not valid UTF-8,
/// which a file name on unix need not be. It is kept as raw bytes rather than
/// lossily because the next run has to find the same file again.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum SessionPath {
    Utf8(String),
    Bytes(Vec<u8>),
}

impl From<&PathBuf> for SessionPath {
    fn from(path: &PathBuf) -> Self {
        #[cfg(unix)]
        use std::os::unix::ffi::OsStrExt;
        match path.to_str() {
            Some(path) => Self::Utf8(path.to_string()),
            #[cfg(unix)]
            None => Self::Bytes(path.as_os_str().as_bytes().to_vec()),
            #[cfg(not(unix))]
            None => Self::Utf8(path.to_string_lossy().to_string()),
        }
    }
}

impl From<SessionPath> for PathBuf {
    fn from(path: SessionPath) -> Self {
        #[cfg(unix)]
        use std::os::unix::ffi::OsStringExt;
        match path {
            SessionPath::Utf8(path) => path.into(),
            #[cfg(unix)]
            SessionPath::Bytes(path) => std::ffi::OsString::from_vec(path).into(),
            #[cfg(not(unix))]
            SessionPath::Bytes(path) => String::from_utf8_lossy(&path).to_string().into(),
        }
    }
}

mod session_paths {
    use super::*;
    use serde::{Deserializer, Serializer};

    pub(crate) fn serialize<'a, S: Serializer>(
        paths: impl IntoIterator<Item = &'a PathBuf>,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_seq(paths.into_iter().map(SessionPath::from))
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>, T: FromIterator<PathBuf>>(
        deserializer: D,
    ) -> std::result::Result<T, D::Error> {
        let paths = Vec::<SessionPath>::deserialize(deserializer)?;
        Ok(paths.into_iter().map(PathBuf::from).collect())
    }

    pub(crate) mod option {
        use super::*;

        pub(crate) fn serialize<S: Serializer>(
            path: &Option<PathBuf>,
            serializer: S,
        ) -> std::result::Result<S::Ok, S::Error> {
            path.as_ref().map(SessionPath::from).serialize(serializer)
        }

        pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
            deserializer: D,
        ) -> std::result::Result<Option<PathBuf>, D::Error> {
            let path = Option::<SessionPath>::deserialize(deserializer)?;
            Ok(path.map(PathBuf::from))
        }
    }
}

pub fn serialize<T: serde::Serialize>(obj: &T) -> Result<String> {
    let mut gz = ZlibEncoder::new(Vec::new(), Compression::fast());
    gz.write_all(&rmp_serde::to_vec_named(obj)?)?;
    Ok(BASE64_STANDARD_NO_PAD.encode(gz.finish()?))
}

pub(crate) fn deserialize<T: serde::de::DeserializeOwned>(raw: String) -> Result<T> {
    let mut writer = Vec::new();
    let mut decoder = ZlibDecoder::new(writer);
    let bytes = BASE64_STANDARD_NO_PAD.decode(raw)?;
    decoder.write_all(&bytes[..])?;
    writer = decoder.finish()?;
    Ok(rmp_serde::from_slice(&writer[..])?)
}

/// Fingerprints which config files there are to find, so that one is noticed when it appears
/// whatever its modification time is.
fn discovered_configs() -> String {
    let global: Vec<_> = [&*dirs::CONFIG, &*dirs::SYSTEM_CONFIG]
        .into_iter()
        .flat_map(|dir| [dir.to_path_buf(), dir.join("conf.d")])
        .map(|dir| dir.metadata().and_then(|stat| stat.modified()).ok())
        .collect();
    hash_to_str(&(config_search_mtimes(), global, Settings::get().env_files()))
}

/// Collect paths and mtimes for the places a config file could appear or change.
/// Used by both `should_exit_early_fast` and `build_session` to avoid divergence.
///
/// For an ancestor directory itself this is the mtime of each candidate config
/// file that exists there, not the directory's mtime: unrelated files come and
/// go in directories like `~` (zsh's `.zsh_history.LOCK` with `share_history`,
/// editor swap files), and each one would otherwise force a full run at every
/// prompt. Config subdirectories such as `.config/mise` are still compared by
/// directory mtime, since a file added to one changes that directory's mtime.
fn config_search_mtimes() -> Vec<(PathBuf, SystemTime)> {
    let mut mtimes = Vec::new();
    if let Some(cwd) = &*dirs::CWD
        && let Ok(ancestor_dirs) = file::all_dirs(cwd, &env::MISE_CEILING_PATHS)
    {
        let config_paths = DEFAULT_CONFIG_FILENAMES
            .iter()
            .map(String::as_str)
            .unique()
            .collect::<Vec<_>>();
        let config_subdirs = config_paths
            .iter()
            .map(|p| Path::new(p).parent().and_then(|p| p.to_str()).unwrap_or(""))
            .unique()
            .collect::<Vec<_>>();
        for dir in ancestor_dirs {
            // `Config::watch_files` only lists lockfiles that exist, so a new one
            // is noticed here. The names for the active environments are finite,
            // so stat them rather than scanning the directory.
            for path in crate::lockfile::active_lockfile_paths_in_dir(&dir) {
                if skip_config_on_share(&path) {
                    continue;
                }
                if let Ok(Ok(modified)) = path.metadata().map(|m| m.modified()) {
                    mtimes.push((path, modified));
                }
            }
            for name in &config_paths {
                if !Path::new(name)
                    .parent()
                    .is_none_or(|p| p.as_os_str().is_empty())
                {
                    continue;
                }
                // The names are glob patterns (literal names are glob-escaped),
                // so a name with metacharacters is matched, not statted.
                let matches: Vec<PathBuf> = if name.contains(['*', '?', '[']) {
                    crate::config::project_glob_in_dir(&dir, name).unwrap_or_default()
                } else {
                    vec![dir.join(name)]
                };
                for path in matches {
                    if skip_config_on_share(&path) {
                        continue;
                    }
                    if let Ok(Ok(modified)) = path.metadata().map(|m| m.modified()) {
                        mtimes.push((path, modified));
                    }
                }
            }
            for subdir in &config_subdirs {
                if subdir.is_empty() {
                    continue;
                }
                // `conf.d/*` names the folder fragments: a file added to one
                // changes that folder's mtime, not conf.d's.
                let check_dirs = if subdir.contains(['*', '?', '[']) {
                    crate::config::project_glob_in_dir(&dir, subdir).unwrap_or_default()
                } else {
                    vec![dir.join(subdir)]
                };
                for check_dir in check_dirs {
                    if skip_config_on_share(&check_dir) {
                        continue;
                    }
                    if let Ok(Ok(modified)) = check_dir.metadata().map(|m| m.modified()) {
                        mtimes.push((check_dir, modified));
                    }
                }
            }
        }
    }
    mtimes
}

pub async fn build_session(
    config: &Arc<Config>,
    env: EnvMap,
    aliases: indexmap::IndexMap<String, String>,
    loaded_tools: IndexSet<String>,
    watch_files: BTreeSet<WatchFilePattern>,
    deps_sources: crate::deps::SourceWatch,
    config_paths: IndexSet<PathBuf>,
) -> Result<HookEnvSession> {
    let mut max_modtime = UNIX_EPOCH;
    let watch_patterns: Vec<WatchPattern> = watch_files
        .iter()
        .flat_map(|wfp| {
            wfp.patterns.iter().map(|pattern| WatchPattern {
                root: wfp.root.clone(),
                pattern: pattern.clone(),
            })
        })
        .collect();
    let mut resolved_watch_files = get_watch_files(watch_files)?;
    // A file named before it exists would count as deleted at each check. Its pattern above
    // notices when it is there.
    resolved_watch_files.retain(|path| moved_to_share(path) || path.exists());
    // A checkout can turn a file mise loaded into a link while mise runs, see `moved_to_share`.
    for cf in resolved_watch_files
        .iter()
        .filter(|path| !moved_to_share(path))
    {
        if let Ok(Ok(modified)) = cf.metadata().map(|m| m.modified()) {
            max_modtime = std::cmp::max(modified, max_modtime);
        }
    }

    // Include tera template files in max_modtime so latest_update reflects
    // their mtimes even when watch_files comes from env_cache
    for tf in &config.tera_files {
        if let Ok(Ok(modified)) = tf.metadata().map(|m| m.modified()) {
            max_modtime = std::cmp::max(modified, max_modtime);
        }
    }

    // Keep latest_update aligned with the fast-path checks so a full hook-env run
    // can stabilize subsequent prompts instead of repeatedly falling back.
    if let Ok(Ok(modified)) = dirs::DATA.metadata().map(|m| m.modified()) {
        max_modtime = std::cmp::max(modified, max_modtime);
    }
    for (_, modified) in config_search_mtimes() {
        max_modtime = std::cmp::max(modified, max_modtime);
    }

    let included_paths: Vec<PathBuf> = config
        .config_files
        .values()
        .flat_map(|cf| cf.included_paths())
        .chain(config.referenced_config_paths())
        .collect();
    // A remote include is stored in a cache file that is rewritten when it
    // refreshes. It is checked on every prompt like any loaded config, so
    // latest_update has to cover it or one refresh would make every later
    // prompt run in full.
    for path in included_paths.iter().filter(|path| !moved_to_share(path)) {
        if let Ok(Ok(modified)) = path.metadata().map(|m| m.modified()) {
            max_modtime = std::cmp::max(modified, max_modtime);
        }
    }
    let loaded_configs: IndexSet<PathBuf> = config
        .config_files
        .keys()
        .cloned()
        .chain(included_paths)
        .collect();

    let settings = Settings::get();
    let cache_ttl_ms = duration::parse_duration(&settings.hook_env.cache_ttl)
        .map(|d| d.as_millis())
        .inspect_err(|e| warn!("invalid hook_env.cache_ttl setting: {e}"))
        .unwrap_or(0);
    // Update the last full check timestamp (only if cache_ttl feature is enabled)
    if cache_ttl_ms > 0 {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        write_last_full_check(now);
    }

    let on_share = files_on_share(
        loaded_configs
            .iter()
            .chain(&config.tera_files)
            .chain(&resolved_watch_files),
    );

    Ok(HookEnvSession {
        v: ENV_STATE_VERSION,
        on_share,
        dir: dirs::CWD.clone(),
        env_var_hash: get_mise_env_vars_hashed(),
        env: env
            .into_iter()
            .map(|(k, v)| (k, hash_env_value(&v)))
            .collect(),
        aliases,
        tera_files: config.tera_files.clone(),
        watch_files: resolved_watch_files.into_iter().collect(),
        watch_patterns,
        missing_includes: crate::config::skipped_include_files(),
        deps_reminder_at: deps_sources
            .remind_after
            .map(|after| mtime_to_millis(SystemTime::now()).saturating_add(after.as_millis())),
        deps_sources: (!deps_sources.is_empty()).then(|| DepsSources {
            fingerprint: deps_sources.fingerprint,
            paths: deps_sources.paths.into_iter().collect(),
            patterns: deps_sources.patterns.into_iter().collect(),
        }),
        flake: None,
        flake_moved: vec![],
        loaded_configs,
        loaded_tools,
        config_paths,
        latest_update: mtime_to_millis(max_modtime),
        env_only: false,
        entered: None,
        entered_configs: IndexSet::new(),
        pending_files: BTreeSet::new(),
        hook_env_shortcuts_unset: !settings.hook_env.chpwd_only && cache_ttl_ms == 0,
    })
}

/// Which of `files` a session records as being on a share. One that moved there after it was
/// loaded is left out, so that it counts as changed at the next prompt instead of being looked at.
pub(crate) fn files_on_share<'a>(files: impl Iterator<Item = &'a PathBuf>) -> Vec<PathBuf> {
    files
        .filter(|path| config_is_on_share(path) && !moved_to_share(path))
        .cloned()
        .collect()
}

pub(crate) fn get_watch_files(
    watch_files: impl IntoIterator<Item = WatchFilePattern>,
) -> Result<BTreeSet<PathBuf>> {
    let mut watches = BTreeSet::new();
    if dirs::DATA.exists() {
        watches.insert(dirs::DATA.to_path_buf());
    }
    if dirs::TRUSTED_CONFIGS.exists() {
        watches.insert(dirs::TRUSTED_CONFIGS.to_path_buf());
    }
    if dirs::IGNORED_CONFIGS.exists() {
        watches.insert(dirs::IGNORED_CONFIGS.to_path_buf());
    }
    for (root, patterns) in &watch_files.into_iter().chunk_by(|wfp| wfp.root.clone()) {
        if let Some(root) = root {
            let patterns = patterns.flat_map(|wfp| wfp.patterns).collect::<Vec<_>>();
            watches.extend(watch_files::glob(&root, &patterns)?);
        } else {
            watches.extend(patterns.flat_map(|wfp| wfp.patterns).map(PathBuf::from));
        }
    }

    Ok(watches)
}

/// gets a hash of all MISE_ environment variables, and of pitchfork's variables
/// that the exported daemon URLs are built from
fn get_mise_env_vars_hashed() -> String {
    let env_vars: Vec<(&String, &String)> = env::PRISTINE_ENV
        .deref()
        .iter()
        .filter(|(k, _)| k.starts_with("MISE_"))
        .sorted()
        .collect();
    // Read as the URLs are built, from the process environment: the pristine
    // one leaves out a variable that mise's own `[env]` exported.
    let proxy_env = crate::daemons::urls::PROXY_ENV.map(|key| env::var(key).ok());
    hash_to_str(&(env_vars, proxy_env))
}

pub fn clear_old_env_patches(shell: &dyn Shell) -> EnvDiffPatches {
    let mut patches = env::__MISE_DIFF.reverse().to_patches();

    // For fish shell, filter out PATH operations from the reversed diff because
    // fish has its own PATH management that conflicts with ours.
    if shell.to_string() == "fish" {
        patches.retain(|p| match p {
            EnvDiffOperation::Add(k, _)
            | EnvDiffOperation::Change(k, _)
            | EnvDiffOperation::Remove(k) => k != &*PATH_KEY,
        });
        // Fish also needs PATH restored during deactivation
        let new_path = compute_deactivated_path();
        patches.push(EnvDiffOperation::Change(PATH_KEY.to_string(), new_path));
    } else {
        // For non-fish shells, we need to preserve user-added paths while removing mise paths
        let new_path = compute_deactivated_path();
        patches.push(EnvDiffOperation::Change(PATH_KEY.to_string(), new_path));
    }
    patches
}

/// Names the directory of the mise executable when activation added it to PATH.
pub const ACTIVATE_DIR_KEY: &str = "__MISE_ACTIVATE_DIR";

/// Set by a saved Nushell module around the `mise deactivate` that resets an
/// inherited activation, when the module does not add the mise directory itself.
pub const RESET_KEY: &str = "__MISE_RESET";

/// Take the directory activation added for the mise executable back off PATH.
///
/// Only `mise deactivate` does this. [`clear_old_env_patches`] also runs inside
/// `hook-env` and at the start of a re-activation, where the session stays
/// activated and the directory has to remain.
pub fn remove_activate_dir(patches: &mut EnvDiffPatches) {
    let original = env::__MISE_ORIG_PATH.as_deref().unwrap_or_default();
    let original = crate::windows_posix::orig_path_for_windows(original);
    patch_activate_dir(patches, |path, dir| {
        without_added_entry(path, &original, dir)
    });
}

/// Keep the directory activation added through the reset that precedes a
/// re-activation. The new activation sees it on PATH and does not add it again.
pub fn keep_activate_dir(patches: &mut EnvDiffPatches) {
    let current = env::var("PATH").unwrap_or_default();
    patch_activate_dir(patches, |path, dir| with_kept_entry(path, &current, dir));
}

fn patch_activate_dir(patches: &mut EnvDiffPatches, update: impl Fn(&str, &Path) -> String) {
    let Ok(dir) = env::var(ACTIVATE_DIR_KEY) else {
        return;
    };
    for patch in patches {
        if let EnvDiffOperation::Change(k, path) = patch
            && k == &*PATH_KEY
        {
            *path = update(path, Path::new(&dir));
        }
    }
}

/// The positions of `dir` in `paths`. The recorded spelling wins: another
/// spelling counts only when that one is absent, since on a case-sensitive
/// volume it can name a different directory.
fn entry_positions(paths: &[PathBuf], dir: &Path) -> Vec<usize> {
    let find = |matches: &dyn Fn(&Path) -> bool| {
        (0..paths.len())
            .filter(|i| matches(&paths[*i]))
            .collect::<Vec<_>>()
    };
    let exact = find(&|p| p.as_os_str() == dir.as_os_str());
    if exact.is_empty() {
        find(&|p| file::paths_eq(p, dir))
    } else {
        exact
    }
}

/// Remove the copy of `dir` that activation added, unless `path` holds no more
/// copies of it than `original` did.
fn without_added_entry(path: &str, original: &str, dir: &Path) -> String {
    let mut paths: Vec<PathBuf> = env::split_paths(path).collect();
    let original: Vec<PathBuf> = env::split_paths(original).collect();
    let positions = entry_positions(&paths, dir);
    if positions.len() <= entry_positions(&original, dir).len() {
        return path.to_string();
    }
    // Activation put its copy right ahead of the original PATH, so a copy
    // appended after that point is the user's.
    let first = positions.first().copied().unwrap_or(0);
    let original_start = original_start(&paths, &original, first);
    let added = positions
        .iter()
        .rfind(|i| **i < original_start)
        .or(positions.last());
    if let Some(i) = added {
        paths.remove(*i);
    }
    join_or(paths, path)
}

/// Where the original PATH begins within `paths`: at its first intact copy at
/// or after `from`, the first copy of the mise directory. A copy ahead of that
/// was prepended by the user, and taking the first one after it keeps appended
/// entries from being mistaken for the original. If the user has since edited
/// it, match what is left of it from the end.
fn original_start(paths: &[PathBuf], original: &[PathBuf], from: usize) -> usize {
    let intact = (!original.is_empty())
        .then(|| {
            let mut windows = paths[from..].windows(original.len());
            windows.position(|w| w == original).map(|i| i + from)
        })
        .flatten();
    intact.unwrap_or_else(|| {
        original.iter().rev().fold(paths.len(), |end, entry| {
            paths[..end].iter().rposition(|p| p == entry).unwrap_or(end)
        })
    })
}

/// Put `dir` back in front of `path` when `current` has it and `path` lost it.
fn with_kept_entry(path: &str, current: &str, dir: &Path) -> String {
    let mut paths: Vec<PathBuf> = env::split_paths(path).collect();
    let current: Vec<PathBuf> = env::split_paths(current).collect();
    if entry_positions(&current, dir).is_empty() || !entry_positions(&paths, dir).is_empty() {
        return path.to_string();
    }
    paths.insert(0, dir.to_path_buf());
    join_or(paths, path)
}

fn join_or(paths: Vec<PathBuf>, fallback: &str) -> String {
    env::join_paths(paths)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| fallback.to_string())
}

/// Clear all aliases from the previous session. Called only during deactivation.
pub(crate) fn clear_aliases(shell: &dyn Shell) -> String {
    let mut output = String::new();
    for name in PREV_SESSION.aliases.keys() {
        output.push_str(&shell.unset_alias(name));
    }
    output
}

/// Put the `moved` entries of `paths` back where `orig` has them: after the closest entry before
/// them that is there. The others keep their order.
pub fn restore_order(paths: &mut Vec<PathBuf>, orig: &[PathBuf], moved: &[PathBuf]) {
    if moved.is_empty() {
        return;
    }
    paths.retain(|path| !moved.contains(path));
    for (i, path) in orig.iter().enumerate() {
        if !moved.contains(path) || paths.contains(path) || file::is_mise_shims_dir(path) {
            continue;
        }
        let at = orig[..i]
            .iter()
            .rev()
            .find_map(|before| paths.iter().position(|path| path == before))
            .map_or(0, |before| before + 1);
        paths.insert(at, path.clone());
    }
}

/// Compute PATH after deactivation, preserving user additions
fn compute_deactivated_path() -> String {
    // Get current PATH (may include user additions since last hook-env)
    let current_path = env::var("PATH").unwrap_or_default();

    // Get the PATH that mise set during the last hook-env
    let mise_paths = &env::__MISE_DIFF.path;

    // The activation prelude may establish a mise-managed shim boundary before
    // the first hook runs. Prefer the shell's explicit pre-activation snapshot
    // so deactivation does not preserve that boundary as a user-owned path.
    let pristine_path = env::__MISE_ORIG_PATH.clone().unwrap_or_else(|| {
        env::PRISTINE_ENV
            .deref()
            .get(&*PATH_KEY)
            .map(|s| s.to_string())
            .unwrap_or_default()
    });
    let pristine_path = crate::windows_posix::orig_path_for_windows(&pristine_path).into_owned();

    if current_path.is_empty() || mise_paths.is_empty() {
        // If no current PATH or no mise PATH, just return pristine
        return pristine_path;
    }

    // Parse paths
    let current_paths: Vec<PathBuf> = env::split_paths(&current_path).collect();
    let mise_paths_vec = mise_paths.clone();

    // Count occurrences of each path in current_path, mise_paths, and pristine_path
    let pristine_paths: Vec<PathBuf> = env::split_paths(&pristine_path).collect();

    let mut current_counts: std::collections::HashMap<PathBuf, usize> =
        std::collections::HashMap::new();
    for path in &current_paths {
        *current_counts.entry(path.clone()).or_insert(0) += 1;
    }

    let mut mise_counts: std::collections::HashMap<PathBuf, usize> =
        std::collections::HashMap::new();
    for path in &mise_paths_vec {
        *mise_counts.entry(path.clone()).or_insert(0) += 1;
    }

    let mut pristine_counts: std::collections::HashMap<PathBuf, usize> =
        std::collections::HashMap::new();
    for path in &pristine_paths {
        *pristine_counts.entry(path.clone()).or_insert(0) += 1;
    }

    // Determine how many copies of each path we should keep: user additions plus pristine entries
    use std::collections::HashMap;

    let mut target_counts: HashMap<PathBuf, usize> = HashMap::new();
    for (path, current_count) in current_counts.iter() {
        let removal_count = *mise_counts.get(path).unwrap_or(&0);
        let pristine_count = *pristine_counts.get(path).unwrap_or(&0);
        let user_and_pristine = if file::is_mise_shims_dir(path) {
            // Activation owns the shim boundary even though it is not part of
            // EnvDiff::path. Preserve only copies that existed before activation.
            pristine_count
        } else {
            current_count
                .saturating_sub(removal_count)
                .max(pristine_count)
        };
        target_counts.insert(path.clone(), user_and_pristine);
    }

    for (path, pristine_count) in pristine_counts.iter() {
        target_counts
            .entry(path.clone())
            .and_modify(|count| *count = (*count).max(*pristine_count))
            .or_insert(*pristine_count);
    }

    let mut kept_counts: HashMap<PathBuf, usize> = HashMap::new();
    let mut final_paths: Vec<PathBuf> = Vec::new();

    for path in &current_paths {
        if let Some(target) = target_counts.get(path) {
            let kept = kept_counts.entry(path.clone()).or_insert(0);
            if *kept < *target {
                final_paths.push(path.clone());
                *kept += 1;
            }
        }
    }

    for path in pristine_paths {
        let target = target_counts.get(&path).copied().unwrap_or(0);
        let kept = kept_counts.entry(path.clone()).or_insert(0);
        while *kept < target {
            final_paths.push(path.clone());
            *kept += 1;
        }
    }

    let pristine_paths: Vec<PathBuf> = env::split_paths(&pristine_path).collect();
    restore_order(&mut final_paths, &pristine_paths, &PREV_SESSION.flake_moved);

    env::join_paths(final_paths.iter())
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or(pristine_path)
}

/// Linux refuses every `execve` while one `NAME=value` string of the
/// environment, with its terminating NUL, is longer than this
/// (`MAX_ARG_STRLEN`). Other systems cap arguments and environment together
/// (1 MiB on macOS), which a variable this large eats much of.
const MAX_ENV_STRING_LEN: usize = 128 * 1024;

/// Refuse patches that would leave the shell unable to start any program,
/// including the next `mise hook-env` that could replace the variable. Files
/// that load without trust decide the size of `__MISE_SESSION` (one entry per
/// config file) and of `PATH` (one entry per requested tool version).
pub fn ensure_env_fits(patches: &EnvDiffPatches) -> Result<()> {
    for patch in patches {
        if let EnvDiffOperation::Add(k, v) | EnvDiffOperation::Change(k, v) = patch
            && k.len() + v.len() + 2 > MAX_ENV_STRING_LEN
        {
            bail!(
                "not applying the environment for this directory: {k} would be {} bytes, and no program can be started with an environment variable of {MAX_ENV_STRING_LEN} bytes or more",
                v.len()
            );
        }
    }
    Ok(())
}

pub fn build_env_commands(shell: &dyn Shell, patches: &EnvDiffPatches) -> String {
    let mut output = String::new();

    for patch in patches.iter() {
        match patch {
            EnvDiffOperation::Add(k, v) | EnvDiffOperation::Change(k, v) => {
                output.push_str(&shell.set_env(k, v));
            }
            EnvDiffOperation::Remove(k) => {
                output.push_str(&shell.unset_env(k));
            }
        }
    }

    output
}

/// Build shell alias commands based on the difference between old and new aliases
pub fn build_alias_commands(
    shell: &dyn Shell,
    old_aliases: &indexmap::IndexMap<String, String>,
    new_aliases: &indexmap::IndexMap<String, String>,
) -> String {
    let mut output = String::new();

    // Remove aliases that no longer exist or have changed
    for (name, old_cmd) in old_aliases {
        match new_aliases.get(name) {
            Some(new_cmd) if new_cmd != old_cmd => {
                // Alias changed, unset then set new
                output.push_str(&shell.unset_alias(name));
                output.push_str(&shell.set_alias(name, new_cmd));
            }
            None => {
                // Alias removed
                output.push_str(&shell.unset_alias(name));
            }
            _ => {
                // Alias unchanged, do nothing
            }
        }
    }

    // Add new aliases
    for (name, cmd) in new_aliases {
        if !old_aliases.contains_key(name) {
            output.push_str(&shell.set_alias(name, cmd));
        }
    }

    output
}

#[cfg(test)]
mod tests {
    use super::{
        FAST_PATH_FORCED_FULL_RUN, force_full_run, has_preclap_logging_flag, with_kept_entry,
        without_added_entry,
    };
    use crate::env;
    use std::path::Path;
    use std::sync::atomic::Ordering;

    #[test]
    fn a_directory_the_flake_shell_moved_goes_back_to_its_place() {
        use super::restore_order;
        use std::path::PathBuf;

        let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
        let orig = paths(&["/system", "/shared", "/last", "/first"]);
        let moved = paths(&["/shared"]);
        // Once, as in a shell that deduplicates PATH, or twice. The user moved /first.
        for current in [
            paths(&["/shared", "/first", "/system", "/last"]),
            paths(&["/shared", "/first", "/system", "/shared", "/last"]),
        ] {
            let mut current = current;
            restore_order(&mut current, &orig, &moved);
            assert_eq!(current, paths(&["/first", "/system", "/shared", "/last"]));
        }
    }

    #[test]
    fn without_added_entry_removes_only_the_copy_activation_added() {
        let join = |paths: &[&str]| {
            env::join_paths(paths)
                .unwrap()
                .to_string_lossy()
                .to_string()
        };
        let dir = Path::new("/opt/mise/bin");
        let original = join(&["/usr/bin"]);
        let removed =
            |path: &[&str], original: &str| without_added_entry(&join(path), original, dir);

        assert_eq!(removed(&["/opt/mise/bin", "/usr/bin"], &original), original);
        // a copy the user added after activation stays in front
        assert_eq!(
            removed(
                &["/opt/mise/bin", "/user", "/opt/mise/bin", "/usr/bin"],
                &original
            ),
            join(&["/opt/mise/bin", "/user", "/usr/bin"])
        );
        // an appended copy stays at the end
        assert_eq!(
            removed(&["/opt/mise/bin", "/usr/bin", "/opt/mise/bin"], &original),
            join(&["/usr/bin", "/opt/mise/bin"])
        );
        // appending part or all of the original PATH does not move its start
        let two = join(&["/usr/bin", "/bin"]);
        for appended in [&["/usr/bin"][..], &["/usr/bin", "/bin"]] {
            let mut tail = vec!["/usr/bin", "/bin", "/opt/mise/bin"];
            tail.extend_from_slice(appended);
            let mut path = vec!["/opt/mise/bin"];
            path.extend_from_slice(&tail);
            assert_eq!(removed(&path, &two), join(&tail));
        }
        // nor does prepending a copy of it
        assert_eq!(
            removed(
                &["/usr/bin", "/opt/mise/bin", "/usr/bin", "/opt/mise/bin"],
                &original
            ),
            join(&["/usr/bin", "/usr/bin", "/opt/mise/bin"])
        );
        // an original PATH the user has edited is still found
        assert_eq!(
            removed(&["/opt/mise/bin", "/bin", "/opt/mise/bin"], &two),
            join(&["/bin", "/opt/mise/bin"])
        );
        // another spelling is left alone while the recorded one is there
        assert_eq!(
            removed(&["/opt/mise/bin", "/usr/bin", "/opt/Mise/bin"], &original),
            join(&["/usr/bin", "/opt/Mise/bin"])
        );
        // a reset puts back the copy it lost
        let current = join(&["/opt/mise/bin", "/usr/bin"]);
        assert_eq!(with_kept_entry(&original, &current, dir), current);
        assert_eq!(with_kept_entry(&current, &current, dir), current);
        assert_eq!(with_kept_entry(&original, &original, dir), original);
        // nothing to remove once PATH is already back to the original
        assert_eq!(removed(&["/usr/bin"], &original), original);
        let had_it = join(&["/opt/mise/bin", "/usr/bin"]);
        assert_eq!(removed(&["/opt/mise/bin", "/usr/bin"], &had_it), had_it);
    }

    #[test]
    fn glob_in_dir_matches_like_glob_with_an_escaped_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("we[ir]d dir");
        for sub in ["conf.d/a", "conf.d/b"] {
            std::fs::create_dir_all(dir.join(".config/mise").join(sub)).unwrap();
        }
        std::fs::write(dir.join(".config/mise/conf.d/c.toml"), "").unwrap();
        for pattern in [
            ".config/mise/conf.d/*",
            ".config/mise/conf.d/*/mise.toml",
            ".config/mise/conf.d/*.toml",
            ".config/nothing/*",
            ".*/mise/conf.d/c.toml",
            ".config/mise/conf.d/.*",
            ".conf*/mise/conf.d/c.toml",
            ".c*",
        ] {
            let escaped = glob::Pattern::escape(&dir.to_string_lossy());
            let mut expected: Vec<_> = glob::glob(
                &std::path::Path::new(&escaped)
                    .join(pattern)
                    .to_string_lossy(),
            )
            .unwrap()
            .flatten()
            .collect();
            let mut actual = crate::config::project_glob_in_dir(&dir, pattern).unwrap();
            expected.sort();
            actual.sort();
            assert_eq!(actual, expected, "{pattern}");
        }
        assert_eq!(
            crate::config::project_glob_in_dir(&dir, ".config/mise/conf.d/*")
                .unwrap()
                .len(),
            3
        );
    }

    #[cfg(windows)]
    #[test]
    fn glob_in_dir_walks_backslash_patterns() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::create_dir_all(dir.join("config[dev]").join("nested")).unwrap();
        let found = crate::config::project_glob_in_dir(dir, "config[[]dev]\\nested").unwrap();
        assert_eq!(found, vec![dir.join("config[dev]").join("nested")]);
    }

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[cfg(unix)]
    #[test]
    fn session_keeps_paths_that_are_not_utf8() {
        use super::{HookEnvSession, deserialize, serialize};
        use std::os::unix::ffi::OsStrExt;
        use std::path::PathBuf;

        let dir = PathBuf::from(std::ffi::OsStr::from_bytes(b"/tmp/caf\xe9"));
        let session = HookEnvSession {
            loaded_configs: [dir.join("mise.toml"), "/tmp/mise.toml".into()].into(),
            config_paths: [dir.join("bin")].into(),
            tera_files: vec![dir.join("file")],
            watch_files: vec![dir.join("watched")],
            flake_moved: vec![dir.join("moved")],
            dir: Some(dir),
            ..Default::default()
        };
        let back: HookEnvSession = deserialize(serialize(&session).unwrap()).unwrap();
        assert_eq!(back.loaded_configs, session.loaded_configs);
        assert_eq!(back.config_paths, session.config_paths);
        assert_eq!(back.tera_files, session.tera_files);
        assert_eq!(back.watch_files, session.watch_files);
        assert_eq!(back.flake_moved, session.flake_moved);
        assert_eq!(back.dir, session.dir);
    }

    #[test]
    fn ensure_env_fits_rejects_a_variable_execve_would_refuse() {
        use super::{MAX_ENV_STRING_LEN, ensure_env_fits};
        use crate::env_diff::EnvDiffOperation::{Add, Change, Remove};

        // `K=` and the terminating NUL count towards the limit
        let fits = "v".repeat(MAX_ENV_STRING_LEN - 3);
        let too_long = "v".repeat(MAX_ENV_STRING_LEN - 2);
        let k = || "K".to_string();
        let ok = vec![Add(k(), fits.clone()), Change(k(), fits), Remove(k())];
        assert!(ensure_env_fits(&ok).is_ok());
        assert!(ensure_env_fits(&vec![Add(k(), too_long.clone())]).is_err());
        assert!(ensure_env_fits(&vec![Change(k(), too_long)]).is_err());
    }

    #[test]
    fn session_version_decides_how_env_is_compared() {
        use super::{HookEnvSession, deserialize, serialize};
        use crate::env_diff::{ENV_STATE_VERSION, env_value_matches, hash_env_value};

        // what the previous mise wrote: no version field, plaintext values
        #[derive(serde::Serialize)]
        struct Legacy {
            loaded_tools: Vec<String>,
            loaded_configs: Vec<String>,
            config_paths: Vec<String>,
            env: std::collections::BTreeMap<String, String>,
            env_var_hash: String,
            latest_update: u64,
        }
        let legacy = serialize(&Legacy {
            loaded_tools: vec![],
            loaded_configs: vec![],
            config_paths: vec![],
            env: [("K".to_string(), "secret".to_string())].into(),
            env_var_hash: String::new(),
            latest_update: 0,
        })
        .unwrap();
        let session: HookEnvSession = deserialize(legacy).unwrap();
        assert_eq!(session.v, 1);
        assert!(env_value_matches(session.v, &session.env["K"], "secret"));

        let current = HookEnvSession {
            v: ENV_STATE_VERSION,
            env: [("K".to_string(), hash_env_value("secret"))].into(),
            ..Default::default()
        };
        let current: HookEnvSession = deserialize(serialize(&current).unwrap()).unwrap();
        assert_eq!(current.v, ENV_STATE_VERSION);
        assert!(env_value_matches(current.v, &current.env["K"], "secret"));
        assert!(!env_value_matches(current.v, &current.env["K"], "other"));
    }

    #[cfg(unix)]
    #[test]
    fn watched_paths_are_not_expanded_as_globs() {
        use super::{WatchFilePattern, get_watch_files};

        // `**` follows the link back into the directory, so expanding the path
        // as a glob finds the lockfile again below it
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("**");
        std::fs::create_dir(&dir).unwrap();
        std::os::unix::fs::symlink(".", dir.join("a")).unwrap();
        let lockfile = dir.join("mise.lock");
        std::fs::write(&lockfile, "").unwrap();

        assert_eq!(
            WatchFilePattern::from(lockfile.clone()),
            WatchFilePattern::from(lockfile.as_path())
        );
        let project_pattern = WatchFilePattern {
            root: Some(dir.clone()),
            patterns: vec!["*.lock".to_string()],
        };
        for pattern in [lockfile.clone().into(), project_pattern] {
            let watches = get_watch_files([pattern]).unwrap();
            let below_tmp = watches.iter().filter(|p| p.starts_with(tmp.path()));
            assert_eq!(below_tmp.collect::<Vec<_>>(), vec![&lockfile]);
        }
    }

    #[test]
    fn force_full_run_records_the_decision_and_reports_not_exiting_early() {
        let prev = FAST_PATH_FORCED_FULL_RUN.swap(false, Ordering::Relaxed);

        // Returns false so callers can `return force_full_run();` directly, and
        // leaves the flag set for should_exit_early to observe.
        assert!(!force_full_run());
        assert!(FAST_PATH_FORCED_FULL_RUN.load(Ordering::Relaxed));

        FAST_PATH_FORCED_FULL_RUN.store(prev, Ordering::Relaxed);
    }

    #[test]
    fn detects_logging_flags_that_need_clap_before_fast_exit() {
        assert!(has_preclap_logging_flag(&args(&[
            "mise", "hook-env", "-s", "bash", "--quiet"
        ])));
        assert!(has_preclap_logging_flag(&args(&["mise", "hook-env", "-q"])));
        assert!(has_preclap_logging_flag(&args(&[
            "mise", "hook-env", "--silent"
        ])));
        assert!(has_preclap_logging_flag(&args(&[
            "mise",
            "hook-env",
            "--log-level",
            "error"
        ])));
        assert!(has_preclap_logging_flag(&args(&[
            "mise",
            "hook-env",
            "--log-level=error"
        ])));
    }

    #[test]
    fn ignores_logging_flags_that_do_not_suppress_warnings() {
        assert!(!has_preclap_logging_flag(&args(&[
            "mise", "hook-env", "-s", "bash"
        ])));
        assert!(!has_preclap_logging_flag(&args(&[
            "mise", "hook-env", "--trace"
        ])));
        assert!(!has_preclap_logging_flag(&args(&[
            "mise", "hook-env", "--debug"
        ])));
        assert!(!has_preclap_logging_flag(&args(&[
            "mise",
            "hook-env",
            "--verbose"
        ])));
    }
}
