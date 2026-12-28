use crate::args::BackendArg;
use crate::config::config_file::{self, ConfigFile, ToolDeclaration};
use crate::config::remote_include;
use crate::file::display_path;
use crate::semver::{
    build_metadata_is_older, chunkify_version, semver_precedence_cmp, split_version_prefix,
};
use crate::toolset::{ResolveOptions, ToolRequest, ToolSource, ToolVersion, Toolset};
use crate::{Result, backend::ABackend, backend::options::VersionOrder, config::Config};
use indexmap::IndexMap;
use serde::Serialize;
use std::{
    cmp::Ordering,
    collections::BTreeSet,
    fmt::{Display, Formatter},
    path::{Path, PathBuf},
    sync::Arc,
};
use tabled::Tabled;
use versions::Version;

/// Drops the installed-but-inactive versions that an earlier upgrade already
/// replaced and scheduled for pruning. `--inactive` would otherwise upgrade one
/// again on every run, and each of those runs would restart its prune delay.
///
/// One that has no other installed version of its tool to stand in for it, such
/// as after the replacement was uninstalled, is still upgraded.
///
/// Returns the entries it dropped.
pub async fn drop_replaced_inactive(
    config: &Arc<Config>,
    ts: &Toolset,
    outdated: &mut Vec<OutdatedInfo>,
) -> Result<Vec<OutdatedInfo>> {
    if !outdated.iter().any(|o| o.source == ToolSource::Unknown) {
        return Ok(vec![]);
    }
    let scheduled = match crate::tool_purgatory::scheduled_removals() {
        Ok(scheduled) => scheduled,
        Err(err) => {
            warn!("failed to read tool purgatory state: {err:#}");
            return Ok(vec![]);
        }
    };
    if scheduled.is_empty() {
        return Ok(vec![]);
    }
    let installed = ts.list_installed_versions(config).await?;
    let (kept, dropped) = std::mem::take(outdated).into_iter().partition(|o| {
        o.source != ToolSource::Unknown
            || !scheduled.contains_key(&o.tool_version.install_path())
            || !installed.iter().any(|(backend, tv)| {
                tv.ba() == o.tool_version.ba()
                    && !scheduled.contains_key(&tv.install_path())
                    // The listing keeps `mise link`s whose target is gone.
                    && backend.is_version_installed(config, tv, true)
            })
    });
    *outdated = kept;
    Ok(dropped)
}

#[derive(Debug, Serialize, Clone, Tabled, PartialEq, Eq, Hash)]
pub struct OutdatedInfo {
    pub name: String,
    #[serde(skip)]
    #[tabled(skip)]
    pub tool_request: ToolRequest,
    #[serde(skip)]
    #[tabled(skip)]
    pub tool_version: ToolVersion,
    pub requested: String,
    #[tabled(display("Self::display_current", self))]
    pub current: Option<String>,
    #[tabled(display("Self::display_bump"))]
    pub bump: Option<String>,
    pub latest: String,
    /// Where to read about `latest`, when the backend knows.
    ///
    /// JSON only: a release URL is long enough to wreck the table, and the
    /// table is the thing people read at a glance. Omitted rather than null
    /// when the backend does not publish one, so a consumer can ask whether the
    /// key is there instead of whether its value happens to be null.
    #[tabled(skip)]
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub release_url: Option<String>,
    pub source: ToolSource,
}

impl OutdatedInfo {
    pub fn new(config: &Arc<Config>, tv: ToolVersion, latest: String) -> Result<Self> {
        let t = tv.backend()?;
        let current = Self::current_version(config, &t, &tv)?;
        let oi = Self {
            source: tv.request.source().clone(),
            // Only printed, so it leaves out the credentials of a URL.
            name: crate::toolset::install_state::state_short(&tv.ba().short).into_owned(),
            current,
            requested: tv.request.version(),
            tool_request: tv.request.clone(),
            tool_version: tv,
            bump: None,
            latest,
            // Filled in by `resolve`, which is the only path that knows the
            // version was actually reported as outdated. Every other caller
            // builds an `OutdatedInfo` for a version it already has in hand.
            release_url: None,
        };
        Ok(oi)
    }

    pub fn current_version(
        config: &Arc<Config>,
        backend: &ABackend,
        tv: &ToolVersion,
    ) -> Result<Option<String>> {
        if backend.is_version_installed(config, tv, true) {
            return Ok(Some(tv.version.clone()));
        }
        if matches!(&tv.request, ToolRequest::Version { version, .. } if version == "latest") {
            if tv.request.version() == tv.version {
                // "latest" was not resolved to a concrete version (e.g. plugin not
                // installed yet). Don't try to infer an installed version; the
                // generic path below would treat "latest" as a fuzzy prefix and
                // incorrectly match any installed numeric version.
                return Ok(None);
            }
            // When minimum_release_age causes "latest" to resolve to a version not yet
            // installed on disk, fall back to finding the highest installed version.
            // Otherwise to_remove in `mise up` won't know which old version to uninstall.
            let Some(current) =
                backend.latest_installed_version_for(None, &tv.request.options())?
            else {
                return Ok(None);
            };
            let current_tv = ToolVersion::new(tv.request.clone(), current);
            if backend.is_version_installed(config, &current_tv, true) {
                return Ok(Some(current_tv.version));
            }
            return Ok(None);
        }

        let query = match &tv.request {
            ToolRequest::Version { version, .. } => Some(version.clone()),
            ToolRequest::Prefix { prefix, .. } => Some(prefix.clone()),
            _ => return Ok(None),
        };
        let Some(current) = backend.latest_installed_version_for(query, &tv.request.options())?
        else {
            return Ok(None);
        };
        let current_tv = ToolVersion::new(tv.request.clone(), current);
        if backend.is_version_installed(config, &current_tv, true) {
            Ok(Some(current_tv.version))
        } else {
            Ok(None)
        }
    }

    pub(crate) async fn resolve(
        config: &Arc<Config>,
        tv: ToolVersion,
        bump: bool,
        opts: &ResolveOptions,
    ) -> eyre::Result<Option<Self>> {
        let t = tv.backend()?;
        // prefix is something like "temurin-" or "corretto-"
        //
        // A `prefix:` request is split on the version the user wrote, not on its
        // `prefix:`-marked display form, which would be split again at the first dot.
        let request_text = match &tv.request {
            ToolRequest::Prefix { prefix, .. } => prefix.clone(),
            request => request.version(),
        };
        let (prefix, prefix_version) = split_version_prefix(&request_text);
        let use_backend_latest =
            bump || (opts.inactive && tv.request.source() == &ToolSource::Unknown);

        // The query `latest` was asked with, which says whether it went through
        // the backend's stable-latest shortcut (see `resolved_release_url`).
        let latest_query;
        let latest_result = if use_backend_latest {
            // A `prefix:` request names the versions it follows, so the bump looks past
            // them (to the next major, say) instead of narrowing the query to them.
            let prefix = if matches!(tv.request, ToolRequest::Prefix { .. }) {
                None
            } else {
                prefixed_latest_query(&prefix, &prefix_version)
            };
            latest_query = prefix.clone().unwrap_or_else(|| "latest".to_string());
            // For bumps and installed-but-inactive tools (`--no-source`), use backend latest.
            t.latest_version_with_selection_options(
                config,
                prefix,
                &tv.request.options(),
                opts.before_date,
                false,
            )
            .await
        } else {
            latest_query = tv.request.version();
            tv.latest_version_with_opts(config, opts)
                .await
                .map(Option::from)
        };
        // The caller warns, and counts the tool as unchecked rather than up to
        // date.
        let Some(latest) = latest_result? else {
            eyre::bail!("no latest version found");
        };
        let mut oi = Self::new(config, tv, latest)?;
        if opts.inactive && oi.source == ToolSource::Unknown {
            // Installed-but-inactive tools have no config source, so their request
            // is usually pinned to the currently installed version. With --no-source we
            // want to install the discovered latest version instead.
            let backend = oi.tool_request.ba().clone();
            let source = oi.tool_request.source().clone();
            let options = oi.tool_request.options();
            let lockfile_scope = oi.tool_request.lockfile_scope().clone();
            oi.tool_request = ToolRequest::new_with_options(backend, &oi.latest, options, source)?;
            oi.tool_request.set_lockfile_scope(lockfile_scope);
        }
        // Release dates, not version numbers, say which release is newer under
        // `version_order = "published_at"`, so a differing candidate is an update
        // even when its version number is lower.
        let unordered = t.versions_are_unordered(&oi.tool_version.request.version())
            || t.version_order(&oi.tool_request.options())
                .is_ok_and(|order| order == VersionOrder::PublishedAt);
        if oi
            .current
            .as_ref()
            .is_some_and(|c| is_up_to_date(unordered, c, &oi.latest))
        {
            // Check if this is a rolling version (like "nightly") with a new checksum
            let rolling_outdated = t
                .is_rolling_version_outdated(config, &oi.tool_version)
                .await;
            if !rolling_outdated {
                trace!("skipping up-to-date version {}", oi.tool_version);
                return Ok(None);
            }
            trace!(
                "rolling version {} has updates (checksum changed)",
                oi.tool_version.request.version()
            );
        }
        // The lockfile can pin a release younger than a release-age cutoff
        // allows, and an upgrade PR job installs nothing, which leaves
        // `current` empty. The cutoff holds back new releases; it must not
        // move that pin back.
        if precedes_locked(config, &t, &oi.tool_version, &oi.latest).await {
            trace!(
                "skipping {}: {} comes before the locked {}",
                oi.name, oi.latest, oi.tool_version.version
            );
            return Ok(None);
        }
        // Asked for after the up-to-date checks above, so a tool that is not
        // going to be reported does not pay for the lookup, and only by callers
        // that report it: it can read a version list resolution did not need.
        //
        // `oi.latest` rather than the requested version: what is wanted is where
        // to read about the version being offered, not the one already pinned.
        if opts.outdated_release_urls {
            oi.release_url = t
                .resolved_release_url(
                    config,
                    &oi.latest,
                    &latest_query,
                    &oi.tool_request.options(),
                )
                .await;
        }
        if bump {
            let old = request_text.as_str();
            let old = old.strip_prefix(&prefix).unwrap_or(old);
            let new = oi.latest.strip_prefix(&prefix).unwrap_or(&oi.latest);
            let bumped_version =
                bumped_request_version(old, new, || oi.tool_version.request_pinned_this_version());
            if let Some(bumped_version) = bumped_version
                && bumped_version != request_text
            {
                oi.bump = match oi.tool_request.clone() {
                    ToolRequest::Version {
                        version: _version,
                        backend,
                        options,
                        source,
                        lockfile_scope,
                    } => {
                        oi.tool_request = ToolRequest::Version {
                            backend,
                            options,
                            source,
                            lockfile_scope,
                            version: format!("{prefix}{bumped_version}"),
                        };
                        Some(oi.tool_request.version())
                    }
                    ToolRequest::Prefix {
                        prefix: _prefix,
                        backend,
                        options,
                        source,
                        lockfile_scope,
                    } => {
                        oi.tool_request = ToolRequest::Prefix {
                            backend,
                            options,
                            source,
                            lockfile_scope,
                            prefix: format!("{prefix}{bumped_version}"),
                        };
                        Some(oi.tool_request.version())
                    }
                    _ => {
                        warn!("upgrading non-version tool requests");
                        None
                    }
                }
            }
        }
        Ok(Some(oi))
    }

    pub fn is_unrun_lazy(&self) -> bool {
        self.tool_version.is_unrun_lazy()
    }

    fn display_current(current: &Option<String>, oi: &Self) -> String {
        match current {
            Some(current) => current.to_string(),
            None if oi.is_unrun_lazy() => "[MISSING] (lazy)".to_string(),
            None => "[MISSING]".to_string(),
        }
    }

    fn display_bump(bump: &Option<String>) -> String {
        if let Some(bump) = bump {
            bump.to_string()
        } else {
            "[NONE]".to_string()
        }
    }
}

impl Display for OutdatedInfo {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:<20} ", self.name)?;
        if let Some(current) = &self.current {
            write!(f, "{current:<20} ")?;
        } else {
            write!(f, "{:<20} ", "MISSING")?;
        }
        write!(f, "-> {:<10} (", self.latest)?;
        if let Some(bump) = &self.bump {
            write!(f, "bump to {bump} in ")?;
        }
        write!(f, "{})", self.source)
    }
}

pub fn prefixed_latest_query(prefix: &str, prefix_version: &str) -> Option<String> {
    let prefix = prefix.trim();
    if prefix.is_empty()
        || prefix_version.is_empty()
        || prefix.contains(':')
        // A lone leading v/V is version syntax, not a backend/vendor prefix.
        // Treat it as unprefixed so backends with normalized bare versions like
        // 3.13.1 still resolve their latest release during --bump.
        || matches!(prefix, "v" | "V")
    {
        return None;
    }

    let query_version = chunkify_version(prefix_version)
        .into_iter()
        .next()
        .filter(|version| !version.is_empty())
        .unwrap_or_else(|| prefix_version.to_string());

    Some(format!("{prefix}{query_version}"))
}

/// The version a request should be bumped to, given the request and the latest
/// version (both without any vendor prefix). `pinned` says whether the request
/// is a literal pin of the installed version.
///
/// A request with no version in it (`java = "temurin"`) names a moving target,
/// not a range, so there is nothing to bump. The lookup for it has no vendor
/// prefix and can resolve to another vendor's release (`27.0.0` is OpenJDK),
/// which a bump would write over the config.
fn bumped_request_version(old: &str, new: &str, pinned: impl FnOnce() -> bool) -> Option<String> {
    if !request_names_a_version(old) {
        return None;
    }
    check_semver_bump(old, new).or_else(|| pinned().then(|| new.to_string()))
}

/// Whether a request (minus any vendor prefix) contains a version at all.
/// `temurin` or `nightly` do not; `27`, `v1.2` and `nightly-2026-09-15` do.
fn request_names_a_version(request: &str) -> bool {
    request.chars().any(|c| c.is_ascii_digit())
}

/// check if the new version is a bump from the old version and return the new version
/// at the same specificity level as the old version
/// used with `mise outdated --bump` to determine what new semver range to use
/// given old: "20" and new: "21.2.3", return Some("21")
pub(crate) fn check_semver_bump(old: &str, new: &str) -> Option<String> {
    // Preserve known channel names as-is
    const CHANNEL_NAMES: &[&str] = &[
        "latest", "nightly", "stable", "beta", "dev", "canary", "edge", "lts",
    ];
    if CHANNEL_NAMES.iter().any(|&c| c.eq_ignore_ascii_case(old)) {
        return Some(old.to_string());
    }
    if let Some(("prefix", old_)) = old.split_once(':') {
        return check_semver_bump(old_, new);
    }
    let old_chunks = chunkify_version(old);
    let new_chunks = chunkify_version(new);
    // If old has no semver chunks but is non-empty, it's likely a channel name
    // that we didn't recognize - preserve it as-is
    if old_chunks.is_empty() && !old.is_empty() {
        return Some(old.to_string());
    }
    if !old_chunks.is_empty() && !new_chunks.is_empty() {
        if old_chunks.len() > new_chunks.len() {
            warn!(
                "something weird happened with versioning, old: {old:?}, new: {new:?}",
                old = old_chunks,
                new = new_chunks,
            );
        }
        let bump = new_chunks
            .into_iter()
            .take(old_chunks.len())
            .collect::<Vec<_>>();
        if bump == old_chunks {
            None
        } else {
            Some(bump.join(""))
        }
    } else {
        Some(new.to_string())
    }
}

/// Represents a config file update needed when a CLI-specified version doesn't match
/// the current config prefix.
#[derive(Clone)]
pub struct ConfigBump {
    pub tool_name: String,
    pub config_path: std::path::PathBuf,
    pub old_version: String,
    pub new_version: String,
    pub new_request: ToolRequest,
    /// What the config declared for the tool when it was loaded.
    pub declared: Option<ToolDeclaration>,
}

/// Compute config bumps needed when CLI-specified versions don't match current config prefixes.
/// Returns a list of bumps to apply (or preview in dry-run mode).
pub fn compute_config_bumps(
    config: &Config,
    tool_versions: &[(&str, &str)], // (tool_short_name, cli_version)
) -> Vec<ConfigBump> {
    let config_paths = config.config_files.keys().cloned().collect();
    compute_config_bumps_for_paths(config, tool_versions, &config_paths)
}

/// Compute config bumps against a bounded set of config paths.
///
/// This lets callers that intentionally target a subset of the loaded config
/// hierarchy avoid updating shadowed parent configs.
pub fn compute_config_bumps_for_paths(
    config: &Config,
    tool_versions: &[(&str, &str)], // (tool_short_name, cli_version)
    config_paths: &BTreeSet<PathBuf>,
) -> Vec<ConfigBump> {
    let mut bumps = Vec::new();

    for &(tool_name, cli_version) in tool_versions {
        for (path, cf) in config.config_files.iter() {
            if !config_paths.contains(path) {
                continue;
            }
            if crate::config::is_global_config(path) {
                continue;
            }
            let Ok(trs) = cf.to_tool_request_set() else {
                continue;
            };

            // Find the tool by short name in this config file
            let matching = trs.tools.iter().find(|(ba, _)| ba.short == tool_name);
            let Some((ba, requests)) = matching else {
                continue;
            };
            if requests.len() != 1 {
                continue;
            }

            let current_version = requests[0].version();
            if let Some(new_version) = cli_config_bump(&current_version, cli_version) {
                let new_request = match requests[0].clone() {
                    ToolRequest::Version {
                        version: _,
                        backend,
                        options,
                        source,
                        lockfile_scope,
                    } => ToolRequest::Version {
                        version: new_version.clone(),
                        backend,
                        options,
                        source,
                        lockfile_scope,
                    },
                    ToolRequest::Prefix {
                        prefix: _,
                        backend,
                        options,
                        source,
                        lockfile_scope,
                    } => ToolRequest::Prefix {
                        prefix: new_version.clone(),
                        backend,
                        options,
                        source,
                        lockfile_scope,
                    },
                    other => other,
                };
                bumps.push(ConfigBump {
                    tool_name: tool_name.to_string(),
                    config_path: path.clone(),
                    old_version: current_version.to_string(),
                    new_version,
                    new_request,
                    declared: cf.tool_declaration(ba),
                });
            }
            break;
        }
    }

    bumps
}

/// Splits a config request into its vendor prefix and bare version, and bumps
/// the bare version to the one given on the command line.
///
/// The CLI version can carry the vendor prefix too (`java@temurin-27`). It is
/// bumped bare, or the prefix is taken for the version and written twice
/// (`temurin-temurin`). A CLI prefix replaces the config's, so `temurin-26`
/// moves to `temurin-27` and a bare `26` follows `java@temurin-27` to the vendor.
/// A request with no version in it (`latest`, `nightly`) names a channel and
/// keeps its name, and a `prefix:` wrapper is not part of the version.
///
/// Returns the request that replaces `current`, or `None` when nothing changes.
fn cli_config_bump(current: &str, cli_version: &str) -> Option<String> {
    let current = current.strip_prefix("prefix:").unwrap_or(current);
    let (prefix, old) = split_version_prefix(current);
    // Nothing to bump: `latest` and a bare vendor (`temurin`) are moving targets,
    // and bumping one would swap the word for the CLI version.
    if !request_names_a_version(&old) {
        return None;
    }
    let (cli_prefix, cli_bare) = split_version_prefix(cli_version);
    let new_prefix = if cli_prefix.is_empty() || matches!(cli_prefix.as_str(), "v" | "V") {
        prefix.clone()
    } else {
        cli_prefix
    };
    // A vendor switch at the same version (`temurin-26` to `zulu-26`) is a bump too.
    let bumped = check_semver_bump(&old, &cli_bare)
        .or_else(|| (new_prefix != prefix).then(|| old.clone()))?;
    Some(format!("{new_prefix}{bumped}")).filter(|new| new != current)
}

/// Whether the config file that was read again as `latest` still declares `ba` as it did when the
/// config was `loaded`, with the same versions and options.
pub async fn is_declared_as_loaded(
    latest: &Arc<dyn ConfigFile>,
    ba: &BackendArg,
    loaded: Option<&ToolDeclaration>,
) -> Result<bool> {
    let mut declared = latest.tool_declaration(ba);
    if declared.is_none() && loaded.is_some() {
        // The file outranks what it includes, so theirs counts only if it has no entry itself.
        let with_includes = remote_include::apply(Arc::clone(latest), None).await?;
        declared = with_includes.tool_declaration(ba);
    }
    Ok(declared.as_ref() == loaded)
}

/// Says that a bump was not written, as another command changed the tool in the config meanwhile.
pub fn warn_changed_meanwhile(tool: &str, path: &Path) {
    warn!(
        "{tool} was changed in {} meanwhile, so it is left as it is",
        display_path(path)
    );
}

/// Locks the config at `path` and reads it again to bump `ba`, which it declared as `loaded`.
/// `None`, with a warning, if it is declared in another way now: installing leaves time for
/// another command to change or remove the tool.
pub async fn lock_for_bump(
    path: &Path,
    ba: &BackendArg,
    loaded: Option<&ToolDeclaration>,
) -> Result<Option<(fslock::LockFile, Arc<dyn ConfigFile>)>> {
    let (lock, cf) = config_file::lock_and_parse(path).await?;
    if !is_declared_as_loaded(&cf, ba, loaded).await? {
        warn_changed_meanwhile(&ba.short, path);
        return Ok(None);
    }
    Ok(Some((lock, cf)))
}

/// Apply config bumps by writing the new versions to their config files. A tool named with several
/// versions gets the last one.
pub async fn apply_config_bumps(bumps: &[ConfigBump]) -> Result<()> {
    let by_tool: IndexMap<_, _> = bumps
        .iter()
        .map(|bump| ((&bump.config_path, &bump.tool_name), bump))
        .collect();
    for bump in by_tool.into_values() {
        let ba = bump.new_request.ba();
        let declared = bump.declared.as_ref();
        if let Some((_lock, cf)) = lock_for_bump(&bump.config_path, ba, declared).await? {
            cf.replace_versions(ba, vec![bump.new_request.clone()])?;
            cf.save()?;
        }
    }
    Ok(())
}

/// Locks the config files of `bumps` together with `lockfiles`, and fails if another command
/// changed one of the tools. For a caller that writes these lockfiles for the bumped configs
/// before [`write_config_bumps`].
pub async fn lock_for_all_bumps(
    bumps: &[ConfigBump],
    lockfiles: BTreeSet<PathBuf>,
) -> Result<Vec<fslock::LockFile>> {
    let configs = bumps.iter().map(|bump| bump.config_path.clone());
    let locks = config_file::lock_all_with_lockfiles(configs, lockfiles)?;
    for bump in bumps {
        let cf = config_file::parse(&bump.config_path).await?;
        if !is_declared_as_loaded(&cf, bump.new_request.ba(), bump.declared.as_ref()).await? {
            eyre::bail!(
                "{} was changed in {} meanwhile, so its new version was not written; run the command again",
                bump.tool_name,
                display_path(&bump.config_path)
            );
        }
    }
    Ok(locks)
}

/// Writes the bumps for a caller that holds the locks of [`lock_for_all_bumps`]. A tool with
/// several bumps gets the last one.
pub async fn write_config_bumps(bumps: &[ConfigBump]) -> Result<()> {
    for bump in bumps {
        let cf = config_file::parse(&bump.config_path).await?;
        cf.replace_versions(bump.new_request.ba(), vec![bump.new_request.clone()])?;
        cf.save()?;
    }
    Ok(())
}

/// [`apply_config_bumps`] for a caller that holds the locks of the config files and has checked
/// that they are as `config` read them.
pub fn apply_config_bumps_already_locked(config: &Config, bumps: &[ConfigBump]) -> Result<()> {
    for bump in bumps {
        let Some(cf) = config.config_files.get(&bump.config_path) else {
            continue;
        };
        let Ok(trs) = cf.to_tool_request_set() else {
            continue;
        };
        let Some((ba, _)) = trs.tools.iter().find(|(ba, _)| ba.short == bump.tool_name) else {
            continue;
        };
        cf.replace_versions(ba, vec![bump.new_request.clone()])?;
        cf.save()?;
    }
    Ok(())
}

/// Parses a purely dot-separated numeric version such as `2026.08.19`, which
/// neither SemVer nor `versions` accept because of the leading zeros.
fn numeric_components(v: &str) -> Option<Vec<u64>> {
    v.split('.').map(|c| c.parse().ok()).collect()
}

/// Whether `current` needs no update to reach `latest`. Versions with no order
/// (see `Backend::versions_are_unordered`) are up to date only when equal.
fn is_up_to_date(unordered: bool, current: &str, latest: &str) -> bool {
    if unordered {
        current == latest
    } else {
        !is_outdated_version(current, latest)
    }
}

/// Whether `candidate` is an earlier release than the version the lockfile
/// pins for `tv`. The lockfile's version is opaque, so the backend says which
/// release is earlier: its list of releases, selected with the request's own
/// options as the candidate was, is in release order. False when `tv` did
/// not resolve from the lockfile, when the backend's versions have no order,
/// or when it does not list both.
async fn precedes_locked(
    config: &Arc<Config>,
    backend: &ABackend,
    tv: &ToolVersion,
    candidate: &str,
) -> bool {
    // Set wherever resolution took the lockfile's version, after expanding an
    // alias too, so no second lookup can miss what the first one found.
    if !tv.resolved_from_lockfile()
        || tv.version == candidate
        || backend.versions_are_unordered(&tv.request.version())
    {
        return false;
    }
    let Ok(versions) = backend
        .list_remote_versions_with_selection_options(config, &tv.request.options(), false)
        .await
    else {
        return false;
    };
    let position = |version: &str| versions.iter().position(|v| v == version);
    matches!(
        (position(candidate), position(&tv.version)),
        (Some(candidate), Some(locked)) if candidate < locked
    )
}

/// Checks whether the current version is older than a backend-selected candidate.
/// Uses SemVer precedence when possible, then the general version comparison;
/// versions that cannot be ordered are considered outdated when they differ.
pub fn is_outdated_version(current: &str, latest: &str) -> bool {
    if build_metadata_is_older(current, latest) {
        return true;
    }
    if let Some(ordering) = semver_precedence_cmp(current, latest) {
        return ordering == Ordering::Less;
    }
    if let (Some(c), Some(l)) = (Version::new(current), Version::new(latest)) {
        c.lt(&l)
    } else if let (Some(c), Some(l)) = (numeric_components(current), numeric_components(latest)) {
        c < l
    } else {
        current != latest
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn published_at_treats_a_lower_version_as_an_update() {
        // Ordered by version, 2.0.0 is current; ordered by publication, 1.9.1 is newer.
        assert!(is_up_to_date(false, "2.0.0", "1.9.1"));
        assert!(!is_up_to_date(true, "2.0.0", "1.9.1"));
        assert!(is_up_to_date(true, "1.9.1", "1.9.1"));
    }

    use pretty_assertions::assert_eq;
    use std::sync::Arc;
    use test_log::test;

    use super::{
        OutdatedInfo, bumped_request_version, check_semver_bump, cli_config_bump,
        is_declared_as_loaded, is_outdated_version, is_up_to_date, prefixed_latest_query,
        request_names_a_version,
    };
    use crate::args::{BackendArg, BackendResolution};
    use crate::config::config_file::{ConfigFile, mise_toml::MiseToml};
    use crate::config::{Config, remote_include};
    use crate::toolset::{ToolRequest, ToolSource, ToolVersion, ToolVersionOptions, install_state};

    /// Whether a config that was `before` with `include` as its fragment still declares `dummy`
    /// the same way after it was changed to `after`, with `include_after` as the fragment.
    async fn unchanged(before: &str, include: &str, after: &str, include_after: &str) -> bool {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mise.toml");
        let fragment = dir.path().join("shared.toml");
        let write = |body: &str, shared: &str| {
            std::fs::write(&path, format!("include = [{fragment:?}]\n[tools]\n{body}")).unwrap();
            std::fs::write(&fragment, shared).unwrap();
        };
        let ba = BackendArg::from("dummy");
        write(before, include);
        let cf: Arc<dyn ConfigFile> = Arc::new(MiseToml::from_file(&path).unwrap());
        let loaded = remote_include::apply(cf, None).await.unwrap();
        let loaded = loaded.tool_declaration(&ba);
        assert!(loaded.is_some());
        write(after, include_after);
        let latest: Arc<dyn ConfigFile> = Arc::new(MiseToml::from_file(&path).unwrap());
        is_declared_as_loaded(&latest, &ba, loaded.as_ref())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_bump_notices_every_change_of_the_declaration() {
        let _config = Config::get().await.unwrap();
        let one = "dummy = '1.0.0'";
        assert!(unchanged(one, "", "dummy = '1.0.0'\ntiny = '1'", "").await);
        assert!(!unchanged(one, "", "dummy = ['1.0.0', '1.1.0']", "").await);
        assert!(!unchanged(one, "", "dummy = { version = '1.0.0', os = ['linux'] }", "").await);
        assert!(!unchanged(one, "", "dummy = '1.1.0'", "").await);
        assert!(!unchanged(one, "", "", "").await);
    }

    #[tokio::test]
    async fn a_bump_takes_an_absent_tool_from_an_include_only_if_it_was_there() {
        let _config = Config::get().await.unwrap();
        let one = "[tools]\ndummy = '1.0.0'";
        let env = "[env]\nFOO = '1'";
        assert!(unchanged("", one, "", one).await);
        assert!(!unchanged("", one, "", "[tools]\ndummy = '1.1.0'").await);
        assert!(!unchanged("", one, "", env).await);
        // removed from the file itself
        assert!(!unchanged("dummy = '1.0.0'", env, "", env).await);
        assert!(!unchanged("dummy = '1.1.0'", one, "", one).await);
    }

    #[test]
    fn test_cli_config_bump_keeps_vendor_prefix_once() {
        let bump = cli_config_bump;
        assert_eq!(bump("temurin-26", "temurin-27"), Some("temurin-27".into()));
        assert_eq!(
            bump("temurin-26", "temurin-27.0.1+0"),
            Some("temurin-27".into())
        );
        assert_eq!(bump("temurin-26", "27"), Some("temurin-27".into()));
        assert_eq!(bump("26", "27"), Some("27".into()));
        assert_eq!(bump("temurin-26", "temurin-26.0.1"), None);
        assert_eq!(bump("1", "v2.0.0"), Some("2".into()));
        assert_eq!(bump("temurin-26", "zulu-26"), Some("zulu-26".into()));
        assert_eq!(bump("26", "zulu-26"), Some("zulu-26".into()));
        // Channels keep their name and a `prefix:` wrapper is not doubled.
        assert_eq!(bump("latest", "temurin-27"), None);
        assert_eq!(bump("temurin", "27"), None);
        assert_eq!(bump("temurin", "temurin-27"), None);
        assert_eq!(bump("prefix:26", "zulu-26"), Some("zulu-26".into()));
        assert_eq!(bump("prefix:26", "27"), Some("27".into()));
        assert_eq!(bump("prefix:26", "26.0.1"), None);
    }

    /// Guards against offering a downgrade when installed versions and backend
    /// candidates use different prefixes, while retaining non-SemVer comparisons.
    #[test]
    fn test_is_up_to_date_compares_unordered_versions_for_equality() {
        // digests sort as versions, so ordering alone misses a change that
        // lands below the installed one
        assert!(is_up_to_date(false, "9999999999999999", "1234567890123456"));
        assert!(!is_up_to_date(true, "9999999999999999", "1234567890123456"));
        assert!(!is_up_to_date(true, "ffffffffffffffff", "547cf8fe234025d6"));
        assert!(is_up_to_date(true, "547cf8fe234025d6", "547cf8fe234025d6"));
        // ordered versions keep their ordering
        assert!(is_up_to_date(false, "1.2.3", "1.2.3"));
        assert!(!is_up_to_date(false, "1.2.3", "1.2.4"));
    }

    #[test]
    fn test_is_outdated_version() {
        assert_eq!(is_outdated_version("2026.08.19", "2026.10.21"), true);
        assert_eq!(is_outdated_version("2026.10.21", "2026.08.19"), false);
        assert_eq!(is_outdated_version("3.7b", "3.7c"), true);
        assert_eq!(is_outdated_version("3.7c", "3.7b"), false);
        assert_eq!(is_outdated_version("1.10.0", "1.12.0"), true);
        assert_eq!(is_outdated_version("1.12.0", "1.10.0"), false);

        assert_eq!(is_outdated_version("v2.1.280", "2.1.278"), false);
        assert_eq!(is_outdated_version("v0.156.0", "0.155.1"), false);
        assert_eq!(is_outdated_version("2.1.278", "V2.1.280"), true);
        assert_eq!(is_outdated_version("V1.2.3", "v1.2.3"), false);
        assert_eq!(is_outdated_version("v1.2.3-rc.1", "1.2.3"), true);
        assert_eq!(is_outdated_version("1.2.3", "v1.2.3-rc.1"), false);
        assert_eq!(is_outdated_version("v1.2.3+one", "1.2.3+two"), false);

        assert_eq!(
            is_outdated_version("1.10.0-SNAPSHOT", "1.12.0-SNAPSHOT"),
            true
        );
        assert_eq!(
            is_outdated_version("1.12.0-SNAPSHOT", "1.10.0-SNAPSHOT"),
            false
        );

        assert_eq!(
            is_outdated_version("temurin-17.0.0", "temurin-17.0.1"),
            true
        );
        assert_eq!(
            is_outdated_version("temurin-17.0.1", "temurin-17.0.0"),
            false
        );
    }

    #[test]
    fn test_check_semver_bump() {
        std::assert_eq!(check_semver_bump("20", "20.0.0"), None);
        std::assert_eq!(check_semver_bump("20.0", "20.0.0"), None);
        std::assert_eq!(check_semver_bump("20.0.0", "20.0.0"), None);
        std::assert_eq!(check_semver_bump("20", "21.0.0"), Some("21".to_string()));
        std::assert_eq!(
            check_semver_bump("20.0", "20.1.0"),
            Some("20.1".to_string())
        );
        std::assert_eq!(
            check_semver_bump("20.0.0", "20.0.1"),
            Some("20.0.1".to_string())
        );
        std::assert_eq!(
            check_semver_bump("20.0.1", "20.1"),
            Some("20.1".to_string())
        );
        std::assert_eq!(
            check_semver_bump("2024-09-16", "2024-10-21"),
            Some("2024-10-21".to_string())
        );
        std::assert_eq!(
            check_semver_bump("20.0a1", "20.0a2"),
            Some("20.0a2".to_string())
        );
        std::assert_eq!(check_semver_bump("v20", "v20.0.0"), None);
        std::assert_eq!(check_semver_bump("v20.0", "v20.0.0"), None);
        std::assert_eq!(check_semver_bump("v20.0.0", "v20.0.0"), None);
        std::assert_eq!(check_semver_bump("v20", "v21.0.0"), Some("v21".to_string()));
        std::assert_eq!(
            check_semver_bump("v20.0.0", "v20.0.1"),
            Some("v20.0.1".to_string())
        );
        std::assert_eq!(
            check_semver_bump("latest", "20.0.0"),
            Some("latest".to_string())
        );
        // Channel names like "nightly", "stable", "beta" should be preserved
        std::assert_eq!(
            check_semver_bump("nightly", "0.10.0"),
            Some("nightly".to_string())
        );
        std::assert_eq!(
            check_semver_bump("stable", "0.10.0"),
            Some("stable".to_string())
        );
        // Build metadata is part of the tag for k3s (`v1.37.0+k3s1`) and Java
        // (`temurin-17.0.7+7`), so a bump has to keep it. Without it the pin
        // named a release that does not exist.
        std::assert_eq!(
            check_semver_bump("1.36.4+k3s1", "1.37.0+k3s1"),
            Some("1.37.0+k3s1".to_string())
        );
        std::assert_eq!(check_semver_bump("1.36.4+k3s1", "1.36.4+k3s1"), None);
        std::assert_eq!(
            check_semver_bump("17.0.7+7", "17.0.8+7"),
            Some("17.0.8+7".to_string())
        );
        // A coarser pin stays coarse -- the metadata only rides along when the
        // old pin was specific enough to have had it.
        std::assert_eq!(
            check_semver_bump("1.36", "1.37.0+k3s1"),
            Some("1.37".to_string())
        );
        std::assert_eq!(
            check_semver_bump("beta", "1.0.0-beta.1"),
            Some("beta".to_string())
        );
    }

    #[test]
    fn test_bumped_request_version() {
        // A vendor-only request has no range to leave, even when the latest
        // lookup returned another vendor's release.
        assert_eq!(bumped_request_version("temurin", "27.0.0", || false), None);
        assert_eq!(bumped_request_version("temurin", "27.0.0", || true), None);
        // Requests that name a version still bump.
        assert_eq!(
            bumped_request_version("20", "27.0.0", || false),
            Some("27".to_string())
        );
        assert_eq!(
            bumped_request_version("27.0.0+35", "27.0.1+9", || true),
            Some("27.0.1+9".to_string())
        );
        assert_eq!(bumped_request_version("27", "27.0.0", || false), None);
    }

    #[test]
    fn test_request_names_a_version() {
        assert!(request_names_a_version("27"));
        assert!(request_names_a_version("27.0.0+35"));
        assert!(request_names_a_version("nightly-2026-09-15"));
        assert!(!request_names_a_version("temurin"));
        assert!(!request_names_a_version("latest"));
        assert!(!request_names_a_version("lts"));
    }

    #[test]
    fn test_prefixed_latest_query() {
        assert_eq!(
            prefixed_latest_query("temurin-", "17.0.7+7"),
            Some("temurin-17".to_string())
        );
        assert_eq!(
            prefixed_latest_query("temurin-", "17-ea"),
            Some("temurin-17".to_string())
        );
        assert_eq!(
            prefixed_latest_query("corretto-", "2024-09-16"),
            Some("corretto-2024".to_string())
        );
        assert_eq!(prefixed_latest_query("prefix:1.", "24"), None);
        assert_eq!(prefixed_latest_query("v", "3.13.1"), None);
        assert_eq!(prefixed_latest_query("V", "3.13.1"), None);
        assert_eq!(prefixed_latest_query("", "17.0.7"), None);
        assert_eq!(prefixed_latest_query("temurin-", ""), None);
    }

    #[test]
    fn test_v_prefix_bump_preserves_bare_latest_version() {
        let prefix = "v";
        let old = "v3.12.0";
        let latest = "3.13.1";

        let old = old.strip_prefix(prefix).unwrap_or(old);
        let new = latest.strip_prefix(prefix).unwrap_or(latest);
        let bumped = check_semver_bump(old, new).unwrap();

        assert_eq!(bumped, "3.13.1");
        assert_eq!(format!("{prefix}{bumped}"), "v3.13.1");
    }

    #[tokio::test]
    async fn current_version_uses_installed_version_matching_request() {
        let config = Config::get().await.unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let short = "summary-current-test";
        let mut backend = BackendArg::new_raw(
            short.into(),
            Some(format!("asdf:{short}")),
            short.into(),
            Some(ToolVersionOptions::default()),
            BackendResolution::new(true),
        );
        backend.set_installs_path(temp_dir.path().join("installs").join(short));
        let install_path = backend.installs_path().join("1.25.9");
        std::fs::create_dir_all(&install_path).unwrap();
        install_state::add_tool_version(&backend, &install_path, "1.25.9");

        let request = ToolRequest::new(Arc::new(backend), "1.25", ToolSource::Argument).unwrap();
        let tv = ToolVersion::new(request, "1.25.10".into());
        let info = OutdatedInfo::new(&config, tv, "1.25.10".into()).unwrap();

        assert_eq!(info.current.as_deref(), Some("1.25.9"));
    }

    #[tokio::test]
    async fn current_version_uses_installed_version_matching_prefix_request() {
        let config = Config::get().await.unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let short = "summary-current-prefix-test";
        let mut backend = BackendArg::new_raw(
            short.into(),
            Some(format!("asdf:{short}")),
            short.into(),
            Some(ToolVersionOptions::default()),
            BackendResolution::new(true),
        );
        backend.set_installs_path(temp_dir.path().join("installs").join(short));
        let install_path = backend.installs_path().join("1.25.9");
        std::fs::create_dir_all(&install_path).unwrap();
        install_state::add_tool_version(&backend, &install_path, "1.25.9");

        let request =
            ToolRequest::new(Arc::new(backend), "prefix:1.25", ToolSource::Argument).unwrap();
        let tv = ToolVersion::new(request, "1.25.10".into());
        let info = OutdatedInfo::new(&config, tv, "1.25.10".into()).unwrap();

        assert_eq!(info.current.as_deref(), Some("1.25.9"));
    }

    #[tokio::test]
    async fn current_version_ignores_stale_install_state_matches() {
        let config = Config::get().await.unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let short = "summary-current-stale-test";
        let mut backend = BackendArg::new_raw(
            short.into(),
            Some(format!("asdf:{short}")),
            short.into(),
            Some(ToolVersionOptions::default()),
            BackendResolution::new(true),
        );
        backend.set_installs_path(temp_dir.path().join("installs").join(short));
        let install_path = backend.installs_path().join("1.25.9");
        install_state::add_tool_version(&backend, &install_path, "1.25.9");

        let request = ToolRequest::new(Arc::new(backend), "1.25", ToolSource::Argument).unwrap();
        let tv = ToolVersion::new(request, "1.25.10".into());
        let info = OutdatedInfo::new(&config, tv, "1.25.10".into()).unwrap();

        assert_eq!(info.current, None);
    }

    #[tokio::test]
    async fn current_version_falls_back_to_installed_when_latest_not_installed() {
        let config = Config::get().await.unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let short = "summary-current-latest-test";
        let mut backend = BackendArg::new_raw(
            short.into(),
            Some(format!("asdf:{short}")),
            short.into(),
            Some(ToolVersionOptions::default()),
            BackendResolution::new(true),
        );
        backend.set_installs_path(temp_dir.path().join("installs").join(short));
        let install_path = backend.installs_path().join("1.25.9");
        std::fs::create_dir_all(&install_path).unwrap();
        install_state::add_tool_version(&backend, &install_path, "1.25.9");

        let request = ToolRequest::new(Arc::new(backend), "latest", ToolSource::Argument).unwrap();
        let tv = ToolVersion::new(request, "1.25.10".into());
        let info = OutdatedInfo::new(&config, tv, "1.25.10".into()).unwrap();

        assert_eq!(info.current.as_deref(), Some("1.25.9"));
    }

    #[tokio::test]
    async fn current_version_reports_installed_resolved_latest() {
        let config = Config::get().await.unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let short = "summary-current-resolved-latest-test";
        let mut backend = BackendArg::new_raw(
            short.into(),
            Some(format!("asdf:{short}")),
            short.into(),
            Some(ToolVersionOptions::default()),
            BackendResolution::new(true),
        );
        backend.set_installs_path(temp_dir.path().join("installs").join(short));
        let install_path = backend.installs_path().join("1.25.10");
        std::fs::create_dir_all(&install_path).unwrap();
        install_state::add_tool_version(&backend, &install_path, "1.25.10");

        let request = ToolRequest::new(Arc::new(backend), "latest", ToolSource::Argument).unwrap();
        let tv = ToolVersion::new(request, "1.25.10".into());
        let info = OutdatedInfo::new(&config, tv, "1.25.10".into()).unwrap();

        assert_eq!(info.current.as_deref(), Some("1.25.10"));
    }

    /// Build an `OutdatedInfo` the way the tests above do, for the cases that
    /// only care about how it is rendered.
    async fn outdated_info_for(short: &str) -> OutdatedInfo {
        let config = Config::get().await.unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let mut backend = BackendArg::new_raw(
            short.into(),
            Some(format!("asdf:{short}")),
            short.into(),
            Some(ToolVersionOptions::default()),
            BackendResolution::new(true),
        );
        backend.set_installs_path(temp_dir.path().join("installs").join(short));
        let request = ToolRequest::new(Arc::new(backend), "1.25", ToolSource::Argument).unwrap();
        let tv = ToolVersion::new(request, "1.25.10".into());
        OutdatedInfo::new(&config, tv, "1.25.10".into()).unwrap()
    }

    /// Most backends publish no release URL, and those entries must not gain a
    /// `"release_url": null`. A consumer should be able to ask whether the key
    /// is there rather than whether its value happens to be null.
    #[tokio::test]
    async fn a_missing_release_url_leaves_the_key_out_of_the_json() {
        let info = outdated_info_for("release-url-absent-test").await;

        let json = serde_json::to_string(&info).unwrap();

        assert!(
            !json.contains("release_url"),
            "a tool with no release URL still carried the key: {json}"
        );
    }

    #[tokio::test]
    async fn a_release_url_is_reported_in_the_json() {
        let mut info = outdated_info_for("release-url-present-test").await;
        info.release_url = Some("https://example.invalid/releases/tag/v1.25.10".to_string());

        let json = serde_json::to_string(&info).unwrap();

        assert!(
            json.contains(r#""release_url":"https://example.invalid/releases/tag/v1.25.10""#),
            "the release URL did not reach the json: {json}"
        );
    }

    /// The table is the thing people read at a glance, and a release URL is long
    /// enough to wreck it. `#[tabled(skip)]` keeps it out; this is what notices
    /// if that attribute is dropped.
    #[tokio::test]
    async fn a_release_url_stays_out_of_the_table() {
        let mut info = outdated_info_for("release-url-table-test").await;
        info.release_url = Some("https://example.invalid/releases/tag/v1.25.10".to_string());

        let rendered = tabled::Table::new(vec![info]).to_string();

        assert!(
            !rendered.contains("example.invalid"),
            "the release URL leaked into the table: {rendered}"
        );
        assert!(
            !rendered.contains("release_url"),
            "the table grew a release_url column: {rendered}"
        );
    }
}
