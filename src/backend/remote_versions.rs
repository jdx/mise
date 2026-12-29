//! Remote version listing helpers: listing failures, version ranges, the
//! mise-versions host and its versions index, and offline cache reads.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use jiff::Timestamp;

use super::{
    Backend, VersionCacheManager, packslip, version_info::VersionInfo,
    version_info::strict_metadata, version_match::filter_cached_prereleases,
};
use crate::args::BackendArg;
use crate::config::{Config, Settings, SettingsExt};
use crate::hash;
use crate::install_before::release_age_list_window_for_cutoff;
use crate::registry::{REGISTRY, RegistryTool};
use crate::toolset::{ToolOptionSource, ToolVersionOptions};
use crate::versions_index::{self, IndexPick, IndexTool};
use jdx_err::{Result, bail};
use std::sync::LazyLock as Lazy;

use super::options::VersionOrder;

/// Why a backend's remote version listing failed.
///
/// Backends that degrade a failed fetch into an empty list (so a flaky network
/// doesn't hard-fail every command) record the cause here. `no versions found`
/// errors then cite the real reason instead of blaming whatever filter happened
/// to be applied to the empty list.
///
/// Keyed by `BackendArg::full()`, the same key `get_remote_version_cache` uses,
/// so two backends that share a short name but differ in backend or in
/// listing-relevant tool options (`foo` vs `foo[api_url=...]`) can't inherit
/// each other's failures.
///
/// An entry is never removed: it makes `list_remote_versions_with_refresh`
/// stop fetching for that key, so no later fetch can succeed and contradict it.
/// That is only sound while every recorder returns an empty list alongside the
/// record — a backend that recorded a failure but still returned some versions
/// would suppress its own later listings.
static VERSION_LISTING_FAILURES: Lazy<std::sync::Mutex<HashMap<String, String>>> =
    Lazy::new(Default::default);

/// Remember that listing remote versions for `ba` failed.
pub fn record_version_listing_failure(ba: &BackendArg, err: &jdx_err::Report) {
    VERSION_LISTING_FAILURES
        .lock()
        .unwrap()
        .insert(ba.full(), format!("{err:#}"));
}

/// The cause of the failed remote version listing for `ba`, if one was recorded.
pub fn version_listing_failure(ba: &BackendArg) -> Option<String> {
    VERSION_LISTING_FAILURES
        .lock()
        .unwrap()
        .get(&ba.full())
        .cloned()
}

/// The remote versions of a registry tool whose backends serve different
/// version ranges, each version taken from the backend that serves it, in the
/// tool's version order. With a `prefix`, only the backends whose range it
/// reaches are listed.
///
/// `None` when one backend serves every version: a tool with a single
/// backend, or a backend chosen other than
/// by the registry (an explicit backend, a `MISE_BACKENDS_*` override, an
/// alias, a custom plugin or a lockfile entry). Also `None` with
/// `--strict-metadata`, which builds the list mise-versions publishes for the
/// tool: clients read that list as the preferred backend's own (packslip takes
/// it as the releases that carry a packslip), so it must not hold other ranges.
pub async fn list_remote_versions_across_ranges(
    config: &Arc<Config>,
    ba: &BackendArg,
    prefix: Option<&str>,
) -> Result<Option<Vec<VersionInfo>>> {
    if ba.has_explicit_backend() || ba.has_env_backend_override() || strict_metadata() {
        return Ok(None);
    }
    let Some(tool) = ba.registry_tool() else {
        return Ok(None);
    };
    let Some(owners) = tool.version_range_owners() else {
        return Ok(None);
    };
    // An alias, a custom plugin or a lock picks the backend instead, and
    // installs only from it.
    if ba.full_without_opts() != owners[0].full {
        return Ok(None);
    }
    let owners = match prefix {
        Some(prefix) => tool.version_range_owners_for(owners, prefix),
        None => owners,
    };
    // Even a prefix inside one range goes through here: its backend may list
    // versions that match the prefix as a string but install from another.
    if owners.is_empty() {
        return Ok(None);
    }
    let mut versions = vec![];
    for owner in owners {
        // A version inside the entry's range selects its options when the
        // backend is listed more than once.
        let hint = owner.min_version.or(owner.max_version.map(|_| "0.0.0"));
        let mut owner_ba = BackendArg::new(ba.short.clone(), Some(owner.full.to_string()))
            .for_registry_version(hint);
        // Keep options given inline, such as `hk[prerelease=true]`.
        owner_ba.set_opts(ba.explicit_opts().cloned());
        let backend = owner_ba.backend()?;
        if let Some(plugin) = backend.plugin() {
            let mpr = crate::ui::multi_progress_report::MultiProgressReport::get();
            plugin.ensure_installed(config, &mpr, false, false).await?;
        }
        let listed = backend.list_remote_versions_with_info(config).await?;
        if let Some(cause) = version_listing_failure(&owner_ba) {
            bail!("unable to fetch versions for {}: {cause}", ba.short);
        }
        // Another backend may list versions outside its range, which would
        // route elsewhere when installed.
        versions.extend(listed.into_iter().filter(|v| {
            tool.version_owner(&v.version)
                .is_some_and(|serving| std::ptr::eq(serving, owner))
        }));
    }
    Ok(Some(
        tool.version_order
            .order_by(versions, |v| v.version.as_str()),
    ))
}

pub(crate) fn backend_arg_is_preferred_registry_backend(ba: &BackendArg) -> bool {
    let full = ba.full_without_opts();
    REGISTRY
        .get(ba.short.as_str())
        .is_some_and(|rt| rt.backends.first().is_some_and(|b| b.full == full))
}

/// A backend as the registry spells it, so an explicit backend arg can be
/// matched with the registry tool that prefers it: a packslip project with its
/// forge host (`jdx/fnox` is `github.com/jdx/fnox`), an aqua alias as the
/// package it stands for, and a forge repository without case, which the forge
/// ignores too.
fn registry_backend_key(full: &str) -> String {
    match full.split_once(':') {
        Some(("packslip", project)) => packslip::project_name(project)
            .map(|project| format!("packslip:{project}"))
            .unwrap_or_else(|_| full.to_string()),
        Some(("aqua", id)) => format!(
            "aqua:{}",
            crate::aqua::standard_registry::canonical_package_id(id)
        ),
        Some(("github" | "gitlab" | "forgejo", _)) => full.to_ascii_lowercase(),
        _ => full.to_string(),
    }
}

/// The registry tool whose mise-versions list is `ba`'s remote version list.
///
/// A registry tool reads the list published under its own short name, when it
/// is on its preferred backend. A backend arg with no registry entry of its
/// own, like `aqua:jqlang/jq`, reads the list of the tool whose preferred
/// backend it names, since that list is generated from the same listing.
/// Not when several tools prefer that backend, which leaves no one list to
/// pick, and not when the registry sets options on it: the arg does not
/// inherit them, so a list generated with them (a `version_prefix`, a direct
/// `url` that keeps asset-less releases) need not describe the arg's own.
/// Nor for an aqua package while a custom aqua registry, searched before the
/// official one the list was generated from, may define it differently.
/// `registry_options_shape_listing = false` is for a caller whose use of the
/// list no registry option changes.
pub(crate) fn versions_host_tool(
    ba: &BackendArg,
    registry_options_shape_listing: bool,
) -> Option<&'static str> {
    if let Some(rt) = REGISTRY.get(ba.short.as_str()) {
        return backend_arg_is_preferred_registry_backend(ba).then_some(rt.short);
    }
    static PREFERRED_BY: Lazy<HashMap<String, Vec<&'static RegistryTool>>> = Lazy::new(|| {
        let mut map: HashMap<String, Vec<&'static RegistryTool>> = HashMap::new();
        // An alias is stored as a copy of its tool: index each tool once.
        for (_, rt) in REGISTRY.iter().filter(|(name, rt)| *name == rt.short) {
            if let Some(backend) = rt.backends.first() {
                map.entry(registry_backend_key(backend.full))
                    .or_default()
                    .push(rt);
            }
        }
        map
    });
    let full = ba.full_without_opts();
    if full.starts_with("aqua:")
        && !crate::aqua::aqua_registry_wrapper::searches_only_official_registries(&Settings::get())
    {
        return None;
    }
    let [rt] = PREFERRED_BY.get(&registry_backend_key(&full))?.as_slice() else {
        return None;
    };
    let options = rt.backends.first().map_or(&[][..], |b| b.options);
    (!registry_options_shape_listing || options.is_empty()).then_some(rt.short)
}

/// The tag in a release page URL, `<repo_web_url>/releases/tag/<tag>`, as the
/// version listings of the aqua and github backends write it. The repository
/// must match, ignoring case. The tag is taken as written: listings put it in
/// unencoded, slashes included (`kustomize/v5.8.1`).
pub(crate) fn release_tag_from_url(url: &str, repo_web_url: &str) -> Option<String> {
    let prefix = format!("{}/releases/tag/", repo_web_url.trim_end_matches('/'));
    let head = url.get(..prefix.len())?;
    let tag = &url[prefix.len()..];
    (head.eq_ignore_ascii_case(&prefix) && !tag.is_empty()).then(|| tag.to_string())
}

/// The tag in a release asset's download URL,
/// `<repo_web_url>/releases/download/<tag>/<asset>`, as GitHub serves it and
/// lockfiles record it. The repository must match, ignoring case; the tag may
/// hold slashes or be percent-encoded.
pub(crate) fn release_tag_from_download_url(url: &str, repo_web_url: &str) -> Option<String> {
    let prefix = format!("{}/releases/download/", repo_web_url.trim_end_matches('/'));
    let head = url.get(..prefix.len())?;
    if !head.eq_ignore_ascii_case(&prefix) {
        return None;
    }
    let (tag, asset) = url[prefix.len()..].rsplit_once('/')?;
    if tag.is_empty() || asset.is_empty() {
        return None;
    }
    urlencoding::decode(tag).ok().map(|tag| tag.into_owned())
}

const VERSIONS_HOST_LOCAL_OPT_SOURCES: &[ToolOptionSource] = &[
    ToolOptionSource::InstallManifest,
    ToolOptionSource::BackendAlias,
    ToolOptionSource::Config,
    ToolOptionSource::InlineBackendArg,
];

pub(super) fn has_local_version_listing_option_override(
    resolved_opts: &crate::toolset::ResolvedToolOptions,
    version_listing_opt_keys: &[&str],
) -> bool {
    resolved_opts
        .has_any_key_from_sources(version_listing_opt_keys, VERSIONS_HOST_LOCAL_OPT_SOURCES)
}

/// Digest of the listing-relevant tool options, used to partition the remote-version cache.
///
/// The cached list is *shaped* by these options — `version_prefix` decides which tags survive
/// and how they are spelled, `api_url` decides which host answered — so two different sets of
/// values must not share a cache entry. Collected into a `BTreeMap` so the digest depends on
/// the values rather than on the order the options were inserted, the same way asdf's
/// `version_listing_cache_context` does.
///
/// `get_string` rather than `get`: the latter yields `None` for any non-string TOML scalar,
/// which would quietly collapse two distinct values into one key.
pub(super) fn listing_option_digest(
    opts: &ToolVersionOptions,
    version_listing_opt_keys: &[&str],
) -> String {
    let values: BTreeMap<&str, String> = version_listing_opt_keys
        .iter()
        .filter_map(|key| {
            // A table such as `headers` has no scalar form but still shapes the list, and its
            // values can be credentials, so only the digest of it is kept. An array, such as
            // packslip's `workflow` list, shapes the list the same way.
            opts.get_string(key)
                .or_else(|| {
                    opts.opts
                        .get(*key)
                        .filter(|value| value.is_table() || value.is_array())
                        .map(ToString::to_string)
                })
                .map(|value| (*key, value))
        })
        .collect();
    hash::hash_to_str(&values)
}

/// Resolve `query` from the versions index, so resolving many tools takes
/// one request instead of one version list each. `None` means resolve from
/// the full list as before: the index cannot prove its answer, or the full
/// list would not come from the versions host, or it costs no request.
///
/// Selection is the full-list path's own: the same prerelease and
/// release-date filters and the same `fuzzy_match_filter`, run over the
/// index's subset of the list. See [`versions_index`] for when the index
/// is fetched.
pub(crate) async fn resolve_from_versions_index<B: Backend + ?Sized>(
    backend: &B,
    config: &Arc<Config>,
    query: &str,
    pick: IndexPick,
    selection_opts: &ToolVersionOptions,
    before_date: Option<Timestamp>,
    refresh: bool,
) -> Option<String> {
    let tool = match versions_index_tool(backend, config, query, selection_opts, refresh).await {
        Ok(tool) => tool,
        Err(reason) => {
            trace!(
                "versions index: not used for {}@{query}: {reason}",
                backend.id()
            );
            return None;
        }
    };
    // The index stands in for this tool's own list, so it is kept as long.
    let window = before_date.and_then(release_age_list_window_for_cutoff);
    let index = versions_index::get(&tool, refresh, window).await?;
    let Some(entry) = index.tool(&tool) else {
        trace!("versions index: {tool} is not listed");
        return None;
    };
    let mut version =
        resolve_in_versions_index(backend, entry, query, pick, selection_opts, before_date);
    // The index holds listed dates. When its answer turns out to have been
    // published after the cutoff, the full list says what comes before it.
    if let (Some(before), Some(picked)) = (before_date, &version)
        && backend.max_publish_delay().is_some()
        && (picked != query || query == "latest")
        && let Some(info) = entry.version_infos().iter().find(|v| &v.version == picked)
        && backend
            .published_after_cutoff(config, info, before, true)
            .await
    {
        version = None;
    }
    match &version {
        Some(version) => trace!("versions index: {tool}@{query} is {version}"),
        None => trace!("versions index: {tool}@{query} needs the full list"),
    }
    version
}

/// The versions-host name of this backend's list, when the versions index
/// may stand in for it in resolving `query`. The gates are the full-list
/// path's for reading the versions host, plus the index's own: source
/// order, a matcher the index's coverage applies to, and no list that is
/// already available without a request.
async fn versions_index_tool<B: Backend + ?Sized>(
    backend: &B,
    config: &Arc<Config>,
    query: &str,
    selection_opts: &ToolVersionOptions,
    refresh: bool,
) -> Result<String, &'static str> {
    let settings = Settings::get();
    if !settings.use_versions_host || settings.offline() || settings.prefer_offline() {
        return Err("the versions host is off");
    }
    // The index holds the newest releases and answers from its own subset, and
    // a hit is not checked against the registry's `min_version`/`max_version`
    // for the backend. Only the filtered full list says what the backend may
    // serve.
    let ba = backend.ba();
    if !ba.has_env_backend_override()
        && ba
            .registry_tool()
            .is_some_and(|tool| tool.has_version_bounds())
    {
        return Err("the registry bounds its versions");
    }
    // Another order reorders matches, so "later in the list" stops meaning newer.
    if !matches!(
        backend.version_order(selection_opts),
        Ok(VersionOrder::Source)
    ) {
        return Err("it is not in source order");
    }
    if query != "latest" && !backend.fuzzy_match_stays_within_shared_matcher() {
        return Err("its matcher selects more than the shared one");
    }
    // The full list would be empty after a failure, and resolution fail with it.
    if version_listing_failure(ba).is_some() {
        return Err("listing its versions failed");
    }
    let unavailable = "the versions host does not serve its list";
    let resolved_opts = config
        .resolve_tool_opts_with_overrides(ba)
        .await
        .map_err(|_| unavailable)?;
    if has_local_version_listing_option_override(
        &resolved_opts,
        backend.remote_version_listing_tool_option_keys(),
    ) {
        return Err(unavailable);
    }
    let listing_opts = resolved_opts.effective();
    let tool = backend.versions_host_tool().map_err(|_| unavailable)?;
    if !matches!(
        backend
            .remote_version_cache_context_for(config, listing_opts, false)
            .await,
        Ok(None)
    ) {
        return Err(unavailable);
    }
    // A list that costs no request is the whole list: use it.
    if !refresh
        && backend
            .get_remote_version_cache()
            .lock()
            .await
            .has_fresh_value()
    {
        return Err("its full list is cached");
    }
    Ok(tool)
}

/// [`IndexTool::resolve`] over this backend's own selection from `entry`'s
/// subset, filtered as `list_versions_matching_with_selection_options`
/// filters the full list.
pub(crate) fn resolve_in_versions_index<B: Backend + ?Sized>(
    backend: &B,
    entry: &IndexTool,
    query: &str,
    pick: IndexPick,
    selection_opts: &ToolVersionOptions,
    before_date: Option<Timestamp>,
) -> Option<String> {
    let want_prereleases = backend.include_prereleases(selection_opts);
    let mut versions = filter_cached_prereleases(entry.version_infos(), want_prereleases);
    if let Some(before) = before_date {
        versions = VersionInfo::filter_by_date(versions, before);
    }
    let matches = backend.fuzzy_match_filter(
        versions.into_iter().map(|v| v.version).collect(),
        query,
        !want_prereleases,
    );
    entry.resolve(query, pick, &matches)
}

/// Apply the read-time `prerelease` filter to the cached remote-versions
/// superset. Backends cache the full list and stamp `VersionInfo.prerelease`
/// either from upstream metadata or, for metadata-free listing backends, mise's
/// legacy pre-release pattern. This helper drops pre-release entries when the
/// current tool opts don't opt in.
/// What a backend may report while offline: whatever the cache holds, and
/// otherwise nothing. Never the network, whatever the backend would rather
/// recheck.
pub(crate) fn cached_remote_versions_offline(
    ba: &BackendArg,
    cache: &VersionCacheManager,
) -> Vec<VersionInfo> {
    trace!(
        "Skipping remote version listing for {} due to offline mode",
        ba.to_string()
    );
    match cache.get_cached() {
        Ok(versions) => versions,
        Err(err) => {
            debug!(
                "No cached remote versions available for {} while offline: {:#}",
                ba.to_string(),
                err
            );
            vec![]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::BackendArg;
    use crate::backend::lookup::get;

    #[test]
    fn test_release_tag_from_url_reads_the_listed_tag() {
        let repo = "https://github.com/kubernetes-sigs/kustomize";
        assert_eq!(
            release_tag_from_url(
                "https://github.com/kubernetes-sigs/kustomize/releases/tag/kustomize/v5.8.1",
                repo
            )
            .as_deref(),
            Some("kustomize/v5.8.1")
        );
        // A transferred repository changes case; the tag is the same release.
        assert_eq!(
            release_tag_from_url(
                "https://github.com/mobile-dev-inc/Maestro/releases/tag/cli-2.6.0",
                "https://github.com/mobile-dev-inc/maestro"
            )
            .as_deref(),
            Some("cli-2.6.0")
        );
        // Another repository's release, or not a release page, names no tag here.
        for url in [
            "https://github.com/kubernetes-sigs/kustomize-other/releases/tag/v1",
            "https://github.com/someone/kustomize/releases/tag/v5.8.1",
            "https://github.com/kubernetes-sigs/kustomize/releases/tag/",
            "https://github.com/kubernetes-sigs/kustomize/releases/download/v1/a.tgz",
            "https://gitlab.com/kubernetes-sigs/kustomize/-/releases/v1",
        ] {
            assert_eq!(release_tag_from_url(url, repo), None, "{url}");
        }
    }

    #[test]
    fn test_remote_version_listing_opts_are_backend_specific() {
        use crate::toolset::{ResolvedToolOptions, ToolOptionSource, ToolVersionOptions};

        let mut install_only_opts = ToolVersionOptions::default();
        install_only_opts.opts.insert(
            "asset_pattern".to_string(),
            toml::Value::String("tool-{{version}}.tar.gz".into()),
        );
        let mut resolved = ResolvedToolOptions::default();
        resolved.apply_overrides(&install_only_opts, ToolOptionSource::Config);

        assert!(!has_local_version_listing_option_override(
            &resolved,
            &["api_url", "version_prefix"],
        ));

        let mut listing_opts = ToolVersionOptions::default();
        listing_opts.opts.insert(
            "api_url".to_string(),
            toml::Value::String("https://github.example.com/api/v3".into()),
        );
        resolved.apply_overrides(&listing_opts, ToolOptionSource::Config);

        assert!(has_local_version_listing_option_override(
            &resolved,
            &["api_url", "version_prefix"],
        ));
    }

    #[test]
    fn test_remote_version_listing_opts_ignore_registry_sources() {
        use crate::toolset::{ResolvedToolOptions, ToolOptionSource, ToolVersionOptions};

        let mut opts = ToolVersionOptions::default();
        opts.opts.insert(
            "version_prefix".to_string(),
            toml::Value::String("release-".into()),
        );
        let mut resolved = ResolvedToolOptions::default();
        resolved.apply_overrides(&opts, ToolOptionSource::Registry);

        assert!(!has_local_version_listing_option_override(
            &resolved,
            &["api_url", "version_prefix"],
        ));
    }

    #[test]
    fn test_remote_version_listing_opts_include_install_manifest_sources() {
        use crate::toolset::{ResolvedToolOptions, ToolOptionSource, ToolVersionOptions};

        let mut opts = ToolVersionOptions::default();
        opts.opts.insert(
            "version_prefix".to_string(),
            toml::Value::String("release-".into()),
        );
        let mut resolved = ResolvedToolOptions::default();
        resolved.apply_overrides(&opts, ToolOptionSource::InstallManifest);

        assert!(has_local_version_listing_option_override(
            &resolved,
            &["api_url", "version_prefix"],
        ));
    }

    /// The digest keys a cache, so it has to depend on the values and not on the order the
    /// options happened to be inserted in — `opts` is insertion-ordered.
    #[test]
    fn test_listing_option_digest_is_stable_and_order_independent() {
        use crate::toolset::ToolVersionOptions;

        let keys = &["api_url", "version_prefix"];
        let api_url = || toml::Value::String("https://github.example.com/api/v3".into());
        let prefix = || toml::Value::String("release-".into());

        let mut forward = ToolVersionOptions::default();
        forward.opts.insert("api_url".to_string(), api_url());
        forward.opts.insert("version_prefix".to_string(), prefix());

        let mut reverse = ToolVersionOptions::default();
        reverse.opts.insert("version_prefix".to_string(), prefix());
        reverse.opts.insert("api_url".to_string(), api_url());

        assert_eq!(
            listing_option_digest(&forward, keys),
            listing_option_digest(&reverse, keys),
        );
        assert_eq!(
            listing_option_digest(&forward, keys),
            listing_option_digest(&forward, keys),
        );
    }

    #[test]
    fn test_listing_option_digest_tracks_array_values() {
        use crate::toolset::ToolVersionOptions;

        let with = |names: &[&str]| {
            let mut opts = ToolVersionOptions::default();
            opts.opts.insert(
                "workflow".to_string(),
                toml::Value::Array(
                    names
                        .iter()
                        .map(|n| toml::Value::String(n.to_string()))
                        .collect(),
                ),
            );
            opts
        };
        let keys = &["workflow"];
        assert_ne!(
            listing_option_digest(&with(&["a.yml", "b.yml"]), keys),
            listing_option_digest(&with(&["a.yml"]), keys),
        );
        assert_ne!(
            listing_option_digest(&with(&["a.yml"]), keys),
            listing_option_digest(&ToolVersionOptions::default(), keys),
        );
    }

    /// Every distinction the version listing depends on has to reach the digest, and nothing
    /// else may: an install-time option that cannot change the list must not split the cache.
    #[test]
    fn test_listing_option_digest_tracks_declared_keys_only() {
        use crate::toolset::ToolVersionOptions;

        let keys = &["api_url", "version_prefix"];
        let empty = ToolVersionOptions::default();

        let mut prefix_a = ToolVersionOptions::default();
        prefix_a.opts.insert(
            "version_prefix".to_string(),
            toml::Value::String("a-".into()),
        );

        let mut prefix_b = ToolVersionOptions::default();
        prefix_b.opts.insert(
            "version_prefix".to_string(),
            toml::Value::String("b-".into()),
        );

        // The defect this guards: two prefixes that produce different listings sharing an entry.
        assert_ne!(
            listing_option_digest(&prefix_a, keys),
            listing_option_digest(&prefix_b, keys),
        );
        assert_ne!(
            listing_option_digest(&empty, keys),
            listing_option_digest(&prefix_a, keys),
        );

        let mut with_install_opt = prefix_a.clone();
        with_install_opt.opts.insert(
            "asset_pattern".to_string(),
            toml::Value::String("tool-{{version}}.tar.gz".into()),
        );
        assert_eq!(
            listing_option_digest(&prefix_a, keys),
            listing_option_digest(&with_install_opt, keys),
        );
    }

    #[test]
    fn test_only_the_preferred_registry_backend_may_use_the_versions_host() {
        // mise-versions publishes one list per short name, built from the preferred
        // backend. A `min_version` boundary routes older requests to a later backend
        // whose versions that list does not describe.
        let preferred = BackendArg::new(
            "hk".to_string(),
            Some("packslip:github.com/jdx/hk".to_string()),
        );
        let fallback = BackendArg::new("hk".to_string(), Some("aqua:jdx/hk".to_string()));

        assert!(backend_arg_is_preferred_registry_backend(&preferred));
        assert!(!backend_arg_is_preferred_registry_backend(&fallback));

        // Inline options still describe the preferred backend.
        let with_opts = BackendArg::new(
            "hk".to_string(),
            Some("packslip:github.com/jdx/hk[bin=hk]".to_string()),
        );
        assert!(backend_arg_is_preferred_registry_backend(&with_opts));
    }

    #[test]
    fn test_explicit_backend_arg_reads_the_list_of_the_registry_tool_preferring_it() {
        let tool = |arg: &str| versions_host_tool(&BackendArg::from(arg), true);

        assert_eq!(tool("jq"), Some("jq"));
        assert_eq!(tool("aqua:jqlang/jq"), Some("jq"));
        // An aqua alias names the package it stands for.
        assert_eq!(tool("aqua:stedolan/jq"), Some("jq"));
        // Inline options are local options, which callers check themselves.
        assert_eq!(tool("aqua:jqlang/jq[symlink_bins=true]"), Some("jq"));
        // A tool's aliases are copies of it, not other tools preferring its backend.
        assert_eq!(
            tool("aqua:google-antigravity/antigravity-cli"),
            Some("antigravity-cli")
        );
        // GitHub ignores the case of a repository.
        assert_eq!(tool("github:allure-framework/allure2"), Some("allure"));
        assert_eq!(tool("github:Allure-Framework/Allure2"), Some("allure"));

        // A later backend of an entry lists other versions than the published list.
        assert_eq!(tool("asdf:mise-plugins/asdf-jq"), None);
        assert_eq!(tool("github:jdx/fnox"), None);
        // crane and go-containerregistry both prefer this backend: no one list to pick.
        assert_eq!(tool("aqua:google/go-containerregistry"), None);
        // The list was generated with `version_prefix = "libsql-server-v"`, which an
        // explicit arg does not inherit.
        assert_eq!(tool("github:tursodatabase/libsql"), None);
        assert_eq!(tool("aqua:example/not-in-the-registry"), None);
    }

    /// No backend type is excluded from the versions host: a registry tool on
    /// the package-registry backends, which an allowlist once skipped, reads
    /// its published list like any other.
    #[test]
    fn test_every_backend_type_may_use_the_versions_host() {
        for tool in [
            "cowsay",       // npm
            "ansible-core", // pipx
            "tokei",        // cargo
            "bashly",       // gem
            "ginkgo",       // go
            "clang-format", // conda
            "danger-swift", // spm
        ] {
            let backend = get(&BackendArg::from(tool)).unwrap();
            assert_eq!(
                backend.versions_host_tool(),
                Ok(tool.to_string()),
                "{tool} on {}",
                backend.get_type()
            );
            assert_eq!(backend.versions_host_skip_reason(), None);
        }
    }

    /// A registry or channel that settings or the environment redirect lists
    /// other versions than the published list, so it makes a cache context,
    /// which keeps the versions host out of the way.
    #[tokio::test]
    async fn test_redirected_sources_make_a_cache_context() {
        use confique::Layer;
        let _settings = crate::test::SettingsGuard::lock();
        let config = Config::get().await.unwrap();

        // Conda's versions depend on the platform, which one shared list
        // cannot describe, so it always lists from its channel.
        let platform = rattler_conda_types::Subdir::current().unwrap();
        let conda = get(&BackendArg::from("clang-format")).unwrap();
        assert_eq!(
            conda.remote_version_cache_context(&config).await.unwrap(),
            Some(format!("conda-forge@{platform}"))
        );
        let mut partial = crate::config::settings::SettingsPartial::empty();
        partial.conda.channel = Some("bioconda".to_string());
        Settings::reset(Some(partial));
        assert_eq!(
            conda.remote_version_cache_context(&config).await.unwrap(),
            Some(format!("bioconda@{platform}"))
        );

        let pipx = get(&BackendArg::from("ansible-core")).unwrap();
        let mut partial = crate::config::settings::SettingsPartial::empty();
        partial.pypi.registry_url = Some("https://pypi.example.com/pypi/{}/json".to_string());
        Settings::reset(Some(partial));
        assert!(
            pipx.remote_version_cache_context(&config)
                .await
                .unwrap()
                .is_some()
        );
        Settings::reset(None);
        assert_eq!(
            pipx.remote_version_cache_context(&config).await.unwrap(),
            None
        );

        // The public npm registry is the default; no `.npmrc` here redirects it.
        let npm = get(&BackendArg::from("cowsay")).unwrap();
        assert_eq!(
            npm.remote_version_cache_context(&config).await.unwrap(),
            None
        );
    }

    #[test]
    fn test_explicit_packslip_arg_reads_the_catalog_of_the_registry_tool_preferring_it() {
        let tool = |arg: &str, shape: bool| versions_host_tool(&BackendArg::from(arg), shape);

        // The registry spells the project with its forge host; the arg need not.
        assert_eq!(tool("packslip:github.com/jdx/fnox", false), Some("fnox"));
        assert_eq!(tool("packslip:jdx/fnox", false), Some("fnox"));
        // fnox's preferred backend sets `workflow`, which shapes a generic listing.
        assert_eq!(tool("packslip:jdx/fnox", true), None);
        // The registry entry itself inherits that option, so it keeps its list.
        assert_eq!(tool("fnox", true), Some("fnox"));
    }
    #[tokio::test]
    async fn test_versions_index_is_skipped_for_registry_version_bounds() {
        let _settings = crate::test::SettingsGuard::lock();
        let config = Config::get().await.unwrap();
        let opts = ToolVersionOptions::default();
        // hk's packslip backend has only a `min_version`, which an index hit
        // is not checked against; `jactionlint` has `max_version`s.
        for tool in ["hk", "jactionlint"] {
            let backend = get(&BackendArg::from(tool)).unwrap();
            for query in ["latest", "1"] {
                assert_eq!(
                    versions_index_tool(backend.as_ref(), &config, query, &opts, false)
                        .await
                        .unwrap_err(),
                    "the registry bounds its versions",
                    "{tool}@{query}"
                );
            }
        }
        // An explicit backend is not bounded by the registry entry.
        let explicit = get(&BackendArg::from("github:jdx/hk")).unwrap();
        assert_ne!(
            versions_index_tool(explicit.as_ref(), &config, "latest", &opts, false)
                .await
                .err(),
            Some("the registry bounds its versions")
        );
    }
}
