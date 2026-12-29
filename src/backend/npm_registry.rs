//! npm registry metadata queries backed by the `aube-registry` crate
//! (<https://github.com/jdx/aube>).
//!
//! Replaces shelling out to `npm view`, so listing versions for `npm:` tools
//! does not require node/npm to be installed. `aube-registry` owns all the
//! npm config semantics (`.npmrc` parsing, `${VAR}` expansion, scoped
//! registries, nerf-dart auth lookup, `NPM_CONFIG_*` env translation).
//!
//! Scope note, matching what `npm view` did when invoked with a neutral
//! `--prefix` (the previous behavior): the client's project dir is a
//! mise-owned cache dir, so a project `.npmrc` in the cwd cannot redirect or
//! authenticate mise-owned metadata queries. User-level `~/.npmrc` (or
//! `NPM_CONFIG_USERCONFIG`) and `NPM_CONFIG_*` env vars still apply.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock as Lazy, Mutex};

use aube_registry::NetworkMode;
use aube_registry::client::RegistryClient;
use aube_registry::config::NpmConfig;
use itertools::Itertools;
use jdx_err::Result;
use serde::Deserialize;
use url::Url;

use crate::backend::VersionInfo;
use crate::backend::npm::is_semver_prerelease;
use crate::config::{Config, Settings, SettingsExt};

/// What `aube-registry` needs to talk to one registry setup: the npm config
/// and the client built from it.
struct RegistryContext {
    config: NpmConfig,
    client: std::result::Result<RegistryClient, String>,
}

/// One context per distinct environment, built on first use. `[env]` can set
/// `NPM_CONFIG_REGISTRY` and friends, so the process environment alone does not
/// decide the registry; the key is the whole environment the config was read
/// from. A process normally sees one.
static CONTEXTS: Lazy<Mutex<HashMap<String, Arc<RegistryContext>>>> = Lazy::new(Default::default);

/// The environment `aube-registry` and the embedded aube read their npm
/// settings from (`npm_config_*`, registry auth, proxies, `${VAR}` in
/// `.npmrc`): the process environment with mise's `[env]` on top. Variables
/// that are not valid UTF-8 are skipped, as aube cannot read them either.
pub(crate) async fn scoped_env(config: &Arc<Config>) -> Result<Vec<(String, String)>> {
    let configured = config.env().await?;
    let removed = &config.env_results().await?.env_remove;
    Ok(process_env_with(configured, removed))
}

/// The process environment without `removed` and with `configured` on top.
pub(super) fn process_env_with(
    configured: impl IntoIterator<Item = (String, String)>,
    removed: &BTreeSet<String>,
) -> Vec<(String, String)> {
    let configured: Vec<_> = configured.into_iter().collect();
    // Windows names variables without regard to case, so `[env]`'s
    // `NPM_CONFIG_REGISTRY` must displace an inherited `npm_config_registry`.
    let same_name = |a: &str, b: &str| {
        if cfg!(windows) {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        }
    };
    // `[env]` can unset a variable (`NPM_CONFIG_REGISTRY = false`) as well as set one.
    let mut env: Vec<(String, String)> = crate::env::vars_safe()
        .filter(|(key, _)| {
            !removed.iter().any(|name| same_name(name, key))
                && !configured.iter().any(|(name, _)| same_name(name, key))
        })
        .collect();
    env.extend(configured);
    env
}

/// The registry setup for `config`'s environment: the npm registry config and
/// the HTTP client built from it. A caller passes the config its install runs
/// under, so a lookup and the install it feeds see the same `[env]`.
///
/// Registry URLs, scoped registries, and auth come from the environment above
/// and the user's `~/.npmrc`; the neutral project dir keeps a cwd `.npmrc` out
/// of mise-owned queries.
///
/// The network mode honors mise's offline flags so metadata queries don't hit
/// the network when the user asked for offline — `offline()` fails on a cold
/// cache, `prefer_offline()` serves the cache and only falls back to the
/// network on a miss. (Offline state is set from the CLI/env at startup, so
/// resolving it once at client construction is sufficient.)
async fn context(config: &Arc<Config>) -> Result<Arc<RegistryContext>> {
    context_in(scoped_env(config).await?, &meta_dir()).await
}

async fn context_in(env: Vec<(String, String)>, directory: &Path) -> Result<Arc<RegistryContext>> {
    let key = crate::hash::hash_to_str(&(&env, directory));
    if let Some(found) = CONTEXTS.lock().unwrap().get(&key) {
        return Ok(found.clone());
    }
    // Before the first registry request, so the memoized User-Agent is
    // mise's rather than standalone aube's.
    crate::backend::aube_host::init();
    let mode = network_mode();
    // Create the on-disk packument cache dir here rather than on every async
    // fetch — keeps the blocking mkdir + its sync lock off the Tokio worker in
    // the hot path.
    let _ = crate::file::create_dir_all(meta_dir());
    let built = aube::embed::scope_env(env, async {
        let config = NpmConfig::load(directory);
        let client = RegistryClient::try_from_config(config.clone())
            .map(|client| client.with_network_mode(mode))
            .map_err(|err| {
                let mut msg = format!("Could not initialize the npm registry HTTP client: {err}");
                let mut source = std::error::Error::source(&err);
                while let Some(cause) = source {
                    msg.push_str(&format!(": {cause}"));
                    source = cause.source();
                }
                msg
            });
        Arc::new(RegistryContext { config, client })
    })
    .await;
    Ok(CONTEXTS.lock().unwrap().entry(key).or_insert(built).clone())
}

fn network_mode() -> NetworkMode {
    let settings = Settings::get();
    if settings.offline() {
        NetworkMode::Offline
    } else if settings.prefer_offline() {
        NetworkMode::PreferOffline
    } else {
        NetworkMode::Online
    }
}

/// Whether this process answers from a cached packument however old it is.
/// In the offline modes aube-registry returns any cached copy without asking
/// the registry, so what mise derives from it (a version list, the `latest`
/// dist-tag) may be days old and must not be saved as if it were just fetched.
pub(crate) fn serves_unrevalidated_packuments() -> bool {
    network_mode() != NetworkMode::Online
}

impl RegistryContext {
    fn client(&self) -> Result<&RegistryClient> {
        self.client.as_ref().map_err(|err| jdx_err::err!("{err}"))
    }
}

/// Neutral mise-owned directory used both as the client's "project dir" (so
/// no real project `.npmrc` is read) and as `aube-registry`'s on-disk
/// packument cache location.
fn meta_dir() -> PathBuf {
    crate::dirs::CACHE.join("npm-meta")
}

/// Fetch the full packument for `name`, honoring the configured registry and
/// on-disk cache. The full (non-corgi) route is used so the `time` map is
/// present for release-date / `minimum_release_age` filtering.
async fn fetch_packument(config: &Arc<Config>, name: &str) -> Result<aube_registry::Packument> {
    Ok(context(config)
        .await?
        .client()?
        .fetch_packument_with_time_cached(name, &meta_dir())
        .await?)
}

fn all_versions_deprecated(packument: &aube_registry::Packument) -> bool {
    packument
        .versions
        .values()
        .all(|metadata| metadata.deprecated.is_some())
}

/// List a package's versions as [`VersionInfo`], semver-ascending with publish
/// timestamps. npm registry versions are strict semver (the registry enforces
/// it) but the packument's `versions` map is keyed lexically, so the keys are
/// sorted to match the order `npm view versions` produced — prefix resolution
/// (e.g. `npm:@angular/cli@19`) depends on it. Anything unparseable keeps a
/// stable position at the end.
pub(crate) async fn list_versions(config: &Arc<Config>, name: &str) -> Result<Vec<VersionInfo>> {
    Ok(versions(&fetch_packument(config, name).await?))
}

/// The packages among `names` that the project with `lockfile` gets from the
/// public registry and that anyone can see there. The name of any other package is
/// nobody else's to know. Also whether that is all of them: false when it could not
/// be checked for some.
pub async fn public_names(
    env: &BTreeMap<String, String>,
    removed: &BTreeSet<String>,
    lockfile: &Path,
    names: BTreeSet<String>,
) -> Result<(BTreeSet<String>, bool)> {
    let names = names_from_public_registry(env, removed, lockfile, names).await?;
    Ok(visible_names(PUBLIC_REGISTRY, names).await)
}

/// The packages among `names` that the project with `lockfile` gets from the
/// public registry, as the settings of npm and of the manager whose lockfile it
/// is say in this environment. Those on it that only some can see are among them.
pub async fn names_from_public_registry(
    env: &BTreeMap<String, String>,
    removed: &BTreeSet<String>,
    lockfile: &Path,
    names: BTreeSet<String>,
) -> Result<BTreeSet<String>> {
    let env = process_env_with(env.clone(), removed);
    let others = OtherRegistries::load(lockfile, &env);
    let root = lockfile.parent().unwrap_or(Path::new("."));
    let context = context_in(env, root).await?;
    Ok(names
        .into_iter()
        .filter(|name| context.config.is_public_npmjs(name) && !others.may_have(name))
        .collect())
}

/// What Yarn and Bun are told to get from another registry than the public one
/// in settings of their own, which npm does not read. Their lockfiles do not
/// always say where a package is from. A setting that is overridden elsewhere
/// counts too: this only decides whose names stay private.
#[derive(Debug, Default)]
struct OtherRegistries {
    everything: bool,
    /// Without the `@`.
    scopes: BTreeSet<String>,
}

impl OtherRegistries {
    fn load(lockfile: &Path, env: &[(String, String)]) -> Self {
        let mut found = Self::default();
        // In any case, as Windows, npm and Yarn read them.
        let set = |known: &'static str| {
            env.iter()
                .filter(move |(name, _)| name.eq_ignore_ascii_case(known))
                .map(|(_, value)| value.as_str())
        };
        for registry in set("NPM_CONFIG_REGISTRY") {
            found.add(None, Some(registry));
        }
        let lockfile = std::path::absolute(lockfile).unwrap_or_else(|_| lockfile.to_path_buf());
        let root = lockfile.parent().unwrap_or(Path::new("."));
        let home: &Path = &crate::dirs::HOME;
        // The settings of a manager the project does not use say nothing.
        let (yarn, bun) = match lockfile.file_name().and_then(|name| name.to_str()) {
            Some("yarn.lock") => (true, false),
            Some("bun.lock" | "bun.lockb") => (false, true),
            _ => (false, false),
        };
        if yarn {
            for registry in set("YARN_NPM_REGISTRY_SERVER") {
                found.add(None, Some(registry));
            }
            // Yarn reads the file of each directory above, too.
            for dir in root.ancestors().chain([home]) {
                for file in set("YARN_RC_FILENAME").chain([".yarnrc.yml"]) {
                    found.add_file(&dir.join(file), Self::add_yarn);
                }
            }
        }
        if bun {
            for registry in set("BUN_CONFIG_REGISTRY") {
                found.add(None, Some(registry));
            }
            found.add_file(&root.join("bunfig.toml"), Self::add_bun);
            // Which of the two Bun prefers depends on its version.
            let config = set("XDG_CONFIG_HOME").map(Path::new);
            for dir in config.filter(|dir| dir.is_absolute()).chain([home]) {
                found.add_file(&dir.join(".bunfig.toml"), Self::add_bun);
            }
        }
        found
    }

    fn add_file(&mut self, path: &Path, add: fn(&mut Self, &str) -> Result<()>) {
        if !path.is_file() {
            return;
        }
        let added = crate::file::read_to_string(path).and_then(|text| add(self, &text));
        if let Err(err) = added {
            debug!(
                "could not read {}, so its packages may be private: {err:#}",
                path.display()
            );
            self.everything = true;
        }
    }

    fn add_yarn(&mut self, text: &str) -> Result<()> {
        #[derive(Default, Deserialize)]
        #[serde(rename_all = "camelCase", default)]
        struct Yarn {
            npm_registry_server: Option<String>,
            npm_scopes: BTreeMap<String, Yarn>,
        }
        let yarn: Option<Yarn> = mise_util::yaml::from_str(text)?;
        let yarn = yarn.unwrap_or_default();
        self.add(None, yarn.npm_registry_server.as_deref());
        for (scope, yarn) in &yarn.npm_scopes {
            self.add(Some(scope), yarn.npm_registry_server.as_deref());
        }
        Ok(())
    }

    fn add_bun(&mut self, text: &str) -> Result<()> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Registry {
            Address(String),
            Table { url: Option<String> },
        }
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Install {
            registry: Option<Registry>,
            scopes: BTreeMap<String, Registry>,
        }
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Bun {
            install: Install,
        }
        let url = |registry: &Registry| match registry {
            Registry::Address(url) => Some(url.clone()),
            Registry::Table { url } => url.clone(),
        };
        let Bun { install } = toml::from_str(text)?;
        self.add(None, install.registry.as_ref().and_then(url).as_deref());
        for (scope, registry) in &install.scopes {
            self.add(Some(scope), url(registry).as_deref());
        }
        Ok(())
    }

    /// Notes the `registry` of a scope, or of every package.
    fn add(&mut self, scope: Option<&str>, registry: Option<&str>) {
        let is_public = |registry: &str| {
            is_public_registry(registry)
                || registry.trim_end_matches('/') == "https://registry.yarnpkg.com"
        };
        if registry.is_none_or(is_public) {
            return;
        }
        match scope {
            Some(scope) => {
                self.scopes.insert(scope.trim_start_matches('@').into());
            }
            None => self.everything = true,
        }
    }

    fn may_have(&self, name: &str) -> bool {
        let scope = name.strip_prefix('@').and_then(|name| name.split_once('/'));
        self.everything || scope.is_some_and(|(scope, _)| self.scopes.contains(scope))
    }
}

const PUBLIC_REGISTRY: &str = "https://registry.npmjs.org";

/// The packages among `names` that `registry` shows without a login. Only a
/// package with a scope can be private there, so only those are asked about. Also
/// whether each of those got an answer.
async fn visible_names(
    registry: &'static str,
    names: BTreeSet<String>,
) -> (BTreeSet<String>, bool) {
    static SEEN: Lazy<Mutex<HashMap<String, bool>>> = Lazy::new(Default::default);
    let (scoped, mut visible): (BTreeSet<_>, BTreeSet<_>) =
        names.into_iter().partition(|name| name.starts_with('@'));
    let (known, unknown): (Vec<_>, Vec<_>) = {
        let seen = SEEN.lock().unwrap();
        let answers = scoped
            .into_iter()
            .map(|name| (seen.get(&name).copied(), name));
        answers.partition(|(answer, _)| answer.is_some())
    };
    let unknown = unknown.into_iter().map(|(_, name)| name).collect();
    let asked = crate::parallel::parallel(unknown, move |name: String| async move {
        let url = format!("{registry}/{}", name.replace('/', "%2f"));
        // A mirror can show what the public registry does not.
        let asked = Url::parse(&url)?;
        let mut replaced = asked.clone();
        crate::http::apply_url_replacements(&mut replaced);
        if replaced != asked {
            debug!("not looking up advisories for {name}: url_replacements sends it to a mirror");
            return Ok((Some(false), name));
        }
        let answer = crate::http::HTTP
            .head_without_netrc_or_host_auth(url, &Default::default(), 1)
            .await;
        let is_visible = match answer {
            Ok(_) => Some(true),
            Err(err) if matches!(crate::http::error_code(&err), Some(401 | 403 | 404)) => {
                debug!("not looking up advisories for {name}, which is private: {err:#}");
                Some(false)
            }
            // It may be private. A later lookup asks again.
            Err(err) => {
                debug!("could not check whether {name} is public: {err:#}");
                None
            }
        };
        Ok((is_visible, name))
    });
    let asked = asked.await;
    let mut is_complete = asked.is_ok();
    let asked = asked.unwrap_or_default();
    let unsure = asked.iter().filter(|(answer, _)| answer.is_none());
    let unsure = unsure.map(|(_, name)| name.as_str()).collect_vec();
    if !unsure.is_empty() {
        is_complete = false;
        warn!(
            "could not check whether these packages are public, so their advisories are not looked up: {}",
            unsure.join(", ")
        );
    }
    let mut seen = SEEN.lock().unwrap();
    for (answer, name) in known.into_iter().chain(asked) {
        let Some(is_visible) = answer else { continue };
        seen.insert(name.clone(), is_visible);
        if is_visible {
            visible.insert(name);
        }
    }
    (visible, is_complete)
}

/// Look up project requirements with the same .npmrc as embedded aube.
/// Tool lookups keep using a neutral directory even during an upgrade.
pub async fn project_versions(
    env: &BTreeMap<String, String>,
    removed: &BTreeSet<String>,
    root: &Path,
    name: &str,
) -> Result<Vec<VersionInfo>> {
    let packument = context_in(process_env_with(env.clone(), removed), root)
        .await?
        .client()?
        .fetch_packument_with_time_cached(name, &meta_dir())
        .await?;
    Ok(versions(&packument))
}

fn versions(packument: &aube_registry::Packument) -> Vec<VersionInfo> {
    let all_versions_deprecated = all_versions_deprecated(packument);
    let versions = packument.versions.iter().filter_map(|(version, metadata)| {
        (all_versions_deprecated || metadata.deprecated.is_none()).then_some(version)
    });
    sort_versions(versions)
        .into_iter()
        .map(|version| VersionInfo {
            version: version.clone(),
            created_at: packument.time.get(version).cloned(),
            prerelease: Some(is_semver_prerelease(version)),
            ..Default::default()
        })
        .collect()
}

fn sort_versions<'a>(versions: impl Iterator<Item = &'a String>) -> Vec<&'a String> {
    // npm accepts numeric components up to JavaScript's MAX_SAFE_INTEGER.
    // `versions::SemVer` stores them as u32, so use `semver::Version`'s u64
    // components and compare precedence without build metadata.
    let mut versions = versions
        .map(|version| (version, semver::Version::parse(version).ok()))
        .collect::<Vec<_>>();
    versions.sort_by(|(_, a), (_, b)| match (a, b) {
        (Some(a), Some(b)) => a.cmp_precedence(b),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
    versions.into_iter().map(|(version, _)| version).collect()
}

/// Resolve the `latest` dist-tag for a package, if the registry publishes one.
pub(crate) async fn latest_dist_tag(config: &Arc<Config>, name: &str) -> Result<Option<String>> {
    let packument = fetch_packument(config, name).await?;
    let all_versions_deprecated = all_versions_deprecated(&packument);
    Ok(packument
        .dist_tags
        .get("latest")
        .filter(|version| {
            all_versions_deprecated
                || packument
                    .versions
                    .get(*version)
                    .is_none_or(|metadata| metadata.deprecated.is_none())
        })
        .cloned())
}

/// Search npm packages matching `query` through the `/-/v1/search` endpoint
/// of the registry `.npmrc` routes the query to, with the same auth as
/// metadata and tarball requests.
pub(crate) async fn search_tools(query: &str, limit: usize) -> Result<Vec<vfox::BackendTool>> {
    let timeout = Settings::get().fetch_remote_versions_timeout();
    Ok(context(&Config::get().await?)
        .await?
        .client()?
        .search_packages(query, limit, timeout)
        .await?
        .into_iter()
        .map(|p| vfox::BackendTool {
            name: p.name,
            description: p.description,
        })
        .collect())
}

/// The registry an npm search for `query` goes to, so cached search results
/// are not reused after `.npmrc` points somewhere else.
pub(crate) async fn search_registry(query: &str) -> Result<String> {
    let routing_name = if query.starts_with('@') && !query.contains('/') {
        format!("{query}/")
    } else {
        query.to_string()
    };
    Ok(context(&Config::get().await?)
        .await?
        .config
        .registry_for(&routing_name)
        .to_string())
}

/// The registry `.npmrc` and `NPM_CONFIG_*` route metadata queries for `name` to.
pub(crate) async fn package_registry(config: &Arc<Config>, name: &str) -> Result<String> {
    Ok(context(config).await?.config.registry_for(name).to_string())
}

/// Whether `registry` is the public npm registry, whose lists the versions
/// host publishes.
pub(crate) fn is_public_registry(registry: &str) -> bool {
    registry.trim_end_matches('/') == "https://registry.npmjs.org"
}

/// Whether `npm.provenance_mirrors` lists `registry` as a mirror of the public
/// registry, attestations included.
pub(crate) fn is_provenance_mirror(registry: &str) -> bool {
    is_listed_registry(registry, &Settings::get().npm.provenance_mirrors)
}

fn is_listed_registry(registry: &str, listed: &[String]) -> bool {
    let registry = registry.trim_end_matches('/');
    listed
        .iter()
        .any(|entry| entry.trim_end_matches('/') == registry)
}

/// GET `url` from the registry `.npmrc` routes `name` to, with the TLS, proxy
/// and credentials it gives that registry, as aube sends its metadata and
/// tarball requests. An HTTP error status is returned as the
/// [`reqwest::Error`] that carries it.
pub(crate) async fn get_text_for_package(
    config: &Arc<Config>,
    name: &str,
    url: &str,
) -> Result<String> {
    jdx_err::ensure!(!Settings::get().offline(), "offline mode is enabled");
    let context = context(config).await?;
    let response = context
        .client()?
        .authed_request_for_package(
            reqwest::Method::GET,
            url,
            context.config.registry_for(name),
            name,
        )
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await?
        .error_for_status()?;
    // Bounded in size and by `http_download_timeout`, as mise's own requests
    // are, so a mirror that stalls mid-body cannot hold the install.
    Ok(mise_util::http::buffer_body(response).await?.text().await?)
}

/// Download the exact npm registry tarball for a package version, honoring
/// user npm registry and authentication configuration.
pub(crate) async fn download_tarball(
    config: &Arc<Config>,
    name: &str,
    version: &str,
    path: &Path,
) -> Result<()> {
    let context = context(config).await?;
    let client = context.client()?;
    let metadata = client.fetch_single_version_metadata(name, version).await?;
    let dist = metadata
        .dist
        .ok_or_else(|| jdx_err::err!("npm package {name}@{version} has no dist metadata"))?;
    let bytes = client.fetch_tarball_bytes(&dist.tarball, false).await?;
    crate::file::write(path, bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_packages_from_the_public_registry_are_named() {
        const VARIABLES: [&str; 8] = [
            "NPM_CONFIG_REGISTRY",
            "npm_config_registry",
            "Npm_Config_Registry",
            "YARN_NPM_REGISTRY_SERVER",
            "yarn_npm_registry_server",
            "BUN_CONFIG_REGISTRY",
            "XDG_CONFIG_HOME",
            "YARN_RC_FILENAME",
        ];
        // The packages of a project with one file, in an environment, that may
        // be named. What the shell that runs the test sets does not count.
        async fn public(lock: &str, file: &str, text: &str, env: &[(&str, &str)]) -> String {
            let root = tempfile::tempdir().unwrap();
            std::fs::write(root.path().join(file), text).unwrap();
            let env = env.iter().map(|(k, v)| (k.to_string(), v.to_string()));
            let removed = VARIABLES.map(String::from).into();
            let names = ["@acme/a", "@other/b", "c"].map(String::from).into();
            let lock = root.path().join(lock);
            names_from_public_registry(&env.collect(), &removed, &lock, names)
                .await
                .unwrap()
                .into_iter()
                .join(" ")
        }
        const ALL: &str = "@acme/a @other/b c";
        let lock = |text: &str| match text.to_lowercase() {
            text if text.contains("yarn") => "yarn.lock",
            text if text.contains("bun") => "bun.lock",
            _ => "package-lock.json",
        };
        assert_eq!(public("yarn.lock", "README.md", "", &[]).await, ALL);
        // `[env]` is not in the process environment.
        for name in &VARIABLES[..6] {
            let env = [(*name, "https://npm.example/")];
            let found = public(lock(name), "README.md", "", &env).await;
            assert_eq!(found, "", "{name}");
        }
        let scoped = "[install.scopes]\nacme = \"https://npm.example/\"\n";
        // Another manager's settings are not the project's.
        let env = [("BUN_CONFIG_REGISTRY", "https://npm.example/")];
        assert_eq!(
            public("pnpm-lock.yaml", "bunfig.toml", scoped, &env).await,
            ALL
        );
        // Yarn can be told to read a file of another name.
        let text = "npmRegistryServer: https://npm.example\n";
        let env = [("YARN_RC_FILENAME", ".yarnrc.ci.yml")];
        for (env, expected) in [(&env[..], ""), (&[], ALL)] {
            let found = public("yarn.lock", ".yarnrc.ci.yml", text, env).await;
            assert_eq!(found, expected, "{env:?}");
        }
        // Bun's settings for every project.
        let config = tempfile::tempdir().unwrap();
        std::fs::write(config.path().join(".bunfig.toml"), scoped).unwrap();
        let env = [("XDG_CONFIG_HOME", config.path().to_str().unwrap())];
        assert_eq!(
            public("bun.lock", "README.md", "", &env).await,
            "@other/b c"
        );
        for (file, text, expected) in [
            (
                ".npmrc",
                "@acme:registry=https://npm.example/\n",
                "@other/b c",
            ),
            (
                ".yarnrc.yml",
                "npmScopes:\n  acme:\n    npmRegistryServer: https://npm.example\n  other:\n    npmAlwaysAuth: true\n",
                "@other/b c",
            ),
            (".yarnrc.yml", "npmRegistryServer: \"${REGISTRY}\"\n", ""),
            (
                ".yarnrc.yml",
                "nodeLinker: node-modules\nnpmRegistryServer: https://registry.yarnpkg.com\n",
                ALL,
            ),
            (".yarnrc.yml", "", ALL),
            (".yarnrc.yml", "npmScopes: [", ""),
            (
                "bunfig.toml",
                "[install.scopes]\nacme = { url = \"https://npm.example/\", token = \"t\" }\n\"@other\" = \"https://npm.example/\"\n",
                "c",
            ),
            (
                "bunfig.toml",
                "[install]\nregistry = \"https://npm.example/\"\n",
                "",
            ),
            ("bunfig.toml", "[test]\ncoverage = true\n", ALL),
        ] {
            let found = public(lock(file), file, text, &[]).await;
            assert_eq!(found, expected, "{file}: {text}");
        }
    }

    #[tokio::test]
    async fn a_package_with_a_scope_has_to_be_visible_to_anyone() {
        let mut server = mockito::Server::new_async().await;
        let public = server
            .mock("HEAD", "/@visible%2fpublic")
            .create_async()
            .await;
        let private = server
            .mock("HEAD", "/@visible%2fprivate")
            .with_status(404)
            .create_async()
            .await;
        let names = ["@visible/public", "@visible/private", "visible"];
        let registry: &'static str = Box::leak(server.url().into_boxed_str());
        // An answer is kept, so the second time asks nothing.
        for _ in 0..2 {
            let names = names.map(str::to_string).into();
            let (visible, is_complete) = visible_names(registry, names).await;
            assert!(is_complete);
            assert_eq!(
                visible,
                ["@visible/public", "visible"].map(str::to_string).into()
            );
        }
        public.assert_async().await;
        private.assert_async().await;
    }

    #[tokio::test]
    async fn a_failed_visibility_lookup_is_asked_again() {
        let mut server = mockito::Server::new_async().await;
        let registry: &'static str = Box::leak(server.url().into_boxed_str());
        let names = || ["@flaky/package".to_string()].into();
        let failing = server
            .mock("HEAD", "/@flaky%2fpackage")
            .with_status(501)
            .create_async()
            .await;
        assert_eq!(
            visible_names(registry, names()).await,
            (Default::default(), false)
        );
        failing.remove_async().await;
        server
            .mock("HEAD", "/@flaky%2fpackage")
            .create_async()
            .await;
        assert_eq!(visible_names(registry, names()).await, (names(), true));
    }

    #[test]
    fn a_listed_registry_matches_with_or_without_a_trailing_slash() {
        let listed = ["https://npm.example.com/api/npm/remote/".to_string()];
        assert!(is_listed_registry(
            "https://npm.example.com/api/npm/remote",
            &listed
        ));
        assert!(is_listed_registry(
            "https://npm.example.com/api/npm/remote/",
            &listed
        ));
        assert!(!is_listed_registry(
            "https://npm.example.com/api/npm/",
            &listed
        ));
        assert!(!is_listed_registry("https://registry.npmjs.org/", &[]));
    }

    #[test]
    fn sort_versions_supports_npm_safe_integer_components() {
        let versions = [
            "0.52.0",
            "0.0.8999999999999999",
            "0.1.0",
            "0.0.8888888888",
            "0.0.899999999",
            "0.0.9007199254740991",
        ]
        .map(String::from);

        let sorted = sort_versions(versions.iter())
            .into_iter()
            .map(String::as_str)
            .collect::<Vec<_>>();

        assert_eq!(
            sorted,
            [
                "0.0.899999999",
                "0.0.8888888888",
                "0.0.8999999999999999",
                "0.0.9007199254740991",
                "0.1.0",
                "0.52.0",
            ]
        );
    }
}
