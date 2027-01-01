use itertools::Itertools;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use mise_util::redactions::{redact_json, redact_output, redact_url_credentials_in_arg};

use crate::config::config_file::trust_check;
use crate::config::{Config, ConfigMap, LockedProjects, SettingsExt, skip_config_on_share};
use crate::file::display_path;
use crate::install_before::resolve_cli_minimum_release_age;
use crate::lockfile::generate::PlatformSelection;
use crate::lockfile::{self, LockResolutionResult, Lockfile, LockfileUpdateMode};
use crate::platform::Platform;
use crate::task::Task;
use crate::toolset::{
    ResolveOptions, ToolRequest, ToolSource, ToolVersion, Toolset, ToolsetBuilder,
};
use crate::ui::multi_progress_report::MultiProgressReport;
use crate::{cli::args::ToolArg, config::Settings};
use console::style;
use jdx_err::{Result, WrapErr, bail, err};
use jiff::Timestamp;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

/// A tool to lock for a specific lockfile target.
type LockTool = (crate::args::BackendArg, crate::toolset::ToolVersion);

use crate::lockfile::transaction::{LockfileSnapshot, PublicationTargets, publish_or_restore};
#[cfg(test)]
use crate::lockfile::transaction::{prepare_lockfile_rollback, restore_lockfile_snapshots};
mod check;
mod dry_run;

/// Every platform entry locking `tools` on `platforms` resolves: each
/// supported platform, expanded into the variants its backend locks.
fn platform_tasks(
    tools: &[LockTool],
    platforms: &[Platform],
) -> Vec<(
    crate::args::BackendArg,
    crate::toolset::ToolVersion,
    Platform,
)> {
    let mut tasks = Vec::new();
    for (ba, tv) in tools {
        let backend = crate::backend::get(ba);
        for platform in platforms {
            if !tv.request.is_os_supported_on(platform) {
                continue;
            }
            let variants = if let Some(ref backend) = backend {
                backend.platform_variants_for(tv, platform)
            } else {
                vec![platform.clone()]
            };
            for variant in variants {
                tasks.push((ba.clone(), tv.clone(), variant));
            }
        }
    }
    tasks
}

/// Without its version list a request can only resolve to itself, and that
/// string is not known to be a version: `4` would be locked as a release that
/// may not exist. A version the lockfile already holds, or one that is
/// installed, is known to exist. `cli_versions` are the `tool@version`
/// arguments, which lock can record without changing the configured request.
fn reject_unverified_versions(tools: &[LockTool], cli_versions: &[(String, String)]) -> Result<()> {
    for (ba, tv) in tools {
        let as_requested = tv.version == tv.request.version()
            || cli_versions
                .iter()
                .any(|(full, version)| *full == ba.full() && *version == tv.version);
        if !as_requested || tv.resolved_from_lockfile() {
            continue;
        }
        let Some(cause) = crate::backend::version_listing_failure(ba) else {
            continue;
        };
        if tv
            .backend()
            .is_ok_and(|backend| backend.list_installed_versions().contains(&tv.version))
        {
            continue;
        }
        bail!(
            "cannot lock {}@{}: unable to fetch versions for {}: {cause}",
            ba.short,
            tv.version,
            ba.full()
        );
    }
    Ok(())
}
type ToolSelectors = (BTreeSet<String>, BTreeSet<String>);

struct LockCollectionContext<'a> {
    config: &'a Arc<Config>,
    /// The projects of the monorepo, when any of them gives a tool another backend.
    projects: Option<&'a crate::config::MonorepoUnion>,
    toolset: &'a Toolset,
    config_files: &'a ConfigMap,
    tasks: &'a BTreeMap<String, Task>,
    resolve_options: &'a ResolveOptions,
    after_install: bool,
}

/// Whether `resolved` is strictly older than `locked`. Only versions that both
/// parse as SemVer are ordered; anything else (dates, commit SHAs, channels)
/// has no known order here, so a different value is never called a downgrade.
fn is_downgrade(resolved: &str, locked: &str) -> bool {
    crate::semver::semver_precedence_cmp(resolved, locked) == Some(std::cmp::Ordering::Less)
}

/// Under `--bump`, put back the locked version of any tool the remote
/// resolution moved backwards. A lagging remote version list (for example
/// mise-versions missing the newest releases) can make the newest match older
/// than what is locked; `--bump` only advances the lockfile.
///
/// The locked version comes from resolving the request against the lockfile,
/// the same lookup a plain `mise lock` uses, so legacy entries and option or
/// backend variants pick the right pin. If that lookup fails, the bump result
/// stays as resolved.
async fn keep_locked_over_downgrade(
    context: &LockCollectionContext<'_>,
    tools: &mut [LockTool],
) -> Result<()> {
    let config = context.config;
    for (ba, tv) in tools.iter_mut() {
        let unordered = ba
            .backend()
            .is_ok_and(|backend| backend.versions_are_unordered(&tv.request.version()));
        if unordered {
            continue;
        }
        let mut options = context.resolve_options.clone();
        options.use_locked_version = true;
        options.latest_versions = false;
        options.latest_versions_for_all_requests = false;
        let Ok(kept) = resolve_for_lock(config, &tv.request, &mut options).await else {
            continue;
        };
        // Only a version this request's own lock entry supplied is a pin; the
        // resolver falls back to installed or remote versions when it has none.
        if kept.resolved_from_lockfile() && is_downgrade(&tv.version, &kept.version) {
            warn!(
                "{}: the newest version found remotely ({}) is older than the locked {}; keeping {}",
                ba.short, tv.version, kept.version, kept.version
            );
            *tv = kept;
        }
    }
    Ok(())
}

fn request_matches(a: &ToolRequest, b: &ToolRequest) -> bool {
    a.version() == b.version() && a.options() == b.options()
}

fn lock_tool_matches(a: &LockTool, b: &LockTool) -> bool {
    a.0.full() == b.0.full()
        && a.1.version == b.1.version
        && a.1.request.version() == b.1.request.version()
        && a.1.request.same_options_everywhere(&b.1.request)
        && a.1.request.source() == b.1.request.source()
}

fn selected_python_requests<'a>(
    tools: impl IntoIterator<Item = &'a LockTool>,
    platforms: &[Platform],
) -> Result<Vec<ToolRequest>> {
    let mut pythons = vec![];
    for (_, tv) in tools {
        pythons.extend(crate::backend::pipx::selected_python_dependencies(
            &tv.request,
            platforms,
        )?);
    }
    Ok(pythons)
}

/// Resolves a request for the lockfile. Generating a lockfile is how a tool gets
/// its entry, so `tool_config.locked` must not reject one that has none yet.
async fn resolve_for_lock(
    config: &Arc<Config>,
    request: &ToolRequest,
    resolve_options: &mut ResolveOptions,
) -> Result<ToolVersion> {
    let resolved = request.resolve(config, resolve_options).await;
    if resolved
        .as_ref()
        .err()
        .is_some_and(crate::errors::Error::is_not_in_lockfile)
    {
        resolve_options.use_locked_version = false;
        return resolve_keeping_locked(config, request, resolve_options).await;
    }
    keep_locked_when_release_age_holds(config, request, resolve_options, resolved).await
}

/// Resolves `request`, keeping the locked version when release age hides every
/// newer match.
async fn resolve_keeping_locked(
    config: &Arc<Config>,
    request: &ToolRequest,
    resolve_options: &ResolveOptions,
) -> Result<ToolVersion> {
    let resolved = request.resolve(config, resolve_options).await;
    keep_locked_when_release_age_holds(config, request, resolve_options, resolved).await
}

/// `--bump` looks for something newer. When release age hides every candidate
/// there is nothing newer, so the locked version stays.
async fn keep_locked_when_release_age_holds(
    config: &Arc<Config>,
    request: &ToolRequest,
    resolve_options: &ResolveOptions,
    resolved: Result<ToolVersion>,
) -> Result<ToolVersion> {
    if !resolve_options.use_locked_version
        && resolved
            .as_ref()
            .err()
            .is_some_and(crate::errors::Error::is_release_age_hid_all_versions)
    {
        let mut keep_locked = resolve_options.clone();
        keep_locked.use_locked_version = true;
        keep_locked.latest_versions = false;
        keep_locked.latest_versions_for_all_requests = false;
        if let Ok(tv) = request.resolve(config, &keep_locked).await
            && tv.resolved_from_lockfile()
        {
            return Ok(tv);
        }
    }
    resolved
}

/// The Pythons `requests` select on `platforms`, other than `locked`, those this run locks.
fn other_selected_pythons<'a>(
    requests: impl IntoIterator<Item = &'a ToolRequest>,
    platforms: &[Platform],
    locked: &BTreeSet<String>,
) -> Vec<ToolRequest> {
    requests
        .into_iter()
        .flat_map(|request| {
            crate::backend::pipx::valid_selected_python_dependencies(request, platforms)
        })
        .filter(|python| !locked.contains(&python.version()))
        .collect()
}

/// Adds the entries that `requests` already have in the lockfile, unchanged.
/// A request with no entry is left out: the tool selecting it is not being
/// locked, so this run does not add one for it.
async fn keep_locked_python_entries(
    config: &Arc<Config>,
    context: &LockCollectionContext<'_>,
    requests: Vec<ToolRequest>,
    tools: &mut Vec<LockTool>,
) -> Result<()> {
    for request in requests {
        let mut opts = request.resolve_options(context.resolve_options)?;
        opts.locked = true;
        opts.use_locked_version = true;
        opts.latest_versions = false;
        opts.latest_versions_for_all_requests = false;
        opts.warn_not_in_lockfile = false;
        match request.resolve(config, &opts).await {
            Ok(tv) if tv.resolved_from_lockfile() => {
                push_unique_lock_tool(tools, (tv.ba().clone(), tv));
            }
            Ok(_) => debug!("{request} has no lockfile entry to keep"),
            Err(err) => debug!("keeping no lockfile entry for {request}: {err:#}"),
        }
    }
    Ok(())
}

/// Lock one version of a tool from one backend. A lockfile has one entry for it, which
/// would otherwise mix the artifacts of the backends that the projects sharing the
/// lockfile choose. A tool that none of `platforms`, those being locked, wants gets no
/// entry and so has no say. The platform mise runs on does not matter, or the lockfile
/// would depend on who writes it.
async fn settle_lock_backends(
    config: &Config,
    projects: &crate::config::MonorepoUnion,
    lockfile: &Lockfile,
    lockfile_path: &Path,
    platforms: &[Platform],
    tools: &mut Vec<LockTool>,
) -> Result<()> {
    use crate::config::{BackendPreference, SharedPlace, warn_other_backend_used};

    let preference = BackendPreference::load(config).await?;
    let settled = std::mem::take(tools);
    let shared = SharedPlace::Lockfile(lockfile_path.to_path_buf());
    let gets_entry = |request: &ToolRequest| {
        (platforms.iter()).any(|platform| request.is_os_supported_on(platform))
    };
    let used: Vec<ToolRequest> = settled
        .iter()
        .map(|(ba, tv)| {
            if !gets_entry(&tv.request) {
                return tv.request.clone();
            }
            let locked = lockfile.locked_backend(&ba.short, Some(&tv.version));
            settled
                .iter()
                .filter(|(other, other_tv)| {
                    other == ba && other_tv.version == tv.version && gets_entry(&other_tv.request)
                })
                .min_by_key(|(other, _)| {
                    let locked = locked.as_deref() == Some(other.stored_full().as_str());
                    preference.rank(other, &tv.version, locked)
                })
                .map_or_else(
                    || tv.request.clone(),
                    |(_, other_tv)| other_tv.request.clone(),
                )
        })
        .collect();
    // Those that keep their backend come first: they have the artifacts locked for it.
    let (kept, moved): (Vec<_>, Vec<_>) = settled
        .into_iter()
        .zip(used)
        .partition(|((ba, _), used)| used.ba().full_without_opts() == ba.full_without_opts());
    for (tool, _) in kept {
        push_unique_lock_tool(tools, tool);
    }
    for ((_, tv), used) in moved {
        warn_other_backend_used(
            tv.request.ba(),
            tv.request.source(),
            &tv.version,
            used.ba(),
            &shared,
        );
        // What was resolved or locked for the other backend does not apply to this one. The
        // options stay, since a run in the project looks its entry up with them.
        let request = tv.request.with_recorded_backend(&used.ba().stored_full());
        let tv = ToolVersion::new(request, tv.version);
        push_unique_lock_tool(tools, (tv.ba().clone(), tv));
    }
    // A request that the lockfile already binds to another backend resolved to that one.
    for request in projects.tool_request_set.tools.values().flatten() {
        let wanted = request.ba();
        let here = lockfile::lockfile_path_for_tool_source(config, request.source())
            .is_some_and(|(path, _)| lockfile::same_file_path(&path, lockfile_path));
        if !here {
            continue;
        }
        let provides = |ba: &crate::args::BackendArg, tv: &ToolVersion| {
            ba == wanted.as_ref() && tv.request.version() == request.version()
        };
        if let Some((used, tv)) = tools.iter().find(|(ba, tv)| provides(ba, tv))
            && !tools.iter().any(|(ba, tv)| {
                provides(ba, tv) && ba.full_without_opts() == wanted.full_without_opts()
            })
        {
            warn_other_backend_used(wanted, request.source(), &tv.version, used, &shared);
        }
    }
    Ok(())
}

fn push_unique_lock_tool(tools: &mut Vec<LockTool>, mut tool: LockTool) {
    // Installed-version resolution can yield an install directory name such
    // as `3.9.6~aube~<digest>`; lock the npm/PyPI version it stands for.
    tool.1.strip_install_path_identity();
    if !tools
        .iter()
        .any(|existing| lock_tool_matches(existing, &tool))
    {
        tools.push(tool);
    }
}

/// Tool stubs listed in a lockfile that still find it from where they live,
/// each paired with its parsed stub or the error parsing it.
///
/// A stub sets tool options, which a config file may only do once it is
/// trusted. Running a stub stands in for that, but nobody ran these: the
/// lockfile names them. So `config_paths`, the configs the lockfile belongs
/// to, have to be trusted before any of them is read, and in paranoid mode,
/// where trust is bound to each file's content, each stub as well.
fn live_tool_stubs(
    lockfile_path: &Path,
    config_paths: &[PathBuf],
    merged: Option<&Lockfile>,
) -> Result<Vec<(PathBuf, Result<crate::cli::tool_stub::ToolStubFile>)>> {
    let mut lockfile = match merged
        .cloned()
        .map_or_else(|| Lockfile::read(lockfile_path), Ok)
    {
        Ok(lockfile) => lockfile,
        Err(err) => {
            debug!(
                "skipping tool stubs of {}: {err}",
                display_path(lockfile_path)
            );
            return Ok(vec![]);
        }
    };
    lockfile.retain_live_tool_stubs(lockfile_path);
    let stubs = lockfile
        .tool_stubs()
        .iter()
        .map(|reference| lockfile::tool_stub_path(lockfile_path, reference))
        .filter(|path| !skip_config_on_share(path))
        .collect_vec();
    if !stubs.is_empty() {
        for path in config_paths {
            trust_check(path)?;
        }
    }
    stubs
        .into_iter()
        .map(|path| {
            if Settings::get().paranoid.config() {
                trust_check(&path)?;
            }
            let stub = crate::cli::tool_stub::ToolStubFile::from_file(&path);
            Ok((path, stub))
        })
        .collect()
}

/// Create or refresh lockfile versions, checksums, and download URLs
///
/// Run `mise lock --dry-run` to preview changes, then `mise lock` to write
/// the project lockfile. Review the diff in `mise.lock`. This records
/// versions for the current config root, including task tools, without
/// installing them. Use `--bump` to resolve matching locked versions again.
///
/// Run `mise install --locked` to install from lockfiles. Add
/// `--include-task-tools` to prepare task tools and `--include-lazy` for
/// tools marked lazy. Locked installs also check inherited tools by default.
/// If a parent project supplies a tool from a separate config root, run
/// `mise lock` in that root too. Use `mise lock --global` only for global
/// and system configs. To choose which scopes must be locked, see
/// https://mise.jdx.dev/dev-tools/lock-ci.html#locking-selected-scopes
///
/// `mise lock TOOL@VERSION` locks that exact version. When the version falls
/// outside the configured request, such as `tiny@3.0.1` with `tiny = "2"`, mise
/// also updates the request in mise.toml to match.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example("mise lock", help = "Create or refresh the project lockfile"),
    example("mise lock node python", help = "Refresh only node and python"),
    example(
        "mise lock node@24.11.0",
        help = "Lock an exact version; mise.toml keeps a request such as \"24\""
    ),
    example(
        "mise lock --platform linux-x64",
        help = "Lock only the linux-x64 platform"
    ),
    example(
        "mise lock --platform common",
        help = "Lock the common platforms, whatever your lockfile_platforms setting lists"
    ),
    example("mise lock --dry-run", help = "Show what would change"),
    example(
        "mise lock --bump",
        help = "Re-resolve requests such as \"latest\" or \"24\" to the latest matching versions"
    ),
    example(
        "mise lock --bump --dry-run --json",
        help = "List available updates as JSON without writing"
    ),
    example(
        "mise lock --minimum-release-age 2024-01-01",
        help = "Lock versions released before 2024-01-01 for requests that are not exact"
    ),
    example("mise lock --local", help = "Update mise.local.lock"),
    example("mise lock --global", help = "Update only the global lockfiles")
)]
pub(crate) struct Lock {
    /// Tools to lock, such as `node python`; defaults to every configured tool and every tool a task needs
    ///
    /// Use `tool@version` to lock an exact version. If it falls outside the configured
    /// request, mise.toml is updated to match.
    #[usage(value_name = "TOOL", verbatim_doc_comment)]
    pub tool: Vec<ToolArg>,

    /// Lock only the global and system config lockfiles
    ///
    /// These are ~/.config/mise/mise.lock and the system config's lockfile. By
    /// default, only the current project's config root is locked.
    #[usage(long, short, verbatim_doc_comment)]
    pub global: bool,

    /// How many jobs to run in parallel; defaults to the `jobs` setting
    ///
    /// Values below 1 are treated as 1.
    #[usage(long, short, env = "MISE_JOBS", verbatim_doc_comment)]
    pub jobs: Option<usize>,

    /// Show what would change, without writing anything
    ///
    /// Resolves every tool on every platform as `mise lock` would, then lists
    /// each platform entry as a new entry, a version change, a new platform,
    /// the fields it would fill or change (such as a missing checksum), or
    /// unchanged. Like `mise lock`, it may download artifacts to compute
    /// checksums.
    #[usage(long, short = 'n', verbatim_doc_comment)]
    pub dry_run: bool,

    /// Platforms to lock, comma-separated, such as `linux-x64,macos-arm64`
    ///
    /// Defaults to the `lockfile_platforms` setting plus the current platform when
    /// that setting is configured, else the platforms already in the lockfile, else
    /// a common set for a new lockfile.
    ///
    /// `common` stands for that common set plus the current platform, whatever
    /// `lockfile_platforms` says. It can be combined with others, such as
    /// `common,windows-arm64`. Use it for the first lock of a shared project.
    /// Entries for platforms you don't name stay in the lockfile.
    #[usage(
        long,
        short,
        delimiter = ',',
        complete = complete_platform,
        verbatim_doc_comment
    )]
    pub platform: Vec<String>,

    /// Re-resolve version requests against the latest available versions
    ///
    /// By default, `mise lock` refreshes metadata for the currently locked versions.
    /// With this flag, requests such as "latest", "lts", or prefixes such as "24" are
    /// re-resolved against the latest matching remote versions, so the lockfile
    /// advances without installing anything. `--bump` never modifies config files:
    /// exact versions resolve to themselves and stay unchanged (use
    /// `mise upgrade --bump` to rewrite pins in mise.toml). If the remote versions
    /// cannot be fetched, it fails rather than keep the locked version.
    #[usage(long, verbatim_doc_comment)]
    pub bump: bool,

    /// Output version changes as JSON
    ///
    /// Prints an array of objects describing lockfile version changes:
    /// name, backend, lockfile, old_versions, new_versions.
    /// Version lists keep config/lockfile order; they are not sorted.
    /// Only version-level changes are reported: checksum and URL refreshes for
    /// unchanged versions produce no entries, so `mise lock --json` prints `[]`
    /// when no version changed, even though it still updates the lockfile.
    /// Suppresses the human-readable output. Combine with `--dry-run` to
    /// detect available updates without writing the lockfile.
    #[usage(long, verbatim_doc_comment)]
    pub json: bool,

    /// Update mise.local.lock, for tools in mise.local.toml, instead of mise.lock
    #[usage(long, verbatim_doc_comment)]
    pub local: bool,

    /// Only lock versions released before a date or at least a duration ago
    ///
    /// Takes a date such as `2024-06-01` or a duration such as `90d` or `1y`.
    /// Overrides the `minimum_release_age` setting and tool option. It filters only
    /// requests that are not exact, such as "24" or "latest"; exact versions such
    /// as "24.11.0" are not filtered. Existing matching lockfile entries are kept;
    /// this flag alone does not downgrade them.
    #[usage(long, alias = "before", value_name = "AGE", verbatim_doc_comment)]
    pub minimum_release_age: Option<String>,

    /// Upgrade lockfiles to the latest format
    ///
    /// mise keeps an existing lockfile at its format version during normal updates,
    /// so collaborators on an older mise can still read it. This flag rewrites it in
    /// the newest format, which adds request bindings, dependency-graph sidecars,
    /// packslip repository IDs, and npm source repositories. It processes every
    /// configured tool and cannot be combined with tool arguments. See
    /// https://mise.jdx.dev/dev-tools/mise-lock-reference.html#format-versions.
    #[usage(long, verbatim_doc_comment)]
    pub upgrade: bool,

    /// List native dependency sidecars instead of updating lockfiles
    ///
    /// Backends such as npm and pypi keep a tool's locked dependency graph in a
    /// sidecar directory next to mise.lock; see
    /// https://mise.jdx.dev/dev-tools/mise-lock-reference.html#native-dependency-sidecars.
    /// For each existing lockfile in scope, prints the sidecar directory mise keeps
    /// its dependency graphs in and every sidecar directory the lockfile references.
    /// Nothing is resolved, installed, or written.
    /// Paths are relative to the current directory when they are inside it,
    /// and absolute otherwise, such as the sidecars of a symlinked lockfile.
    /// Combine with `--json` for machine-readable output, or with `--local`
    /// and `--global` to choose the lockfiles.
    #[usage(long, verbatim_doc_comment)]
    pub sidecars: bool,

    /// Check that the lockfile is up to date, without changing it
    ///
    /// Reads each lockfile in scope and fails, listing each problem, when a
    /// locked install (`mise install --locked`) would reject it: a configured
    /// tool or tool stub whose request no longer matches a locked version, a
    /// platform entry without the URL or checksum the install needs, or a
    /// dependency graph that is missing, was edited, or does not describe the
    /// locked package. It checks the platforms `mise lock` would lock (see
    /// `--platform`) and the scopes `locked_scopes` enforces. It runs offline
    /// and writes nothing: remote task and config includes are read from
    /// their cache. A task include that was never fetched is skipped with a
    /// warning, as is every remote task include with `task.remote_no_cache`,
    /// and a config include that was never fetched fails. Each platform entry
    /// lists the provenance type recorded when the lockfile was generated
    /// (such as `github-attestations`), `checksum only`, or `none`. A locked
    /// install may check only the recorded checksum (see
    /// `locked_verify_provenance`). Combine with `--json` for one object per
    /// platform entry.
    #[usage(long, setting = "offline", verbatim_doc_comment)]
    pub check: bool,

    /// Record a digest of each tool's installed files for verifying installs
    ///
    /// For each platform, downloads and unpacks the locked artifacts and records
    /// the digest of the files an install there would have, as `tree`. The same
    /// as the `verify_installs` setting, for this run; see
    /// https://mise.jdx.dev/dev-tools/verify-tools.html#verifying-installed-tools.
    /// Experimental: needs `experimental = true`.
    #[usage(long, verbatim_doc_comment)]
    pub verify: bool,

    /// Restrict the run to these lockfiles, for callers that relock the
    /// entries they rewrote (`mise backends switch`).
    #[usage(skip)]
    pub lockfiles: Option<BTreeSet<PathBuf>>,

    /// The projects of the monorepo to lock after an install, where each has a lockfile
    /// of its own.
    #[usage(skip)]
    pub projects: LockedProjects,
}

/// The `--platform` value for the platforms a new lockfile gets by default
const COMMON: &str = "common";

/// Complete the last of the comma-separated `--platform` values.
fn complete_platform(
    _partial: &<Lock as usage_rs::spec::CommandArgs>::Partial,
    ctx: &usage_rs::complete::CompleteCtx<'_>,
) -> Vec<usage_rs::complete::Candidate<'static>> {
    use usage_rs::complete::Candidate;
    let typed = ctx.prefix.rfind(',').map_or("", |i| &ctx.prefix[..=i]);
    let is_typed = |name: &str| typed.split(',').any(|value| value == name);
    let common = (!is_typed(COMMON)).then(|| {
        Candidate::described(
            format!("{typed}{COMMON}"),
            "the platforms a new lockfile gets by default",
        )
    });
    let platforms = lockfile::default_platforms()
        .into_iter()
        .map(|platform| platform.to_key())
        .filter(|key| !is_typed(key))
        .map(|key| Candidate::new(format!("{typed}{key}")));
    common.into_iter().chain(platforms).collect()
}

/// A lockfile's sidecar directories, reported by `--sidecars`
#[derive(serde::Serialize)]
struct SidecarListing {
    lockfile: String,
    root: String,
    sidecars: Vec<SidecarItem>,
}

#[derive(serde::Serialize)]
struct SidecarItem {
    tool: String,
    version: String,
    graph: &'static str,
    path: String,
    digest: String,
    exists: bool,
}

/// Show a path relative to the current directory when it lies inside it.
fn sidecar_display_path(path: &Path) -> String {
    // Canonicalizing a symlinked lockfile yields `\\?\C:\…` on Windows.
    let path = dunce::simplified(path);
    let cwd = crate::env::current_dir().unwrap_or_default();
    path.strip_prefix(&cwd)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// A lockfile version change reported by `--json`
#[derive(serde::Serialize)]
struct LockChange {
    name: String,
    backend: Option<String>,
    lockfile: String,
    old_versions: Vec<String>,
    new_versions: Vec<String>,
}

struct LockTaskResult {
    short: String,
    version: String,
    platform: String,
    /// The backend and download options that pick out the entry a locked install of the
    /// request reads; see [`locked_backend`]. Options mise cannot work out are `None`, and
    /// match any entry, as in generate mode ([`is_request_variant`]).
    backend: Option<String>,
    options: Option<BTreeMap<String, String>>,
    status: LockTaskStatus,
}

impl LockTaskResult {
    /// Whether `tool` is the entry a locked install of this request reads. Another
    /// variant of the version, such as one a skipped task keeps, does not stand in for it.
    fn locks(&self, tool: &lockfile::LockfileTool) -> bool {
        tool.version == self.version && self.is_variant(tool)
    }

    /// Whether `tool` is an entry of this request's download variant, of any version: the
    /// old pins it replaces. Another request's pins are not this request's to lose.
    fn is_variant(&self, tool: &lockfile::LockfileTool) -> bool {
        is_request_variant(tool, self.backend.as_deref(), self.options.as_ref())
    }

    /// Whether this request, missing its platform, loses it from `tool`, an old pin it
    /// replaces. Its own variant does. An orphan, which no current request's variant
    /// matches (its download options changed, or a legacy entry recorded none), belongs to
    /// the tool rather than to one request: it loses the platform only when no request of
    /// its backend still locks it, or, when the tool's selected backend changed so that no
    /// request has its backend, when no request of the tool does. `locked` is the lockfile
    /// after the refresh.
    fn loses(
        &self,
        tool: &lockfile::LockfileTool,
        results: &[LockTaskResult],
        locked: &[lockfile::LockfileTool],
    ) -> bool {
        if self.is_variant(tool) {
            return true;
        }
        let tool_requests = || results.iter().filter(|result| result.short == self.short);
        if tool_requests().any(|result| result.is_variant(tool)) {
            return false;
        }
        let compatible =
            |result: &LockTaskResult| is_request_variant(tool, result.backend.as_deref(), None);
        let backend_changed = !tool_requests().any(compatible);
        let replaces = |result: &LockTaskResult| backend_changed || compatible(result);
        replaces(self)
            && !tool_requests().any(|result| {
                result.platform == self.platform
                    && replaces(result)
                    && locked.iter().any(|entry| {
                        result.locks(entry) && entry.platforms.contains_key(&self.platform)
                    })
            })
    }
}

/// The backend a locked install of `ba` requires its entry to have. A request that does
/// not name its backend follows the registry and reads an entry of any backend.
fn locked_backend(ba: &crate::args::BackendArg) -> Option<String> {
    ba.has_explicit_backend().then(|| ba.stored_full())
}

/// Whether `tool` is an entry, of any version, of the variant a request with download
/// `options` locks, as a locked install looks it up. `backend` is the request's
/// [`locked_backend`]; options mise cannot work out match any entry.
fn is_request_variant(
    tool: &lockfile::LockfileTool,
    backend: Option<&str>,
    options: Option<&BTreeMap<String, String>>,
) -> bool {
    backend.is_none_or(|backend| tool.backend.as_deref().is_none_or(|b| b == backend))
        && options.is_none_or(|options| *options == tool.options)
}

/// A locked version a run replaces, by tool. Pruning a stale version removes every entry
/// of it; when safe mode skipped a task file, only the entries the visible requests held
/// are replaced, so their backend and download options pick them out from the variants
/// the skipped tasks keep.
type ReplacedVersions = BTreeMap<String, Vec<Replaced>>;

/// A request's [`locked_backend`], the selector it binds, and the download options it binds
/// it with (`None` when mise cannot work them out).
type RequestBinding = (Option<String>, String, Option<BTreeMap<String, String>>);

/// A lock task's request, its [`locked_backend`], the download options its request locks
/// (`None` when mise cannot work them out), and its resolution.
type LockTaskOutcome = (
    crate::toolset::ToolRequest,
    Option<String>,
    Option<BTreeMap<String, String>>,
    LockResolutionResult,
);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Replaced {
    version: String,
    /// The backend and options of the replaced entry, or `None` for every entry of
    /// `version`.
    entry: Option<(Option<String>, BTreeMap<String, String>)>,
}

impl Replaced {
    fn is(&self, tool: &lockfile::LockfileTool) -> bool {
        self.version == tool.version
            && self.entry.as_ref().is_none_or(|(backend, options)| {
                *backend == tool.backend && *options == tool.options
            })
    }
}

/// Every entry of each stale version, which pruning removes.
fn pruned(stale_versions: &BTreeMap<String, Vec<String>>) -> ReplacedVersions {
    stale_versions
        .iter()
        .map(|(short, versions)| {
            let replaced = versions
                .iter()
                .map(|version| Replaced {
                    version: version.clone(),
                    entry: None,
                })
                .collect();
            (short.clone(), replaced)
        })
        .collect()
}

struct StagedUpgradeWrite {
    path: PathBuf,
    original_content: Option<Vec<u8>>,
    lockfile: Lockfile,
    summary: Option<(usize, usize)>,
    format_changed: bool,
    stale_tools: BTreeSet<String>,
    stale_versions: BTreeMap<String, Vec<String>>,
}

fn publication_lock_paths(
    mutations: &BTreeSet<PathBuf>,
    configs: &BTreeMap<PathBuf, Option<Vec<u8>>>,
    lockfiles: &BTreeMap<PathBuf, Option<Vec<u8>>>,
) -> BTreeSet<PathBuf> {
    mutations
        .iter()
        .chain(configs.keys())
        .chain(lockfiles.keys())
        .cloned()
        .collect()
}

fn distinct_lockfile_targets(mut targets: impl ExactSizeIterator<Item = impl AsRef<Path>>) -> bool {
    if targets.len() < 2 {
        return true;
    }
    let mut canonical = BTreeSet::new();
    targets.all(|path| match fs::canonicalize(path) {
        Ok(path) => canonical.insert(path),
        // Missing files cannot take the fast path, so only existing targets
        // need to be distinct before one of them can be skipped.
        Err(error) if error.kind() == ErrorKind::NotFound => true,
        Err(_) => false,
    })
}

pub(super) fn verify_generation_snapshots<'a>(
    snapshots: impl Iterator<Item = (&'a PathBuf, &'a Option<Vec<u8>>)>,
) -> Result<()> {
    for (path, content) in snapshots {
        if read_optional_file(path)? != *content {
            bail!(
                "file {} changed during lockfile generation; retry the command",
                display_path(path)
            );
        }
    }
    Ok(())
}

/// The task files a lock run snapshots. A remote task's `file` is still its
/// `git::` or `http(s)://` source here, since only running the task fetches
/// it; reading that as a path fails on Windows (os error 123), and there is
/// no local file to watch anyway.
fn local_task_files(tasks: &BTreeMap<String, Task>) -> impl Iterator<Item = &PathBuf> {
    tasks
        .values()
        .filter(|task| !crate::task::task_fetcher::TaskFetcher::is_unfetched_remote_task(task))
        .filter_map(|task| task.file.as_ref())
}

/// Bind both the ordinary and shared task maps to the bytes discovered.
fn snapshot_task_files(
    tasks: &BTreeMap<String, Task>,
    snapshots: &mut BTreeMap<PathBuf, Option<Vec<u8>>>,
) -> Result<()> {
    snapshot_task_declarations(tasks.values(), snapshots)?;
    for path in local_task_files(tasks) {
        if !snapshots.contains_key(path) {
            snapshots.insert(path.clone(), read_optional_file(path)?);
        }
    }
    Ok(())
}

pub(super) fn snapshot_task_declarations<'a>(
    tasks: impl Iterator<Item = &'a Task>,
    snapshots: &mut BTreeMap<PathBuf, Option<Vec<u8>>>,
) -> Result<()> {
    // Many tasks can come from one include. Read and hash each file once,
    // checking every declaration even when another map already saw the path.
    use std::collections::btree_map::Entry;
    let mut hashes = BTreeMap::new();
    for (path, expected) in tasks.filter_map(Task::declaration_snapshot) {
        let actual = match hashes.entry(path) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => {
                if !snapshots.contains_key(path) {
                    let text = crate::file::read_config_to_string_if_exists(path)?;
                    snapshots.insert(path.clone(), text.map(String::into_bytes));
                }
                *entry.insert(snapshots[path].as_deref().map(blake3::hash))
            }
        };
        if actual != Some(expected) {
            bail!(
                "file {} changed during lockfile generation; retry the command",
                display_path(path)
            );
        }
    }
    Ok(())
}

pub(super) fn read_optional_file(path: &Path) -> Result<Option<Vec<u8>>> {
    // In safe mode a lockfile that leads to a network share counts as missing.
    if skip_config_on_share(path) {
        return Ok(None);
    }
    match fs::read(path) {
        Ok(content) => Ok(Some(content)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// Capture config file bytes into `inputs` and verify they still match the
/// content hash parsed into `Config`, so concurrent edits between config load
/// and snapshot capture cannot publish stale package roots.
pub(super) fn snapshot_config_files(
    files: &ConfigMap,
    inputs: &mut BTreeMap<PathBuf, Option<Vec<u8>>>,
) -> Result<()> {
    for (path, cf) in files {
        let bytes = match inputs.get(path) {
            Some(existing) => existing.as_deref(),
            None => {
                let read = read_optional_file(path)?;
                inputs.insert(path.clone(), read);
                inputs.get(path).and_then(|v| v.as_deref())
            }
        };
        if let Some(loaded) = cf.loaded_hash() {
            let current = bytes.map(crate::install_layout::snapshots::bytes_hash_of);
            if current.as_deref() != Some(loaded.as_str()) {
                bail!(
                    "{} changed after config was loaded. Retry the command",
                    crate::file::display_path(path)
                );
            }
        }
    }
    Ok(())
}

/// Inputs shared by every phase of a lock run.
struct LockSetup<'a> {
    /// See [`LockCollectionContext::projects`].
    projects: Option<&'a crate::config::MonorepoUnion>,
    installed: Option<&'a [crate::toolset::ToolVersion]>,
    /// Leave alone the lockfiles of config roots that set `tool_config.locked`:
    /// an install must not update them, as in locked mode.
    skip_tool_config_locked: bool,
    /// See [`lockfile::generate::Retained::recheck`].
    recheck: bool,
    /// See [`lockfile::generate::Retained::use_absence_notes`].
    use_absence_notes: bool,
    config: &'a Arc<Config>,
    generate: bool,
    auto_prune: bool,
    atomic: bool,
    merge_before_pruning: bool,
    effective_config_files: &'a ConfigMap,
    tasks: &'a BTreeMap<String, Task>,
    /// A part of the monorepo the checkout leaves out, whose tools and skills
    /// may be in the shared lockfiles.
    not_checked_out: Option<String>,
}

impl LockSetup<'_> {
    /// Why `lockfile_path` may hold entries for requests this run cannot see,
    /// phrased for a message. Such a lockfile keeps every entry it has.
    fn unseen_requests(&self, lockfile_path: &Path) -> Option<String> {
        let skipped = || {
            crate::config::safe_mode_skipped_source()
                .map(|skipped| format!("safe mode skipped {skipped}"))
        };
        if let Some(skipped) = skipped() {
            return Some(skipped);
        }
        if let Some(missing) = &self.not_checked_out
            && let Some(monorepo_root) = self.config.monorepo_lockfile_root()
            && let Some(dir) = lockfile_path.parent()
            && lockfile::same_file_path(dir, &crate::config::monorepo_lockfile_dir(&monorepo_root))
        {
            return Some(format!("{missing} is not checked out"));
        }
        match lockfile::tool_stub_not_checked_out(lockfile_path) {
            Some(stub) => Some(format!(
                "the tool stub {} is not checked out",
                stub.display()
            )),
            // Looking for one may have been what safe mode skipped.
            None => skipped(),
        }
    }
}

/// The tools whose locked versions differ between `previous` and `result`.
fn version_changes_between(
    previous: &Lockfile,
    result: &Lockfile,
    lockfile_path: &Path,
) -> Vec<LockChange> {
    let versions = |lockfile: &Lockfile, short: &str| {
        lockfile
            .tools()
            .get(short)
            .into_iter()
            .flatten()
            .map(|entry| entry.version.clone())
            .unique()
            .collect::<Vec<_>>()
    };
    let shorts: BTreeSet<&String> = previous
        .tools()
        .keys()
        .chain(result.tools().keys())
        .collect();
    shorts
        .into_iter()
        .filter_map(|short| {
            let old_versions = versions(previous, short);
            let new_versions = versions(result, short);
            let old: BTreeSet<&String> = old_versions.iter().collect();
            if old == new_versions.iter().collect() {
                return None;
            }
            let backend = [result, previous].into_iter().find_map(|lockfile| {
                let entries = lockfile.tools().get(short)?;
                entries.iter().find_map(|entry| entry.backend.clone())
            });
            Some(LockChange {
                name: short.clone(),
                backend,
                lockfile: display_path(lockfile_path),
                old_versions,
                new_versions,
            })
        })
        .collect()
}

/// Config and lockfile state read before any tool is resolved.
struct LockInputs {
    config_snapshots: BTreeMap<PathBuf, Option<Vec<u8>>>,
    scoped_config_paths: BTreeSet<PathBuf>,
    lockfile_targets: indexmap::IndexMap<PathBuf, Vec<PathBuf>>,
    can_skip_generation: bool,
    generation_targets: PublicationTargets,
    initial_lockfiles: BTreeMap<PathBuf, Option<Vec<u8>>>,
}

struct LockRun<'a> {
    setup: LockSetup<'a>,
    settings: Arc<Settings>,
    toolset: &'a Toolset,
    resolve_options: &'a ResolveOptions,
    inputs: LockInputs,
    /// Config edits this run makes. They are known before any target is bound
    /// so a lockfile binds the request the config will hold afterwards.
    config_bumps: Vec<crate::toolset::outdated_info::ConfigBump>,
    /// Each version argument as a tool's short name and every spelling its
    /// request can carry: as typed, and with its alias expanded.
    argument_versions: BTreeSet<(String, String)>,
    /// What an update after an install left out of a generated lockfile
    not_known: lockfile::generate::NotKnown,
}

/// A lockfile target whose tools have been resolved but not yet written.
struct PreparedTarget {
    lockfile_path: PathBuf,
    tools: Vec<LockTool>,
    configured_selectors: Option<ToolSelectors>,
    /// Some requests that write this lockfile are unknown, see
    /// [`LockSetup::unseen_requests`].
    unseen: bool,
}

/// A target's lockfile after resolution, before binding and writing.
struct ResolvedTarget<'a> {
    guard: lockfile::transaction::GuardedLockfile<'a>,
    /// The lockfile as it was before this run.
    previous: Lockfile,
    lockfile: Lockfile,
    original_content: Option<Vec<u8>>,
    stale_tools: BTreeSet<String>,
    stale_versions: BTreeMap<String, Vec<String>>,
    results: Vec<LockTaskResult>,
    resolution_succeeded: bool,
    /// A merge's update, finished once stale versions are pruned.
    update: Option<lockfile::write::LockfileUpdate<'static>>,
}

/// A locked platform that the version a tool moves to has no build for.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, thiserror::Error)]
#[error(
    "failed to resolve {short}@{version} for {platform}; refusing to replace locked version(s) {} that support this platform",
    .locked.join(", ")
)]
pub(super) struct LostPlatform {
    /// The tool, by its name in the lockfile.
    pub short: String,
    pub version: String,
    pub platform: String,
    /// The locked versions that have the platform.
    pub locked: Vec<String>,
    /// The release is known to have no build for the platform, as opposed to a
    /// lookup that found none, which can hide another error.
    pub no_build: bool,
}

/// Why a lockfile was left as it was, when releases without a build for a locked
/// platform are the only reason: without the updates of these tools, the others can
/// be locked.
#[derive(Debug, thiserror::Error)]
#[error("{}", .0.iter().join("\n"))]
pub(super) struct LostPlatforms(pub Vec<LostPlatform>);

/// What the per-target phases accumulate for the final phases.
#[derive(Default)]
struct LockOutcome {
    has_lock_targets: bool,
    resolution_errors: Vec<String>,
    platform_regressions: Vec<LostPlatform>,
    changes: Vec<LockChange>,
    staged_writes: Vec<StagedUpgradeWrite>,
}

#[derive(Debug, Eq, PartialEq)]
enum LockTaskStatus {
    Updated,
    Unresolved,
    /// The backend found that the version has no build for the platform.
    NoBuild,
    Failed,
    ProvenanceFailed,
}

fn classify_lock_result(
    resolution_error: Option<String>,
    error_is_fatal: bool,
    applied: bool,
) -> (LockTaskStatus, Option<String>) {
    if let Some(error) = resolution_error.filter(|_| error_is_fatal) {
        (LockTaskStatus::Failed, Some(error))
    } else if applied {
        (LockTaskStatus::Updated, None)
    } else {
        (LockTaskStatus::Unresolved, None)
    }
}

/// Collects why tools were skipped so `mise lock` can explain the
/// `N skipped` summary, with one warning per tool version.
#[derive(Default)]
struct SkipWarnings {
    /// (short, version) -> platforms that failed, and the first error seen
    failures: BTreeMap<(String, String), (usize, String)>,
    unsupported: crate::lockfile::UnsupportedPlatforms,
}

impl SkipWarnings {
    fn record(
        &mut self,
        short: &str,
        version: &str,
        platform: &str,
        error: &str,
        status: crate::lockfile::LockResolutionStatus,
    ) {
        use crate::lockfile::LockResolutionStatus;
        match status {
            // An unsupported target is an expected skip unless the user named
            // the platform themselves.
            LockResolutionStatus::Unsupported => {
                debug!("{error}");
                self.unsupported.record(short, version, platform);
            }
            // Fatal errors are reported by failing the command.
            LockResolutionStatus::Required | LockResolutionStatus::Unsolvable => {}
            LockResolutionStatus::Optional
            | LockResolutionStatus::Unreachable
            | LockResolutionStatus::NotKnown => {
                self.failures
                    .entry((short.to_string(), version.to_string()))
                    .and_modify(|(count, _)| *count += 1)
                    .or_insert_with(|| (1, error.to_string()));
            }
        }
    }

    fn messages(&self) -> Vec<String> {
        self.failures
            .iter()
            .map(|((_, version), (count, error))| match count {
                1 => format!("{error} (version {version})"),
                n => format!(
                    "{error} (version {version}, and {} more platform(s))",
                    n - 1
                ),
            })
            .chain(self.unsupported.messages())
            .collect()
    }
}

fn with_platform(platforms: Vec<Platform>, platform: Platform) -> Vec<Platform> {
    let mut platforms: BTreeSet<Platform> = platforms.into_iter().collect();
    platforms.insert(platform);
    platforms.into_iter().collect()
}

static SKIP_LOCKFILES_WITHOUT_TASKS: AtomicBool = AtomicBool::new(false);

/// Held while an install generates lockfiles, see [`Lock::generate_after_install`].
static GENERATE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `mise install` does not change the configuration, so a task include it
/// cannot load must not fail it. Commands that edit the configuration
/// (`mise use`, `mise unuse`) still report it, since the lockfile has to
/// follow their edit.
pub(crate) fn skip_lockfile_updates_when_tasks_fail() {
    SKIP_LOCKFILES_WITHOUT_TASKS.store(true, Ordering::Relaxed);
}

impl Lock {
    pub(crate) async fn run(self) -> Result<()> {
        // Before anything is installed or resolved. `--sidecars` takes no platform.
        if !self.sidecars {
            self.explicit_platforms()?;
        }
        crate::install_tree::ensure_available(self.verify)?;
        if self.verify {
            crate::install_tree::request();
        }
        // Plugins decide which idiomatic version files map to their tool, so a
        // missing one must be installed before the tools to lock are known.
        // Listing sidecars is read-only, so it never installs anything.
        let mut config = Config::get().await?;
        // Checking reads the lockfile alone, so it installs nothing either.
        if !self.sidecars && !self.check {
            config = Toolset::install_config_plugins_and_reload(config, self.dry_run).await?;
            // So do those of the projects that share the lockfile. Without its plugin, a
            // tool would be locked at the version as written, such as `1`.
            if !self.global && config.monorepo_lockfile_root().is_some() {
                let union = config.monorepo_lockfile_union().await?;
                if (union.ensure_plugins_installed(&config, self.dry_run)).await? {
                    config = Config::reset().await?;
                }
            }
        }
        self.run_with_installed(None, LockfileUpdateMode::AllowLocked, config, None)
            .await
    }

    async fn native_packages(
        &self,
        config: &Config,
        snapshots: &mut BTreeMap<PathBuf, Option<Vec<u8>>>,
    ) -> Result<crate::packages::Plan> {
        use crate::packages::{Plan, lock_scopes};
        if self.sidecars || !self.tool.is_empty() || self.lockfiles.is_some() {
            return Ok(Plan::default());
        }
        // Native groups are host-specific. Tool locking still visits every
        // requested platform, including selections that exclude this host.
        let host = Platform::current();
        if self.explicit_platforms()?.is_some_and(|platforms| {
            !platforms.iter().any(|target| {
                target == &host
                    || (host.os == "linux"
                        && host.qualifier.is_none()
                        && target.os == host.os
                        && target.arch == host.arch
                        && target.libc() == Some("gnu"))
            })
        }) {
            return Ok(Plan::default());
        }
        let groups = lock_scopes(config, self.global, self.local, |tasks| {
            snapshot_task_files(tasks, snapshots)
        })
        .await?;
        if groups.is_empty() {
            return Ok(Plan::default());
        }
        if self.check {
            let mut problems = vec![];
            for group in groups {
                if let Err(err) = group.check_lock(config).await {
                    problems.push(format!("{err:#}"));
                }
            }
            if !problems.is_empty() {
                bail!("{}", problems.join("\n"));
            }
            return Ok(Plan::default());
        }
        let plan = Plan::prepare_lock(config, groups, self.get_before_date()?).await?;
        if self.show_human_status() {
            super::packages::preview(&plan, self.dry_run)?;
        }
        Ok(plan)
    }

    pub(crate) async fn generate_after_install(
        config: Arc<Config>,
        installed: &[crate::toolset::ToolVersion],
        mode: LockfileUpdateMode,
        projects: LockedProjects,
    ) -> Result<()> {
        // The generation locks block their thread and are held across awaits.
        // Concurrent installs in this process can share a thread, or even a
        // task, so a second run blocking on a lock would keep the first, which
        // holds it, from ever releasing it. Serialize them here first, awaiting
        // instead of blocking.
        let _in_process_lock = GENERATE_LOCK.lock().await;
        Self {
            projects,
            ..Self::after_install(None)
        }
        .run_with_installed(Some(installed), mode, config.clone(), None)
        .await?;
        // `mise use --path ../project/mise.toml` writes a config this directory
        // does not load, so its lockfile is generated as seen from its own.
        for path in crate::config::saved_configs_elsewhere(&config).await? {
            // The edit is saved by now, and repeating the command may find nothing
            // to do, so a failure says how to finish instead.
            if let Err(err) = Self::generate_for_config(&config, &path, installed, mode).await {
                warn!(
                    "not updating the lockfile of {}: {err:#}, run `{}`",
                    display_path(&path),
                    crate::config::lock_command(&path)
                );
            }
        }
        Ok(())
    }

    /// Generate the lockfile of `path` as seen from its own directory.
    async fn generate_for_config(
        config: &Arc<Config>,
        path: &Path,
        installed: &[crate::toolset::ToolVersion],
        mode: LockfileUpdateMode,
    ) -> Result<()> {
        // Nobody ran a command in that project, so all of this takes its trust as it is.
        let _refused = crate::config::config_file::refuse_new_trust();
        if crate::config::leave_inactive_env_lockfile(path).await? {
            return Ok(());
        }
        let Some(view) = config.seen_from_config(path).await? else {
            return Ok(());
        };
        if view.lockfile_setting() == Some(false) {
            return Ok(());
        }
        let (lockfile_path, _) =
            lockfile::lockfile_path_for_config(path, view.monorepo_lockfile_root().as_deref());
        // Checked before anything resolves, and again for every tool being
        // locked once they are known.
        if crate::config::leave_other_backends_lockfile(config, &view, path, &lockfile_path, &[])
            .await?
        {
            return Ok(());
        }
        Self::after_install(Some(BTreeSet::from([lockfile_path])))
            .run_with_installed(Some(installed), mode, view, Some((config, path)))
            .await
    }

    /// The run that follows an install or a config edit, over `lockfiles` or all
    /// of those in scope.
    fn after_install(lockfiles: Option<BTreeSet<PathBuf>>) -> Self {
        Self {
            tool: vec![],
            global: false,
            jobs: None,
            dry_run: false,
            platform: vec![],
            bump: false,
            json: true,
            local: false,
            minimum_release_age: None,
            upgrade: false,
            sidecars: false,
            check: false,
            verify: false,
            lockfiles,
            projects: Default::default(),
        }
    }

    async fn run_with_installed(
        self,
        installed: Option<&[crate::toolset::ToolVersion]>,
        mode: LockfileUpdateMode,
        config: Arc<Config>,
        // The config this command loaded and the file it edited, when `config`
        // is that file's project seen from elsewhere.
        elsewhere: Option<(&Arc<Config>, &Path)>,
    ) -> Result<()> {
        lockfile::suppress_outdated_lockfile_warning(&config);
        if self.upgrade && !self.tool.is_empty() {
            bail!("`mise lock --upgrade` cannot be combined with tool arguments");
        }
        self.reject_check_conflicts()?;
        if self.check {
            mise_util::output::ignore_closed();
        }
        if self.sidecars {
            return self.list_sidecars(&config).await;
        }
        let settings = Settings::get();
        let generate = settings.generate_lockfiles();
        let auto_prune = settings.lockfile_auto_prune;
        let before_date = self.get_before_date()?;
        let lock_resolve_options = ResolveOptions {
            before_date,
            filter_installed_versions_by_release_date: true,
            latest_versions: self.bump,
            latest_versions_for_all_requests: self.bump,
            latest_versions_for_arguments_only: false,
            use_locked_version: !self.bump,
            // Lock moving channels to their current concrete value without making
            // ordinary `latest` requests ignore an installed concrete version.
            resolve_rolling_channels: true,
            keep_moved_alias_pins: self.upgrade,
            // A missing entry is what `mise lock` adds, so the toolset resolve
            // must not warn about it. `resolve_for_lock` retries such requests.
            warn_not_in_lockfile: false,
            ..Default::default()
        };
        let monorepo_union = if !self.global
            && (self.projects != LockedProjects::Current
                || config.monorepo_lockfile_root().is_some())
        {
            // The plain union lets a sibling's request shadow the monorepo
            // root's own request for the same short, so lock treated the
            // root's entry as stale: plain `mise lock` pruned its version and
            // binding, and `mise lock --upgrade` migrated v0 lockfiles
            // without it. Lockfile maintenance needs the root-inclusive
            // variant.
            Some(config.monorepo_lockfile_union().await?)
        } else {
            None
        };
        let effective_config_files = monorepo_union
            .as_ref()
            .map(|monorepo_union| &monorepo_union.config_files)
            .unwrap_or(&config.config_files);
        if self.check {
            // The check makes no network requests. `--check` turns on offline
            // mode before the config loads (its `setting`), which keeps every
            // lookup to the cache, such as a dotnet `lts` alias, the Python a
            // pipx tool selects, a remote config include or a remote task
            // include, which is skipped when it was never fetched.
            crate::config::use_cached_remote_task_includes();
        }
        let task_load_context = crate::task::TaskLoadContext::all();
        let tasks = match config.tasks_for_lock(&task_load_context).await {
            Ok(tasks) => tasks,
            // Installing must not fail because a task include (say a private
            // git repository) is unreachable. Locking without the tasks would
            // prune the tools they declare, so leave the lockfiles as they are.
            Err(err)
                if installed.is_some() && SKIP_LOCKFILES_WITHOUT_TASKS.load(Ordering::Relaxed) =>
            {
                warn!("skipping lockfile update: failed to load tasks: {err:#}");
                return Ok(());
            }
            Err(err) => return Err(err),
        };

        // Snapshot task files and all contributing configs before resolving
        // packages, then recheck these same bytes under the publication locks.
        let mut config_snapshots = BTreeMap::new();
        snapshot_config_files(effective_config_files, &mut config_snapshots)?;
        snapshot_task_files(&tasks, &mut config_snapshots)?;
        let (packages, native_problem) = if installed.is_none() {
            match self.native_packages(&config, &mut config_snapshots).await {
                Ok(plan) => (plan, None),
                Err(err) if self.check && self.json => {
                    (crate::packages::Plan::default(), Some(err))
                }
                Err(err) => return Err(err),
            }
        } else {
            (crate::packages::Plan::default(), None)
        };
        let atomic = self.upgrade || generate || !packages.changes.is_empty();
        if !self.dry_run && !self.check && !atomic && self.lockfiles.is_none() {
            if self.tool.is_empty() {
                lockfile::migrate_monorepo_lockfiles(&config, self.upgrade)?;
            } else {
                lockfile::migrate_tool_lockfiles(&config)?;
            }
        }
        let not_checked_out = match &monorepo_union {
            Some(union) => {
                config
                    .monorepo_part_not_checked_out(&union.config_files)
                    .await
            }
            None => None,
        };
        let setup = LockSetup {
            projects: monorepo_union
                .as_ref()
                .filter(|union| union.has_other_backends()),
            not_checked_out,
            installed,
            skip_tool_config_locked: installed.is_some() && !mode.allow_locked(),
            // Only `mise lock` and `mise upgrade` allow locked files to change.
            recheck: mode.allow_locked(),
            use_absence_notes: mode == LockfileUpdateMode::Install,
            config: &config,
            generate,
            auto_prune,
            atomic,
            merge_before_pruning: !packages.changes.is_empty() && self.lockfiles.is_none(),
            effective_config_files,
            tasks: &tasks,
        };
        // The generation locks stay held until the tools are locked.
        let (inputs, generation_locks) =
            self.snapshot_inputs(&setup, &packages, config_snapshots)?;
        // `[skills]` entries are locked by a run over every tool; an install
        // records its own.
        let locks_skills = installed.is_none() && self.tool.is_empty();
        if self.check {
            let skill_problems = if locks_skills {
                crate::skills::check_declared(
                    &config,
                    effective_config_files,
                    &inputs.lockfile_targets,
                    setup.not_checked_out.is_some(),
                )?
            } else {
                vec![]
            };
            for problem in &skill_problems {
                warn!("{problem}");
            }
            let result = self.check_lockfiles(&setup, &inputs).await;
            if let Some(problem) = native_problem {
                result.wrap_err_with(|| format!("{problem:#}"))?;
                return Err(problem);
            }
            result?;
            if !skill_problems.is_empty() {
                bail!("`[skills]` is not locked as configured; run `mise lock`");
            }
            return Ok(());
        }

        let ts_owned;
        let ts = if let Some(monorepo_union) = &monorepo_union {
            let mut monorepo_ts: Toolset = monorepo_union.tool_request_set.clone().into();
            monorepo_ts
                .resolve_with_opts(&config, &lock_resolve_options)
                .await?;
            ts_owned = monorepo_ts;
            &ts_owned
        } else {
            let builder = ToolsetBuilder::new().with_resolve_options(lock_resolve_options.clone());
            ts_owned = builder.build(&config).await?;
            &ts_owned
        };

        let config_bumps = self.compute_config_bumps(&setup, &inputs);
        let argument_versions = self.argument_versions(&config).await?;
        let mut run = LockRun {
            setup,
            settings,
            toolset: ts,
            resolve_options: &lock_resolve_options,
            inputs,
            config_bumps,
            argument_versions,
            not_known: Default::default(),
        };
        let mut outcome = LockOutcome::default();

        // Resolve every target before writing any lockfile. A task tool can fail to
        // resolve just like a config-level tool, and a later failure must not leave
        // earlier environment/local/monorepo lockfiles partially updated.
        let prepared_targets = self.prepare_targets(&run).await?;
        if let Some((invocation, path)) = elsewhere {
            for target in &prepared_targets {
                if crate::config::leave_other_backends_lockfile(
                    invocation,
                    &config,
                    path,
                    &target.lockfile_path,
                    &target.tools,
                )
                .await?
                {
                    return Ok(());
                }
            }
        }
        if generate && installed.is_none() {
            self.reject_unconfigured_tool_args(&run, &prepared_targets)?;
        }
        // Skills are fetched before anything is written, so that one that cannot
        // be leaves every lockfile as it was.
        let mut skill_locks = if locks_skills {
            Some(
                crate::skills::lock_declared(
                    &config,
                    run.setup.effective_config_files,
                    &run.inputs.lockfile_targets,
                    run.setup.not_checked_out.is_some(),
                    self.bump,
                    self.get_before_date()?,
                    self.dry_run,
                )
                .await?,
            )
        } else {
            None
        };
        // The lockfiles are for the bumped config, so if another command changed it meanwhile,
        // neither may be written. Atomic runs hold these locks already. Like them, this takes all
        // of its locks at once and in order: a run that waits for one while it holds another
        // could wait for a run that does the opposite.
        let bump_locks = if !self.dry_run && !run.setup.atomic && !run.config_bumps.is_empty() {
            let lockfiles =
                PublicationTargets::capture(prepared_targets.iter().map(|t| &t.lockfile_path))?;
            let locks = crate::toolset::outdated_info::lock_for_all_bumps(
                &run.config_bumps,
                lockfiles.lock_paths(),
            )
            .await?;
            lockfiles.verify()?;
            run.inputs.generation_targets = lockfiles;
            locks
        } else {
            vec![]
        };
        for target in prepared_targets {
            self.lock_target(&run, &mut outcome, target).await?;
        }

        if !skill_locks
            .as_ref()
            .is_some_and(crate::skills::SkillLocks::declares)
        {
            self.report_no_lock_targets(&run, &outcome)?;
        }
        let deferred_config_bumps = self.plan_config_bumps(&run).await?;
        drop(bump_locks);

        let LockOutcome {
            resolution_errors,
            platform_regressions,
            changes,
            mut staged_writes,
            ..
        } = outcome;
        if !resolution_errors.is_empty() {
            let regressions = platform_regressions.iter().map(ToString::to_string);
            bail!("{}", regressions.chain(resolution_errors).join("\n"));
        }
        if !platform_regressions.is_empty() {
            let known = platform_regressions.iter().all(|lost| lost.no_build);
            let lost = LostPlatforms(platform_regressions);
            return Err(if known { lost.into() } else { err!("{lost}") });
        }

        // Format upgrades are committed as a batch only after every target has
        // resolved and bound successfully. This also keeps legacy monorepo
        // lockfiles untouched on failure.
        if !self.dry_run && atomic {
            // Skill entries are published with the tools', all or none.
            if let Some(skill_locks) = &mut skill_locks {
                self.stage_skills(&run, skill_locks, &mut staged_writes)?;
            }
            self.publish_staged_writes(&run, &staged_writes, &deferred_config_bumps, &packages)?;
        }

        if let Some(skill_locks) = skill_locks {
            // Writing skills takes each lockfile's lock for itself.
            drop(generation_locks);
            skill_locks.write()?;
        }

        if self.json && installed.is_none() {
            // Tool names and backends can spell URL credentials.
            let changes = redact_json(serde_json::to_value(&changes)?);
            miseprintln!("{}", serde_json::to_string_pretty(&changes)?);
        }

        Ok(())
    }

    /// Read the config and lockfile inputs this run depends on, and take the
    /// generation locks so nothing changes between that read and publication.
    fn snapshot_inputs(
        &self,
        setup: &LockSetup<'_>,
        packages: &crate::packages::Plan,
        config_snapshots: BTreeMap<PathBuf, Option<Vec<u8>>>,
    ) -> Result<(LockInputs, Vec<fslock::LockFile>)> {
        let config = setup.config;
        let scoped_config_paths = match setup.installed {
            Some(installed) => self.config_paths_after_install(
                config,
                setup.effective_config_files,
                setup.tasks,
                installed,
            ),
            None => self.config_paths_in_lock_scope(config, setup.effective_config_files),
        };
        let mut lockfile_targets =
            self.get_lockfile_targets(config, setup.effective_config_files, &scoped_config_paths);
        if setup.skip_tool_config_locked {
            lockfile_targets.retain(|lockfile_path, config_paths| {
                let locked =
                    lockfile::locked_by_tool_config(setup.effective_config_files, config_paths);
                if locked {
                    debug!(
                        "not updating {}: tool_config.locked",
                        display_path(lockfile_path)
                    );
                }
                !locked
            });
        }
        let migration_inputs = self.monorepo_migration_paths(setup);
        let can_skip_generation = setup.generate
            && setup.installed.is_some_and(|versions| versions.is_empty())
            && !self.upgrade
            && !self.bump
            && self.tool.is_empty()
            && self.platform.is_empty()
            && migration_inputs.is_empty()
            && distinct_lockfile_targets(lockfile_targets.keys());
        // Hold lockfile locks from the initial read through publication and GC.
        // Otherwise another process can publish a graph after our stale GC scan.
        let generation_lock_paths: BTreeSet<PathBuf> =
            if setup.atomic && !self.dry_run && !self.check {
                lockfile_targets
                    .keys()
                    .cloned()
                    .chain(packages.paths().map(Path::to_path_buf))
                    .chain(config_snapshots.keys().cloned())
                    .chain(
                        migration_inputs
                            .iter()
                            .flat_map(|(source, target)| [source.clone(), target.clone()]),
                    )
                    .collect()
            } else {
                BTreeSet::new()
            };
        let generation_targets = PublicationTargets::capture(generation_lock_paths)?;
        let mut generation_locks = Vec::new();
        for path in generation_targets.lock_paths() {
            generation_locks.push(crate::lock_file::LockFile::new(&path).lock()?);
        }
        generation_targets.verify()?;
        let package_paths: Vec<_> = packages.paths().map(Path::to_path_buf).collect();
        let initial_lockfiles = lockfile_targets
            .keys()
            .chain(package_paths.iter())
            .chain(
                migration_inputs
                    .iter()
                    .flat_map(|(source, target)| [source, target]),
            )
            .map(|path| Ok((path.clone(), read_optional_file(path)?)))
            .collect::<Result<BTreeMap<_, _>>>()?;
        Ok((
            LockInputs {
                config_snapshots,
                scoped_config_paths,
                lockfile_targets,
                can_skip_generation,
                generation_targets,
                initial_lockfiles,
            },
            generation_locks,
        ))
    }

    /// Resolve the tools for every lockfile target, skipping targets that
    /// have nothing to do for an install-triggered run.
    async fn prepare_targets(&self, run: &LockRun<'_>) -> Result<Vec<PreparedTarget>> {
        let config = run.setup.config;
        let installed = run.setup.installed;
        let collection_context = LockCollectionContext {
            config,
            projects: run.setup.projects,
            toolset: run.toolset,
            config_files: run.setup.effective_config_files,
            tasks: run.setup.tasks,
            resolve_options: run.resolve_options,
            after_install: installed.is_some(),
        };
        let mut prepared_targets = Vec::with_capacity(run.inputs.lockfile_targets.len());
        for (lockfile_path, config_paths) in &run.inputs.lockfile_targets {
            if installed.is_some()
                && !lockfile::generate::has_previous_file(config, lockfile_path)
                && (!config.lockfile_creation_enabled()
                    || installed.is_some_and(|versions| {
                        !versions.is_empty()
                            && versions.iter().all(|tv| {
                                tv.request
                                    .source()
                                    .path()
                                    .is_none_or(crate::config::is_global_config)
                            })
                    })
                    || !config_paths
                        .iter()
                        .any(|p| !crate::config::is_global_config(p)))
            {
                continue;
            }
            // A deferred migration has not yet copied live child stubs into
            // the shared file. Use their rebased paths for both passes.
            let merged = (run.setup.merge_before_pruning
                && config.monorepo_lockfile_root().is_some())
            .then(|| self.read_lockfile(run, lockfile_path))
            .transpose()?;
            let mut tools = self
                .get_tools_to_lock(
                    &collection_context,
                    lockfile_path,
                    config_paths,
                    merged.as_ref(),
                )
                .await?;
            if self.bump {
                keep_locked_over_downgrade(&collection_context, &mut tools).await?;
            }
            if let Some(installed) = installed {
                for (_, tv) in &mut tools {
                    if let Some(actual) = installed.iter().find(|actual| {
                        actual.ba().full() == tv.ba().full()
                            && request_matches(&actual.request, &tv.request)
                            && (actual.request.source() == tv.request.source()
                                || lockfile::lockfile_path_for_tool_source(
                                    config,
                                    actual.request.source(),
                                )
                                .is_some_and(|(path, _)| {
                                    lockfile::same_file_path(&path, lockfile_path)
                                }))
                    }) {
                        // A tool declared in several files that write this
                        // lockfile has one entry per file but only the winning
                        // request is installed. An equal request installs the
                        // same version, so each entry takes it and keeps its
                        // own source. A declaration that writes another
                        // lockfile was not upgraded and keeps its pin.
                        let source = tv.request.source().clone();
                        let declared = std::mem::replace(tv, actual.clone());
                        tv.request.set_source(source);
                        tv.request.copy_platform_options(&declared.request);
                        tv.strip_install_path_identity();
                    }
                }
                if tools.is_empty() && !lockfile::lockfile_exists(lockfile_path) {
                    continue;
                }
            }
            let cli_versions: Vec<_> = self
                .tool
                .iter()
                .filter_map(|tool| Some((tool.ba.full(), tool.tvr.as_ref()?.version())))
                .collect();
            reject_unverified_versions(&tools, &cli_versions)?;
            // After an install, only what it installed was checked: an option of another tool,
            // which was installed before, is not this command's to refuse.
            if installed.is_none() {
                for (_, tv) in &tools {
                    crate::backend::check_request_options(tv.backend()?.as_ref(), &tv.request)?;
                }
            }
            for (_, tv) in &tools {
                tv.ba()
                    .warn_if_locked_backend_superseded(
                        &tv.version,
                        tv.request.lockfile_owner_source(),
                        tv.request.options().opts.contains_key("checksum"),
                    )
                    .await;
            }
            let unseen = run.setup.unseen_requests(lockfile_path);
            if let Some(reason) = &unseen {
                // Someone running `mise lock` expects it to prune.
                let message = format!(
                    "not pruning {}: {reason}, so some of its tools are unknown",
                    display_path(lockfile_path)
                );
                if installed.is_none() {
                    warn!("{message}");
                } else {
                    debug!("{message}");
                }
            }
            let unseen = unseen.is_some();
            let configured_selectors = (!unseen)
                .then(|| {
                    self.configured_tool_selectors_for_target(
                        config,
                        &tools,
                        lockfile_path,
                        config_paths,
                        run.setup.effective_config_files,
                        merged.as_ref(),
                    )
                })
                .flatten();
            prepared_targets.push(PreparedTarget {
                lockfile_path: lockfile_path.clone(),
                tools,
                configured_selectors,
                unseen,
            });
        }
        Ok(prepared_targets)
    }

    /// Read the lockfile as this run sees it before changing it.
    fn read_lockfile(&self, run: &LockRun<'_>, lockfile_path: &Path) -> Result<Lockfile> {
        if run.setup.generate || run.setup.merge_before_pruning {
            lockfile::generate::read_previous(
                run.setup.config,
                lockfile_path,
                self.upgrade,
                run.setup.installed.is_some() || !self.tool.is_empty(),
            )
        } else {
            Lockfile::read(lockfile_path)
        }
    }

    /// Generate mode locks what configuration declares, so a tool argument is a
    /// selector over those tools. One that selects nothing would otherwise be
    /// dropped without a word, leaving a missing or empty lockfile.
    fn reject_unconfigured_tool_args(
        &self,
        run: &LockRun<'_>,
        targets: &[PreparedTarget],
    ) -> Result<()> {
        let missing: Vec<String> = self
            .tool
            .iter()
            .filter(|arg| {
                !check::names_pinned_tool(
                    &arg.ba,
                    run.setup.config,
                    run.setup.effective_config_files,
                    targets.iter().map(|target| target.lockfile_path.as_path()),
                )
            })
            .filter(|arg| {
                !targets.iter().flat_map(|t| &t.tools).any(|(ba, _)| {
                    (!arg.ba.short.contains(':') && arg.ba.short == ba.short)
                        || arg.ba.full() == ba.full()
                })
            })
            .map(|arg| redact_url_credentials_in_arg(&arg.ba.to_string()).into_owned())
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        // --local has no global equivalent, so it is not sent to global scope.
        let hint = if !self.global && !self.local && self.global_config_declares_tools(run.toolset)
        {
            "Run `mise lock --global` for tools in global config, or add it with `mise use`"
        } else {
            "Add it with `mise use`, or remove it from the arguments"
        };
        bail!(
            "cannot lock {}: not configured in this project. {hint}",
            missing.join(", ")
        );
    }

    /// Handle one prepared target, dispatching on what there is to do for it.
    async fn lock_target(
        &self,
        run: &LockRun<'_>,
        outcome: &mut LockOutcome,
        target: PreparedTarget,
    ) -> Result<()> {
        if target
            .configured_selectors
            .as_ref()
            .is_some_and(|(configured_tools, _)| !configured_tools.is_empty())
        {
            outcome.has_lock_targets = true;
        }

        if target.tools.is_empty() {
            // `tools` can be empty either because config has no tools, or because a filter excludes all.
            // For unfiltered runs (`mise lock`), this means "prune all stale lockfile entries".
            return if self.dry_run {
                self.dry_run_empty_target(run, outcome, &target)
            } else {
                self.prune_empty_target(run, outcome, &target)
            };
        }
        outcome.has_lock_targets = true;

        let target_platforms =
            self.target_platforms(&target.lockfile_path, run.setup.installed.is_some())?;
        self.announce_target(&target, &target_platforms)?;

        if self.dry_run {
            return self
                .dry_run_target(run, outcome, &target, &target_platforms)
                .await;
        }
        self.generate_target(run, outcome, &target, &target_platforms)
            .await
    }

    fn dry_run_empty_target(
        &self,
        run: &LockRun<'_>,
        outcome: &mut LockOutcome,
        target: &PreparedTarget,
    ) -> Result<()> {
        let PreparedTarget {
            lockfile_path,
            tools,
            configured_selectors,
            unseen,
        } = target;
        let lockfile = self.read_lockfile(run, lockfile_path)?;
        self.report_lockfile_format(lockfile_path, &lockfile, true)?;
        // A target that keeps what it does not see changes no version here.
        if self.json && !unseen {
            outcome
                .changes
                .extend(self.compute_version_changes(&lockfile, tools, lockfile_path));
        }
        let stale_tools = self.stale_entries_if_pruned(&lockfile, configured_selectors.as_ref());
        self.show_stale_prune_message(lockfile_path, &stale_tools, true)?;
        if !stale_tools.is_empty() {
            outcome.has_lock_targets = true;
        }
        Ok(())
    }

    fn prune_empty_target(
        &self,
        run: &LockRun<'_>,
        outcome: &mut LockOutcome,
        target: &PreparedTarget,
    ) -> Result<()> {
        let PreparedTarget {
            lockfile_path,
            tools,
            configured_selectors,
            unseen,
        } = target;
        let atomic = run.setup.atomic;
        let guard = lockfile::transaction::GuardedLockfile::lock(
            lockfile_path,
            Some(&run.inputs.generation_targets),
        )?;
        let original_content = read_optional_file(lockfile_path)?;
        let mut lockfile = if run.setup.atomic {
            self.read_lockfile(run, lockfile_path)?
        } else {
            guard.read()?
        };
        if self.json && !unseen {
            outcome
                .changes
                .extend(self.compute_version_changes(&lockfile, tools, lockfile_path));
        }
        let pruned_tools =
            self.prune_stale_entries_if_needed(&mut lockfile, configured_selectors.as_ref());
        // A stub that is not checked out looks like a deleted one.
        let pruned_stubs = !unseen && lockfile.retain_live_tool_stubs(lockfile_path);
        let format_changed = if self.upgrade {
            if lockfile.tools().is_empty() || !run.setup.auto_prune {
                self.prepare_lockfile_format(lockfile_path, &mut lockfile)
            } else {
                bail!(
                    "cannot upgrade {} because no configured tools were resolved",
                    display_path(lockfile_path)
                );
            }
        } else {
            self.report_lockfile_format(lockfile_path, &lockfile, false)?;
            false
        };
        if format_changed || !pruned_tools.is_empty() || pruned_stubs {
            if atomic {
                outcome.staged_writes.push(StagedUpgradeWrite {
                    path: lockfile_path.clone(),
                    original_content,
                    lockfile,
                    summary: None,
                    format_changed,
                    stale_tools: pruned_tools.clone(),
                    stale_versions: BTreeMap::new(),
                });
            } else {
                guard.write(&lockfile)?;
            }
            if !atomic {
                self.show_stale_prune_message(lockfile_path, &pruned_tools, false)?;
            }
            outcome.has_lock_targets = true;
        }
        Ok(())
    }

    // Keep the requested dry-run plan and structured output separate from
    // routine status messages. --quiet is used by scripts that only want errors.
    fn show_human_status(&self) -> bool {
        !self.json && (self.dry_run || !Settings::get().quiet)
    }

    fn announce_target(
        &self,
        target: &PreparedTarget,
        target_platforms: &[Platform],
    ) -> Result<()> {
        if !self.show_human_status() {
            return Ok(());
        }
        miseprintln!(
            "{} Targeting {} platform(s) for {}: {}",
            style("→").cyan(),
            target_platforms.len(),
            style(display_path(&target.lockfile_path)).cyan(),
            target_platforms
                .iter()
                .map(|p| p.to_key())
                .collect::<Vec<_>>()
                .join(", ")
        );

        miseprintln!(
            "{} Processing {} tool(s): {}",
            style("→").cyan(),
            target.tools.len(),
            target
                .tools
                .iter()
                .map(|(ba, tv)| format!("{}@{}", redact_output(&ba.short), tv.version))
                .collect::<Vec<_>>()
                .join(", ")
        );
        Ok(())
    }

    /// Resolve a target the way `generate_target` does, into a copy of its
    /// lockfile, and report what writing it would change.
    async fn dry_run_target(
        &self,
        run: &LockRun<'_>,
        outcome: &mut LockOutcome,
        target: &PreparedTarget,
        target_platforms: &[Platform],
    ) -> Result<()> {
        let PreparedTarget {
            lockfile_path,
            tools,
            configured_selectors,
            unseen,
        } = target;
        let unseen = *unseen;
        let lockfile = self.read_lockfile(run, lockfile_path)?;
        let mut resolved = lockfile.clone();
        // A merge drops stale tools, and the conda records only they name,
        // before it resolves: the pins it checks are the ones left.
        if !run.setup.generate {
            self.prune_stale_entries_if_needed(&mut resolved, configured_selectors.as_ref());
        }
        let (resolvable, withheld) = Self::without_unrecorded_locked_pins(run, tools).await;
        let (results, resolution_errors, update) = self
            .resolve_into_lockfile(
                run,
                &resolvable,
                target_platforms,
                &mut resolved,
                &withheld,
                unseen,
            )
            .await
            .map_err(|error| lockfile::write::in_lockfile(error, lockfile_path))?;
        // A merge that keeps what it does not see still drops the entries that
        // a request moves off, which takes binding the requests first.
        let mut written = resolved.clone();
        if unseen && !run.setup.generate {
            self.bind_requests(run, &mut written, &resolvable, target_platforms);
            written.remove_moved_entries(&lockfile);
        }
        if let Some(update) = update {
            // Check the result against what the run would write, with stale
            // tools and stale versions dropped.
            let mut pruned = written.clone();
            self.prune_stale_entries_if_needed(&mut pruned, configured_selectors.as_ref());
            if !unseen {
                self.prune_stale_versions(&mut pruned, &resolvable, target_platforms)?;
            }
            update
                .finish(&pruned)
                .map_err(|error| lockfile::write::in_lockfile(error, lockfile_path))?;
        }
        outcome.resolution_errors.extend(resolution_errors);
        let stale_versions = if unseen {
            BTreeMap::new()
        } else {
            self.stale_versions_if_pruned(&lockfile, &resolvable)
        };
        let replaced = self.replaced_versions(
            &lockfile,
            &resolved,
            &resolvable,
            target_platforms,
            &stale_versions,
            unseen,
        );
        outcome
            .platform_regressions
            .extend(self.platform_regression_errors(&resolved, &replaced, &results));
        if run.setup.generate {
            outcome
                .platform_regressions
                .extend(self.generated_platform_regression_errors(
                    &lockfile,
                    &resolved,
                    &resolvable,
                    target_platforms,
                    &replaced,
                ));
        }
        if !self.json {
            let lines = dry_run::entry_changes(
                &lockfile,
                &resolved,
                &resolvable,
                target_platforms,
                &stale_versions,
            );
            dry_run::show(&lines)?;
        }
        self.report_lockfile_format(lockfile_path, &lockfile, true)?;
        if self.json {
            outcome.changes.extend(if unseen {
                version_changes_between(&lockfile, &written, lockfile_path)
            } else {
                self.compute_version_changes(&lockfile, tools, lockfile_path)
            });
        }
        if self.is_unfiltered_lock_run() {
            let stale_tools =
                self.stale_entries_if_pruned(&lockfile, configured_selectors.as_ref());
            self.show_stale_prune_message(lockfile_path, &stale_tools, true)?;
        }
        self.show_stale_version_prune_message(lockfile_path, &stale_versions, true)?;
        Ok(())
    }

    /// Resolve `tools` on `target_platforms` into `lockfile`, as this run
    /// writes them. `withheld` tools keep the entries `lockfile` has for them. Returns each platform entry's result,
    /// the errors that fail the run, and, for a merge, the update to finish
    /// ([`lockfile::write::LockfileUpdate::finish`]) once stale versions are
    /// pruned. A generated lockfile is finished here.
    async fn resolve_into_lockfile(
        &self,
        run: &LockRun<'_>,
        tools: &[LockTool],
        target_platforms: &[Platform],
        lockfile: &mut Lockfile,
        withheld: &BTreeSet<String>,
        unseen: bool,
    ) -> Result<(
        Vec<LockTaskResult>,
        Vec<String>,
        Option<lockfile::write::LockfileUpdate<'static>>,
    )> {
        if !run.setup.generate {
            let (results, errors, update) = self
                .process_tools(&run.settings, tools, target_platforms, lockfile)
                .await?;
            return Ok((results, errors, Some(update)));
        }
        let retained = lockfile::generate::Retained {
            unselected: !self.tool.is_empty() || !run.setup.auto_prune,
            withheld,
            task_file_skipped: unseen,
            // Generate mode reports no resolution errors, so `--upgrade`
            // raises the revision of what this writes.
            lockfile_version: (self.upgrade && lockfile.needs_upgrade())
                .then_some(lockfile::CURRENT_LOCKFILE_VERSION),
            config: Some(run.setup.config),
            after_install: run.setup.installed.is_some(),
            recheck: run.setup.recheck,
            use_absence_notes: run.setup.use_absence_notes,
            not_known: Some(&run.not_known),
            refresh_rolling: self.bump,
        };
        *lockfile = lockfile::generate::generate(
            lockfile,
            tools,
            target_platforms,
            retained,
            self.platform_selection(&run.settings)?,
            crate::jobs::resolve(run.settings.jobs, self.jobs),
            run.setup.installed.unwrap_or_default(),
        )
        .await?;
        Ok((Vec::new(), Vec::new(), None))
    }

    /// After an install, drop the tools whose config sets `tool_config.locked`
    /// and that locked resolution rejects as not in the lockfile. Installing
    /// another tool must not author that entry; only an explicit `mise lock`
    /// does. Returns the tools to lock and the shorts that were withheld.
    async fn without_unrecorded_locked_pins(
        run: &LockRun<'_>,
        tools: &[LockTool],
    ) -> (Vec<LockTool>, BTreeSet<String>) {
        if run.setup.installed.is_none() {
            return (tools.to_vec(), BTreeSet::new());
        }
        let options = ResolveOptions {
            use_locked_version: true,
            ..Default::default()
        };
        let mut withheld = BTreeSet::new();
        let mut kept = Vec::new();
        for tool in tools {
            let (ba, tv) = tool;
            if tv.request.tool_config_locked(run.setup.config, true)
                && tv
                    .request
                    .resolve(run.setup.config, &options)
                    .await
                    .as_ref()
                    .err()
                    .is_some_and(crate::errors::Error::is_not_in_lockfile)
            {
                debug!(
                    "not locking {}@{}: tool_config.locked requires `mise lock`",
                    ba.short, tv.version
                );
                withheld.insert(ba.short.clone());
            } else {
                kept.push(tool.clone());
            }
        }
        (kept, withheld)
    }

    /// Resolve a target's tools into its lockfile, then bind and write it.
    async fn generate_target(
        &self,
        run: &LockRun<'_>,
        outcome: &mut LockOutcome,
        target: &PreparedTarget,
        target_platforms: &[Platform],
    ) -> Result<()> {
        let PreparedTarget {
            lockfile_path,
            tools,
            configured_selectors,
            unseen,
        } = target;
        let unseen = *unseen;
        let generate = run.setup.generate;
        // Process tools and update lockfile
        let guard = lockfile::transaction::GuardedLockfile::lock(
            lockfile_path,
            Some(&run.inputs.generation_targets),
        )?;
        let original_content = read_optional_file(lockfile_path)?;
        let mut lockfile = if run.setup.atomic {
            self.read_lockfile(run, lockfile_path)?
        } else {
            guard.read()?
        };
        let previous = lockfile.clone();
        let (tools, withheld) = Self::without_unrecorded_locked_pins(run, tools).await;
        let tools = &tools;
        if !self.upgrade {
            self.report_lockfile_format(lockfile_path, &lockfile, false)?;
        }
        // A stub that is not checked out looks like a deleted one.
        let pruned_stubs = !unseen && lockfile.retain_live_tool_stubs(lockfile_path);
        // What an unseen request keeps is only known once the tools are resolved.
        if self.json && !unseen {
            outcome
                .changes
                .extend(self.compute_version_changes(&lockfile, tools, lockfile_path));
        }
        let stale_tools = if generate {
            self.stale_entries_if_pruned(&lockfile, configured_selectors.as_ref())
        } else {
            self.prune_stale_entries_if_needed(&mut lockfile, configured_selectors.as_ref())
        };
        // Compute stale versions BEFORE process_tools so provenance checks can
        // compare against old version entries. Actual pruning happens after.
        let stale_versions = if unseen {
            BTreeMap::new()
        } else {
            self.stale_versions_if_pruned(&lockfile, tools)
        };

        // Short-circuit before graph population: unchanged generate-mode auto-lock
        // must not open sidecars or require uv on a hot install.
        // No new installation result can override the cached artifacts here.
        // Keep unchanged files out of the mutation/rollback set, but leave them
        // in initial_lockfiles so publication still checks concurrent edits.
        if run.inputs.can_skip_generation
            && !pruned_stubs
            && original_content.is_some()
            && lockfile::generate::is_current(
                &lockfile,
                tools,
                target_platforms,
                run.setup.auto_prune,
            )?
        {
            debug!(
                "lockfile {} is already current",
                display_path(lockfile_path)
            );
            return Ok(());
        }

        let (results, resolution_errors, update) = self
            .resolve_into_lockfile(
                run,
                tools,
                target_platforms,
                &mut lockfile,
                &withheld,
                unseen,
            )
            .await
            .map_err(|error| lockfile::write::in_lockfile(error, lockfile_path))?;
        let resolution_succeeded = resolution_errors.is_empty();
        outcome.resolution_errors.extend(resolution_errors);

        let replaced = self.replaced_versions(
            &previous,
            &lockfile,
            tools,
            target_platforms,
            &stale_versions,
            unseen,
        );
        let mut platform_regressions =
            self.platform_regression_errors(&lockfile, &replaced, &results);
        if generate {
            platform_regressions.extend(self.generated_platform_regression_errors(
                &previous,
                &lockfile,
                tools,
                target_platforms,
                &replaced,
            ));
        }
        // The new version is installed. That mise can't tell whether another platform has it,
        // which is a warning, must not fail the install.
        let not_known = std::mem::take(&mut *run.not_known.lock().unwrap());
        platform_regressions.retain(|lost| {
            !not_known.contains(&(
                lost.short.clone(),
                lost.version.clone(),
                lost.platform.clone(),
            ))
        });
        if !platform_regressions.is_empty() {
            outcome.platform_regressions.extend(platform_regressions);
            return Ok(());
        }

        self.bind_and_write_target(
            run,
            outcome,
            target,
            tools,
            target_platforms,
            ResolvedTarget {
                guard,
                previous,
                lockfile,
                original_content,
                stale_tools,
                stale_versions,
                results,
                resolution_succeeded,
                update,
            },
        )
        .await
    }

    /// Bind requests, populate language-specific locks and write (or stage)
    /// a target's resolved lockfile.
    async fn bind_and_write_target(
        &self,
        run: &LockRun<'_>,
        outcome: &mut LockOutcome,
        target: &PreparedTarget,
        tools: &[LockTool],
        target_platforms: &[Platform],
        resolved: ResolvedTarget<'_>,
    ) -> Result<()> {
        let PreparedTarget {
            lockfile_path,
            unseen,
            ..
        } = target;
        let ResolvedTarget {
            guard,
            previous,
            mut lockfile,
            original_content,
            stale_tools,
            stale_versions,
            results,
            resolution_succeeded,
            update,
        } = resolved;
        let generate = run.setup.generate;
        let atomic = run.setup.atomic;

        let format_changed = self.upgrade && lockfile.needs_upgrade() && resolution_succeeded;
        if format_changed {
            self.prepare_lockfile_format(lockfile_path, &mut lockfile);
            if !self.bind_requests(run, &mut lockfile, tools, target_platforms) {
                bail!(
                    "cannot upgrade {} because not every request binding was resolved",
                    display_path(lockfile_path)
                );
            }
        } else {
            self.bind_requests(run, &mut lockfile, tools, target_platforms);
        }
        let graph_tools = lockfile::generate::tools_on_platforms(tools, target_platforms);
        Box::pin(lockfile::generate::populate_uv_locks(
            run.setup.config,
            &mut lockfile,
            &graph_tools,
            self.bump,
            run.setup.installed.is_some(),
            !self.tool.is_empty(),
        ))
        .await?;
        if !generate || self.bump || format_changed {
            // A package whose pins disagree may have had a request's entry
            // withheld, so it gets a graph only for a request whose entry (same
            // version, backend and options) is in the lockfile. The pins are
            // the package's under every tool key: a new alias of it has no
            // entries of its own, and its entry was withheld too.
            let aube_tools = graph_tools
                .iter()
                .filter(|(ba, tv)| {
                    let backend_name = ba.stored_full();
                    let package = lockfile
                        .package_entries(Some(backend_name.as_str()))
                        .unwrap_or_default();
                    if !lockfile::package_pins_disagree(&package) {
                        return true;
                    }
                    let Some(entries) = lockfile.tools_for(&ba.short) else {
                        return false;
                    };
                    let Ok(options) = tv.backend().and_then(|backend| {
                        backend.locked_options(
                            &tv.request,
                            &crate::backend::platform_target::PlatformTarget::from_current(),
                        )
                    }) else {
                        return true;
                    };
                    entries.iter().any(|entry| {
                        entry.version == tv.version
                            && entry.backend.as_deref().is_none_or(|b| b == backend_name)
                            && entry.options == options
                    })
                })
                .cloned()
                .collect::<Vec<_>>();
            Box::pin(lockfile::generate::populate_aube_locks(
                run.setup.config,
                &mut lockfile,
                &aube_tools,
                None,
                self.bump,
            ))
            .await?;
        }
        // An install records the provenance it verified; `mise lock` checks the
        // graphs it records the same way, so the first install leaves the
        // lockfile as it is.
        if run.setup.installed.is_none() {
            Box::pin(lockfile::generate::record_npm_provenance(
                run.setup.config,
                &mut lockfile,
                &graph_tools,
            ))
            .await?;
        }

        // Prune stale versions AFTER provenance checks complete
        if !generate {
            if *unseen {
                // A merge keeps what it does not see, but not the entry that
                // a request moved off.
                lockfile.remove_moved_entries(&previous);
            } else {
                self.prune_stale_versions(&mut lockfile, tools, target_platforms)?;
            }
        }
        if self.json && *unseen {
            outcome
                .changes
                .extend(version_changes_between(&previous, &lockfile, lockfile_path));
        }
        // A conda package record replaced under an entry the merge keeps,
        // such as a configured version whose refresh failed, leaves the
        // lockfile as it was too.
        if let Some(update) = update {
            update
                .finish(&lockfile)
                .map_err(|error| lockfile::write::in_lockfile(error, lockfile_path))?;
        }
        let successful = results
            .iter()
            .filter(|result| matches!(result.status, LockTaskStatus::Updated))
            .count();
        let skipped = results.len() - successful;
        if atomic {
            outcome.staged_writes.push(StagedUpgradeWrite {
                path: lockfile_path.clone(),
                original_content,
                lockfile,
                summary: (!generate).then_some((successful, skipped)),
                format_changed,
                stale_tools,
                stale_versions,
            });
        } else {
            // Normal lock runs preserve successful updates even if another
            // target reports a non-regressing resolution error.
            guard.write(&lockfile)?;
            // Only report a prune once the lockfile is on disk.
            self.show_stale_prune_message(lockfile_path, &stale_tools, false)?;
            self.show_stale_version_prune_message(lockfile_path, &stale_versions, false)?;
        }

        // Print summaries for normal writes now. Upgrade summaries are
        // deferred with their writes until every target succeeds.
        if self.show_human_status() && !atomic {
            miseprintln!(
                "{} Updated {} platform entries ({} skipped)",
                style("✓").green(),
                successful,
                skipped
            );
            miseprintln!(
                "{} Lockfile written to {}",
                style("✓").green(),
                style(display_path(lockfile_path)).cyan()
            );
        }
        Ok(())
    }

    fn report_no_lock_targets(&self, run: &LockRun<'_>, outcome: &LockOutcome) -> Result<()> {
        if !outcome.has_lock_targets && self.show_human_status() {
            // --local asks for mise.local.lock specifically, and there is no global
            // equivalent, so don't redirect that run to global scope.
            if !self.global && !self.local && self.global_config_declares_tools(run.toolset) {
                miseprintln!(
                    "{} No tools configured to lock in this project, but global config declares tools. Run {} to lock those.",
                    style("!").yellow(),
                    style("mise lock --global").cyan()
                );
            } else {
                miseprintln!("{} No tools configured to lock", style("!").yellow());
            }
        }
        Ok(())
    }

    async fn argument_versions(&self, config: &Config) -> Result<BTreeSet<(String, String)>> {
        let mut versions = BTreeSet::new();
        // Only the last argument naming a tool decides its request.
        let mut last: Vec<&ToolArg> = Vec::new();
        for arg in &self.tool {
            last.retain(|prev| prev.ba.short != arg.ba.short);
            if arg.tvr.is_some() {
                last.push(arg);
            }
        }
        for arg in last {
            let Some(tvr) = &arg.tvr else { continue };
            let version = tvr.version();
            if let Some(backend) = crate::backend::get(&arg.ba) {
                let expanded = config.resolve_alias(&backend, &version).await?;
                versions.insert((arg.ba.short.clone(), expanded));
            }
            versions.insert((arg.ba.short.clone(), version));
        }
        Ok(versions)
    }

    /// The config edits for a specific version that doesn't match the current
    /// prefix (e.g., `mise lock tiny@3.0.1` when config has `tiny = "2"`).
    /// None under --bump, which is documented to leave config files untouched.
    fn compute_config_bumps(
        &self,
        setup: &LockSetup<'_>,
        inputs: &LockInputs,
    ) -> Vec<crate::toolset::outdated_info::ConfigBump> {
        if self.bump {
            return Vec::new();
        }
        // The last argument naming a tool decides its request, so an earlier
        // argument's bump must not survive a later one that needs none.
        let mut tool_versions: Vec<(String, String)> = Vec::new();
        for t in &self.tool {
            tool_versions.retain(|(short, _)| short != &t.ba.short);
            if let Some(tvr) = &t.tvr {
                tool_versions.push((t.ba.short.clone(), tvr.version()));
            }
        }
        let refs: Vec<(&str, &str)> = tool_versions
            .iter()
            .map(|(n, v)| (n.as_str(), v.as_str()))
            .collect();
        crate::toolset::outdated_info::compute_config_bumps_for_paths(
            setup.config,
            &refs,
            &inputs.scoped_config_paths,
        )
    }

    /// Apply (or preview) the planned config bumps.
    /// Returns the bumps that atomic runs apply later with their lockfile writes.
    async fn plan_config_bumps(
        &self,
        run: &LockRun<'_>,
    ) -> Result<Vec<crate::toolset::outdated_info::ConfigBump>> {
        let mut deferred_config_bumps = Vec::new();
        if !run.config_bumps.is_empty() {
            let bumps = &run.config_bumps;
            if self.dry_run {
                if !self.json {
                    for bump in bumps {
                        miseprintln!(
                            "Would update {} from {} to {} in {}",
                            redact_output(&bump.tool_name),
                            bump.old_version,
                            bump.new_version,
                            display_path(&bump.config_path)
                        );
                    }
                }
            } else if run.setup.atomic {
                deferred_config_bumps = bumps.clone();
            } else {
                crate::toolset::outdated_info::write_config_bumps(bumps).await?;
            }
        }
        Ok(deferred_config_bumps)
    }

    /// Commit every staged write, deferred config bump and monorepo migration
    /// as one transaction, rolling all of it back if any step fails.
    /// Put the skill entries into the lockfiles waiting to be published, adding
    /// the ones that only skills change.
    fn stage_skills(
        &self,
        run: &LockRun<'_>,
        skill_locks: &mut crate::skills::SkillLocks,
        staged_writes: &mut Vec<StagedUpgradeWrite>,
    ) -> Result<()> {
        for path in skill_locks.lockfiles() {
            if let Some(staged) = staged_writes.iter_mut().find(|s| s.path == path) {
                skill_locks.stage(&path, &mut staged.lockfile);
                continue;
            }
            let original_content = read_optional_file(&path)?;
            let mut lockfile = self.read_lockfile(run, &path)?;
            if skill_locks.stage(&path, &mut lockfile) {
                staged_writes.push(StagedUpgradeWrite {
                    path,
                    original_content,
                    lockfile,
                    summary: None,
                    format_changed: false,
                    stale_tools: BTreeSet::new(),
                    stale_versions: BTreeMap::new(),
                });
            }
        }
        Ok(())
    }

    fn publish_staged_writes(
        &self,
        run: &LockRun<'_>,
        staged_upgrade_writes: &[StagedUpgradeWrite],
        deferred_config_bumps: &[crate::toolset::outdated_info::ConfigBump],
        packages: &crate::packages::Plan,
    ) -> Result<()> {
        let config = run.setup.config;
        let generate = run.setup.generate;
        let config_snapshots = &run.inputs.config_snapshots;
        let initial_lockfiles = &run.inputs.initial_lockfiles;
        verify_generation_snapshots(config_snapshots.iter().chain(initial_lockfiles.iter()))?;
        let migration_paths = self.monorepo_migration_paths(&run.setup);
        let mutation_paths: BTreeSet<PathBuf> = staged_upgrade_writes
            .iter()
            .map(|staged| staged.path.clone())
            .chain(packages.paths().map(Path::to_path_buf))
            .chain(
                deferred_config_bumps
                    .iter()
                    .map(|bump| bump.config_path.clone()),
            )
            .chain(migration_paths.iter().map(|(_, target)| target.clone()))
            .collect();
        let prepared_writes = staged_upgrade_writes
            .iter()
            .map(|staged| staged.lockfile.prepare_write(&staged.path))
            .collect::<Result<Vec<_>>>()?;
        let mut mutation_paths = mutation_paths;
        for prepared in prepared_writes.iter().flatten() {
            mutation_paths.extend(prepared.mutation_paths().cloned());
        }
        // Read-only inputs need locks, but must never become rollback writes.
        let snapshots = mutation_paths
            .iter()
            .map(|path| {
                Ok(LockfileSnapshot {
                    path: path.clone(),
                    content: read_optional_file(path)?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let transaction_paths =
            publication_lock_paths(&mutation_paths, config_snapshots, initial_lockfiles);
        let targets = PublicationTargets::capture(transaction_paths)?;
        run.inputs.generation_targets.verify()?;
        let transaction_paths = targets.lock_paths();
        let mut transaction_locks = Vec::with_capacity(transaction_paths.len());
        for path in transaction_paths.difference(&run.inputs.generation_targets.lock_paths()) {
            transaction_locks.push(
                crate::lock_file::LockFile::new(path)
                    .with_callback(|l| debug!("waiting for lock on {}", display_path(l)))
                    .lock()?,
            );
        }

        targets.verify()?;
        // Lock acquisition may wait behind another writer. Recheck every input,
        // including bumped configs and migration sources, under the transaction locks.
        verify_generation_snapshots(config_snapshots.iter().chain(initial_lockfiles.iter()))?;
        for staged in staged_upgrade_writes {
            if read_optional_file(&staged.path)? != staged.original_content {
                bail!(
                    "lockfile {} changed while generation was being prepared; retry the command",
                    display_path(&staged.path)
                );
            }
        }

        verify_generation_snapshots(
            snapshots
                .iter()
                .map(|snapshot| (&snapshot.path, &snapshot.content)),
        )?;
        // Materialize and sync every rollback replacement before the first
        // mutation. Recovery then only needs same-directory renames, so a
        // later disk-full failure cannot prevent restoration by requiring
        // more file data to be written.
        let rollbacks = targets.prepare_rollback(&snapshots)?;
        let mut graph_cleanups = Vec::new();
        let mut migration = lockfile::MigrationCleanup::default();
        verify_generation_snapshots(config_snapshots.iter().chain(initial_lockfiles.iter()))?;
        publish_or_restore(rollbacks, |rollback| {
            crate::toolset::outdated_info::apply_config_bumps_already_locked(
                config,
                deferred_config_bumps,
            )?;
            for prepared in prepared_writes.into_iter().flatten() {
                graph_cleanups.push(prepared.publish_deferred()?);
            }
            migration = lockfile::migrate_monorepo_lockfiles_already_locked(
                config,
                self.upgrade,
                &migration_paths,
                // Each staged target already incorporated its legacy files.
                // Re-merging them now would bring back the pins just pruned.
                (generate || run.setup.merge_before_pruning)
                    .then(|| {
                        staged_upgrade_writes
                            .iter()
                            .map(|staged| staged.path.clone())
                            .collect::<BTreeSet<_>>()
                    })
                    .as_ref(),
                &targets,
                rollback,
            )?;
            // The plan was resolved against the merged lock. Apply it after
            // migration, under the same locks and rollback snapshots as tools.
            for path in packages.paths().collect::<BTreeSet<_>>() {
                let mut file = Lockfile::read(path)?;
                let upgraded = self.prepare_lockfile_format(path, &mut file);
                if (packages.apply_to(path, &mut file)? || upgraded)
                    && let Some(write) = targets.prepare_write(&file, path)?
                {
                    graph_cleanups.push(write.publish_in_transaction(rollback)?);
                }
            }
            migration.retire_sources(|| Ok(()))
        })?;
        migration.finish()?;
        for cleanup in graph_cleanups {
            cleanup.prune_after_commit();
        }
        drop(transaction_locks);

        for staged in staged_upgrade_writes {
            self.report_published_write(generate, staged)?;
        }
        Ok(())
    }

    fn report_published_write(&self, generate: bool, staged: &StagedUpgradeWrite) -> Result<()> {
        if generate && self.show_human_status() {
            miseprintln!(
                "{} Lockfile ready at {}",
                style("✓").green(),
                style(display_path(&staged.path)).cyan()
            );
        }
        if staged.format_changed {
            self.show_lockfile_upgrade_message(&staged.path)?;
        }
        self.show_stale_prune_message(&staged.path, &staged.stale_tools, false)?;
        self.show_stale_version_prune_message(&staged.path, &staged.stale_versions, false)?;
        if self.show_human_status()
            && let Some((successful, skipped)) = staged.summary
        {
            miseprintln!(
                "{} Updated {} platform entries ({} skipped)",
                style("✓").green(),
                successful,
                skipped
            );
            miseprintln!(
                "{} Lockfile written to {}",
                style("✓").green(),
                style(display_path(&staged.path)).cyan()
            );
        }
        Ok(())
    }

    /// Compare the versions currently in the lockfile against the freshly
    /// resolved tool versions and report the differences. Only tools targeted
    /// by this run are compared; on unfiltered runs that retain the default
    /// pruning behavior, lockfile tools that are no longer configured are
    /// reported with an empty `new_versions`.
    ///
    /// Versions are never sorted here: `new_versions` keeps resolution order
    /// (which follows config declaration order) and `old_versions` keeps
    /// lockfile entry order. mise does not impose orderings on version
    /// strings — see "DO NOT ASSUME SEMVER" in the repo guide.
    fn compute_version_changes(
        &self,
        lockfile: &Lockfile,
        tools: &[LockTool],
        lockfile_path: &Path,
    ) -> Vec<LockChange> {
        let mut new_versions: indexmap::IndexMap<String, (Option<String>, Vec<String>)> =
            indexmap::IndexMap::new();
        for (ba, tv) in tools {
            let entry = new_versions
                .entry(crate::toolset::install_state::state_short(&ba.short).into_owned())
                .or_insert_with(|| (Some(ba.stored_full()), Vec::new()));
            if !entry.1.contains(&tv.version) {
                entry.1.push(tv.version.clone());
            }
        }
        let mut shorts: Vec<String> = new_versions.keys().cloned().collect();
        if self.is_unfiltered_lock_run() && Settings::get().lockfile_auto_prune {
            for short in lockfile.tools().keys() {
                if !new_versions.contains_key(short) {
                    shorts.push(short.clone());
                }
            }
        }
        let mut changes = vec![];
        for short in shorts {
            let old_entries = lockfile.tools().get(&short);
            let mut old_versions: Vec<String> = vec![];
            for entry in old_entries.into_iter().flatten() {
                if !old_versions.contains(&entry.version) {
                    old_versions.push(entry.version.clone());
                }
            }
            let (backend, versions) = new_versions.shift_remove(&short).unwrap_or_else(|| {
                let backend =
                    old_entries.and_then(|entries| entries.iter().find_map(|t| t.backend.clone()));
                (backend, Vec::new())
            });
            let old_set: BTreeSet<&String> = old_versions.iter().collect();
            let new_set: BTreeSet<&String> = versions.iter().collect();
            if old_set != new_set {
                changes.push(LockChange {
                    name: short,
                    backend,
                    lockfile: display_path(lockfile_path),
                    old_versions,
                    new_versions: versions,
                });
            }
        }
        changes
    }

    /// `--sidecars`: report the sidecar directories of each existing lockfile
    /// without resolving tools or writing anything.
    /// `--check` reads the lockfile as it is, so it cannot take flags that
    /// change what would be locked or that write.
    fn reject_check_conflicts(&self) -> Result<()> {
        if !self.check {
            return Ok(());
        }
        let conflicts = [
            ("--bump", self.bump),
            ("--upgrade", self.upgrade),
            ("--dry-run", self.dry_run),
            ("--minimum-release-age", self.minimum_release_age.is_some()),
            ("--sidecars", self.sidecars),
        ];
        if let Some((flag, _)) = conflicts.iter().find(|(_, set)| *set) {
            bail!("`mise lock --check` cannot be combined with {flag}");
        }
        if let Some(tool) = self.tool.iter().find(|tool| tool.tvr.is_some()) {
            bail!(
                "`mise lock --check` checks the configured versions; name the tool without a version: {}",
                tool.ba.short
            );
        }
        if !Settings::get().lockfile_enabled() {
            bail!("`mise lock --check` needs lockfiles, which the `lockfile` setting disables");
        }
        Ok(())
    }

    async fn list_sidecars(&self, config: &Arc<Config>) -> Result<()> {
        if !self.tool.is_empty()
            || self.dry_run
            || self.bump
            || self.upgrade
            || !self.platform.is_empty()
            || self.minimum_release_age.is_some()
        {
            bail!(
                "`mise lock --sidecars` only lists sidecars; it cannot be combined with tool arguments, --dry-run, --bump, --upgrade, --platform, or --minimum-release-age"
            );
        }
        let mut listings = vec![];
        // Target the lockfiles a normal run would write. In a monorepo that
        // includes lockfiles contributed only by sibling configs.
        let monorepo_union = if !self.global && config.monorepo_lockfile_root().is_some() {
            Some(config.monorepo_lockfile_union().await?)
        } else {
            None
        };
        let config_files = monorepo_union
            .as_ref()
            .map_or(&config.config_files, |union| &union.config_files);
        let scoped = self.config_paths_in_lock_scope(config, config_files);
        let targets = self.get_lockfile_targets(config, config_files, &scoped);
        for lockfile_path in targets.keys() {
            if !lockfile::lockfile_exists(lockfile_path) {
                continue;
            }
            let sidecars = Lockfile::read(lockfile_path)?
                .sidecar_refs()
                .into_iter()
                .map(|sidecar| SidecarItem {
                    tool: sidecar.short,
                    version: sidecar.version,
                    graph: sidecar.graph,
                    path: sidecar_display_path(&sidecar.dir),
                    digest: sidecar.digest,
                    exists: sidecar.exists,
                })
                .collect();
            listings.push(SidecarListing {
                lockfile: sidecar_display_path(lockfile_path),
                root: sidecar_display_path(&lockfile::sidecar_dir_for(lockfile_path)?),
                sidecars,
            });
        }
        if self.json {
            miseprintln!("{}", serde_json::to_string_pretty(&listings)?);
            return Ok(());
        }
        for listing in &listings {
            miseprintln!("{} (sidecars in {})", listing.lockfile, listing.root);
            for item in &listing.sidecars {
                let missing = if item.exists { "" } else { " (missing)" };
                miseprintln!(
                    "  {}@{} {} {}{missing}",
                    item.tool,
                    item.version,
                    item.graph,
                    item.path
                );
            }
        }
        Ok(())
    }

    /// Get the before_date from the CLI --minimum-release-age flag only.
    /// Per-tool and global setting fallbacks are handled during tool request resolution.
    fn get_before_date(&self) -> Result<Option<Timestamp>> {
        resolve_cli_minimum_release_age(self.minimum_release_age.as_deref())
    }

    fn is_unfiltered_lock_run(&self) -> bool {
        self.tool.is_empty()
    }

    fn report_lockfile_format(
        &self,
        path: &Path,
        lockfile: &Lockfile,
        dry_run: bool,
    ) -> Result<()> {
        if !lockfile::lockfile_exists(path)
            || !lockfile.needs_upgrade()
            || !self.show_human_status()
        {
            return Ok(());
        }
        if self.upgrade {
            let prefix = if dry_run {
                "Would upgrade"
            } else {
                "Upgrading"
            };
            miseprintln!(
                "{} {prefix} {} from lockfile version {} to {}",
                style("→").yellow(),
                style(display_path(path)).cyan(),
                lockfile.lockfile_version(),
                lockfile::CURRENT_LOCKFILE_VERSION,
            );
        } else {
            warn!(
                "{} uses lockfile format version {}; run `mise lock --upgrade` to enable the latest lockfile features",
                display_path(path),
                lockfile.lockfile_version(),
            );
        }
        Ok(())
    }

    fn prepare_lockfile_format(&self, path: &Path, lockfile: &mut Lockfile) -> bool {
        if lockfile::lockfile_exists(path) && lockfile.needs_upgrade() && self.upgrade {
            lockfile.upgrade();
            true
        } else {
            false
        }
    }

    fn show_lockfile_upgrade_message(&self, path: &Path) -> Result<()> {
        if !self.show_human_status() {
            return Ok(());
        }
        miseprintln!(
            "{} Upgraded {} to lockfile version {}",
            style("→").yellow(),
            style(display_path(path)).cyan(),
            lockfile::CURRENT_LOCKFILE_VERSION,
        );
        Ok(())
    }

    fn bind_requests(
        &self,
        run: &LockRun<'_>,
        lockfile: &mut Lockfile,
        tools: &[LockTool],
        platforms: &[Platform],
    ) -> bool {
        if !lockfile.uses_request_bindings() {
            return false;
        }
        let mut all_bound = true;
        // A config bump rewrites the request, so bind what the config will say
        // rather than the version argument that caused the bump.
        let specifier_for = |ba: &crate::args::BackendArg, tv: &crate::toolset::ToolVersion| {
            run.config_bumps
                .iter()
                .rfind(|bump| {
                    bump.tool_name == ba.short
                        && (tv.request.version() == bump.old_version
                            || run
                                .argument_versions
                                .contains(&(ba.short.clone(), tv.request.version())))
                        && tv.request.source().path() == Some(bump.config_path.as_path())
                })
                .map_or_else(|| tv.request.version(), |bump| bump.new_request.version())
        };
        // Spellings a request that is not bumped still needs.
        let kept: BTreeSet<(&str, String)> = tools
            .iter()
            .filter(|(ba, tv)| specifier_for(ba, tv) == tv.request.version())
            .map(|(ba, tv)| (ba.short.as_str(), tv.request.version()))
            .collect();
        for (ba, tv) in tools {
            let Ok(backend) = tv.request.backend() else {
                all_bound = false;
                continue;
            };
            let specifier = specifier_for(ba, tv);
            for platform in platforms {
                if !tv.request.is_os_supported_on(platform) {
                    continue;
                }
                for variant in backend.platform_variants_for(tv, platform) {
                    let Ok(options) = backend.locked_options(
                        &tv.request,
                        &crate::backend::platform_target::PlatformTarget::new(variant),
                    ) else {
                        all_bound = false;
                        continue;
                    };
                    let requested = tv.request.version();
                    if specifier != requested
                        && !kept.contains(&(ba.short.as_str(), requested.clone()))
                    {
                        // Generate mode already bound the argument's own spelling.
                        lockfile.unbind_request(&ba.short, &requested, &options);
                    }
                    all_bound &=
                        lockfile.bind_request(&ba.short, &specifier, &tv.version, &options);
                }
            }
        }
        all_bound
    }

    fn prune_stale_entries_if_needed(
        &self,
        lockfile: &mut Lockfile,
        configured_selectors: Option<&ToolSelectors>,
    ) -> BTreeSet<String> {
        let Some((configured_tools, configured_backends)) = configured_selectors else {
            return BTreeSet::new();
        };
        if !self.is_unfiltered_lock_run() {
            return BTreeSet::new();
        }
        if !Settings::get().lockfile_auto_prune {
            return BTreeSet::new();
        }
        let stale_tools =
            self.stale_entries_for_selectors(lockfile, configured_tools, configured_backends);
        if !stale_tools.is_empty() {
            lockfile.retain_tools_by_short_or_backend(configured_tools, configured_backends);
        }
        stale_tools
    }

    /// Prune lockfile entries whose version no longer matches any resolved version
    /// of the tool. This prevents stale version entries from accumulating when a
    /// tool's resolved version changes.
    ///
    /// Note: This must be called AFTER process_tools() so that provenance checks
    /// can compare against the old version entries before they are removed.
    fn prune_stale_versions(
        &self,
        lockfile: &mut Lockfile,
        tools: &[LockTool],
        platforms: &[Platform],
    ) -> Result<()> {
        let current_versions = self.current_tool_versions(tools);
        // Entries that pin a package to more than one repository are what refuses
        // an install of a version they do not cover, so no cleanup below drops
        // them until the user reconciles them. The pins are the package's, so
        // they are compared across every alias of it, together with any
        // conflict the lockfile records apart from its entries, and every
        // alias of a package whose pins disagree is kept.
        let disagreeing_packages = lockfile.disagreeing_packages();
        let disagreeing = lockfile
            .tools()
            .iter()
            .filter(|(_, entries)| {
                entries.iter().any(|tool| {
                    tool.backend
                        .as_ref()
                        .is_some_and(|backend| disagreeing_packages.contains(backend))
                })
            })
            .map(|(short, _)| short.clone())
            .collect::<BTreeSet<_>>();
        for (short, versions) in &current_versions {
            if disagreeing.contains(short) {
                warn!(
                    "keeping the old {short} entries in mise.lock: they pin it to more than one repository"
                );
                continue;
            }
            lockfile.retain_tool_versions(short, versions);
        }
        if self.is_unfiltered_lock_run() {
            // A bound entry resolved by this run supersedes a legacy unbound
            // entry of the same version and backend (for example after a tool
            // option change).
            let resolved = tools
                .iter()
                .map(|(ba, tv)| {
                    (
                        crate::toolset::install_state::state_short(&ba.short).into_owned(),
                        ba.stored_full(),
                        tv.version.clone(),
                    )
                })
                .collect::<Vec<_>>();
            lockfile.retain_unsuperseded_unbound_entries(|short, entry| {
                !disagreeing.contains(short)
                    && resolved.iter().any(|(name, backend, version)| {
                        name == short
                            && version == &entry.version
                            && entry.backend.as_deref().is_some_and(|b| b == backend)
                    })
            });
        }
        if self.is_unfiltered_lock_run()
            && lockfile
                .tools()
                .values()
                .flatten()
                .any(|entry| entry.uv.is_some() || entry.aube.is_some())
        {
            // An entry with a graph does not say which platforms it is for, so one that a tool
            // here has on a platform this run does not lock is no stale variant either.
            let platforms = lockfile.known_platforms(platforms);
            let mut variants = vec![];
            for (ba, tv) in tools {
                let backend = tv.backend()?;
                let mut options = vec![];
                for platform in &platforms {
                    // Unknown where the options do not render, and then nothing is stale.
                    let on_platform = backend.locked_options(
                        &tv.request,
                        &crate::backend::platform_target::PlatformTarget::new(platform.clone()),
                    );
                    options.push(on_platform.ok());
                }
                variants.push((
                    crate::toolset::install_state::state_short(&ba.short).into_owned(),
                    ba.stored_full(),
                    tv.version.clone(),
                    options,
                ));
            }
            lockfile.retain_graph_entries(|short, entry| {
                if disagreeing.contains(short) {
                    return true;
                }
                let mut matching = variants
                    .iter()
                    .filter(|(name, backend, version, _)| {
                        name == short
                            && version == &entry.version
                            && entry.backend.as_deref().is_none_or(|b| b == backend)
                    })
                    .peekable();
                // Keep backends unavailable on this host; only prune variants
                // for a backend and version resolved by this invocation.
                matching.peek().is_none()
                    || matching.any(|(_, _, _, options)| {
                        options
                            .iter()
                            .any(|options| options.as_ref().is_none_or(|o| o == &entry.options))
                    })
            });
        }
        Ok(())
    }

    fn stale_entries_if_pruned(
        &self,
        lockfile: &Lockfile,
        configured_selectors: Option<&ToolSelectors>,
    ) -> BTreeSet<String> {
        let Some((configured_tools, configured_backends)) = configured_selectors else {
            return BTreeSet::new();
        };
        if !self.is_unfiltered_lock_run() {
            return BTreeSet::new();
        }
        if !Settings::get().lockfile_auto_prune {
            return BTreeSet::new();
        }
        self.stale_entries_for_selectors(lockfile, configured_tools, configured_backends)
    }

    fn stale_versions_if_pruned(
        &self,
        lockfile: &Lockfile,
        tools: &[LockTool],
    ) -> BTreeMap<String, Vec<String>> {
        let current_versions = self.current_tool_versions(tools);
        self.stale_versions_for_current(lockfile, &current_versions)
    }

    /// The locked versions this run replaces, which the platform regression checks guard.
    /// Usually those are `stale_versions`, the ones pruning removes. When safe mode skipped
    /// a task file nothing is pruned, so they are the entries of `tools` that `previous`
    /// locked and either `result` no longer has the version of, or a request this run makes
    /// was bound to and now resolves past: an exact pin in the skipped file can keep the old
    /// version locked, but the request this run moved no longer gets it. Those entries are
    /// told apart by backend and download options, so another variant of the version that
    /// a skipped task keeps does not count as one the visible request lost. A request whose
    /// options changed held no entry with its new options, so an entry of its backend that
    /// was bound to the same selector is its old pin, whatever options that entry has. An
    /// entry another backend locked is not counted: the lockfile does not record which config
    /// bound a selector, so a request that moved there from that backend cannot be told from a
    /// new one beside a skipped task that still uses it, and that task's builds are not ones
    /// the visible request lost.
    fn replaced_versions(
        &self,
        previous: &Lockfile,
        result: &Lockfile,
        tools: &[LockTool],
        platforms: &[Platform],
        stale_versions: &BTreeMap<String, Vec<String>>,
        task_file_skipped: bool,
    ) -> ReplacedVersions {
        if !task_file_skipped {
            return pruned(stale_versions);
        }
        self.current_tool_versions(tools)
            .into_iter()
            .filter_map(|(short, current)| {
                let kept: BTreeSet<&str> = result
                    .tools_for(&short)
                    .into_iter()
                    .flatten()
                    .map(|tool| tool.version.as_str())
                    .collect();
                // A skipped task can make the same request with other download options, and
                // its binding is not one a visible request replaced.
                let requests: Vec<RequestBinding> = tools
                    .iter()
                    .filter(|(ba, _)| {
                        crate::toolset::install_state::state_short(&ba.short) == short.as_str()
                    })
                    .flat_map(|(ba, tv)| {
                        let backend = locked_backend(ba);
                        Self::request_bindings(tv, platforms)
                            .into_iter()
                            .map(move |(specifier, options)| (backend.clone(), specifier, options))
                    })
                    .collect();
                let previous_tools = previous.tools_for(&short)?;
                let bound =
                    |tool: &lockfile::LockfileTool,
                     backend: &Option<String>,
                     specifier: &String,
                     options: Option<&BTreeMap<String, String>>| {
                        tool.specifiers.contains(specifier)
                            && is_request_variant(tool, backend.as_deref(), options)
                    };
                let replaces = |tool: &lockfile::LockfileTool| {
                    requests.iter().any(|(backend, specifier, options)| {
                        bound(tool, backend, specifier, options.as_ref())
                            || (bound(tool, backend, specifier, None)
                                && !previous_tools
                                    .iter()
                                    .any(|old| bound(old, backend, specifier, options.as_ref())))
                    })
                };
                let dropped: BTreeSet<Replaced> = previous_tools
                    .iter()
                    .filter(|tool| {
                        !kept.contains(tool.version.as_str())
                            || (!current.contains(&tool.version) && replaces(tool))
                    })
                    .map(|tool| Replaced {
                        version: tool.version.clone(),
                        entry: Some((tool.backend.clone(), tool.options.clone())),
                    })
                    .collect();
                (!dropped.is_empty()).then(|| (short, dropped.into_iter().collect()))
            })
            .collect()
    }

    /// The selector and lockfile options of each binding `tv` makes on `platforms`, as
    /// [`Self::bind_requests`] binds them. Options mise cannot work out match any entry.
    fn request_bindings(
        tv: &crate::toolset::ToolVersion,
        platforms: &[Platform],
    ) -> Vec<(String, Option<BTreeMap<String, String>>)> {
        let specifier = tv.request.version();
        let Ok(backend) = tv.request.backend() else {
            return vec![(specifier, None)];
        };
        platforms
            .iter()
            .filter(|platform| tv.request.is_os_supported_on(platform))
            .flat_map(|platform| backend.platform_variants_for(tv, platform))
            .map(|variant| {
                let target = crate::backend::platform_target::PlatformTarget::new(variant);
                let options = backend.locked_options(&tv.request, &target).ok();
                (specifier.clone(), options)
            })
            .collect()
    }

    /// Whether `new` may replace `old`, a pin of the same `nix:` tool, although it does not
    /// have `platform`, which `old` has.
    ///
    /// The hosted catalog gets new versions without a mise release, but has none for Linux
    /// arm64, which has just the versions of the pinned nixpkgs. Refusing would keep every
    /// platform at that version until the next release. Only a platform found not to have the
    /// version is left out, not one whose lookup failed. An upgrade never drops the platform
    /// mise runs on, or one the user named with `--platform` or `lockfile_platforms`.
    fn may_leave_out_nix(
        &self,
        old: &lockfile::LockfileTool,
        new: &lockfile::LockfileTool,
        platform: &str,
    ) -> bool {
        let is_nix = |backend: &str| backend.starts_with("nix:");
        let current = Platform::current();
        old.backend.as_deref().is_some_and(is_nix)
            && old.backend == new.backend
            && new.unsupported_platforms.contains(platform)
            // `linux-x64-musl` has the same package as `linux-x64`.
            && Platform::parse(platform)
                .is_ok_and(|p| (&p.os, &p.arch) != (&current.os, &current.arch))
            && self
                .platform_selection(&Settings::get())
                .is_ok_and(|selection| {
                    !lockfile::is_named_platform(selection.named().as_ref(), platform)
                })
    }

    fn platform_regression_errors(
        &self,
        lockfile: &Lockfile,
        stale_versions: &ReplacedVersions,
        results: &[LockTaskResult],
    ) -> Vec<LostPlatform> {
        // Cross-platform locking is best-effort because many tools intentionally
        // support only a subset of the targeted platforms. A skipped platform is
        // only fatal when pruning the stale version would remove an entry that was
        // previously resolvable. Multiple current versions are ambiguous because
        // an unresolved result cannot be paired reliably with a particular stale
        // version, so preserve the best-effort behavior in that case.
        let current_versions = results.iter().fold(
            BTreeMap::<&str, BTreeSet<&str>>::new(),
            |mut versions, result| {
                versions
                    .entry(&result.short)
                    .or_default()
                    .insert(&result.version);
                versions
            },
        );
        results
            .iter()
            .filter(|result| !matches!(result.status, LockTaskStatus::Updated))
            .filter_map(|result| {
                if current_versions.get(result.short.as_str())?.len() != 1 {
                    return None;
                }
                let stale_versions = stale_versions.get(&result.short)?;
                let locked_tools = lockfile.tools_for(&result.short)?;
                if locked_tools
                    .iter()
                    .any(|tool| result.locks(tool) && tool.platforms.contains_key(&result.platform))
                {
                    return None;
                }
                let lost_versions = locked_tools
                    .iter()
                    .filter(|tool| {
                        stale_versions.iter().any(|replaced| replaced.is(tool))
                            && tool.platforms.contains_key(&result.platform)
                            && result.loses(tool, results, locked_tools)
                            && !locked_tools.iter().any(|new| {
                                result.locks(new)
                                    && self.may_leave_out_nix(tool, new, &result.platform)
                            })
                    })
                    .map(|tool| tool.version.clone())
                    .collect::<Vec<_>>();
                if lost_versions.is_empty() {
                    return None;
                }
                Some(LostPlatform {
                    short: result.short.clone(),
                    version: result.version.clone(),
                    platform: result.platform.clone(),
                    locked: lost_versions,
                    // Not from the entry, which can have it from an earlier run.
                    no_build: matches!(result.status, LockTaskStatus::NoBuild),
                })
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// The `generate`-mode counterpart of `platform_regression_errors`. Generate
    /// mode resolves no per-platform results and rebuilds the lockfile without
    /// the stale versions, so compare the rebuilt `generated` lockfile against
    /// `previous`: refuse a version bump that leaves out a platform the stale
    /// version supported. As in merge mode, a tool with several current versions
    /// is ambiguous and keeps the best-effort behavior.
    fn generated_platform_regression_errors(
        &self,
        previous: &Lockfile,
        generated: &Lockfile,
        tools: &[LockTool],
        platforms: &[Platform],
        stale_versions: &ReplacedVersions,
    ) -> Vec<LostPlatform> {
        let current_versions = self.current_tool_versions(tools);
        let mut errors = Vec::new();
        for (short, stale) in stale_versions {
            let Some(versions) = current_versions.get(short) else {
                continue;
            };
            let (Some(version), 1) = (versions.iter().next(), versions.len()) else {
                continue;
            };
            let Some(previous_entries) = previous.tools_for(short) else {
                continue;
            };
            // The platforms and backend variants (`linux-x64-musl`, ...) this run
            // locks; an `os` option that excludes a platform locks nothing there. A
            // platform is missing when a request's own entry, the one with the backend
            // and download options it locks there, does not have it: an entry a skipped
            // task file restored can hold other options.
            // Each platform's requests whose own entry lacks it, by backend and options.
            type Variant = (Option<String>, Option<BTreeMap<String, String>>);
            let mut missing: BTreeMap<String, Vec<Variant>> = BTreeMap::new();
            // Each platform's requests whose own entry has it.
            let mut kept: BTreeMap<String, Vec<Variant>> = BTreeMap::new();
            // Every request's variant on any platform: an old pin none of them matches
            // is an orphan, which any request of its backend could have produced.
            let mut variants: Vec<Variant> = Vec::new();
            for (ba, tv, variant) in platform_tasks(tools, platforms) {
                if crate::toolset::install_state::state_short(&ba.short) != short.as_str() {
                    continue;
                }
                let key = variant.to_key();
                let target = crate::backend::platform_target::PlatformTarget::new(variant);
                let options = crate::backend::get(&ba)
                    .and_then(|backend| backend.locked_options(&tv.request, &target).ok());
                let backend = locked_backend(&ba);
                let locked = generated.tools_for(short).is_some_and(|entries| {
                    entries.iter().any(|tool| {
                        tool.version == *version
                            && is_request_variant(tool, backend.as_deref(), options.as_ref())
                            && tool.platforms.contains_key(&key)
                    })
                });
                if locked { &mut kept } else { &mut missing }
                    .entry(key)
                    .or_default()
                    .push((backend.clone(), options.clone()));
                variants.push((backend, options));
            }
            let is_variant = |tool: &lockfile::LockfileTool, (backend, options): &Variant| {
                is_request_variant(tool, backend.as_deref(), options.as_ref())
            };
            let compatible = |tool: &lockfile::LockfileTool, (backend, _): &Variant| {
                is_request_variant(tool, backend.as_deref(), None)
            };
            // A platform is lost only from an old pin of the same request: another
            // request's variant can have a build this one never had. An orphan pin
            // belongs to the tool, and loses the platform only when no request of its
            // backend still locks it, or, when the selected backend changed so that no
            // request has its backend, when no request of the tool does.
            for (key, lacking) in missing {
                let kept = kept.get(&key).map(Vec::as_slice).unwrap_or_default();
                let lost_versions = previous_entries
                    .iter()
                    .filter(|tool| {
                        let orphan = !variants.iter().any(|variant| is_variant(tool, variant));
                        let backend_changed =
                            !variants.iter().any(|variant| compatible(tool, variant));
                        let replaces =
                            |variant: &Variant| backend_changed || compatible(tool, variant);
                        stale.iter().any(|replaced| replaced.is(tool))
                            && tool.platforms.contains_key(&key)
                            && if orphan {
                                lacking.iter().any(replaces) && !kept.iter().any(replaces)
                            } else {
                                lacking.iter().any(|variant| is_variant(tool, variant))
                            }
                            && !generated.tools_for(short).is_some_and(|entries| {
                                entries.iter().any(|new| {
                                    new.version == *version
                                        && lacking.iter().any(|variant| is_variant(new, variant))
                                        && self.may_leave_out_nix(tool, new, &key)
                                })
                            })
                    })
                    .map(|tool| tool.version.clone())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>();
                if !lost_versions.is_empty() {
                    let no_build = lacking.iter().all(|variant| {
                        generated.tools_for(short).is_some_and(|entries| {
                            entries.iter().any(|new| {
                                new.version == *version
                                    && is_variant(new, variant)
                                    && new.unsupported_platforms.contains(&key)
                            })
                        })
                    });
                    errors.push(LostPlatform {
                        short: short.clone(),
                        version: version.clone(),
                        platform: key,
                        locked: lost_versions,
                        no_build,
                    });
                }
            }
        }
        errors
    }

    fn stale_versions_for_current(
        &self,
        lockfile: &Lockfile,
        current_versions: &BTreeMap<String, BTreeSet<String>>,
    ) -> BTreeMap<String, Vec<String>> {
        let mut stale: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (short, versions) in current_versions {
            let stale_versions = lockfile.stale_tool_versions(short, versions);
            if !stale_versions.is_empty() {
                stale.insert(short.clone(), stale_versions);
            }
        }
        stale
    }

    fn show_stale_version_prune_message(
        &self,
        lockfile_path: &Path,
        stale_versions: &BTreeMap<String, Vec<String>>,
        dry_run: bool,
    ) -> Result<()> {
        if stale_versions.is_empty() || !self.show_human_status() {
            return Ok(());
        }
        let total: usize = stale_versions.values().map(|v| v.len()).sum();
        let entry_word = if total == 1 { "entry" } else { "entries" };
        let (icon, message) = if dry_run {
            (style("→").yellow(), "Dry run - would prune")
        } else {
            (style("✓").green(), "Pruned")
        };
        let details: Vec<String> = stale_versions
            .iter()
            .flat_map(|(short, versions)| versions.iter().map(move |v| format!("{short}@{v}")))
            .collect();
        miseprintln!(
            "{} {} {} stale version {} from {}: {}",
            icon,
            message,
            total,
            entry_word,
            style(display_path(lockfile_path)).cyan(),
            details.join(", ")
        );
        Ok(())
    }

    fn configured_tool_selectors(
        &self,
        tools: &[(crate::args::BackendArg, crate::toolset::ToolVersion)],
    ) -> ToolSelectors {
        let configured_tools: BTreeSet<String> =
            tools.iter().map(|(ba, _)| ba.short.clone()).collect();
        let configured_backends: BTreeSet<String> = tools.iter().map(|(ba, _)| ba.full()).collect();
        (configured_tools, configured_backends)
    }

    fn configured_tool_selectors_for_target(
        &self,
        config: &Config,
        tools: &[LockTool],
        target_lockfile_path: &Path,
        config_paths: &[PathBuf],
        effective_config_files: &ConfigMap,
        merged: Option<&Lockfile>,
    ) -> Option<ToolSelectors> {
        let (mut configured_tools, mut configured_backends) = self.configured_tool_selectors(tools);
        let config_path_set: BTreeSet<&PathBuf> = config_paths.iter().collect();

        for (path, cf) in effective_config_files {
            let source = cf.source();
            let source_lockfile_matches = lockfile::lockfile_path_for_tool_source(config, &source)
                .is_some_and(|(source_lockfile, _)| {
                    lockfile::same_file_path(&source_lockfile, target_lockfile_path)
                });
            if !(config_path_set.contains(path)
                || source.is_idiomatic_version_file() && source_lockfile_matches)
            {
                continue;
            }
            let trs = match cf.to_tool_request_set() {
                Ok(trs) => trs,
                Err(err) => {
                    debug!(
                        "skipping stale-tool pruning for {} because {} could not be parsed: {err}",
                        display_path(target_lockfile_path),
                        display_path(path)
                    );
                    return None;
                }
            };
            for (ba, _, _) in trs.iter() {
                // Pruning answers whether the tool is still declared, not whether its
                // backend can resolve on this machine. In particular, OS-restricted
                // tools may be intentionally unavailable on the current platform.
                configured_tools.insert(ba.short.clone());
                configured_backends.insert(ba.full());
            }
        }

        let stubs = match live_tool_stubs(target_lockfile_path, config_paths, merged) {
            Ok(stubs) => stubs,
            Err(err) => {
                debug!(
                    "skipping stale-tool pruning for {} because its tool stubs could not be read: {err}",
                    display_path(target_lockfile_path)
                );
                return None;
            }
        };
        for (path, stub) in stubs {
            let request = stub.and_then(|stub| stub.to_tool_request(&path));
            match request {
                Ok(request) => {
                    configured_tools.insert(request.ba().short.clone());
                    configured_backends.insert(request.ba().full());
                }
                Err(err) => {
                    debug!(
                        "skipping stale-tool pruning for {} because {} could not be parsed: {err}",
                        display_path(target_lockfile_path),
                        display_path(&path)
                    );
                    return None;
                }
            }
        }

        Some((configured_tools, configured_backends))
    }

    fn current_tool_versions(&self, tools: &[LockTool]) -> BTreeMap<String, BTreeSet<String>> {
        let mut current_versions: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        // A filtered run prunes only the tools it names: `mise lock pipx:x` also
        // locks the Python x selects, but must keep the project's own python.
        let named = |ba: &crate::args::BackendArg| {
            self.tool.is_empty() || self.tool.iter().any(|t| t.ba.short == ba.short)
        };
        for (ba, tv) in tools.iter().filter(|(ba, _)| named(ba)) {
            current_versions
                .entry(crate::toolset::install_state::state_short(&ba.short).into_owned())
                .or_default()
                .insert(tv.version.clone());
        }
        current_versions
    }

    fn stale_entries_for_selectors(
        &self,
        lockfile: &Lockfile,
        configured_tools: &BTreeSet<String>,
        configured_backends: &BTreeSet<String>,
    ) -> BTreeSet<String> {
        lockfile.stale_tool_shorts(configured_tools, configured_backends)
    }

    fn show_stale_prune_message(
        &self,
        lockfile_path: &Path,
        stale_tools: &BTreeSet<String>,
        dry_run: bool,
    ) -> Result<()> {
        if stale_tools.is_empty() || !self.show_human_status() {
            return Ok(());
        }
        let entry_word = if stale_tools.len() == 1 {
            "entry"
        } else {
            "entries"
        };
        let (icon, message) = if dry_run {
            (style("→").yellow(), "Dry run - would prune")
        } else {
            (style("✓").green(), "Pruned")
        };
        miseprintln!(
            "{} {} {} stale tool {} from {}: {}",
            icon,
            message,
            stale_tools.len(),
            entry_word,
            style(display_path(lockfile_path)).cyan(),
            stale_tools.iter().cloned().collect::<Vec<_>>().join(", ")
        );
        Ok(())
    }

    /// Legacy monorepo lockfiles to migrate. A run restricted to particular
    /// lockfiles migrates none: its caller snapshots only those lockfiles.
    fn monorepo_migration_paths(&self, setup: &LockSetup<'_>) -> Vec<(PathBuf, PathBuf)> {
        if self.lockfiles.is_some() {
            return vec![];
        }
        lockfile::generate::migration_paths(
            setup.config,
            setup.installed.is_some() || !self.tool.is_empty(),
        )
    }

    /// The lockfiles a run with these flags writes for the loaded config, each
    /// with the config files whose tools it locks.
    pub(crate) fn lockfile_targets(
        &self,
        config: &Config,
    ) -> indexmap::IndexMap<PathBuf, Vec<PathBuf>> {
        let scoped = self.config_paths_in_lock_scope(config, &config.config_files);
        self.get_lockfile_targets(config, &config.config_files, &scoped)
    }

    fn config_paths_in_lock_scope(
        &self,
        config: &Config,
        effective_config_files: &ConfigMap,
    ) -> BTreeSet<PathBuf> {
        if self.global {
            return effective_config_files
                .keys()
                .filter(|path| crate::config::is_global_config(path))
                .cloned()
                .collect();
        }
        if let Some(monorepo_root) = config.monorepo_lockfile_root() {
            return effective_config_files
                .keys()
                .filter(|path| {
                    !crate::config::is_global_config(path) && path.starts_with(&monorepo_root)
                })
                .cloned()
                .collect();
        }
        let target_root = Self::target_lock_scope_root(config);

        effective_config_files
            .iter()
            .filter_map(|(path, cf)| {
                if crate::config::is_global_config(path) {
                    return None;
                }
                let target_root = target_root.as_ref()?;
                (cf.project_root()
                    .unwrap_or_else(|| cf.config_root())
                    .as_path()
                    == target_root)
                    .then(|| path.clone())
            })
            .collect()
    }

    /// The configs whose lockfiles an install regenerates: those of the config
    /// root plain `mise lock` locks, and those of any other lockfile that a tool
    /// the command installed or a config it edited writes to. A project install
    /// therefore leaves the global lockfile alone unless it installed a global
    /// tool, and `mise use -g` or `mise unuse -g` still update it. An install for a
    /// monorepo adds the lockfiles of `self.projects`.
    fn config_paths_after_install(
        &self,
        config: &Config,
        effective_config_files: &ConfigMap,
        tasks: &BTreeMap<String, Task>,
        installed: &[crate::toolset::ToolVersion],
    ) -> BTreeSet<PathBuf> {
        let monorepo_root = config.monorepo_lockfile_root();
        let in_projects = self.config_paths_in_projects(config, effective_config_files, tasks);
        let changed_lockfiles = installed
            .iter()
            .filter_map(|tv| lockfile::lockfile_path_for_tool_source(config, tv.request.source()))
            .map(|(path, _)| path)
            .chain(
                crate::config::config_file::saved_configs()
                    .iter()
                    .chain(&in_projects)
                    .map(|path| {
                        lockfile::lockfile_path_for_config(path, monorepo_root.as_deref()).0
                    }),
            )
            .collect::<Vec<_>>();
        let mut scoped = self.config_paths_in_lock_scope(config, effective_config_files);
        scoped.extend(
            effective_config_files
                .keys()
                .filter(|path| {
                    let (lockfile_path, _) =
                        lockfile::lockfile_path_for_config(path, monorepo_root.as_deref());
                    changed_lockfiles
                        .iter()
                        .any(|changed| lockfile::same_file_path(changed, &lockfile_path))
                })
                .cloned(),
        );
        scoped
    }

    /// The configs of the monorepo projects that `self.projects` adds. A project uses a tool
    /// that its config or one of its tasks asks for.
    fn config_paths_in_projects(
        &self,
        config: &Config,
        effective_config_files: &ConfigMap,
        tasks: &BTreeMap<String, Task>,
    ) -> Vec<PathBuf> {
        let Some(root) = config
            .monorepo_root()
            .filter(|_| self.projects != LockedProjects::Current)
        else {
            return vec![];
        };
        let mut paths = (effective_config_files.keys())
            .filter(|path| !crate::config::is_global_config(path) && path.starts_with(&root))
            .cloned()
            .collect::<Vec<_>>();
        if let LockedProjects::Using(tools) = &self.projects {
            let used_by_tasks = (tasks.values())
                .filter(|task| {
                    (task.tool_args())
                        .is_ok_and(|args| args.iter().any(|arg| tools.contains(&arg.ba.short)))
                })
                .filter_map(|task| {
                    task.tool_lock_config_path(config, effective_config_files, &paths)
                })
                .collect::<BTreeSet<_>>();
            paths.retain(|path| {
                used_by_tasks.contains(path)
                    || (effective_config_files[path].to_tool_request_set())
                        .is_ok_and(|trs| trs.tools.keys().any(|ba| tools.contains(&ba.short)))
            });
        }
        paths
    }

    fn target_lock_scope_root(config: &Config) -> Option<PathBuf> {
        config.project_root.clone().or_else(|| {
            config
                .config_files
                .iter()
                .find(|(path, cf)| {
                    cf.source().is_mise_toml() && !crate::config::is_global_config(path)
                })
                .map(|(_, cf)| cf.config_root())
        })
    }

    /// Whether any tool this run asked for comes from a global mise.toml, meaning
    /// `--global` would have something to lock even though the project scope is empty.
    ///
    /// This also covers a config reached through two paths, such as a dotfiles repo
    /// that symlinks ~/.config/mise/config.toml to its own mise.toml: the single
    /// merged config counts as global, so plain `mise lock` finds nothing.
    ///
    /// Tool selectors are honored so `mise lock node` never points at `--global`
    /// for some unrelated tool that happens to live in the global config.
    fn global_config_declares_tools(&self, toolset: &Toolset) -> bool {
        toolset.list_current_versions().iter().any(|(backend, tv)| {
            if !self.tool.is_empty()
                && !self
                    .tool
                    .iter()
                    .any(|requested| requested.ba.as_ref() == backend.ba().as_ref())
            {
                return false;
            }
            matches!(tv.request.source(), ToolSource::MiseToml(path) if crate::config::is_global_config(path))
        })
    }

    /// Collect distinct lockfile targets from config files.
    /// Returns an ordered map of lockfile_path -> list of config paths that contribute to it.
    fn get_lockfile_targets(
        &self,
        config: &Config,
        effective_config_files: &ConfigMap,
        scoped_config_paths: &BTreeSet<PathBuf>,
    ) -> indexmap::IndexMap<PathBuf, Vec<PathBuf>> {
        let mut targets: indexmap::IndexMap<PathBuf, Vec<PathBuf>> = indexmap::IndexMap::new();
        for (path, cf) in effective_config_files.iter() {
            if !scoped_config_paths.contains(path) {
                continue;
            }
            if !cf.source().is_mise_toml() {
                continue;
            }
            let (lockfile_path, is_local) = lockfile::lockfile_path_for_config(
                path,
                config.monorepo_lockfile_root().as_deref(),
            );
            if self.local && !is_local {
                continue;
            }
            if self.lockfiles.as_ref().is_some_and(|only| {
                !only
                    .iter()
                    .any(|lockfile| lockfile::same_file_path(lockfile, &lockfile_path))
            }) {
                continue;
            }
            // One lockfile can be reached through two spellings, such as a
            // ~/.config/mise symlinked into a dotfiles checkout whose
            // config.toml is also found by walking up from inside it. Two
            // targets for one file would each rewrite it from their own tools.
            let key = targets
                .keys()
                .find(|existing| lockfile::same_file_path(existing, &lockfile_path))
                .cloned()
                .unwrap_or(lockfile_path);
            targets.entry(key).or_default().push(path.clone());
        }
        targets
    }

    fn target_platforms(&self, lockfile_path: &Path, after_install: bool) -> Result<Vec<Platform>> {
        let platforms = self.determine_target_platforms(lockfile_path)?;
        // An install records its own artifact, so a lockfile written elsewhere
        // still gains an entry for this platform.
        Ok(if after_install && self.platform.is_empty() {
            with_platform(platforms, Platform::current())
        } else {
            platforms
        })
    }

    fn determine_target_platforms(&self, lockfile_path: &Path) -> Result<Vec<Platform>> {
        match self.explicit_platforms()? {
            Some(platforms) => Ok(platforms),
            None => lockfile::determine_existing_platforms(lockfile_path),
        }
    }

    /// The platforms `--platform` names, with `common` expanded, or `None` without the flag.
    fn explicit_platforms(&self) -> Result<Option<Vec<Platform>>> {
        if self.platform.is_empty() {
            return Ok(None);
        }
        let mut platforms = BTreeSet::new();
        for name in &self.platform {
            if name == COMMON {
                platforms.extend(lockfile::default_platforms());
                continue;
            }
            let platform = Platform::parse(name)
                .and_then(|platform| platform.validate().map(|()| platform))
                .wrap_err_with(|| {
                    format!(
                        "invalid `--platform` value `{name}`: use a platform such as `linux-x64`, or `{COMMON}` for the platforms a new lockfile gets by default"
                    )
                })?;
            platforms.insert(platform);
        }
        Ok(Some(platforms.into_iter().collect()))
    }

    /// Collect tools that belong to a given lockfile target.
    /// Only includes tools whose source config maps to the target lockfile path.
    async fn get_tools_to_lock(
        &self,
        context: &LockCollectionContext<'_>,
        target_lockfile_path: &Path,
        config_paths: &[PathBuf],
        merged: Option<&Lockfile>,
    ) -> Result<Vec<LockTool>> {
        let config = context.config;
        let ts = context.toolset;
        let config_paths_set: BTreeSet<&PathBuf> = config_paths.iter().collect();
        // An untrusted lockfile may not choose a backend.
        let target_lockfile = lockfile::read_lockfile_as_trusted(config, target_lockfile_path)?;

        let mut all_tools: Vec<LockTool> = Vec::new();
        let locks_here = |source: &ToolSource| {
            lockfile::lockfile_path_for_tool_source(config, source).is_some_and(
                |(source_lockfile, _)| {
                    lockfile::same_file_path(&source_lockfile, target_lockfile_path)
                },
            )
        };

        // First pass: tools from the resolved toolset whose source maps to this lockfile
        for (backend, tv) in ts.list_current_versions() {
            if let Some((source_lockfile, _)) =
                lockfile::lockfile_path_for_tool_source(config, tv.request.source())
            {
                if !lockfile::same_file_path(&source_lockfile, target_lockfile_path) {
                    continue;
                }
            } else if tv.request.source().path().is_some() {
                // Path-backed sources that do not map to a mise lockfile, such
                // as .tool-versions, should not be folded into an arbitrary
                // project mise.lock. Tool stubs map through the pass below.
                continue;
            } else {
                if Settings::get().generate_lockfiles() {
                    // Complete generation is owned by configuration, not temporary
                    // CLI/environment overrides. Explicit lock selectors are applied below.
                    continue;
                }
                // Tools without a source path (env vars, CLI args) go to mise.lock only
                let is_base_lockfile = target_lockfile_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n == "mise.lock");
                if !is_base_lockfile {
                    continue;
                }
            }
            // Skip unresolved symbolic versions (e.g., a lockfile poisoned with "latest"
            // as the version). Pass 2's fallback will resolve these to a concrete version.
            if tv.version == "latest"
                || backend
                    .ba()
                    .backend()
                    .is_ok_and(|backend| backend.is_rolling_channel(&tv.version))
            {
                continue;
            }
            push_unique_lock_tool(&mut all_tools, (backend.ba().as_ref().clone(), tv));
        }

        // Second pass: iterate config files matching this lockfile to catch
        // tools that were overridden by a higher-priority config
        for (path, cf) in context.config_files.iter() {
            let source = cf.source();
            let source_lockfile_matches = lockfile::lockfile_path_for_tool_source(config, &source)
                .is_some_and(|(source_lockfile, _)| {
                    lockfile::same_file_path(&source_lockfile, target_lockfile_path)
                });
            if !(config_paths_set.contains(path)
                || source.is_idiomatic_version_file() && source_lockfile_matches)
            {
                continue;
            }
            let requests = match context.projects {
                Some(projects) => projects.tool_requests_of(cf.as_ref()),
                None => cf.to_tool_request_set(),
            };
            let requests = match requests {
                Err(error) if Settings::get().generate_lockfiles() => return Err(error),
                result => result,
            };
            if let Ok(trs) = requests {
                for (ba, requests, source) in trs.iter() {
                    for request in requests {
                        if Settings::get().generate_lockfiles() {
                            ba.backend()?;
                        }
                        if ba.backend().is_ok() {
                            // Check if the resolved toolset has a matching request that was
                            // resolved through this lockfile. An equal request from a config
                            // that writes elsewhere was pinned by that other lockfile.
                            let mut matched_resolved = false;
                            if let Some(resolved_tv) = ts.versions.get(ba.as_ref()) {
                                for tv in &resolved_tv.versions {
                                    if request_matches(&tv.request, request)
                                        && locks_here(tv.request.source())
                                        // The lockfile, or this file's project, chose it.
                                        && (context.projects.is_none()
                                            || tv.resolved_from_lockfile()
                                            || tv.ba().full() == ba.full())
                                        && tv.version != "latest"
                                        && !ba.backend().is_ok_and(|backend| {
                                            backend.is_rolling_channel(&tv.version)
                                        })
                                    {
                                        matched_resolved = true;
                                        let mut tv = tv.clone();
                                        tv.request.set_source(source.clone());
                                        tv.request.copy_platform_options(request);
                                        let ba = match context.projects {
                                            Some(_) => tv.ba().clone(),
                                            None => ba.as_ref().clone(),
                                        };
                                        push_unique_lock_tool(&mut all_tools, (ba, tv));
                                    }
                                }
                            }
                            let requested_tool = self.tool.is_empty()
                                || self.tool.iter().any(|tool| tool.ba.as_ref() == ba.as_ref());
                            let active_unresolved = requested_tool
                                && ts.versions.get(ba.as_ref()).is_some_and(|tvl| {
                                    tvl.requests.iter().any(|active| {
                                        request_matches(active, request)
                                            && locks_here(active.source())
                                    })
                                });
                            // Resolve overridden requests through the same path as active
                            // tools when the request cannot be copied from the resolved
                            // toolset. These cases bypass this lockfile's pinned version.
                            let unlock_overridden = active_unresolved
                                || Settings::get().generate_lockfiles()
                                || request.version() == "latest"
                                || source.is_idiomatic_version_file();
                            // A request shadowed by a config that writes a different lockfile
                            // (e.g. a global `hk = "1"` under a project `hk = "1.58.1"`) still
                            // belongs in this one. Resolve it through its own lock entry so
                            // `mise lock --global` keeps the pinned version. When the winning
                            // request also writes here, it alone describes this lockfile.
                            let shadowed_elsewhere =
                                !ts.versions.get(ba.as_ref()).is_some_and(|tvl| {
                                    tvl.requests
                                        .iter()
                                        .any(|active| locks_here(active.source()))
                                });
                            let should_resolve_overridden =
                                unlock_overridden || requested_tool && shadowed_elsewhere;
                            // The shared backend follows the lockfile with the highest
                            // precedence, which is the shadowing config's. Lock this
                            // request under the backend this lockfile records for it.
                            let own_backend_request;
                            let request = match shadowed_elsewhere
                                .then(|| {
                                    target_lockfile
                                        .locked_backend(&ba.short, Some(&request.version()))
                                })
                                .flatten()
                            {
                                Some(locked) if locked != ba.stored_full() => {
                                    own_backend_request =
                                        request.clone().with_backend(crate::args::BackendArg::new(
                                            ba.short.clone(),
                                            Some(locked),
                                        ));
                                    &own_backend_request
                                }
                                _ => request,
                            };
                            if !matched_resolved && should_resolve_overridden {
                                let mut resolve_options = match request
                                    .resolve_options(context.resolve_options)
                                {
                                    Ok(opts) => opts,
                                    Err(err) => {
                                        if active_unresolved || Settings::get().generate_lockfiles()
                                        {
                                            return Err(err.wrap_err(format!(
                                                    "failed to resolve options for {request} for lockfile {}",
                                                    display_path(target_lockfile_path)
                                                )));
                                        } else {
                                            debug!(
                                                "failed to resolve options for {request}: {err}"
                                            );
                                            continue;
                                        }
                                    }
                                };
                                if unlock_overridden && !Settings::get().generate_lockfiles() {
                                    resolve_options.use_locked_version = false;
                                }
                                if resolve_options.before_date.is_some() {
                                    resolve_options.latest_versions = true;
                                }
                                match resolve_for_lock(config, request, &mut resolve_options).await
                                {
                                    Ok(tv) => {
                                        // A lock entry may bind the version to
                                        // another backend; keep the pair on it.
                                        push_unique_lock_tool(
                                            &mut all_tools,
                                            (tv.ba().clone(), tv),
                                        );
                                    }
                                    Err(err) => {
                                        if active_unresolved || Settings::get().generate_lockfiles()
                                        {
                                            return Err(err.wrap_err(format!(
                                                "failed to resolve {request} for lockfile {}",
                                                display_path(target_lockfile_path)
                                            )));
                                        } else {
                                            debug!("failed to resolve overridden {request}: {err}");
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Third pass: tool stubs that read their entries from this lockfile.
        // They are not part of any config, so nothing above sees them.
        let python_named = self.tool.iter().any(|t| t.ba.short == "python");
        // The tools of stubs and tasks that a filtered `mise lock` does not name. It keeps the
        // Pythons they select.
        let mut unnamed_requests = Vec::new();
        for (path, stub) in live_tool_stubs(target_lockfile_path, config_paths, merged)? {
            // The error of a file that does not parse quotes its content, and the
            // file is one the lockfile names, so only the debug log carries it.
            let skip = |err: jdx_err::Report| {
                warn!(
                    "skipping tool stub {}: not a valid tool stub",
                    display_path(&path)
                );
                debug!("tool stub {}: {err:#}", display_path(&path));
            };
            let stub = match stub {
                Ok(stub) => stub,
                Err(err) => {
                    skip(err);
                    continue;
                }
            };
            // Safe mode keeps project config inert, and a stub's options (an http
            // `url`, a github `api_url`, `install_env`, ...) are the project's
            // tool options. Its lock entries stay as they are.
            if Settings::safe_mode() && stub.has_tool_options() {
                warn!(
                    "skipping tool stub {} in safe mode: its tool options apply only outside safe mode",
                    display_path(&path)
                );
                continue;
            }
            let request = match stub.to_tool_request(&path) {
                Ok(request) => request,
                Err(err) => {
                    skip(err);
                    continue;
                }
            };
            // `mise lock node` must not fail on an unrelated stub.
            if !self.tool.is_empty()
                && !self
                    .tool
                    .iter()
                    .any(|tool| tool.ba.as_ref() == request.ba().as_ref())
            {
                unnamed_requests.push(request);
                continue;
            }
            let mut resolve_options = request.resolve_options(context.resolve_options)?;
            let tv = resolve_for_lock(config, &request, &mut resolve_options)
                .await
                .wrap_err_with(|| {
                    format!(
                        "failed to resolve tool stub {} for lockfile {}",
                        display_path(&path),
                        display_path(target_lockfile_path)
                    )
                })?;
            push_unique_lock_tool(&mut all_tools, (tv.ba().clone(), tv));
        }

        let platforms = self.target_platforms(target_lockfile_path, context.after_install)?;
        unnamed_requests.extend(
            self.add_task_tools_to_lock(
                config,
                target_lockfile_path,
                config_paths,
                context,
                &mut all_tools,
            )
            .await?,
        );

        // Version arguments change what a tool is locked at, so those settle below.
        if let Some(projects) = context.projects.filter(|_| self.tool.is_empty()) {
            settle_lock_backends(
                config,
                projects,
                &target_lockfile,
                target_lockfile_path,
                &platforms,
                &mut all_tools,
            )
            .await?;
        }

        if self.tool.is_empty() {
            let requests = selected_python_requests(&all_tools, &platforms)?;
            // The entries of a platform this run does not lock stay, and so do their Pythons.
            let kept = other_selected_pythons(
                all_tools.iter().map(|(_, tv)| &tv.request),
                &target_lockfile.known_platforms(&platforms),
                &requests.iter().map(|python| python.version()).collect(),
            );
            self.add_selected_python_locks(
                config,
                context,
                target_lockfile_path,
                requests,
                &mut all_tools,
            )
            .await?;
            keep_locked_python_entries(config, context, kept, &mut all_tools).await?;
            Ok(all_tools)
        } else {
            // The request a tool arg names for this tool, if any. A bare name
            // (`mise lock hk`) selects the tool under any backend: a shadowed
            // request is locked under this lockfile's own backend, which the
            // arg's backend need not match. The last arg naming a tool wins, as
            // it does for the config bump.
            let specified_request = |ba: &crate::args::BackendArg| {
                self.tool
                    .iter()
                    .rev()
                    .find(|t| {
                        (!t.ba.short.contains(':') && t.ba.short == ba.short)
                            || t.ba.full() == ba.full()
                    })
                    .map(|t| t.tvr.clone())
            };
            // The Pythons that the tools, stubs and task tools this run does not
            // name select.
            let mut other_python_requests = selected_python_requests(
                all_tools
                    .iter()
                    .filter(|(ba, _)| specified_request(ba).is_none()),
                &platforms,
            )?;
            other_python_requests.extend(other_selected_pythons(
                &unnamed_requests,
                &platforms,
                &BTreeSet::new(),
            ));
            let known = target_lockfile.known_platforms(&platforms);
            let other_pythons = other_selected_pythons(
                all_tools
                    .iter()
                    .map(|(_, tv)| &tv.request)
                    .chain(&unnamed_requests),
                &known,
                &BTreeSet::new(),
            );
            let project_python: Vec<LockTool> = all_tools
                .iter()
                .filter(|(ba, _)| ba.short == "python" && specified_request(ba).is_none())
                .cloned()
                .collect();
            // For `tool@latest`, we want upgrade semantics: resolve "latest" to an
            // installed concrete version and lock that. Writing the literal "latest"
            // string to the lockfile would be a bug. Use the backend's own resolver so
            // we don't impose a semver ordering on tools that don't follow semver.
            let mut tools: Vec<LockTool> = Vec::new();
            for (ba, mut tv) in all_tools
                .into_iter()
                .filter(|(ba, _)| specified_request(ba).is_some())
            {
                if let Some(Some(request)) = specified_request(&ba) {
                    let version = request.version();
                    let backend = crate::backend::get(&ba);
                    let effective_version = match &backend {
                        Some(backend) => config.resolve_alias(backend, &version).await?,
                        None => version.clone(),
                    };
                    let mut request = ToolRequest::new_with_options(
                        Arc::new(ba.clone()),
                        &effective_version,
                        tv.request.options(),
                        ToolSource::Argument,
                    );
                    if let Ok(request) = &mut request {
                        request.set_source(tv.request.source().clone());
                        request.set_lockfile_scope(tv.request.lockfile_scope().clone());
                        request.copy_platform_options(&tv.request);
                    }
                    let resolve_options = request
                        .as_ref()
                        .ok()
                        .and_then(|request| request.resolve_options(context.resolve_options).ok());
                    let is_rolling = backend
                        .as_ref()
                        .is_some_and(|backend| backend.is_rolling_channel(&effective_version));
                    // An installed exact pin resolves to itself, so `--bump` has
                    // nothing to look up for it. `latest` and rolling channels are
                    // selectors even when a directory by that name is installed.
                    let installed_exact = !is_rolling
                        && effective_version != "latest"
                        && backend.is_some_and(|backend| {
                            backend
                                .list_installed_versions()
                                .contains(&effective_version)
                        });
                    if let (Ok(request), Some(mut resolve_options)) = (request, resolve_options)
                        && (self.bump || resolve_options.before_date.is_some() || is_rolling)
                    {
                        if self.bump && installed_exact {
                            // The request itself, not the configured tool's, so an
                            // alias is locked as the version it resolved to.
                            tv = ToolVersion::new(request, effective_version);
                        } else {
                            resolve_options.use_locked_version = false;
                            resolve_options.latest_versions = true;
                            match resolve_keeping_locked(config, &request, &resolve_options).await {
                                Ok(resolved_tv) => tv = resolved_tv,
                                Err(err) if is_rolling => {
                                    return Err(err.wrap_err(format!(
                                        "failed to resolve specified rolling channel {request}"
                                    )));
                                }
                                // Keeping the locked version would report success for a
                                // bump that never looked at the remote versions.
                                Err(err) if self.bump => {
                                    return Err(err.wrap_err(format!(
                                        "failed to resolve {request} for `mise lock --bump`"
                                    )));
                                }
                                Err(err) => debug!("failed to resolve specified {request}: {err}"),
                            }
                        }
                    } else if version == "latest" {
                        if let Some(latest_version) = crate::backend::get(&ba)
                            .and_then(|b| {
                                b.latest_installed_version(Some("latest".to_string())).ok()
                            })
                            .flatten()
                        {
                            tv.version = latest_version;
                        }
                    } else {
                        tv.version = version;
                    }
                }
                tools.push((ba, tv));
            }
            // Deduplicate after potential "latest" -> concrete-version resolution.
            let mut unique_tools = Vec::with_capacity(tools.len());
            for tool in tools {
                push_unique_lock_tool(&mut unique_tools, tool);
            }
            let settle = async |tools: &mut Vec<LockTool>| match context.projects {
                Some(projects) => {
                    settle_lock_backends(
                        config,
                        projects,
                        &target_lockfile,
                        target_lockfile_path,
                        &platforms,
                        tools,
                    )
                    .await
                }
                None => Ok(()),
            };
            settle(&mut unique_tools).await?;
            // A tool that now comes from another backend selects no Python there.
            let mut python_requests = selected_python_requests(&unique_tools, &platforms)?;
            // The python entries are rebuilt from the returned set, so once it
            // holds any python, the Pythons that other tools select must be in
            // it too. `mise lock python` locks them; otherwise they keep the
            // entry they have, as the tools that select them are not locked.
            let mut kept_python_requests = if python_named {
                python_requests.append(&mut other_python_requests);
                Vec::new()
            } else if python_requests.is_empty() {
                Vec::new()
            } else {
                other_python_requests
            };
            if !python_requests.is_empty() {
                let locked: BTreeSet<_> = python_requests
                    .iter()
                    .map(|python| python.version())
                    .collect();
                kept_python_requests.extend(
                    other_pythons
                        .into_iter()
                        .chain(other_selected_pythons(
                            unique_tools.iter().map(|(_, tv)| &tv.request),
                            &known,
                            &locked,
                        ))
                        .filter(|python| !locked.contains(&python.version())),
                );
            }
            // Generate rebuilds every tool in the returned set from scratch, so a
            // pipx tool's Python would replace the project's own Python entries.
            if !python_requests.is_empty() && Settings::get().generate_lockfiles() {
                for tool in project_python {
                    push_unique_lock_tool(&mut unique_tools, tool);
                }
                settle(&mut unique_tools).await?;
            }
            self.add_selected_python_locks(
                config,
                context,
                target_lockfile_path,
                python_requests,
                &mut unique_tools,
            )
            .await?;
            keep_locked_python_entries(config, context, kept_python_requests, &mut unique_tools)
                .await?;
            Ok(unique_tools)
        }
    }

    async fn add_selected_python_locks(
        &self,
        config: &Arc<Config>,
        context: &LockCollectionContext<'_>,
        target_lockfile_path: &Path,
        requests: Vec<ToolRequest>,
        tools: &mut Vec<LockTool>,
    ) -> Result<()> {
        for request in requests {
            let mut opts = request.resolve_options(context.resolve_options)?;
            let tv = resolve_for_lock(config, &request, &mut opts)
                .await
                .wrap_err_with(|| {
                    format!(
                        "failed to resolve selected Python dependency {request} for lockfile {}",
                        display_path(target_lockfile_path)
                    )
                })?;
            push_unique_lock_tool(tools, (tv.ba().clone(), tv));
        }
        Ok(())
    }

    async fn add_task_tools_to_lock(
        &self,
        config: &Arc<Config>,
        target_lockfile_path: &Path,
        config_paths: &[PathBuf],
        context: &LockCollectionContext<'_>,
        all_tools: &mut Vec<LockTool>,
    ) -> Result<Vec<ToolRequest>> {
        let mut unnamed_requests = Vec::new();
        for task in context.tasks.values() {
            let Some(config_path) =
                task.tool_lock_config_path(config, context.config_files, config_paths)
            else {
                continue;
            };
            let (task_lockfile_path, _) = lockfile::lockfile_path_for_config(
                &config_path,
                config.monorepo_lockfile_root().as_deref(),
            );
            if !lockfile::same_file_path(&task_lockfile_path, target_lockfile_path) {
                continue;
            }

            for tool in task.tool_args().map_err(|err| {
                err.wrap_err(format!("failed to parse tools for task `{}`", task.name))
            })? {
                let named = self.tool.is_empty()
                    || self.tool.iter().any(|requested| requested.ba == tool.ba);
                if !named {
                    // A filtered `mise lock` keeps the Pythons that the task
                    // tools it does not name select.
                    if let Some(request) = &tool.tvr {
                        // Read the task's own lockfile, as the named branch does.
                        unnamed_requests.push(request.declared_in(
                            tool.ba.clone(),
                            ToolSource::MiseToml(config_path.clone()),
                        )?);
                    }
                    continue;
                }
                let Some(request) = tool.tvr else {
                    continue;
                };
                // A task loads without trust because it is inert until it
                // runs, but its tools are resolved here. Their options need
                // the trust they need on a `[tools]` entry of the config the
                // task is locked for.
                if tool.ba.explicit_opts().is_some_and(|opts| !opts.is_empty()) {
                    trust_check(&config_path)?;
                }
                // So does a tool key that is a URL off a public forge, which
                // gets the user's logins for its host when it is fetched.
                if crate::backend::url_logins::tool_key_login_url(&tool.ba.full()).is_some() {
                    trust_check(&config_path)?;
                }
                let request = request
                    .declared_in(tool.ba.clone(), ToolSource::MiseToml(config_path.clone()))
                    .map_err(|err| {
                        err.wrap_err(format!(
                            "failed to prepare tool `{}` for task `{}`",
                            tool.ba.short, task.name
                        ))
                    })?;
                let mut resolve_options = request
                    .resolve_options(context.resolve_options)
                    .map_err(|err| {
                        err.wrap_err(format!(
                            "failed to resolve options for task tool `{}` in task `{}`",
                            tool.ba.short, task.name
                        ))
                    })?;
                if self.bump {
                    resolve_options.use_locked_version = false;
                }
                // A release-age cutoff, which applies by default, limits only
                // the choice of a new version. It does not unlock an entry.
                if self.bump || resolve_options.before_date.is_some() {
                    resolve_options.latest_versions = true;
                }
                let tv = resolve_for_lock(config, &request, &mut resolve_options)
                    .await
                    .map_err(|err| {
                        err.wrap_err(format!(
                            "failed to resolve task tool `{}` for task `{}`",
                            tool.ba.short, task.name
                        ))
                    })?;
                push_unique_lock_tool(all_tools, (tool.ba.as_ref().clone(), tv));
            }
        }
        Ok(unnamed_requests)
    }

    fn platform_selection(&self, settings: &Settings) -> Result<PlatformSelection> {
        Ok(if !self.platform.is_empty() {
            PlatformSelection::Explicit(
                // The platforms of `common` are not named one by one: many tools have no
                // build for some of them, so those stay quiet as they do by default.
                self.platform
                    .iter()
                    .filter(|platform| *platform != COMMON)
                    .map(|platform| {
                        Platform::parse(platform)
                            .map_or_else(|_| platform.clone(), |platform| platform.to_key())
                    })
                    .collect(),
            )
        } else if let Some(configured) = settings.lockfile_platforms()? {
            PlatformSelection::Configured(configured.iter().map(Platform::to_key).collect())
        } else {
            PlatformSelection::Default
        })
    }

    async fn process_tools(
        &self,
        settings: &Settings,
        tools: &[LockTool],
        platforms: &[Platform],
        lockfile: &mut Lockfile,
    ) -> Result<(
        Vec<LockTaskResult>,
        Vec<String>,
        lockfile::write::LockfileUpdate<'static>,
    )> {
        let jobs = crate::jobs::resolve(settings.jobs, self.jobs);
        let semaphore = Arc::new(Semaphore::new(jobs));
        let mut jset: JoinSet<LockTaskOutcome> = JoinSet::new();
        let mut results = Vec::new();

        let mpr = MultiProgressReport::get();

        let all_tasks = platform_tasks(tools, platforms);

        let total_tasks = all_tasks.len();
        let pr = mpr.add("lock");
        pr.set_length(total_tasks as u64);

        // Spawn tasks for each tool/platform variant combination
        for (ba, mut tv, platform) in all_tasks {
            let semaphore = semaphore.clone();
            let backend = crate::backend::get(&ba);

            let locked_backend = locked_backend(&ba);
            // The resolution reports options it cannot work out as empty; keep them unknown.
            let target = crate::backend::platform_target::PlatformTarget::new(platform.clone());
            let options = backend
                .as_ref()
                .and_then(|backend| backend.locked_options(&tv.request, &target).ok());
            if let Some(options) = &options {
                lockfile::generate::use_locked_nixpkgs(lockfile, &ba, &mut tv, options);
            }
            // Say why a platform is left out also if the lockfile records that already.
            // An install in merge mode doesn't get here: `auto_lock_new_versions` skips those.
            tv.lock_unsupported_platforms.clear();
            jset.spawn(async move {
                let _permit = semaphore.acquire().await;
                let request = tv.request.clone();
                let resolution = lockfile::resolve_tool_lock_info(ba, tv, platform, backend).await;
                (request, locked_backend, options, resolution)
            });
        }

        // Collect all results
        // Defer resolution errors until after all results are applied so unaffected
        // tools' entries aren't lost.
        let mut completed = 0;
        let mut resolution_errors: Vec<String> = Vec::new();
        let mut update = lockfile::write::LockfileUpdate::merging(lockfile);
        let mut skip_warnings = SkipWarnings {
            unsupported: crate::lockfile::UnsupportedPlatforms::new(
                self.platform_selection(settings)?.named(),
            ),
            ..Default::default()
        };
        while let Some(result) = jset.join_next().await {
            completed += 1;
            match result {
                Ok((request, backend, options, resolution)) => {
                    // Named the way the lockfile keys the tool.
                    let short =
                        crate::toolset::install_state::state_short(&resolution.0).into_owned();
                    let version = resolution.1.clone();
                    let platform_key = resolution.3.to_key();
                    let resolution_error = resolution.4.as_ref().err().cloned();
                    let error_is_fatal = matches!(
                        resolution.7,
                        crate::lockfile::LockResolutionStatus::Required
                            | crate::lockfile::LockResolutionStatus::Unsolvable
                    );
                    let no_build =
                        resolution.7 == crate::lockfile::LockResolutionStatus::Unsupported;
                    if let Some(msg) = &resolution_error {
                        skip_warnings.record(&short, &version, &platform_key, msg, resolution.7);
                    }
                    pr.set_message(format!("{}@{} {}", short, version, platform_key));
                    pr.set_position(completed);
                    match lockfile::apply_lock_result(lockfile, &mut update, &request, resolution)
                        .await
                    {
                        // An entry that would point at bytes no one checked
                        // leaves the lockfile as it was.
                        Err(e) if lockfile::write::leaves_lockfile_unwritten(&e) => {
                            jset.shutdown().await;
                            pr.finish();
                            return Err(e);
                        }
                        Err(e) => {
                            resolution_errors.push(e.to_string());
                            results.push(LockTaskResult {
                                short,
                                version,
                                platform: platform_key,
                                backend,
                                options,
                                status: LockTaskStatus::ProvenanceFailed,
                            });
                        }
                        // A resolution that wrote nothing is a skip, not an
                        // update — backends that can't resolve metadata without
                        // installing return empty info rather than an error.
                        Ok(applied) => {
                            if applied && resolution_error.is_none() {
                                skip_warnings.unsupported.record_resolved(
                                    &short,
                                    &version,
                                    &platform_key,
                                );
                            }
                            let (status, resolution_error) =
                                classify_lock_result(resolution_error, error_is_fatal, applied);
                            if let Some(error) = resolution_error {
                                resolution_errors.push(error);
                            }
                            let status = match status {
                                LockTaskStatus::Unresolved if no_build => LockTaskStatus::NoBuild,
                                status => status,
                            };
                            results.push(LockTaskResult {
                                short,
                                version,
                                platform: platform_key,
                                backend,
                                options,
                                status,
                            });
                        }
                    }
                }
                Err(e) => {
                    warn!("Task failed: {}", e);
                }
            }
        }
        for warning in skip_warnings.messages() {
            warn!("{warning}");
        }

        // Report entries actually written, not tasks attempted
        let updated = results
            .iter()
            .filter(|result| matches!(result.status, LockTaskStatus::Updated))
            .count();
        pr.finish_with_message(format!("{} platform entries", updated));

        Ok((results, resolution_errors, update))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bump_treats_only_semver_decreases_as_downgrades() {
        assert!(is_downgrade("0.163.0", "0.166.0"));
        assert!(is_downgrade("1.0.0-alpha.1", "1.0.0"));
        assert!(!is_downgrade("0.168.0", "0.166.0"));
        assert!(!is_downgrade("0.166.0", "0.166.0"));
        // No known order: commit SHAs, dates, channels never count.
        assert!(!is_downgrade("a1b2c3d", "e4f5a6b"));
        assert!(!is_downgrade("2024.01.15", "2024.02.01"));
        assert!(!is_downgrade("nightly", "0.166.0"));
    }

    #[test]
    fn task_snapshot_rejects_stale_inline_packages() -> Result<()> {
        use crate::config::config_file::{ConfigFile, mise_toml::MiseToml};

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("mise.toml");
        let source = "[tasks.build]\nrun = 'true'\npackages = { zlib = '1' }\n";
        fs::write(&path, source)?;
        let config = MiseToml::from_file(&path)?;
        let tasks = BTreeMap::from([("build".to_owned(), config.tasks()[0].clone())]);
        fs::write(&path, source.replace("'1'", "'2'"))?;
        let mut snapshots = BTreeMap::from([(path.clone(), Some(fs::read(path)?))]);
        assert!(snapshot_task_files(&tasks, &mut snapshots).is_err());
        Ok(())
    }

    #[test]
    fn task_snapshot_rejects_changes_before_and_after_snapshot() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("build");
        fs::write(&path, "#MISE packages = { zlib = '1' }\n")?;
        let load = || Task::from_path_unrendered_with_cf(&path, dir.path(), dir.path(), None);
        let tasks = BTreeMap::from([("build".to_owned(), load()?)]);
        let mut snapshots = BTreeMap::new();
        snapshot_task_files(&tasks, &mut snapshots)?;
        fs::write(&path, "#MISE packages = { zlib = '2' }\n")?;
        assert!(verify_generation_snapshots(snapshots.iter()).is_err());
        assert!(snapshot_task_files(&tasks, &mut BTreeMap::new()).is_err());
        let newer = BTreeMap::from([("build".to_owned(), load()?)]);
        assert!(snapshot_task_files(&newer, &mut snapshots).is_err());
        Ok(())
    }

    #[test]
    fn local_task_files_skips_unfetched_remote_sources() {
        let task = |file: &str| {
            let mut task = Task::default();
            task.file = Some(PathBuf::from(file));
            task
        };
        let tasks = BTreeMap::from([
            (
                "git".to_string(),
                task("git::https://github.com/jdx/mise.git//xtasks/a?ref=v1"),
            ),
            ("http".to_string(), task("https://example.com/task.sh")),
            ("local".to_string(), task("tasks/build")),
            ("inline".to_string(), Task::default()),
        ]);
        assert_eq!(
            local_task_files(&tasks).collect::<Vec<_>>(),
            vec![&PathBuf::from("tasks/build")]
        );
    }

    #[test]
    fn with_platform_adds_a_platform_the_lockfile_lacks() {
        let linux = Platform::parse("linux-x64").unwrap();
        let macos = Platform::parse("macos-arm64").unwrap();
        assert_eq!(
            with_platform(vec![linux.clone()], macos.clone()),
            vec![linux.clone(), macos.clone()]
        );
        assert_eq!(
            with_platform(vec![linux.clone(), macos.clone()], macos.clone()),
            vec![linux, macos]
        );
    }

    fn lock_platforms(names: &[&str]) -> Lock {
        Lock {
            platform: names.iter().map(|name| name.to_string()).collect(),
            ..lock_cmd(&[])
        }
    }

    #[test]
    fn platform_common_is_the_default_set() {
        let default: Vec<Platform> = lockfile::default_platforms().into_iter().collect();
        assert!(default.contains(&Platform::current()));
        assert!(
            Platform::common_platforms()
                .iter()
                .all(|platform| default.contains(platform))
        );
        assert_eq!(
            lock_platforms(&["common"]).explicit_platforms().unwrap(),
            Some(default.clone())
        );
        // Others are added to it, once each.
        let extra = Platform::parse("linux-riscv64").unwrap();
        let platforms = lock_platforms(&["common", "linux-riscv64", "linux-x64"])
            .explicit_platforms()
            .unwrap()
            .unwrap();
        assert!(platforms.contains(&extra));
        assert_eq!(platforms.len(), default.len() + 1);
        assert_eq!(lock_platforms(&[]).explicit_platforms().unwrap(), None);
    }

    #[test]
    fn platform_common_names_no_platform_itself() {
        let named = |names: &[&str]| {
            lock_platforms(names)
                .platform_selection(&Settings::get())
                .unwrap()
                .named()
        };
        assert_eq!(named(&["common"]), Some(BTreeSet::new()));
        assert_eq!(
            named(&["common", "windows-arm64"]),
            Some(BTreeSet::from(["windows-arm64".to_string()]))
        );
    }

    #[test]
    fn check_names_the_command_that_fixes_the_same_lockfile() {
        assert_eq!(lock_cmd(&[]).fix_command(), "mise lock");
        let lock = Lock {
            global: true,
            ..lock_platforms(&["common", "windows-arm64"])
        };
        assert_eq!(
            lock.fix_command(),
            "mise lock --global --platform common,windows-arm64"
        );
    }

    #[test]
    fn unknown_platform_names_mention_common() {
        for name in ["all", "Common", "linux-z80", ""] {
            let err = lock_platforms(&["common", name])
                .explicit_platforms()
                .unwrap_err();
            let err = format!("{err:#}");
            assert!(err.contains(&format!("`{name}`")), "{err}");
            assert!(err.contains("`common`"), "{err}");
        }
    }

    use super::{
        Lock, LockTaskResult, LockTaskStatus, LockfileSnapshot, LostPlatform, SkipWarnings,
        classify_lock_result, distinct_lockfile_targets, prepare_lockfile_rollback,
        push_unique_lock_tool, restore_lockfile_snapshots, with_platform,
    };
    use crate::args::{BackendArg, ToolArg};
    use crate::config::Settings;
    use crate::lockfile::{self, Lockfile, PlatformInfo, apply_lock_result};
    use crate::platform::Platform;
    use crate::toolset::{ToolRequest, ToolSource, ToolVersion, ToolVersionOptions};
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::str::FromStr;
    use std::sync::Arc;

    #[test]
    fn skip_warnings_group_by_tool_version() {
        use crate::lockfile::LockResolutionStatus::{Optional, Required, Unsupported};
        let mut warnings = SkipWarnings::default();
        warnings.record("node", "20.0.0", "linux-x64", "boom on linux-x64", Optional);
        warnings.record(
            "node",
            "20.0.0",
            "macos-arm64",
            "boom on macos-arm64",
            Optional,
        );
        warnings.record("node", "22.0.0", "linux-x64", "other cause", Optional);
        warnings.record("node", "22.0.0", "windows-x64", "not built", Unsupported);
        warnings.record("conda:x", "1.0.0", "linux-x64", "solve failed", Required);
        assert_eq!(
            warnings.messages(),
            vec![
                "boom on linux-x64 (version 20.0.0, and 1 more platform(s))".to_string(),
                "other cause (version 22.0.0)".to_string(),
            ]
        );
    }

    #[test]
    fn skip_warnings_report_unsupported_requested_platforms() {
        use crate::lockfile::LockResolutionStatus::Unsupported;
        let mut warnings = SkipWarnings {
            unsupported: crate::lockfile::UnsupportedPlatforms::new(Some(
                ["linux-arm64", "windows-x64", "macos-arm64"]
                    .map(String::from)
                    .into(),
            )),
            ..Default::default()
        };
        warnings.record("apko", "1.0.0", "windows-x64", "no asset", Unsupported);
        warnings.record("apko", "1.0.0", "linux-arm64", "no asset", Unsupported);
        warnings.record("apko", "1.0.0", "windows-x64", "no asset", Unsupported);
        warnings
            .unsupported
            .record_resolved("apko", "1.0.0", "macos-arm64");
        warnings.record("apko", "1.0.0", "macos-arm64", "no asset", Unsupported);
        assert_eq!(
            warnings.messages(),
            vec![
                "apko@1.0.0 is not available for linux-arm64, windows-x64; it will not install there"
                    .to_string()
            ]
        );
    }

    #[test]
    fn skip_warnings_ignore_platforms_the_user_did_not_name() {
        use crate::lockfile::LockResolutionStatus::Unsupported;
        let mut warnings = SkipWarnings {
            unsupported: crate::lockfile::UnsupportedPlatforms::new(Some(
                ["linux-arm64".to_string()].into(),
            )),
            ..Default::default()
        };
        // The current platform is always locked, so it is not a request.
        warnings.record("apko", "1.0.0", "macos-arm64", "no asset", Unsupported);
        warnings.record("apko", "1.0.0", "linux-arm64-musl", "no asset", Unsupported);
        assert_eq!(
            warnings.messages(),
            vec![
                "apko@1.0.0 is not available for linux-arm64-musl; it will not install there"
                    .to_string()
            ]
        );
    }

    #[test]
    fn aliased_lockfile_targets_cannot_be_skipped_independently() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("mise.lock");
        fs::write(&lock, "[tools]\n").unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        let alias = dir.path().join("sub/../mise.lock");
        assert!(!distinct_lockfile_targets([&lock, &alias].into_iter()));
        let other = dir.path().join("mise.dev.lock");
        assert!(distinct_lockfile_targets([&lock, &other].into_iter()));
        fs::write(&other, "[tools]\n").unwrap();
        assert!(distinct_lockfile_targets([&lock, &other].into_iter()));
    }

    #[test]
    fn publication_locks_read_only_inputs_without_adding_rollback_targets() {
        let mutations = std::collections::BTreeSet::from([std::path::PathBuf::from("mise.lock")]);
        let configs = BTreeMap::from([
            (std::path::PathBuf::from("mise.toml"), None),
            (std::path::PathBuf::from("tasks/build"), None),
        ]);
        let lockfiles = BTreeMap::from([(std::path::PathBuf::from("legacy.lock"), None)]);
        let locked = super::publication_lock_paths(&mutations, &configs, &lockfiles);
        for path in ["mise.lock", "mise.toml", "tasks/build", "legacy.lock"] {
            assert!(locked.contains(std::path::Path::new(path)));
        }
        assert_eq!(mutations.len(), 1);
    }

    #[test]
    fn snapshot_recheck_detects_config_and_migration_edits_after_initial_check() {
        let dir = tempfile::tempdir().unwrap();
        for filename in ["mise.toml", "legacy.mise.lock", "uv.lock", "aube-lock.yaml"] {
            let path = dir.path().join(filename);
            fs::write(&path, "original").unwrap();
            let snapshots = BTreeMap::from([(path.clone(), Some(b"original".to_vec()))]);
            super::verify_generation_snapshots(snapshots.iter()).unwrap();
            // Simulate a writer completing while publication waits for its lock.
            fs::write(&path, "concurrent edit").unwrap();
            assert!(super::verify_generation_snapshots(snapshots.iter()).is_err());
            assert_eq!(fs::read_to_string(path).unwrap(), "concurrent edit");
        }
    }

    #[test]
    fn rollback_restores_replaced_files_and_removes_created_files() {
        let temp = tempfile::tempdir().unwrap();
        let replaced = temp.path().join("mise.lock");
        let created = temp.path().join("mise.local.lock");
        fs::write(&replaced, "original").unwrap();
        let snapshots = vec![
            LockfileSnapshot {
                path: replaced.clone(),
                content: Some(b"original".to_vec()),
            },
            LockfileSnapshot {
                path: created.clone(),
                content: None,
            },
        ];
        let rollbacks = prepare_lockfile_rollback(&snapshots).unwrap();
        fs::write(&replaced, "upgraded").unwrap();
        fs::write(&created, "created").unwrap();

        restore_lockfile_snapshots(rollbacks).unwrap();

        assert_eq!(fs::read_to_string(replaced).unwrap(), "original");
        assert!(!created.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_later_write_that_fails_puts_earlier_skill_entries_back() {
        use crate::lockfile::Lockfile;
        use crate::lockfile::skills::{LockedSkill, change_skills};
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("mise.lock");
        let second = temp.path().join("mise.local.lock");
        let original = "lockfile_version = 5\n";
        for file in ["mise.lock", "real.lock", "other.lock"] {
            fs::write(temp.path().join(file), original).unwrap();
        }
        symlink("real.lock", &second).unwrap();
        let paths = [&first, &second];
        let writes: Vec<_> = paths
            .iter()
            .map(|path| {
                let mut lockfile = Lockfile::read(path).unwrap();
                let entry = LockedSkill {
                    source: "github:o/r".into(),
                    path: "skills/web".into(),
                    git_ref: None,
                    version: None,
                    tag: None,
                    commit: "0".repeat(40),
                    checksum: "blake3:00".into(),
                };
                assert!(change_skills(&mut lockfile, path, |l| l.lock_skill("web", entry)));
                lockfile.prepare_write(path).unwrap().unwrap()
            })
            .collect();
        let snapshots: Vec<_> = paths
            .iter()
            .map(|path| LockfileSnapshot {
                path: path.to_path_buf(),
                content: Some(original.as_bytes().to_vec()),
            })
            .collect();
        let rollbacks = prepare_lockfile_rollback(&snapshots).unwrap();
        // the second write refuses a link that moved since it was prepared
        fs::remove_file(&second).unwrap();
        symlink("other.lock", &second).unwrap();

        let result = super::publish_or_restore(rollbacks, |_| {
            for write in writes {
                write.publish_deferred()?;
                assert!(
                    fs::read_to_string(&first)
                        .unwrap()
                        .contains("[[skills.web]]")
                );
            }
            Ok(())
        });

        assert!(result.is_err());
        assert_eq!(fs::read_to_string(first).unwrap(), original);
        assert_eq!(
            fs::read_link(&second).unwrap(),
            std::path::PathBuf::from("other.lock")
        );
    }

    #[cfg(unix)]
    #[test]
    fn native_rollback_restores_the_link_target_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real.lock");
        let path = dir.path().join("mise.lock");
        fs::write(&target, "original").unwrap();
        std::os::unix::fs::symlink("real.lock", &path).unwrap();
        let rollbacks = prepare_lockfile_rollback(&[LockfileSnapshot {
            path: path.clone(),
            content: Some(b"original".to_vec()),
        }])
        .unwrap();
        let result = super::publish_or_restore(rollbacks, |_| {
            fs::write(&target, "new contents")?;
            jdx_err::bail!("later publication failed")
        });
        assert!(result.is_err());
        assert_eq!(
            fs::read_link(path).unwrap(),
            std::path::PathBuf::from("real.lock")
        );
        assert_eq!(fs::read_to_string(target).unwrap(), "original");
    }

    #[cfg(unix)]
    #[test]
    fn rollback_restores_dangling_symlink_and_removes_new_file() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let lockfile = temp.path().join("mise.lock");
        symlink("missing.lock", &lockfile).unwrap();
        let absent = temp.path().join("absent.lock");
        let snapshots = [&lockfile, &absent]
            .into_iter()
            .map(|path| LockfileSnapshot {
                path: path.to_path_buf(),
                content: None,
            })
            .collect::<Vec<_>>();
        let rollbacks = prepare_lockfile_rollback(&snapshots).unwrap();

        fs::remove_file(&lockfile).unwrap();
        fs::write(&lockfile, "created").unwrap();
        fs::write(&absent, "created").unwrap();
        restore_lockfile_snapshots(rollbacks).unwrap();

        assert!(fs::symlink_metadata(absent).is_err());
        assert_eq!(
            fs::read_link(lockfile).unwrap(),
            std::path::Path::new("missing.lock")
        );
        assert!(!temp.path().join("missing.lock").exists());
    }

    fn lock_cmd(tool_filters: &[&str]) -> Lock {
        Lock {
            tool: tool_filters
                .iter()
                .map(|tool| ToolArg::from_str(tool).unwrap())
                .collect(),
            jobs: None,
            dry_run: false,
            platform: vec![],
            local: false,
            global: false,
            minimum_release_age: None,
            bump: false,
            upgrade: false,
            sidecars: false,
            check: false,
            verify: false,
            lockfiles: None,
            projects: Default::default(),
            json: false,
        }
    }

    fn lockfile_with_dummy() -> Lockfile {
        let mut lockfile = Lockfile::default();
        lockfile.set_platform_info(
            "dummy",
            "1.0.0",
            Some("asdf:dummy"),
            &BTreeMap::new(),
            "linux-x64",
            PlatformInfo {
                checksum: Some("sha256:dummy".to_string()),
                ..Default::default()
            },
        );
        lockfile
    }

    #[test]
    fn test_resolution_error_is_fatal_instead_of_skipped() {
        let error = "conda solve failed".to_string();
        let (status, returned_error) = classify_lock_result(Some(error.clone()), true, false);

        assert_eq!(status, LockTaskStatus::Failed);
        assert_eq!(returned_error, Some(error));
    }

    #[test]
    fn test_conda_package_resolution_error_is_fatal_and_not_applied() {
        let error = "failed to resolve conda packages".to_string();
        let resolution = (
            "ffmpeg".to_string(),
            "7.1.1".to_string(),
            "conda:ffmpeg".to_string(),
            Platform::parse("linux-x64").unwrap(),
            Err(error.clone()),
            BTreeMap::new(),
            BTreeMap::new(),
            crate::lockfile::LockResolutionStatus::Required,
        );
        let mut lockfile = Lockfile::default();
        let resolution_error = resolution.4.as_ref().err().cloned();
        let error_is_fatal = resolution.7 == crate::lockfile::LockResolutionStatus::Required;

        let request = configured_tool(&resolution.2, &resolution.1).1.request;
        let applied = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(apply_lock_result(
                &mut lockfile,
                &mut lockfile::write::LockfileUpdate::merging(&Lockfile::default()),
                &request,
                resolution,
            ))
            .unwrap();
        let (status, returned_error) =
            classify_lock_result(resolution_error, error_is_fatal, applied);

        assert_eq!(status, LockTaskStatus::Failed);
        assert_eq!(returned_error, Some(error));
        assert!(!lockfile.tools().contains_key("ffmpeg"));
        assert!(
            lockfile
                .get_conda_package("linux-x64", "incomplete-package")
                .is_none()
        );
    }

    #[test]
    fn test_empty_success_remains_an_unsupported_platform_skip() {
        let (status, returned_error) = classify_lock_result(None, false, false);

        assert_eq!(status, LockTaskStatus::Unresolved);
        assert_eq!(returned_error, None);
    }

    #[test]
    fn test_nonfatal_resolution_error_remains_an_unsupported_platform_skip() {
        let (status, returned_error) =
            classify_lock_result(Some("no URL for target".to_string()), false, false);

        assert_eq!(status, LockTaskStatus::Unresolved);
        assert_eq!(returned_error, None);
    }

    fn lockfile_with_legacy_aqua_jq() -> Lockfile {
        let mut lockfile = Lockfile::default();
        lockfile.set_platform_info(
            "jq",
            "1.7.1",
            Some("aqua:jqlang/jq"),
            &BTreeMap::new(),
            "linux-x64",
            PlatformInfo {
                checksum: Some("sha256:jq".to_string()),
                ..Default::default()
            },
        );
        lockfile
    }

    fn configured_tool(backend: &str, version: &str) -> (crate::args::BackendArg, ToolVersion) {
        let ba = crate::args::BackendArg::new(backend.to_string(), Some(backend.to_string()));
        let request =
            ToolRequest::new(Arc::new(ba.clone()), version, ToolSource::Argument).unwrap();
        let tv = ToolVersion::new(request, version.to_string());
        (ba, tv)
    }

    fn lock_tool_with_options(
        short: &str,
        backend: &str,
        request: &str,
        resolved_version: &str,
        option: Option<(&str, &str)>,
    ) -> (BackendArg, ToolVersion) {
        let ba = BackendArg::new(short.to_string(), Some(backend.to_string()));
        let mut options = ToolVersionOptions::default();
        if let Some((key, value)) = option {
            options
                .insert_option(key.to_string(), toml::Value::String(value.to_string()))
                .unwrap();
        }
        let request = ToolRequest::new_with_options(
            Arc::new(ba.clone()),
            request,
            options,
            ToolSource::Argument,
        )
        .unwrap();
        let tv = ToolVersion::new(request, resolved_version.to_string());
        (ba, tv)
    }

    #[test]
    fn test_lock_tool_identity_includes_backend_and_options() {
        let mut tools = Vec::new();
        push_unique_lock_tool(
            &mut tools,
            lock_tool_with_options("dummy", "http:one", "1.0.0", "1.0.0", Some(("exe", "one"))),
        );
        push_unique_lock_tool(
            &mut tools,
            lock_tool_with_options("dummy", "http:one", "1.0.0", "1.0.0", Some(("exe", "one"))),
        );
        push_unique_lock_tool(
            &mut tools,
            lock_tool_with_options("dummy", "http:one", "1.0.0", "1.0.0", Some(("exe", "two"))),
        );
        push_unique_lock_tool(
            &mut tools,
            lock_tool_with_options("dummy", "http:two", "1.0.0", "1.0.0", Some(("exe", "one"))),
        );
        push_unique_lock_tool(
            &mut tools,
            lock_tool_with_options("dummy", "http:one", "1", "1.0.0", Some(("exe", "one"))),
        );

        assert_eq!(tools.len(), 4);
        assert_eq!(tools[0].0.full(), "http:one");
        assert_eq!(tools[1].0.full(), "http:one");
        assert_eq!(tools[2].0.full(), "http:two");
        assert_eq!(tools[3].1.request.version(), "1");
        assert_eq!(tools[3].1.version, "1.0.0");
        assert_ne!(tools[0].1.request.options(), tools[1].1.request.options());
    }

    #[test]
    fn a_request_moved_to_another_backend_keeps_its_platforms() {
        let request = |backend: &str, options: &[(&str, &str)]| {
            let mut request = lock_tool_with_options("dummy", backend, "1.0.0", "1.0.0", None)
                .1
                .request;
            let mut parsed = crate::toolset::ToolVersionOptions::default();
            for (key, value) in options {
                let value = toml::Value::String(value.to_string());
                parsed.insert_option(key.to_string(), value).unwrap();
            }
            request.set_options(parsed);
            request
        };
        let used = request("http:one", &[("os", "linux"), ("exe", "one")]);
        for os in [Some("macos"), None] {
            let options: Vec<_> = os.map(|os| ("os", os)).into_iter().collect();
            let own = request("http:two", &options);
            let moved = own.clone().provided_by(&used);
            assert_eq!(moved.ba().full_without_opts(), "http:one");
            assert_eq!(moved.os().as_deref(), own.os().as_deref());
            assert!(moved.options().opts.contains_key("exe"));
        }
    }

    #[test]
    fn test_is_unfiltered_lock_run_without_tool_filter() {
        let cmd = lock_cmd(&[]);
        assert!(cmd.is_unfiltered_lock_run());
    }

    #[test]
    fn test_is_not_unfiltered_lock_run_with_tool_filter() {
        let cmd = lock_cmd(&["tiny"]);
        assert!(!cmd.is_unfiltered_lock_run());
    }

    #[test]
    fn test_prune_stale_entries_with_empty_tools_prunes_all_entries() {
        let cmd = lock_cmd(&[]);
        let mut lockfile = lockfile_with_dummy();
        let configured_selectors = (
            std::collections::BTreeSet::new(),
            std::collections::BTreeSet::new(),
        );
        let pruned = cmd.prune_stale_entries_if_needed(&mut lockfile, Some(&configured_selectors));
        assert_eq!(
            pruned,
            std::collections::BTreeSet::from(["dummy".to_string()])
        );
        assert!(lockfile.all_platform_keys().is_empty());
    }

    #[test]
    fn test_prune_stale_entries_with_filter_keeps_existing_entries() {
        let cmd = lock_cmd(&["tiny"]);
        let mut lockfile = lockfile_with_dummy();
        let configured_selectors = (
            std::collections::BTreeSet::new(),
            std::collections::BTreeSet::new(),
        );
        let pruned = cmd.prune_stale_entries_if_needed(&mut lockfile, Some(&configured_selectors));
        assert!(pruned.is_empty());
        assert_eq!(
            lockfile.all_platform_keys(),
            std::collections::BTreeSet::from(["linux-x64".to_string()])
        );
    }

    #[test]
    fn test_prune_stale_entries_without_selectors_keeps_existing_entries() {
        let cmd = lock_cmd(&[]);
        let mut lockfile = lockfile_with_dummy();

        let pruned = cmd.prune_stale_entries_if_needed(&mut lockfile, None);

        assert!(pruned.is_empty());
        assert_eq!(
            lockfile.all_platform_keys(),
            std::collections::BTreeSet::from(["linux-x64".to_string()])
        );
    }

    #[test]
    fn test_prune_stale_entries_preserves_legacy_keyed_backend_match() {
        let cmd = lock_cmd(&[]);
        let mut lockfile = lockfile_with_legacy_aqua_jq();
        let tools = vec![configured_tool("aqua:jqlang/jq", "1.7.1")];
        let configured_selectors = cmd.configured_tool_selectors(&tools);

        let pruned = cmd.prune_stale_entries_if_needed(&mut lockfile, Some(&configured_selectors));
        assert!(pruned.is_empty());

        assert_eq!(
            lockfile.all_platform_keys(),
            std::collections::BTreeSet::from(["linux-x64".to_string()])
        );
    }

    #[test]
    fn test_filtered_run_prunes_stale_version() {
        // Simulate: lockfile has dummy@1.0.0, resolved version is now 2.0.0
        let cmd = lock_cmd(&["dummy"]);
        let mut lockfile = lockfile_with_dummy(); // has dummy@1.0.0
        let tools = vec![configured_tool("dummy", "2.0.0")];

        cmd.prune_stale_versions(&mut lockfile, &tools, &[])
            .unwrap();

        // Old version entry should be removed
        assert!(lockfile.all_platform_keys().is_empty());
    }

    #[test]
    fn test_filtered_run_preserves_current_version() {
        // Simulate: lockfile has dummy@1.0.0, resolved version is still 1.0.0
        let cmd = lock_cmd(&["dummy"]);
        let mut lockfile = lockfile_with_dummy(); // has dummy@1.0.0
        let tools = vec![configured_tool("dummy", "1.0.0")];

        cmd.prune_stale_versions(&mut lockfile, &tools, &[])
            .unwrap();

        // Entry should still be there
        assert_eq!(
            lockfile.all_platform_keys(),
            std::collections::BTreeSet::from(["linux-x64".to_string()])
        );
    }

    #[test]
    fn test_filtered_run_preserves_non_targeted_tools() {
        // Simulate: lockfile has dummy@1.0.0 and jq@1.7.1, filter targets only dummy
        let cmd = lock_cmd(&["dummy"]);
        let mut lockfile = lockfile_with_dummy(); // has dummy@1.0.0
        lockfile.set_platform_info(
            "jq",
            "1.7.1",
            Some("aqua:jqlang/jq"),
            &BTreeMap::new(),
            "macos-x64",
            PlatformInfo {
                checksum: Some("sha256:jq".to_string()),
                ..Default::default()
            },
        );
        // Resolve dummy to a new version; jq is not targeted
        let tools = vec![configured_tool("dummy", "2.0.0")];

        cmd.prune_stale_versions(&mut lockfile, &tools, &[])
            .unwrap();

        // dummy@1.0.0 (linux-x64) should be removed, jq@1.7.1 (macos-x64) should remain
        assert_eq!(
            lockfile.all_platform_keys(),
            std::collections::BTreeSet::from(["macos-x64".to_string()])
        );
    }

    #[test]
    fn test_unfiltered_run_prunes_stale_version() {
        // Unfiltered runs should prune stale versions just like filtered runs
        let cmd = lock_cmd(&[]);
        let mut lockfile = lockfile_with_dummy(); // has dummy@1.0.0
        let tools = vec![configured_tool("dummy", "2.0.0")];

        cmd.prune_stale_versions(&mut lockfile, &tools, &[])
            .unwrap();

        // Old version entry should be removed
        assert!(lockfile.all_platform_keys().is_empty());
    }

    #[test]
    fn test_unfiltered_run_preserves_current_version() {
        // Unfiltered runs should preserve current versions
        let cmd = lock_cmd(&[]);
        let mut lockfile = lockfile_with_dummy(); // has dummy@1.0.0
        let tools = vec![configured_tool("dummy", "1.0.0")];

        cmd.prune_stale_versions(&mut lockfile, &tools, &[])
            .unwrap();

        // Entry should still be there
        assert_eq!(
            lockfile.all_platform_keys(),
            std::collections::BTreeSet::from(["linux-x64".to_string()])
        );
    }

    #[test]
    fn test_platform_regression_rejects_unresolved_version_bump() {
        let cmd = lock_cmd(&[]);
        let lockfile = lockfile_with_dummy();
        let stale_versions = pruned(&BTreeMap::from([(
            "dummy".to_string(),
            vec!["1.0.0".to_string()],
        )]));
        let results = vec![LockTaskResult {
            short: "dummy".to_string(),
            version: "2.0.0".to_string(),
            platform: "linux-x64".to_string(),
            backend: None,
            options: Some(BTreeMap::new()),
            status: LockTaskStatus::Unresolved,
        }];

        let errors = cmd.platform_regression_errors(&lockfile, &stale_versions, &results);

        assert_eq!(errors.len(), 1);
        assert!(
            errors[0]
                .to_string()
                .contains("failed to resolve dummy@2.0.0 for linux-x64")
        );
        assert!(errors[0].to_string().contains("locked version(s) 1.0.0"));
    }

    fn replaced_versions_of<'a>(replaced: &'a ReplacedVersions, short: &str) -> Vec<&'a str> {
        replaced
            .get(short)
            .into_iter()
            .flatten()
            .map(|replaced| replaced.version.as_str())
            .collect()
    }

    /// Entries of `dummy@version` with the backend `configured_tool("dummy", ..)` locks.
    fn lockfile_with_dummy_version(version: &str, platforms: &[&str]) -> Lockfile {
        let mut lockfile = Lockfile::default();
        for platform in platforms {
            lockfile.set_platform_info(
                "dummy",
                version,
                Some("dummy"),
                &BTreeMap::new(),
                platform,
                PlatformInfo {
                    checksum: Some("sha256:dummy".to_string()),
                    ..Default::default()
                },
            );
        }
        lockfile
    }

    /// The errors in generate and merge mode when `backend`'s tool goes from 1.0.0, locked on
    /// `platform`, to 2.0.0, which is marked as unsupported there if `unsupported`.
    fn left_out_errors(
        cmd: &Lock,
        backends: [&str; 2],
        platform: &str,
        unsupported: bool,
    ) -> [Vec<LostPlatform>; 2] {
        let [old, new] = backends;
        let none = BTreeMap::new();
        let mut previous = Lockfile::default();
        previous.set_platform_info(
            "sample",
            "1.0.0",
            Some(old),
            &none,
            platform,
            PlatformInfo {
                checksum: Some("sha256:old".to_string()),
                ..Default::default()
            },
        );
        let mut merged = previous.clone();
        let mut generated = Lockfile::default();
        if unsupported {
            for lockfile in [&mut merged, &mut generated] {
                lockfile.set_unsupported_platform("sample", "2.0.0", Some(new), &none, platform);
            }
        }
        let stale = pruned(&BTreeMap::from([(
            "sample".to_string(),
            vec!["1.0.0".to_string()],
        )]));
        let generate = cmd.generated_platform_regression_errors(
            &previous,
            &generated,
            &[lock_tool_with_options(
                "sample", new, "2.0.0", "2.0.0", None,
            )],
            &[Platform::parse(platform).unwrap()],
            &stale,
        );
        let results = [LockTaskResult {
            short: "sample".to_string(),
            version: "2.0.0".to_string(),
            platform: platform.to_string(),
            backend: Some(new.to_string()),
            options: Some(none),
            status: if unsupported {
                LockTaskStatus::NoBuild
            } else {
                LockTaskStatus::Unresolved
            },
        }];
        let merge = cmd.platform_regression_errors(&merged, &stale, &results);
        [generate, merge]
    }

    #[test]
    fn test_platform_regression_does_not_trust_an_earlier_runs_no_build_marker() {
        let none = BTreeMap::new();
        let mut lockfile = lockfile_with_dummy_version("1.0.0", &["linux-x64"]);
        lockfile.set_unsupported_platform("dummy", "2.0.0", Some("dummy"), &none, "linux-x64");
        let stale = pruned(&BTreeMap::from([(
            "dummy".to_string(),
            vec!["1.0.0".to_string()],
        )]));
        for (status, no_build) in [
            (LockTaskStatus::Unresolved, false),
            (LockTaskStatus::NoBuild, true),
        ] {
            let results = [LockTaskResult {
                short: "dummy".to_string(),
                version: "2.0.0".to_string(),
                platform: "linux-x64".to_string(),
                backend: Some("dummy".to_string()),
                options: Some(none.clone()),
                status,
            }];
            let errors = lock_cmd(&[]).platform_regression_errors(&lockfile, &stale, &results);
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert_eq!(errors[0].no_build, no_build);
        }
    }

    #[test]
    fn test_platform_regression_leaves_out_only_platforms_a_nix_version_lacks() {
        let current = Platform::current();
        let other = if current.os == "linux" && current.arch == "arm64" {
            "macos-arm64"
        } else {
            "linux-arm64"
        };
        let nix = ["nix:sample"; 2];
        let any = lock_cmd(&[]);
        for errors in left_out_errors(&any, nix, other, true) {
            assert!(errors.is_empty(), "{errors:?}");
        }

        let mut named = lock_cmd(&[]);
        named.platform = vec![other.to_string()];
        let host = format!("{}-{}", current.os, current.arch);
        for (cmd, backends, platform, unsupported) in [
            // The lookup failed, so the platform may have the version.
            (&any, nix, other, false),
            (&any, nix, host.as_str(), true),
            (&named, nix, other, true),
            (&any, ["dummy"; 2], other, true),
            (&any, ["dummy", "nix:sample"], other, true),
        ] {
            for errors in left_out_errors(cmd, backends, platform, unsupported) {
                assert!(
                    errors.iter().any(|error| error
                        .to_string()
                        .contains("refusing to replace locked version(s) 1.0.0")),
                    "{backends:?} {platform} {unsupported}: {errors:?}"
                );
                // Only a platform the backend said it has no build for.
                assert!(
                    errors.iter().all(|error| error.no_build == unsupported),
                    "{backends:?} {platform} {unsupported}: {errors:?}"
                );
            }
        }
    }

    #[test]
    fn test_generated_platform_regression_rejects_dropped_platform() {
        let cmd = lock_cmd(&[]);
        let previous = lockfile_with_dummy_version("1.0.0", &["linux-x64", "windows-x64"]);
        let generated = lockfile_with_dummy_version("2.0.0", &["linux-x64"]);
        let tools = vec![configured_tool("dummy", "2.0.0")];
        let platforms = vec![
            Platform::parse("linux-x64").unwrap(),
            Platform::parse("windows-x64").unwrap(),
        ];
        let stale_versions = pruned(&BTreeMap::from([(
            "dummy".to_string(),
            vec!["1.0.0".to_string()],
        )]));

        let errors = cmd.generated_platform_regression_errors(
            &previous,
            &generated,
            &tools,
            &platforms,
            &stale_versions,
        );

        assert_eq!(errors.len(), 1);
        assert!(
            errors[0]
                .to_string()
                .contains("failed to resolve dummy@2.0.0 for windows-x64")
        );
        assert!(errors[0].to_string().contains("locked version(s) 1.0.0"));
    }

    #[test]
    fn test_generated_platform_regression_with_a_skipped_task_file_checks_dropped_pins() {
        // Safe mode skipped a task file, so nothing counts as stale, but generation moved
        // dummy's only request from 1.0.0 to 2.0.0 and dropped 1.0.0, which windows had.
        let cmd = lock_cmd(&[]);
        let previous = lockfile_with_dummy_version("1.0.0", &["linux-x64", "windows-x64"]);
        let generated = lockfile_with_dummy_version("2.0.0", &["linux-x64"]);
        let tools = vec![configured_tool("dummy", "2.0.0")];
        let platforms = vec![
            Platform::parse("linux-x64").unwrap(),
            Platform::parse("windows-x64").unwrap(),
        ];
        let replaced = cmd.replaced_versions(
            &previous,
            &generated,
            &tools,
            &platforms,
            &BTreeMap::new(),
            true,
        );

        let errors = cmd.generated_platform_regression_errors(
            &previous, &generated, &tools, &platforms, &replaced,
        );

        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0]
                .to_string()
                .contains("failed to resolve dummy@2.0.0 for windows-x64")
        );

        // A pin the skipped task still holds stays in the lockfile and is not replaced.
        let mut kept = generated.clone();
        kept.restore_missing_versions(&previous, "dummy", &Default::default());
        assert!(
            cmd.replaced_versions(&previous, &kept, &tools, &platforms, &BTreeMap::new(), true)
                .is_empty()
        );
    }

    #[test]
    fn test_platform_regression_with_a_skipped_task_file_checks_a_moved_request() {
        // The visible request `latest` moved from 1.0.0 to 2.0.0, which has no windows build.
        // 1.0.0 stays locked for the exact pin of a task in the skipped file, but the visible
        // request still lost windows.
        let cmd = lock_cmd(&[]);
        let mut previous = lockfile_with_dummy_version("1.0.0", &["linux-x64", "windows-x64"]);
        assert!(previous.bind_request("dummy", "latest", "1.0.0", &BTreeMap::new()));
        assert!(previous.bind_request("dummy", "1.0.0", "1.0.0", &BTreeMap::new()));
        let mut generated = lockfile_with_dummy_version("2.0.0", &["linux-x64"]);
        assert!(generated.bind_request("dummy", "latest", "2.0.0", &BTreeMap::new()));
        generated.restore_missing_versions(&previous, "dummy", &Default::default());
        assert!(
            generated
                .tools_for("dummy")
                .unwrap()
                .iter()
                .any(|tool| tool.version == "1.0.0")
        );
        let ba = crate::args::BackendArg::new("dummy".to_string(), Some("dummy".to_string()));
        let request =
            ToolRequest::new(Arc::new(ba.clone()), "latest", ToolSource::Argument).unwrap();
        let tools = vec![(ba, ToolVersion::new(request, "2.0.0".to_string()))];
        let platforms = vec![
            Platform::parse("linux-x64").unwrap(),
            Platform::parse("windows-x64").unwrap(),
        ];

        let replaced = cmd.replaced_versions(
            &previous,
            &generated,
            &tools,
            &platforms,
            &BTreeMap::new(),
            true,
        );
        assert_eq!(
            replaced_versions_of(&replaced, "dummy"),
            ["1.0.0"],
            "{replaced:?}"
        );
        let errors = cmd.generated_platform_regression_errors(
            &previous, &generated, &tools, &platforms, &replaced,
        );
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0]
                .to_string()
                .contains("failed to resolve dummy@2.0.0 for windows-x64")
        );

        // Nothing is replaced when the visible request already held 2.0.0 and only the
        // skipped pin held 1.0.0.
        let mut previous = previous.clone();
        previous.set_platform_info(
            "dummy",
            "2.0.0",
            Some("asdf:dummy"),
            &BTreeMap::new(),
            "linux-x64",
            PlatformInfo::default(),
        );
        assert!(previous.bind_request("dummy", "latest", "2.0.0", &BTreeMap::new()));
        assert!(
            cmd.replaced_versions(
                &previous,
                &generated,
                &tools,
                &platforms,
                &BTreeMap::new(),
                true
            )
            .is_empty()
        );
    }

    #[test]
    fn test_platform_regression_with_a_skipped_task_file_ignores_another_variants_pin() {
        // A visible task and a skipped one both request `latest`, with other download
        // options. The visible variant moves to 2.0.0, which has no windows build; only the
        // skipped variant's 1.0.0 had one, and it stays bound to the skipped request.
        let cmd = lock_cmd(&[]);
        let backend = "github:jdx/dummy";
        let (ba, visible) = lock_tool_with_options(
            "dummy",
            backend,
            "latest",
            "2.0.0",
            Some(("asset_pattern", "a-*")),
        );
        let (_, skipped) = lock_tool_with_options(
            "dummy",
            backend,
            "latest",
            "1.0.0",
            Some(("asset_pattern", "b-*")),
        );
        let options = |tv: &ToolVersion| {
            tv.backend()
                .unwrap()
                .lockfile_options(
                    &tv.request,
                    &crate::backend::platform_target::PlatformTarget::new(
                        Platform::parse("linux-x64").unwrap(),
                    ),
                )
                .unwrap()
        };
        let (visible_options, skipped_options) = (options(&visible), options(&skipped));
        assert_ne!(visible_options, skipped_options);
        let entry = |lockfile: &mut Lockfile,
                     version: &str,
                     options: &BTreeMap<String, String>,
                     platforms: &[&str]| {
            for platform in platforms {
                lockfile.set_platform_info(
                    "dummy",
                    version,
                    Some(backend),
                    options,
                    platform,
                    PlatformInfo {
                        checksum: Some("sha256:dummy".to_string()),
                        ..Default::default()
                    },
                );
            }
            assert!(lockfile.bind_request("dummy", "latest", version, options));
        };
        let mut previous = Lockfile::default();
        entry(&mut previous, "2.0.0", &visible_options, &["linux-x64"]);
        entry(
            &mut previous,
            "1.0.0",
            &skipped_options,
            &["linux-x64", "windows-x64"],
        );
        let mut generated = Lockfile::default();
        entry(&mut generated, "2.0.0", &visible_options, &["linux-x64"]);
        let mut excluded = crate::lockfile::ExcludedPlatforms::new();
        excluded.set_task_file_skipped(true);
        generated.restore_missing_versions(&previous, "dummy", &excluded);
        assert!(
            generated
                .tools_for("dummy")
                .unwrap()
                .iter()
                .any(|tool| tool.version == "1.0.0" && tool.specifiers.contains("latest")),
            "{:?}",
            generated.tools_for("dummy")
        );
        let tools = vec![(ba, visible)];
        let platforms = vec![
            Platform::parse("linux-x64").unwrap(),
            Platform::parse("windows-x64").unwrap(),
        ];

        let replaced = cmd.replaced_versions(
            &previous,
            &generated,
            &tools,
            &platforms,
            &BTreeMap::new(),
            true,
        );
        assert!(replaced.is_empty(), "{replaced:?}");
        assert!(
            cmd.generated_platform_regression_errors(
                &previous, &generated, &tools, &platforms, &replaced,
            )
            .is_empty()
        );

        // The visible variant's own move away from 1.0.0 is still checked.
        let mut previous = Lockfile::default();
        entry(
            &mut previous,
            "1.0.0",
            &visible_options,
            &["linux-x64", "windows-x64"],
        );
        entry(
            &mut previous,
            "1.0.0",
            &skipped_options,
            &["linux-x64", "windows-x64"],
        );
        let replaced = cmd.replaced_versions(
            &previous,
            &generated,
            &tools,
            &platforms,
            &BTreeMap::new(),
            true,
        );
        assert_eq!(
            replaced_versions_of(&replaced, "dummy"),
            ["1.0.0"],
            "{replaced:?}"
        );
    }

    #[test]
    fn test_platform_regression_with_a_skipped_task_file_checks_a_request_whose_options_changed() {
        // The visible request `latest` changed its asset pattern from `b-*` to `a-*` and
        // moved from 1.0.0 to 2.0.0, which has no windows build. Its old pin keeps the old
        // options, so safe mode keeps it, but it was the only pin of `latest`: the visible
        // request lost windows.
        let cmd = lock_cmd(&[]);
        let backend = "github:jdx/dummy";
        let (ba, visible) = lock_tool_with_options(
            "dummy",
            backend,
            "latest",
            "2.0.0",
            Some(("asset_pattern", "a-*")),
        );
        let (_, old) = lock_tool_with_options(
            "dummy",
            backend,
            "latest",
            "1.0.0",
            Some(("asset_pattern", "b-*")),
        );
        let windows = crate::backend::platform_target::PlatformTarget::new(
            Platform::parse("windows-x64").unwrap(),
        );
        let options = |tv: &ToolVersion| {
            tv.backend()
                .unwrap()
                .lockfile_options(&tv.request, &windows)
                .unwrap()
        };
        let (visible_options, old_options) = (options(&visible), options(&old));
        assert_ne!(visible_options, old_options);
        let entry = |lockfile: &mut Lockfile,
                     version: &str,
                     options: &BTreeMap<String, String>,
                     platforms: &[&str]| {
            for platform in platforms {
                lockfile.set_platform_info(
                    "dummy",
                    version,
                    Some(backend),
                    options,
                    platform,
                    PlatformInfo {
                        checksum: Some("sha256:dummy".to_string()),
                        ..Default::default()
                    },
                );
            }
            assert!(lockfile.bind_request("dummy", "latest", version, options));
        };
        let mut previous = Lockfile::default();
        entry(
            &mut previous,
            "1.0.0",
            &old_options,
            &["linux-x64", "windows-x64"],
        );
        let mut generated = Lockfile::default();
        entry(&mut generated, "2.0.0", &visible_options, &["linux-x64"]);
        let mut excluded = crate::lockfile::ExcludedPlatforms::new();
        excluded.set_task_file_skipped(true);
        generated.restore_missing_versions(&previous, "dummy", &excluded);
        assert!(
            generated
                .tools_for("dummy")
                .unwrap()
                .iter()
                .any(|tool| tool.version == "1.0.0" && tool.options == old_options),
            "{:?}",
            generated.tools_for("dummy")
        );
        let tools = vec![(ba, visible)];
        let platforms = vec![
            Platform::parse("linux-x64").unwrap(),
            Platform::parse("windows-x64").unwrap(),
        ];

        let replaced = cmd.replaced_versions(
            &previous,
            &generated,
            &tools,
            &platforms,
            &BTreeMap::new(),
            true,
        );
        assert_eq!(
            replaced.get("dummy"),
            Some(&vec![Replaced {
                version: "1.0.0".to_string(),
                entry: Some((Some(backend.to_string()), old_options.clone())),
            }]),
            "{replaced:?}"
        );
        let errors = cmd.generated_platform_regression_errors(
            &previous, &generated, &tools, &platforms, &replaced,
        );
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0]
                .to_string()
                .contains("failed to resolve dummy@2.0.0 for windows-x64"),
            "{errors:?}"
        );
        // Merge mode keeps the old pin in place and checks it the same way.
        let mut merged = previous.clone();
        entry(&mut merged, "2.0.0", &visible_options, &["linux-x64"]);
        let results = vec![LockTaskResult {
            short: "dummy".to_string(),
            version: "2.0.0".to_string(),
            platform: "windows-x64".to_string(),
            backend: Some(backend.to_string()),
            options: Some(visible_options.clone()),
            status: LockTaskStatus::Unresolved,
        }];
        let errors = cmd.platform_regression_errors(&merged, &replaced, &results);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0].to_string().contains("locked version(s) 1.0.0"),
            "{errors:?}"
        );
    }

    #[test]
    fn test_platform_regression_with_a_skipped_task_file_allows_a_request_beside_another_backends_pin()
     {
        // A skipped task binds `latest` to `github:jdx/old-dummy` 1.0.0, which has a windows
        // build. A new visible request binds `latest` to `github:jdx/dummy`, whose 2.0.0 has
        // none. The lockfile cannot tell that from a request that moved off the old backend,
        // so the old pin, which safe mode keeps, is not counted as one the request lost.
        let cmd = lock_cmd(&[]);
        let (old_backend, backend) = ("github:jdx/old-dummy", "github:jdx/dummy");
        let (ba, visible) = lock_tool_with_options(
            "dummy",
            backend,
            "latest",
            "2.0.0",
            Some(("asset_pattern", "a-*")),
        );
        let (_, old) = lock_tool_with_options(
            "dummy",
            old_backend,
            "latest",
            "1.0.0",
            Some(("asset_pattern", "b-*")),
        );
        let windows = crate::backend::platform_target::PlatformTarget::new(
            Platform::parse("windows-x64").unwrap(),
        );
        let options = |tv: &ToolVersion| {
            tv.backend()
                .unwrap()
                .lockfile_options(&tv.request, &windows)
                .unwrap()
        };
        let (visible_options, old_options) = (options(&visible), options(&old));
        let entry = |lockfile: &mut Lockfile,
                     version: &str,
                     backend: &str,
                     options: &BTreeMap<String, String>,
                     platforms: &[&str]| {
            for platform in platforms {
                lockfile.set_platform_info(
                    "dummy",
                    version,
                    Some(backend),
                    options,
                    platform,
                    PlatformInfo {
                        checksum: Some("sha256:dummy".to_string()),
                        ..Default::default()
                    },
                );
            }
            assert!(lockfile.bind_request("dummy", "latest", version, options));
        };
        let mut previous = Lockfile::default();
        entry(
            &mut previous,
            "1.0.0",
            old_backend,
            &old_options,
            &["linux-x64", "windows-x64"],
        );
        let mut generated = Lockfile::default();
        entry(
            &mut generated,
            "2.0.0",
            backend,
            &visible_options,
            &["linux-x64"],
        );
        let mut excluded = crate::lockfile::ExcludedPlatforms::new();
        excluded.set_task_file_skipped(true);
        generated.restore_missing_versions(&previous, "dummy", &excluded);
        assert!(
            generated
                .tools_for("dummy")
                .unwrap()
                .iter()
                .any(|tool| tool.version == "1.0.0"
                    && tool.backend.as_deref() == Some(old_backend)),
            "{:?}",
            generated.tools_for("dummy")
        );
        let tools = vec![(ba, visible)];
        let platforms = vec![
            Platform::parse("linux-x64").unwrap(),
            Platform::parse("windows-x64").unwrap(),
        ];

        let replaced = cmd.replaced_versions(
            &previous,
            &generated,
            &tools,
            &platforms,
            &BTreeMap::new(),
            true,
        );
        assert_eq!(replaced.get("dummy"), None, "{replaced:?}");
        let errors = cmd.generated_platform_regression_errors(
            &previous, &generated, &tools, &platforms, &replaced,
        );
        assert!(errors.is_empty(), "{errors:?}");
        // Merge mode keeps the old pin in place and accepts the request the same way.
        let mut merged = previous.clone();
        entry(
            &mut merged,
            "2.0.0",
            backend,
            &visible_options,
            &["linux-x64"],
        );
        let results = vec![LockTaskResult {
            short: "dummy".to_string(),
            version: "2.0.0".to_string(),
            platform: "windows-x64".to_string(),
            backend: Some(backend.to_string()),
            options: Some(visible_options.clone()),
            status: LockTaskStatus::Unresolved,
        }];
        let errors = cmd.platform_regression_errors(&merged, &replaced, &results);
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn test_platform_regression_with_a_skipped_task_file_allows_an_upgrade_another_variant_had_windows_for()
     {
        // A visible task and a skipped one both request `latest`, with other download
        // options, and both were bound to 1.0.0. The visible variant moves to 2.0.0 and
        // never had a windows build; only the skipped variant's 1.0.0, which stays locked,
        // has one. The visible request lost nothing, so the upgrade goes ahead.
        let cmd = lock_cmd(&[]);
        let backend = "github:jdx/dummy";
        let (ba, visible) = lock_tool_with_options(
            "dummy",
            backend,
            "latest",
            "2.0.0",
            Some(("asset_pattern", "a-*")),
        );
        let (_, skipped) = lock_tool_with_options(
            "dummy",
            backend,
            "latest",
            "1.0.0",
            Some(("asset_pattern", "b-*")),
        );
        let linux = crate::backend::platform_target::PlatformTarget::new(
            Platform::parse("linux-x64").unwrap(),
        );
        let options = |tv: &ToolVersion| {
            tv.backend()
                .unwrap()
                .lockfile_options(&tv.request, &linux)
                .unwrap()
        };
        let (visible_options, skipped_options) = (options(&visible), options(&skipped));
        assert_ne!(visible_options, skipped_options);
        let entry = |lockfile: &mut Lockfile,
                     version: &str,
                     options: &BTreeMap<String, String>,
                     platforms: &[&str]| {
            for platform in platforms {
                lockfile.set_platform_info(
                    "dummy",
                    version,
                    Some(backend),
                    options,
                    platform,
                    PlatformInfo {
                        checksum: Some("sha256:dummy".to_string()),
                        ..Default::default()
                    },
                );
            }
            assert!(lockfile.bind_request("dummy", "latest", version, options));
        };
        let mut previous = Lockfile::default();
        entry(&mut previous, "1.0.0", &visible_options, &["linux-x64"]);
        entry(
            &mut previous,
            "1.0.0",
            &skipped_options,
            &["linux-x64", "windows-x64"],
        );
        let mut generated = Lockfile::default();
        entry(&mut generated, "2.0.0", &visible_options, &["linux-x64"]);
        let mut excluded = crate::lockfile::ExcludedPlatforms::new();
        excluded.set_task_file_skipped(true);
        generated.restore_missing_versions(&previous, "dummy", &excluded);
        assert!(
            generated.tools_for("dummy").unwrap().iter().any(|tool| {
                tool.version == "1.0.0"
                    && tool.options == skipped_options
                    && tool.platforms.contains_key("windows-x64")
            }),
            "{:?}",
            generated.tools_for("dummy")
        );
        let tools = vec![(ba, visible)];
        let platforms = vec![
            Platform::parse("linux-x64").unwrap(),
            Platform::parse("windows-x64").unwrap(),
        ];

        // The visible variant's 1.0.0 is replaced, and only that one.
        let replaced = cmd.replaced_versions(
            &previous,
            &generated,
            &tools,
            &platforms,
            &BTreeMap::new(),
            true,
        );
        assert_eq!(
            replaced.get("dummy"),
            Some(&vec![Replaced {
                version: "1.0.0".to_string(),
                entry: Some((Some(backend.to_string()), visible_options.clone())),
            }]),
            "{replaced:?}"
        );
        let errors = cmd.generated_platform_regression_errors(
            &previous, &generated, &tools, &platforms, &replaced,
        );
        assert!(errors.is_empty(), "{errors:?}");
        let results = vec![LockTaskResult {
            short: "dummy".to_string(),
            version: "2.0.0".to_string(),
            platform: "windows-x64".to_string(),
            backend: Some(backend.to_string()),
            options: Some(visible_options.clone()),
            status: LockTaskStatus::Unresolved,
        }];
        let errors = cmd.platform_regression_errors(&generated, &replaced, &results);
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn test_platform_regression_with_a_skipped_task_file_rejects_an_upgrade_only_a_restored_variant_has_windows_for()
     {
        // A visible task and a skipped one request the same tool with other download
        // options. The visible variant's 1.0.0 had a windows build and its 2.0.0 does not;
        // the skipped task's 2.0.0, which the run restores, has one. A locked install of
        // the visible request reads its own variant, so it lost windows.
        let cmd = lock_cmd(&[]);
        let backend = "github:jdx/dummy";
        let (ba, visible) = lock_tool_with_options(
            "dummy",
            backend,
            "latest",
            "2.0.0",
            Some(("asset_pattern", "a-*")),
        );
        let (_, skipped) = lock_tool_with_options(
            "dummy",
            backend,
            "2.0.0",
            "2.0.0",
            Some(("asset_pattern", "b-*")),
        );
        let windows = crate::backend::platform_target::PlatformTarget::new(
            Platform::parse("windows-x64").unwrap(),
        );
        let options = |tv: &ToolVersion| {
            tv.backend()
                .unwrap()
                .lockfile_options(&tv.request, &windows)
                .unwrap()
        };
        let (visible_options, skipped_options) = (options(&visible), options(&skipped));
        assert_ne!(visible_options, skipped_options);
        let entry = |lockfile: &mut Lockfile,
                     version: &str,
                     specifier: &str,
                     options: &BTreeMap<String, String>,
                     platforms: &[&str]| {
            for platform in platforms {
                lockfile.set_platform_info(
                    "dummy",
                    version,
                    Some(backend),
                    options,
                    platform,
                    PlatformInfo {
                        checksum: Some("sha256:dummy".to_string()),
                        ..Default::default()
                    },
                );
            }
            assert!(lockfile.bind_request("dummy", specifier, version, options));
        };
        let mut previous = Lockfile::default();
        entry(
            &mut previous,
            "1.0.0",
            "latest",
            &visible_options,
            &["linux-x64", "windows-x64"],
        );
        entry(
            &mut previous,
            "2.0.0",
            "2.0.0",
            &skipped_options,
            &["linux-x64", "windows-x64"],
        );
        // The visible request's own 2.0.0 has no windows build; the skipped task's 2.0.0
        // is kept as it was.
        let mut generated = Lockfile::default();
        entry(
            &mut generated,
            "2.0.0",
            "latest",
            &visible_options,
            &["linux-x64"],
        );
        entry(
            &mut generated,
            "2.0.0",
            "2.0.0",
            &skipped_options,
            &["linux-x64", "windows-x64"],
        );
        let tools = vec![(ba, visible)];
        let platforms = vec![
            Platform::parse("linux-x64").unwrap(),
            Platform::parse("windows-x64").unwrap(),
        ];

        let replaced = cmd.replaced_versions(
            &previous,
            &generated,
            &tools,
            &platforms,
            &BTreeMap::new(),
            true,
        );
        assert_eq!(
            replaced.get("dummy"),
            Some(&vec![Replaced {
                version: "1.0.0".to_string(),
                entry: Some((Some(backend.to_string()), visible_options.clone())),
            }]),
            "{replaced:?}"
        );
        let errors = cmd.generated_platform_regression_errors(
            &previous, &generated, &tools, &platforms, &replaced,
        );
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0]
                .to_string()
                .contains("failed to resolve dummy@2.0.0 for windows-x64"),
            "{errors:?}"
        );
        // Merge mode updates the lockfile in place and keeps every entry it had.
        let mut merged = previous.clone();
        entry(
            &mut merged,
            "2.0.0",
            "latest",
            &visible_options,
            &["linux-x64"],
        );
        let results = vec![LockTaskResult {
            short: "dummy".to_string(),
            version: "2.0.0".to_string(),
            platform: "windows-x64".to_string(),
            backend: Some(backend.to_string()),
            options: Some(visible_options.clone()),
            status: LockTaskStatus::Unresolved,
        }];
        let errors = cmd.platform_regression_errors(&merged, &replaced, &results);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0]
                .to_string()
                .contains("failed to resolve dummy@2.0.0 for windows-x64"),
            "{errors:?}"
        );
        assert!(
            errors[0].to_string().contains("locked version(s) 1.0.0"),
            "{errors:?}"
        );
    }

    #[test]
    fn test_platform_regression_compares_each_request_with_its_own_old_pin() {
        // Two requests lock the tool with other download options and both move from
        // 1.0.0 to 2.0.0. Only the `b-*` variant ever had a windows build, and it keeps
        // it; the `a-*` variant never had one, so neither request lost windows.
        let cmd = lock_cmd(&[]);
        let backend = "github:jdx/dummy";
        let (ba_a, a) = lock_tool_with_options(
            "dummy",
            backend,
            "2.0.0",
            "2.0.0",
            Some(("asset_pattern", "a-*")),
        );
        let (ba_b, b) = lock_tool_with_options(
            "dummy",
            backend,
            "2.0.0",
            "2.0.0",
            Some(("asset_pattern", "b-*")),
        );
        let windows = crate::backend::platform_target::PlatformTarget::new(
            Platform::parse("windows-x64").unwrap(),
        );
        let options = |tv: &ToolVersion| {
            tv.backend()
                .unwrap()
                .lockfile_options(&tv.request, &windows)
                .unwrap()
        };
        let (a_options, b_options) = (options(&a), options(&b));
        assert_ne!(a_options, b_options);
        let entry = |lockfile: &mut Lockfile,
                     version: &str,
                     options: &BTreeMap<String, String>,
                     platforms: &[&str]| {
            for platform in platforms {
                lockfile.set_platform_info(
                    "dummy",
                    version,
                    Some(backend),
                    options,
                    platform,
                    PlatformInfo {
                        checksum: Some("sha256:dummy".to_string()),
                        ..Default::default()
                    },
                );
            }
        };
        let mut previous = Lockfile::default();
        entry(&mut previous, "1.0.0", &a_options, &["linux-x64"]);
        entry(
            &mut previous,
            "1.0.0",
            &b_options,
            &["linux-x64", "windows-x64"],
        );
        let mut generated = Lockfile::default();
        entry(&mut generated, "2.0.0", &a_options, &["linux-x64"]);
        entry(
            &mut generated,
            "2.0.0",
            &b_options,
            &["linux-x64", "windows-x64"],
        );
        let tools = vec![(ba_a, a), (ba_b, b)];
        let platforms = vec![
            Platform::parse("linux-x64").unwrap(),
            Platform::parse("windows-x64").unwrap(),
        ];
        let stale_versions = pruned(&BTreeMap::from([(
            "dummy".to_string(),
            vec!["1.0.0".to_string()],
        )]));

        let errors = cmd.generated_platform_regression_errors(
            &previous,
            &generated,
            &tools,
            &platforms,
            &stale_versions,
        );
        assert!(errors.is_empty(), "{errors:?}");

        // Merge mode keeps the old pins in the lockfile until pruning.
        let mut merged = previous.clone();
        entry(&mut merged, "2.0.0", &a_options, &["linux-x64"]);
        entry(
            &mut merged,
            "2.0.0",
            &b_options,
            &["linux-x64", "windows-x64"],
        );
        let result = |options: &BTreeMap<String, String>, platform: &str, status| LockTaskResult {
            short: "dummy".to_string(),
            version: "2.0.0".to_string(),
            platform: platform.to_string(),
            backend: Some(backend.to_string()),
            options: Some(options.clone()),
            status,
        };
        let results = vec![
            result(&a_options, "linux-x64", LockTaskStatus::Updated),
            result(&a_options, "windows-x64", LockTaskStatus::Unresolved),
            result(&b_options, "linux-x64", LockTaskStatus::Updated),
            result(&b_options, "windows-x64", LockTaskStatus::Updated),
        ];
        let errors = cmd.platform_regression_errors(&merged, &stale_versions, &results);
        assert!(errors.is_empty(), "{errors:?}");

        // The variant that had windows is still checked against its own old pin.
        let mut generated = Lockfile::default();
        entry(&mut generated, "2.0.0", &a_options, &["linux-x64"]);
        entry(&mut generated, "2.0.0", &b_options, &["linux-x64"]);
        let errors = cmd.generated_platform_regression_errors(
            &previous,
            &generated,
            &tools,
            &platforms,
            &stale_versions,
        );
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            errors[0]
                .to_string()
                .contains("failed to resolve dummy@2.0.0 for windows-x64"),
            "{errors:?}"
        );
        let results = vec![result(
            &b_options,
            "windows-x64",
            LockTaskStatus::Unresolved,
        )];
        let mut merged = previous.clone();
        entry(&mut merged, "2.0.0", &b_options, &["linux-x64"]);
        let errors = cmd.platform_regression_errors(&merged, &stale_versions, &results);
        assert_eq!(errors.len(), 1, "{errors:?}");
    }

    /// Bump a request with download options `b-*` from 1.0.0 to 2.0.0 when its old pin
    /// was recorded with `old_options` (another pattern, or none at all) and had windows,
    /// and 2.0.0 resolves only linux. Returns the generate- and merge-mode errors.
    fn orphaned_old_pin_errors(
        old_options: Option<(&str, &str)>,
    ) -> (Vec<LostPlatform>, Vec<LostPlatform>) {
        let cmd = lock_cmd(&[]);
        let backend = "github:jdx/dummy";
        let (ba, tv) = lock_tool_with_options(
            "dummy",
            backend,
            "2.0.0",
            "2.0.0",
            Some(("asset_pattern", "b-*")),
        );
        let windows = crate::backend::platform_target::PlatformTarget::new(
            Platform::parse("windows-x64").unwrap(),
        );
        let options = tv
            .backend()
            .unwrap()
            .lockfile_options(&tv.request, &windows)
            .unwrap();
        let old_options = match old_options {
            Some(option) => {
                let (_, old) =
                    lock_tool_with_options("dummy", backend, "1.0.0", "1.0.0", Some(option));
                old.backend()
                    .unwrap()
                    .lockfile_options(&old.request, &windows)
                    .unwrap()
            }
            None => BTreeMap::new(),
        };
        assert_ne!(options, old_options);
        let entry = |lockfile: &mut Lockfile,
                     version: &str,
                     options: &BTreeMap<String, String>,
                     platforms: &[&str]| {
            for platform in platforms {
                lockfile.set_platform_info(
                    "dummy",
                    version,
                    Some(backend),
                    options,
                    platform,
                    PlatformInfo {
                        checksum: Some("sha256:dummy".to_string()),
                        ..Default::default()
                    },
                );
            }
        };
        let mut previous = Lockfile::default();
        entry(
            &mut previous,
            "1.0.0",
            &old_options,
            &["linux-x64", "windows-x64"],
        );
        let mut generated = Lockfile::default();
        entry(&mut generated, "2.0.0", &options, &["linux-x64"]);
        let platforms = vec![
            Platform::parse("linux-x64").unwrap(),
            Platform::parse("windows-x64").unwrap(),
        ];
        let stale_versions = pruned(&BTreeMap::from([(
            "dummy".to_string(),
            vec!["1.0.0".to_string()],
        )]));
        let generate = cmd.generated_platform_regression_errors(
            &previous,
            &generated,
            &[(ba, tv)],
            &platforms,
            &stale_versions,
        );
        let mut merged = previous.clone();
        entry(&mut merged, "2.0.0", &options, &["linux-x64"]);
        let results = ["linux-x64", "windows-x64"].map(|platform| LockTaskResult {
            short: "dummy".to_string(),
            version: "2.0.0".to_string(),
            platform: platform.to_string(),
            backend: Some(backend.to_string()),
            options: Some(options.clone()),
            status: if platform == "linux-x64" {
                LockTaskStatus::Updated
            } else {
                LockTaskStatus::Unresolved
            },
        });
        let merge = cmd.platform_regression_errors(&merged, &stale_versions, &results);
        (generate, merge)
    }

    /// A bump that also switches the tool's selected backend leaves an old pin no request
    /// has the backend of: it loses a platform when no request of the tool still locks it.
    #[test]
    fn test_platform_regression_judges_a_pin_of_a_replaced_backend() {
        let cmd = lock_cmd(&[]);
        let old_backend = "aqua:jdx/dummy";
        let backend = "github:jdx/dummy";
        let (ba, tv) = lock_tool_with_options("dummy", backend, "2.0.0", "2.0.0", None);
        let windows = crate::backend::platform_target::PlatformTarget::new(
            Platform::parse("windows-x64").unwrap(),
        );
        let options = tv
            .backend()
            .unwrap()
            .lockfile_options(&tv.request, &windows)
            .unwrap();
        let entry = |lockfile: &mut Lockfile, version: &str, backend: &str, platforms: &[&str]| {
            for platform in platforms {
                lockfile.set_platform_info(
                    "dummy",
                    version,
                    Some(backend),
                    &options,
                    platform,
                    PlatformInfo {
                        checksum: Some("sha256:dummy".to_string()),
                        ..Default::default()
                    },
                );
            }
        };
        let mut previous = Lockfile::default();
        entry(
            &mut previous,
            "1.0.0",
            old_backend,
            &["linux-x64", "windows-x64"],
        );
        let tools = vec![(ba, tv)];
        let platforms = vec![
            Platform::parse("linux-x64").unwrap(),
            Platform::parse("windows-x64").unwrap(),
        ];
        let stale_versions = pruned(&BTreeMap::from([(
            "dummy".to_string(),
            vec!["1.0.0".to_string()],
        )]));
        let check = |new_platforms: &[&str]| {
            let mut generated = Lockfile::default();
            entry(&mut generated, "2.0.0", backend, new_platforms);
            let generate = cmd.generated_platform_regression_errors(
                &previous,
                &generated,
                &tools,
                &platforms,
                &stale_versions,
            );
            let mut merged = previous.clone();
            entry(&mut merged, "2.0.0", backend, new_platforms);
            let results = ["linux-x64", "windows-x64"].map(|platform| LockTaskResult {
                short: "dummy".to_string(),
                version: "2.0.0".to_string(),
                platform: platform.to_string(),
                backend: Some(backend.to_string()),
                options: Some(options.clone()),
                status: if new_platforms.contains(&platform) {
                    LockTaskStatus::Updated
                } else {
                    LockTaskStatus::Unresolved
                },
            });
            let merge = cmd.platform_regression_errors(&merged, &stale_versions, &results);
            [generate, merge]
        };
        for errors in check(&["linux-x64"]) {
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert!(
                errors[0]
                    .to_string()
                    .contains("failed to resolve dummy@2.0.0 for windows-x64"),
                "{errors:?}"
            );
            assert!(
                errors[0].to_string().contains("locked version(s) 1.0.0"),
                "{errors:?}"
            );
        }
        for errors in check(&["linux-x64", "windows-x64"]) {
            assert!(errors.is_empty(), "{errors:?}");
        }
    }

    /// Download options mise cannot work out for a request match any entry in both modes:
    /// the 2.0.0 entry that already has windows is the request's, so nothing was lost.
    #[test]
    fn test_platform_regression_treats_unreadable_options_alike_in_both_modes() {
        let cmd = lock_cmd(&[]);
        let backend = "github:jdx/dummy";
        let (ba, tv) =
            lock_tool_with_options("dummy", backend, "2.0.0", "2.0.0", Some(("libc", "glibc2")));
        let windows = crate::backend::platform_target::PlatformTarget::new(
            Platform::parse("windows-x64").unwrap(),
        );
        assert!(
            tv.backend()
                .unwrap()
                .lockfile_options(&tv.request, &windows)
                .is_err()
        );
        let options = BTreeMap::from([("asset_pattern".to_string(), "a-*".to_string())]);
        let entry = |lockfile: &mut Lockfile, version: &str| {
            for platform in ["linux-x64", "windows-x64"] {
                lockfile.set_platform_info(
                    "dummy",
                    version,
                    Some(backend),
                    &options,
                    platform,
                    PlatformInfo {
                        checksum: Some("sha256:dummy".to_string()),
                        ..Default::default()
                    },
                );
            }
        };
        let mut previous = Lockfile::default();
        entry(&mut previous, "1.0.0");
        let mut generated = Lockfile::default();
        entry(&mut generated, "2.0.0");
        let platforms = vec![
            Platform::parse("linux-x64").unwrap(),
            Platform::parse("windows-x64").unwrap(),
        ];
        let stale_versions = pruned(&BTreeMap::from([(
            "dummy".to_string(),
            vec!["1.0.0".to_string()],
        )]));
        let generate = cmd.generated_platform_regression_errors(
            &previous,
            &generated,
            &[(ba, tv)],
            &platforms,
            &stale_versions,
        );
        let mut merged = previous.clone();
        entry(&mut merged, "2.0.0");
        let results = ["linux-x64", "windows-x64"].map(|platform| LockTaskResult {
            short: "dummy".to_string(),
            version: "2.0.0".to_string(),
            platform: platform.to_string(),
            backend: Some(backend.to_string()),
            options: None,
            status: LockTaskStatus::Unresolved,
        });
        let merge = cmd.platform_regression_errors(&merged, &stale_versions, &results);
        for errors in [generate, merge] {
            assert!(errors.is_empty(), "{errors:?}");
        }
    }

    #[test]
    fn test_platform_regression_judges_an_orphaned_pin_for_the_whole_tool() {
        // Two requests move from 1.0.0 to 2.0.0. `a` changes its asset pattern from `a-*`
        // to `c-*` and keeps windows; `b-*` never had windows. The old `a-*` pin matches
        // no current request, and a request of its backend still locks windows, so
        // nothing was lost.
        let cmd = lock_cmd(&[]);
        let backend = "github:jdx/dummy";
        let windows = crate::backend::platform_target::PlatformTarget::new(
            Platform::parse("windows-x64").unwrap(),
        );
        let request = |version: &str, pattern: &str| {
            let (ba, tv) = lock_tool_with_options(
                "dummy",
                backend,
                version,
                version,
                Some(("asset_pattern", pattern)),
            );
            let options = tv
                .backend()
                .unwrap()
                .lockfile_options(&tv.request, &windows)
                .unwrap();
            (ba, tv, options)
        };
        let (_, _, old_a) = request("1.0.0", "a-*");
        let (ba_a, a, a_options) = request("2.0.0", "c-*");
        let (ba_b, b, b_options) = request("2.0.0", "b-*");
        assert_ne!(old_a, a_options);
        let entry = |lockfile: &mut Lockfile,
                     version: &str,
                     options: &BTreeMap<String, String>,
                     platforms: &[&str]| {
            for platform in platforms {
                lockfile.set_platform_info(
                    "dummy",
                    version,
                    Some(backend),
                    options,
                    platform,
                    PlatformInfo {
                        checksum: Some("sha256:dummy".to_string()),
                        ..Default::default()
                    },
                );
            }
        };
        let mut previous = Lockfile::default();
        entry(
            &mut previous,
            "1.0.0",
            &old_a,
            &["linux-x64", "windows-x64"],
        );
        entry(&mut previous, "1.0.0", &b_options, &["linux-x64"]);
        let tools = vec![(ba_a, a), (ba_b, b)];
        let platforms = vec![
            Platform::parse("linux-x64").unwrap(),
            Platform::parse("windows-x64").unwrap(),
        ];
        let stale_versions = pruned(&BTreeMap::from([(
            "dummy".to_string(),
            vec!["1.0.0".to_string()],
        )]));
        let result = |options: &BTreeMap<String, String>, platform: &str, status| LockTaskResult {
            short: "dummy".to_string(),
            version: "2.0.0".to_string(),
            platform: platform.to_string(),
            backend: Some(backend.to_string()),
            options: Some(options.clone()),
            status,
        };
        let check = |a_platforms: &[&str]| {
            let mut generated = Lockfile::default();
            entry(&mut generated, "2.0.0", &a_options, a_platforms);
            entry(&mut generated, "2.0.0", &b_options, &["linux-x64"]);
            let generate = cmd.generated_platform_regression_errors(
                &previous,
                &generated,
                &tools,
                &platforms,
                &stale_versions,
            );
            let mut merged = previous.clone();
            entry(&mut merged, "2.0.0", &a_options, a_platforms);
            entry(&mut merged, "2.0.0", &b_options, &["linux-x64"]);
            let status = |platform| {
                if a_platforms.contains(&platform) {
                    LockTaskStatus::Updated
                } else {
                    LockTaskStatus::Unresolved
                }
            };
            let results = vec![
                result(&a_options, "linux-x64", LockTaskStatus::Updated),
                result(&a_options, "windows-x64", status("windows-x64")),
                result(&b_options, "linux-x64", LockTaskStatus::Updated),
                result(&b_options, "windows-x64", LockTaskStatus::Unresolved),
            ];
            let merge = cmd.platform_regression_errors(&merged, &stale_versions, &results);
            [generate, merge]
        };
        for errors in check(&["linux-x64", "windows-x64"]) {
            assert!(errors.is_empty(), "{errors:?}");
        }
        // No request keeps windows, so the orphan lost it, and the tool reports it once.
        for errors in check(&["linux-x64"]) {
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert!(
                errors[0]
                    .to_string()
                    .contains("failed to resolve dummy@2.0.0 for windows-x64"),
                "{errors:?}"
            );
            assert!(
                errors[0].to_string().contains("locked version(s) 1.0.0"),
                "{errors:?}"
            );
        }
    }

    #[test]
    fn test_platform_regression_rejects_a_bump_that_changes_download_options() {
        for errors in <[_; 2]>::from(orphaned_old_pin_errors(Some(("asset_pattern", "a-*")))) {
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert!(
                errors[0]
                    .to_string()
                    .contains("failed to resolve dummy@2.0.0 for windows-x64"),
                "{errors:?}"
            );
            assert!(
                errors[0].to_string().contains("locked version(s) 1.0.0"),
                "{errors:?}"
            );
        }
    }

    #[test]
    fn test_platform_regression_rejects_a_bump_from_a_legacy_entry_without_options() {
        for errors in <[_; 2]>::from(orphaned_old_pin_errors(None)) {
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert!(
                errors[0]
                    .to_string()
                    .contains("failed to resolve dummy@2.0.0 for windows-x64"),
                "{errors:?}"
            );
            assert!(
                errors[0].to_string().contains("locked version(s) 1.0.0"),
                "{errors:?}"
            );
        }
    }

    #[test]
    fn test_generated_platform_regression_allows_complete_upgrade() {
        let cmd = lock_cmd(&[]);
        let previous = lockfile_with_dummy_version("1.0.0", &["linux-x64", "windows-x64"]);
        let generated = lockfile_with_dummy_version("2.0.0", &["linux-x64", "windows-x64"]);
        let tools = vec![configured_tool("dummy", "2.0.0")];
        let platforms = vec![
            Platform::parse("linux-x64").unwrap(),
            Platform::parse("windows-x64").unwrap(),
        ];
        let stale_versions = pruned(&BTreeMap::from([(
            "dummy".to_string(),
            vec!["1.0.0".to_string()],
        )]));

        assert!(
            cmd.generated_platform_regression_errors(
                &previous,
                &generated,
                &tools,
                &platforms,
                &stale_versions,
            )
            .is_empty()
        );
    }

    #[test]
    fn test_generated_platform_regression_allows_platform_never_locked() {
        let cmd = lock_cmd(&[]);
        let previous = lockfile_with_dummy_version("1.0.0", &["linux-x64"]);
        let generated = lockfile_with_dummy_version("2.0.0", &["linux-x64"]);
        let tools = vec![configured_tool("dummy", "2.0.0")];
        let platforms = vec![
            Platform::parse("linux-x64").unwrap(),
            Platform::parse("windows-x64").unwrap(),
        ];
        let stale_versions = pruned(&BTreeMap::from([(
            "dummy".to_string(),
            vec!["1.0.0".to_string()],
        )]));

        assert!(
            cmd.generated_platform_regression_errors(
                &previous,
                &generated,
                &tools,
                &platforms,
                &stale_versions,
            )
            .is_empty()
        );
    }

    #[test]
    fn test_platform_regression_rejects_empty_stub_version_bump() {
        let cmd = lock_cmd(&[]);
        let mut lockfile = lockfile_with_dummy();
        let resolution = (
            "dummy".to_string(),
            "2.0.0".to_string(),
            "asdf:dummy".to_string(),
            Platform::parse("linux-x64").unwrap(),
            Ok(PlatformInfo::default()),
            BTreeMap::new(),
            BTreeMap::new(),
            crate::lockfile::LockResolutionStatus::Optional,
        );

        let request = configured_tool(&resolution.2, &resolution.1).1.request;
        let applied = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(apply_lock_result(
                &mut lockfile,
                &mut lockfile::write::LockfileUpdate::merging(&Lockfile::default()),
                &request,
                resolution,
            ))
            .unwrap();
        let (status, error) = classify_lock_result(None, false, applied);
        assert!(!applied);
        assert_eq!(status, LockTaskStatus::Unresolved);
        assert!(error.is_none());

        let stale_versions = pruned(&BTreeMap::from([(
            "dummy".to_string(),
            vec!["1.0.0".to_string()],
        )]));
        let results = vec![LockTaskResult {
            short: "dummy".to_string(),
            version: "2.0.0".to_string(),
            platform: "linux-x64".to_string(),
            backend: None,
            options: Some(BTreeMap::new()),
            status,
        }];

        assert_eq!(
            cmd.platform_regression_errors(&lockfile, &stale_versions, &results)
                .len(),
            1
        );
    }

    #[test]
    fn test_platform_regression_allows_new_unsupported_platform() {
        let cmd = lock_cmd(&[]);
        let lockfile = lockfile_with_dummy();
        let stale_versions = pruned(&BTreeMap::from([(
            "dummy".to_string(),
            vec!["1.0.0".to_string()],
        )]));
        let results = vec![LockTaskResult {
            short: "dummy".to_string(),
            version: "2.0.0".to_string(),
            platform: "macos-arm64".to_string(),
            backend: None,
            options: Some(BTreeMap::new()),
            status: LockTaskStatus::Unresolved,
        }];

        let errors = cmd.platform_regression_errors(&lockfile, &stale_versions, &results);

        assert!(errors.is_empty());
    }

    #[test]
    fn test_platform_regression_allows_existing_current_platform() {
        let cmd = lock_cmd(&[]);
        let mut lockfile = lockfile_with_dummy();
        lockfile.set_platform_info(
            "dummy",
            "2.0.0",
            None,
            &BTreeMap::new(),
            "linux-x64",
            PlatformInfo {
                checksum: Some("sha256:current".to_string()),
                ..Default::default()
            },
        );
        let stale_versions = pruned(&BTreeMap::from([(
            "dummy".to_string(),
            vec!["1.0.0".to_string()],
        )]));
        let results = vec![LockTaskResult {
            short: "dummy".to_string(),
            version: "2.0.0".to_string(),
            platform: "linux-x64".to_string(),
            backend: None,
            options: Some(BTreeMap::new()),
            status: LockTaskStatus::Unresolved,
        }];

        let errors = cmd.platform_regression_errors(&lockfile, &stale_versions, &results);

        assert!(errors.is_empty());
    }

    #[test]
    fn test_platform_regression_rejects_provenance_failure() {
        let cmd = lock_cmd(&[]);
        let lockfile = lockfile_with_dummy();
        let stale_versions = pruned(&BTreeMap::from([(
            "dummy".to_string(),
            vec!["1.0.0".to_string()],
        )]));
        let results = vec![LockTaskResult {
            short: "dummy".to_string(),
            version: "2.0.0".to_string(),
            platform: "linux-x64".to_string(),
            backend: None,
            options: Some(BTreeMap::new()),
            status: LockTaskStatus::ProvenanceFailed,
        }];

        let errors = cmd.platform_regression_errors(&lockfile, &stale_versions, &results);

        assert_eq!(errors.len(), 1);
        assert!(
            errors[0]
                .to_string()
                .contains("failed to resolve dummy@2.0.0 for linux-x64")
        );
        assert!(errors[0].to_string().contains("locked version(s) 1.0.0"));
    }

    #[test]
    fn test_platform_regression_allows_ambiguous_multi_version_bump() {
        let cmd = lock_cmd(&[]);
        let lockfile = lockfile_with_dummy();
        let stale_versions = pruned(&BTreeMap::from([(
            "dummy".to_string(),
            vec!["1.0.0".to_string()],
        )]));
        let results = vec![
            LockTaskResult {
                short: "dummy".to_string(),
                version: "2.0.0".to_string(),
                platform: "linux-x64".to_string(),
                backend: None,
                options: Some(BTreeMap::new()),
                status: LockTaskStatus::Unresolved,
            },
            LockTaskResult {
                short: "dummy".to_string(),
                version: "3.0.0".to_string(),
                platform: "linux-x64".to_string(),
                backend: None,
                options: Some(BTreeMap::new()),
                status: LockTaskStatus::Updated,
            },
        ];

        let errors = cmd.platform_regression_errors(&lockfile, &stale_versions, &results);

        assert!(errors.is_empty());
    }
}
