//! A tool's own `preuninstall` and `postuninstall` options.
//!
//! `mise unuse` edits the config before it removes anything, and `mise prune` and
//! `mise upgrade` remove the versions no config asks for, so the config alone cannot
//! say what to run. The commands are also recorded per installation in mise's state
//! directory, never in the installation itself, where a downloaded archive could plant
//! one.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use eyre::{ContextCompat, Result, bail};
use serde::{Deserialize, Serialize};

use crate::backend::Backend;
use crate::cmd::CmdLineRunner;
use crate::config::config_file::{config_requires_trust, config_root, is_path_trusted};
use crate::config::env_directive::ToolsFilter;
use crate::config::{
    Config, ConfigMap, Settings, SettingsExt, global_config_path, insert_config_file_template_vars,
    is_global_config,
};
use crate::file::display_path;
use crate::lock_file::LockFile;
use crate::path_env::PathEnv;
use crate::tera::{contains_template_syntax, get_tera, render_str};
use crate::toolset::{ResolveOptions, ToolRequestSet, ToolRequestSetBuilder, ToolVersion, Toolset};
use crate::ui::progress_report::SingleReport;
use crate::{env, file, hash};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Commands {
    preuninstall: Option<String>,
    postuninstall: Option<String>,
    /// The config file that declared them
    source: Option<PathBuf>,
}

impl Commands {
    fn new(tv: &ToolVersion) -> Self {
        let options = tv.request.options();
        Self {
            preuninstall: options.preuninstall().map(str::to_string),
            postuninstall: options.postuninstall().map(str::to_string),
            source: tv.request.source().path().map(Path::to_path_buf),
        }
    }

    fn is_empty(&self) -> bool {
        self.preuninstall.is_none() && self.postuninstall.is_none()
    }

    /// The commands in force, given what a config says about this installation now.
    /// A config that declares commands wins. One that asks for the installation without
    /// any only withdraws the ones it declared itself: another project sharing the
    /// installation does not.
    fn merge(declared: Option<Self>, recorded: Option<Self>) -> Option<Self> {
        match (declared, recorded) {
            (Some(declared), _) if !declared.is_empty() => Some(declared),
            (Some(declared), Some(recorded)) if declared.source == recorded.source => None,
            (_, recorded) => recorded,
        }
    }
}

fn records_dir() -> PathBuf {
    crate::dirs::STATE.join("tool-uninstall-hooks")
}

/// The same installation, however its path was reached. Only valid while it exists.
fn identity(install_path: &Path) -> PathBuf {
    match std::fs::canonicalize(install_path) {
        // A version link into the install store names the installation it points to.
        Ok(target) if crate::install_layout::resolver::is_primary_install(&target) => target,
        _ => slot(install_path),
    }
}

/// `install_path` with its parent resolved but not itself: every Rust version links to the
/// same Cargo directory, and each still needs a record of its own.
fn slot(install_path: &Path) -> PathBuf {
    match (install_path.parent(), install_path.file_name()) {
        (Some(parent), Some(name)) => std::fs::canonicalize(parent)
            .unwrap_or_else(|_| parent.to_path_buf())
            .join(name),
        _ => install_path.to_path_buf(),
    }
}

fn record_path(identity: &Path) -> PathBuf {
    records_dir().join(format!(
        "{}.toml",
        hash::hash_sha256_to_str(&identity.to_string_lossy())
    ))
}

fn read_record(path: &Path) -> Option<Commands> {
    if !path.exists() {
        return None;
    }
    let read = || -> Result<Commands> { Ok(toml::from_str(&file::read_to_string(path)?)?) };
    read()
        .map_err(|err| warn!("failed to read the uninstall hooks of a tool: {err:#}"))
        .ok()
}

/// Held while a record is replaced or deleted, so that one process cannot delete what
/// another has just recorded. In the state directory, which processes with different
/// cache directories share.
fn lock_records() -> Result<fslock::LockFile> {
    LockFile::at(&records_dir().join(".lock")).lock()
}

fn write_record(path: &Path, commands: Option<&Commands>) -> Result<()> {
    match commands {
        Some(commands) if !commands.is_empty() => {
            let _lock = lock_records()?;
            write_locked(path, Some(commands))
        }
        _ if path.exists() => {
            let _lock = lock_records()?;
            write_locked(path, None)
        }
        _ => Ok(()),
    }
}

/// [`write_record`] for a caller already holding [`lock_records`].
fn write_locked(path: &Path, commands: Option<&Commands>) -> Result<()> {
    match commands {
        // Atomically: a partly written record would read as no commands at all.
        Some(commands) if !commands.is_empty() => {
            file::write_atomic(path, toml::to_string(commands)?)?;
        }
        _ if path.exists() => file::remove_file(path)?,
        _ => {}
    }
    Ok(())
}

fn is_gone(install_path: &Path) -> bool {
    matches!(
        std::fs::symlink_metadata(install_path),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound
    )
}

/// Delete the record of a removed installation, unless the version has been installed
/// again, in which case the record is the new installation's. An install creates its
/// directory before it records, so looking under the lock is enough.
fn forget_record(path: &Path, install_path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let _lock = lock_records()?;
    if is_gone(install_path) && path.exists() {
        file::remove_file(path)?;
    }
    Ok(())
}

/// Record the commands of a new installation, replacing whatever was recorded for an
/// earlier one in the same place.
pub(crate) async fn record_installed(config: &Arc<Config>, tv: &ToolVersion) {
    let path = record_path(&identity(&tv.install_path()));
    // Safe mode loads configs without trust, so nothing they say may be kept to run later.
    let commands = if Settings::safe_mode() {
        None
    } else {
        let mut commands = Commands::new(tv);
        if commands.source.is_none() && !commands.is_empty() {
            commands.source = declaring_config(config, tv, &commands).await;
        }
        // With no file to check trust for, such as for a task's tool, keep nothing.
        commands.source.is_some().then_some(commands)
    };
    if let Err(err) = write_record(&path, commands.as_ref()) {
        warn!("failed to record the uninstall hooks of {tv}: {err:#}");
    }
}

/// The config file that gave `commands` to a version asked for another way, such as
/// `mise install node@24`, so that running them still depends on trusting it.
async fn declaring_config(
    config: &Arc<Config>,
    tv: &ToolVersion,
    commands: &Commands,
) -> Option<PathBuf> {
    let requests = file_requests(config, None).await.ok()?;
    requests.tools.get(tv.ba())?.iter().find_map(|request| {
        let options = request.options();
        (options.preuninstall() == commands.preuninstall.as_deref()
            && options.postuninstall() == commands.postuninstall.as_deref())
        .then(|| request.source().path().map(Path::to_path_buf))
        .flatten()
    })
}

/// What the config says about one installation, which more than one of its requests can
/// ask for: the commands any of them declares, or else the word of whichever one the
/// recorded commands came from.
fn declared(requested: &[ToolVersion], recorded: Option<&Commands>) -> Option<Commands> {
    let all = requested.iter().map(Commands::new).collect::<Vec<_>>();
    all.iter()
        .find(|commands| !commands.is_empty())
        .or_else(|| {
            all.iter()
                .find(|commands| recorded.is_some_and(|r| r.source == commands.source))
        })
        .or(all.first())
        .cloned()
}

/// The installed versions the config's own files ask for, by installation.
fn configured_installs(config: &Arc<Config>, ts: &Toolset) -> BTreeMap<PathBuf, Vec<ToolVersion>> {
    let mut installs = BTreeMap::<PathBuf, Vec<ToolVersion>>::new();
    for (_, tv) in ts.list_current_installed_versions(config) {
        // A command line or environment request is not a config's word on anything.
        if tv.request.source().path().is_some() {
            installs
                .entry(identity(&tv.install_path()))
                .or_default()
                .push(tv);
        }
    }
    installs
}

/// Bring the records of installed versions up to date with the config that asks for them.
pub fn refresh(config: &Arc<Config>, ts: &Toolset) {
    if Settings::safe_mode() {
        return;
    }
    let have_records = records_dir().exists();
    let installs = configured_installs(config, ts)
        .into_iter()
        .map(|(identity, requested)| {
            let read_for = lifetime(&requested[0].install_path());
            (identity, requested, read_for)
        })
        .collect::<Vec<_>>();
    for (identity, requested, read_for) in installs {
        if !have_records && requested.iter().all(|tv| Commands::new(tv).is_empty()) {
            continue;
        }
        let path = record_path(&identity);
        // Held from the read, so that the decision is about the record it replaces.
        let update = || -> Result<()> {
            let _lock = lock_records()?;
            // It may have been removed since, and something else put in its place.
            if read_for.is_none() || lifetime(&requested[0].install_path()) != read_for {
                return Ok(());
            }
            let recorded = read_record(&path);
            let merged = Commands::merge(declared(&requested, recorded.as_ref()), recorded.clone());
            if merged != recorded {
                write_locked(&path, merged.as_ref())?;
            }
            Ok(())
        };
        if let Err(err) = update() {
            warn!(
                "failed to record the uninstall hooks of {}: {err:#}",
                requested[0]
            );
        }
    }
}

/// What tells one installation in a place from the next one there.
fn lifetime(install_path: &Path) -> Option<(Option<PathBuf>, Option<std::time::SystemTime>)> {
    let metadata = std::fs::symlink_metadata(install_path).ok()?;
    Some((
        std::fs::read_link(install_path).ok(),
        metadata.created().ok(),
    ))
}

/// [`refresh`] from the config files' own requests, for a command whose arguments
/// replace some.
pub async fn refresh_from_config(config: &Arc<Config>) {
    refresh(config, &file_toolset(config, None).await);
}

async fn file_requests(config: &Arc<Config>, files: Option<ConfigMap>) -> Result<ToolRequestSet> {
    let mut builder = ToolRequestSetBuilder::new()
        .without_runtime_args()
        .without_runtime_env();
    if let Some(files) = files {
        builder = builder.with_config_files(files);
    }
    builder.build(config).await
}

/// What the config files ask for, without the arguments and `MISE_<TOOL>_VERSION`
/// variables that stand in for their requests.
async fn file_toolset(config: &Arc<Config>, files: Option<ConfigMap>) -> Toolset {
    let mut ts = match file_requests(config, files).await {
        Ok(requests) => Toolset::from(requests),
        Err(err) => {
            warn!("failed to load tools for uninstall hooks: {err:#}");
            return Toolset::default();
        }
    };
    let options = ResolveOptions {
        offline: true,
        ..ResolveOptions::without_lockfile_warnings()
    };
    if let Err(err) = ts.resolve_with_opts(config, &options).await {
        warn!("failed to resolve tools for uninstall hooks: {err:#}");
    }
    ts
}

/// The record of the installation at `install_path`, named while it is there.
pub(crate) fn record_of(install_path: &Path) -> PathBuf {
    record_path(&identity(install_path))
}

/// Forget the record of an installation that was removed without running its commands.
pub(crate) fn forget_removed(record: &Path, install_path: &Path) {
    if let Err(err) = forget_record(record, install_path) {
        warn!(
            "failed to forget the uninstall hooks of {}: {err:#}",
            display_path(install_path)
        );
    }
}

/// Run `remove` on an installation that `mise link --force` replaces, forgetting its
/// record once it is gone. A version link into the install store only loses the link:
/// its record is the store's.
pub fn remove_replaced(
    install_path: &Path,
    remove: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let record = (identity(install_path) == slot(install_path)).then(|| record_of(install_path));
    let result = remove(install_path);
    if let Some(record) = record {
        forget_removed(&record, install_path);
    }
    result
}

/// Drop what was recorded for a staging directory, which is not where it will live.
#[cfg(unix)]
pub(crate) fn discard(install_path: &Path) {
    if let Err(err) = write_record(&record_of(install_path), None) {
        debug!("failed to discard a staged uninstall hook record: {err:#}");
    }
}

// The record belongs in STATE, but a Nix copy can be replaced by another
// invocation with a different STATE. Keep its claim beside the physical
// slot so removing the slot cannot release the claim during a replacement.
pub(crate) fn claim_nix_slot<B: Backend + ?Sized>(
    backend: &B,
    tv: &ToolVersion,
) -> Result<Option<std::fs::File>> {
    if backend.get_type() != crate::backend::backend_type::BackendType::Nix {
        return Ok(None);
    }
    let path = identity(&tv.install_path());
    let parent = path.parent().wrap_err("missing Nix slot parent")?;
    file::create_dir_all(parent)?;
    let key = hash::hash_to_str(&path.file_name().wrap_err("missing Nix slot name")?);
    let mut options = std::fs::File::options();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NOFOLLOW);
    }
    let claim = options
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(parent.join(format!(".mise-nix-{key}.claim")))?;
    match claim.try_lock() {
        Ok(()) => Ok(Some(claim)),
        Err(std::fs::TryLockError::WouldBlock) => bail!("{tv} is already being uninstalled"),
        Err(std::fs::TryLockError::Error(err)) => Err(err.into()),
    }
}

fn claim_path(record: &Path) -> PathBuf {
    record.with_extension("claim")
}

/// Held by the one removal of an installation that is under way: not waited for, so that
/// a command which removes the same version again cannot deadlock or rerun them.
/// A claim that cannot be taken at all does not keep the version from being removed.
pub(crate) fn claim(record: &Path) -> Result<Option<fslock::LockFile>, ()> {
    match LockFile::at(&claim_path(record)).try_lock() {
        Ok(Some(claim)) => Ok(Some(claim)),
        Ok(None) => Err(()),
        Err(err) => {
            warn!("failed to claim an uninstall: {err:#}");
            Ok(None)
        }
    }
}

/// What to run around one removal, gathered while the installation is still there.
struct Prepared {
    /// The declaring config's directory, where the commands start
    root: Option<PathBuf>,
    preuninstall: Option<String>,
    postuninstall: Option<String>,
    env: Vec<(String, std::ffi::OsString)>,
    env_remove: BTreeSet<String>,
}

/// Remove a version, running its `preuninstall` before and its `postuninstall` after.
/// A failing command warns and does not stop the removal.
pub async fn uninstall_version(
    backend: &Arc<dyn Backend>,
    config: &Arc<Config>,
    tv: &ToolVersion,
    pr: &dyn SingleReport,
    dry_run: bool,
) -> Result<()> {
    if dry_run {
        preview(config, tv).await;
        return backend.uninstall_version(config, tv, pr, true).await;
    }
    let install_path = tv.install_path();
    // Fix the destination once so routed requests (which bypass INSTALL_PATH_CACHE)
    // cannot resolve to a different copy (e.g. shared installs) mid-removal.
    let mut tv = tv.clone();
    tv.install_path = Some(install_path.clone());
    let tv = &tv;
    // Named while the installation is there, and forgotten even if nothing runs.
    let record = record_of(&install_path);
    let commands = find(config, tv).await;
    // One removal at a time, with or without commands of its own, so that the version
    // stays in place while another's `preuninstall` runs.
    let slot_claim = claim_nix_slot(backend.as_ref(), tv)?;
    let Ok(_claim) = claim(&record) else {
        bail!("{tv} is already being uninstalled");
    };
    // Looking again under the claim keeps a second removal from running the commands
    // for a version the first has already removed.
    let prepared = match commands {
        Some(commands) if !is_gone(&install_path) => prepare(backend, config, tv, commands).await,
        _ => None,
    };
    let run = |name: &'static str, script: &Option<String>| {
        let Some((prepared, script)) = prepared.as_ref().zip(script.as_ref()) else {
            return;
        };
        pr.set_message(format!("running {name} hook"));
        if let Err(err) = execute(script, prepared, pr) {
            warn!("{name} hook of {tv} failed: {err:#}");
        }
    };
    let preuninstall = prepared.as_ref().and_then(|p| p.preuninstall.clone());
    if preuninstall.is_some() {
        // A failed ownership check must not leave a working tool dismantled
        // by its hook. Removal rechecks under the slot lock after the hook.
        backend.check_install_resources(tv)?;
    }
    run("preuninstall", &preuninstall);
    let result = backend.uninstall_version(config, tv, pr, false).await;
    let gone = is_gone(&install_path);
    // Cleanup can fail after removal. Run the hook whenever the install
    // actually disappeared, even if there is a cleanup error to return.
    if gone {
        // Retire the old hook record before allowing a replacement. Keep
        // the removal claim, but let postuninstall reinstall the same slot.
        forget_removed(&record, &install_path);
        drop(slot_claim);
        let postuninstall = prepared.as_ref().and_then(|p| p.postuninstall.clone());
        run("postuninstall", &postuninstall);
    }
    result
}

/// Say which commands removing `tv` would run, as written. A dry run must run nothing,
/// so it neither renders them nor loads another project's env, which can run scripts:
/// an edit that project has not installed with yet does not show.
pub async fn preview(config: &Arc<Config>, tv: &ToolVersion) {
    let Some(commands) = find(config, tv).await else {
        return;
    };
    for (name, script) in [
        ("preuninstall", commands.preuninstall),
        ("postuninstall", commands.postuninstall),
    ] {
        if let Some(script) = script {
            info!("Would run {name} hook of {tv}: {script}");
        }
    }
}

/// The commands the current config and the record give for one installation.
async fn find(config: &Arc<Config>, tv: &ToolVersion) -> Option<Commands> {
    let identity = identity(&tv.install_path());
    let record = record_path(&identity);
    let recorded = read_record(&record);
    // From the files' own requests: a command's arguments, such as `upgrade dummy`, stand
    // in for a config's request without speaking for the config.
    let configured = match file_requests(config, None).await {
        Ok(requests) => requests.tools.get(tv.ba()).is_some_and(|requests| {
            requests.iter().any(|request| {
                let options = request.options();
                options.preuninstall().is_some() || options.postuninstall().is_some()
            })
        }),
        Err(err) => {
            warn!("failed to load the uninstall hooks of {tv}: {err:#}");
            false
        }
    };
    if recorded.is_none() && !configured {
        return None;
    }
    if Settings::no_config() {
        debug!("skipping uninstall hooks of {tv}: --no-config");
        return None;
    }
    // Suppressed rather than refused, as `[hooks]` are.
    if Settings::safe_mode() {
        debug!("skipping uninstall hooks of {tv}: safe mode (MISE_SAFE=1)");
        return None;
    }
    let requested = configured_installs(config, &file_toolset(config, None).await)
        .remove(&identity)
        .unwrap_or_default();
    let commands = Commands::merge(declared(&requested, recorded.as_ref()), recorded)?;
    // A record outlives the trust it was made under.
    if let Some(source) = &commands.source
        && !is_path_trusted(source)
    {
        warn!(
            "not running the uninstall hooks of {tv}: {} is not trusted",
            display_path(source)
        );
        return None;
    }

    Some(commands)
}

/// The commands that apply to the removal of one installation, with the config that
/// declared them.
struct Applicable {
    commands: Commands,
    config: Arc<Config>,
    ts: Toolset,
    root: PathBuf,
}

async fn applicable(
    config: &Arc<Config>,
    tv: &ToolVersion,
    commands: Commands,
) -> Option<Applicable> {
    let source = commands.source.clone();
    // Never the env of the project the removal happens to run in: a command such as
    // `rm -rf "$CACHE_DIR"` must get the value of the project that declared it.
    let root = source
        .as_deref()
        .map(config_root::config_root)
        .unwrap_or_else(|| crate::dirs::HOME.to_path_buf());
    let config = match declaring_view(config, &root, source.as_deref()).await {
        Ok(view) => view,
        Err(err) => {
            warn!("not running the uninstall hooks of {tv}: {err:#}");
            return None;
        }
    };
    let ts = crate::hooks::config_toolset(&config, "uninstall").await;
    // While that config asks for the version, what it says now replaces the record.
    // Read on its own, so that another file's request cannot hide what it says.
    let own = source.as_deref().and_then(|source| {
        let file = config.config_files.get(source)?.clone();
        Some(ConfigMap::from_iter([(source.to_path_buf(), file)]))
    });
    let asking = match own {
        Some(own) => configured_installs(&config, &file_toolset(&config, Some(own)).await)
            .remove(&identity(&tv.install_path()))
            .unwrap_or_default(),
        None => vec![],
    };
    let commands = declared(&asking, Some(&commands)).unwrap_or(commands);
    (!commands.is_empty()).then_some(Applicable {
        commands,
        config,
        ts,
        root,
    })
}

async fn prepare(
    backend: &Arc<dyn Backend>,
    config: &Arc<Config>,
    tv: &ToolVersion,
    commands: Commands,
) -> Option<Prepared> {
    let Applicable {
        commands,
        config,
        ts,
        root,
    } = applicable(config, tv, commands).await?;
    let config = &config;
    let source = commands.source.as_deref();
    let (env, env_remove) = match hook_env(
        backend,
        config,
        &ts,
        tv,
        source.map(|s| (s, root.as_path())),
    )
    .await
    {
        Ok(env) => env,
        Err(err) => {
            warn!("failed to prepare the uninstall hooks of {tv}: {err:#}");
            return None;
        }
    };
    // What the command will see, so that a template cannot disagree with it, and so that
    // env scripts do not run a second time just to render one.
    let mut template_env = env::PRISTINE_ENV.clone();
    for key in &env_remove {
        remove_var(&mut template_env, key);
    }
    for (key, value) in &env {
        template_env.insert(key.clone(), value.to_string_lossy().into_owned());
    }
    // Rendered before the removal, so a template can still refer to the version.
    let render = async |script: Option<String>| -> Option<String> {
        let script = script?;
        if !contains_template_syntax(&script) {
            return Some(script);
        }
        let rendered: Result<String> = async {
            let mut tera_ctx = config.tera_ctx.clone();
            tera_ctx.insert("env", &template_env);
            tera_ctx.insert("tools", &ts.build_tools_tera_map(config));
            if let Some(source) = source {
                insert_config_file_template_vars(&mut tera_ctx, source);
                tera_ctx.insert("cwd", &root.to_string_lossy());
            }
            let dir = source.and_then(Path::parent);
            Ok(render_str(&mut get_tera(dir), &script, &tera_ctx)?)
        }
        .await;
        rendered
            .map_err(|err| warn!("failed to render an uninstall hook of {tv}: {err:#}"))
            .ok()
    };
    Some(Prepared {
        root: source.is_some().then(|| root.clone()),
        preuninstall: render(commands.preuninstall.clone()).await,
        postuninstall: render(commands.postuninstall.clone()).await,
        env,
        env_remove,
    })
}

/// The config as mise sees it from `root`, the directory of the declaring config.
async fn declaring_view(
    config: &Arc<Config>,
    root: &Path,
    source: Option<&Path>,
) -> Result<Arc<Config>> {
    let (mut paths, idiomatic_filenames) =
        crate::config::load_config_hierarchy_from_dir(root).await?;
    // Such as a `mise.test.toml`, when the removal runs without that `MISE_ENV`.
    if let Some(source) = source
        && source.is_file()
        && !paths.iter().any(|path| path == source)
    {
        paths.insert(0, source.to_path_buf());
    }
    // Loading another project's files must not trust them on this command's behalf.
    let mut trusted = vec![];
    for path in paths {
        // Some configs, such as one that only lists tools, load without trust.
        if is_global_config(&path) || is_path_trusted(&path) || !config_requires_trust(&path) {
            trusted.push(path);
        } else if path.extension().is_some_and(|ext| ext == "toml") {
            bail!("{} is not trusted", display_path(&path));
        }
        // Other untrusted files only pick versions, so the hooks can do without them.
    }
    let files = crate::config::load_config_files_from_paths(&trusted, &idiomatic_filenames).await?;
    // Cleanup matters more than a complete env: what does not resolve is left out.
    config.seen_from(root, files, true).await
}

async fn hook_env(
    backend: &Arc<dyn Backend>,
    config: &Arc<Config>,
    ts: &Toolset,
    tv: &ToolVersion,
    source: Option<(&Path, &Path)>,
) -> Result<(Vec<(String, std::ffi::OsString)>, BTreeSet<String>)> {
    let tv_exact = tv.clone().with_locked();
    // Each part is best effort: cleanup should run with what can still be resolved.
    let mut vars = backend
        .exec_env(config, ts, &tv_exact)
        .await
        .unwrap_or_else(|err| {
            debug!("uninstall hook: skipping the tool's env: {err:#}");
            Default::default()
        });
    let mut env_remove = BTreeSet::new();
    let (mut env_paths, mut env_paths_append) = (vec![], vec![]);
    match config.env_results().await {
        Ok(results) => {
            for (key, (value, _)) in results.env.clone() {
                vars.entry(key).or_insert(value);
            }
            // What the config unsets must not come back from the caller's environment.
            for key in &results.env_remove {
                remove_var(&mut vars, key);
                env_remove.insert(key.clone());
            }
            env_paths = results.env_paths.clone();
            env_paths_append = results.env_paths_append.clone();
        }
        Err(err) => warn!("uninstall hook: skipping config env: {err:#}"),
    }

    let mut bin_paths = backend
        .list_bin_paths(config, &tv_exact)
        .await
        .unwrap_or_else(|err| {
            debug!("uninstall hook: skipping the tool's bin paths: {err:#}");
            vec![]
        });
    crate::backend::retain_path_entries(&tv_exact, &mut bin_paths);
    // `tools = true` entries, which can refer to the tools' own paths.
    let mut tera_env = env::PRISTINE_ENV.clone();
    tera_env.extend(vars.clone());
    for key in &env_remove {
        remove_var(&mut tera_env, key);
    }
    let tool_paths = ts.list_paths(config).await;
    let mut tools_path = PathEnv::new();
    for path in env_paths
        .iter()
        .chain(&bin_paths)
        .chain(&tool_paths)
        .chain(&env_paths_append)
        .chain(env::PATH.iter())
    {
        tools_path.add(path.clone());
    }
    tera_env.insert(env::PATH_KEY.to_string(), tools_path.to_string());
    let mut tera_ctx = config.tera_ctx.clone();
    tera_ctx.insert("env", &tera_env);
    tera_ctx.insert("tools", &ts.build_tools_tera_map(config));
    match ts
        .load_post_env(config, tera_ctx, &tera_env, ToolsFilter::ToolsOnly)
        .await
    {
        Ok(results) => {
            // `redact = true` values must not show in the command's output. The first
            // pass registered its own when the env loaded: this one has its own values
            // and exclusions, as in `final_env`.
            let redact_keys = config
                .redaction_keys()
                .into_iter()
                .chain(results.redactions.iter().cloned())
                .collect::<Vec<_>>();
            config.add_redactions_excluding(
                redact_keys,
                &results.redactable_env(&tera_env),
                &results.redaction_exclusions,
            );
            for (key, (value, _)) in results.env {
                vars.insert(key, value);
            }
            for key in results.env_remove {
                remove_var(&mut vars, &key);
                env_remove.insert(key);
            }
            // Ahead of the others, as in `final_env`.
            env_paths.splice(0..0, results.env_paths);
            env_paths_append.extend(results.env_paths_append);
        }
        Err(err) => warn!("uninstall hook: skipping env that needs tools: {err:#}"),
    }

    let mut path_env = PathEnv::new();
    for path in env_paths
        .into_iter()
        .chain(bin_paths)
        .chain(tool_paths)
        .chain(env_paths_append)
        .chain(env::PATH.iter().cloned())
    {
        path_env.add(path);
    }

    // A removal started from a task must not hand that task's secrets to the command.
    mise_util::env::strip_inherited_secrets_for_child(&mut vars, &mut env_remove);
    let mut env: Vec<(String, std::ffi::OsString)> = vars
        .into_iter()
        .map(|(key, value)| (key, value.into()))
        .collect();
    let mut set = |key: &str, value: std::ffi::OsString| env.push((key.to_string(), value));
    set(&env::PATH_KEY, path_env.join());
    set("MISE_TOOL_NAME", tv.ba().short.clone().into());
    set(env::MISE_TOOL_VERSION_ENV_VAR, tv.version.clone().into());
    set("MISE_TOOL_INSTALL_PATH", tv.install_path().into());
    for (key, value) in env::mise_env_for_child() {
        set(key, value.into());
    }
    // As for `[hooks]`: a nested mise must neither run hooks again nor put back what
    // is being removed.
    set("MISE_NO_HOOKS", "1".into());
    set("MISE_AUTO_INSTALL", "false".into());
    set(crate::secrets::DENIED_MARKER, "hook".into());
    if let Some((source, root)) = source {
        set("MISE_PROJECT_ROOT", root.into());
        set("MISE_CONFIG_FILE", source.into());
        set("MISE_GLOBAL_CONFIG_FILE", global_config_path().into());
        set("MISE_CONFIG_ROOT", root.into());
    }
    Ok((env, env_remove))
}

/// Drop `key` under whatever spelling the platform takes for the same variable.
fn remove_var(vars: &mut BTreeMap<String, String>, key: &str) {
    vars.retain(|name, _| !mise_util::env::env_key_eq(name, key));
}

fn execute(script: &str, prepared: &Prepared, pr: &dyn SingleReport) -> Result<()> {
    let shell = Settings::get().default_inline_shell()?;
    let (program, shell_args) = shell
        .split_first()
        .wrap_err("default inline shell is empty")?;
    let mut runner = CmdLineRunner::new(program)
        .with_pr(pr)
        .cmd_body_args(shell_args, script);
    for key in &prepared.env_remove {
        runner = runner.env_remove(key);
    }
    for (key, value) in &prepared.env {
        runner = runner.env(key, value);
    }
    // A relative path in the command names the project's own file, wherever the
    // removal was started from.
    if let Some(root) = prepared.root.as_deref().filter(|root| root.is_dir()) {
        runner = runner.current_dir(root);
    }
    runner
        .optimize_inline(script, &[], Settings::get().implicit_inline_shell())
        .execute()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commands(command: Option<&str>, source: &str) -> Commands {
        Commands {
            preuninstall: command.map(str::to_string),
            postuninstall: None,
            source: Some(source.into()),
        }
    }

    #[cfg(unix)]
    #[test]
    fn versions_linked_to_one_directory_keep_their_own_records() {
        let tmp = tempfile::tempdir().unwrap();
        let shared = tmp.path().join("cargo");
        std::fs::create_dir(&shared).unwrap();
        for version in ["1", "2"] {
            std::os::unix::fs::symlink(&shared, tmp.path().join(version)).unwrap();
        }
        assert_ne!(
            identity(&tmp.path().join("1")),
            identity(&tmp.path().join("2"))
        );
    }

    #[test]
    fn a_record_outlives_the_removal_if_the_version_is_installed_again() {
        let tmp = tempfile::tempdir().unwrap();
        let record = tmp.path().join("record.toml");
        let install = tmp.path().join("1.0.0");
        std::fs::write(&record, "").unwrap();
        std::fs::create_dir(&install).unwrap();
        forget_record(&record, &install).unwrap();
        assert!(record.exists());
        std::fs::remove_dir(&install).unwrap();
        forget_record(&record, &install).unwrap();
        assert!(!record.exists());
    }

    #[test]
    fn one_removal_at_a_time_holds_the_claim() {
        let tmp = tempfile::tempdir().unwrap();
        let record = tmp.path().join("record.toml");
        let held = claim(&record);
        assert!(matches!(held, Ok(Some(_))));
        assert!(claim(&record).is_err());
        drop(held);
        assert!(matches!(claim(&record), Ok(Some(_))));
    }

    #[test]
    fn unsetting_a_variable_follows_the_platforms_key_case() {
        let mut vars = BTreeMap::from([("Example".to_string(), "1".to_string())]);
        remove_var(&mut vars, "EXAMPLE");
        assert_eq!(vars.is_empty(), cfg!(windows));
        remove_var(&mut vars, "Example");
        assert!(vars.is_empty());
    }

    #[test]
    fn a_config_replaces_or_withdraws_only_its_own_commands() {
        let recorded = commands(Some("old"), "a/mise.toml");
        let merge = |declared| Commands::merge(declared, Some(recorded.clone()));
        assert_eq!(merge(None), Some(recorded.clone()));
        assert_eq!(merge(Some(commands(None, "a/mise.toml"))), None);
        assert_eq!(
            merge(Some(commands(None, "b/mise.toml"))),
            Some(recorded.clone())
        );
        let new = commands(Some("new"), "b/mise.toml");
        assert_eq!(merge(Some(new.clone())), Some(new));
    }
}
