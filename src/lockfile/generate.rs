//! Generate selected scope from requests with an immutable previous lockfile.
use super::*;
use crate::backend::static_helpers::{is_strong_pin, is_weak_checksum};
use crate::ui::multi_progress_report::MultiProgressReport;
use crate::ui::progress_report::{QuietReport, SingleReport};
use jdx_err::WrapErr;
use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};

static INSTALL_FAILED: AtomicBool = AtomicBool::new(false);
static INSTALL_FAILURE_DETAIL: Lazy<Mutex<Option<String>>> = Lazy::new(Default::default);
type ResolutionCell = Arc<tokio::sync::OnceCell<LockResolutionResult>>;
static RESOLUTIONS: Lazy<Mutex<HashMap<String, ResolutionCell>>> = Lazy::new(Default::default);
static PREPARE_SLOTS: Lazy<Semaphore> = Lazy::new(|| Semaphore::new(1));

tokio::task_local! {
    /// Set while `prepare_install` generates in the background of an install, which
    /// draws no rows of its own: the lockfile is written, and reported, once the
    /// install is done.
    static IN_BACKGROUND: ();
}

#[derive(Default)]
pub(crate) struct PreparationBatch {
    /// See [`Retained::use_absence_notes`]. The run after the install reuses what this resolved,
    /// so this has to write the notes.
    use_absence_notes: bool,
    tasks: Mutex<JoinSet<(crate::toolset::ToolRequest, Result<()>)>>,
    pending: Mutex<Vec<(Arc<Config>, ToolVersion)>>,
    requests:
        Mutex<HashMap<tokio::task::Id, (crate::toolset::ToolRequest, tokio::task::AbortHandle)>>,
    snapshots: Mutex<BTreeMap<PathBuf, InstallSnapshot>>,
    cancelled: Mutex<Vec<crate::toolset::ToolRequest>>,
}

struct InstallSnapshot {
    request: crate::toolset::ToolRequest,
    content: Option<Vec<u8>>,
}

/// A config file or lockfile that something else edited while the tools installed.
#[derive(Debug, thiserror::Error)]
#[error("{} changed during installation; retry to regenerate the lockfile", .0.display())]
pub struct ChangedDuringInstall(PathBuf);

fn snapshot(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

impl PreparationBatch {
    pub(crate) fn new(use_absence_notes: bool) -> Self {
        Self {
            use_absence_notes,
            ..Default::default()
        }
    }

    pub(crate) fn start(
        &self,
        config: Arc<Config>,
        tv: ToolVersion,
        concurrent: bool,
    ) -> Result<()> {
        {
            let mut snapshots = self.snapshots.lock().unwrap();
            let lock_path =
                lockfile_path_for_tool_source(&config, tv.request.source()).map(|(path, _)| path);
            for path in config.config_files.keys().cloned().chain(lock_path) {
                if let std::collections::btree_map::Entry::Vacant(entry) = snapshots.entry(path) {
                    let content = snapshot(entry.key())?;
                    entry.insert(InstallSnapshot {
                        request: tv.request.clone(),
                        content,
                    });
                }
            }
        }
        if !concurrent {
            self.pending.lock().unwrap().push((config, tv));
            return Ok(());
        }
        let request = tv.request.clone();
        let use_absence_notes = self.use_absence_notes;
        let handle = self.tasks.lock().unwrap().spawn(async move {
            let result = prepare_install(&config, &tv, use_absence_notes).await;
            (tv.request, result)
        });
        let task = (request, handle.clone());
        self.requests.lock().unwrap().insert(handle.id(), task);
        Ok(())
    }

    /// Stop preparing the entries of `request`, as its install failed. No lockfile is written
    /// then, and what is wrong with the tool is mostly the same on every platform, so going on
    /// would only delay the error and say it twice.
    pub(crate) fn cancel(&self, request: &crate::toolset::ToolRequest) {
        (self.pending.lock().unwrap()).retain(|(_, tv)| tv.request != *request);
        for (prepared, task) in self.requests.lock().unwrap().values() {
            if prepared == request {
                task.abort();
            }
        }
        self.cancelled.lock().unwrap().push(request.clone());
    }

    pub(crate) async fn finish(&self) -> Vec<(crate::toolset::ToolRequest, jdx_err::Report)> {
        let mut tasks = std::mem::take(&mut *self.tasks.lock().unwrap());
        let mut errors = Vec::new();
        let mut requests = std::mem::take(&mut *self.requests.lock().unwrap());
        let pending = std::mem::take(&mut *self.pending.lock().unwrap());
        let cancelled = std::mem::take(&mut *self.cancelled.lock().unwrap());
        for (config, tv) in pending {
            if let Err(error) = prepare_install(&config, &tv, self.use_absence_notes).await {
                errors.push((tv.request, error));
            }
        }
        while let Some(result) = tasks.join_next().await {
            match result {
                // The install says why.
                Ok((request, _)) if cancelled.contains(&request) => {}
                Err(error) if error.is_cancelled() => {}
                Ok((request, Err(error))) => errors.push((request, error)),
                Err(error) => {
                    record_install_failure();
                    if let Some((request, _)) = requests.remove(&error.id()) {
                        errors.push((request, err!("lockfile preparation failed: {error}")));
                    }
                }
                Ok((_, Ok(()))) => {}
            }
        }
        for (path, previous) in std::mem::take(&mut *self.snapshots.lock().unwrap()) {
            match snapshot(&path) {
                Ok(content) if content == previous.content => {}
                result => errors.push((
                    previous.request,
                    match result {
                        Err(error) => error,
                        _ => ChangedDuringInstall(path).into(),
                    },
                )),
            }
        }
        if !errors.is_empty() {
            *INSTALL_FAILURE_DETAIL.lock().unwrap() = Some(
                errors
                    .iter()
                    .map(|(_, error)| error.to_string())
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
            record_install_failure();
        }
        errors
    }
}

pub(crate) fn record_install_failure() {
    INSTALL_FAILED.store(true, Ordering::Relaxed);
}

/// Lets later installs update lockfiles again, once the files that a failed one
/// left behind are back as they were.
pub(super) fn forget_install_failure() {
    INSTALL_FAILED.store(false, Ordering::Relaxed);
    *INSTALL_FAILURE_DETAIL.lock().unwrap() = None;
}

/// No lockfile is written because an install failed earlier in the run.
#[derive(Debug, thiserror::Error)]
#[error("{0}previous lockfiles were preserved")]
pub struct LockfilesPreserved(String);

pub(crate) fn ensure_install_succeeded() -> Result<()> {
    if INSTALL_FAILED.load(Ordering::Relaxed) {
        let why = match INSTALL_FAILURE_DETAIL.lock().unwrap().as_ref() {
            Some(detail) => format!("{detail}\n"),
            None => "installation failed; ".to_string(),
        };
        return Err(LockfilesPreserved(why).into());
    }
    Ok(())
}

pub fn has_previous_file(config: &Config, path: &Path) -> bool {
    lockfile_exists(path)
        || monorepo_lockfile_migration_paths(config)
            .iter()
            .any(|(source, target)| target == path && lockfile_exists(source))
}

/// Tool maintenance must leave mixed legacy files for a native writer.
/// Filter the same inputs during planning, generation and retirement.
pub fn migration_paths(config: &Config, tools_only: bool) -> Vec<(PathBuf, PathBuf)> {
    let mut paths = monorepo_lockfile_migration_paths(config);
    if tools_only {
        paths.retain(|(source, _)| {
            !Lockfile::read(source).is_ok_and(|file| !file.native_packages.is_empty())
        });
    }
    paths
}

pub fn read_previous(
    config: &Config,
    path: &Path,
    upgrade: bool,
    tools_only: bool,
) -> Result<Lockfile> {
    let mut previous = Lockfile::read(path)?;
    let mut exists = lockfile_exists(path);
    for (source, target) in migration_paths(config, tools_only) {
        if target != path || !lockfile_exists(&source) {
            continue;
        }
        let legacy = Lockfile::read(&source)?;
        if !exists {
            previous.lockfile_version = legacy.lockfile_version;
            previous
                .generated_header_url
                .clone_from(&legacy.generated_header_url);
            exists = true;
        } else if previous.lockfile_version != legacy.lockfile_version {
            if !upgrade {
                bail!("incompatible monorepo lockfile formats; run `mise lock --upgrade`");
            }
            previous.lockfile_version = previous.lockfile_version.max(legacy.lockfile_version);
        }
        let stubs = live_tool_stub_paths(&legacy, &source);
        merge_legacy_lockfile(&mut previous, legacy, &source, config)?;
        for stub in stubs {
            previous.add_tool_stub(path, &stub)?;
        }
    }
    Ok(previous)
}

pub(crate) async fn prepare_install(
    config: &Arc<Config>,
    tv: &ToolVersion,
    use_absence_notes: bool,
) -> Result<()> {
    let Some((path, _)) = lockfile_path_for_tool_source(config, tv.request.source()) else {
        return Ok(());
    };
    if !has_previous_file(config, &path)
        && (!config.lockfile_creation_enabled()
            || tv
                .request
                .source()
                .path()
                .is_some_and(crate::config::is_global_config))
    {
        return Ok(());
    }
    let previous = read_previous(config, &path, false, true)?;
    let mut platforms =
        determine_target_platforms_from_lockfile(&path, &previous.all_platform_keys())?;
    // The installer owns the host artifact (and may fall back to a source build).
    // Start foreign artifacts first instead of contending with that download.
    platforms.retain(|platform| platform.to_key() != Platform::current().to_key());
    // Reserve at most one background worker, leaving the remaining workers for installs.
    let _permit = PREPARE_SLOTS.acquire().await?;
    let mut candidate = IN_BACKGROUND
        .scope(
            (),
            generate(
                &previous,
                &[(tv.ba().clone(), tv.clone())],
                &platforms,
                Retained {
                    config: Some(config),
                    after_install: true,
                    use_absence_notes,
                    ..Retained::unselected()
                },
                PlatformSelection::Default,
                1,
                &[],
            ),
        )
        .await
        .map_err(|error| super::write::in_lockfile(error, &path))?;
    // With no foreign target (for example `lockfile_platforms` limited to the
    // host) the candidate has no entry for the tool, so there is no graph to
    // attach to.
    let graph_tools = tools_on_platforms(&[(tv.ba().clone(), tv.clone())], &platforms);
    Box::pin(populate_uv_locks(
        config,
        &mut candidate,
        &graph_tools,
        false,
        true,
        false,
    ))
    .await?;
    Ok(())
}

fn resolution_key(ba: &crate::args::BackendArg, tv: &ToolVersion, platform: &Platform) -> String {
    let mut options = tv.request.options().clone();
    options.opts.values.sort_keys();
    options.core.install_env.sort_keys();
    let mut install_env = tv.install_env();
    install_env.sort_keys();
    // Safe mode treats a global config's local artifact differently from a
    // project's, so the two never share a cached result.
    format!(
        "{}\n{}\n{:?}\n{:?}\n{}\n{}\n{:?}\n{}",
        ba.full(),
        tv.version,
        options,
        install_env,
        platform.to_key(),
        tv.request.is_global_config_tool(),
        // Two lockfiles can have a `nix:` tool from different nixpkgs revisions. Which of them
        // a platform is locked from also depends on the platforms that have an entry. An entry
        // with another URL is not usable, or in safe mode is written with that URL.
        (ba.backend_type() == BackendType::Nix).then(|| {
            tv.lock_platforms
                .iter()
                .map(|(platform, info)| {
                    (
                        platform,
                        &info.nix_record,
                        &info.nix_man,
                        &info.checksum,
                        &info.url,
                    )
                })
                .collect_vec()
        }),
        // Only what is new is reported.
        tv.lock_unsupported_platforms.contains(&platform.to_key()),
    )
}

async fn resolve(
    ba: crate::args::BackendArg,
    tv: ToolVersion,
    platform: Platform,
) -> Result<LockResolutionResult> {
    // Two configs can agree on the options here and not on `platform`.
    let target = PlatformTarget::new(platform.clone());
    let on_target = match tv.for_target(&target) {
        Ok(on_target) => on_target.into_owned(),
        Err(_) => {
            // This reports it, and no other request can share it.
            let backend = tv.backend().ok();
            return Ok(resolve_tool_lock_info(ba, tv, platform, backend).await);
        }
    };
    let key = resolution_key(&ba, &on_target, &platform);
    let cell = RESOLUTIONS.lock().unwrap().entry(key).or_default().clone();
    Ok(cell
        .get_or_init(|| async {
            let backend = tv.backend().ok();
            // The artifact is that platform's, and so are the headers its download sends.
            let tr = on_target.request;
            let tool = ba.clone();
            let mut resolution = resolve_tool_lock_info(ba, tv, platform, backend).await;
            // Fetched in the tool's safe mode scope, as its install fetches them: a
            // project tool's artifact is wherever its release says it is.
            if let Ok(info) = &mut resolution.4
                && let Err(error) = crate::toolset::with_safe_mode_tool_scope(
                    &tool,
                    complete_artifact_checksums(&tr, info),
                )
                .await
            {
                // With its causes, as a resolve error keeps them: a full disk is in a cause.
                resolution.4 = Err(format!("{error:#}"));
            }
            resolution
        })
        .await
        .clone())
}

pub(crate) type Tool = (crate::args::BackendArg, ToolVersion);

/// Give a `nix:` tool the platforms `previous` has for its version, so that they are locked
/// again from the nixpkgs revision they came from. A newer mise pins another revision, which
/// has another build of the version or only another version. Writing the lockfile does not
/// install that build, so the tool would be missing.
pub fn use_locked_nixpkgs(
    previous: &Lockfile,
    ba: &crate::args::BackendArg,
    tv: &mut ToolVersion,
    options: &BTreeMap<String, String>,
) {
    if ba.backend_type() != BackendType::Nix {
        return;
    }
    tv.lock_platforms = previous
        .tools_for(&ba.short)
        .into_iter()
        .flatten()
        .find(|entry| {
            entry.version == tv.version
                && entry.options == *options
                && entry.backend.as_deref() == Some(ba.stored_full().as_str())
        })
        .map(|entry| entry.platforms.clone().into())
        .unwrap_or_default();
}

/// A conservative check for a complete, unfiltered warm install. Compare the
/// resolved inputs, not file timestamps: environment-dependent options and
/// verification settings can change without editing mise.toml.
///
/// Multiple requests for one short and shared dependency tables use the normal
/// generator, which owns binding conflicts and dependency-table cleanup.
pub fn is_current(
    previous: &Lockfile,
    tools: &[Tool],
    platforms: &[Platform],
    auto_prune: bool,
) -> Result<bool> {
    if tools.is_empty()
        || platforms.is_empty()
        || (auto_prune
            && previous.tools.len()
                != tools
                    .iter()
                    .filter(|(_, tv)| platforms.iter().any(|p| tv.request.is_os_supported_on(p)))
                    .count())
        || !previous.conda_packages.is_empty()
        || Settings::get().force_provenance_verify()
    {
        return Ok(false);
    }
    let mut shorts = BTreeSet::new();
    for (ba, tv) in tools {
        if !shorts.insert(&ba.short) {
            return Ok(false);
        }
        // A tool the `os` option excludes from every target has nothing to
        // lock; it is current as long as the lockfile holds no entry for it.
        if !platforms.iter().any(|p| tv.request.is_os_supported_on(p)) {
            if previous.tools_for(&ba.short).is_some() {
                return Ok(false);
            }
            continue;
        }
        let Some(entries) = previous.tools_for(&ba.short) else {
            return Ok(false);
        };
        if entries.iter().any(|entry| {
            matches!(entry.uv, Some(super::GraphRef::Inline { .. }))
                || matches!(entry.aube, Some(super::GraphRef::Inline { .. }))
        }) {
            return Ok(false);
        }
        let backend = tv.backend()?;
        // The signed catalog can supersede either a pin or an unsupported
        // target. Let the async resolver check it before reusing either.
        if backend.get_type() == BackendType::Nix {
            return Ok(false);
        }
        let stored_backend = ba.stored_full();
        let specifier = tv.request.version();
        let mut covered: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
        for platform in platforms {
            if !tv.request.is_os_supported_on(platform) {
                continue;
            }
            for platform in backend.platform_variants_for(tv, platform) {
                let options =
                    backend.locked_options(&tv.request, &PlatformTarget::new(platform.clone()))?;
                let Some((index, entry)) = entries.iter().enumerate().find(|(_, entry)| {
                    entry.version == tv.version
                        && entry.backend.as_deref() == Some(stored_backend.as_str())
                        && entry.options == options
                }) else {
                    return Ok(false);
                };
                let bindings_current = if previous.uses_request_bindings() {
                    entry.specifiers.len() == 1 && entry.specifiers.contains(&specifier)
                } else {
                    entry.specifiers.is_empty()
                };
                // Native graphs are universal and have no per-platform artifact rows.
                // Compare recorded identities only; hot auto-lock must stay lazy.
                if entry.uv.is_some() || entry.aube.is_some() {
                    if !bindings_current
                        || !entry.platforms.is_empty()
                        || entry.uv != tv.uv_lock
                        || entry.aube != tv.aube_lock
                    {
                        return Ok(false);
                    }
                    covered.entry(index).or_default();
                    continue;
                }
                let key = platform.to_key();
                let Some(info) = entry.platforms.get(&key) else {
                    // A platform the backend has no build for was tried already.
                    if !bindings_current || !entry.unsupported_platforms.contains(&key) {
                        return Ok(false);
                    }
                    covered.entry(index).or_default().insert(key);
                    continue;
                };
                if !bindings_current
                    || !can_reuse(info, &tv.version)
                    || !names_configured_download(backend.as_ref(), tv, &platform, info)
                    || needs_install_tree(backend.as_ref(), tv, &platform, info)
                {
                    return Ok(false);
                }
                validate_provenance_settings(ba, tv, &key, info)?;
                if let Some(error) = check_single_tool_provenance(
                    Some(entries),
                    &ba.short,
                    &tv.version,
                    &stored_backend,
                    &key,
                    info.provenance.as_ref(),
                ) {
                    bail!("{error}");
                }
                covered.entry(index).or_default().insert(key);
            }
        }
        // Extra versions, option variants, or platforms must still be pruned.
        // Counting distinct entries also rejects duplicate version/option rows.
        if covered.is_empty()
            || covered.len() != entries.len()
            || covered.iter().any(|(index, keys)| {
                keys.len()
                    != entries[*index].platforms.len() + entries[*index].unsupported_platforms.len()
            })
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether `info`, the entry of `tv` on `platform`, names the URL and the checksum
/// the config sets now, and a URL the backend accepts for `platform`. An entry for another
/// URL (the `url` of an `http:` tool was edited and the version kept) holds the
/// checksum of another artifact.
fn names_configured_download(
    backend: &dyn crate::backend::Backend,
    tv: &ToolVersion,
    platform: &Platform,
    info: &PlatformInfo,
) -> bool {
    let target = PlatformTarget::new(platform.clone());
    // Options that do not render for the platform name no URL there.
    let Ok(tv) = tv.for_target(&target) else {
        return false;
    };
    info.url
        .as_deref()
        .is_none_or(|url| backend.locked_url_suits_platform(&target, url))
        && backend.configured_lock_url(&tv, &target).is_none_or(|url| {
            crate::backend::static_helpers::is_lock_url(info.url.as_deref(), &url)
        })
        && backend
            .configured_lock_checksum(&tv, &target)
            .zip(info.checksum.as_deref())
            .is_none_or(|(configured, recorded)| confirms(&configured, recorded))
}

/// Whether the entry's checksum `recorded` can stay for one the config pins. One of another
/// algorithm may be of another artifact, so the entry is resolved again, which records the pinned
/// one. A weak pin is never recorded (see [`is_strong_pin`]), so that would not settle.
///
/// [`is_strong_pin`]: crate::backend::static_helpers::is_strong_pin
fn confirms(configured: &str, recorded: &str) -> bool {
    use crate::backend::static_helpers::{checksums_contradict, is_strong_pin};
    let algorithm = |checksum: &str| {
        checksum
            .split_once(':')
            .map(|(algorithm, _)| algorithm.trim().to_ascii_lowercase())
    };
    !checksums_contradict(configured, recorded)
        && (!is_strong_pin(configured) || algorithm(configured) == algorithm(recorded))
}

/// A fresh resolution describes the full set, so an empty list means any
/// additional artifacts in the previous entry have been removed.
fn same_tree_artifacts(old: &PlatformInfo, new: &PlatformInfo) -> bool {
    old.url.is_some()
        && old.url == new.url
        && old.install == new.install
        && old.checksum.is_some()
        && old.checksum == new.checksum
        && old.additional_artifacts.len() == new.additional_artifacts.len()
        && old
            .additional_artifacts
            .iter()
            .zip(&new.additional_artifacts)
            .all(|(a, b)| a.url == b.url && a.checksum.is_some() && a.checksum == b.checksum)
}

/// With install verification on, whether `info`, the entry of `tv` on
/// `platform`, still needs the digest of what an install unpacks.
fn needs_install_tree(
    backend: &dyn crate::backend::Backend,
    tv: &ToolVersion,
    platform: &Platform,
    info: &PlatformInfo,
) -> bool {
    let target = PlatformTarget::new(platform.clone());
    let Ok(tv) = tv.for_target(&target) else {
        return false;
    };
    let options = crate::install_tree::options_fingerprint(&tv);
    !info
        .tree
        .as_deref()
        .is_some_and(|tree| crate::install_tree::same_options(tree, options.as_deref()))
        && info.url.is_some()
        && !crate::install_tree::built(info)
        && crate::install_tree::enabled(false)
        && crate::install_tree::recordable(backend, &tv, &target)
}

/// With verification off, keep the previous tree for matching artifacts
/// and tool options. The lockfile doesn't identify the Packslip statement,
/// so if only its layout changed, this preserves the earlier layout's digest.
/// A later verified install can then report a mismatch.
///
/// With verification on, recompute a freshly resolved Packslip tree even
/// when the artifacts match. Other backends can reuse a matching tree.
/// To compute a tree, unpack the artifacts as an install of `tv` on
/// `platform` would and hash the result. A failure leaves the digest out
/// and the tool unverified on that platform.
///
/// `resolved` says `info` was resolved in this run, so it carries the logins
/// and headers its downloads need ([`may_ask_for_lists`]). An entry an install
/// in this run used may have come from `mise.lock`, which records none of
/// them, so its URLs are never sent to mise-versions.
async fn record_install_tree(
    tool: &crate::args::BackendArg,
    tv: &ToolVersion,
    platform: &Platform,
    previous: Option<&PlatformInfo>,
    info: &mut PlatformInfo,
    resolved: bool,
) {
    let Ok(backend) = tv.backend() else {
        return;
    };
    let verify = crate::install_tree::enabled(false);
    if verify && !needs_install_tree(backend.as_ref(), tv, platform, info) {
        return;
    }
    if !verify && (info.tree.is_some() || previous.is_none_or(|old| old.tree.is_none())) {
        return;
    }
    let target = PlatformTarget::new(platform.clone());
    let Ok(tv) = tv.for_target(&target) else {
        return;
    };
    let options = crate::install_tree::options_fingerprint(&tv);
    if let Some(old) = previous
        && old
            .tree
            .as_deref()
            .is_some_and(|tree| crate::install_tree::same_options(tree, options.as_deref()))
        && same_tree_artifacts(old, info)
        // The tree also holds what the statement, not the artifact, decides:
        // linked executables and fetched resources.
        && (!verify || backend.get_type() != crate::backend::backend_type::BackendType::Packslip)
    {
        info.tree = old.tree.clone();
        info.tree_source = old.tree_source;
        return;
    }
    if !verify {
        return;
    }
    // The backend unpacks the entry `mise lock` just resolved. Some backends
    // read the recorded URL back from the tool version, as an install does.
    let mut tv = tv.into_owned();
    tv.lock_platforms.insert(target.to_key(), info.clone());
    let unpacked = async {
        let dir = crate::install_tree::scratch_dir()?;
        let dest = dir.path().join("install");
        if resolved
            && let Some(digest) = listed_install_tree(
                backend.as_ref(),
                &tv,
                &target,
                info,
                &dir.path().join("listed"),
                &dest,
            )
            .await
        {
            return Ok((digest, Some(ChecksumSource::VersionsHost)));
        }
        crate::file::remove_all(&dest)?;
        let artifacts =
            download_locked_artifacts(&tv.request, &target, info, &dir.path().join("artifacts"))
                .await?;
        backend.unpack_artifacts(&tv, &target, &artifacts, &dest)?;
        ensure_layout_as_on_target()?;
        let rule = crate::install_tree::Rule::for_target(&target);
        jdx_err::Ok((crate::install_tree::digest(&dest, rule)?, None))
    };
    // It downloads the tool's artifacts, as `complete_artifact_checksums` does.
    match crate::toolset::with_safe_mode_tool_scope(tool, unpacked).await {
        Ok((digest, source)) => {
            info.tree = Some(crate::install_tree::recorded_value(
                &digest,
                options.as_deref(),
            ));
            info.tree_source = source;
        }
        Err(err) => warn!(
            "{}: cannot record the tree digest for {}: {err:#}",
            tv.style(),
            target.to_key()
        ),
    }
}

/// Fail when the install just laid out for a Windows target missed a file it
/// looked for by name while one whose name differs only in case is there:
/// Windows finds it whatever the case, so an install there would leave other
/// files ([`crate::backend::static_helpers::exists`]).
fn ensure_layout_as_on_target() -> jdx_err::Result<()> {
    jdx_err::ensure!(
        !crate::backend::static_helpers::unpack_depends_on_case(),
        "laying the install out for Windows looks up a name by case, which Windows does not tell apart"
    );
    Ok(())
}

/// Whether mise-versions may be asked to list `info`'s artifacts: none is
/// downloaded with a login, or with headers that are its own, which a
/// private artifact needs. A forge release asset is downloaded with the
/// forge's headers for its API URL (`url_api`): the configured token, if
/// any, which every install of a public release sends too, so those say
/// nothing about the artifact. An http backend's `headers` option or a vfox
/// plugin's headers do. Whether each URL may be sent at all is
/// [`crate::versions_host::may_list_artifact`]'s call.
pub(crate) fn may_ask_for_lists(info: &PlatformInfo) -> bool {
    let public = |download_url: &Option<crate::lockfile::LoginUrl>,
                  download_url_api: &Option<crate::lockfile::LoginUrl>,
                  headers: &Option<DownloadHeaders>,
                  url_api: Option<&str>| {
        download_url.is_none()
            && download_url_api.is_none()
            && match headers {
                None => true,
                Some(DownloadHeaders::Client(_)) => url_api.is_some(),
                Some(DownloadHeaders::Plugin(_)) => false,
            }
    };
    public(
        &info.download_url,
        &info.download_url_api,
        &info.download_headers,
        info.url_api.as_deref(),
    ) && info.additional_artifacts.iter().all(|a| {
        public(
            &a.download_url,
            &a.download_url_api,
            &a.download_headers,
            a.url_api.as_deref(),
        )
    })
}

/// The tree digest of `info`'s artifacts on `target`, from the lists of their
/// entries mise-versions has ([`crate::versions_host::archive_list`]), without
/// downloading them: each is rebuilt under `dir` with the same entries holding
/// placeholders ([`mise_archive_list::stand_in`]), unpacked into `dest` by the
/// backend's own install code, and hashed as the contents the lists give.
/// `None` when mise-versions does not have every list, or may not be asked
/// ([`may_ask_for_lists`]): an artifact with no sha256, a login, headers of
/// its own, a URL it may not be sent
/// ([`crate::versions_host::may_list_artifact`]), or a tool from a repository
/// in `versions_host_exclude`, wherever its artifacts are downloaded from.
async fn listed_install_tree(
    backend: &dyn crate::backend::Backend,
    tv: &ToolVersion,
    target: &PlatformTarget,
    info: &PlatformInfo,
    dir: &std::path::Path,
    dest: &std::path::Path,
) -> Option<String> {
    // The URL check only sees github.com downloads; a tool of an excluded
    // repository may download from another host, and stays private there too.
    // A packslip tool's repository is the statement's, not its name: with
    // any exclusion set, its artifacts are downloaded, not listed.
    let packslip_excluded = backend.get_type()
        == crate::backend::backend_type::BackendType::Packslip
        && !crate::config::Settings::get()
            .versions_host_exclude
            .is_empty();
    // An http install may name its download after a redirect, which a list of
    // the artifact's entries cannot say.
    if backend.ba().backend_type() == crate::backend::backend_type::BackendType::Http
        || packslip_excluded
        || !backend.lists_artifacts(tv)
        || !may_ask_for_lists(info)
        || mise_util::versions_host::backend_excluded(&backend.ba().full_without_opts())
    {
        return None;
    }
    let mut artifacts = vec![(info.url.as_deref()?, info.checksum.as_deref()?)];
    for artifact in &info.additional_artifacts {
        artifacts.push((artifact.url.as_str(), artifact.checksum.as_deref()?));
    }
    // Named as `download_locked_artifacts` names the downloads: the install
    // reads a format and a binary's name off the file name.
    let paths: Vec<std::path::PathBuf> = artifacts
        .iter()
        .enumerate()
        .map(|(index, (url, _))| {
            dir.join(index.to_string())
                .join(crate::backend::static_helpers::get_filename_from_url(url))
        })
        .collect();
    if backend.needs_real_artifacts(tv, target, &paths) {
        return None;
    }
    let formats = backend.artifact_formats(tv, target, &paths);
    let mut lists = Vec::with_capacity(artifacts.len());
    for (index, (((url, checksum), path), format)) in
        artifacts.iter().zip(&paths).zip(formats).enumerate()
    {
        let sha256 = checksum.strip_prefix("sha256:")?;
        let format = mise_archive_list::Format::from_name(&format.to_string())?;
        let list = crate::versions_host::archive_list(sha256, format, url).await?;
        let written = mise_archive_list::stand_in(index, &list)
            .map_err(jdx_err::Report::from)
            .and_then(|bytes| {
                crate::file::create_dir_all(path.parent().unwrap())?;
                crate::file::write(path, bytes)
            });
        if let Err(err) = written {
            debug!("mise lock: cannot rebuild {url} from its list: {err:#}");
            return None;
        }
        lists.push(list);
    }
    let rule = crate::install_tree::Rule::for_target(target);
    let digest = backend
        .unpack_artifacts(tv, target, &paths, dest)
        .and_then(|()| {
            // A stand-in has the entries but not their contents, so a layout
            // chosen by what a file holds (a shebang, for a Windows target)
            // would be another than the real install's.
            jdx_err::ensure!(
                !crate::backend::static_helpers::unpack_read_contents(),
                "laying the install out reads file contents, which the lists do not have"
            );
            ensure_layout_as_on_target()?;
            backend.digest_listed_tree(dest, &lists, rule)
        });
    match digest {
        Ok(digest) => Some(digest),
        Err(err) => {
            debug!(
                "mise lock: cannot take {}'s tree digest for {} from mise-versions' lists: {err:#}",
                tv.style(),
                target.to_key()
            );
            None
        }
    }
}

pub(super) fn has_login(url: &str) -> bool {
    crate::backend::static_helpers::lock_url(url) != url
}

/// An entry whose URL names another release was left behind when its `version`
/// was rewritten (Renovate does this), so it is refreshed, not reused. An entry
/// whose URL holds a login is not current either: it is resolved again, so
/// it is written without the login, and the pins it keeps
/// ([`keep_pins_recorded_with_a_login`]) are checked by downloading the
/// artifact with the URL and headers the backend resolves for a locked
/// install. Reused as it was, the check could only download it anonymously.
///
/// An entry pinned by md5 or sha1 is refreshed too, so it gets a stronger pin.
fn can_reuse(info: &PlatformInfo, version: &str) -> bool {
    info.checksum
        .as_deref()
        .is_some_and(|c| !is_weak_checksum(c))
        && info.url.as_deref().is_some_and(|url| {
            super::url_contradicts_version(version, url).is_none() && !has_login(url)
        })
        && !info.url_api.as_deref().is_some_and(has_login)
        && info.signer.is_none()
        && info.additional_artifacts.iter().all(|artifact| {
            artifact
                .checksum
                .as_deref()
                .is_some_and(|c| !is_weak_checksum(c))
                && super::url_contradicts_version(version, &artifact.url).is_none()
                && !has_login(&artifact.url)
                && !artifact.url_api.as_deref().is_some_and(has_login)
        })
        && !Settings::get().force_provenance_verify()
}

/// `recorded`, an entry of the lockfile read, as the resolution of an entry
/// reused, with its pins, without asking the release host again, which may
/// be down: when it is current ([`can_reuse`]).
pub(super) fn reused_resolution(recorded: &PlatformInfo, version: &str) -> Option<PlatformInfo> {
    can_reuse(recorded, version).then(|| recorded.clone())
}

/// The checksums of `old`, an entry whose URLs held a login, carried into
/// `new`, the entry the backend resolved again, for each artifact both name
/// (the same URL once the login is left out). Taking the login out of a URL
/// does not change the artifact, so it does not re-pin it: an entry with no
/// login is reused with the checksums it has, and so is this one. A pin
/// carried here is written only once the artifact is checked against it
/// ([`write_entry`](super::write::write_entry)), so the provenance resolved,
/// for bytes that match it too, stays, and where the resolution has none, the
/// provenance `old` recorded for the pinned bytes comes with the pin. A pin
/// the resolution gave too is left with the source the resolution gives it.
///
/// Only a sha256, blake3 or sha512 pin is carried. An md5 or sha1 one is
/// replaced, as [`can_reuse`] has it, by [`upgrade_weak_pins_recorded_with_a_login`].
pub(super) fn keep_pins_recorded_with_a_login(old: &PlatformInfo, new: &mut PlatformInfo) {
    use crate::backend::static_helpers::is_lock_url;
    // A checksum with no algorithm mise checks pins nothing: the download
    // checked at write gives the sha256 that replaces it.
    let strong = |checksum: Option<&str>| checksum.is_some_and(is_strong_pin);
    let old_has_login = old.url.as_deref().is_some_and(has_login)
        || old.url_api.as_deref().is_some_and(has_login)
        || old
            .additional_artifacts
            .iter()
            .any(|a| has_login(&a.url) || a.url_api.as_deref().is_some_and(has_login));
    if !old_has_login {
        return;
    }
    // A pin the resolution gave too keeps the source the resolution gives it.
    if strong(old.checksum.as_deref())
        && old.checksum != new.checksum
        && let Some(url) = new.url.as_deref()
        && is_lock_url(old.url.as_deref(), url)
    {
        new.checksum = old.checksum.clone();
        new.checksum_source = old.checksum_source;
        if new.provenance.is_none() {
            new.provenance = old.provenance.clone();
        }
        new.provenance_verified = new.provenance_verified.or(old.provenance_verified);
    }
    for artifact in &mut new.additional_artifacts {
        if let Some(old) = old.additional_artifacts.iter().find(|old| {
            strong(old.checksum.as_deref())
                && old.checksum != artifact.checksum
                && is_lock_url(Some(old.url.as_str()), &artifact.url)
        }) {
            artifact.checksum = old.checksum.clone();
            artifact.checksum_source = old.checksum_source;
            if artifact.provenance.is_none() {
                artifact.provenance = old.provenance.clone();
            }
            artifact.provenance_verified = artifact.provenance_verified.or(old.provenance_verified);
        }
    }
}

/// `headers`, resolved for the endpoint `new_url` and `new_api` name, when
/// [`artifact_checksum`] would send them to an endpoint of `old_url` and
/// `old_api` on the same server and scheme. A forge that moved its API keeps
/// its token: the old endpoint in `mise.lock` is another server.
pub(super) fn headers_for_old_urls<'a>(
    old_url: &str,
    old_api: Option<&str>,
    new_url: Option<&str>,
    new_api: Option<&str>,
    headers: Option<&'a DownloadHeaders>,
) -> Option<&'a DownloadHeaders> {
    let sent_to = url::Url::parse(old_api.unwrap_or(old_url)).ok()?;
    let built_for = url::Url::parse(new_api.or(new_url)?).ok()?;
    (sent_to.scheme() == built_for.scheme() && crate::http::same_server(&built_for, &sent_to))
        .then_some(headers)
        .flatten()
}

/// The API URL an artifact whose entry names `download_url` and
/// `download_url_api` is downloaded from when the install downloads it from
/// that URL alone, as from a forge on a custom API (see `lock_download_urls`
/// in the github backend). It holds the login the install sends there.
pub(crate) fn api_only_download_url<'a>(
    download_url: Option<&crate::lockfile::LoginUrl>,
    download_url_api: Option<&'a crate::lockfile::LoginUrl>,
) -> Option<&'a str> {
    download_url_api
        .filter(|api| download_url == Some(*api))
        .map(crate::lockfile::LoginUrl::as_str)
}

/// Where [`upgrade_weak_pins_recorded_with_a_login`] downloads an artifact
/// recorded at `old_url` and `old_api` to check its old pin: the URL, the API
/// URL and the headers to send. An artifact the install downloads from the
/// API URL `install_api` alone is checked there, with the login that URL
/// holds and the `headers` the install sends: the browser URL could serve
/// other bytes than the attachment the new checksum hashes, and the install
/// sends no login `old` recorded. Anything else is downloaded from the URLs
/// `old` recorded, with their logins, and `headers` only reach the server of
/// `new_url` and `new_api` they were resolved for.
pub(crate) fn old_pin_download<'a>(
    (old_url, old_api): (&str, Option<&str>),
    install_api: Option<&str>,
    (new_url, new_api): (Option<&str>, Option<&str>),
    headers: Option<&'a DownloadHeaders>,
) -> (String, Option<String>, Option<&'a DownloadHeaders>) {
    if let Some(api) = install_api {
        return (api.to_owned(), Some(api.to_owned()), headers);
    }
    (
        old_url.to_owned(),
        old_api.map(str::to_owned),
        headers_for_old_urls(old_url, old_api, new_url, new_api, headers),
    )
}

/// The API URL to check an old pin through: `old`, the one its entry recorded,
/// or, for a request that must not go to a URL only the lockfile names
/// ([`names_no_downloads`](super::names_no_downloads)), the one the resolution
/// gives, `new`, unless both are the same.
fn old_pin_api_url<'a>(
    tr: &crate::toolset::ToolRequest,
    old: Option<&'a str>,
    new: Option<&'a str>,
) -> Option<&'a str> {
    use crate::backend::static_helpers::is_lock_url;
    let resolved = || new.is_some_and(|new| is_lock_url(old, new));
    if !super::names_no_downloads(tr) || resolved() {
        old
    } else {
        new
    }
}

/// The md5 or sha1 pins of `old`, an entry whose URLs held a login, replaced in
/// `new` by the sha256 of each artifact both name. The artifact is downloaded
/// from `old`'s URLs, with the login, or from the API URL alone the install
/// downloads it from, as [`old_pin_download`] picks, and checked against the
/// old pin and the checksum just resolved. [`complete_artifact_checksums`] would download it
/// from `new`'s URL, which leaves the login out, and a server that needs the
/// login would refuse it.
///
/// Returns the artifacts of `new` it checked, each with the old pin it checked
/// it against, so [`check_replaced_weak_pins`] does not download them again
/// without the login.
async fn upgrade_weak_pins_recorded_with_a_login(
    tr: &crate::toolset::ToolRequest,
    old: &PlatformInfo,
    new: &mut PlatformInfo,
) -> Result<Vec<CheckedPin>> {
    let mut verified = Vec::new();
    use crate::backend::static_helpers::is_lock_url;
    let weak = |checksum: Option<&str>| checksum.filter(|c| is_weak_checksum(c)).map(str::to_owned);
    if let Some(pin) = weak(old.checksum.as_deref())
        && let Some(old_url) = old.url.as_deref()
        && (has_login(old_url) || old.url_api.as_deref().is_some_and(has_login))
        && is_lock_url(Some(old_url), new.url.as_deref().unwrap_or_default())
    {
        let mut expected = vec![(pin.as_str(), LOCKED_CHECKSUM)];
        expected.extend(new.checksum.as_deref().map(|c| (c, RELEASE_CHECKSUM)));
        let old_api = old_pin_api_url(tr, old.url_api.as_deref(), download_url_api(new));
        let (url, url_api, headers) = old_pin_download(
            (old_url, old_api),
            api_only_download_url(new.download_url.as_ref(), new.download_url_api.as_ref()),
            (new.url.as_deref(), new.url_api.as_deref()),
            new.download_headers.as_ref(),
        );
        new.checksum = Some(
            artifact_checksum(Some(tr), &url, url_api.as_deref(), headers, &expected)
                .await
                .wrap_err(
                    "cannot check the md5 or sha1 checksum in mise.lock, so it is not replaced",
                )?,
        );
        new.checksum_source = None;
        verified.push(CheckedPin {
            artifact: None,
            pin,
        });
    }
    for (index, artifact) in new.additional_artifacts.iter_mut().enumerate() {
        let Some((old, pin)) = old.additional_artifacts.iter().find_map(|old| {
            let login = has_login(&old.url) || old.url_api.as_deref().is_some_and(has_login);
            (login && is_lock_url(Some(old.url.as_str()), &artifact.url))
                .then(|| weak(old.checksum.as_deref()).map(|pin| (old, pin)))
                .flatten()
        }) else {
            continue;
        };
        let mut expected = vec![(pin.as_str(), LOCKED_CHECKSUM)];
        expected.extend(artifact.checksum.as_deref().map(|c| (c, RELEASE_CHECKSUM)));
        let (_, new_api) = artifact_download_urls(artifact);
        let old_api = old_pin_api_url(tr, old.url_api.as_deref(), new_api.as_deref());
        let (url, url_api, headers) = old_pin_download(
            (&old.url, old_api),
            api_only_download_url(
                artifact.download_url.as_ref(),
                artifact.download_url_api.as_ref(),
            ),
            (Some(&artifact.url), artifact.url_api.as_deref()),
            artifact.download_headers.as_ref(),
        );
        artifact.checksum = Some(
            artifact_checksum(Some(tr), &url, url_api.as_deref(), headers, &expected)
                .await
                .wrap_err(
                    "cannot check the md5 or sha1 checksum in mise.lock, so it is not replaced",
                )?,
        );
        artifact.checksum_source = None;
        verified.push(CheckedPin {
            artifact: Some(index),
            pin,
        });
    }
    Ok(verified)
}

/// An artifact of an entry, checked against the old pin `pin`: the main
/// artifact when `artifact` is `None`, else that additional artifact.
#[derive(Debug, PartialEq, Eq)]
struct CheckedPin {
    artifact: Option<usize>,
    pin: String,
}

/// Two lockfile entries name the same conda package (one record per platform
/// and package name, shared by every entry) and need it from different URLs or
/// with different checksums. Writing either record would point the other entry
/// at a package it was not resolved with, so the lockfile is not written.
#[derive(Debug)]
pub struct CondaPackageConflict {
    platform: String,
    basename: String,
    /// The entry being written, as `short@version`, and the record it needs.
    tool: String,
    package: crate::backend::conda::CondaPackageInfo,
    /// The entry the lockfile already holds the record for.
    other: String,
    other_package: crate::backend::conda::CondaPackageInfo,
    /// The lockfile, once the caller names it ([`CondaPackageConflict::in_lockfile`]).
    lockfile: Option<PathBuf>,
}

impl CondaPackageConflict {
    /// `error` with the lockfile it was not written to named, when it is a
    /// conflict; any other error as it is.
    pub fn in_lockfile(error: jdx_err::Report, lockfile: &Path) -> jdx_err::Report {
        match error.downcast::<Self>() {
            Ok(mut conflict) => {
                conflict.lockfile = Some(lockfile.to_path_buf());
                conflict.into()
            }
            Err(error) => error,
        }
    }
}

impl std::fmt::Display for CondaPackageConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use crate::backend::static_helpers::lock_url;
        let describe = |package: &crate::backend::conda::CondaPackageInfo| match &package.checksum {
            Some(checksum) => format!("{} ({checksum})", lock_url(&package.url)),
            None => lock_url(&package.url),
        };
        let lockfile = self
            .lockfile
            .as_deref()
            .map_or_else(|| "mise.lock".to_string(), display_path);
        write!(
            f,
            "{} and {} both need conda package {} on {}, from different sources: \
             {} needs {}, {} needs {}. {lockfile} keeps one record per package \
             name on a platform, so the record was not replaced; lock the tools in \
             separate lockfiles or resolve them from the same channel",
            self.tool,
            self.other,
            self.basename,
            self.platform,
            self.tool,
            describe(&self.package),
            self.other,
            describe(&self.other_package),
        )
    }
}

impl std::error::Error for CondaPackageConflict {}

/// The conflict writing `package`, the record of conda package `basename` on
/// `platform` that entry `tool` (short, version, options) needs, into
/// `lockfile` would cause: the record there differs, in its URL without a
/// login or in a checksum of the same algorithm, and another entry that
/// `still_needs` it (given its short name) names it. A record no such entry
/// names is replaced.
pub(super) fn conda_package_conflict(
    lockfile: &Lockfile,
    platform: &str,
    basename: &str,
    package: &crate::backend::conda::CondaPackageInfo,
    tool: (&str, &str, &BTreeMap<String, String>),
    still_needs: impl Fn(&str, &LockfileTool) -> bool,
) -> Option<CondaPackageConflict> {
    use crate::backend::static_helpers::is_lock_url;
    let existing = lockfile.get_conda_package(platform, basename)?;
    let checksums_differ = match (&existing.checksum, &package.checksum) {
        // A malformed pin, such as a bare hash, pins nothing: it is what
        // `mise lock` repairs, also in a record other entries name.
        (Some(existing), _) if !crate::hash::is_well_formed_checksum(existing) => false,
        (Some(existing), Some(new)) => match (existing.split_once(':'), new.split_once(':')) {
            (Some((a, existing)), Some((b, new))) => a == b && !existing.eq_ignore_ascii_case(new),
            _ => existing != new,
        },
        _ => false,
    };
    if is_lock_url(Some(&existing.url), &package.url) && !checksums_differ {
        return None;
    }
    let (short, version, options) = tool;
    let other = lockfile.tools.iter().find_map(|(other_short, entries)| {
        entries
            .iter()
            .filter(|entry| {
                !(other_short == short && entry.version == version && entry.options == *options)
                    && still_needs(other_short, entry)
            })
            .find(|entry| {
                entry
                    .platforms
                    .get(platform)
                    .and_then(|info| info.conda_deps.as_ref())
                    .is_some_and(|deps| deps.iter().any(|dep| dep == basename))
            })
            .map(|entry| format!("{other_short}@{}", entry.version))
    })?;
    Some(CondaPackageConflict {
        platform: platform.to_string(),
        basename: basename.to_string(),
        tool: format!("{short}@{version}"),
        package: package.clone(),
        other,
        other_package: existing.clone(),
        lockfile: None,
    })
}

/// Whether a `[conda-packages]` entry that `info` names is recorded with a login.
fn conda_deps_have_login(previous: &Lockfile, platform: &str, info: &PlatformInfo) -> bool {
    info.conda_deps.iter().flatten().any(|key| {
        previous
            .get_conda_package(platform, key)
            .is_some_and(|package| has_login(&package.url))
    })
}

/// A conda entry is reused only while its own checksum is a full digest and every
/// `[conda-packages]` entry it names is in the lockfile under a key that names its
/// channel, has a checksum that can be verified and may be installed with it; otherwise the tool is resolved again, which rewrites its
/// dependencies under keys that name their channel, with the checksums their channel
/// declares.
fn conda_deps_reusable(previous: &Lockfile, platform: &str, info: &PlatformInfo) -> bool {
    let Some(deps) = &info.conda_deps else {
        return true;
    };
    let Some(main_url) = info.url.as_deref() else {
        return false;
    };
    // The tool's own package is verified against its whole digest when installed.
    if !info
        .checksum
        .as_deref()
        .is_some_and(crate::hash::is_well_formed_checksum)
    {
        return false;
    }
    deps.iter().all(|key| {
        key.contains('@')
            && previous
                .get_conda_package(platform, key)
                .is_some_and(|package| {
                    package
                        .checksum
                        .as_deref()
                        .is_some_and(crate::hash::is_well_formed_checksum)
                        && CondaBackend::check_locked_dependency(key, package, main_url).is_ok()
                })
    })
}

/// How the target platforms were chosen. Platforms the user named are replaced
/// individually and warn when a tool has no build for one of them.
pub enum PlatformSelection {
    /// Taken from the lockfile or the common default set
    Default,
    /// Listed in the `lockfile_platforms` setting
    Configured(BTreeSet<String>),
    /// Passed with `mise lock --platform`
    Explicit(BTreeSet<String>),
}

/// Which entries of the lockfile read that `tools` does not lock go into the
/// generated one, as they were. They go in before any entry is written, so a
/// conda package record they name is checked like any other kept entry's.
pub struct Retained<'a> {
    /// Every tool `tools` does not select: a run limited to some tools keeps
    /// the others
    pub unselected: bool,
    /// Tools (by short name) an install withholds from the lockfile: their
    /// entries at versions `tools` does not lock
    pub withheld: &'a BTreeSet<String>,
    /// `tools` lacks some requests, because safe mode skipped a task file or
    /// a config `include`, or a monorepo config root is not checked out: every
    /// tool keeps its entries at versions `tools` does not lock. The same holds
    /// below wherever a task file is said to be skipped
    pub task_file_skipped: bool,
    /// The revision the generated lockfile is written at, when it is not the
    /// one read (`mise lock --upgrade` raises it after generating). Below
    /// revision 5 a package whose pins disagree keeps its old entries, since
    /// the conflict cannot be recorded apart from them.
    pub lockfile_version: Option<u32>,
    /// The config the resolution runs under: its `[env]` picks the npm registry
    /// a dependency graph is resolved against. `None` is the config of the
    /// directory mise runs in, as `mise lock` resolves.
    pub config: Option<&'a Arc<Config>>,
    /// The lockfile is updated after an install or a config change, not by `mise lock`.
    /// Output that is not redrawn then has one line in total, not one per target. What
    /// can't be checked without a network is a warning (see [`Unchecked`]).
    pub after_install: bool,
    /// Resolve every entry again, also after an install, as `mise upgrade` does. Otherwise an
    /// install keeps the entries that would only come out the same
    /// ([`kept_lock_info`](crate::backend::Backend::kept_lock_info)).
    pub recheck: bool,
    /// `mise install` changes no tool, so for a platform that the lockfile lists as unsupported, a
    /// `nix:` tool can use the note in the cache that nixpkgs lacks it there.
    pub use_absence_notes: bool,
    /// Where to say which platforms the lockfile lacks, since their lookup after an install
    /// did not tell whether they have the version
    pub not_known: Option<&'a NotKnown>,
    /// Lock rolling versions (`nightly`) from what they point at now, as
    /// `mise lock --bump` does. Their name never changes, so nothing else says
    /// that their entry is out of date.
    pub refresh_rolling: bool,
}

/// The tool, version and platform of each [`LockResolutionStatus::NotKnown`].
pub type NotKnown = Mutex<BTreeSet<(String, String, String)>>;

static NONE_WITHHELD: BTreeSet<String> = BTreeSet::new();

impl Retained<'static> {
    /// Keep every tool `tools` does not select.
    pub fn unselected() -> Self {
        Self {
            unselected: true,
            withheld: &NONE_WITHHELD,
            task_file_skipped: false,
            lockfile_version: None,
            config: None,
            after_install: false,
            recheck: false,
            use_absence_notes: false,
            not_known: None,
            refresh_rolling: false,
        }
    }

    /// Keep nothing `tools` does not lock.
    pub fn none() -> Self {
        Self {
            unselected: false,
            withheld: &NONE_WITHHELD,
            task_file_skipped: false,
            lockfile_version: None,
            config: None,
            after_install: false,
            recheck: false,
            use_absence_notes: false,
            not_known: None,
            refresh_rolling: false,
        }
    }
}

impl Retained<'_> {
    fn withholds(&self, short: &str) -> bool {
        self.withheld
            .iter()
            .any(|withheld| crate::toolset::install_state::state_short(withheld) == short)
    }

    /// Whether `short`'s entries at versions `tools` does not lock are kept.
    fn keeps_unlocked(&self, short: &str) -> bool {
        self.task_file_skipped || self.withholds(short)
    }
}

/// What an update after an install could not check, since its source can't be reached or did
/// not tell. The tools are installed by then, so this doesn't fail the command, as it does
/// `mise lock`.
#[derive(Default)]
struct Unchecked {
    /// Platforms for which mise can't tell whether they have the version, or can't install
    /// it with what it needs, whether an entry was kept for them, and the first error
    not_known: BTreeMap<(String, bool), (Vec<String>, String)>,
    /// Platforms whose entry stays as it was
    kept: BTreeMap<String, Vec<String>>,
    /// Platforms that have no entry yet
    missing: BTreeMap<String, Vec<String>>,
}

impl Unchecked {
    /// The entry of an earlier run to keep for `platform`, if the backend can use it.
    fn keep(
        tv: &ToolVersion,
        platform: &str,
        previous: Option<&PlatformInfo>,
    ) -> Option<PlatformInfo> {
        let backend = tv.backend().ok()?;
        previous
            .filter(|info| {
                backend
                    .locked_entry_error(tv, platform, Some(info))
                    .is_none()
            })
            .cloned()
    }

    fn not_known(&mut self, short: &str, version: &str, platform: &str, kept: bool, error: &str) {
        let error = error
            .strip_prefix(&format!("failed to resolve {short} for {platform}: "))
            .unwrap_or(error);
        self.not_known
            .entry((format!("{short}@{version}"), kept))
            .or_insert_with(|| (Vec::new(), error.to_owned()))
            .0
            .push(platform.to_owned());
    }

    fn messages(&self) -> Vec<String> {
        let list = |tools: &BTreeMap<String, Vec<String>>| {
            tools
                .iter()
                .map(|(tool, platforms)| format!("{tool} ({})", platforms.join(", ")))
                .join(", ")
        };
        let mut messages = Vec::new();
        for ((tool, kept), (platforms, error)) in &self.not_known {
            let platforms = platforms.join(", ");
            messages.push(if *kept {
                format!("kept the lockfile entry of {tool} for {platforms} unchecked: {error}")
            } else {
                format!("{tool} is not in the lockfile for {platforms}: {error}")
            });
        }
        if !self.kept.is_empty() {
            messages.push(format!(
                "kept lockfile entries without checking them, as their source can't be reached: {}",
                list(&self.kept)
            ));
        }
        if !self.missing.is_empty() {
            messages.push(format!(
                "not in the lockfile yet, as their source can't be reached: {}. Run `mise lock` \
                 when it can",
                list(&self.missing)
            ));
        }
        messages
    }
}

/// The tools whose entries [`generate`] restores once it has written the
/// rest: those an install withholds, or every tool while a task file is
/// skipped.
fn unlocked_or_skipped(previous: &Lockfile, retained: &Retained<'_>) -> Vec<String> {
    previous
        .tools
        .keys()
        .filter(|short| retained.keeps_unlocked(short))
        .cloned()
        .collect()
}

impl PlatformSelection {
    /// The platforms the user named, if they chose any
    pub fn named(&self) -> Option<BTreeSet<String>> {
        match self {
            Self::Default => None,
            Self::Configured(named) | Self::Explicit(named) => Some(named.clone()),
        }
    }
}

/// The platform records [`generate`] leaves out of `tools` on purpose, with the same
/// backend variants it skips: those a request's `os` option excludes. Each names the entry
/// the request would have locked there, with its backend and options.
///
/// Generation reads no options on an excluded platform, so options mise cannot work out
/// there (an invalid `libc`, say) do not fail the run here either: they name no entry,
/// and an old row they would have matched is kept rather than dropped.
pub fn os_excluded_platforms(tools: &[Tool], platforms: &[Platform]) -> super::ExcludedPlatforms {
    let mut excluded = super::ExcludedPlatforms::new();
    for (ba, tv) in tools {
        let Ok(backend) = tv.backend() else {
            continue;
        };
        let short = crate::toolset::install_state::state_short(&ba.short).into_owned();
        for platform in platforms {
            if tv.request.is_os_supported_on(platform) {
                continue;
            }
            for platform in backend.platform_variants_for(tv, platform) {
                let options = match backend
                    .locked_options(&tv.request, &PlatformTarget::new(platform.clone()))
                {
                    Ok(options) => options,
                    Err(err) => {
                        debug!(
                            "keeping {short}@{} rows for {}: {err}",
                            tv.version,
                            platform.to_key()
                        );
                        continue;
                    }
                };
                excluded.insert(super::ExcludedPlatform {
                    tool: short.clone(),
                    version: tv.version.clone(),
                    backend: ba.stored_full(),
                    options,
                    platform: platform.to_key(),
                    specifier: tv.request.version(),
                });
            }
        }
    }
    excluded
}

/// The tool, version, options and platform of a lookup.
type Target = (String, String, BTreeMap<String, String>, String);

/// The `targets` that `lockfile` has no platform for.
fn without_platform(lockfile: &Lockfile, mut targets: Vec<Target>) -> Vec<Target> {
    targets.retain(|(short, version, options, platform)| {
        lockfile
            .platform_info(short, version, options, platform)
            .is_none()
    });
    targets
}

fn remove_platforms(lockfile: &mut Lockfile, targets: &[Target]) {
    for (short, version, options, platform) in targets {
        for entry in lockfile.tools.get_mut(short).into_iter().flatten() {
            if entry.version == *version && entry.options == *options {
                entry.platforms.remove(platform);
            }
        }
    }
}

/// `previous` without the platforms of the rolling versions in `tools` whose pins
/// are not kept: every one when `retained` asks for that, else those an install in
/// `installed` moved off, as `mise upgrade` does: one that did not take its
/// version, and so its artifact, from the lockfile.
async fn without_moved_rolling_versions<'a>(
    previous: &'a Lockfile,
    tools: &[Tool],
    platforms: &[Platform],
    retained: &Retained<'_>,
    installed: &[ToolVersion],
) -> Result<Cow<'a, Lockfile>> {
    let mut pins = Cow::Borrowed(previous);
    let mut checked = BTreeSet::new();
    for (ba, tv) in tools {
        let stored_backend = ba.stored_full();
        let backend = tv.backend()?;
        // Requests for one version with other options have entries of their own.
        let mut options = BTreeSet::new();
        for platform in platforms {
            // Nothing is locked here, so options that cannot be read do not matter.
            if !tv.request.is_os_supported_on(platform) {
                continue;
            }
            for platform in backend.platform_variants_for(tv, platform) {
                options
                    .insert(backend.locked_options(&tv.request, &PlatformTarget::new(platform))?);
            }
        }
        let is_entry = |entry: &LockfileTool| {
            entry.version == tv.version
                && entry.backend.as_deref() == Some(stored_backend.as_str())
                && options.contains(&entry.options)
        };
        if !previous
            .tools_for(&ba.short)
            .is_some_and(|entries| entries.iter().any(is_entry))
        {
            continue;
        }
        let moved = || {
            installed.iter().any(|actual| {
                actual.ba().full() == ba.full()
                    && actual.version == tv.version
                    && actual.request.options() == tv.request.options()
                    && !actual.resolved_from_lockfile()
            })
        };
        if !(retained.refresh_rolling || moved())
            || !checked.insert((
                ba.short.clone(),
                stored_backend.clone(),
                tv.version.clone(),
                options.clone(),
            ))
        {
            continue;
        }
        let config = match retained.config {
            Some(config) => config.clone(),
            None => Config::get().await?,
        };
        match backend.is_rolling_version(&config, &tv.version).await {
            Ok(true) => {}
            Ok(false) => continue,
            Err(err) => {
                warn!(
                    "keeping the locked {}@{}: cannot tell whether it is a rolling version: {err:#}",
                    ba.short, tv.version
                );
                continue;
            }
        }
        debug!(
            "locking {}@{} again: it is a rolling version",
            ba.short, tv.version
        );
        let short = crate::toolset::install_state::state_short(&ba.short);
        for entry in pins
            .to_mut()
            .tools
            .get_mut(short.as_ref())
            .into_iter()
            .flatten()
        {
            if is_entry(entry) {
                entry.platforms.clear();
            }
        }
    }
    Ok(pins)
}

pub async fn generate(
    previous: &Lockfile,
    tools: &[Tool],
    platforms: &[Platform],
    retained: Retained<'_>,
    platform_selection: PlatformSelection,
    jobs: usize,
    installed: &[ToolVersion],
) -> Result<Lockfile> {
    let output_version = retained
        .lockfile_version
        .unwrap_or(previous.lockfile_version);
    let mut candidate = Lockfile {
        lockfile_version: previous.lockfile_version,
        generated_header_url: previous.generated_header_url.clone(),
        tool_stubs: previous.tool_stubs.clone(),
        skills: previous.skills.clone(),
        bootstrap_plugins: previous.bootstrap_plugins.clone(),
        native_packages: previous.native_packages.clone(),
        ..Default::default()
    };
    // Compared with lockfile keys, which are credential-free.
    let selected: BTreeSet<String> = tools
        .iter()
        .map(|(ba, _)| crate::toolset::install_state::state_short(&ba.short).into_owned())
        .collect();
    let locked: BTreeSet<(String, String)> = tools
        .iter()
        .map(|(ba, tv)| {
            (
                crate::toolset::install_state::state_short(&ba.short).into_owned(),
                tv.version.clone(),
            )
        })
        .collect();
    let mut targets = Vec::new();
    let mut keys = BTreeSet::new();
    for (ba, tv) in tools {
        let backend = tv.backend()?;
        for platform in platforms {
            if !tv.request.is_os_supported_on(platform) {
                // Nothing is locked here, but an explicit selection still owns
                // these keys, so rows an earlier `os` option allowed are dropped.
                for platform in backend.platform_variants_for(tv, platform) {
                    keys.insert((
                        crate::toolset::install_state::state_short(&ba.short).into_owned(),
                        platform.to_key(),
                    ));
                }
                continue;
            }
            for platform in backend.platform_variants_for(tv, platform) {
                let options =
                    backend.locked_options(&tv.request, &PlatformTarget::new(platform.clone()))?;
                keys.insert((
                    crate::toolset::install_state::state_short(&ba.short).into_owned(),
                    platform.to_key(),
                ));
                targets.push((ba.clone(), tv.clone(), platform, options));
            }
        }
    }
    // An install does not author the entries of a tool it withholds, and the
    // requests of a skipped task file were not seen. Their entries at versions
    // `tools` does not lock go in before any entry is written, like every other
    // kept entry; `restore_missing_versions` leaves out what an `os` option
    // excludes.
    let mut excluded = os_excluded_platforms(tools, platforms);
    excluded.set_task_file_skipped(retained.task_file_skipped);
    let unlocked = Lockfile {
        tools: previous
            .tools
            .iter()
            .filter(|(short, _)| retained.keeps_unlocked(short))
            .map(|(short, entries)| {
                let entries = entries
                    .iter()
                    .filter(|entry| !locked.contains(&(short.clone(), entry.version.clone())))
                    .cloned()
                    .collect_vec();
                (short.clone(), entries)
            })
            .filter(|(_, entries)| !entries.is_empty())
            .collect(),
        conda_packages: previous.conda_packages.clone(),
        ..Default::default()
    };
    // An entry with a dependency graph has no platforms to tell that it is for another one than
    // those the user named, so look for the options the tools have there.
    let mut graphs_elsewhere = BTreeSet::new();
    if matches!(platform_selection, PlatformSelection::Explicit(_)) {
        for (ba, tv) in tools_on_platforms(tools, &previous.known_platforms(platforms)) {
            let backend = tv.backend()?;
            if !matches!(backend.get_type(), BackendType::Npm | BackendType::Pipx) {
                continue;
            }
            let options = backend.lockfile_options(&tv.request, &PlatformTarget::from_current())?;
            let locked_now = targets.iter().any(|(other, target, _, locked)| {
                *other == ba && target.version == tv.version && *locked == options
            });
            if !locked_now {
                graphs_elsewhere.insert((
                    crate::toolset::install_state::state_short(&ba.short).into_owned(),
                    tv.version.clone(),
                    options,
                ));
            }
        }
    }
    for (short, entries) in &previous.tools {
        for entry in entries {
            let mut untouched = entry.clone();
            if unlocked.tools.contains_key(short)
                && !locked.contains(&(short.clone(), entry.version.clone()))
            {
                // Restored below.
                continue;
            } else if selected.contains(short) {
                if !matches!(platform_selection, PlatformSelection::Explicit(_)) {
                    continue;
                }
                let selected_key =
                    |platform: &String| keys.contains(&(short.clone(), platform.clone()));
                untouched
                    .platforms
                    .retain(|platform, _| !selected_key(platform));
                untouched
                    .unsupported_platforms
                    .retain(|platform| !selected_key(platform));
                if untouched.platforms.is_empty()
                    && untouched.unsupported_platforms.is_empty()
                    && !graphs_elsewhere.contains(&(
                        short.clone(),
                        entry.version.clone(),
                        entry.options.clone(),
                    ))
                {
                    continue;
                }
            } else if !retained.unselected {
                continue;
            }
            candidate
                .tools
                .entry(short.clone())
                .or_default()
                .push(untouched);
        }
    }
    candidate.conda_packages = previous.conda_packages.clone();
    for short in unlocked.tools.keys() {
        candidate.restore_missing_versions(&unlocked, short, &excluded);
    }
    // The bound entries restored above, to drop once every request they are
    // bound to moved to another version.
    let restored_bound: BTreeSet<(String, String, BTreeMap<String, String>)> = unlocked
        .tools
        .keys()
        .flat_map(|short| {
            candidate
                .tools_for(short)
                .into_iter()
                .flatten()
                .map(move |e| (short, e))
        })
        .filter(|(short, entry)| {
            !entry.specifiers.is_empty()
                && !locked.contains(&((*short).clone(), entry.version.clone()))
        })
        .map(|(short, entry)| (short.clone(), entry.version.clone(), entry.options.clone()))
        .collect();
    let report: Box<dyn SingleReport> = if IN_BACKGROUND.try_with(|_| ()).is_ok() {
        Box::new(QuietReport::new())
    } else {
        MultiProgressReport::get().add("lock")
    };
    let mut progress = ProgressGuard {
        report: report.as_ref(),
        finished: false,
    };
    report.set_length(targets.len() as u64);
    let report_targets = !retained.after_install
        || MultiProgressReport::get().use_tty_install_output()
        || Settings::get().verbose;
    let semaphore = Arc::new(Semaphore::new(crate::jobs::normalize(jobs)));
    // The lockfile that entries are reused and pins are carried from.
    let pins =
        without_moved_rolling_versions(previous, tools, platforms, &retained, installed).await?;
    let pins = pins.as_ref();
    let mut tasks = JoinSet::new();
    let mut resolved = Vec::new();
    for (ordinal, (ba, mut tv, platform, options)) in targets.into_iter().enumerate() {
        let actual = installed
            .iter()
            .find(|actual| {
                actual.ba().full() == ba.full()
                    && actual.version == tv.version
                    && actual.request.options() == tv.request.options()
                    // `mise install tool@version` names a configured tool as an
                    // argument; with the same version and options it is the
                    // same tool, and its install is the entry's.
                    && (actual.request.source() == tv.request.source()
                        || matches!(actual.request.source(), crate::toolset::ToolSource::Argument))
            })
            .and_then(|actual| {
                let backend = actual.backend().ok()?;
                let key = platform.to_key();
                let info = (key == backend.get_platform_key())
                    .then(|| actual.lock_platforms.get(&key).cloned())
                    .flatten()
                    .filter(|info| {
                        info.url.is_some() || info.install.is_some() || info.conda_deps.is_some()
                    })
                    // An install that did nothing still carries the old entry, which may
                    // hold another platform's build.
                    .filter(|info| {
                        info.url.as_deref().is_none_or(|url| {
                            let target = PlatformTarget::new(platform.clone());
                            backend.locked_url_suits_platform(&target, url)
                        })
                    })?;
                // The dependency packages the install downloaded, with the
                // checksums it pinned, go in with the entry that names them.
                let conda = actual
                    .conda_packages
                    .iter()
                    .filter(|((platform, _), _)| *platform == key)
                    .map(|((_, basename), package)| (basename.clone(), package.clone()))
                    .collect::<BTreeMap<_, _>>();
                Some((info, conda))
            });
        let info_in = |lockfile: &Lockfile| {
            lockfile
                .tools_for(&ba.short)?
                .iter()
                .find(|entry| {
                    entry.version == tv.version
                        && entry.options == options
                        && entry.backend.as_deref() == Some(ba.stored_full().as_str())
                })?
                .platforms
                .get(&platform.to_key())
                .cloned()
        };
        let recorded_info = info_in(previous);
        let previous_info = info_in(pins);
        if let Some(info) = &recorded_info
            && let Err(error) = validate_provenance_settings(&ba, &tv, &platform.to_key(), info)
        {
            tasks.shutdown().await;
            return Err(error);
        }
        // Complete cached artifacts need neither I/O nor a spawned task. Keep them
        // in the same ordered result stream so all downgrade checks still run.
        let reusable = previous_info
            .as_ref()
            .and_then(|info| reused_resolution(info, &tv.version))
            .filter(|info| conda_deps_reusable(previous, &platform.to_key(), info))
            // A package recorded with a login is downloaded to check it once the login
            // is left out, from a URL only the lockfile names if the entry is reused.
            .filter(|info| {
                !super::names_no_downloads(&tv.request)
                    || !conda_deps_have_login(previous, &platform.to_key(), info)
            })
            .filter(|info| {
                // As in is_current, resolve Nix through the selected catalog.
                // Online hosted requests must refresh even a warm shard.
                tv.backend().is_ok_and(|backend| {
                    backend.get_type() != BackendType::Nix
                        && names_configured_download(backend.as_ref(), &tv, &platform, info)
                        && !needs_install_tree(backend.as_ref(), &tv, &platform, info)
                })
            });
        if actual.is_none()
            && let Some(info) = reusable
        {
            resolved.push((
                ordinal,
                tv.request.clone(),
                (
                    crate::toolset::install_state::state_short(&ba.short).into_owned(),
                    tv.version.clone(),
                    ba.stored_full(),
                    platform,
                    Ok(info),
                    options,
                    BTreeMap::new(),
                    LockResolutionStatus::Optional,
                ),
            ));
            continue;
        }
        // The other backends reused their entry above. An install that did not touch this tool
        // does not evaluate it again, which takes a good part of a second for each platform.
        let kept = previous_info
            .as_ref()
            .filter(|_| {
                ba.backend_type() == BackendType::Nix && actual.is_none() && retained.after_install
            })
            .and_then(|info| {
                let platform = platform.to_key();
                let unchanged = || tv.backend().ok()?.kept_lock_info(&tv, &platform, info);
                (!retained.recheck).then(unchanged).flatten().or_else(|| {
                    (Settings::get().offline())
                        .then(|| Unchecked::keep(&tv, &platform, Some(info)))
                        .flatten()
                })
            });
        if let Some(info) = kept {
            resolved.push((
                ordinal,
                tv.request.clone(),
                (
                    crate::toolset::install_state::state_short(&ba.short).into_owned(),
                    tv.version.clone(),
                    ba.stored_full(),
                    platform,
                    Ok(info),
                    options,
                    BTreeMap::new(),
                    LockResolutionStatus::Optional,
                ),
            ));
            continue;
        }
        use_locked_nixpkgs(previous, &ba, &mut tv, &options);
        // An install does not repeat what the lockfile records already.
        tv.lock_unsupported_platforms = previous
            .tools_for(&ba.short)
            .into_iter()
            .flatten()
            .filter(|_| retained.after_install)
            .find(|entry| {
                entry.version == tv.version
                    && entry.options == options
                    && entry.backend.as_deref() == Some(ba.stored_full().as_str())
            })
            .map(|entry| entry.unsupported_platforms.clone())
            .unwrap_or_default();
        tv.use_absence_notes = retained.use_absence_notes;
        let after_install = retained.after_install;
        let semaphore = semaphore.clone();
        tasks.spawn(async move {
            let _permit = semaphore.acquire().await?;
            let tool = ba.clone();
            let resolved = actual.is_none();
            let mut resolution = if let Some((info, conda)) = actual {
                (
                    crate::toolset::install_state::state_short(&ba.short).into_owned(),
                    tv.version.clone(),
                    ba.stored_full(),
                    platform,
                    Ok(info),
                    options,
                    conda,
                    LockResolutionStatus::Optional,
                )
            } else {
                resolve(ba, tv.clone(), platform).await?
            };
            if after_install
                && resolution.7 == LockResolutionStatus::Unreachable
                && let Some(info) =
                    Unchecked::keep(&tv, &resolution.3.to_key(), recorded_info.as_ref())
            {
                // Exactly as it was. Nothing confirmed the addresses in it, so none is asked.
                resolution.4 = Ok(info);
                return Ok((ordinal, tv.request.clone(), resolution));
            }
            if let Ok(info) = &mut resolution.4 {
                // They all download the tool's artifacts, so they run in its
                // safe mode scope, as its install does: a project tool's
                // release chooses those hosts, and no netrc login goes to them.
                // The downloads are for the platform, and so are the headers they send.
                let target = PlatformTarget::new(resolution.3.clone());
                let on_target = tv.for_target(&target)?;
                let request = &on_target.request;
                let checksums = async {
                    // First: an artifact the install downloaded through a login
                    // the release gave is written only if a locked install can
                    // download it.
                    crate::lockfile::check_locked_downloads(&tool.short, &tv.version, info).await?;
                    let mut verified = Vec::new();
                    if let Some(old) = &previous_info {
                        verified =
                            upgrade_weak_pins_recorded_with_a_login(request, old, info).await?;
                    }
                    complete_artifact_checksums(request, info).await?;
                    if let Some(old) = &previous_info {
                        check_replaced_weak_pins(request, old, info, &verified).await?;
                    }
                    jdx_err::Ok(())
                };
                crate::toolset::with_safe_mode_tool_scope(&tool, checksums).await?;
                record_install_tree(
                    &tool,
                    &tv,
                    &resolution.3,
                    previous_info.as_ref(),
                    info,
                    resolved,
                )
                .await;
                if let Some(old) = previous_info {
                    preserve_legacy_metadata(&old, info);
                }
            }
            Ok::<_, jdx_err::Report>((ordinal, tv.request.clone(), resolution))
        });
    }
    let mut completed = resolved.len() as u64;
    report.set_position(completed);
    while let Some(result) = tasks.join_next().await {
        let (ordinal, request, resolution) =
            match result.map_err(jdx_err::Report::from).and_then(|r| r) {
                Ok(result) => result,
                Err(error) => {
                    tasks.shutdown().await;
                    return Err(error);
                }
            };
        completed += 1;
        report.set_position(completed);
        if report_targets {
            report.set_message(format!(
                "{}@{} {}",
                resolution.0,
                resolution.1,
                resolution.3.to_key()
            ));
        }
        resolved.push((ordinal, request, resolution));
    }
    resolved.sort_by_key(|(ordinal, _, _)| *ordinal);
    let mut unsupported = crate::lockfile::UnsupportedPlatforms::new(platform_selection.named());
    let mut unchecked = Unchecked::default();
    let mut update = super::write::LockfileUpdate::generating(pins);
    // The targets looked up without finding that they have no build.
    let mut not_unsupported = vec![];
    // The targets whose earlier entry the backend can't use.
    let mut unusable = vec![];
    for (_, request, resolution) in resolved {
        let specifier = request.version();
        let (short, version, backend, platform, mut info, options, conda, status) = resolution;
        // Whether the lockfile already has the platform for this very version.
        let already_locked = previous.tools_for(&short).into_iter().flatten().any(|old| {
            old.version == version
                && old.options == options
                && old.backend.as_deref() == Some(backend.as_str())
                && old.platforms.contains_key(&platform.to_key())
        });
        if status == LockResolutionStatus::Unsupported {
            // A conda channel can remove a build. The entry has the only record of it.
            if already_locked
                && request.backend()?.get_type() == BackendType::Conda
                && let Err(error) = &info
            {
                report.abandon();
                bail!("{error}, but the lockfile has an entry for it");
            }
            unsupported.record(&short, &version, &platform.to_key());
            candidate.set_unsupported_platform(
                &short,
                &version,
                Some(&backend),
                &options,
                &platform.to_key(),
            );
            candidate.bind_request(&short, &specifier, &version, &options);
            continue;
        }
        if retained.after_install
            && status == LockResolutionStatus::NotKnown
            && let Err(error) = &info
        {
            let key = platform.to_key();
            let old = previous
                .tools_for(&short)
                .into_iter()
                .flatten()
                .find(|old| {
                    old.version == version
                        && old.options == options
                        && old.backend.as_deref() == Some(backend.as_str())
                })
                .and_then(|old| old.platforms.get(&key));
            let tv = ToolVersion::new(request.clone(), version.clone());
            let kept = Unchecked::keep(&tv, &key, old);
            unchecked.not_known(&short, &version, &key, kept.is_some(), error);
            let Some(kept) = kept else {
                if let Some(not_known) = retained.not_known {
                    let platform = (short.clone(), version.clone(), key.clone());
                    not_known.lock().unwrap().insert(platform);
                }
                unusable.push((short.clone(), version.clone(), options.clone(), key.clone()));
                not_unsupported.push((short, version, options, key));
                continue;
            };
            info = Ok(kept);
        }
        // The tool works here, and `mise lock` still reports it. The platform mise runs on
        // must be locked, and an entry it has already must not get lost.
        if retained.after_install
            && status == LockResolutionStatus::Unsolvable
            && let Err(error) = &info
        {
            let key = platform.to_key();
            let own = request.backend()?.get_platform_key() == key;
            if !own && !already_locked {
                unchecked.not_known(&short, &version, &key, false, error);
                not_unsupported.push((short, version, options, key));
                continue;
            }
        }
        if retained.after_install && status == LockResolutionStatus::Unreachable {
            let key = platform.to_key();
            let tool = format!("{short}@{version}");
            match &info {
                Ok(_) => unchecked.kept.entry(tool).or_default().push(key),
                Err(error) => {
                    let old = previous
                        .tools_for(&short)
                        .into_iter()
                        .flatten()
                        .find(|old| {
                            old.version == version
                                && old.options == options
                                && old.backend.as_deref() == Some(backend.as_str())
                        });
                    let own = request.backend()?.get_platform_key() == key;
                    // mise can't use the entry it has, or has none to install the tool with.
                    if own || old.is_some_and(|old| old.platforms.contains_key(&key)) {
                        bail!("{error}");
                    }
                    if old.is_some_and(|old| old.unsupported_platforms.contains(&key)) {
                        candidate.set_unsupported_platform(
                            &short,
                            &version,
                            Some(&backend),
                            &options,
                            &key,
                        );
                        candidate.bind_request(&short, &specifier, &version, &options);
                    } else {
                        unchecked.missing.entry(tool).or_default().push(key);
                    }
                    continue;
                }
            }
        }
        not_unsupported.push((
            short.clone(),
            version.clone(),
            options.clone(),
            platform.to_key(),
        ));
        if info.as_ref().is_ok_and(|info| {
            info.url.is_some() || info.install.is_some() || info.conda_deps.is_some()
        }) {
            unsupported.record_resolved(&short, &version, &platform.to_key());
        }
        let mut info = info.map_err(|error| err!(error))?;
        // The entry as `write_entry` writes it: with the pins recorded with
        // a login it carries, and their provenance, once their bytes match.
        // The guards below compare that entry with the old ones.
        let recorded = super::write::recorded_entry(
            pins,
            &short,
            &version,
            &options,
            &backend,
            &platform.to_key(),
        );
        let as_written = |info: &PlatformInfo| {
            let mut info = info.clone();
            if let Some(old) = recorded {
                keep_pins_recorded_with_a_login(old, &mut info);
            }
            info
        };
        if let Some(entries) = previous.tools_for(&short) {
            for old in entries
                .iter()
                .filter(|old| {
                    old.backend.as_deref() == Some(backend.as_str())
                        && old.options == options
                        && (old.specifiers.contains(&specifier)
                            || old.version == version
                            || old.specifiers.is_empty())
                })
                .filter_map(|old| old.platforms.get(&platform.to_key()))
            {
                ensure_no_downgrade(old, &as_written(&info), &backend).map_err(|error| {
                    err!(
                        "{error} ({short}@{version} on {}, {backend})",
                        platform.to_key()
                    )
                })?;
                carry_forge_ids(old, &mut info);
            }
        }
        if let Some(error) = conda_pin_conflict(&candidate, &platform.to_key(), &conda) {
            report.abandon();
            bail!("{error} ({short}@{version} on {})", platform.to_key());
        }
        if let Some(error) = check_single_tool_provenance(
            previous.tools_for(&short).map(Vec::as_slice),
            &short,
            &version,
            &backend,
            &platform.to_key(),
            as_written(&info).provenance.as_ref(),
        ) {
            report.abandon();
            bail!("{error}");
        }
        // Boxed, as in `apply_lock_result`: the checks make a deep future.
        let written = Box::pin(super::write::write_entry(
            &mut candidate,
            &mut update,
            super::write::EntryWrite {
                request: &request,
                short: &short,
                version: &version,
                backend: &backend,
                options: &options,
                platform: &platform.to_key(),
                info: Some(info),
                conda,
            },
        ))
        .await;
        if let Err(error) = written {
            report.abandon();
            return Err(error);
        }
        candidate.bind_request(&short, &specifier, &version, &options);
    }
    // Nothing is back yet from the old lockfile for a target of this run, so a platform that
    // is there was locked now, by another request with the same version and options.
    let unusable = without_platform(&candidate, unusable);
    for (short, entries) in &mut candidate.tools {
        // Back with no specifiers it would read as a legacy entry, which lookups
        // match by version prefix, so a version the run moved away from could be
        // picked again.
        entries.retain(|entry| {
            !entry.specifiers.is_empty()
                || !restored_bound.contains(&(
                    short.clone(),
                    entry.version.clone(),
                    entry.options.clone(),
                ))
        });
    }
    candidate.tools.retain(|_, entries| !entries.is_empty());
    // What the run did not see of a version it locked: a variant with other
    // options, the platforms it did not lock, and the requests only a skipped
    // task makes. These too are checked with every kept entry below.
    for short in unlocked_or_skipped(previous, &retained) {
        candidate.restore_missing_versions(previous, &short, &excluded);
        candidate.follow_entry_order(previous, &short);
    }
    // A marker brought back from an earlier run does not answer for a lookup of
    // this run that found nothing.
    for (short, version, options, platform) in not_unsupported {
        for entry in candidate.tools.get_mut(&short).into_iter().flatten() {
            if entry.version == version && entry.options == options {
                entry.unsupported_platforms.remove(&platform);
            }
        }
    }
    remove_platforms(&mut candidate, &unusable);
    if let Err(error) = update.finish(&candidate) {
        report.abandon();
        return Err(error);
    }
    for warning in unsupported.messages() {
        warn!("{warning}");
    }
    // What runs next to an install is repeated for the lockfile that is written.
    if IN_BACKGROUND.try_with(|_| ()).is_err() {
        for warning in unchecked.messages() {
            warn!("{warning}");
        }
    }
    for (short, entries) in &mut candidate.tools {
        for entry in entries.iter_mut().filter(|entry| entry.aube.is_none()) {
            entry.aube = previous.tools_for(short).and_then(|previous_entries| {
                previous_entries
                    .iter()
                    .find(|previous| {
                        previous.version == entry.version
                            && previous.backend == entry.backend
                            && previous.options == entry.options
                    })
                    .and_then(|previous| previous.aube.clone())
            });
        }
    }
    // A pin is the repository the install verified, or else the one already
    // recorded for this version or, when it was not locked before, for the
    // package. An install that showed another repository than the recorded
    // one must not replace the pin.
    let mut unpinnable = vec![];
    for (short, entries) in &mut candidate.tools {
        for entry in entries.iter_mut() {
            let verified = installed
                .iter()
                .filter(|tv| {
                    crate::toolset::install_state::state_short(&tv.ba().short) == short.as_str()
                        && tv.version == entry.version
                        && tv.ba().stored_full() == entry.backend.clone().unwrap_or_default()
                })
                .find_map(|tv| tv.npm_provenance.clone());
            // The package's entries under every alias: a new release of any
            // alias of a locked package takes the pin the package holds.
            let package = previous.package_entries(entry.backend.as_deref());
            let recorded = match package
                .as_deref()
                .or(previous.tools_for(short).map(Vec::as_slice))
                .filter(|entries| !entries.is_empty())
            {
                // The repository is a property of the package, so a pin
                // survives a change of install options or of version:
                // prefer the entry with the same options, else the
                // package's pin for this version.
                Some(previous_entries) => {
                    let same_package = |previous: &&LockfileTool| {
                        previous.version == entry.version && previous.backend == entry.backend
                    };
                    // The exact pin is this alias's own: another alias's entry
                    // for the same version and options must not replace it.
                    match previous
                        .tools_for(short)
                        .into_iter()
                        .flatten()
                        .filter(same_package)
                        .find(|previous| {
                            previous.options == entry.options && previous.provenance.is_some()
                        })
                        .and_then(|previous| previous.provenance.clone())
                    {
                        Some(pin) => Some(pin),
                        None => match crate::lockfile::pinned_package_provenance(
                            previous_entries,
                            previous.package_pin(entry.backend.as_deref()),
                            &entry.version,
                            entry.backend.as_deref(),
                        ) {
                            Ok(pin) => pin,
                            // Pins that disagree leave this version no repository to verify
                            // against. Installing it is refused, so keep the package's
                            // entries as they are and lock the other tools.
                            Err(err) => {
                                warn!("not updating {short} in mise.lock: {err:#}");
                                unpinnable.push(short.clone());
                                break;
                            }
                        },
                    }
                }
                None => None,
            };
            // Entries that pin the package to more than one repository are
            // what refuses an install of a version they do not cover, so they
            // are kept until the user reconciles them when this request has no
            // pin of its own (a move to a release locked without one), as
            // merge-mode pruning keeps them. A request whose release names its
            // repository is locked as usual.
            if verified.is_none()
                && recorded.is_none()
                && package
                    .as_deref()
                    .is_some_and(crate::lockfile::package_pins_disagree)
            {
                warn!(
                    "not updating {short} in mise.lock: its entries pin {} to more than one repository",
                    entry.backend.as_deref().unwrap_or("the package")
                );
                unpinnable.push(short.clone());
                break;
            }
            if let (Some(verified), Some(recorded)) = (&verified, &recorded)
                && verified != recorded
            {
                bail!(
                    "{short}@{} was built from {}, but mise.lock pins its provenance to {}; previous files were preserved",
                    entry.version,
                    verified.repository,
                    recorded.repository
                );
            }
            entry.provenance = verified.or(recorded);
        }
    }
    for short in &unpinnable {
        match previous.tools_for(short) {
            Some(previous_entries) => {
                candidate
                    .tools
                    .insert(short.clone(), previous_entries.clone());
            }
            None => {
                candidate.tools.remove(short);
            }
        }
    }
    // While a package's pins disagree, the repositories its old entries named
    // are the record of the conflict, which an upgrade must still refuse until
    // the user removes the stale pins. When this lock drops an entry that named
    // one of them, the conflict is kept apart from the entries, where no
    // request can select an old release. A package whose entries all stay, as
    // in a lock filtered to other tools, gets no new record. A lockfile below
    // revision 5 cannot hold the record, so there the package keeps its old
    // entries instead. The revision is the one the lockfile is written at:
    // `mise lock --upgrade` raises it only after this.
    let still_locked = candidate
        .tools
        .values()
        .flatten()
        .filter_map(|entry| entry.backend.clone())
        .collect::<BTreeSet<_>>();
    for backend in still_locked {
        let package = previous.package_entries(Some(&backend)).unwrap_or_default();
        if !crate::lockfile::package_pins_disagree(&package) {
            continue;
        }
        let repositories = package_repositories(package);
        let kept = package_repositories(
            candidate
                .package_entries(Some(&backend))
                .unwrap_or_default(),
        );
        if repositories.is_subset(&kept) {
            continue;
        }
        if output_version >= PACKAGE_PINS_LOCKFILE_VERSION {
            candidate.record_package_pin_conflict(&backend, repositories);
            continue;
        }
        let aliases = previous
            .tools
            .iter()
            .filter(|(_, entries)| {
                entries
                    .iter()
                    .any(|entry| entry.backend.as_deref() == Some(backend.as_str()))
            })
            .map(|(short, entries)| (short.clone(), entries.clone()))
            .collect_vec();
        for (short, entries) in aliases {
            warn!(
                "not updating {short} in mise.lock: its entries pin {backend} to more than one repository, and lockfile revision {} cannot record that once they are replaced. Remove the stale pins, or run `mise lock --upgrade`",
                output_version
            );
            candidate.tools.insert(short.clone(), entries);
            if !unpinnable.contains(&short) {
                unpinnable.push(short);
            }
        }
    }
    // A package locked again only at a release from before it published
    // provenance keeps the repository its pruned entries named, so its next
    // upgrade is still checked against it.
    candidate.keep_package_pins_of(previous);
    for (short, entries) in &mut candidate.tools {
        for entry in entries.iter_mut().filter(|entry| entry.uv.is_none()) {
            entry.uv = previous
                .tools_for(short)
                .and_then(|entries| {
                    entries.iter().find(|old| {
                        old.version == entry.version
                            && old.backend == entry.backend
                            && old.options == entry.options
                    })
                })
                .and_then(|old| old.uv.clone());
        }
    }
    // A tool the `os` option excludes from every target has no graph to
    // resolve. Without embedded aube the full list stays, so stale graphs are
    // still cleared.
    let mut aube_tools = tools_on_platforms(tools, platforms);
    if !crate::backend::npm::NPMBackend::uses_embedded_aube() {
        aube_tools.extend(tools.iter().cloned());
    }
    // A package whose pins disagree keeps its previous entries, graphs included.
    let aube_tools = aube_tools
        .into_iter()
        .filter(|(_, tv)| {
            let short = crate::toolset::install_state::state_short(&tv.ba().short);
            !unpinnable.iter().any(|skipped| *skipped == short)
        })
        .collect_vec();
    let aube_config = match retained.config {
        Some(config) => config.clone(),
        None => crate::config::Config::get().await?,
    };
    Box::pin(populate_aube_locks(
        &aube_config,
        &mut candidate,
        &aube_tools,
        report_targets.then_some(report.as_ref()),
        false,
    ))
    .await?;
    candidate.cleanup_unreferenced_conda_packages();
    report.finish_with_message(format!("{completed} targets checked"));
    progress.finished = true;
    Ok(candidate)
}

/// The tools whose `os` option allows at least one of `platforms`. The others
/// get no lockfile entry, so graph passes that bind to an entry must skip them.
/// A tool with such a graph is there once for each entry it has: the options of an
/// entry are those of its platforms, and so is what its graph is resolved from.
pub fn tools_on_platforms(tools: &[Tool], platforms: &[Platform]) -> Vec<Tool> {
    let mut on_platforms = vec![];
    for (ba, tv) in tools {
        let supported = platforms
            .iter()
            .filter(|platform| tv.request.is_os_supported_on(platform))
            .collect_vec();
        let backend = tv
            .backend()
            .ok()
            .filter(|b| matches!(b.get_type(), BackendType::Npm | BackendType::Pipx));
        let Some(backend) = backend else {
            if !supported.is_empty() {
                on_platforms.push((ba.clone(), tv.clone()));
            }
            continue;
        };
        let host = backend
            .lockfile_options(&tv.request, &PlatformTarget::from_current())
            .ok();
        let mut seen = BTreeSet::new();
        for platform in supported {
            let target = PlatformTarget::new(platform.clone());
            // Locking the tool reports options that do not render.
            let Ok(on_target) = tv.for_target(&target) else {
                continue;
            };
            let Ok(options) = backend.lockfile_options(&on_target.request, &target) else {
                // The pass over the tool reports it.
                on_platforms.push((ba.clone(), tv.clone()));
                break;
            };
            if Some(&options) == host.as_ref() {
                if seen.insert(options) {
                    on_platforms.push((ba.clone(), tv.clone()));
                }
            } else if seen.insert(options) {
                let mut tv = on_target.into_owned();
                // Those of the entry for this machine.
                tv.uv_python = None;
                tv.uv_lock = None;
                tv.aube_lock = None;
                on_platforms.push((ba.clone(), tv));
            }
        }
    }
    on_platforms
}

pub async fn populate_aube_locks(
    config: &Arc<crate::config::Config>,
    lockfile: &mut Lockfile,
    tools: &[Tool],
    report: Option<&dyn crate::ui::progress_report::SingleReport>,
    force: bool,
) -> Result<()> {
    if lockfile.lockfile_version() < 2 {
        return Ok(());
    }
    if !crate::backend::npm::NPMBackend::uses_embedded_aube() {
        // Only the entries this run resolved drop their graphs: another version's entry,
        // or one with other options, such as one a task file safe mode skipped still pins,
        // may be installed with aube.
        for (ba, tv) in tools {
            if ba.backend_type() == BackendType::Npm {
                let options = tv
                    .backend()?
                    .lockfile_options(&tv.request, &PlatformTarget::from_current())?;
                lockfile.clear_aube_locks(
                    &crate::toolset::install_state::state_short(&ba.short),
                    &tv.version,
                    &ba.stored_full(),
                    &options,
                );
            }
        }
        return Ok(());
    }
    for (ba, tv) in tools {
        let backend = tv.backend()?;
        if backend.get_type() != BackendType::Npm {
            continue;
        }
        // aube resolves a tarball URL without its optionalDependencies, so a
        // graph for it would lack packages; the lockfile holds only the version.
        if crate::backend::npm::is_tarball_spec(&ba.tool_name) {
            continue;
        }
        let options = backend.lockfile_options(&tv.request, &PlatformTarget::from_current())?;
        let backend_name = ba.stored_full();
        let npm = crate::backend::npm::NPMBackend::from_arg(ba.clone());
        if !force
            && let Some(old) = lockfile
                .tools_for(&ba.short)
                .and_then(|entries| {
                    entries.iter().find(|entry| {
                        entry.version == tv.version
                            && entry.backend.as_deref().is_none_or(|b| b == backend_name)
                            && entry.options == options
                    })
                })
                .and_then(|entry| entry.aube.as_ref())
        {
            let candidate = if old.load().is_ok() {
                Some(old.clone())
            } else {
                old.refresh().ok()
            };
            // A graph stored with the credentials of its git source's URL is
            // resolved again, which stores it without them.
            if let Some(candidate) = candidate
                && !npm.aube_lock_holds_credentials(candidate.load()?)
            {
                npm.validate_aube_lock(tv, candidate.load()?)?;
                lockfile.set_aube_lock(
                    &ba.short,
                    &tv.version,
                    &backend_name,
                    &options,
                    candidate,
                )?;
                continue;
            }
        }
        if let Some(report) = report {
            report.set_message(format!("{}@{} dependencies", ba.short, tv.version));
        }
        let graph = npm.resolve_aube_lock(config, tv).await?;
        lockfile.set_aube_lock(&ba.short, &tv.version, &backend_name, &options, graph)?;
    }
    Ok(())
}

/// Record the repository an `npm:` tool's package was built from in its
/// entry, as an install with `npm.provenance` on does, so a lockfile written
/// by `mise lock` is not changed by the first install. The package is checked
/// against the integrity the entry's dependency graph pins it to, which is
/// what an install of that graph fetches. An entry that already names a
/// repository keeps it: an install verifies against that pin. Entries of a
/// package whose pins disagree are left as they are, as locking leaves them.
pub async fn record_npm_provenance(
    config: &Arc<Config>,
    lockfile: &mut Lockfile,
    tools: &[Tool],
) -> Result<()> {
    if lockfile.lockfile_version() < super::PACKAGE_PROVENANCE_LOCKFILE_VERSION
        || !crate::backend::npm::NPMBackend::uses_embedded_aube()
    {
        return Ok(());
    }
    for (ba, tv) in tools {
        let backend = tv.backend()?;
        if backend.get_type() != BackendType::Npm {
            continue;
        }
        let short = crate::toolset::install_state::state_short(&ba.short).into_owned();
        let backend_name = ba.stored_full();
        let options = backend.lockfile_options(&tv.request, &PlatformTarget::from_current())?;
        let package = lockfile
            .package_entries(Some(backend_name.as_str()))
            .unwrap_or_default();
        if super::package_pins_disagree(&package) {
            continue;
        }
        let Some(entries) = lockfile.tools_for_mut(&short) else {
            continue;
        };
        let Some(entry) = entries.iter_mut().find(|entry| {
            entry.version == tv.version
                && entry.backend.as_deref().is_none_or(|b| b == backend_name)
                && entry.options == options
        }) else {
            continue;
        };
        if entry.provenance.is_some() {
            continue;
        }
        let Some(graph) = &entry.aube else {
            continue;
        };
        let npm = crate::backend::npm::NPMBackend::from_arg(ba.clone());
        entry.provenance = npm
            .aube_lock_provenance(config, tv, graph.load()?)
            .await
            .map_err(|e| e.wrap_err(format!("{short}@{}", tv.version)))?;
    }
    Ok(())
}

pub async fn populate_uv_locks(
    config: &Arc<Config>,
    lockfile: &mut Lockfile,
    tools: &[Tool],
    force: bool,
    best_effort: bool,
    strict_options: bool,
) -> Result<()> {
    if lockfile.lockfile_version() < 2 {
        return Ok(());
    }
    for (ba, tv) in tools {
        if ba.backend_type() != BackendType::Pipx {
            continue;
        }
        let backend = crate::backend::pipx::PIPXBackend::from_arg(ba.clone());
        let options = backend.lockfile_options(&tv.request, &PlatformTarget::from_current())?;
        let backend_name = ba.stored_full();
        // Tools the user named explicitly still fail on installer arguments uv
        // cannot lock; a sweep over every tool degrades to version-only.
        let options_supported = backend.uv_lock_options_supported(tv);
        if strict_options && !options_supported {
            backend.validate_lock_options(tv)?;
        }
        if !options_supported || !backend.uv_lock_allowed(tv) {
            if !options_supported && !best_effort {
                warn!(
                    "{} dependency graph skipped because uvx_args or pipx_args are configured; locking with version-only resolution",
                    ba.short
                );
            }
            if let Some(entries) = lockfile.tools_for_mut(&ba.short) {
                for entry in entries
                    .iter_mut()
                    .filter(|entry| entry.version == tv.version && entry.options == options)
                {
                    entry.uv = None;
                }
            }
            continue;
        }
        let locked = lockfile
            .tools_for(&ba.short)
            .and_then(|entries| {
                entries.iter().find(|entry| {
                    entry.version == tv.version
                        && entry.backend.as_deref().is_none_or(|b| b == backend_name)
                        && entry.options == options
                })
            })
            .and_then(|entry| entry.uv.clone());
        if let Some(lock) = &locked
            && !force
        {
            let candidate = if lock.load().is_ok() {
                Some(lock.clone())
            } else {
                lock.refresh().ok()
            };
            if let Some(candidate) = candidate {
                backend.validate_uv_lock(tv, candidate.load()?)?;
                lockfile.set_uv_lock(&ba.short, &tv.version, &backend_name, &options, candidate)?;
                continue;
            }
        }
        if backend
            .spawnable_dependency(config, None, "uv")
            .await
            .is_none()
        {
            // uv configured as a tool but not installed is a setup the user can fix, and a
            // lock that kept the old graph would pass for an updated one. Without
            // uv as a tool, or while an install is locking, locking goes on.
            if !best_effort && backend.uv_configured(config).await {
                bail!(
                    "{} dependency graph needs uv >= 0.12.10, which is in the config but not installed; run `mise install uv` and then `mise lock` again",
                    ba.short
                );
            }
            warn!(
                "{} dependency graph skipped: uv >= 0.12.10 is unavailable; install uv and run `mise lock` again",
                ba.short
            );
            continue;
        }
        if let Err(error) = backend.validate_lock_options(tv) {
            if best_effort {
                debug!(
                    "{} dependency graph skipped during automatic locking: {error:#}",
                    ba.short
                );
                continue;
            }
            return Err(error);
        }
        let graph = match backend.resolve_uv_lock(config, tv).await {
            Ok(graph) => graph,
            Err(error) if best_effort => {
                debug!(
                    "{} dependency graph skipped during automatic locking: {error:#}",
                    ba.short
                );
                continue;
            }
            Err(error) => {
                warn!(
                    "{} dependency graph unavailable; leaving the lock entry as it is: {error:#}",
                    ba.short
                );
                // Keep whatever graph the lockfile already has: a failure to resolve
                // here may only reflect this machine, not that the graph is stale.
                continue;
            }
        };
        // A forced resolution runs under a cutoff taken from the current time.
        // When it selects the packages that are already locked, the locked
        // graph stays, so the lockfile changes only when the resolution does.
        let graph = match locked {
            Some(locked) if locked.resolves_like(&graph) => locked,
            _ => graph,
        };
        lockfile.set_uv_lock(&ba.short, &tv.version, &backend_name, &options, graph)?;
    }
    Ok(())
}

/// Keep the forge IDs an old Packslip entry recorded when the new one, for
/// the same signer, recorded none: explicit signer options verify a release
/// without the forge check, and an older certificate carries no IDs. Neither
/// says the repository changed, so the commitment stays for the next
/// resolution that does check it. Another signer cannot drop them:
/// [`crate::packslip_forge::lock_entry_continues`] refuses it.
///
/// Likewise the owner ID alone, which only an older mise recorded, when the
/// new entry records the same repository: it is ignored, but kept so that an
/// unchanged entry is not rewritten.
fn carry_forge_ids(old: &PlatformInfo, new: &mut PlatformInfo) {
    if new.signer.is_some() && new.signer == old.signer && new.repository_id.is_none() {
        new.repository_id = old.repository_id.clone();
        new.repository_owner_id = old.repository_owner_id.clone();
    }
    if new.repository_owner_id.is_none()
        && new.repository_id.is_some()
        && new.repository_id == old.repository_id
    {
        new.repository_owner_id = old.repository_owner_id.clone();
    }
}

/// Names a recorded provenance for an error message.
fn describe_provenance(provenance: Option<&ProvenanceType>) -> String {
    provenance.map_or_else(|| "no provenance".to_string(), ToString::to_string)
}

/// Names a signer and its attestation for an error message.
fn describe_signer(info: &PlatformInfo) -> String {
    match (&info.signer, &info.attested_by) {
        (Some(signer), Some(by)) => format!("{signer} (attested by {by})"),
        (Some(signer), None) => signer.clone(),
        (None, _) => "no signer".to_string(),
    }
}

/// An aqua recipe that declares SLSA without a signer cannot continue a
/// recorded SLSA entry; the tool options supply the signer and keep it verified.
fn slsa_signer_hint(old: &PlatformInfo, new: &PlatformInfo, backend: &str) -> &'static str {
    if backend.starts_with("aqua:")
        && old.provenance.as_ref().is_some_and(ProvenanceType::is_slsa)
        && new.provenance.is_none()
    {
        ", or, if the recipe names the SLSA provenance asset but no signer, set \
         slsa_signer_identity and slsa_signer_issuer in the tool options so the SLSA \
         provenance can be verified and recorded again"
    } else {
        ""
    }
}

/// The algorithm of `checksum` (`sha256` in `sha256:<hex>`), in lowercase.
pub(super) fn checksum_algorithm(checksum: &str) -> Option<String> {
    checksum
        .split_once(':')
        .map(|(algorithm, _)| algorithm.to_ascii_lowercase())
}

/// The `[conda-packages]` row on `platform` that pins the package `key` names,
/// at `url`: the row under `key`, or, when there is none, the row at the same
/// URL (without a login) under another key. Rows written by an older mise are
/// keyed by file name alone; resolving the tool again moves them to keys that
/// name their channel, and their pins move with them.
pub(super) fn existing_conda_row<'a>(
    lockfile: &'a Lockfile,
    platform: &str,
    key: &str,
    url: &str,
) -> Option<&'a crate::backend::conda::CondaPackageInfo> {
    use crate::backend::static_helpers::is_lock_url;
    lockfile.get_conda_package(platform, key).or_else(|| {
        lockfile
            .conda_packages
            .get(platform)?
            .values()
            .find(|row| is_lock_url(Some(&row.url), url))
    })
}

/// Why the conda dependency rows `conda`, from resolving one tool on `platform`, cannot
/// go into the shared `conda-packages` section: a row there, from the previous lockfile
/// or from another tool resolved in this run, pins a different checksum. Rows are keyed
/// by file name and channel, and a channel's file does not change, so the channel now
/// serves other bytes under the same name. Replacing the row would change what every
/// other tool that names it installs, whichever order the tools are written in.
fn conda_pin_conflict(
    candidate: &Lockfile,
    platform: &str,
    conda: &BTreeMap<String, crate::backend::conda::CondaPackageInfo>,
) -> Option<String> {
    for (key, package) in conda {
        let Some(existing) = existing_conda_row(candidate, platform, key, &package.url) else {
            continue;
        };
        let (Some(old), Some(new)) = (&existing.checksum, &package.checksum) else {
            continue;
        };
        // A malformed checksum pins nothing: it is what `mise lock` repairs.
        // Checksums of different algorithms are compared by downloading the
        // archive, when the entry is written ([`write_entry`](super::write::write_entry)).
        if !crate::hash::is_well_formed_checksum(old)
            || old.eq_ignore_ascii_case(new)
            || checksum_algorithm(old) != checksum_algorithm(new)
        {
            continue;
        }
        return Some(format!(
            "the conda package {key} has a different checksum than mise.lock pins for it: {new} instead of {old}. Its channel serves other bytes under the same name; remove its row from mise.lock to accept them"
        ));
    }
    None
}

fn ensure_no_downgrade(old: &PlatformInfo, new: &PlatformInfo, backend: &str) -> Result<()> {
    // A verified Packslip signer is the replacement trust baseline for an
    // artifact authenticated by its signed release manifest. Older mise versions
    // could leave provenance from the previous backend (GitHub attestations,
    // cosign, minisign) on a Packslip entry, but complete generation
    // intentionally does not persist that unverified link. SLSA stays
    // ratcheted. Without a signer, retain the ordinary provenance ratchet.
    let packslip_signer_replaces_provenance =
        backend.starts_with("packslip:") && new.signer.is_some();
    if provenance_is_downgrade(
        old.provenance.as_ref(),
        new.provenance.as_ref(),
        packslip_signer_replaces_provenance,
    ) {
        bail!(
            "lockfile generation would downgrade recorded provenance; previous files were \
             preserved: recorded {} but the new entry has {}. If the registry recipe no longer \
             provides what mise needs to verify it, fix the recipe or lock the tool through \
             another backend{}",
            describe_provenance(old.provenance.as_ref()),
            describe_provenance(new.provenance.as_ref()),
            slsa_signer_hint(old, new, backend),
        );
    }
    // A Packslip entry's signer continues as the same string, or, when both
    // entries record the same forge repository ID, as the same workflow of
    // it under the name it has now. A changed repository ID is a different
    // repository even under the same name and signer: install refuses it,
    // and so does this.
    let project = backend
        .strip_prefix("packslip:")
        .and_then(|name| crate::backend::packslip::project_name(name).ok());
    if old.signer.is_some()
        && (!crate::packslip_forge::lock_entry_continues(project.as_deref(), old, new)
            || new.attested_by != old.attested_by)
    {
        bail!(
            "lockfile generation would change the recorded signer; previous files were \
             preserved: recorded {} but the new entry has {}",
            describe_signer(old),
            describe_signer(new),
        );
    }
    // Preserve identities across reordering, then pair replaced URLs in their
    // configured order so version upgrades retain the previous trust baseline.
    let mut replacements = new.additional_artifacts.iter().filter(|artifact| {
        !old.additional_artifacts
            .iter()
            .any(|old| old.url == artifact.url)
    });
    for artifact in &old.additional_artifacts {
        let replacement = new
            .additional_artifacts
            .iter()
            .find(|new| new.url == artifact.url)
            .or_else(|| replacements.next());
        if provenance_is_downgrade(
            artifact.provenance.as_ref(),
            replacement.and_then(|a| a.provenance.as_ref()),
            packslip_signer_replaces_provenance,
        ) {
            bail!(
                "lockfile generation would downgrade additional artifact provenance; previous \
                 files were preserved: {} recorded {} but the new entry has {}",
                artifact.url,
                describe_provenance(artifact.provenance.as_ref()),
                describe_provenance(replacement.and_then(|a| a.provenance.as_ref())),
            );
        }
    }
    Ok(())
}

pub(super) fn provenance_is_downgrade(
    old: Option<&ProvenanceType>,
    new: Option<&ProvenanceType>,
    packslip_signer_replaces_provenance: bool,
) -> bool {
    if packslip_signer_replaces_provenance && old.is_some_and(|old| !old.is_slsa()) {
        return false;
    }
    new < old
}

fn validate_provenance_settings(
    ba: &crate::args::BackendArg,
    tv: &ToolVersion,
    platform: &str,
    info: &PlatformInfo,
) -> Result<()> {
    if info.provenance.is_none()
        && info
            .additional_artifacts
            .iter()
            .all(|artifact| artifact.provenance.is_none())
    {
        return Ok(());
    }
    let mut tv = match Platform::parse(platform) {
        Ok(platform) => tv.for_target(&PlatformTarget::new(platform))?.into_owned(),
        Err(_) => tv.clone(),
    };
    tv.lock_platforms.insert(platform.to_owned(), info.clone());
    let validate = |tv: &ToolVersion| -> Result<()> {
        match tv.backend()?.get_type() {
            BackendType::Aqua => crate::backend::aqua::AquaBackend::from_arg(ba.clone())
                .ensure_provenance_setting_enabled(tv, platform),
            BackendType::Github => crate::backend::github::UnifiedGitBackend::from_arg(ba.clone())
                .ensure_provenance_setting_enabled(tv, platform),
            BackendType::Core
                if matches!(ba.full_without_opts().as_str(), "core:python" | "core:ruby") =>
            {
                crate::backend::ensure_provenance_setting_enabled(tv, platform, |provenance| {
                    let settings = Settings::get();
                    let enabled = if ba.full_without_opts() == "core:python" {
                        settings
                            .python
                            .github_attestations
                            .unwrap_or(settings.github_attestations)
                    } else {
                        settings
                            .ruby
                            .github_attestations
                            .unwrap_or(settings.github_attestations)
                    };
                    if !provenance.is_github_attestations() {
                        bail!("unexpected provenance for {tv}");
                    }
                    Ok(!enabled)
                })
            }
            _ => Ok(()),
        }
    };
    validate(&tv)?;
    for artifact in &info.additional_artifacts {
        tv.lock_platforms.get_mut(platform).unwrap().provenance = artifact.provenance.clone();
        validate(&tv)?;
    }
    Ok(())
}

struct ProgressGuard<'a> {
    report: &'a dyn crate::ui::progress_report::SingleReport,
    finished: bool,
}

impl Drop for ProgressGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.report.abandon();
        }
    }
}

/// Gives every artifact a sha256, blake3 or sha512 checksum. One with none is
/// downloaded and hashed. One with an md5 or sha1 checksum, which the release
/// publisher chose and could make a second file match, is downloaded, checked
/// against it, and pinned by its sha256 instead, as is one with no algorithm,
/// which no download is checked against. A checksum taken from the
/// download is confirmed, so it loses any [`ChecksumSource`](crate::lockfile::ChecksumSource) mark.
async fn complete_artifact_checksums(
    tr: &crate::toolset::ToolRequest,
    info: &mut PlatformInfo,
) -> Result<()> {
    if !info.checksum.as_deref().is_some_and(is_strong_pin)
        && let Some(url) = download_url(info)
    {
        let expected = info.checksum.as_deref().map(|c| (c, RELEASE_CHECKSUM));
        info.checksum = Some(
            artifact_checksum(
                Some(tr),
                url,
                download_url_api(info),
                info.download_headers.as_ref(),
                expected.as_slice(),
            )
            .await?,
        );
        info.checksum_source = None;
    }
    for artifact in &mut info.additional_artifacts {
        if !artifact.checksum.as_deref().is_some_and(is_strong_pin) {
            let expected = artifact.checksum.as_deref().map(|c| (c, RELEASE_CHECKSUM));
            let (url, url_api) = artifact_download_urls(artifact);
            artifact.checksum = Some(
                artifact_checksum(
                    Some(tr),
                    &url,
                    url_api.as_deref(),
                    artifact.download_headers.as_ref(),
                    expected.as_slice(),
                )
                .await?,
            );
            artifact.checksum_source = None;
        }
    }
    Ok(())
}

/// The URL the main artifact of `info` is downloaded from: the configured one,
/// which may hold a login the entry leaves out.
pub(super) fn download_url(info: &PlatformInfo) -> Option<&str> {
    info.download_url
        .as_ref()
        .map(crate::lockfile::LoginUrl::as_str)
        .or(info.url.as_deref())
}

/// The API URL the main artifact of `info` is downloaded from, as
/// [`download_url`] is the browser URL.
pub(super) fn download_url_api(info: &PlatformInfo) -> Option<&str> {
    info.download_url_api
        .as_ref()
        .map(crate::lockfile::LoginUrl::as_str)
        .or(info.url_api.as_deref())
}

/// The URL and API URL `artifact` is downloaded from, with the logins of its
/// configured URLs, as [`download_url`] and [`download_url_api`] give them.
pub(super) fn artifact_download_urls(artifact: &ArtifactInfo) -> (String, Option<String>) {
    let url = artifact
        .download_url
        .as_ref()
        .map_or(artifact.url.as_str(), crate::lockfile::LoginUrl::as_str);
    let url_api = artifact
        .download_url_api
        .as_ref()
        .map(crate::lockfile::LoginUrl::as_str)
        .or(artifact.url_api.as_deref());
    (url.to_owned(), url_api.map(str::to_owned))
}

pub(super) const RELEASE_CHECKSUM: &str = "the checksum its release lists";
pub(super) const LOCKED_CHECKSUM: &str = "the checksum mise.lock pinned it by";

/// A refreshed entry replaces the md5 or sha1 checksum `old` pinned an
/// artifact by. When the artifact is still at the same URL, however it is
/// spelled ([`is_lock_url`](crate::backend::static_helpers::is_lock_url)), it is downloaded
/// and checked against that pin as well as the new checksum, so the refresh
/// cannot move the pin to other bytes the URL now serves. Each artifact is
/// downloaded through the logins of its configured URL and API URL, which the
/// entry leaves out. The artifacts in `verified` were already checked against that same old
/// pin, through the login the old entry recorded, and are not downloaded again.
async fn check_replaced_weak_pins(
    tr: &crate::toolset::ToolRequest,
    old: &PlatformInfo,
    new: &PlatformInfo,
    verified: &[CheckedPin],
) -> Result<()> {
    use crate::backend::static_helpers::is_lock_url;
    let checked = |artifact: Option<usize>, pin: &str| {
        verified
            .iter()
            .any(|checked| checked.artifact == artifact && checked.pin == pin)
    };
    let replaced = |old: &Option<String>, new: &Option<String>| {
        old.as_deref()
            .filter(|old| is_weak_checksum(old) && Some(*old) != new.as_deref())
            .map(str::to_owned)
    };
    if let Some(url) = download_url(new)
        && let Some(new_url) = new.url.as_deref()
        && is_lock_url(old.url.as_deref(), new_url)
        && let Some(pin) = replaced(&old.checksum, &new.checksum)
        && !checked(None, &pin)
    {
        let mut expected = vec![(pin.as_str(), LOCKED_CHECKSUM)];
        expected.extend(new.checksum.as_deref().map(|c| (c, RELEASE_CHECKSUM)));
        artifact_checksum(
            Some(tr),
            url,
            download_url_api(new),
            new.download_headers.as_ref(),
            &expected,
        )
        .await?;
    }
    for (index, artifact) in new.additional_artifacts.iter().enumerate() {
        let Some(pin) = old
            .additional_artifacts
            .iter()
            .filter(|old| is_lock_url(Some(&old.url), &artifact.url))
            .find_map(|old| replaced(&old.checksum, &artifact.checksum))
            .filter(|pin| !checked(Some(index), pin))
        else {
            continue;
        };
        let mut expected = vec![(pin.as_str(), LOCKED_CHECKSUM)];
        expected.extend(artifact.checksum.as_deref().map(|c| (c, RELEASE_CHECKSUM)));
        let (url, url_api) = artifact_download_urls(artifact);
        artifact_checksum(
            Some(tr),
            &url,
            url_api.as_deref(),
            artifact.download_headers.as_ref(),
            &expected,
        )
        .await?;
    }
    Ok(())
}

/// The local file a `file://` `url` names, for a request `tr` of the `http:`
/// backend ([`crate::backend::http::local_artifact_path`]). Without a request
/// the URL is never read as a local file.
fn local_artifact(
    tr: Option<&crate::toolset::ToolRequest>,
    url: &str,
) -> Result<Option<std::path::PathBuf>> {
    match tr {
        Some(tr) => crate::backend::http::local_artifact_path(tr, url),
        None => Ok(None),
    }
}

/// The artifact at `url` (without a login) does not match `what`, a checksum
/// [`artifact_checksum`] checked it against. A caller that must not name the
/// URL (a conda channel's token can be part of its path) names `what` alone.
#[derive(Debug)]
pub(super) struct ArtifactMismatch {
    url: String,
    pub(super) what: String,
}

impl std::fmt::Display for ArtifactMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} does not match {}", self.url, self.what)
    }
}

/// The sha256 of the artifact at `url`, after checking it against each
/// `expected` checksum (`algorithm:hash`, and what it is for the error).
pub(super) async fn artifact_checksum(
    tr: Option<&crate::toolset::ToolRequest>,
    url: &str,
    api_url: Option<&str>,
    headers: Option<&DownloadHeaders>,
    expected: &[(&str, &str)],
) -> Result<String> {
    let check = |path: &std::path::Path| -> Result<()> {
        for (checksum, what) in expected {
            if let Some((algorithm, hash)) = checksum.split_once(':') {
                crate::hash::ensure_checksum(path, hash, None, algorithm).wrap_err_with(|| {
                    ArtifactMismatch {
                        url: crate::backend::static_helpers::lock_url(url),
                        what: (*what).to_string(),
                    }
                })?;
            }
        }
        Ok(())
    };
    // A `file://` artifact is hashed in place, as the http backend installs it.
    if let Some(local) = local_artifact(tr, url)? {
        check(&local)?;
        return Ok(format!(
            "sha256:{}",
            crate::hash::file_hash_sha256(&local, None)?
        ));
    }
    let temp = crate::backend::lock_scratch::download_dir()?;
    let path = temp.path().join("artifact");
    download_artifact(url, api_url, headers, &path).await?;
    check(&path)?;
    Ok(format!(
        "sha256:{}",
        crate::hash::file_hash_sha256(&path, None)?
    ))
}

/// Download the artifact at `url` to `path`, from `api_url` instead when that
/// is the one reachable, as [`artifact_checksum`] fetches it.
async fn download_artifact(
    url: &str,
    api_url: Option<&str>,
    headers: Option<&DownloadHeaders>,
    path: &std::path::Path,
) -> Result<()> {
    let url = if let Some(api_url) = api_url {
        crate::github::pick_reachable_asset_url(url, api_url).await
    } else {
        url.to_owned()
    };
    // Headers resolved for the API asset endpoint (a forge token) are only valid
    // there; the browser URL was reachable without them.
    let headers = headers.filter(|_| api_url.is_none_or(|api_url| api_url == url));
    download_with_headers(&url, path, headers).await
}

/// Download the artifacts `info` records into `dir`, each named after the last
/// part of its URL as an install names its download, and check each against
/// its checksum. Returns the main artifact, then the additional ones in order.
/// For `mise lock` to unpack them as an install on another platform would
/// ([`crate::install_tree`]).
pub(crate) async fn download_locked_artifacts(
    tr: &crate::toolset::ToolRequest,
    target: &PlatformTarget,
    info: &PlatformInfo,
    dir: &std::path::Path,
) -> Result<Vec<std::path::PathBuf>> {
    let main = info
        .url
        .as_deref()
        .ok_or_else(|| jdx_err::err!("mise.lock records no URL"))?;
    let mut artifacts = vec![(
        main.to_owned(),
        download_url(info).unwrap_or(main).to_owned(),
        download_url_api(info).map(str::to_owned),
        info.download_headers.as_ref(),
        info.checksum.as_deref(),
    )];
    for artifact in &info.additional_artifacts {
        let (url, url_api) = artifact_download_urls(artifact);
        artifacts.push((
            artifact.url.clone(),
            url,
            url_api,
            artifact.download_headers.as_ref(),
            artifact.checksum.as_deref(),
        ));
    }
    let mut paths = Vec::with_capacity(artifacts.len());
    for (index, (recorded, url, url_api, headers, checksum)) in artifacts.into_iter().enumerate() {
        let Some((algorithm, hash)) = checksum.and_then(|c| c.split_once(':')) else {
            bail!(
                "mise.lock records no checksum for {}",
                crate::backend::static_helpers::lock_url(&recorded)
            );
        };
        // Each in a directory of its own, so that two artifacts of the same
        // name do not overwrite each other.
        let mut path = dir.join(index.to_string()).join(
            crate::backend::static_helpers::get_filename_from_url(&recorded),
        );
        crate::file::create_dir_all(path.parent().unwrap())?;
        let mut effective = None;
        match local_artifact(Some(tr), &url)? {
            Some(local) => crate::file::copy(&local, &path)?,
            // An http install names its download after the URL it was
            // redirected to, so the unpack has to as well.
            None if tr.ba().backend_type() == crate::backend::backend_type::BackendType::Http => {
                effective = download_with_effective_filename(&url, &path, headers).await?;
            }
            None => download_artifact(&url, url_api.as_deref(), headers, &path).await?,
        }
        crate::hash::ensure_checksum(&path, hash, None, algorithm).wrap_err_with(|| {
            ArtifactMismatch {
                url: crate::backend::static_helpers::lock_url(&recorded),
                what: LOCKED_CHECKSUM.to_string(),
            }
        })?;
        if let Some(name) = effective
            .as_deref()
            .and_then(|name| crate::backend::http::locked_artifact_name(tr, target, &path, name))
        {
            let renamed = path.with_file_name(name);
            std::fs::rename(&path, &renamed)?;
            path = renamed;
        }
        paths.push(path);
    }
    Ok(paths)
}

/// Download `url` to `path` as an http install does, and return the file name
/// of the URL it ended up at after redirects.
async fn download_with_effective_filename(
    url: &str,
    path: &std::path::Path,
    headers: Option<&DownloadHeaders>,
) -> Result<Option<String>> {
    let metadata = match headers {
        Some(DownloadHeaders::Client(headers)) if !headers.is_empty() => {
            let headers = crate::http::with_host_auth(&reqwest::Url::parse(url)?, headers)?;
            crate::http::HTTP
                .download_file_with_headers_metadata(url, path, &headers, None)
                .await?
        }
        _ => {
            crate::http::HTTP
                .download_file_with_metadata(url, path, None)
                .await?
        }
    };
    Ok(metadata.effective_filename)
}

/// Download `url` to `path` with `headers`, through the downloader that sends
/// them at install time (see [`DownloadHeaders`]).
async fn download_with_headers(
    url: &str,
    path: &std::path::Path,
    headers: Option<&DownloadHeaders>,
) -> Result<()> {
    match headers {
        Some(DownloadHeaders::Plugin(headers)) if !headers.is_empty() => {
            crate::backend::vfox::download_with_plugin_headers(url, path, headers).await
        }
        Some(DownloadHeaders::Client(headers)) if !headers.is_empty() => {
            let headers = crate::http::with_host_auth(&reqwest::Url::parse(url)?, headers)?;
            crate::http::HTTP
                .download_file_with_headers(url, path, &headers, None)
                .await
        }
        _ => crate::http::HTTP.download_file(url, path, None).await,
    }
}

/// [`download_for_verification`], after which an md5 or sha1 `checksum` the
/// download matched is replaced by the download's sha256.
pub(crate) async fn download_for_strong_checksum(
    url: &str,
    headers: Option<&DownloadHeaders>,
    checksum: &mut Option<String>,
) -> Result<()> {
    // The URL holds a login (see `resolve_lock_url`), so it does not name
    // a local artifact, which only the `http:` backend reads.
    let directory = download_with_headers_for_verification(None, url, headers, checksum).await?;
    if checksum.as_deref().is_some_and(is_weak_checksum) {
        *checksum = Some(format!(
            "sha256:{}",
            crate::hash::file_hash_sha256(&directory.path().join("artifact"), None)?
        ));
    }
    Ok(())
}

pub(crate) async fn download_for_verification(
    tr: &crate::toolset::ToolRequest,
    url: &str,
    checksum: &mut Option<String>,
) -> Result<tempfile::TempDir> {
    download_with_headers_for_verification(Some(tr), url, None, checksum).await
}

/// [`download_for_verification`], sending `headers` with the request.
async fn download_with_headers_for_verification(
    tr: Option<&crate::toolset::ToolRequest>,
    url: &str,
    headers: Option<&DownloadHeaders>,
    checksum: &mut Option<String>,
) -> Result<tempfile::TempDir> {
    let directory = crate::backend::lock_scratch::download_dir()?;
    let path = directory.path().join("artifact");
    match local_artifact(tr, url)? {
        Some(local) => crate::file::copy(&local, &path)?,
        None => download_with_headers(url, &path, headers).await?,
    }
    if let Some((algorithm, expected)) = checksum.as_deref().and_then(|value| value.split_once(':'))
    {
        crate::hash::ensure_checksum(&path, expected, None, algorithm)?;
    } else {
        *checksum = Some(format!(
            "sha256:{}",
            crate::hash::file_hash_sha256(&path, None)?
        ));
    }
    Ok(directory)
}

/// `provenance_verified` of `old` carried into `new` for each artifact that is
/// the same: the same checksum at the same URL, a login left out, since the
/// entry is written without the login an old one recorded.
fn preserve_legacy_metadata(old: &PlatformInfo, new: &mut PlatformInfo) {
    use crate::backend::static_helpers::lock_url;
    new.provenance_verified = None;
    let same_url = match (old.url.as_deref(), new.url.as_deref()) {
        (Some(old), Some(new)) => lock_url(old) == lock_url(new),
        (old, new) => old == new,
    };
    if same_url && old.checksum == new.checksum {
        new.provenance_verified = old.provenance_verified;
    }
    for artifact in &mut new.additional_artifacts {
        artifact.provenance_verified = None;
        if let Some(old) = old.additional_artifacts.iter().find(|old| {
            lock_url(&old.url) == lock_url(&artifact.url) && old.checksum == artifact.checksum
        }) {
            artifact.provenance_verified = old.provenance_verified;
        }
    }
}

/// The repositories `entries` pin their package to.
fn package_repositories(entries: Vec<LockfileTool>) -> BTreeSet<String> {
    entries
        .into_iter()
        .filter_map(|entry| Some(entry.provenance?.repository))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::BackendArg;
    use crate::toolset::ToolRequest;

    fn tool() -> Tool {
        let ba = BackendArg::new("fixture".into(), Some("http:fixture".into()));
        let request = ToolRequest::new_with_options(
            Arc::new(ba.clone()),
            "1",
            ToolVersionOptions::default(),
            ToolSource::Argument,
        )
        .unwrap();
        (ba, ToolVersion::new(request, "1.0".into()))
    }

    /// A failed install ends the preparation of its tool, and its error is the only one, also
    /// if the preparation failed first. Other tools' preparations go on.
    #[tokio::test]
    async fn a_failed_install_cancels_only_the_preparation_of_its_tool() {
        let request = |version: &str| {
            let ba = Arc::new(BackendArg::new(
                "fixture".into(),
                Some("http:fixture".into()),
            ));
            ToolRequest::new(ba, version, ToolSource::Argument).unwrap()
        };
        let batch = PreparationBatch::default();
        let spawn = |request: ToolRequest, waits: bool| {
            let prepared = request.clone();
            let handle = batch.tasks.lock().unwrap().spawn(async move {
                if waits {
                    std::future::pending::<()>().await;
                }
                (prepared, Err(err!("no entry")))
            });
            let task = (request, handle.clone());
            batch.requests.lock().unwrap().insert(handle.id(), task);
        };
        spawn(request("1"), true);
        spawn(request("2"), false);
        spawn(request("3"), false);
        tokio::task::yield_now().await;
        batch.cancel(&request("1"));
        batch.cancel(&request("2"));
        let failed = batch.finish().await;
        let failed: Vec<_> = failed
            .iter()
            .map(|(request, _)| request.version())
            .collect();
        assert_eq!(failed, ["3"]);
        forget_install_failure();
    }

    fn previous() -> Lockfile {
        let mut previous = Lockfile::default();
        for platform in ["linux-x64", "macos-arm64"] {
            previous.set_platform_info(
                "fixture",
                "1.0",
                Some("http:fixture"),
                &BTreeMap::new(),
                platform,
                PlatformInfo {
                    url: Some("https://example.invalid/never-download".into()),
                    checksum: Some("sha256:unchanged".into()),
                    provenance_verified: Some(false),
                    ..Default::default()
                },
            );
        }
        previous.bind_request("fixture", "1", "1.0", &BTreeMap::new());
        previous
    }

    /// Two platforms that a request found unusable. Another request with the same version and
    /// options locks one, and its write for the other one stores nothing.
    #[tokio::test]
    async fn an_unusable_platform_stays_only_if_the_run_locked_it() {
        let previous = previous();
        let (_, tv) = tool();
        let options = BTreeMap::new();
        let mut candidate = Lockfile::default();
        let mut update = super::super::write::LockfileUpdate::generating(&previous);
        let locked = PlatformInfo {
            url: Some("https://example.invalid/now".into()),
            ..Default::default()
        };
        for (backend, platform, info) in [
            ("http:fixture", "linux-x64", locked),
            ("http:other", "macos-arm64", PlatformInfo::default()),
        ] {
            let entry = super::super::write::EntryWrite {
                request: &tv.request,
                short: "fixture",
                version: "1.0",
                backend,
                options: &options,
                platform,
                info: Some(info),
                conda: BTreeMap::new(),
            };
            super::super::write::write_entry(&mut candidate, &mut update, entry)
                .await
                .unwrap();
        }
        let unusable = ["linux-x64", "macos-arm64"]
            .map(|platform| -> Target {
                (
                    "fixture".into(),
                    "1.0".into(),
                    options.clone(),
                    platform.into(),
                )
            })
            .to_vec();
        let unusable = without_platform(&candidate, unusable);
        let mut excluded = super::super::ExcludedPlatforms::new();
        excluded.set_task_file_skipped(true);
        candidate.restore_missing_versions(&previous, "fixture", &excluded);
        let platforms = &candidate.tools_for("fixture").unwrap()[0].platforms;
        assert_eq!(platforms.len(), 2);
        remove_platforms(&mut candidate, &unusable);
        let platforms = &candidate.tools_for("fixture").unwrap()[0].platforms;
        assert_eq!(platforms.keys().collect_vec(), ["linux-x64"]);
    }

    #[tokio::test]
    async fn fresh_resolution_uses_the_same_backend_identity_as_reuse() {
        crate::backend::load_tools().await.unwrap();
        let ba = BackendArg::new(
            "fixture".into(),
            Some("http:fixture[rename_exe=fixture]".into()),
        );
        assert_ne!(ba.full(), ba.stored_full());
        let request = ToolRequest::new(Arc::new(ba.clone()), "1.0", ToolSource::Argument).unwrap();
        let tv = ToolVersion::new(request, "1.0".into());
        let result = resolve_tool_lock_info(ba.clone(), tv, Platform::current(), None).await;
        assert_eq!(result.2, ba.stored_full());
    }

    #[tokio::test]
    async fn packslip_keeps_the_tree_without_verification_only_for_unchanged_artifacts() {
        crate::backend::load_tools().await.unwrap();
        let _guard = crate::test::SettingsGuard::lock();
        use confique::Layer;
        let mut settings = crate::config::settings::SettingsPartial::empty();
        settings.experimental = Some(true);
        settings.verify_installs = Some(false);
        crate::config::Settings::reset(Some(settings));
        let ba = BackendArg::from("packslip:github.com/jdx/hk");
        let request =
            ToolRequest::new(Arc::new(ba.clone()), "2.19.0", ToolSource::Argument).unwrap();
        let tv = ToolVersion::new(request, "2.19.0".into());
        let platform = Platform::parse("linux-x64").unwrap();
        let options = crate::install_tree::options_fingerprint(&tv);
        let fresh = PlatformInfo {
            url: Some("https://example.com/hk.tar.gz".into()),
            checksum: Some("sha256:aa".into()),
            ..Default::default()
        };
        let old = PlatformInfo {
            tree: Some(crate::install_tree::recorded_value(
                "v1-sha256:00",
                options.as_deref(),
            )),
            tree_source: Some(ChecksumSource::VersionsHost),
            ..fresh.clone()
        };
        let mut same = fresh.clone();
        record_install_tree(&ba, &tv, &platform, Some(&old), &mut same, true).await;
        assert_eq!(same, old);

        let mut changed = old.clone();
        changed.checksum = Some("sha256:bb".into());
        let mut moved = old.clone();
        moved.url = Some("https://example.com/other.tar.gz".into());
        let mut extra = old.clone();
        extra.additional_artifacts.push(ArtifactInfo::default());
        let mut other_options = old.clone();
        other_options.tree = Some("v1-sha256:00;options=other".into());
        for previous in [changed, moved, extra, other_options] {
            let mut info = fresh.clone();
            record_install_tree(&ba, &tv, &platform, Some(&previous), &mut info, true).await;
            assert_eq!(info, fresh);
        }
    }

    /// A source build leaves other files on each machine, so `mise lock`
    /// takes no tree for it, while the prebuilt archive of the same tool gets
    /// one. Not on Windows, where no tree is recorded.
    #[cfg(not(windows))]
    #[tokio::test]
    async fn a_source_build_needs_no_install_tree() {
        crate::backend::load_tools().await.unwrap();
        let _guard = crate::test::SettingsGuard::lock();
        use confique::Layer;
        let mut settings = crate::config::settings::SettingsPartial::empty();
        settings.experimental = Some(true);
        settings.verify_installs = Some(true);
        crate::config::Settings::reset(Some(settings));
        let ba = BackendArg::from("node");
        let request = ToolRequest::new(Arc::new(ba), "22.12.0", ToolSource::Argument).unwrap();
        let tv = ToolVersion::new(request, "22.12.0".into());
        let backend = tv.backend().unwrap();
        let platform = Platform::parse("linux-x64").unwrap();
        let prebuilt = PlatformInfo {
            url: Some("https://nodejs.org/dist/v22.12.0/node-v22.12.0-linux-x64.tar.gz".into()),
            checksum: Some("sha256:00".into()),
            ..Default::default()
        };
        assert!(needs_install_tree(
            backend.as_ref(),
            &tv,
            &platform,
            &prebuilt
        ));
        let source = PlatformInfo {
            install: Some("source".into()),
            url: Some("https://nodejs.org/dist/v22.12.0/node-v22.12.0.tar.gz".into()),
            ..prebuilt
        };
        assert!(!needs_install_tree(
            backend.as_ref(),
            &tv,
            &platform,
            &source
        ));
    }

    #[test]
    fn resolution_keys_ignore_option_and_environment_insertion_order() {
        let ba = BackendArg::new("fixture".into(), Some("http:fixture".into()));
        let version = |keys: [&str; 2]| {
            let mut options = ToolVersionOptions::default();
            for key in keys {
                options
                    .opts
                    .insert(key.into(), toml::Value::String(key.into()));
                options.core.install_env.insert(
                    key.into(),
                    crate::config::env_directive::EnvValue::String(key.into()),
                );
            }
            let request = ToolRequest::new_with_options(
                Arc::new(ba.clone()),
                "1",
                options,
                ToolSource::Argument,
            )
            .unwrap();
            ToolVersion::new(request, "1.0".into())
        };
        assert_eq!(
            resolution_key(&ba, &version(["a", "b"]), &Platform::current()),
            resolution_key(&ba, &version(["b", "a"]), &Platform::current()),
        );
    }

    #[test]
    fn a_nix_tool_is_locked_again_from_the_nixpkgs_of_its_version() {
        let none = BTreeMap::new();
        let locked = |backend: &str, wanted: &str| {
            let ba = BackendArg::new(backend.into(), Some(backend.into()));
            let mut previous = Lockfile::default();
            previous.set_platform_info(
                backend,
                "1.0",
                Some(backend),
                &none,
                "linux-x64",
                PlatformInfo {
                    checksum: Some("sha256:old".into()),
                    nix_record: Some("nixpkgs-v1-sha256:old".into()),
                    ..Default::default()
                },
            );
            let request =
                ToolRequest::new(Arc::new(ba.clone()), "latest", ToolSource::Argument).unwrap();
            let mut tv = ToolVersion::new(request, wanted.into());
            let platform = Platform::current();
            let before = resolution_key(&ba, &tv, &platform);
            use_locked_nixpkgs(&previous, &ba, &mut tv, &none);
            let shared = before == resolution_key(&ba, &tv, &platform);
            (tv.lock_platforms.contains_key("linux-x64"), shared)
        };
        // Two lockfiles can have different builds of the version, so they share no result.
        assert_eq!(locked("nix:sample", "1.0"), (true, false));
        assert_eq!(locked("nix:sample", "2.0"), (false, true));
        assert_eq!(locked("aqua:owner/sample", "1.0"), (false, true));
    }

    #[test]
    fn a_nix_result_is_not_shared_when_other_platforms_have_an_entry() {
        let ba = BackendArg::new("nix:sample".into(), Some("nix:sample".into()));
        let request =
            ToolRequest::new(Arc::new(ba.clone()), "latest", ToolSource::Argument).unwrap();
        let mut tv = ToolVersion::new(request, "1.0".into());
        tv.lock_platforms.insert(
            "linux-x64".into(),
            PlatformInfo {
                nix_record: Some("nixpkgs-v1-sha256:old".into()),
                ..Default::default()
            },
        );
        let platform = Platform::parse("macos-arm64").unwrap();
        // macos-arm64 is locked from the build of linux-x64, but not if it has its own entry.
        let missing = resolution_key(&ba, &tv, &platform);
        tv.lock_platforms
            .insert("macos-arm64".into(), PlatformInfo::default());
        assert_ne!(missing, resolution_key(&ba, &tv, &platform));
    }

    #[test]
    fn a_nix_result_is_not_shared_when_the_entries_differ_only_in_url() {
        let ba = BackendArg::new("nix:sample".into(), Some("nix:sample".into()));
        let request =
            ToolRequest::new(Arc::new(ba.clone()), "latest", ToolSource::Argument).unwrap();
        let mut tv = ToolVersion::new(request, "1.0".into());
        let platform = Platform::parse("macos-arm64").unwrap();
        let mut key = |url: Option<&str>| {
            tv.lock_platforms.insert(
                "macos-arm64".into(),
                PlatformInfo {
                    url: url.map(str::to_string),
                    checksum: Some("sha256:same".into()),
                    nix_record: Some("nixpkgs-v1-sha256:same".into()),
                    ..Default::default()
                },
            );
            resolution_key(&ba, &tv, &platform)
        };
        let keys = [
            None,
            Some("https://example.com/a"),
            Some("https://example.com/b"),
        ]
        .map(&mut key);
        assert_eq!(keys.iter().collect::<BTreeSet<_>>().len(), 3);
        assert_eq!(keys[1], key(Some("https://example.com/a")));
    }

    #[tokio::test]
    async fn actual_source_fallback_wins_over_reusable_binary_metadata() {
        crate::backend::load_tools().await.unwrap();
        let (ba, mut actual) = tool();
        let platform = Platform::current();
        actual.lock_platforms.insert(
            platform.to_key(),
            PlatformInfo {
                install: Some("source".into()),
                ..Default::default()
            },
        );
        let generated = generate(
            &previous(),
            &[(ba, actual.clone())],
            std::slice::from_ref(&platform),
            Retained::none(),
            PlatformSelection::Default,
            1,
            &[actual],
        )
        .await
        .unwrap();
        let info = &generated.tools["fixture"][0].platforms[&platform.to_key()];
        assert_eq!(info.install.as_deref(), Some("source"));
        assert!(info.url.is_none());
        assert!(info.provenance_verified.is_none());
    }

    /// The installed tool, marked by an install that downloaded its artifact
    /// through a login the release gave: what `generate` writes for it. A
    /// download is shared by request within a process, so each call names
    /// its own `file`.
    async fn generate_marked_install(
        server: &mockito::Server,
        file: &str,
        checksum: Option<String>,
    ) -> Result<PlatformInfo> {
        crate::backend::load_tools().await.unwrap();
        let (ba, mut actual) = tool();
        let platform = Platform::current();
        let url = format!("{}/{file}", server.url());
        actual.lock_platforms.insert(
            platform.to_key(),
            PlatformInfo {
                url: Some(url.clone()),
                checksum,
                locked_download: Some(crate::lockfile::LockedDownload {
                    name: file.into(),
                    url: crate::lockfile::LoginUrl::new(&url),
                    url_api: crate::lockfile::LoginUrl::new(""),
                    api_url: crate::lockfile::LoginUrl::new("https://api.github.com"),
                    forge: crate::backend::backend_type::BackendType::Github,
                }),
                ..Default::default()
            },
        );
        let generated = generate(
            &previous(),
            &[(ba, actual.clone())],
            std::slice::from_ref(&platform),
            Retained::none(),
            PlatformSelection::Default,
            1,
            &[actual],
        )
        .await?;
        Ok(generated.tools["fixture"][0].platforms[&platform.to_key()].clone())
    }

    /// A refresh of an entry recorded with a login, which gives the sha256 of
    /// the artifact and no provenance, keeps the recorded blake3 pin and its
    /// provenance once the download matches both, and is not refused as a
    /// provenance downgrade. A pin of other bytes still fails the refresh.
    #[tokio::test]
    async fn a_login_recorded_pin_keeps_its_provenance_through_the_downgrade_check() {
        crate::backend::load_tools().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        let tmp = tempfile::tempdir().unwrap();
        let blake3_of = |name: &str, body: &[u8]| {
            let path = tmp.path().join(name);
            std::fs::write(&path, body).unwrap();
            format!(
                "blake3:{}",
                crate::hash::file_hash_blake3(&path, None).unwrap()
            )
        };
        let platform = Platform::current();
        for (file, pin, ok) in [
            ("provenance-kept.tar.gz", blake3_of("a", b"artifact"), true),
            ("provenance-other.tar.gz", blake3_of("b", b"other"), false),
        ] {
            server
                .mock("GET", format!("/{file}").as_str())
                .with_body("artifact")
                .create_async()
                .await;
            let url = format!("{}/{file}", server.url());
            let mut previous = Lockfile::default();
            previous.set_platform_info(
                "fixture",
                "1.0",
                Some("http:fixture"),
                &BTreeMap::new(),
                &platform.to_key(),
                PlatformInfo {
                    url: Some(url.replace("http://", "http://ci:token@")),
                    checksum: Some(pin.clone()),
                    provenance: Some(ProvenanceType::Minisign),
                    ..Default::default()
                },
            );
            previous.bind_request("fixture", "1", "1.0", &BTreeMap::new());
            let (ba, mut actual) = tool();
            actual.lock_platforms.insert(
                platform.to_key(),
                PlatformInfo {
                    url: Some(url),
                    checksum: Some(format!("sha256:{ARTIFACT_SHA256}")),
                    ..Default::default()
                },
            );
            let generated = generate(
                &previous,
                &[(ba, actual.clone())],
                std::slice::from_ref(&platform),
                Retained::none(),
                PlatformSelection::Default,
                1,
                &[actual],
            )
            .await;
            if ok {
                let generated = generated.unwrap();
                let info = &generated.tools["fixture"][0].platforms[&platform.to_key()];
                assert_eq!(info.checksum.as_deref(), Some(pin.as_str()));
                assert_eq!(info.provenance, Some(ProvenanceType::Minisign));
            } else {
                let message = format!("{:#}", generated.unwrap_err());
                assert!(!message.contains("downgrade"), "{message}");
            }
        }
    }

    /// An installed artifact downloaded through a login the release gave is
    /// written once a locked install's download of it, without that login,
    /// serves the bytes the install pinned. A missing pin becomes the
    /// sha256 of what that download served.
    #[tokio::test]
    async fn installed_release_login_artifact_is_written_once_a_locked_install_can_fetch_it() {
        let mut server = mockito::Server::new_async().await;
        let mut mocks = Vec::new();
        for file in ["pinned.tar.gz", "unpinned.tar.gz"] {
            let mock = server
                .mock("GET", format!("/{file}").as_str())
                .with_body("artifact")
                .create_async()
                .await;
            mocks.push(mock);
        }
        let pinned = format!("sha256:{ARTIFACT_SHA256}");
        let info = generate_marked_install(&server, "pinned.tar.gz", Some(pinned.clone()))
            .await
            .unwrap();
        assert_eq!(info.checksum.as_deref(), Some(pinned.as_str()));
        assert!(info.locked_download.is_none());
        let info = generate_marked_install(&server, "unpinned.tar.gz", None)
            .await
            .unwrap();
        assert_eq!(info.checksum.as_deref(), Some(pinned.as_str()));
        for mock in mocks {
            mock.assert_async().await;
        }
    }

    /// When a locked install could not fetch the installed artifact, the
    /// lockfile update fails with `mise lock`'s advice and says the tool is
    /// installed; so it does when the server serves other bytes than the
    /// install pinned.
    #[tokio::test]
    async fn installed_release_login_artifact_a_locked_install_cannot_fetch_is_not_written() {
        let mut server = mockito::Server::new_async().await;
        let refused = server
            .mock("GET", "/refused.tar.gz")
            .with_status(401)
            .create_async()
            .await;
        let pinned = format!("sha256:{ARTIFACT_SHA256}");
        let error = generate_marked_install(&server, "refused.tar.gz", Some(pinned.clone()))
            .await
            .unwrap_err();
        refused.assert_async().await;
        let message = format!("{error:#}");
        assert!(
            message.contains("fixture@1.0 is installed, but mise.lock was not updated for it"),
            "{message}"
        );
        assert!(
            message.contains("Put the login in one of those options"),
            "{message}"
        );

        let other = server
            .mock("GET", "/other.tar.gz")
            .with_body("other bytes")
            .create_async()
            .await;
        let error = generate_marked_install(&server, "other.tar.gz", Some(pinned))
            .await
            .unwrap_err();
        other.assert_async().await;
        assert!(
            format!("{error:#}").contains("mise.lock was not updated for it"),
            "{error:#}"
        );
    }

    /// The dependency packages an install recorded, with their checksums, are
    /// written with the installed entry that names them.
    #[tokio::test]
    async fn installed_conda_dependencies_are_written_with_the_installed_entry() {
        use crate::backend::conda::CondaPackageInfo;
        crate::backend::load_tools().await.unwrap();
        let (ba, mut actual) = tool();
        let platform = Platform::current();
        actual.lock_platforms.insert(
            platform.to_key(),
            PlatformInfo {
                url: Some("https://conda.example/linux-64/fixture-1.0-h0_0.conda".into()),
                checksum: Some("sha256:main".into()),
                conda_deps: Some(vec!["zlib-1.3-h0_0".into()]),
                ..Default::default()
            },
        );
        let zlib = CondaPackageInfo {
            url: "https://conda.example/linux-64/zlib-1.3-h0_0.conda".into(),
            checksum: Some("sha256:zlib".into()),
            computed: false,
        };
        actual
            .conda_packages
            .insert((platform.to_key(), "zlib-1.3-h0_0".into()), zlib.clone());
        actual.conda_packages.insert(
            ("other-platform".into(), "zlib-1.3-h0_0".into()),
            CondaPackageInfo {
                url: "https://conda.example/other/zlib-1.3-h0_0.conda".into(),
                checksum: None,
                computed: false,
            },
        );
        let generated = generate(
            &previous(),
            &[(ba, actual.clone())],
            std::slice::from_ref(&platform),
            Retained::none(),
            PlatformSelection::Default,
            1,
            &[actual],
        )
        .await
        .unwrap();
        assert_eq!(
            generated.get_conda_package(&platform.to_key(), "zlib-1.3-h0_0"),
            Some(&zlib)
        );
        assert!(
            generated
                .get_conda_package("other-platform", "zlib-1.3-h0_0")
                .is_none()
        );
    }

    /// An install that needs a conda package another entry already names, from
    /// another channel, fails the update and names both tools, rather than
    /// pointing the other entry at a package it was not resolved with. That
    /// holds for an entry kept only because an install withholds its tool from
    /// the lockfile too. With no other entry naming it, the record is replaced.
    #[tokio::test]
    async fn conda_package_another_entry_needs_from_elsewhere_is_not_overwritten() {
        use crate::backend::conda::CondaPackageInfo;
        crate::backend::load_tools().await.unwrap();
        let platform = Platform::current();
        let (ba, mut actual) = tool();
        actual.lock_platforms.insert(
            platform.to_key(),
            PlatformInfo {
                url: Some("https://conda.example/linux-64/fixture-1.0-h0_0.conda".into()),
                checksum: Some("sha256:main".into()),
                conda_deps: Some(vec!["zlib-1.3-h0_0".into()]),
                ..Default::default()
            },
        );
        let zlib = CondaPackageInfo {
            url: "https://conda.example/bioconda/linux-64/zlib-1.3-h0_0.conda".into(),
            checksum: Some("sha256:bioconda".into()),
            computed: false,
        };
        actual
            .conda_packages
            .insert((platform.to_key(), "zlib-1.3-h0_0".into()), zlib.clone());
        let mut previous = previous();
        previous.set_platform_info(
            "other",
            "2.0",
            Some("conda:other"),
            &BTreeMap::new(),
            &platform.to_key(),
            PlatformInfo {
                url: Some("https://conda.example/linux-64/other-2.0-h0_0.conda".into()),
                checksum: Some("sha256:other".into()),
                conda_deps: Some(vec!["zlib-1.3-h0_0".into()]),
                ..Default::default()
            },
        );
        previous.set_conda_package(
            &platform.to_key(),
            "zlib-1.3-h0_0",
            CondaPackageInfo {
                url: "https://conda.example/conda-forge/linux-64/zlib-1.3-h0_0.conda".into(),
                checksum: Some("sha256:conda-forge".into()),
                computed: false,
            },
        );

        let error = generate(
            &previous,
            &[(ba.clone(), actual.clone())],
            std::slice::from_ref(&platform),
            Retained::unselected(),
            PlatformSelection::Default,
            1,
            std::slice::from_ref(&actual),
        )
        .await
        .unwrap_err();
        let lockfile = Path::new("project").join("mise.lock");
        let error = CondaPackageConflict::in_lockfile(error, &lockfile);
        let message = format!("{error:#}");
        assert!(error.is::<CondaPackageConflict>(), "{message}");
        for expected in [
            "fixture@1.0 and other@2.0 both need conda package zlib-1.3-h0_0".to_string(),
            "bioconda/linux-64/zlib-1.3-h0_0.conda (sha256:bioconda)".to_string(),
            "conda-forge/linux-64/zlib-1.3-h0_0.conda (sha256:conda-forge)".to_string(),
            format!(
                "{} keeps one record per package name",
                display_path(&lockfile)
            ),
        ] {
            assert!(message.contains(&expected), "{message}");
        }

        // `other` withheld by an install keeps its entry, and its record.
        let error = generate(
            &previous,
            &[(ba.clone(), actual.clone())],
            std::slice::from_ref(&platform),
            Retained {
                unselected: false,
                withheld: &BTreeSet::from(["other".to_string()]),
                task_file_skipped: false,
                lockfile_version: None,
                config: None,
                after_install: false,
                recheck: false,
                use_absence_notes: false,
                not_known: None,
                refresh_rolling: false,
            },
            PlatformSelection::Default,
            1,
            std::slice::from_ref(&actual),
        )
        .await
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(error.is::<CondaPackageConflict>(), "{message}");
        assert!(
            message.contains("fixture@1.0 and other@2.0 both need conda package zlib-1.3-h0_0"),
            "{message}"
        );

        // Without `other`'s entry, nothing else names the record.
        let generated = generate(
            &previous,
            &[(ba, actual.clone())],
            std::slice::from_ref(&platform),
            Retained::none(),
            PlatformSelection::Default,
            1,
            &[actual],
        )
        .await
        .unwrap();
        assert_eq!(
            generated.get_conda_package(&platform.to_key(), "zlib-1.3-h0_0"),
            Some(&zlib)
        );
    }

    /// A tool installed now that needs a conda package with another checksum than
    /// the one an entry reused as it was (not installed, not resolved again) has it
    /// pinned by is refused, whichever of the two is written first: the reused
    /// entry still names the record it was resolved with.
    #[tokio::test]
    async fn conda_package_a_reused_entry_needs_is_not_replaced() {
        use crate::backend::conda::{CondaBackend, CondaPackageInfo};
        crate::backend::load_tools().await.unwrap();
        let platform = Platform::current();
        let channel = "https://conda.example/conda-forge/linux-64";
        let zlib_url = format!("{channel}/zlib-1.3-h0_0.conda");
        let zlib = format!("zlib-1.3-h0_0@{}", CondaBackend::channel_tag(&zlib_url));
        let pinned = format!("sha256:{}", "a".repeat(64));
        let mut previous = Lockfile::default();
        previous.set_platform_info(
            "fixture",
            "1.0",
            Some("http:fixture"),
            &BTreeMap::new(),
            &platform.to_key(),
            PlatformInfo {
                url: Some(format!("{channel}/fixture-1.0-h0_0.conda")),
                checksum: Some(format!("sha256:{}", "c".repeat(64))),
                provenance_verified: Some(false),
                conda_deps: Some(vec![zlib.clone()]),
                ..Default::default()
            },
        );
        previous.bind_request("fixture", "1", "1.0", &BTreeMap::new());
        previous.set_conda_package(
            &platform.to_key(),
            &zlib,
            CondaPackageInfo {
                url: zlib_url.clone(),
                checksum: Some(pinned.clone()),
                computed: false,
            },
        );
        let ba = BackendArg::new("installed".into(), Some("http:installed".into()));
        let request = ToolRequest::new_with_options(
            Arc::new(ba.clone()),
            "2",
            ToolVersionOptions::default(),
            ToolSource::Argument,
        )
        .unwrap();
        let mut installed = ToolVersion::new(request, "2.0".into());
        installed.lock_platforms.insert(
            platform.to_key(),
            PlatformInfo {
                url: Some(format!("{channel}/installed-2.0-h0_0.conda")),
                checksum: Some(format!("sha256:{}", "d".repeat(64))),
                conda_deps: Some(vec![zlib.clone()]),
                ..Default::default()
            },
        );
        installed.conda_packages.insert(
            (platform.to_key(), zlib.clone()),
            CondaPackageInfo {
                url: zlib_url,
                checksum: Some(format!("sha256:{}", "b".repeat(64))),
                computed: false,
            },
        );
        let installed = (ba, installed);

        for tools in [[installed.clone(), tool()], [tool(), installed.clone()]] {
            let error = generate(
                &previous,
                &tools,
                std::slice::from_ref(&platform),
                Retained::none(),
                PlatformSelection::Default,
                1,
                std::slice::from_ref(&installed.1),
            )
            .await
            .unwrap_err();
            let message = format!("{error:#}");
            assert!(
                message.contains(&format!(
                    "the conda package {zlib} has a different checksum than mise.lock pins"
                )),
                "{message}"
            );
            assert!(message.contains(&pinned), "{message}");
        }
    }

    /// A conda package recorded again at the URL the lockfile has for it, with
    /// no checksum, keeps the checksum the lockfile has once the archive at
    /// that URL matches it: dropping the pin would let a locked install accept
    /// any bytes, and keeping it unchecked would write a pin the archive no
    /// longer matches. An archive that does not match, or cannot be fetched,
    /// fails the update. An md5 pin the archive matches becomes its sha256.
    #[tokio::test]
    async fn conda_package_without_a_checksum_is_checked_against_the_recorded_pin() {
        use crate::backend::conda::CondaPackageInfo;
        crate::backend::load_tools().await.unwrap();
        let platform = Platform::current();
        // Served over HTTP: only the `http:` backend reads a `file://` URL.
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/zlib-1.3-h0_0.conda")
            .with_body("zlib")
            .create_async()
            .await;
        server
            .mock("GET", "/missing.conda")
            .with_status(404)
            .create_async()
            .await;
        let url = format!("{}/zlib-1.3-h0_0.conda", server.url());
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("zlib-1.3-h0_0.conda");
        std::fs::write(&archive, b"zlib").unwrap();
        let sha256 = format!(
            "sha256:{}",
            crate::hash::file_hash_sha256(&archive, None).unwrap()
        );
        // md5 of `zlib`
        let md5 = "md5:7a990d405d2c6fb93aa8fbb0ec1a3b23";
        let run = |url: String, pin: &str| {
            let (ba, mut actual) = tool();
            actual.lock_platforms.insert(
                platform.to_key(),
                PlatformInfo {
                    url: Some("https://conda.example/linux-64/fixture-1.0-h0_0.conda".into()),
                    checksum: Some("sha256:main".into()),
                    conda_deps: Some(vec!["zlib-1.3-h0_0".into()]),
                    ..Default::default()
                },
            );
            actual.conda_packages.insert(
                (platform.to_key(), "zlib-1.3-h0_0".into()),
                CondaPackageInfo {
                    url: url.clone(),
                    checksum: None,
                    computed: false,
                },
            );
            let mut previous = previous();
            previous.set_conda_package(
                &platform.to_key(),
                "zlib-1.3-h0_0",
                CondaPackageInfo {
                    url,
                    checksum: Some(pin.to_string()),
                    computed: false,
                },
            );
            let platform = platform.clone();
            async move {
                generate(
                    &previous,
                    &[(ba, actual.clone())],
                    std::slice::from_ref(&platform),
                    Retained::none(),
                    PlatformSelection::Default,
                    1,
                    &[actual],
                )
                .await
                .map(|generated| {
                    generated
                        .get_conda_package(&platform.to_key(), "zlib-1.3-h0_0")
                        .and_then(|package| package.checksum.clone())
                })
            }
        };

        assert_eq!(
            run(url.clone(), &sha256).await.unwrap(),
            Some(sha256.clone())
        );
        assert_eq!(run(url.clone(), md5).await.unwrap(), Some(sha256.clone()));

        let changed = format!("sha256:{}", "0".repeat(64));
        let error = format!("{:#}", run(url.clone(), &changed).await.unwrap_err());
        assert!(error.contains("zlib-1.3-h0_0"), "{error}");
        assert!(
            error.contains("does not match the checksum mise.lock pinned it by"),
            "{error}"
        );
        // The archive URL is left out: a channel's token can be in its path.
        assert!(!error.contains(&url), "{error}");

        let missing = format!("{}/missing.conda", server.url());
        let error = format!("{:#}", run(missing, &sha256).await.unwrap_err());
        assert!(error.contains("zlib-1.3-h0_0"), "{error}");
    }

    /// The archive a pin is checked against is downloaded as a locked install
    /// of the tool downloads it: with the login of the tool's channel for a
    /// package on the channel's server, and with no login for one elsewhere.
    #[tokio::test]
    async fn conda_pin_is_checked_with_the_login_a_locked_install_sends() {
        use crate::backend::conda::CondaPackageInfo;
        crate::backend::load_tools().await.unwrap();
        let platform = Platform::current();
        let mut channel_server = mockito::Server::new_async().await;
        let with_login = channel_server
            .mock("GET", "/channel/linux-64/zlib-1.3-h0_0.conda")
            .match_header("authorization", "Basic Y2k6dG9rZW4=")
            .with_body("artifact")
            .expect(1)
            .create_async()
            .await;
        let mut other_server = mockito::Server::new_async().await;
        let without_login = other_server
            .mock("GET", "/linux-64/zlib-1.3-h0_0.conda")
            .match_header("authorization", mockito::Matcher::Missing)
            .with_body("artifact")
            .expect(1)
            .create_async()
            .await;
        let channel = format!(
            "{}/channel",
            channel_server.url().replace("http://", "http://ci:token@")
        );
        let pin = format!("sha256:{ARTIFACT_SHA256}");
        let run = |url: String| {
            let ba = BackendArg::new("fixture".into(), Some("http:fixture".into()));
            let mut options = ToolVersionOptions::default();
            options
                .insert_option("channel".into(), toml::Value::String(channel.clone()))
                .unwrap();
            let request = ToolRequest::new_with_options(
                Arc::new(ba.clone()),
                "1",
                options,
                ToolSource::Argument,
            )
            .unwrap();
            let mut actual = ToolVersion::new(request, "1.0".into());
            actual.lock_platforms.insert(
                platform.to_key(),
                PlatformInfo {
                    url: Some("https://conda.example/linux-64/fixture-1.0-h0_0.conda".into()),
                    checksum: Some("sha256:main".into()),
                    conda_deps: Some(vec!["zlib-1.3-h0_0".into()]),
                    ..Default::default()
                },
            );
            actual.conda_packages.insert(
                (platform.to_key(), "zlib-1.3-h0_0".into()),
                CondaPackageInfo {
                    url: url.clone(),
                    checksum: None,
                    computed: false,
                },
            );
            let mut previous = previous();
            previous.set_conda_package(
                &platform.to_key(),
                "zlib-1.3-h0_0",
                CondaPackageInfo {
                    url,
                    checksum: Some(pin.clone()),
                    computed: false,
                },
            );
            let platform = platform.clone();
            async move {
                generate(
                    &previous,
                    &[(ba, actual.clone())],
                    std::slice::from_ref(&platform),
                    Retained::none(),
                    PlatformSelection::Default,
                    1,
                    &[actual],
                )
                .await
                .map(|generated| {
                    generated
                        .get_conda_package(&platform.to_key(), "zlib-1.3-h0_0")
                        .cloned()
                })
            }
        };

        let url = format!(
            "{}/channel/linux-64/zlib-1.3-h0_0.conda",
            channel_server.url()
        );
        let written = run(url.clone()).await.unwrap().unwrap();
        // Written without the login, pinned as before.
        assert_eq!(written.url, url);
        assert_eq!(written.checksum, Some(pin.clone()));
        with_login.assert_async().await;

        let url = format!("{}/linux-64/zlib-1.3-h0_0.conda", other_server.url());
        let written = run(url).await.unwrap().unwrap();
        assert_eq!(written.checksum, Some(pin.clone()));
        without_login.assert_async().await;

        // A failed download through the login does not print it.
        let url = format!("{}/channel/linux-64/gone.conda", channel_server.url());
        let error = format!("{:#}", run(url).await.unwrap_err());
        assert!(error.contains("zlib-1.3-h0_0"), "{error}");
        assert!(!error.contains("token"), "{error}");
    }

    #[tokio::test]
    async fn installed_conda_tool_records_its_dependency_packages() {
        crate::backend::load_tools().await.unwrap();
        let ba = BackendArg::new("conda:fixture".into(), None);
        let request = ToolRequest::new(Arc::new(ba.clone()), "1.0", ToolSource::Argument).unwrap();
        let mut actual = ToolVersion::new(request, "1.0".into());
        let platform = Platform::current();
        let key = platform.to_key();
        let dep = "zlib-1.3.1-h_2@0123456789abcdef0123456789abcdef".to_string();
        actual.lock_platforms.insert(
            key.clone(),
            PlatformInfo {
                url: Some("https://example.invalid/fixture-1.0-0.conda".into()),
                checksum: Some(format!("sha256:{}", "a".repeat(64))),
                conda_deps: Some(vec![dep.clone()]),
                ..Default::default()
            },
        );
        let row = crate::backend::conda::CondaPackageInfo {
            url: "https://example.invalid/zlib-1.3.1-h_2.conda".into(),
            checksum: Some(format!("sha256:{}", "b".repeat(64))),
            computed: false,
        };
        actual
            .conda_packages
            .insert((key.clone(), dep.clone()), row.clone());
        let generated = generate(
            &Lockfile::default(),
            &[(ba, actual.clone())],
            std::slice::from_ref(&platform),
            Retained::none(),
            PlatformSelection::Default,
            1,
            &[actual],
        )
        .await
        .unwrap();
        let recorded = generated.get_conda_package(&key, &dep).unwrap();
        assert_eq!(recorded.url, row.url);
        assert_eq!(recorded.checksum, row.checksum);
    }

    #[test]
    fn conda_pin_conflict_refuses_a_new_checksum_for_a_pinned_row() {
        let platform = "linux-x64";
        let dep = "zlib-1.3.1-h_2@0123456789abcdef0123456789abcdef".to_string();
        let row = |checksum: String| crate::backend::conda::CondaPackageInfo {
            url: "https://conda.example/forge/linux-64/zlib-1.3.1-h_2.conda".into(),
            checksum: Some(checksum),
            computed: false,
        };
        let sha = |hex: &str| format!("sha256:{}", hex.repeat(64));
        let mut candidate = Lockfile::default();
        let incoming = BTreeMap::from([(dep.clone(), row(sha("b")))]);
        assert!(conda_pin_conflict(&candidate, platform, &incoming).is_none());
        candidate.set_conda_package(platform, &dep, row(sha("a")));
        let error = conda_pin_conflict(&candidate, platform, &incoming).unwrap();
        assert!(error.contains(&dep), "{error}");
        assert!(!error.contains("conda.example"), "{error}");
        // The same pin, in either case, or one in another algorithm, is no conflict.
        for checksum in [sha("a"), sha("A"), format!("md5:{}", "c".repeat(32))] {
            let same = BTreeMap::from([(dep.clone(), row(checksum))]);
            assert!(conda_pin_conflict(&candidate, platform, &same).is_none());
        }
        // A malformed pin is repaired, not defended.
        candidate.set_conda_package(platform, &dep, row("sha256:abc".into()));
        assert!(conda_pin_conflict(&candidate, platform, &incoming).is_none());
    }

    /// A record another entry names conflicts with one of the same algorithm
    /// only when the digests differ, not when they differ only in hex case. A
    /// malformed record, such as a bare hash, is repaired, not defended.
    #[test]
    fn conda_package_conflict_ignores_hex_case() {
        let platform = "linux-x64";
        let dep = "zlib-1.3.1-h_2@0123456789abcdef0123456789abcdef";
        let row = |checksum: String| crate::backend::conda::CondaPackageInfo {
            url: "https://conda.example/forge/linux-64/zlib-1.3.1-h_2.conda".into(),
            checksum: Some(checksum),
            computed: false,
        };
        let sha = |hex: &str| format!("sha256:{}", hex.repeat(64));
        let mut lockfile = Lockfile::default();
        lockfile.set_platform_info(
            "other",
            "1.0",
            Some("conda:other"),
            &BTreeMap::new(),
            platform,
            PlatformInfo {
                conda_deps: Some(vec![dep.to_string()]),
                ..Default::default()
            },
        );
        lockfile.set_conda_package(platform, dep, row(sha("A")));
        let conflict = |lockfile: &Lockfile, checksum: String| {
            conda_package_conflict(
                lockfile,
                platform,
                dep,
                &row(checksum),
                ("tool", "1.0", &BTreeMap::new()),
                |_, _| true,
            )
        };
        assert!(conflict(&lockfile, sha("a")).is_none());
        assert!(conflict(&lockfile, sha("b")).is_some());
        for malformed in ["a".repeat(64), "sha256:abc".to_string()] {
            lockfile.set_conda_package(platform, dep, row(malformed));
            assert!(conflict(&lockfile, sha("b")).is_none());
        }
    }

    #[test]
    fn conda_pins_under_an_older_key_are_found_by_their_url() {
        let platform = "linux-x64";
        let legacy = "zlib-1.3.1-h_2";
        let dep = format!("{legacy}@0123456789abcdef0123456789abcdef");
        let url = "https://conda.example/forge/linux-64/zlib-1.3.1-h_2.conda";
        let row = |url: &str, checksum: String| crate::backend::conda::CondaPackageInfo {
            url: url.into(),
            checksum: Some(checksum),
            computed: false,
        };
        let sha = |hex: &str| format!("sha256:{}", hex.repeat(64));
        let mut candidate = Lockfile::default();
        candidate.set_conda_package(platform, legacy, row(url, sha("a")));
        // The row an older mise wrote under the file name alone still pins the
        // archive at its URL once the key names the channel.
        let incoming = BTreeMap::from([(dep.clone(), row(url, sha("b")))]);
        let error = conda_pin_conflict(&candidate, platform, &incoming).unwrap();
        assert!(error.contains(&sha("a")), "{error}");
        // A row at another URL pins nothing for it.
        let elsewhere = "https://conda.example/other/linux-64/zlib-1.3.1-h_2.conda";
        let incoming = BTreeMap::from([(dep.clone(), row(elsewhere, sha("b")))]);
        assert!(conda_pin_conflict(&candidate, platform, &incoming).is_none());
        // A login in the recorded URL does not hide the row.
        let with_login = "https://user:secret@conda.example/forge/linux-64/zlib-1.3.1-h_2.conda";
        let mut candidate = Lockfile::default();
        candidate.set_conda_package(platform, legacy, row(with_login, sha("a")));
        assert!(existing_conda_row(&candidate, platform, &dep, url).is_some());
    }

    #[tokio::test]
    async fn unsupported_target_is_recorded_without_an_empty_entry() {
        crate::backend::load_tools().await.unwrap();
        let generated = generate(
            &Lockfile::default(),
            &[tool()],
            &[Platform::parse("windows-arm64").unwrap()],
            Retained::none(),
            PlatformSelection::Default,
            1,
            &[],
        )
        .await
        .unwrap();
        let entry = &generated.tools["fixture"][0];
        assert!(entry.platforms.is_empty());
        assert_eq!(
            entry.unsupported_platforms,
            BTreeSet::from(["windows-arm64".to_string()])
        );
    }

    #[tokio::test]
    async fn a_lookup_that_finds_nothing_drops_an_earlier_no_build_marker() {
        crate::backend::load_tools().await.unwrap();
        // Its lookup has nothing to say about a platform.
        let ba = BackendArg::new("fixture".into(), Some("gem:fixture".into()));
        let request = ToolRequest::new(Arc::new(ba.clone()), "1.0", ToolSource::Argument).unwrap();
        let mut old = Lockfile::default();
        for platform in ["linux-x64", "windows-arm64"] {
            old.set_unsupported_platform(
                "fixture",
                "1.0",
                Some("gem:fixture"),
                &BTreeMap::new(),
                platform,
            );
        }
        // Entries of an earlier run come back while a task file is skipped.
        let retained = Retained {
            task_file_skipped: true,
            ..Retained::none()
        };
        let generated = generate(
            &old,
            &[(ba, ToolVersion::new(request, "1.0".into()))],
            &[Platform::parse("linux-x64").unwrap()],
            retained,
            PlatformSelection::Default,
            1,
            &[],
        )
        .await
        .unwrap();
        let entries = &generated.tools["fixture"];
        let marked = |platform: &str| {
            entries
                .iter()
                .any(|entry| entry.unsupported_platforms.contains(platform))
        };
        assert!(!marked("linux-x64"), "{entries:?}");
        assert!(marked("windows-arm64"), "{entries:?}");
    }

    #[tokio::test]
    async fn supported_target_is_kept_when_another_target_is_unsupported() {
        crate::backend::load_tools().await.unwrap();
        let generated = generate(
            &previous(),
            &[tool()],
            &[
                Platform::parse("linux-x64").unwrap(),
                Platform::parse("windows-arm64").unwrap(),
            ],
            Retained::none(),
            PlatformSelection::Default,
            2,
            &[],
        )
        .await
        .unwrap();
        let entry = &generated.tools["fixture"][0];
        assert!(entry.platforms.contains_key("linux-x64"));
        assert!(!entry.platforms.contains_key("windows-arm64"));
        assert!(entry.unsupported_platforms.contains("windows-arm64"));
    }

    #[tokio::test]
    async fn unchanged_entries_reuse_metadata_without_network_and_are_stable() {
        crate::backend::load_tools().await.unwrap();
        let old = previous();
        let platforms = vec![
            Platform::parse("linux-x64").unwrap(),
            Platform::parse("macos-arm64").unwrap(),
        ];
        let generated = generate(
            &old,
            &[tool()],
            &platforms,
            Retained::none(),
            PlatformSelection::Default,
            2,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(old.tools, generated.tools);
        let again = generate(
            &generated,
            &[tool()],
            &platforms,
            Retained::none(),
            PlatformSelection::Default,
            2,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(generated.tools, again.tools);
    }

    #[tokio::test]
    async fn cached_and_unsupported_targets_keep_cached_metadata() {
        crate::backend::load_tools().await.unwrap();
        let old = previous();
        let platforms = vec![
            Platform::parse("windows-arm64").unwrap(),
            Platform::parse("linux-x64").unwrap(),
            Platform::parse("macos-arm64").unwrap(),
        ];
        let generated = generate(
            &old,
            &[tool()],
            &platforms,
            Retained::none(),
            PlatformSelection::Default,
            2,
            &[],
        )
        .await
        .unwrap();
        let mut expected = old.tools.clone();
        expected.get_mut("fixture").unwrap()[0]
            .unsupported_platforms
            .insert("windows-arm64".into());
        assert_eq!(expected, generated.tools);
        // The next run finds the listed platform current.
        assert!(is_current(&generated, &[tool()], &platforms, true).unwrap());
    }

    #[tokio::test]
    async fn cached_additional_artifact_provenance_is_still_validated() {
        crate::backend::load_tools().await.unwrap();
        let ba = BackendArg::new("fixture".into(), Some("github:example/fixture".into()));
        let request = ToolRequest::new(Arc::new(ba.clone()), "1", ToolSource::Argument).unwrap();
        let tv = ToolVersion::new(request, "1.0".into());
        let mut old = previous();
        old.tools_for_mut("fixture").unwrap()[0].backend = Some(ba.stored_full());
        for info in old.tools_for_mut("fixture").unwrap()[0]
            .platforms
            .values_mut()
        {
            // The github backend must reject this provenance even though every
            // artifact has a checksum and the primary artifact has no provenance.
            info.additional_artifacts.push(ArtifactInfo {
                url: "https://example.invalid/extra".into(),
                checksum: Some("sha256:unchanged".into()),
                provenance: Some(ProvenanceType::Minisign),
                ..Default::default()
            });
        }
        let error = generate(
            &old,
            &[(ba, tv)],
            &[Platform::parse("linux-x64").unwrap()],
            Retained::none(),
            PlatformSelection::Default,
            2,
            &[],
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("unexpected provenance type"));
    }

    #[tokio::test]
    async fn current_native_graph_does_not_read_sidecars() {
        crate::backend::load_tools().await.unwrap();
        let temp = tempfile::tempdir().unwrap();
        let graph = super::super::GraphRef::Sidecar {
            dir: temp.path().join("missing"),
            base: temp.path().to_path_buf(),
            digest: "sha256:recorded".into(),
            cell: std::sync::OnceLock::new(),
        };
        let mut old = previous();
        let entry = &mut old.tools_for_mut("fixture").unwrap()[0];
        entry.platforms.clear();
        entry.uv = Some(graph.clone());
        let (ba, mut tv) = tool();
        tv.uv_lock = Some(graph);
        assert!(
            is_current(
                &old,
                &[(ba, tv)],
                &[Platform::parse("linux-x64").unwrap()],
                true,
            )
            .unwrap()
        );
        assert!(!temp.path().join("missing").exists());
    }

    #[tokio::test]
    async fn current_lockfile_matches_full_generation_in_both_formats() {
        crate::backend::load_tools().await.unwrap();
        let tools = vec![tool()];
        let platforms = vec![
            Platform::parse("linux-x64").unwrap(),
            Platform::parse("macos-arm64").unwrap(),
        ];
        for version in [0, 1] {
            let mut old = previous();
            old.lockfile_version = version;
            if version == 0 {
                old.tools_for_mut("fixture").unwrap()[0].specifiers.clear();
            }
            assert!(is_current(&old, &tools, &platforms, true).unwrap());
            let generated = generate(
                &old,
                &tools,
                &platforms,
                Retained::none(),
                PlatformSelection::Default,
                2,
                &[],
            )
            .await
            .unwrap();
            assert_eq!(old.tools, generated.tools);
        }
    }

    #[tokio::test]
    async fn tool_excluded_from_every_platform_by_os_is_current() {
        crate::backend::load_tools().await.unwrap();
        let ba = BackendArg::new("fixture".into(), Some("http:fixture".into()));
        let mut options = ToolVersionOptions::default();
        options.core.os = Some(vec!["windows".into()]);
        let request =
            ToolRequest::new_with_options(Arc::new(ba.clone()), "1", options, ToolSource::Argument)
                .unwrap();
        let tools = vec![(ba, ToolVersion::new(request, "1.0".into()))];
        let platforms = vec![
            Platform::parse("linux-x64").unwrap(),
            Platform::parse("macos-arm64").unwrap(),
        ];
        for auto_prune in [false, true] {
            assert!(is_current(&Lockfile::default(), &tools, &platforms, auto_prune).unwrap());
        }
        // A stale entry for the excluded tool must still be pruned.
        for auto_prune in [false, true] {
            assert!(!is_current(&previous(), &tools, &platforms, auto_prune).unwrap());
        }
    }

    #[test]
    fn entry_with_another_releases_url_is_not_reusable() {
        let mut info = PlatformInfo {
            url: Some("https://github.com/o/r/releases/download/v2.1.17/r_2.1.17_arm64.gz".into()),
            checksum: Some("sha256:old".into()),
            ..Default::default()
        };
        assert!(can_reuse(&info, "2.1.17"));
        assert!(!can_reuse(&info, "2.2.2"));
        info.url = Some("https://example.invalid/never-download".into());
        assert!(can_reuse(&info, "2.2.2"));
        info.additional_artifacts
            .push(crate::lockfile::ArtifactInfo {
                checksum: Some("sha256:old".into()),
                url: "https://github.com/o/r/releases/download/v2.1.17/r.sig".into(),
                ..Default::default()
            });
        assert!(can_reuse(&info, "2.1.17"));
        assert!(!can_reuse(&info, "2.2.2"));
    }

    /// A conda entry whose dependency is missing, comes from another channel, has a
    /// checksum that cannot be verified or a key without its channel is resolved again
    /// rather than reused.
    #[test]
    fn conda_entry_with_a_dependency_from_another_channel_is_not_reusable() {
        let forge = "https://conda.anaconda.org/conda-forge/linux-64";
        let dep_url = format!("{forge}/zlib-1.3.1-h_2.conda");
        let tagged = format!("zlib-1.3.1-h_2@{}", CondaBackend::channel_tag(&dep_url));
        let bare = "zlib-1.3.1-h_2";
        let info_with = |key: &str| PlatformInfo {
            url: Some(format!("{forge}/tool-1.0-h_0.conda")),
            checksum: Some(format!("sha256:{}", "a".repeat(64))),
            conda_deps: Some(vec![key.to_string()]),
            ..Default::default()
        };
        let sha256 = format!("sha256:{}", "b".repeat(64));
        let lockfile_with = |key: &str, url: &str, checksum: Option<&str>| {
            let mut lockfile = Lockfile::default();
            let package = crate::lockfile::CondaPackageInfo {
                url: url.to_string(),
                checksum: checksum.map(str::to_string),
                computed: false,
            };
            lockfile.set_conda_package("linux-x64", key, package);
            lockfile
        };
        let platform = "linux-x64";
        let info = info_with(&tagged);
        let same = lockfile_with(&tagged, &dep_url, Some(&sha256));
        assert!(conda_deps_reusable(&same, platform, &info));
        for checksum in [None, Some("crc32:00"), Some("sha256:"), Some("sha256:00")] {
            let unverified = lockfile_with(&tagged, &dep_url, checksum);
            assert!(
                !conda_deps_reusable(&unverified, platform, &info),
                "{checksum:?}"
            );
        }
        let evil = "https://conda.example.com/evil/linux-64/zlib-1.3.1-h_2.conda";
        let other = lockfile_with(&tagged, evil, Some(&sha256));
        assert!(!conda_deps_reusable(&other, platform, &info));
        assert!(!conda_deps_reusable(&Lockfile::default(), platform, &info));
        let untagged = lockfile_with(bare, &dep_url, Some(&sha256));
        assert!(!conda_deps_reusable(&untagged, platform, &info_with(bare)));
        for main_checksum in [None, Some("sha256:"), Some("sha256:00"), Some("md5:zz")] {
            let info = PlatformInfo {
                checksum: main_checksum.map(str::to_string),
                ..info_with(&tagged)
            };
            assert!(
                !conda_deps_reusable(&same, platform, &info),
                "{main_checksum:?}"
            );
        }
    }

    #[test]
    fn entry_whose_url_holds_a_login_is_not_reusable() {
        let mut info = PlatformInfo {
            url: Some("https://ci:token@mirror.example/v20.0.0/node-linux-x64.tar.gz".into()),
            checksum: Some("sha256:old".into()),
            ..Default::default()
        };
        assert!(!can_reuse(&info, "20.0.0"));
        info.url = Some("https://mirror.example/v20.0.0/node-linux-x64.tar.gz".into());
        assert!(can_reuse(&info, "20.0.0"));
        info.additional_artifacts
            .push(crate::lockfile::ArtifactInfo {
                checksum: Some("sha256:old".into()),
                url: "https://ci@mirror.example/v20.0.0/SHASUMS256.txt.sig".into(),
                ..Default::default()
            });
        assert!(!can_reuse(&info, "20.0.0"));
    }

    /// An entry that is complete but for the login is resolved again, not
    /// reused with the login left out: its pins are checked by downloading
    /// the artifact, which takes the URL and headers a locked install sends,
    /// and only the backend gives those. The same entry with no login is
    /// reused with its pins.
    #[test]
    fn entry_whose_url_holds_a_login_is_resolved_again() {
        let mut info = PlatformInfo {
            url: Some("https://ci:token@mirror.example/v20.0.0/node-linux-x64.tar.gz".into()),
            checksum: Some("sha256:old".into()),
            additional_artifacts: vec![crate::lockfile::ArtifactInfo {
                checksum: Some("sha256:sig".into()),
                url: "https://mirror.example/v20.0.0/SHASUMS256.txt.sig".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(reused_resolution(&info, "20.0.0").is_none());
        info.url = Some("https://mirror.example/v20.0.0/node-linux-x64.tar.gz".into());
        assert_eq!(reused_resolution(&info, "20.0.0"), Some(info.clone()));
        info.additional_artifacts[0].url_api =
            Some("https://ci@mirror.example/api/SHASUMS256.txt.sig".into());
        assert!(reused_resolution(&info, "20.0.0").is_none());
    }

    #[test]
    fn checksums_recorded_with_a_login_stay_pinned() {
        let entry = |url: &str, checksum: &str, artifact: &str| PlatformInfo {
            url: Some(url.into()),
            checksum: Some(checksum.into()),
            additional_artifacts: vec![crate::lockfile::ArtifactInfo {
                checksum: Some(format!("{checksum}-sig")),
                url: artifact.into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let tarball = "https://mirror.example/v20.0.0/node-linux-x64.tar.gz";
        let sig = "https://mirror.example/v20.0.0/SHASUMS256.txt.sig";
        let with_login = |url: &str| url.replace("https://", "https://ci:token@");
        // (old entry, newly resolved entry, checksums the new entry keeps)
        let cases = [
            // The same artifacts without the login keep the recorded pins.
            (
                entry(&with_login(tarball), "sha256:old", &with_login(sig)),
                entry(tarball, "sha256:new", sig),
                ("sha256:old", "sha256:old-sig"),
            ),
            // Only the artifact URL held a login.
            (
                entry(tarball, "sha256:old", &with_login(sig)),
                entry(tarball, "sha256:new", sig),
                ("sha256:old", "sha256:old-sig"),
            ),
            // Another artifact is resolved on its own.
            (
                entry(&with_login(tarball), "sha256:old", &with_login(sig)),
                entry(
                    "https://mirror.example/v20.0.1/node-linux-x64.tar.gz",
                    "sha256:new",
                    "https://mirror.example/v20.0.1/SHASUMS256.txt.sig",
                ),
                ("sha256:new", "sha256:new-sig"),
            ),
            // An entry with no login is not touched.
            (
                entry(tarball, "sha256:old", sig),
                entry(tarball, "sha256:new", sig),
                ("sha256:new", "sha256:new-sig"),
            ),
        ];
        for (old, mut new, (checksum, artifact_checksum)) in cases {
            keep_pins_recorded_with_a_login(&old, &mut new);
            assert_eq!(new.checksum.as_deref(), Some(checksum), "{old:?}");
            assert_eq!(
                new.additional_artifacts[0].checksum.as_deref(),
                Some(artifact_checksum),
                "{old:?}"
            );
        }
    }

    /// The strong pins of an entry recorded with a login are copied into the
    /// entry resolved again, pin for pin, and nothing else is: the provenance
    /// stays the one resolved, since [`super::write::write_entry`] writes a
    /// copied pin only once the artifact matches it and the checksum resolved.
    #[test]
    fn pins_recorded_with_a_login_are_copied_for_the_check_at_write() {
        let entry = |url: &str, checksum: &str, provenance: Option<ProvenanceType>| PlatformInfo {
            url: Some(url.into()),
            checksum: Some(checksum.into()),
            provenance: provenance.clone(),
            additional_artifacts: vec![crate::lockfile::ArtifactInfo {
                checksum: Some(format!("{checksum}-sig")),
                url: format!("{url}.sig"),
                provenance,
                ..Default::default()
            }],
            ..Default::default()
        };
        let old_url = "https://ci:token@mirror.example/v20.0.0/node-linux-x64.tar.gz";
        let new_url = "https://mirror.example/v20.0.0/node-linux-x64.tar.gz";
        let fresh = Some(ProvenanceType::GithubAttestations);
        for new_checksum in ["sha256:new", "blake3:old", "sha256:old"] {
            let old = entry(old_url, "sha256:old", Some(ProvenanceType::Minisign));
            let mut new = entry(new_url, new_checksum, fresh.clone());
            keep_pins_recorded_with_a_login(&old, &mut new);
            assert_eq!(
                new.checksum.as_deref(),
                Some("sha256:old"),
                "{new_checksum}"
            );
            assert_eq!(new.provenance, fresh, "{new_checksum}");
            let artifact = &new.additional_artifacts[0];
            assert_eq!(
                artifact.checksum.as_deref(),
                Some("sha256:old-sig"),
                "{new_checksum}"
            );
            assert_eq!(artifact.provenance, fresh, "{new_checksum}");
        }
        // A checksum with no algorithm is not a pin to keep: the one resolved
        // is checked and written.
        let old = entry(old_url, "0123abcd", Some(ProvenanceType::Minisign));
        let mut new = entry(new_url, "sha256:new", fresh.clone());
        keep_pins_recorded_with_a_login(&old, &mut new);
        assert_eq!(new.checksum.as_deref(), Some("sha256:new"));
        assert_eq!(new.provenance, fresh);
        // An entry recorded without a login keeps what was resolved.
        let old = entry(new_url, "sha256:old", None);
        let mut new = entry(new_url, "sha256:new", fresh.clone());
        keep_pins_recorded_with_a_login(&old, &mut new);
        assert_eq!(new.checksum.as_deref(), Some("sha256:new"));
    }

    #[test]
    fn entry_pinned_by_md5_or_sha1_is_not_reusable() {
        let url = "https://example.invalid/tool.tar.gz";
        let entry = |checksum: &str| PlatformInfo {
            url: Some(url.into()),
            checksum: Some(checksum.into()),
            ..Default::default()
        };
        assert!(can_reuse(&entry("sha256:old"), "1.0.0"));
        assert!(can_reuse(&entry("blake3:old"), "1.0.0"));
        assert!(!can_reuse(&entry("md5:old"), "1.0.0"));
        assert!(!can_reuse(&entry("sha1:old"), "1.0.0"));
        let mut info = entry("sha256:old");
        info.additional_artifacts
            .push(crate::lockfile::ArtifactInfo {
                checksum: Some("md5:old".into()),
                url: "https://example.invalid/tool.sig".into(),
                ..Default::default()
            });
        assert!(!can_reuse(&info, "1.0.0"));
    }

    #[tokio::test]
    async fn md5_checksum_is_checked_and_replaced_by_sha256() {
        let (_, tv) = tool();
        let tmp = tempfile::tempdir().unwrap();
        let artifact = tmp.path().join("probe");
        std::fs::write(&artifact, b"artifact").unwrap();
        let url = url::Url::from_file_path(&artifact).unwrap().to_string();
        let sha256 = format!(
            "sha256:{}",
            crate::hash::file_hash_sha256(&artifact, None).unwrap()
        );
        let with_checksum = |checksum: &str| PlatformInfo {
            url: Some(url.clone()),
            checksum: Some(checksum.into()),
            additional_artifacts: vec![crate::lockfile::ArtifactInfo {
                url: url.clone(),
                checksum: Some(checksum.into()),
                ..Default::default()
            }],
            ..Default::default()
        };

        let mut info = with_checksum("md5:8e5b948a454515dbabfc7eb718daa52f");
        info.checksum_source = Some(crate::lockfile::ChecksumSource::VersionsHost);
        info.additional_artifacts[0].checksum_source =
            Some(crate::lockfile::ChecksumSource::VersionsHost);
        complete_artifact_checksums(&tv.request, &mut info)
            .await
            .unwrap();
        assert_eq!(info.checksum.as_deref(), Some(sha256.as_str()));
        assert_eq!(
            info.additional_artifacts[0].checksum.as_deref(),
            Some(sha256.as_str())
        );
        // The download confirmed the sha256, so it can pin a kept download.
        assert_eq!(info.checksum_source, None);
        assert_eq!(info.pin_checksum(), Some(&sha256));
        assert_eq!(info.additional_artifacts[0].checksum_source, None);

        // The md5 the release lists still has to match.
        let mut info = with_checksum("md5:00000000000000000000000000000000");
        let err = complete_artifact_checksums(&tv.request, &mut info)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("does not match the checksum its release lists"),
            "{err:#}"
        );

        // A strong checksum is kept as it is.
        let blake3 = format!(
            "blake3:{}",
            crate::hash::file_hash_blake3(&artifact, None).unwrap()
        );
        let mut info = with_checksum(&blake3);
        complete_artifact_checksums(&tv.request, &mut info)
            .await
            .unwrap();
        assert_eq!(info.checksum.as_deref(), Some(blake3.as_str()));
    }

    #[tokio::test]
    async fn refresh_checks_the_artifact_against_the_weak_pin_it_replaces() {
        let (_, tv) = tool();
        let tmp = tempfile::tempdir().unwrap();
        let artifact = tmp.path().join("probe");
        std::fs::write(&artifact, b"artifact").unwrap();
        let url = url::Url::from_file_path(&artifact).unwrap().to_string();
        let sha256 = format!(
            "sha256:{}",
            crate::hash::file_hash_sha256(&artifact, None).unwrap()
        );
        let entry = |url: &str, checksum: &str| PlatformInfo {
            url: Some(url.into()),
            checksum: Some(checksum.into()),
            additional_artifacts: vec![crate::lockfile::ArtifactInfo {
                url: url.into(),
                checksum: Some(checksum.into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let refreshed = entry(&url, &sha256);

        // The bytes the URL serves are the ones mise.lock pinned.
        let old = entry(&url, "md5:8e5b948a454515dbabfc7eb718daa52f");
        check_replaced_weak_pins(&tv.request, &old, &refreshed, &[])
            .await
            .unwrap();

        // Other bytes at the same URL stop the refresh, for the primary
        // artifact and for an additional one.
        let other = "md5:00000000000000000000000000000000";
        let err = check_replaced_weak_pins(&tv.request, &entry(&url, other), &refreshed, &[])
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("does not match the checksum mise.lock pinned it by"),
            "{err:#}"
        );
        let mut old = entry(&url, &sha256);
        old.additional_artifacts[0].checksum = Some(other.into());
        assert!(
            check_replaced_weak_pins(&tv.request, &old, &refreshed, &[])
                .await
                .is_err()
        );

        // So do other bytes when mise.lock spells the URL in another way.
        let spelled = url.replacen("file:", "FILE:", 1);
        let mut old = entry(&spelled, other);
        for _ in ["primary", "additional"] {
            assert!(
                check_replaced_weak_pins(&tv.request, &old, &refreshed, &[])
                    .await
                    .is_err()
            );
            old.checksum = Some(sha256.clone());
        }

        // A pin for another URL, or a strong one, says nothing about these bytes.
        let elsewhere = entry("file:///nonexistent/other", other);
        check_replaced_weak_pins(&tv.request, &elsewhere, &refreshed, &[])
            .await
            .unwrap();
        let blake3 = format!("blake3:{}", "0".repeat(64));
        check_replaced_weak_pins(&tv.request, &entry(&url, &blake3), &refreshed, &[])
            .await
            .unwrap();

        // A pin checked through the login covers only that artifact and that
        // pin: the additional artifact at the same URL, pinned to other
        // bytes, is still checked.
        let good = "md5:8e5b948a454515dbabfc7eb718daa52f";
        let mut old = entry(&url, good);
        old.additional_artifacts[0].checksum = Some(other.into());
        let checked = |artifact, pin: &str| CheckedPin {
            artifact,
            pin: pin.into(),
        };
        assert!(
            check_replaced_weak_pins(&tv.request, &old, &refreshed, &[checked(None, good)])
                .await
                .is_err()
        );
        assert!(
            check_replaced_weak_pins(&tv.request, &old, &refreshed, &[checked(Some(0), good)])
                .await
                .is_err()
        );
        check_replaced_weak_pins(
            &tv.request,
            &old,
            &refreshed,
            &[checked(None, good), checked(Some(0), other)],
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn current_check_requires_exact_scope_and_bindings() {
        crate::backend::load_tools().await.unwrap();
        let platforms = vec![
            Platform::parse("linux-x64").unwrap(),
            Platform::parse("macos-arm64").unwrap(),
        ];
        let tools = vec![tool()];
        let old = previous();
        assert!(!is_current(&old, &tools, &platforms[..1], true).unwrap());
        let mut extra_platform = platforms.clone();
        extra_platform.push(Platform::parse("linux-arm64").unwrap());
        assert!(!is_current(&old, &tools, &extra_platform, true).unwrap());
        assert!(!is_current(&old, &[], &platforms, true).unwrap());
        assert!(!is_current(&old, &tools, &[], true).unwrap());
        assert!(!is_current(&old, &[tool(), tool()], &platforms, true).unwrap());

        let mut changed = old.clone();
        changed
            .tools
            .insert("obsolete".into(), old.tools["fixture"].clone());
        assert!(!is_current(&changed, &tools, &platforms, true).unwrap());
        let mut changed = old.clone();
        changed
            .tools_for_mut("fixture")
            .unwrap()
            .push(old.tools["fixture"][0].clone());
        assert!(!is_current(&changed, &tools, &platforms, true).unwrap());
        let mut changed = old.clone();
        changed.tools_for_mut("fixture").unwrap()[0].version = "other-tag".into();
        assert!(!is_current(&changed, &tools, &platforms, true).unwrap());
        let mut changed = old.clone();
        changed.tools_for_mut("fixture").unwrap()[0].backend = Some("http:other".into());
        assert!(!is_current(&changed, &tools, &platforms, true).unwrap());
        let mut changed = old.clone();
        changed.tools_for_mut("fixture").unwrap()[0]
            .options
            .insert("format".into(), "tar.gz".into());
        assert!(!is_current(&changed, &tools, &platforms, true).unwrap());
        let mut changed = old.clone();
        changed.tools_for_mut("fixture").unwrap()[0]
            .specifiers
            .clear();
        assert!(!is_current(&changed, &tools, &platforms, true).unwrap());
        let mut changed = old.clone();
        changed.tools_for_mut("fixture").unwrap()[0]
            .specifiers
            .insert("obsolete".into());
        assert!(!is_current(&changed, &tools, &platforms, true).unwrap());
        let mut changed = old.clone();
        changed
            .conda_packages
            .insert("linux-x64".into(), BTreeMap::new());
        assert!(!is_current(&changed, &tools, &platforms, true).unwrap());
    }

    #[tokio::test]
    async fn platform_recorded_as_unsupported_is_current() {
        crate::backend::load_tools().await.unwrap();
        let tools = vec![tool()];
        let mut platforms = vec![
            Platform::parse("linux-x64").unwrap(),
            Platform::parse("macos-arm64").unwrap(),
        ];
        let mut old = previous();
        old.tools_for_mut("fixture").unwrap()[0]
            .unsupported_platforms
            .insert("linux-arm64".into());
        // A listed platform outside the requested scope must still be pruned.
        assert!(!is_current(&old, &tools, &platforms, true).unwrap());
        platforms.push(Platform::parse("linux-arm64").unwrap());
        assert!(is_current(&old, &tools, &platforms, true).unwrap());
        // A platform that is neither locked nor listed is not current.
        platforms.push(Platform::parse("windows-x64").unwrap());
        assert!(!is_current(&old, &tools, &platforms, true).unwrap());
    }

    #[tokio::test]
    async fn current_check_requires_complete_artifacts_and_valid_provenance() {
        crate::backend::load_tools().await.unwrap();
        let platforms = vec![
            Platform::parse("linux-x64").unwrap(),
            Platform::parse("macos-arm64").unwrap(),
        ];
        let tools = vec![tool()];
        let old = previous();
        let mut changed = old.clone();
        changed.tools_for_mut("fixture").unwrap()[0]
            .platforms
            .get_mut("linux-x64")
            .unwrap()
            .checksum = None;
        assert!(!is_current(&changed, &tools, &platforms, true).unwrap());
        let mut changed = old.clone();
        changed.tools_for_mut("fixture").unwrap()[0]
            .platforms
            .get_mut("linux-x64")
            .unwrap()
            .url = None;
        assert!(!is_current(&changed, &tools, &platforms, true).unwrap());
        let mut changed = old.clone();
        changed.tools_for_mut("fixture").unwrap()[0]
            .platforms
            .get_mut("linux-x64")
            .unwrap()
            .signer = Some("signer".into());
        assert!(!is_current(&changed, &tools, &platforms, true).unwrap());
        let mut changed = old.clone();
        changed.tools_for_mut("fixture").unwrap()[0]
            .platforms
            .get_mut("linux-x64")
            .unwrap()
            .additional_artifacts
            .push(ArtifactInfo {
                url: "https://example.invalid/extra".into(),
                ..Default::default()
            });
        assert!(!is_current(&changed, &tools, &platforms, true).unwrap());

        let ba = BackendArg::new("fixture".into(), Some("github:example/fixture".into()));
        let request = ToolRequest::new(Arc::new(ba.clone()), "1", ToolSource::Argument).unwrap();
        let tv = ToolVersion::new(request, "1.0".into());
        let entry = &mut changed.tools_for_mut("fixture").unwrap()[0];
        entry.backend = Some(ba.stored_full());
        let artifact = &mut entry
            .platforms
            .get_mut("linux-x64")
            .unwrap()
            .additional_artifacts[0];
        artifact.checksum = Some("sha256:unchanged".into());
        artifact.provenance = Some(ProvenanceType::Minisign);
        let error = is_current(&changed, &[(ba, tv)], &platforms, true).unwrap_err();
        assert!(error.to_string().contains("unexpected provenance type"));
    }

    #[tokio::test]
    async fn filtered_platform_carries_other_platform_forward() {
        crate::backend::load_tools().await.unwrap();
        let old = previous();
        let generated = generate(
            &old,
            &[tool()],
            &[Platform::parse("linux-x64").unwrap()],
            Retained::none(),
            PlatformSelection::Explicit(BTreeSet::new()),
            2,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(old.tools, generated.tools);
    }

    #[tokio::test]
    async fn explicit_generation_drops_rows_for_os_excluded_platforms() {
        crate::backend::load_tools().await.unwrap();
        let ba = BackendArg::new("fixture".into(), Some("http:fixture".into()));
        let mut options = ToolVersionOptions::default();
        options.core.os = Some(vec!["linux".into()]);
        let request =
            ToolRequest::new_with_options(Arc::new(ba.clone()), "1", options, ToolSource::Argument)
                .unwrap();
        let tools = vec![(ba, ToolVersion::new(request, "1.0".into()))];
        let platforms = [
            Platform::parse("linux-x64").unwrap(),
            Platform::parse("macos-arm64").unwrap(),
        ];
        let generated = generate(
            &previous(),
            &tools,
            &platforms,
            Retained::none(),
            PlatformSelection::Explicit(BTreeSet::new()),
            2,
            &[],
        )
        .await
        .unwrap();
        let platforms = &generated.tools_for("fixture").unwrap()[0].platforms;
        assert!(platforms.contains_key("linux-x64"));
        assert!(!platforms.contains_key("macos-arm64"));
    }

    fn fixture_with_os(os: &str) -> Vec<Tool> {
        let ba = BackendArg::new("fixture".into(), Some("http:fixture".into()));
        let mut options = ToolVersionOptions::default();
        options.core.os = Some(vec![os.into()]);
        let request =
            ToolRequest::new_with_options(Arc::new(ba.clone()), "1", options, ToolSource::Argument)
                .unwrap();
        vec![(ba, ToolVersion::new(request, "1.0".into()))]
    }

    /// A request excluded from every target platform has no options to read there, so an
    /// invalid `libc` on it neither fails `mise lock` nor names an entry to keep out: the
    /// old rows it would have matched are restored rather than dropped.
    #[tokio::test]
    async fn os_exclusions_with_options_mise_cannot_read_keep_the_old_rows() {
        crate::backend::load_tools().await.unwrap();
        let platforms = [
            Platform::parse("linux-x64").unwrap(),
            Platform::parse("macos-arm64").unwrap(),
        ];
        let ba = BackendArg::new("tool".into(), Some("github:jdx/tool".into()));
        let mut options = ToolVersionOptions::default();
        options.core.os = Some(vec!["windows".into()]);
        options
            .insert_option("libc".into(), toml::Value::String("glibc2".into()))
            .unwrap();
        let request =
            ToolRequest::new_with_options(Arc::new(ba.clone()), "1", options, ToolSource::Argument)
                .unwrap();
        let tv = ToolVersion::new(request, "1.0.0".into());
        let target = PlatformTarget::new(platforms[0].clone());
        assert!(
            tv.backend()
                .unwrap()
                .lockfile_options(&tv.request, &target)
                .is_err()
        );
        let tools = vec![(ba, tv)];
        let excluded = os_excluded_platforms(&tools, &platforms);
        assert_eq!(excluded.iter().count(), 0);

        let mut previous = Lockfile::default();
        previous.set_platform_info(
            "tool",
            "1.0.0",
            Some("github:jdx/tool"),
            &BTreeMap::new(),
            "linux-x64",
            PlatformInfo {
                checksum: Some("sha256:unchanged".into()),
                ..Default::default()
            },
        );
        let mut restored = Lockfile::default();
        restored.restore_missing_versions(&previous, "tool", &excluded);
        assert!(
            restored.tools_for("tool").unwrap()[0]
                .platforms
                .contains_key("linux-x64")
        );
    }

    /// Safe mode skipped a task file, so `mise lock` restores what generation dropped. A
    /// platform the `os` option now excludes was dropped on purpose and stays dropped.
    #[tokio::test]
    async fn restoring_for_a_skipped_task_file_keeps_os_excluded_platforms_out() {
        crate::backend::load_tools().await.unwrap();
        let platforms = [
            Platform::parse("linux-x64").unwrap(),
            Platform::parse("macos-arm64").unwrap(),
        ];
        let tools = fixture_with_os("linux");
        let generated = generate(
            &previous(),
            &tools,
            &platforms,
            Retained::none(),
            PlatformSelection::Default,
            2,
            &[],
        )
        .await
        .unwrap();
        let excluded = os_excluded_platforms(&tools, &platforms);
        assert_eq!(
            excluded
                .iter()
                .map(|record| (record.backend.as_str(), record.platform.as_str()))
                .collect::<Vec<_>>(),
            [("http:fixture", "macos-arm64")]
        );
        let mut restored = generated.clone();
        restored.restore_missing_versions(&previous(), "fixture", &excluded);
        let entries = restored.tools_for("fixture").unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].platforms.contains_key("linux-x64"));
        assert!(!entries[0].platforms.contains_key("macos-arm64"));
        // A platform nothing excludes is still restored.
        let mut restored = generated;
        restored.restore_missing_versions(&previous(), "fixture", &ExcludedPlatforms::new());
        assert!(
            restored.tools_for("fixture").unwrap()[0]
                .platforms
                .contains_key("macos-arm64")
        );

        // The exclusion is the visible request's entry. A skipped task's pin of the same
        // version with other options, or from another backend, keeps its row.
        let mut with_variants = previous();
        for (backend, options) in [
            (
                "http:fixture",
                BTreeMap::from([("bin".to_string(), "other".to_string())]),
            ),
            (
                "http:elsewhere",
                BTreeMap::from([("bin".to_string(), "x".to_string())]),
            ),
        ] {
            with_variants.set_platform_info(
                "fixture",
                "1.0",
                Some(backend),
                &options,
                "macos-arm64",
                PlatformInfo {
                    checksum: Some("sha256:variant".into()),
                    ..Default::default()
                },
            );
        }
        let mut restored = generate(
            &with_variants,
            &tools,
            &platforms,
            Retained::none(),
            PlatformSelection::Default,
            2,
            &[],
        )
        .await
        .unwrap();
        restored.restore_missing_versions(&with_variants, "fixture", &excluded);
        let entries = restored.tools_for("fixture").unwrap();
        assert_eq!(entries.len(), 3, "{entries:?}");
        for entry in entries {
            assert_eq!(
                entry.platforms.contains_key("macos-arm64"),
                !entry.options.is_empty(),
                "{entry:?}"
            );
        }

        // Excluded from every target, the tool has no entry, and gets none back.
        let tools = fixture_with_os("windows");
        let mut generated = generate(
            &previous(),
            &tools,
            &platforms,
            Retained::none(),
            PlatformSelection::Default,
            2,
            &[],
        )
        .await
        .unwrap();
        assert!(generated.tools_for("fixture").is_none());
        let excluded = os_excluded_platforms(&tools, &platforms);
        generated.restore_missing_versions(&previous(), "fixture", &excluded);
        assert!(generated.tools_for("fixture").is_none());

        // A legacy entry records no backend, so it is matched on tool, version and options:
        // its excluded rows stay out too, but a legacy pin of the version with other options,
        // which a skipped task may make, keeps them.
        let mut legacy = Lockfile::default();
        let other = BTreeMap::from([("bin".to_string(), "other".to_string())]);
        for options in [BTreeMap::new(), other.clone()] {
            for platform in ["linux-x64", "macos-arm64"] {
                legacy.set_platform_info(
                    "fixture",
                    "1.0",
                    None,
                    &options,
                    platform,
                    PlatformInfo {
                        checksum: Some("sha256:legacy".into()),
                        ..Default::default()
                    },
                );
            }
        }
        assert!(
            legacy
                .tools_for("fixture")
                .unwrap()
                .iter()
                .all(|entry| entry.backend.is_none())
        );
        let mut restored = generated.clone();
        restored.restore_missing_versions(&legacy, "fixture", &excluded);
        let entries = restored.tools_for("fixture").unwrap();
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].options, other);
        assert_eq!(entries[0].platforms.len(), 2, "{entries:?}");

        // While a task file is skipped, a legacy entry with no options may be a skipped
        // task's, so the exclusion keeps out none of its rows.
        let mut excluded = excluded;
        excluded.set_task_file_skipped(true);
        generated.restore_missing_versions(&legacy, "fixture", &excluded);
        let entries = generated.tools_for("fixture").unwrap();
        assert_eq!(entries.len(), 2, "{entries:?}");
        assert!(
            entries.iter().all(|entry| entry.platforms.len() == 2),
            "{entries:?}"
        );
    }

    /// A tool configured with URL credentials is selected under its
    /// credential-free lockfile key, so neither a partial run nor explicit
    /// platforms keep its old entry as untouched next to the new one.
    #[tokio::test]
    async fn refreshing_a_rolling_version_keeps_its_other_option_variants() {
        use confique::Layer;
        let _settings = crate::test::SettingsGuard::lock();
        crate::backend::load_tools().await.unwrap();
        let ba = BackendArg::new("rust".into(), Some("core:rust".into()));
        let request = ToolRequest::new_with_options(
            Arc::new(ba.clone()),
            "nightly",
            ToolVersionOptions::default(),
            ToolSource::Argument,
        )
        .unwrap();
        let tv = ToolVersion::new(request, "nightly".into());
        let backend = tv.backend().unwrap();
        let config = Config::get().await.unwrap();
        let cache = backend.remote_version_cache_context(&config).await.unwrap();
        let cache = backend.get_remote_version_cache_with_context(cache.as_deref());
        cache
            .lock()
            .await
            .write(&vec![crate::backend::VersionInfo {
                version: "nightly".into(),
                rolling: true,
                ..Default::default()
            }])
            .unwrap();
        let mut partial = crate::config::settings::SettingsPartial::empty();
        partial.offline = Some(true);
        Settings::reset(Some(partial));

        let variant = BTreeMap::from([("components".to_string(), "rust-src".to_string())]);
        let mut previous = Lockfile::default();
        for options in [&BTreeMap::new(), &variant] {
            previous.set_platform_info(
                "rust",
                "nightly",
                Some(&ba.stored_full()),
                options,
                "linux-x64",
                PlatformInfo {
                    url: Some("https://example.invalid/nightly".into()),
                    ..Default::default()
                },
            );
        }
        let retained = Retained {
            refresh_rolling: true,
            config: Some(&config),
            ..Retained::none()
        };
        let pins = without_moved_rolling_versions(
            &previous,
            &[(ba, tv)],
            &[Platform::parse("linux-x64").unwrap()],
            &retained,
            &[],
        )
        .await;
        cache.lock().await.clear().unwrap();
        Settings::reset(None);
        let pinned = pins.unwrap().tools["rust"]
            .iter()
            .map(|entry| (entry.options.clone(), entry.platforms.len()))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(pinned, BTreeMap::from([(BTreeMap::new(), 0), (variant, 1)]));
    }

    #[tokio::test]
    async fn options_of_a_tool_for_another_os_are_not_read() {
        crate::backend::load_tools().await.unwrap();
        let ba = BackendArg::new(
            "windows-only".into(),
            Some("github:example/windows-only".into()),
        );
        let mut options = ToolVersionOptions {
            core: mise_config::tools::CoreToolOptions {
                os: Some(vec!["windows".into()]),
                ..Default::default()
            },
            ..Default::default()
        };
        options.opts.insert("libc".into(), "glibc2".into());
        let request =
            ToolRequest::new_with_options(Arc::new(ba.clone()), "1", options, ToolSource::Argument)
                .unwrap();
        let tools = [(ba, ToolVersion::new(request, "1".into()))];
        let previous = Lockfile::default();
        for (platform, readable) in [("linux-x64", true), ("windows-x64", false)] {
            let pins = without_moved_rolling_versions(
                &previous,
                &tools,
                &[Platform::parse(platform).unwrap()],
                &Retained::none(),
                &[],
            )
            .await;
            assert_eq!(pins.is_ok(), readable, "{platform}");
        }
    }

    #[tokio::test]
    async fn a_credentialed_tool_is_selected_by_its_lockfile_key() {
        crate::backend::load_tools().await.unwrap();
        let raw = "http:https://ci:t0ken@example.invalid/fixture";
        let clean = "http:https://example.invalid/fixture";
        let ba = BackendArg::new(raw.into(), Some(raw.into()));
        let request = ToolRequest::new_with_options(
            Arc::new(ba.clone()),
            "1",
            ToolVersionOptions::default(),
            ToolSource::Argument,
        )
        .unwrap();
        let tool = (ba, ToolVersion::new(request, "1.0".into()));
        let mut old = Lockfile::default();
        for platform in ["linux-x64", "macos-arm64"] {
            old.set_platform_info(
                clean,
                "1.0",
                Some(clean),
                &BTreeMap::new(),
                platform,
                PlatformInfo {
                    url: Some("https://example.invalid/never-download".into()),
                    checksum: Some("sha256:unchanged".into()),
                    provenance_verified: Some(false),
                    ..Default::default()
                },
            );
        }
        let linux = [Platform::parse("linux-x64").unwrap()];
        for (retain, selection) in [
            (true, PlatformSelection::Default),
            (false, PlatformSelection::Explicit(BTreeSet::new())),
        ] {
            let generated = generate(
                &old,
                std::slice::from_ref(&tool),
                &linux,
                Retained {
                    unselected: retain,
                    withheld: &BTreeSet::new(),
                    task_file_skipped: false,
                    lockfile_version: None,
                    config: None,
                    after_install: false,
                    recheck: false,
                    use_absence_notes: false,
                    not_known: None,
                    refresh_rolling: false,
                },
                selection,
                1,
                &[],
            )
            .await
            .unwrap();
            assert_eq!(generated.tools.keys().collect::<Vec<_>>(), [clean]);
            assert_eq!(generated.tools[clean].len(), 1, "{:?}", generated.tools);
            // A selected tool is rebuilt for the targeted platforms; only an
            // explicit platform selection carries the others forward.
            let platforms = generated.tools[clean][0]
                .platforms
                .keys()
                .cloned()
                .collect::<Vec<_>>();
            let expected: &[&str] = if retain {
                &["linux-x64"]
            } else {
                &["linux-x64", "macos-arm64"]
            };
            assert_eq!(platforms, expected, "retain={retain}");
        }
    }

    #[tokio::test]
    async fn fresh_generation_drops_obsolete_tools_but_filter_keeps_them() {
        crate::backend::load_tools().await.unwrap();
        let old = previous();
        let empty = generate(
            &old,
            &[],
            &[],
            Retained::none(),
            PlatformSelection::Default,
            1,
            &[],
        )
        .await
        .unwrap();
        assert!(empty.tools.is_empty());
        let retained = generate(
            &old,
            &[],
            &[],
            Retained::unselected(),
            PlatformSelection::Default,
            1,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(old.tools, retained.tools);
    }

    #[tokio::test]
    async fn retaining_unselected_tools_carries_graphs_but_refreshes_selected_tools() {
        crate::backend::load_tools().await.unwrap();
        let mut old = previous();
        let mut retained = old.tools["fixture"][0].clone();
        retained.aube = Some(super::super::GraphRef::Sidecar {
            dir: PathBuf::from(".mise/locks/npm-retained/1.0.0"),
            base: PathBuf::new(),
            digest: "sha256:recorded".into(),
            cell: std::sync::OnceLock::new(),
        });
        old.tools
            .insert("npm:retained".into(), vec![retained.clone()]);
        let current = old.clone();
        let mut stale_option = old.tools["fixture"][0].clone();
        stale_option
            .options
            .insert("obsolete".into(), "true".into());
        old.tools_for_mut("fixture").unwrap().push(stale_option);
        let platforms = vec![
            Platform::parse("linux-x64").unwrap(),
            Platform::parse("macos-arm64").unwrap(),
        ];

        assert!(!is_current(&current, &[tool()], &platforms, true).unwrap());
        assert!(is_current(&current, &[tool()], &platforms, false).unwrap());

        let generated = generate(
            &old,
            &[tool()],
            &platforms,
            Retained::unselected(),
            PlatformSelection::Default,
            2,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(generated.tools["npm:retained"], vec![retained]);
        assert_eq!(generated.tools["fixture"].len(), 1);
        assert!(generated.tools["fixture"][0].options.is_empty());
    }

    #[test]
    fn legacy_bits_only_follow_unchanged_artifacts() {
        let old = PlatformInfo {
            url: Some("one".into()),
            checksum: Some("sha256:one".into()),
            provenance_verified: Some(false),
            ..Default::default()
        };
        let mut same = PlatformInfo {
            provenance_verified: None,
            ..old.clone()
        };
        preserve_legacy_metadata(&old, &mut same);
        assert_eq!(same.provenance_verified, Some(false));
        let mut changed = PlatformInfo {
            checksum: Some("sha256:two".into()),
            provenance_verified: None,
            ..old.clone()
        };
        preserve_legacy_metadata(&old, &mut changed);
        assert_eq!(changed.provenance_verified, None);
    }

    const ARTIFACT_MD5: &str = "8e5b948a454515dbabfc7eb718daa52f";
    const ARTIFACT_SHA256: &str =
        "c7c5c1d70c5dec4416ab6158afd0b223ef40c29b1dc1f97ed9428b94d4cadb1c";

    /// An entry pinned by md5 with a login does not keep the md5 pin (which
    /// [`can_reuse`] refused so it would be replaced). The artifacts are
    /// downloaded from the URLs with the login, checked against the md5, and
    /// pinned by sha256 under the URLs without the login.
    #[tokio::test]
    async fn md5_pins_recorded_with_a_login_are_replaced_from_the_login_url() {
        let (_, tv) = tool();
        let mut server = mockito::Server::new_async().await;
        let mocks = [
            server
                .mock("GET", "/tool.tar.gz")
                .match_header("authorization", "Basic Y2k6dG9rZW4=")
                .with_body("artifact")
                .create_async()
                .await,
            server
                .mock("GET", "/tool.tar.gz.sig")
                .match_header("authorization", "Basic Y2k6dG9rZW4=")
                .with_body("artifact")
                .create_async()
                .await,
        ];
        let tarball = format!("{}/tool.tar.gz", server.url());
        let sig = format!("{tarball}.sig");
        let with_login = |url: &str| url.replace("http://", "http://ci:token@");
        let md5 = format!("md5:{ARTIFACT_MD5}");
        let entry = |url: &str, sig: &str, checksum: Option<&str>| PlatformInfo {
            url: Some(url.into()),
            checksum: checksum.map(str::to_owned),
            additional_artifacts: vec![crate::lockfile::ArtifactInfo {
                url: sig.into(),
                checksum: checksum.map(str::to_owned),
                ..Default::default()
            }],
            ..Default::default()
        };
        let old = entry(&with_login(&tarball), &with_login(&sig), Some(&md5));

        // The weak pin is not carried.
        let mut new = entry(&tarball, &sig, None);
        keep_pins_recorded_with_a_login(&old, &mut new);
        assert_eq!(new.checksum, None);
        assert_eq!(new.additional_artifacts[0].checksum, None);

        upgrade_weak_pins_recorded_with_a_login(&tv.request, &old, &mut new)
            .await
            .unwrap();
        keep_pins_recorded_with_a_login(&old, &mut new);
        complete_artifact_checksums(&tv.request, &mut new)
            .await
            .unwrap();
        for mock in mocks {
            mock.assert_async().await;
        }
        let sha256 = format!("sha256:{ARTIFACT_SHA256}");
        assert_eq!(new.checksum.as_deref(), Some(sha256.as_str()));
        assert_eq!(
            new.additional_artifacts[0].checksum.as_deref(),
            Some(sha256.as_str())
        );
        assert_eq!(new.url.as_deref(), Some(tarball.as_str()));
        assert_eq!(new.additional_artifacts[0].url, sig);

        // Bytes that do not match the old pin are refused.
        let tampered = entry(
            &with_login(&tarball),
            &with_login(&sig),
            Some("md5:00000000000000000000000000000000"),
        );
        let mut new = entry(&tarball, &sig, None);
        assert!(
            upgrade_weak_pins_recorded_with_a_login(&tv.request, &tampered, &mut new)
                .await
                .is_err()
        );
    }

    /// A private forge asset whose login is only in `url_api` is checked
    /// against its old pin once, through the login. The check of replaced weak
    /// pins that follows would download the API URL without the login, which
    /// the forge refuses.
    #[tokio::test]
    async fn a_weak_pin_checked_through_the_api_login_is_not_checked_again() {
        let (_, tv) = tool();
        let mut server = mockito::Server::new_async().await;
        // Unique paths: downloads are cached per invocation, and mockito
        // reuses ports across tests.
        let browser = server
            .mock("HEAD", "/api-login/browser.tar.gz")
            .with_status(404)
            .expect_at_least(1)
            .create_async()
            .await;
        let with_login = server
            .mock("GET", "/api-login/asset.tar.gz")
            .match_header("authorization", "Basic Y2k6dG9rZW4=")
            .with_body("artifact")
            .expect(1)
            .create_async()
            .await;
        let without_login = server
            .mock("GET", "/api-login/asset.tar.gz")
            .match_header("authorization", mockito::Matcher::Missing)
            .with_status(401)
            .expect(0)
            .create_async()
            .await;
        let url = format!("{}/api-login/browser.tar.gz", server.url());
        let api = format!("{}/api-login/asset.tar.gz", server.url());
        let old = PlatformInfo {
            url: Some(url.clone()),
            url_api: Some(api.replace("http://", "http://ci:token@")),
            checksum: Some(format!("md5:{ARTIFACT_MD5}")),
            ..Default::default()
        };
        let mut new = PlatformInfo {
            url: Some(url.clone()),
            url_api: Some(api.clone()),
            ..Default::default()
        };

        let verified = upgrade_weak_pins_recorded_with_a_login(&tv.request, &old, &mut new)
            .await
            .unwrap();
        assert_eq!(
            verified,
            vec![CheckedPin {
                artifact: None,
                pin: format!("md5:{ARTIFACT_MD5}"),
            }]
        );
        let sha256 = format!("sha256:{ARTIFACT_SHA256}");
        assert_eq!(new.checksum.as_deref(), Some(sha256.as_str()));
        complete_artifact_checksums(&tv.request, &mut new)
            .await
            .unwrap();
        check_replaced_weak_pins(&tv.request, &old, &new, &verified)
            .await
            .unwrap();
        assert_eq!(new.url_api.as_deref(), Some(api.as_str()));
        browser.assert_async().await;
        with_login.assert_async().await;
        without_login.assert_async().await;
    }

    /// An artifact whose resolved checksum is an md5 is hashed through the URL
    /// with the login, before the lockfile drops it: the md5 is checked and
    /// replaced by the sha256, which `mise lock` then has no need to download.
    #[tokio::test]
    async fn weak_checksum_is_replaced_from_the_login_url() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/weak-checksum-login.tar.gz")
            .match_header("authorization", "Basic Y2k6dG9rZW4=")
            .with_body("artifact")
            .create_async()
            .await;
        // A path no other test serves: the invocation download cache is keyed by
        // URL, and mockito hands the same ports to later tests.
        let url = format!("{}/weak-checksum-login.tar.gz", server.url())
            .replace("http://", "http://ci:token@");
        let mut checksum = Some(format!("md5:{ARTIFACT_MD5}"));
        download_for_strong_checksum(&url, None, &mut checksum)
            .await
            .unwrap();
        assert_eq!(checksum, Some(format!("sha256:{ARTIFACT_SHA256}")));

        let mut checksum = Some("md5:00000000000000000000000000000000".to_string());
        assert!(
            download_for_strong_checksum(&url, None, &mut checksum)
                .await
                .is_err()
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn weak_checksum_download_sends_the_configured_headers() {
        let mut server = mockito::Server::new_async().await;
        let with_headers = server
            .mock("GET", "/weak-checksum-headers.tar.gz")
            .match_header("authorization", "Basic Y2k6dG9rZW4=")
            .match_header("x-mirror-token", "s3cret")
            .with_body("artifact")
            .expect(1)
            .create_async()
            .await;
        let url = format!("{}/weak-checksum-headers.tar.gz", server.url())
            .replace("http://", "http://ci:token@");
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("x-mirror-token", "s3cret".parse().unwrap());
        let mut checksum = Some(format!("md5:{ARTIFACT_MD5}"));
        download_for_strong_checksum(&url, Some(&DownloadHeaders::Client(headers)), &mut checksum)
            .await
            .unwrap();
        assert_eq!(checksum, Some(format!("sha256:{ARTIFACT_SHA256}")));
        with_headers.assert_async().await;
    }

    /// An http backend's headers are sent as its install sends them, through
    /// mise's HTTP client: a redirect to another origin gets the headers that
    /// `headers_forward` lets through, and not the login of the configured URL.
    #[tokio::test]
    async fn configured_headers_follow_a_redirect_as_the_install_sends_them() {
        let (_, tv) = tool();
        let mut origin = mockito::Server::new_async().await;
        let mut storage = mockito::Server::new_async().await;
        // Paths no other test serves: downloads are cached per invocation.
        let redirect = origin
            .mock("GET", "/forwarded-headers.tar.gz")
            .match_header("authorization", "Basic Y2k6dG9rZW4=")
            .match_header("x-mirror-token", "s3cret")
            .with_status(302)
            .with_header(
                "location",
                &format!("{}/forwarded-headers-storage.tar.gz", storage.url()),
            )
            .expect(1)
            .create_async()
            .await;
        let stored = storage
            .mock("GET", "/forwarded-headers-storage.tar.gz")
            .match_header("authorization", mockito::Matcher::Missing)
            .match_header("x-mirror-token", "s3cret")
            .with_body("artifact")
            .expect(1)
            .create_async()
            .await;
        let url = format!("{}/forwarded-headers.tar.gz", origin.url());
        let name = reqwest::header::HeaderName::from_static("x-mirror-token");
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(name.clone(), "s3cret".parse().unwrap());
        let host = reqwest::Url::parse(&storage.url())
            .unwrap()
            .host_str()
            .unwrap()
            .to_string();
        let (rule, hosts) = mise_util::http::forward_rule_header(&name, &[host]).unwrap();
        headers.insert(rule, hosts);
        let mut info = PlatformInfo {
            url: Some(url.clone()),
            download_url: crate::lockfile::LoginUrl::of(
                &url.replace("http://", "http://ci:token@"),
            ),
            download_headers: Some(DownloadHeaders::Client(headers)),
            ..Default::default()
        };
        complete_artifact_checksums(&tv.request, &mut info)
            .await
            .unwrap();
        assert_eq!(info.checksum, Some(format!("sha256:{ARTIFACT_SHA256}")));
        redirect.assert_async().await;
        stored.assert_async().await;
    }

    #[tokio::test]
    async fn a_replaced_weak_pin_is_checked_through_the_login_of_the_configured_url() {
        let (_, tv) = tool();
        let mut server = mockito::Server::new_async().await;
        let with_login = server
            .mock("GET", "/replaced-pin-login.tar.gz")
            .match_header("authorization", "Basic Y2k6dG9rZW4=")
            .with_body("artifact")
            .expect_at_least(1)
            .create_async()
            .await;
        let without_login = server
            .mock("GET", "/replaced-pin-login.tar.gz")
            .match_header("authorization", mockito::Matcher::Missing)
            .with_status(401)
            .expect(0)
            .create_async()
            .await;
        // A path no other test serves: downloads are cached per invocation.
        let url = format!("{}/replaced-pin-login.tar.gz", server.url());
        let login_url = url.replace("http://", "http://ci:token@");
        let entry = |checksum: &str| PlatformInfo {
            url: Some(url.clone()),
            checksum: Some(checksum.into()),
            ..Default::default()
        };
        let refreshed = PlatformInfo {
            download_url: crate::lockfile::LoginUrl::of(&login_url),
            ..entry(&format!("sha256:{ARTIFACT_SHA256}"))
        };
        assert!(!format!("{refreshed:?}").contains("token"), "{refreshed:?}");

        check_replaced_weak_pins(
            &tv.request,
            &entry(&format!("md5:{ARTIFACT_MD5}")),
            &refreshed,
            &[],
        )
        .await
        .unwrap();
        let err = check_replaced_weak_pins(
            &tv.request,
            &entry("md5:00000000000000000000000000000000"),
            &refreshed,
            &[],
        )
        .await
        .unwrap_err();
        let err = format!("{err:#}");
        assert!(
            err.contains("does not match the checksum mise.lock pinned it by"),
            "{err}"
        );
        assert!(!err.contains("token"), "{err}");
        with_login.assert_async().await;
        without_login.assert_async().await;
    }

    /// A forge entry recorded with no login and an md5 pin, refreshed through
    /// an API URL that holds the configured login: the old pin is checked
    /// through that login, for the main artifact and an additional one, since
    /// the recorded API URL leaves it out and a private API refuses it.
    #[tokio::test]
    async fn a_replaced_weak_pin_is_checked_through_the_login_of_the_configured_api_url() {
        let (_, tv) = tool();
        let mut server = mockito::Server::new_async().await;
        let mut mocks = Vec::new();
        for name in ["api-login-main", "api-login-extra"] {
            // The browser URL answers with a sign-in page, so the API URL is used.
            mocks.push(
                server
                    .mock("HEAD", format!("/download/{name}.tar.gz").as_str())
                    .with_header("content-type", "text/html")
                    .create_async()
                    .await,
            );
            mocks.push(
                server
                    .mock("GET", format!("/api/assets/{name}").as_str())
                    .match_header("authorization", "Basic Y2k6dG9rZW4=")
                    .with_body("artifact")
                    .expect_at_least(1)
                    .create_async()
                    .await,
            );
            mocks.push(
                server
                    .mock("GET", format!("/api/assets/{name}").as_str())
                    .match_header("authorization", mockito::Matcher::Missing)
                    .with_status(401)
                    .expect(0)
                    .create_async()
                    .await,
            );
        }
        let urls = |name: &str| {
            (
                format!("{}/download/{name}.tar.gz", server.url()),
                format!("{}/api/assets/{name}", server.url()),
            )
        };
        let login =
            |url: &str| crate::lockfile::LoginUrl::of(&url.replace("http://", "http://ci:token@"));
        let (main_url, main_api) = urls("api-login-main");
        let (extra_url, extra_api) = urls("api-login-extra");
        let md5 = format!("md5:{ARTIFACT_MD5}");
        let sha256 = format!("sha256:{ARTIFACT_SHA256}");
        let old = PlatformInfo {
            url: Some(main_url.clone()),
            url_api: Some(main_api.clone()),
            checksum: Some(md5.clone()),
            additional_artifacts: vec![crate::lockfile::ArtifactInfo {
                url: extra_url.clone(),
                url_api: Some(extra_api.clone()),
                checksum: Some(md5.clone()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let refreshed = PlatformInfo {
            checksum: Some(sha256.clone()),
            download_url_api: login(&main_api),
            additional_artifacts: vec![crate::lockfile::ArtifactInfo {
                url: extra_url.clone(),
                url_api: Some(extra_api.clone()),
                checksum: Some(sha256.clone()),
                download_url_api: login(&extra_api),
                ..Default::default()
            }],
            ..old.clone()
        };
        assert!(!format!("{refreshed:?}").contains("token"), "{refreshed:?}");
        let written = toml::to_string(&refreshed).unwrap();
        assert!(!written.contains("token"), "{written}");

        check_replaced_weak_pins(&tv.request, &old, &refreshed, &[])
            .await
            .unwrap();
        for mock in mocks.iter().skip(1).step_by(3) {
            mock.assert_async().await;
        }
        for mock in mocks.iter().skip(2).step_by(3) {
            mock.assert_async().await;
        }
    }

    /// A forge on a custom API installs from the API URL, so its entry names
    /// that URL as both download URLs. The replaced weak pin is then checked
    /// against the API attachment, which the install and `lock_urls_of` hash,
    /// even when the browser URL serves other bytes with no sign-in page.
    #[tokio::test]
    async fn a_replaced_weak_pin_on_a_custom_api_is_checked_against_the_api_attachment() {
        let (_, tv) = tool();
        let mut server = mockito::Server::new_async().await;
        let mut browser = Vec::new();
        let mut api = Vec::new();
        for name in ["custom-main", "custom-extra"] {
            let path = format!("/download/{name}.tar.gz");
            browser.push(
                server
                    .mock("HEAD", path.as_str())
                    .with_header("content-type", "application/octet-stream")
                    .expect(0)
                    .create_async()
                    .await,
            );
            browser.push(
                server
                    .mock("GET", path.as_str())
                    .with_body("other bytes")
                    .expect(0)
                    .create_async()
                    .await,
            );
            api.push(
                server
                    .mock("GET", format!("/api/v1/assets/{name}").as_str())
                    .match_header("authorization", "token secret")
                    .with_body("artifact")
                    .create_async()
                    .await,
            );
        }
        let urls = |name: &str| {
            (
                format!("{}/download/{name}.tar.gz", server.url()),
                format!("{}/api/v1/assets/{name}", server.url()),
            )
        };
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("authorization", "token secret".parse().unwrap());
        let headers = Some(DownloadHeaders::Client(headers));
        let install_url = |url: &str| Some(crate::lockfile::LoginUrl::new(url));
        let (main_url, main_api) = urls("custom-main");
        let (extra_url, extra_api) = urls("custom-extra");
        let md5 = format!("md5:{ARTIFACT_MD5}");
        let sha256 = format!("sha256:{ARTIFACT_SHA256}");
        let old = PlatformInfo {
            url: Some(main_url.clone()),
            url_api: Some(main_api.clone()),
            checksum: Some(md5.clone()),
            additional_artifacts: vec![crate::lockfile::ArtifactInfo {
                url: extra_url.clone(),
                url_api: Some(extra_api.clone()),
                checksum: Some(md5.clone()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let refreshed = PlatformInfo {
            checksum: Some(sha256.clone()),
            download_url: install_url(&main_api),
            download_url_api: install_url(&main_api),
            download_headers: headers.clone(),
            additional_artifacts: vec![crate::lockfile::ArtifactInfo {
                url: extra_url,
                url_api: Some(extra_api.clone()),
                checksum: Some(sha256),
                download_url: install_url(&extra_api),
                download_url_api: install_url(&extra_api),
                download_headers: headers,
                ..Default::default()
            }],
            ..old.clone()
        };

        check_replaced_weak_pins(&tv.request, &old, &refreshed, &[])
            .await
            .unwrap();
        for mock in browser.iter().chain(&api) {
            mock.assert_async().await;
        }
    }

    /// An old entry of a forge on a custom API, recorded with a login, has its
    /// md5 pins checked against the API attachment the install downloads, not
    /// the browser URL, with the login and headers the install sends there.
    /// The logins the old entry recorded are not sent.
    #[tokio::test]
    async fn a_weak_pin_recorded_with_a_login_on_a_custom_api_is_checked_against_the_api() {
        let (_, tv) = tool();
        let mut server = mockito::Server::new_async().await;
        let mut mocks = Vec::new();
        for name in ["login-main", "login-extra"] {
            let path = format!("/download/{name}.tar.gz");
            mocks.push(
                server
                    .mock("HEAD", path.as_str())
                    .with_header("content-type", "application/octet-stream")
                    .expect(0)
                    .create_async()
                    .await,
            );
            mocks.push(
                server
                    .mock("GET", path.as_str())
                    .with_body("other bytes")
                    .expect(0)
                    .create_async()
                    .await,
            );
        }
        // "ci:old", the login the old entry recorded.
        mocks.push(
            server
                .mock("GET", mockito::Matcher::Regex("^/api/v1/assets/".into()))
                .match_header("authorization", "Basic Y2k6b2xk")
                .with_status(401)
                .expect(0)
                .create_async()
                .await,
        );
        // The main artifact's API URL holds the configured login, "ci:token".
        mocks.push(
            server
                .mock("GET", "/api/v1/assets/login-main")
                .match_header("authorization", "Basic Y2k6dG9rZW4=")
                .with_body("artifact")
                .expect(1)
                .create_async()
                .await,
        );
        // The extra one is downloaded with the configured token header.
        mocks.push(
            server
                .mock("GET", "/api/v1/assets/login-extra")
                .match_header("authorization", "token secret")
                .with_body("artifact")
                .expect(1)
                .create_async()
                .await,
        );
        let urls = |name: &str| {
            (
                format!("{}/download/{name}.tar.gz", server.url()),
                format!("{}/api/v1/assets/{name}", server.url()),
            )
        };
        let old_login = |url: &str| url.replace("http://", "http://ci:old@");
        let install_url = |url: &str| Some(crate::lockfile::LoginUrl::new(url));
        let (main_url, main_api) = urls("login-main");
        let (extra_url, extra_api) = urls("login-extra");
        let main_install = main_api.replace("http://", "http://ci:token@");
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("authorization", "token secret".parse().unwrap());
        let md5 = format!("md5:{ARTIFACT_MD5}");
        // The main artifact's old login is in its API URL, the extra one's in
        // its browser URL.
        let old = PlatformInfo {
            url: Some(main_url.clone()),
            url_api: Some(old_login(&main_api)),
            checksum: Some(md5.clone()),
            additional_artifacts: vec![crate::lockfile::ArtifactInfo {
                url: old_login(&extra_url),
                url_api: Some(extra_api.clone()),
                checksum: Some(md5.clone()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut new = PlatformInfo {
            url: Some(main_url),
            url_api: Some(main_api.clone()),
            download_url: install_url(&main_install),
            download_url_api: install_url(&main_install),
            additional_artifacts: vec![crate::lockfile::ArtifactInfo {
                url: extra_url,
                url_api: Some(extra_api.clone()),
                download_url: install_url(&extra_api),
                download_url_api: install_url(&extra_api),
                download_headers: Some(DownloadHeaders::Client(headers)),
                ..Default::default()
            }],
            ..Default::default()
        };

        let verified = upgrade_weak_pins_recorded_with_a_login(&tv.request, &old, &mut new)
            .await
            .unwrap();
        assert_eq!(verified.len(), 2);
        let sha256 = format!("sha256:{ARTIFACT_SHA256}");
        assert_eq!(new.checksum.as_deref(), Some(sha256.as_str()));
        assert_eq!(
            new.additional_artifacts[0].checksum.as_deref(),
            Some(sha256.as_str())
        );
        for mock in &mocks {
            mock.assert_async().await;
        }
    }

    /// An artifact the install downloads from its API URL alone is checked
    /// there, with the install's headers. Anything else is checked at the URLs
    /// the old entry recorded, and the headers reach only the server they were
    /// resolved for.
    #[test]
    fn old_pins_are_checked_where_the_install_downloads() {
        let install =
            crate::lockfile::LoginUrl::new("https://ci:token@forge.example/api/v1/assets/1");
        let browser = crate::lockfile::LoginUrl::new("https://forge.example/download/tool.tar.gz");
        assert_eq!(
            api_only_download_url(Some(&install), Some(&install)),
            Some(install.as_str())
        );
        assert_eq!(api_only_download_url(Some(&browser), Some(&install)), None);
        assert_eq!(api_only_download_url(None, Some(&install)), None);

        let headers = Some(DownloadHeaders::Client(reqwest::header::HeaderMap::new()));
        let old_url = "https://ci:old@forge.example/download/tool.tar.gz";
        let old_api = Some("https://forge.example/api/v1/assets/1");
        let api = install.as_str();
        assert_eq!(
            old_pin_download(
                (old_url, old_api),
                Some(api),
                (None, None),
                headers.as_ref()
            ),
            (api.to_owned(), Some(api.to_owned()), headers.as_ref())
        );
        let same_server = (Some(browser.as_str()), old_api);
        assert_eq!(
            old_pin_download((old_url, old_api), None, same_server, headers.as_ref()),
            (
                old_url.to_owned(),
                old_api.map(str::to_owned),
                headers.as_ref()
            )
        );
        let moved = (None, Some("https://api.forge.example/assets/1"));
        assert_eq!(
            old_pin_download((old_url, old_api), None, moved, headers.as_ref()),
            (old_url.to_owned(), old_api.map(str::to_owned), None)
        );
    }

    /// An additional artifact sends the headers its backend resolved it with,
    /// as the main one does, both when its md5 pin recorded with a login is
    /// replaced and when an artifact with no checksum is hashed.
    #[tokio::test]
    async fn additional_artifacts_send_their_download_headers() {
        let (_, tv) = tool();
        let mut server = mockito::Server::new_async().await;
        let upgraded = server
            .mock("GET", "/tool.tar.gz.sig")
            .match_header("private-token", "forge-token")
            .with_body("artifact")
            .create_async()
            .await;
        let completed = server
            .mock("GET", "/tool.tar.gz.pem")
            .match_header("private-token", "forge-token")
            .with_body("artifact")
            .create_async()
            .await;
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("private-token", "forge-token".parse().unwrap());
        let sig = format!("{}/tool.tar.gz.sig", server.url());
        let pem = format!("{}/tool.tar.gz.pem", server.url());
        let old = PlatformInfo {
            additional_artifacts: vec![crate::lockfile::ArtifactInfo {
                url: sig.replace("http://", "http://ci:token@"),
                checksum: Some(format!("md5:{ARTIFACT_MD5}")),
                ..Default::default()
            }],
            ..Default::default()
        };
        let artifact = |url: &str| crate::lockfile::ArtifactInfo {
            url: url.into(),
            download_headers: Some(DownloadHeaders::Client(headers.clone())),
            ..Default::default()
        };
        let mut new = PlatformInfo {
            additional_artifacts: vec![artifact(&sig), artifact(&pem)],
            ..Default::default()
        };
        upgrade_weak_pins_recorded_with_a_login(&tv.request, &old, &mut new)
            .await
            .unwrap();
        complete_artifact_checksums(&tv.request, &mut new)
            .await
            .unwrap();
        upgraded.assert_async().await;
        completed.assert_async().await;
        let sha256 = format!("sha256:{ARTIFACT_SHA256}");
        for artifact in &new.additional_artifacts {
            assert_eq!(artifact.checksum.as_deref(), Some(sha256.as_str()));
        }
        // The headers are never persisted.
        let written = toml::to_string(&new).unwrap();
        assert!(!written.contains("forge-token"), "{written}");
    }

    #[test]
    fn legacy_bits_follow_an_artifact_whose_login_was_left_out() {
        let entry = |url: &str| PlatformInfo {
            url: Some(url.into()),
            checksum: Some("sha256:old".into()),
            provenance_verified: Some(true),
            additional_artifacts: vec![crate::lockfile::ArtifactInfo {
                url: format!("{url}.sig"),
                checksum: Some("sha256:old-sig".into()),
                provenance_verified: Some(true),
                ..Default::default()
            }],
            ..Default::default()
        };
        let old = entry("https://ci:token@mirror.example/v20.0.0/node-linux-x64.tar.gz");
        let mut new = PlatformInfo {
            provenance_verified: None,
            ..entry("https://mirror.example/v20.0.0/node-linux-x64.tar.gz")
        };
        new.additional_artifacts[0].provenance_verified = None;
        keep_pins_recorded_with_a_login(&old, &mut new);
        preserve_legacy_metadata(&old, &mut new);
        assert_eq!(new.provenance_verified, Some(true));
        assert_eq!(new.additional_artifacts[0].provenance_verified, Some(true));

        // A release that gives no checksum or provenance: the legacy bits are
        // dropped when the entry is resolved, and come back, with the
        // provenance recorded for the pinned bytes, with the pin the write
        // keeps.
        let mut old = old;
        old.provenance = Some(crate::lockfile::ProvenanceType::Cosign);
        old.additional_artifacts[0].provenance = Some(crate::lockfile::ProvenanceType::Minisign);
        let mut new = entry("https://mirror.example/v20.0.0/node-linux-x64.tar.gz");
        new.checksum = None;
        new.additional_artifacts[0].checksum = None;
        preserve_legacy_metadata(&old, &mut new);
        assert_eq!(new.provenance_verified, None);
        keep_pins_recorded_with_a_login(&old, &mut new);
        assert_eq!(new.checksum.as_deref(), Some("sha256:old"));
        assert_eq!(new.provenance_verified, Some(true));
        assert_eq!(new.additional_artifacts[0].provenance_verified, Some(true));
        assert_eq!(new.provenance, old.provenance);
        assert_eq!(
            new.additional_artifacts[0].provenance,
            old.additional_artifacts[0].provenance
        );

        // Provenance the release gives stays.
        let mut new = entry("https://mirror.example/v20.0.0/node-linux-x64.tar.gz");
        new.checksum = None;
        new.provenance = Some(crate::lockfile::ProvenanceType::GithubAttestations);
        keep_pins_recorded_with_a_login(&old, &mut new);
        assert_eq!(
            new.provenance,
            Some(crate::lockfile::ProvenanceType::GithubAttestations)
        );
    }

    #[tokio::test]
    async fn erlang_keeps_distinct_linux_and_macos_options() {
        crate::backend::load_tools().await.unwrap();
        let ba = BackendArg::new("erlang".into(), Some("core:erlang".into()));
        let request = ToolRequest::new_with_options(
            Arc::new(ba.clone()),
            "28",
            ToolVersionOptions::default(),
            ToolSource::Argument,
        )
        .unwrap();
        let tv = ToolVersion::new(request, "28.0".into());
        let backend = tv.backend().unwrap();
        let platforms = vec![
            Platform::parse("linux-x64").unwrap(),
            Platform::parse("macos-arm64").unwrap(),
        ];
        let mut old = Lockfile::default();
        for platform in &platforms {
            let options = backend
                .locked_options(&tv.request, &PlatformTarget::new(platform.clone()))
                .unwrap();
            old.set_platform_info(
                "erlang",
                "28.0",
                Some(&ba.stored_full()),
                &options,
                &platform.to_key(),
                PlatformInfo {
                    url: Some(format!("https://example.invalid/{}", platform.to_key())),
                    checksum: Some("sha256:reused".into()),
                    ..Default::default()
                },
            );
            old.bind_request("erlang", "28", "28.0", &options);
        }
        assert!(is_current(&old, &[(ba.clone(), tv.clone())], &platforms, true).unwrap());
        let generated = generate(
            &old,
            &[(ba, tv)],
            &platforms,
            Retained::none(),
            PlatformSelection::Default,
            2,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(old.tools, generated.tools);
    }

    #[test]
    fn legacy_false_does_not_allow_provenance_downgrade() {
        let old = PlatformInfo {
            provenance: Some(ProvenanceType::GithubAttestations),
            provenance_verified: Some(false),
            ..Default::default()
        };
        assert!(ensure_no_downgrade(&old, &PlatformInfo::default(), "github:o/r").is_err());
        let mut new = old.clone();
        new.provenance_verified = None;
        assert!(ensure_no_downgrade(&old, &new, "github:o/r").is_ok());
    }

    #[test]
    fn aqua_slsa_downgrade_points_at_the_signer_options() {
        let old = PlatformInfo {
            provenance: Some(ProvenanceType::Slsa { url: None }),
            ..Default::default()
        };
        let new = PlatformInfo::default();
        let aqua = ensure_no_downgrade(&old, &new, "aqua:o/r")
            .unwrap_err()
            .to_string();
        assert!(aqua.contains("slsa_signer_identity"), "{aqua}");
        let github = ensure_no_downgrade(&old, &new, "github:o/r")
            .unwrap_err()
            .to_string();
        assert!(!github.contains("slsa_signer_identity"), "{github}");
    }

    #[test]
    fn packslip_replaces_legacy_provenance_with_its_signer_chain() {
        let old = PlatformInfo {
            provenance: Some(ProvenanceType::GithubAttestations),
            signer: Some(
                "sigstore-oidc:https://github.com/o/r/.github/workflows/release.yml".into(),
            ),
            ..Default::default()
        };
        let mut new = old.clone();
        new.provenance = None;

        assert!(ensure_no_downgrade(&old, &new, "packslip:github.com/o/r").is_ok());
        assert!(ensure_no_downgrade(&old, &new, "github:o/r").is_err());

        for legacy in [ProvenanceType::Cosign, ProvenanceType::Minisign] {
            let old = PlatformInfo {
                provenance: Some(legacy),
                ..Default::default()
            };
            let mut new = PlatformInfo {
                signer: Some(
                    "sigstore-oidc:https://github.com/o/r/.github/workflows/release.yml".into(),
                ),
                ..Default::default()
            };
            assert!(ensure_no_downgrade(&old, &new, "packslip:github.com/o/r").is_ok());
            new.signer = None;
            assert!(ensure_no_downgrade(&old, &new, "packslip:github.com/o/r").is_err());
        }

        new.signer = None;
        assert!(ensure_no_downgrade(&old, &new, "packslip:github.com/o/r").is_err());

        new.signer =
            Some("sigstore-oidc:https://github.com/o/r/.github/workflows/other.yml".into());
        assert!(ensure_no_downgrade(&old, &new, "packslip:github.com/o/r").is_err());

        new.signer = old.signer.clone();
        let old = PlatformInfo {
            provenance: Some(ProvenanceType::Slsa { url: None }),
            ..old
        };
        assert!(ensure_no_downgrade(&old, &new, "packslip:github.com/o/r").is_err());
    }

    #[test]
    fn packslip_signer_follows_the_repository_id_across_a_rename() {
        let signer = |repo: &str| {
            Some(format!(
                "sigstore-oidc:https://github.com/{repo}/.github/workflows/release.yml"
            ))
        };
        let old = PlatformInfo {
            signer: signer("old/tool"),
            repository_id: Some("42".into()),
            repository_owner_id: Some("7".into()),
            ..Default::default()
        };
        let renamed = PlatformInfo {
            signer: signer("new/tool"),
            ..old.clone()
        };
        let backend = "packslip:github.com/old/tool";
        assert!(ensure_no_downgrade(&old, &renamed, backend).is_ok());
        assert!(ensure_no_downgrade(&old, &old, backend).is_ok());

        // A recreated name keeps the signer string but not the repository.
        let squatted = PlatformInfo {
            repository_id: Some("43".into()),
            ..old.clone()
        };
        assert!(ensure_no_downgrade(&old, &squatted, backend).is_err());
        // A transfer to another owner is the same repository, like a rename,
        // whatever owner ID an older mise recorded.
        let transferred = PlatformInfo {
            signer: signer("acme/tool"),
            repository_owner_id: Some("8".into()),
            ..old.clone()
        };
        assert!(ensure_no_downgrade(&old, &transferred, backend).is_ok());
        let ownerless_transfer = PlatformInfo {
            repository_owner_id: None,
            ..transferred
        };
        assert!(ensure_no_downgrade(&old, &ownerless_transfer, backend).is_ok());
        // A resolution under explicit signer options records no IDs: the same
        // signer keeps the old entry's, and another signer cannot drop them.
        let unchecked = PlatformInfo {
            repository_id: None,
            repository_owner_id: None,
            ..old.clone()
        };
        assert!(ensure_no_downgrade(&old, &unchecked, backend).is_ok());
        let mut carried = unchecked.clone();
        carry_forge_ids(&old, &mut carried);
        assert_eq!(carried, old);
        let unchecked_renamed = PlatformInfo {
            signer: signer("new/tool"),
            ..unchecked.clone()
        };
        assert!(ensure_no_downgrade(&old, &unchecked_renamed, backend).is_err());
        let mut not_carried = unchecked_renamed.clone();
        carry_forge_ids(&old, &mut not_carried);
        assert_eq!(not_carried.repository_id, None);
        // A new entry records no owner ID; the one an older mise recorded for
        // the same repository stays, and only for it.
        let ownerless = PlatformInfo {
            repository_owner_id: None,
            ..old.clone()
        };
        assert!(ensure_no_downgrade(&old, &ownerless, backend).is_ok());
        let mut kept = ownerless.clone();
        carry_forge_ids(&old, &mut kept);
        assert_eq!(kept, old);
        let mut other_repository = PlatformInfo {
            repository_id: Some("43".into()),
            ..ownerless
        };
        carry_forge_ids(&old, &mut other_repository);
        assert_eq!(other_repository.repository_owner_id, None);
        // Another workflow of the same repository is another signer.
        let other_workflow = PlatformInfo {
            signer: Some(
                "sigstore-oidc:https://github.com/new/tool/.github/workflows/other.yml".into(),
            ),
            ..old.clone()
        };
        assert!(ensure_no_downgrade(&old, &other_workflow, backend).is_err());

        // An entry locked before mise recorded forge IDs keeps the exact
        // signer comparison, and gains the IDs from the next resolution.
        let legacy = PlatformInfo {
            repository_id: None,
            repository_owner_id: None,
            ..old.clone()
        };
        assert!(ensure_no_downgrade(&legacy, &old, backend).is_ok());
        assert!(ensure_no_downgrade(&legacy, &renamed, backend).is_err());
    }

    #[test]
    fn additional_artifact_downgrade_is_rejected() {
        let old = PlatformInfo {
            additional_artifacts: vec![ArtifactInfo {
                provenance: Some(ProvenanceType::GithubAttestations),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(ensure_no_downgrade(&old, &PlatformInfo::default(), "github:o/r").is_err());

        let mut new = PlatformInfo {
            signer: Some(
                "sigstore-oidc:https://github.com/o/r/.github/workflows/release.yml".into(),
            ),
            ..Default::default()
        };
        assert!(ensure_no_downgrade(&old, &new, "packslip:github.com/o/r").is_ok());

        let old = PlatformInfo {
            additional_artifacts: vec![ArtifactInfo {
                provenance: Some(ProvenanceType::Slsa { url: None }),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(ensure_no_downgrade(&old, &new, "packslip:github.com/o/r").is_err());

        new.signer = None;
        assert!(ensure_no_downgrade(&old, &new, "packslip:github.com/o/r").is_err());
    }

    #[test]
    fn additional_artifact_reordering_preserves_identity_and_upgrade_policy() {
        let old = PlatformInfo {
            additional_artifacts: vec![
                ArtifactInfo {
                    url: "https://example.com/verified-v1".into(),
                    provenance: Some(ProvenanceType::GithubAttestations),
                    ..Default::default()
                },
                ArtifactInfo {
                    url: "https://example.com/checksum-only".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mut new = old.clone();
        new.additional_artifacts.reverse();
        assert!(ensure_no_downgrade(&old, &new, "github:o/r").is_ok());
        new.additional_artifacts[1].url = "https://example.com/verified-v2".into();
        assert!(ensure_no_downgrade(&old, &new, "github:o/r").is_ok());
        new.additional_artifacts[1].provenance = None;
        assert!(ensure_no_downgrade(&old, &new, "github:o/r").is_err());
        new.additional_artifacts.pop();
        assert!(ensure_no_downgrade(&old, &new, "github:o/r").is_err());
    }

    #[tokio::test]
    async fn artifact_checksum_hashes_local_file_urls() {
        let tmp = tempfile::tempdir().unwrap();
        let artifact = tmp.path().join("probe");
        std::fs::write(&artifact, b"artifact").unwrap();
        let url = url::Url::from_file_path(&artifact).unwrap().to_string();
        let mut info = PlatformInfo {
            url: Some(url.clone()),
            ..Default::default()
        };
        let (_, tv) = tool();
        complete_artifact_checksums(&tv.request, &mut info)
            .await
            .unwrap();
        let expected = format!(
            "sha256:{}",
            crate::hash::file_hash_sha256(&artifact, None).unwrap()
        );
        assert_eq!(info.checksum.as_deref(), Some(expected.as_str()));
        // The recorded URL stays as written.
        assert_eq!(info.url.as_deref(), Some(url.as_str()));

        let mut checksum = None;
        download_for_verification(&tv.request, &url, &mut checksum)
            .await
            .unwrap();
        assert_eq!(checksum.as_deref(), Some(expected.as_str()));
    }

    #[tokio::test]
    async fn artifact_checksum_reads_no_local_file_for_other_backends() {
        // Only the http backend installs a `file://` artifact. The URL of a
        // forge tool can be a release API's answer and goes to the HTTP client.
        let tmp = tempfile::tempdir().unwrap();
        let artifact = tmp.path().join("probe");
        std::fs::write(&artifact, b"artifact").unwrap();
        let url = url::Url::from_file_path(&artifact).unwrap().to_string();
        for forge in ["github:o/r", "gitlab:o/r", "forgejo:o/r"] {
            let tr = ToolRequest::new(Arc::new(forge.into()), "1", ToolSource::Argument).unwrap();
            let mut info = PlatformInfo {
                url: Some(url.clone()),
                additional_artifacts: vec![ArtifactInfo {
                    url: url.clone(),
                    ..Default::default()
                }],
                ..Default::default()
            };
            assert!(complete_artifact_checksums(&tr, &mut info).await.is_err());
            assert_eq!(info.checksum, None, "{forge}");

            let mut checksum = None;
            assert!(
                download_for_verification(&tr, &url, &mut checksum)
                    .await
                    .is_err()
            );
            assert_eq!(checksum, None, "{forge}");
        }
    }

    #[tokio::test]
    async fn artifact_checksum_sends_plugin_headers() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/artifact.zip")
            .match_header("authorization", "Bearer secret")
            .with_body("artifact")
            .create_async()
            .await;
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("authorization", "Bearer secret".parse().unwrap());
        let mut info = PlatformInfo {
            url: Some(format!("{}/artifact.zip", server.url())),
            download_headers: Some(DownloadHeaders::Plugin(headers)),
            ..Default::default()
        };
        let (_, tv) = tool();
        complete_artifact_checksums(&tv.request, &mut info)
            .await
            .unwrap();
        mock.assert_async().await;
        let checksum = info.checksum.clone().unwrap();
        assert!(checksum.starts_with("sha256:"));
        // The headers are never persisted.
        let written = toml::to_string(&info).unwrap();
        assert!(!written.contains("secret"), "{written}");
    }

    #[tokio::test]
    async fn artifact_checksum_withholds_headers_from_a_reachable_browser_url() {
        let (_, tv) = tool();
        let mut server = mockito::Server::new_async().await;
        let head = server
            .mock("HEAD", "/browser")
            .with_header("content-type", "application/octet-stream")
            .create_async()
            .await;
        let browser = server
            .mock("GET", "/browser")
            .match_header("authorization", mockito::Matcher::Missing)
            .with_body("artifact")
            .create_async()
            .await;
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("authorization", "Bearer secret".parse().unwrap());
        let browser_url = format!("{}/browser", server.url());
        let api_url = format!("{}/api/asset", server.url());
        let headers = DownloadHeaders::Client(headers);
        let checksum = artifact_checksum(
            Some(&tv.request),
            &browser_url,
            Some(&api_url),
            Some(&headers),
            &[],
        )
        .await
        .unwrap();
        head.assert_async().await;
        browser.assert_async().await;
        assert!(checksum.starts_with("sha256:"));
    }

    #[tokio::test]
    async fn artifact_checksum_sends_headers_to_the_api_url_when_the_browser_url_is_html() {
        let (_, tv) = tool();
        let mut server = mockito::Server::new_async().await;
        let head = server
            .mock("HEAD", "/browser")
            .with_header("content-type", "text/html; charset=utf-8")
            .create_async()
            .await;
        let api = server
            .mock("GET", "/api/asset")
            .match_header("authorization", "Bearer secret")
            .with_body("artifact")
            .create_async()
            .await;
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("authorization", "Bearer secret".parse().unwrap());
        let browser_url = format!("{}/browser", server.url());
        let api_url = format!("{}/api/asset", server.url());
        let headers = DownloadHeaders::Client(headers);
        let checksum = artifact_checksum(
            Some(&tv.request),
            &browser_url,
            Some(&api_url),
            Some(&headers),
            &[],
        )
        .await
        .unwrap();
        head.assert_async().await;
        api.assert_async().await;
        assert!(checksum.starts_with("sha256:"));
    }

    #[test]
    fn headers_for_old_urls_keeps_headers_only_for_the_same_server_and_scheme() {
        let headers = DownloadHeaders::Client(reqwest::header::HeaderMap::new());
        let h = Some(&headers);
        let new = Some("https://forge.example/api/v4/asset");
        assert!(
            headers_for_old_urls("https://forge.example/old/asset", None, None, new, h).is_some()
        );
        assert!(
            headers_for_old_urls("https://old-forge.example/asset", None, None, new, h).is_none()
        );
        assert!(
            headers_for_old_urls("http://forge.example/old/asset", None, None, new, h).is_none()
        );
        assert!(
            headers_for_old_urls(
                "https://forge.example/browser",
                Some("https://api.other.example/asset"),
                Some("https://forge.example/browser"),
                None,
                h
            )
            .is_none()
        );
        assert!(headers_for_old_urls("https://forge.example/a", None, None, None, h).is_none());
    }
}
