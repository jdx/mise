use crate::Result;
use crate::args::BackendArg;
use crate::backend::Backend;
use crate::backend::VersionInfo;
use crate::backend::backend_type::BackendType;
use crate::backend::npm_provenance::NpmProvenanceVerifier;
use crate::backend::npm_registry;
use crate::backend::options::BackendOptions;
use crate::backend::platform_target::PlatformTarget;
#[cfg(windows)]
use crate::backend::runtime_path_for_install_path;
use crate::cache::{CacheManager, CacheManagerBuilder};
use crate::cmd::CmdLineRunner;
use crate::config::settings::NpmPackageManager;
use crate::config::{Config, Settings, SettingsExt};
use crate::duration::{elapsed_seconds_ceil, process_now};
use crate::install_context::InstallContext;
use crate::install_layout::resolver::redact_credentials;
use crate::lockfile::PackageProvenance;
use crate::semver::{semver_is_at_least, semver_is_older_than};
use crate::timeout;
use crate::toolset::{ToolRequest, ToolVersion, ToolVersionOptions, Toolset};
use crate::ui::progress_report::SingleReport;
use async_trait::async_trait;
use aube::embed::{EmbedderInstallOverrides, EmbedderRuntime};
use base64::{Engine, prelude::BASE64_STANDARD};
use bytesize::ByteSize;
use jiff::Timestamp;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::{fmt::Debug, sync::Arc};
use tokio::sync::Mutex as TokioMutex;
use xx::regex;

/// Tolerance applied when converting an absolute `before_date` back to a
/// relative duration for CLI flags. This ensures that a user-supplied
/// `minimum_release_age = "3d"` never gets rounded up to `4d` due to small amounts
/// of elapsed time between when mise resolved the cutoff and when it invoked
/// the package manager.
const BEFORE_DATE_TOLERANCE_SECS: u64 = 60;
const NPM_ALLOW_SCRIPTS_VERSION: &str = "11.16.0";
const NPM_MIN_RELEASE_AGE_VERSION: &str = "11.10.0";
/// The `name` in the manifest mise writes for an embedded-aube install.
pub(crate) const AUBE_PROJECT_NAME: &str = "mise-npm-install";
const AUBE_PROGRAM: &str = if cfg!(windows) { "aube.exe" } else { "aube" };
const BUN_MIN_RELEASE_AGE_VERSION: &str = "1.3.0";
const NPM_IGNORE_SCRIPTS_ARG: &str = "--ignore-scripts=true";
/// The identity option naming the package manager, when it is not the embedded aube.
const NPM_PACKAGE_MANAGER_IDENTITY_KEY: &str = "npm.package_manager";
const PNPM_MIN_RELEASE_AGE_VERSION: &str = "10.16.0";
const PNPM_GLOBAL_DIR_ENV_VERSION: &str = "12.0.0";
/// From this version `pnpm add --global pnpm` fails in favor of `pnpm self-update`.
const PNPM_SELF_ADD_REFUSED_VERSION: &str = "11.0.0";

/// Whether the tool name is a git source (`git+https://…`, `github:o/r`, …)
/// rather than a registry package.
pub(super) fn is_git_spec(name: &str) -> bool {
    ["git+", "git://", "github:", "gitlab:", "bitbucket:"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// The npm install specifier for a git source; `latest` means the default branch.
fn git_requirement(name: &str, version: &str) -> String {
    if version == "latest" {
        // npm resolves a bare `gitlab:`/`bitbucket:` shorthand to `master`, so
        // spell out the URL to get the remote's default branch.
        for (shorthand, host) in [("gitlab:", "gitlab.com"), ("bitbucket:", "bitbucket.org")] {
            if let Some(repo) = name.strip_prefix(shorthand)
                && !repo.contains('#')
            {
                let repo = repo.trim_end_matches('/');
                let repo = repo.strip_suffix(".git").unwrap_or(repo);
                return format!("git+https://{host}/{repo}.git");
            }
        }
        name.to_string()
    } else {
        // mise keeps `ref:`/`branch:`/`tag:`/`rev:` request prefixes, which an
        // explicit `tag:latest` must not be confused with the bare `latest`.
        let version = match version.split_once(':') {
            Some(("ref" | "branch" | "tag" | "rev", git_ref)) => git_ref,
            _ => version,
        };
        let base = name.split('#').next().unwrap_or(name).trim_end_matches('/');
        format!("{base}#{version}")
    }
}

/// A git source's URL as an install uses it and as a lockfile stores it, when
/// the two differ: the stored one has no userinfo (`user:token@`). Both are
/// spelled the way aube writes the URL into a dependency graph, without `git+`
/// and `#ref`. A credential in the query string stays: the lockfile refuses to
/// record such a graph.
fn git_url_with_and_without_credentials(name: &str) -> Option<(String, String)> {
    let url = git_source_url(name)?;
    let stored = mise_util::redactions::strip_url_credentials_in_arg(url);
    (stored != url).then(|| (url.to_string(), stored.into_owned()))
}

/// A git source's URL as the request spells it, the way aube writes it into a
/// dependency graph: without `git+` and `#ref`.
fn git_source_url(name: &str) -> Option<&str> {
    if !is_git_spec(name) {
        return None;
    }
    let url = name.split('#').next().unwrap_or(name).trim_end_matches('/');
    Some(url.strip_prefix("git+").unwrap_or(url))
}

/// A dependency graph with every key and string passed through `f`.
fn aube_graph_map(graph: &toml::Table, f: &dyn Fn(&str) -> String) -> toml::Table {
    fn map(value: &toml::Value, f: &dyn Fn(&str) -> String) -> toml::Value {
        match value {
            toml::Value::String(s) => toml::Value::String(f(s)),
            toml::Value::Array(values) => {
                toml::Value::Array(values.iter().map(|v| map(v, f)).collect())
            }
            toml::Value::Table(table) => toml::Value::Table(aube_graph_map(table, f)),
            other => other.clone(),
        }
    }
    graph
        .iter()
        .map(|(key, value)| (f(key), map(value, f)))
        .collect()
}

/// Whether a key or a string of a dependency graph names the git source at
/// `url` itself, the way aube writes one: alone (`repo:`), after `git+`
/// (`specifier:`) or after `<package>@` (the key of a package), and with at
/// most a `#commit` or a longer path behind it. Anywhere else the URL is only
/// text in another value, such as the query of another host's URL.
fn names_git_source(value: &str, url: &str) -> bool {
    let Some((before, after)) = value.split_once(url) else {
        return false;
    };
    let is_package_key = before.strip_suffix('@').is_some_and(|package| {
        !package.starts_with('/')
            && package
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "@/._~-".contains(c))
    });
    (before.is_empty() || before == "git+" || is_package_key)
        && (after.is_empty() || after.starts_with(['#', '/']))
        && !after.contains(url)
}

/// Whether a git source follows its remote's default branch, as opposed to one
/// that already pins a `#ref` in its URL.
fn git_tracks_head(name: &str) -> bool {
    is_git_spec(name) && !name.contains('#')
}

/// The remote to query for a git source's refs, without any `#ref` fragment.
fn git_remote(name: &str) -> String {
    let url = name.split('#').next().unwrap_or(name);
    for (shorthand, host) in [
        ("github:", "github.com"),
        ("gitlab:", "gitlab.com"),
        ("bitbucket:", "bitbucket.org"),
    ] {
        if let Some(repo) = url.strip_prefix(shorthand) {
            let repo = repo.trim_end_matches('/');
            let repo = repo.strip_suffix(".git").unwrap_or(repo);
            return format!("https://{host}/{repo}.git");
        }
    }
    let url = url.strip_prefix("git+").unwrap_or(url);
    // npm accepts `ssh://git@host:owner/repo`, but git reads that colon as a
    // port separator; the scp-like form `git@host:owner/repo` is what it wants.
    if let Some((host, path)) = url.strip_prefix("ssh://").and_then(|r| r.split_once(':'))
        && !host.contains(['/', '['])
        && !path
            .split('/')
            .next()
            .is_some_and(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
    {
        return format!("{host}:{path}");
    }
    url.to_string()
}

/// Return the host and path from a Git scp-style remote, but not a URL.
fn scp_style_remote_parts(remote: &str) -> Option<(&str, &str)> {
    let (host, path) = remote.split_once(':')?;
    (!host.is_empty() && !host.contains(['/', '[']) && !path.starts_with("//"))
        .then_some((host, path))
}

/// A credential-safe representation of a remote for npm Git diagnostics.
///
/// `git_remote` rewrites npm's `ssh://[user@]host:owner/repo` form to Git's
/// scp-style `[user@]host:owner/repo` form. Convert just that display form back
/// into a regular SSH URL while redacting it, so the shared URL sanitizer can
/// remove an optional SSH user and digest a query string without changing Git's
/// input.
fn display_git_remote(remote: &str) -> String {
    if let Some((host, path)) = scp_style_remote_parts(remote) {
        let redacted = redact_credentials(&format!("ssh://{host}/{path}"));
        return redacted
            .strip_prefix("ssh://")
            .unwrap_or(&redacted)
            .replacen('/', ":", 1);
    }
    redact_credentials(remote)
}

/// Keep a command error's copy of the operational remote out of diagnostics.
fn redact_git_stderr(stderr: &str, remote: &str, display_remote: &str) -> String {
    let mut redacted = stderr.replace(remote, display_remote);
    if let (Some((_, path)), Some((_, display_path))) = (
        scp_style_remote_parts(remote),
        scp_style_remote_parts(display_remote),
    ) {
        redacted = redacted.replace(path, display_path);
    }
    redact_credentials(&redacted)
}

fn git_ls_remote_args(remote: &str) -> Vec<&str> {
    crate::git::ls_remote_args(&[], remote, &["HEAD"])
}

/// Resolve a git remote's default-branch HEAD to a concrete commit.
async fn git_head(ba: &BackendArg, remote: &str) -> jdx_err::Result<String> {
    super::url_logins::ensure_safe_mode_git_remote(ba, remote)?;
    let display_remote = display_git_remote(remote);
    timeout::run_with_timeout_async(
        async || {
            // Keep the actual remote intact for Git, but never let userinfo or
            // query tokens reach the command trace or command-derived errors.
            debug!("$ git ls-remote {display_remote} HEAD");
            let mut command = tokio::process::Command::new("git");
            crate::git::detach_git_command(command.as_std_mut());
            let output = command
                .args(git_ls_remote_args(remote))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true)
                .output()
                .await
                .map_err(|err| {
                    jdx_err::err!(
                        "failed to execute command: git ls-remote {display_remote} HEAD: {err}"
                    )
                })?;
            if !output.status.success() {
                let stderr = redact_git_stderr(
                    String::from_utf8_lossy(&output.stderr).as_ref(),
                    remote,
                    &display_remote,
                );
                jdx_err::bail!(
                    "git ls-remote {display_remote} HEAD failed: exit code {}\n{}",
                    output.status.code().unwrap_or(-1),
                    stderr.trim()
                );
            }
            String::from_utf8(output.stdout)
                .map_err(|err| jdx_err::err!("git produced invalid UTF-8 output: {err}"))?
                .lines()
                .find_map(|line| {
                    let (sha, git_ref) = line.split_once('\t')?;
                    (git_ref == "HEAD").then(|| sha.to_string())
                })
                .ok_or_else(|| jdx_err::err!("no HEAD found for {display_remote}"))
        },
        Settings::get().fetch_remote_versions_timeout(),
    )
    .await
}

/// An alias to install a git source under: the repository name.
fn git_alias(name: &str) -> String {
    let url = name.split('#').next().unwrap_or(name).trim_end_matches('/');
    let url = url.strip_suffix(".git").unwrap_or(url);
    url.rsplit(['/', ':']).next().unwrap_or(url).to_string()
}

/// Reject a git spec whose repository name cannot be a dependency name.
fn validate_git_alias(name: &str) -> Result<()> {
    let alias = git_alias(name);
    if alias.is_empty() || alias == "." || alias == ".." {
        jdx_err::bail!(
            "cannot determine a package name from git source: npm:{}",
            redact_credentials(name)
        );
    }
    Ok(())
}

/// Whether the tool name is a tarball URL (`https://pkg.pr.new/…`) rather than
/// a registry package. `http://` is recognised only to be refused.
pub(crate) fn is_tarball_spec(name: &str) -> bool {
    name.starts_with("https://") || name.starts_with("http://")
}

/// The URL fetched for a tool name that is a tarball or a git source: the
/// tarball itself, or the remote git queries, without its `#ref`.
pub(super) fn fetched_url(name: &str) -> Option<String> {
    if is_tarball_spec(name) {
        Some(name.to_string())
    } else if is_git_spec(name) {
        Some(git_remote(name))
    } else {
        None
    }
}

/// Whether a source has no version list and `latest` follows whatever it
/// serves now: a git source without a pinned `#ref`, or a tarball URL.
fn tracks_source_head(name: &str) -> bool {
    git_tracks_head(name) || is_tarball_spec(name)
}

/// An alias to install a tarball under: the last path segment of the URL,
/// without a `@ref` suffix or archive extension (`…/actionlint@343` is
/// `actionlint`).
fn tarball_alias(name: &str) -> String {
    let url = name.split(['?', '#']).next().unwrap_or(name);
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    // The host is not part of the path.
    let path = rest.split_once('/').map_or("", |(_, path)| path);
    let segment = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    let segment = segment.split('@').next().unwrap_or(segment);
    let segment = [".tar.gz", ".tgz"]
        .iter()
        .find_map(|ext| segment.strip_suffix(ext))
        .unwrap_or(segment);
    segment.to_string()
}

/// Reject a tarball URL that is not `https://` or has no usable alias.
fn validate_tarball_spec(name: &str) -> Result<()> {
    if !name.starts_with("https://") {
        jdx_err::bail!(
            "npm tarball sources must use https://: npm:{}",
            redact_credentials(name)
        );
    }
    let alias = tarball_alias(name);
    let valid = !alias.is_empty()
        && alias != "."
        && alias != ".."
        && alias
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
    if !valid {
        jdx_err::bail!(
            "cannot determine a package name from tarball source: npm:{}",
            redact_credentials(name)
        );
    }
    Ok(())
}

/// The version of a downloaded tarball source: the whole SHA-256 of its bytes.
/// The version is the only thing `mise.lock` holds for a tarball, so it is a
/// full digest; a prefix would let whoever makes the tarball craft a second
/// one with the same version.
fn tarball_version(archive: &Path) -> jdx_err::Result<String> {
    crate::hash::file_hash_sha256(archive, None)
}

/// Download a tarball source to `dest` and return its version, the SHA-256 of
/// what the URL serves now. The URL is mutable (`…@343` follows the newest
/// push), so the content is its only stable identity.
async fn fetch_tarball(url: &str, dest: &Path) -> jdx_err::Result<String> {
    validate_tarball_spec(url)?;
    let display = redact_credentials(url);
    debug!("GET {display}");
    // The HTTP client bounds the transfer with `http_download_timeout`; a
    // version-lookup timeout would cut off a large tarball.
    crate::http::HTTP
        .download_file(url, dest, None)
        .await
        .map_err(|err| {
            // The error text can quote the URL, which may carry a token.
            jdx_err::err!(
                "failed to fetch {display}: {}",
                redact_credentials(&format!("{err:#}"))
            )
        })?;
    tarball_version(dest)
}

/// The version of a tarball source as it is served now. One run asks several
/// times (the latest version, then whether the installed one is outdated), so
/// the digest is fetched once per URL per process. An install never uses it: it
/// downloads again.
async fn tarball_digest(ba: &BackendArg, url: &str) -> jdx_err::Result<String> {
    // A long-lived process (a watcher, an MCP server) must still see a new push,
    // so an entry lasts as long as a cached version list does.
    static SEEN: LazyLock<Mutex<std::collections::HashMap<String, (std::time::Instant, String)>>> =
        LazyLock::new(Default::default);
    // `None` is prefer-offline: a cached list never expires there.
    let ttl = Settings::get().fetch_remote_versions_cache();
    if let Some((fetched, digest)) = SEEN.lock().unwrap().get(url)
        && ttl.is_none_or(|ttl| fetched.elapsed() < ttl)
    {
        return Ok(digest.clone());
    }
    super::url_logins::ensure_safe_mode_tool_url_fetch(ba, url, "a tarball from")?;
    let dir = tempfile::tempdir()?;
    let digest = fetch_tarball(url, &dir.path().join("package.tgz")).await?;
    SEEN.lock()
        .unwrap()
        .insert(url.to_string(), (std::time::Instant::now(), digest.clone()));
    Ok(digest)
}

/// Download a tarball source for install and check that it is the content
/// `version` names. The returned archive is what gets installed, so a push
/// after the check cannot change it.
async fn tarball_package_install_spec(
    name: &str,
    version: &str,
    has_checksum: bool,
    archive: &Path,
) -> Result<String> {
    validate_tarball_spec(name)?;
    if has_checksum {
        jdx_err::bail!(
            "the checksum option is not supported for tarball sources: npm:{}",
            redact_credentials(name)
        );
    }
    if let Some(dir) = archive.parent() {
        // Start clean: a finished resumable partial left here is reused without
        // asking the server, which would verify old bytes instead of the URL.
        match std::fs::remove_dir_all(dir) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        crate::file::create_dir_all(dir)?;
    }
    let current = fetch_tarball(name, archive).await?;
    if version != "latest" && current != version {
        jdx_err::bail!(
            "npm:{} now serves {current}, not {version}; run `mise up` to update it",
            redact_credentials(name)
        );
    }
    Ok(archive.to_string_lossy().into_owned())
}

/// Reject a registry package version that is not a version, range or dist-tag.
///
/// The version reaches the package manager as `<name>@<version>` or as the
/// root dependency's specifier, and both are parsed as full package specs: a
/// version that is a path (`/x`, `~/x`, `x.tgz`), a URL or `owner/repo` would
/// install that in place of the registry package. A plain tool list sets the
/// version without trust, so only the characters a version, a range or a
/// dist-tag needs are accepted.
fn validate_registry_version(name: &str, version: &str) -> Result<()> {
    let lower = version.to_ascii_lowercase();
    let valid = !version.is_empty()
        && !version.starts_with('.')
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || " .-_+^~<>=|*".contains(c))
        && ![".tgz", ".tar", ".tar.gz"]
            .iter()
            .any(|ext| lower.ends_with(ext));
    if !valid {
        jdx_err::bail!("npm:{name}: {version:?} is not a version, range or dist-tag");
    }
    Ok(())
}

/// A package the `with` option installs beside the tool.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WithPackage {
    name: String,
    /// The version, range or dist-tag. A package given without one is `latest`.
    requirement: String,
}

impl WithPackage {
    /// Parse `name` or `name@version`. Like a tool's own version, which can
    /// come from a config nobody trusted, it has to name a registry package:
    /// an alias, URL, path or Git source would fetch code from elsewhere.
    fn parse(spec: &str) -> Result<Self> {
        let spec = spec.trim();
        // A scoped name starts with an `@` of its own.
        let (name, requirement) = match spec.char_indices().skip(1).find(|(_, c)| *c == '@') {
            Some((at, _)) => (&spec[..at], spec[at + 1..].trim()),
            None => (spec, "latest"),
        };
        let valid_name =
            regex!(r"^(@[A-Za-z0-9~_-][A-Za-z0-9._~-]*/)?[A-Za-z0-9~_-][A-Za-z0-9._~-]*$");
        if !valid_name.is_match(name) || validate_registry_version(name, requirement).is_err() {
            jdx_err::bail!(
                "with: {:?} is not an npm registry package, such as \"name\" or \"@scope/name@1.2.3\"",
                redact_credentials(spec)
            );
        }
        Ok(Self {
            name: name.to_string(),
            requirement: requirement.to_string(),
        })
    }

    fn is_exact(&self) -> bool {
        versions::SemVer::new(&self.requirement).is_some()
    }

    fn spec(&self) -> String {
        format!("{}@{}", self.name, self.requirement)
    }
}

/// Whether an embedded-aube install holds `with` packages: its manifest then
/// has root dependencies besides the tool.
pub(crate) fn holds_with_packages(install_path: &Path) -> bool {
    std::fs::read_to_string(install_path.join("package.json"))
        .ok()
        .and_then(|manifest| serde_json::from_str::<Value>(&manifest).ok())
        .is_some_and(|manifest| {
            manifest["name"] == AUBE_PROJECT_NAME
                && manifest["dependencies"]
                    .as_object()
                    .is_some_and(|dependencies| dependencies.len() > 1)
        })
}

/// The commands aube links for a root dependency in `node_modules`: its own, and
/// those of the packages bundled in its tarball.
fn package_bin_names(node_modules: &Path, package: &str) -> Result<Vec<String>> {
    fn declared(manifest: &Value, package: &str) -> Vec<String> {
        match manifest.get("bin") {
            Some(Value::String(_)) => {
                vec![package.rsplit('/').next().unwrap_or(package).to_string()]
            }
            Some(Value::Object(bins)) => bins.keys().cloned().collect(),
            _ => vec![],
        }
    }
    let dir = node_modules.join(package);
    let manifest: Value =
        serde_json::from_str(&crate::file::read_to_string(dir.join("package.json"))?)?;
    let mut bins = declared(&manifest, package);
    // npm accepts both spellings, and `true` for every dependency.
    let bundled: Vec<&str> = match manifest
        .get("bundledDependencies")
        .or_else(|| manifest.get("bundleDependencies"))
    {
        Some(Value::Array(names)) => names.iter().filter_map(Value::as_str).collect(),
        Some(Value::Bool(true)) => manifest
            .get("dependencies")
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(|dependencies| dependencies.keys().map(String::as_str))
            .collect(),
        _ => vec![],
    };
    for name in bundled {
        // Like aube, skip one whose manifest is missing or unreadable.
        let path = dir.join("node_modules").join(name).join("package.json");
        if let Some(manifest) = std::fs::read_to_string(path)
            .ok()
            .and_then(|contents| serde_json::from_str::<Value>(&contents).ok())
        {
            bins.extend(declared(&manifest, name));
        }
    }
    Ok(bins)
}

/// The files aube writes to `.bin` for the command `bin`, spelled so that two
/// names for one file on a case-insensitive filesystem are equal.
fn bin_link_files(bin: &str) -> Vec<String> {
    let extensions: &[&str] = if cfg!(windows) {
        &["", ".cmd", ".ps1"]
    } else {
        &[""]
    };
    extensions
        .iter()
        .map(|extension| bin_file_key(&format!("{bin}{extension}")))
        .collect()
}

fn bin_file_key(file_name: &str) -> String {
    if cfg!(any(windows, target_os = "macos")) {
        file_name.to_lowercase()
    } else {
        file_name.to_string()
    }
}

/// Remove the commands of the `with` packages from an embedded-aube install.
///
/// aube links the commands of every root dependency into `node_modules/.bin`,
/// which is what mise puts on PATH, and only the tool's own belong there.
fn unlink_with_bins(install_path: &Path, with: &[WithPackage]) -> Result<()> {
    if with.is_empty() {
        return Ok(());
    }
    let node_modules = install_path.join("node_modules");
    // The tool is every other root dependency, since a tarball's name is only
    // known once aube has recorded it.
    let manifest: Value = serde_json::from_str(&crate::file::read_to_string(
        install_path.join("package.json"),
    )?)?;
    let own = manifest
        .get("dependencies")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|dependencies| dependencies.keys())
        .filter(|name| !with.iter().any(|package| package.name == **name))
        .collect::<Vec<_>>();
    if own.is_empty() {
        // The package of a tarball URL, which `with_packages` cannot name yet.
        jdx_err::bail!("with lists the tool's own package");
    }
    let mut own_files = HashSet::new();
    for name in own {
        for bin in package_bin_names(&node_modules, name)? {
            own_files.extend(bin_link_files(&bin));
        }
    }
    let mut unlink = HashSet::new();
    for package in with {
        for bin in package_bin_names(&node_modules, &package.name)? {
            let files = bin_link_files(&bin);
            if files.iter().any(|file| own_files.contains(file)) {
                // Either of the two may have been linked last.
                jdx_err::bail!(
                    "with: {} installs a {bin:?} command, which the tool has too",
                    package.name
                );
            }
            unlink.extend(files);
        }
    }
    let bin_dir = node_modules.join(".bin");
    if unlink.is_empty() || !bin_dir.exists() {
        return Ok(());
    }
    for entry in std::fs::read_dir(&bin_dir)? {
        let entry = entry?;
        if unlink.contains(&bin_file_key(&entry.file_name().to_string_lossy())) {
            crate::file::remove_file(entry.path())?;
        }
    }
    Ok(())
}

fn git_package_install_spec(name: &str, version: &str, has_checksum: bool) -> Result<String> {
    validate_git_alias(name)?;
    if has_checksum {
        jdx_err::bail!(
            "the checksum option is not supported for git sources: npm:{}",
            redact_credentials(name)
        );
    }
    Ok(git_requirement(name, version))
}

/// The Node an `npm:` tool's `node` option selects, as a dependency the tool owns rather
/// than one it takes from the active toolset, so the project's Node never decides it.
pub(crate) fn selected_node_dependency(request: &ToolRequest) -> Result<Option<ToolRequest>> {
    if request.ba().backend_type() != BackendType::Npm {
        return Ok(None);
    }
    let options = request.options().literal();
    let Some(selector) = NpmOptions::new(&options).selected_node()? else {
        return Ok(None);
    };
    let mut dependency = ToolRequest::new(
        Arc::new(BackendArg::from("node")),
        selector,
        request.source().clone(),
    )?;
    // Share the npm tool's lockfile scope, as pipx's `python` does, so a project `node`
    // with the same request is the same install request rather than a private twin.
    // Locked mode refuses the option (`ensure_node_option_unlocked`) until `mise lock`
    // records the selected Node.
    dependency.set_lockfile_scope(request.lockfile_scope().clone());
    Ok(Some(dependency))
}

/// Refuse a locked install of an npm tool that selects its own Node.
///
/// `mise lock` does not record that Node yet, so locked mode has no pinned download for it.
/// Say so up front rather than failing later on a Node the lockfile cannot name.
pub(crate) fn ensure_node_option_unlocked(
    config: &Config,
    request: &ToolRequest,
    invocation_locked: bool,
) -> Result<()> {
    if selected_node_dependency(request)?.is_none() || !Settings::get().lockfile_enabled() {
        return Ok(());
    }
    // `--locked` and the `locked` setting both go through `invocation_locked_for`, which
    // exempts tools the global override file declares.
    let locked = config
        .invocation_locked_for_request(request, invocation_locked || Settings::get().locked)
        || request.tool_config_locked(config, true);
    if locked {
        jdx_err::bail!(
            "{} sets the node option, which locked mode does not support yet: mise.lock does not record the selected Node\n\
             hint: install without --locked, or remove the node option",
            request.ba().short
        );
    }
    Ok(())
}

/// The file in an install directory that records the Node its executables were bound to.
/// An empty file mise writes into the install path of every npm tool it
/// installs with bun.
fn bun_install_marker(install_path: &Path) -> PathBuf {
    install_path.join(".mise-bun")
}

pub(crate) fn bound_node_receipt(install_path: &Path) -> PathBuf {
    install_path.join(".mise-node.json")
}

/// The Node an install was bound to: the `node` request it came from, the version that
/// request resolved to, and the executable its launchers run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BoundNode {
    pub(crate) request: String,
    pub(crate) version: String,
    pub(crate) node: PathBuf,
}

impl BoundNode {
    /// The binding recorded in `install_path`: `None` when its executables were not bound to
    /// a Node, an error when the record exists but cannot be read.
    pub(crate) fn read(install_path: &Path) -> Result<Option<Self>> {
        let receipt = bound_node_receipt(install_path);
        let contents = match std::fs::read_to_string(&receipt) {
            Ok(contents) => contents,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(jdx_err::Report::new(err)
                    .wrap_err(format!("failed to read {}", receipt.display())));
            }
        };
        let value: Value = serde_json::from_str(&contents).map_err(|err| {
            jdx_err::Report::new(err)
                .wrap_err(format!("invalid Node binding {}", receipt.display()))
        })?;
        let field = |name: &str| {
            value
                .get(name)
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| {
                    jdx_err::err!("invalid Node binding {}: missing {name}", receipt.display())
                })
        };
        Ok(Some(Self {
            request: field("request")?,
            version: field("version")?,
            node: PathBuf::from(field("node")?),
        }))
    }

    fn write(&self, install_path: &Path) -> Result<()> {
        let contents = serde_json::json!({
            "request": self.request,
            "version": self.version,
            "node": self.node.to_string_lossy(),
        });
        crate::file::write(
            bound_node_receipt(install_path),
            serde_json::to_string_pretty(&contents)?,
        )
    }
}

/// Whether an install's executables are bound the way `selected` asks: to a Node that
/// still exists for the same request, or to none when nothing is selected.
fn bound_node_matches(install_path: &Path, selected: Option<&str>) -> bool {
    // An unreadable record matches nothing, so the reinstall rewrites it.
    match (BoundNode::read(install_path), selected) {
        (Ok(None), None) => true,
        (Ok(Some(bound)), Some(selected)) => bound.request == selected && bound.node.exists(),
        _ => false,
    }
}

/// One registry's `latest` version for a package.
type LatestVersionCache = Arc<TokioMutex<CacheManager<Option<String>>>>;

#[derive(Debug)]
pub(crate) struct NPMBackend {
    ba: Arc<BackendArg>,
    // use a mutex to prevent deadlocks that occurs due to reentrant cache access
    latest_version_caches: Mutex<HashMap<Option<String>, LatestVersionCache>>,
}

#[derive(Debug, Clone, Copy)]
struct NpmOptions<'a> {
    values: BackendOptions<'a>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AllowBuilds {
    None,
    All,
    Packages(Vec<String>),
}

/// Whether `bun pm untrusted` reports any dependency whose scripts the install
/// blocked. Only bun's "none found" message counts as none, so an output bun
/// words differently runs `bun pm trust --all`, which fails loudly if there is
/// nothing to trust, rather than skipping scripts the user approved.
///
/// The message must open the output. A listing opens with a package path and
/// quotes each blocked script's command, which a package controls, so the
/// same words further down are not bun's answer.
fn bun_has_untrusted_scripts(untrusted_output: &str) -> bool {
    !untrusted_output
        .lines()
        .find(|line| !line.trim().is_empty())
        .is_some_and(|line| line.starts_with("Found 0 untrusted dependencies"))
}

/// Point bun's dependency-script allowlist at `allow_builds`.
///
/// A global install reads `trustedDependencies` from `package.json` in
/// `BUN_INSTALL_GLOBAL_DIR`. When that list is present, bun runs scripts only
/// for the packages it names, and its built-in list of trusted packages no
/// longer applies. Without `allow_builds` the list is empty, so no dependency
/// script runs. `allow_builds = true` leaves the manifest alone, because bun
/// can only trust every package after the install, with `bun pm trust --all`.
fn write_bun_global_manifest(install_path: &Path, allow_builds: &AllowBuilds) -> Result<()> {
    let trusted = match allow_builds {
        AllowBuilds::All => return Ok(()),
        AllowBuilds::None => vec![],
        AllowBuilds::Packages(packages) => packages.clone(),
    };
    let manifest_path = install_path.join("package.json");
    let mut manifest = match std::fs::read_to_string(&manifest_path) {
        Ok(contents) => serde_json::from_str::<Value>(&contents)
            .map_err(|err| jdx_err::err!("failed to parse {}: {err}", manifest_path.display()))?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(err) => return Err(err.into()),
    };
    let Some(fields) = manifest.as_object_mut() else {
        jdx_err::bail!("{} is not a JSON object", manifest_path.display());
    };
    fields.insert(
        "trustedDependencies".to_string(),
        serde_json::json!(trusted),
    );
    crate::file::create_dir_all(install_path)?;
    crate::file::write(
        &manifest_path,
        format!("{}\n", serde_json::to_string_pretty(&manifest)?),
    )?;
    Ok(())
}

/// How far a tool opts out of aube's non-registry-source gate.
/// `Packages` is the scoped form and the one to prefer: it names the
/// dependencies allowed an exotic source and leaves the rest of the graph
/// gated. `All` drops the gate for everything the tool pulls in, now and
/// after any future update.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AllowExoticDeps {
    None,
    All,
    Packages(Vec<String>),
}

impl<'a> NpmOptions<'a> {
    fn new(raw: &'a ToolVersionOptions) -> Self {
        Self {
            values: BackendOptions::new(raw),
        }
    }

    fn npm_args(&self) -> Option<&'a str> {
        self.values.str("npm_args")
    }

    fn pnpm_args(&self) -> Option<&'a str> {
        self.values.str("pnpm_args")
    }

    fn bun_args(&self) -> Option<&'a str> {
        self.values.str("bun_args")
    }

    fn aube_args(&self) -> Option<&'a str> {
        self.values.str("aube_args")
    }

    fn checksum(&self) -> Option<&'a str> {
        self.values.str("checksum")
    }

    /// The version request of the mise-managed Node this tool's executables are bound to.
    fn selected_node(&self) -> jdx_err::Result<Option<&'a str>> {
        match self.values.raw().opts.get("node") {
            None => Ok(None),
            Some(toml::Value::String(value)) if !value.trim().is_empty() => Ok(Some(value)),
            Some(_) => jdx_err::bail!("node must be a Node version request, such as \"24\""),
        }
    }

    /// The packages installed beside the tool, sorted by name.
    fn with(&self) -> jdx_err::Result<Vec<WithPackage>> {
        let mut packages: Vec<WithPackage> = vec![];
        for spec in Self::string_list_option(self.values.raw().opts.get("with"), "with")? {
            let package = WithPackage::parse(&spec)?;
            if packages.iter().any(|other| other.name == package.name) {
                jdx_err::bail!("with lists {} more than once", package.name);
            }
            packages.push(package);
        }
        packages.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(packages)
    }

    fn canonical_with_lockfile_value(&self) -> jdx_err::Result<Option<String>> {
        let with = Self::string_list_option(self.values.raw().opts.get("with"), "with")?;
        Ok((!with.is_empty()).then(|| format!("{with:?}")))
    }

    fn trust_policy_excludes(&self) -> jdx_err::Result<Vec<String>> {
        Self::string_list_option(
            self.values.raw().opts.get("trust_policy_excludes"),
            "trust_policy_excludes",
        )
    }

    /// Whether this tool's own package may bypass aube's reputation gates.
    /// Scoped to the requested package and the ones in `with` — transitive
    /// dependencies stay gated, and the malicious-package advisory check still runs.
    fn allow_low_downloads(&self) -> jdx_err::Result<bool> {
        self.bool_option("allow_low_downloads")
    }

    /// Which dependencies in this tool's graph may come from non-registry
    /// sources (`git+`, `file:`, `exec:`, or a direct tarball URL). aube
    /// blocks them by default via `blockExoticSubdeps`; some packages
    /// legitimately depend on one, e.g. a package the registry no longer
    /// carries a safe release of.
    ///
    /// A list names the exempt packages and is what the docs steer people
    /// to; `true` is the blunt form that exempts the whole graph.
    fn allow_exotic_deps(&self) -> jdx_err::Result<AllowExoticDeps> {
        let Some(value) = self.values.raw().opts.get("allow_exotic_deps") else {
            return Ok(AllowExoticDeps::None);
        };
        match value {
            toml::Value::Boolean(true) => Ok(AllowExoticDeps::All),
            toml::Value::Boolean(false) => Ok(AllowExoticDeps::None),
            toml::Value::String(value) if value.eq_ignore_ascii_case("true") => {
                Ok(AllowExoticDeps::All)
            }
            toml::Value::String(value) if value.eq_ignore_ascii_case("false") => {
                Ok(AllowExoticDeps::None)
            }
            toml::Value::String(value) => Ok(Self::canonical_exotic_packages(vec![value.clone()])),
            toml::Value::Array(values) => {
                let packages = values
                    .iter()
                    .map(|value| {
                        value.as_str().map(str::to_string).ok_or_else(|| {
                            jdx_err::err!("allow_exotic_deps array must contain only strings")
                        })
                    })
                    .collect::<jdx_err::Result<Vec<_>>>()?;
                Ok(Self::canonical_exotic_packages(packages))
            }
            value => Err(jdx_err::err!(
                "allow_exotic_deps must be true, false, a string, or array, got {value}"
            )),
        }
    }

    fn canonical_exotic_packages(mut packages: Vec<String>) -> AllowExoticDeps {
        Self::canonicalize_string_list(&mut packages);
        if packages.is_empty() {
            AllowExoticDeps::None
        } else {
            AllowExoticDeps::Packages(packages)
        }
    }

    fn canonical_allow_exotic_deps_lockfile_value(&self) -> jdx_err::Result<Option<String>> {
        Ok(match self.allow_exotic_deps()? {
            AllowExoticDeps::None => None,
            AllowExoticDeps::All => Some("true".into()),
            AllowExoticDeps::Packages(packages) => Some(format!("{packages:?}")),
        })
    }

    /// Parse a boolean tool option, accepting the TOML boolean and the string
    /// spellings `mise use npm:x[key=true]` produces. Absent reads as `false`.
    fn bool_option(&self, key: &str) -> jdx_err::Result<bool> {
        let Some(value) = self.values.raw().opts.get(key) else {
            return Ok(false);
        };
        match value {
            toml::Value::Boolean(value) => Ok(*value),
            toml::Value::String(value) if value.eq_ignore_ascii_case("true") => Ok(true),
            toml::Value::String(value) if value.eq_ignore_ascii_case("false") => Ok(false),
            value => Err(jdx_err::err!("{key} must be a boolean, got {value}")),
        }
    }

    fn allow_builds(&self) -> jdx_err::Result<AllowBuilds> {
        let Some(value) = self.values.raw().opts.get("allow_builds") else {
            return Ok(AllowBuilds::None);
        };
        match value {
            toml::Value::Boolean(true) => Ok(AllowBuilds::All),
            toml::Value::Boolean(false) => Ok(AllowBuilds::None),
            toml::Value::String(value) if value.eq_ignore_ascii_case("true") => {
                Ok(AllowBuilds::All)
            }
            toml::Value::String(value) if value.eq_ignore_ascii_case("false") => {
                Ok(AllowBuilds::None)
            }
            toml::Value::String(value) => {
                Ok(Self::canonical_allow_build_packages(vec![value.clone()]))
            }
            toml::Value::Array(values) => {
                let packages = values
                    .iter()
                    .map(|value| {
                        value.as_str().map(str::to_string).ok_or_else(|| {
                            jdx_err::err!("allow_builds array must contain only strings")
                        })
                    })
                    .collect::<jdx_err::Result<Vec<_>>>()?;
                Ok(Self::canonical_allow_build_packages(packages))
            }
            _ => Err(jdx_err::err!(
                "allow_builds must be true, false, a string, or array"
            )),
        }
    }

    fn allow_build_args(&self) -> jdx_err::Result<Vec<OsString>> {
        Ok(match self.allow_builds()? {
            AllowBuilds::None => vec![],
            AllowBuilds::All => vec![OsString::from("--dangerously-allow-all-builds")],
            AllowBuilds::Packages(packages) => packages
                .into_iter()
                .map(|package| OsString::from(format!("--allow-build={package}")))
                .collect(),
        })
    }

    fn aube_cli_lifecycle_script_args(&self) -> jdx_err::Result<Vec<OsString>> {
        let args = self.allow_build_args()?;
        Ok(if args.is_empty() {
            vec![OsString::from("--ignore-scripts")]
        } else {
            args
        })
    }

    fn npm_lifecycle_script_args(
        allow_builds: AllowBuilds,
        supports_allow_scripts: bool,
    ) -> (Vec<OsString>, bool) {
        if !supports_allow_scripts {
            return (vec![OsString::from(NPM_IGNORE_SCRIPTS_ARG)], true);
        }
        match allow_builds {
            AllowBuilds::None => (vec![OsString::from(NPM_IGNORE_SCRIPTS_ARG)], true),
            AllowBuilds::All => (
                vec![OsString::from("--dangerously-allow-all-scripts")],
                false,
            ),
            AllowBuilds::Packages(packages) => (
                vec![OsString::from(format!(
                    "--allow-scripts={}",
                    packages.join(",")
                ))],
                false,
            ),
        }
    }

    fn canonical_allow_build_packages(mut packages: Vec<String>) -> AllowBuilds {
        Self::canonicalize_string_list(&mut packages);
        if packages.is_empty() {
            AllowBuilds::None
        } else {
            AllowBuilds::Packages(packages)
        }
    }

    fn canonicalize_string_list(values: &mut Vec<String>) {
        values.retain(|value| !value.is_empty());
        values.sort();
        values.dedup();
    }

    fn string_list_option(value: Option<&toml::Value>, key: &str) -> jdx_err::Result<Vec<String>> {
        let Some(value) = value else {
            return Ok(Vec::new());
        };
        let mut values = match value {
            toml::Value::String(value) => vec![value.clone()],
            toml::Value::Array(values) => values
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .map(str::to_string)
                        .ok_or_else(|| jdx_err::err!("{key} array must contain only strings"))
                })
                .collect::<jdx_err::Result<Vec<_>>>()?,
            _ => return Err(jdx_err::err!("{key} must be a string or array")),
        };
        Self::canonicalize_string_list(&mut values);
        Ok(values)
    }

    fn canonical_trust_policy_excludes_lockfile_value(&self) -> jdx_err::Result<Option<String>> {
        let excludes = self.trust_policy_excludes()?;
        Ok((!excludes.is_empty()).then(|| format!("{excludes:?}")))
    }

    fn canonical_allow_builds_lockfile_value(&self) -> jdx_err::Result<Option<String>> {
        Ok(match self.allow_builds()? {
            AllowBuilds::None => None,
            AllowBuilds::All => Some("true".into()),
            AllowBuilds::Packages(packages) => Some(format!("{packages:?}")),
        })
    }

    fn lockfile_options(&self) -> BTreeMap<String, String> {
        install_time_option_keys()
            .into_iter()
            .filter_map(|key| {
                let value = if key == "allow_builds" {
                    self.canonical_allow_builds_lockfile_value().ok().flatten()
                } else if key == "trust_policy_excludes" {
                    self.canonical_trust_policy_excludes_lockfile_value()
                        .ok()
                        .flatten()
                } else if key == "with" {
                    self.canonical_with_lockfile_value().ok().flatten()
                } else if key == "allow_exotic_deps" {
                    self.canonical_allow_exotic_deps_lockfile_value()
                        .ok()
                        .flatten()
                } else {
                    self.values.raw().opts.get(&key).map(|value| match value {
                        toml::Value::String(value) => value.clone(),
                        _ => value.to_string(),
                    })
                };
                value.map(|value| (key, value))
            })
            .collect()
    }
}

/// What [`aube_install_tree_health`] found in an install prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AubeTreeHealth {
    /// A virtual-store entry is a dangling link, or the store is unreadable.
    Broken,
    /// Every entry resolves, but some are links into a shared store that
    /// another process can still prune.
    Linked,
    /// Every entry is a real directory inside the prefix, which only changes
    /// when the prefix itself does.
    SelfContained,
}

/// Legacy embedded-aube installs linked each virtual-store entry into a shared
/// cache. The install prefix can outlive that cache, leaving the directory in
/// place while every package link is dangling. Check only the immediate
/// virtual-store entries: each represents a whole package tree, so this stays
/// cheap enough for mise's installed-version fast path. Only symlinks can
/// dangle, so the directory listing's file type settles every other entry
/// without a `stat`.
fn aube_install_tree_health(install_path: &Path) -> AubeTreeHealth {
    let mut health = AubeTreeHealth::SelfContained;
    for name in [".mise", ".aube"] {
        let virtual_store = install_path.join("node_modules").join(name);
        match virtual_store.symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return AubeTreeHealth::Broken,
            Ok(_) => {}
        }
        let Ok(entries) = std::fs::read_dir(&virtual_store) else {
            return AubeTreeHealth::Broken;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return AubeTreeHealth::Broken;
            };
            if entry
                .file_type()
                .is_ok_and(|file_type| !file_type.is_symlink())
            {
                // Windows junctions do not survive a tar round trip (CI caches of the
                // installs dir), leaving the package dir without its dependency links.
                if cfg!(windows) && !virtual_store_entry_links_dependencies(&entry.path()) {
                    return AubeTreeHealth::Broken;
                }
                continue;
            }
            if !entry.path().try_exists().unwrap_or(false) {
                return AubeTreeHealth::Broken;
            }
            health = AubeTreeHealth::Linked;
        }
    }
    health
}

/// Whether `dir` is an installed package: it has a manifest, and it is not a
/// Windows file symlink. An empty dir left where a link was lost does not count.
/// A tar restore with native symlinks can turn a directory link into a file
/// symlink that points at the right directory: Win32 opens through it, so the
/// manifest looks present, but node does not follow it as a directory.
fn dependency_is_present(dir: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTypeExt;
        if dir
            .symlink_metadata()
            .is_ok_and(|meta| meta.file_type().is_symlink_file())
        {
            return false;
        }
    }
    dir.join("package.json").try_exists().unwrap_or(false)
}

/// Whether every runtime dependency of the package in a virtual-store entry
/// (`<entry>/node_modules/<name>`) is linked beside it or bundled inside it.
/// The package is the one real directory there; its dependencies are links.
fn virtual_store_entry_links_dependencies(entry: &Path) -> bool {
    let modules = entry.join("node_modules");
    let Ok(children) = std::fs::read_dir(&modules) else {
        // Every package entry holds `node_modules`; only the hoisted-deps dir
        // (`.mise/node_modules`) legitimately lacks one.
        return entry.file_name().is_some_and(|name| name == "node_modules");
    };
    for child in children.flatten() {
        let mut package = child.path();
        let is_real_dir = |path: &Path| {
            path.symlink_metadata()
                .is_ok_and(|meta| meta.is_dir() && !meta.is_symlink())
        };
        if child.file_name().to_string_lossy().starts_with('@') {
            // A scope dir holds the real package when it is not a link itself.
            let Ok(scoped) = std::fs::read_dir(&package) else {
                continue;
            };
            let Some(inner) = scoped.flatten().map(|e| e.path()).find(|p| is_real_dir(p)) else {
                continue;
            };
            package = inner;
        } else if !is_real_dir(&package) {
            continue;
        }
        let Ok(manifest) = std::fs::read(package.join("package.json")) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_slice::<serde_json::Value>(&manifest) else {
            continue;
        };
        let Some(deps) = manifest.get("dependencies").and_then(|d| d.as_object()) else {
            continue;
        };
        let optional = manifest
            .get("optionalDependencies")
            .and_then(|d| d.as_object());
        for dep in deps.keys() {
            if optional.is_some_and(|o| o.contains_key(dep)) {
                continue;
            }
            if !dependency_is_present(&modules.join(dep))
                && !dependency_is_present(&package.join("node_modules").join(dep))
            {
                return false;
            }
        }
    }
    true
}

/// The `npm` that `npm view` should run, resolved from the child PATH on unix.
///
/// `dependency_env` already drops this mise's own shims dir, but it recognizes shims by
/// location only. A mise shim from another data dir — an outer mise's shims while HOME or
/// MISE_DATA_DIR point elsewhere, as in test runners and CI — still resolves as `npm`,
/// re-enters mise, and runs `npm view` again for every `latest` npm tool (#14068). Skip
/// any candidate that is this mise binary. When that was the only npm, fail instead of
/// spawning it; when there is no npm at all, keep the bare name and today's error.
///
/// Skipping that `npm` is not enough. npm is usually a `#!/usr/bin/env node` script, so the
/// child looks `node` up on the same PATH and finds the `node` shim next to the skipped
/// `npm` (#16066). So this also removes from the child PATH in `env` every directory whose
/// `node` is this mise binary. A directory whose only mise entry is `npm` stays: a real
/// `node` beside it may be the one npm needs, and we never run npm by bare name.
#[cfg(unix)]
fn npm_view_program(env: &mut BTreeMap<String, String>) -> jdx_err::Result<OsString> {
    npm_view_program_in(env, &std::env::current_dir()?)
}

/// `npm_view_program` with an explicit directory for relative and empty PATH entries.
#[cfg(unix)]
fn npm_view_program_in(
    env: &mut BTreeMap<String, String>,
    cwd: &Path,
) -> jdx_err::Result<OsString> {
    let Some(path) = env.get(&*crate::env::PATH_KEY) else {
        return Ok(OsString::from("npm"));
    };
    let mut kept = Vec::new();
    let mut removed_any = false;
    let mut program = None;
    let mut skipped_mise_shim = None;
    for entry in std::env::split_paths(path) {
        if crate::file::is_mise_dispatch_dir(&entry) {
            removed_any = true;
            continue;
        }
        // An empty PATH entry means the current directory. Returning a relative candidate
        // would make the child search PATH again and find the shim skipped here.
        let dir = if entry.as_os_str().is_empty() {
            cwd.to_path_buf()
        } else if entry.is_relative() {
            cwd.join(&entry)
        } else {
            entry.clone()
        };
        let candidate = dir.join("npm");
        let has_npm = candidate.is_file() && crate::file::is_spawnable(&candidate);
        let npm_is_mise = has_npm && super::which::is_mise_binary(&candidate);
        if npm_is_mise {
            skipped_mise_shim.get_or_insert(candidate.clone());
        }
        if super::which::is_mise_binary(&dir.join("node")) {
            removed_any = true;
            continue;
        }
        if has_npm && !npm_is_mise && program.is_none() {
            program = Some(candidate);
        }
        kept.push(entry);
    }
    if removed_any {
        let joined = std::env::join_paths(&kept)?;
        env.insert(
            crate::env::PATH_KEY.to_string(),
            joined.to_string_lossy().into_owned(),
        );
    }
    match (program, skipped_mise_shim) {
        (Some(npm), _) => Ok(npm.into_os_string()),
        (None, Some(shim)) => Err(jdx_err::err!(
            "npm.shell_out needs npm, but the only npm on PATH is a mise shim ({}); running it would re-enter mise. Install node first (`mise install node`) or disable npm.shell_out.",
            shim.display()
        )),
        (None, None) => Ok(OsString::from("npm")),
    }
}

#[cfg(test)]
fn aube_install_tree_is_healthy(install_path: &Path) -> bool {
    aube_install_tree_health(install_path) != AubeTreeHealth::Broken
}

/// Install prefixes already found self-contained in this process. One command
/// asks about the same prefix many times (hook-env checks each npm tool about
/// eight times), and a large tree has hundreds of entries to list. Only
/// self-contained trees are kept: a linked tree can break when another process
/// prunes the shared store, and a broken one can be repaired in this process,
/// so both are checked again each time. An uninstalled prefix fails the
/// existence check before this one.
static SELF_CONTAINED_AUBE_INSTALLS: LazyLock<Mutex<HashSet<PathBuf>>> =
    LazyLock::new(Default::default);

/// Drop a prefix from [`SELF_CONTAINED_AUBE_INSTALLS`] before this process
/// replaces or removes it.
fn forget_aube_install_health(install_path: &Path) {
    SELF_CONTAINED_AUBE_INSTALLS
        .lock()
        .unwrap()
        .remove(install_path);
    let _ = std::fs::remove_file(aube_health_marker(install_path));
}

/// Where a self-contained verdict for `install_path` is remembered across
/// processes. It lives in the state dir rather than the install prefix so a CI
/// cache that restores only the installs dir cannot carry a stale verdict
/// along with a tree that lost its Windows junctions.
fn aube_health_marker(install_path: &Path) -> PathBuf {
    crate::dirs::STATE
        .join("npm-tree-health")
        .join(crate::hash::hash_to_str(&install_path.to_string_lossy()))
}

/// Identifies the state of the virtual stores: their modification times change
/// whenever an entry is added or removed, which is what a reinstall does.
fn aube_virtual_store_stamp(install_path: &Path) -> Option<String> {
    let mut stamp = String::new();
    for name in [".mise", ".aube"] {
        let store = install_path.join("node_modules").join(name);
        let nanos = |time: std::io::Result<std::time::SystemTime>| {
            time.ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |duration| duration.as_nanos())
        };
        let meta = store.symlink_metadata().ok();
        // The creation time is when this copy of the directory was made: an archive
        // restore keeps the stored mtimes but creates the directories anew.
        match meta.map(|meta| (nanos(meta.modified()), nanos(meta.created()))) {
            Some((modified, created)) => {
                stamp.push_str(&format!("{name}={modified}/{created};"));
            }
            None if store.exists() => return None,
            None => {}
        }
    }
    Some(stamp)
}

/// Whether an earlier mise process found this prefix self-contained and its
/// virtual stores have not changed since. On Windows the check behind it reads
/// every package manifest in the tree, which takes seconds on a large tool and
/// would otherwise run in every `hook-env`.
fn aube_health_marker_matches(install_path: &Path) -> bool {
    let Some(stamp) = aube_virtual_store_stamp(install_path) else {
        return false;
    };
    std::fs::read_to_string(aube_health_marker(install_path)).is_ok_and(|saved| saved == stamp)
}

fn write_aube_health_marker(install_path: &Path) {
    let Some(stamp) = aube_virtual_store_stamp(install_path) else {
        return;
    };
    let marker = aube_health_marker(install_path);
    if let Some(parent) = marker.parent()
        && let Err(err) = std::fs::create_dir_all(parent)
    {
        trace!("failed to create npm tree health dir: {err}");
        return;
    }
    if let Err(err) = std::fs::write(&marker, stamp) {
        trace!("failed to write npm tree health marker: {err}");
    }
}

fn aube_install_tree_is_healthy_cached(install_path: &Path) -> bool {
    if SELF_CONTAINED_AUBE_INSTALLS
        .lock()
        .unwrap()
        .contains(install_path)
    {
        return true;
    }
    if cfg!(windows) && aube_health_marker_matches(install_path) {
        SELF_CONTAINED_AUBE_INSTALLS
            .lock()
            .unwrap()
            .insert(install_path.to_path_buf());
        return true;
    }
    match aube_install_tree_health(install_path) {
        AubeTreeHealth::Broken => false,
        AubeTreeHealth::Linked => true,
        AubeTreeHealth::SelfContained => {
            SELF_CONTAINED_AUBE_INSTALLS
                .lock()
                .unwrap()
                .insert(install_path.to_path_buf());
            if cfg!(windows) {
                write_aube_health_marker(install_path);
            }
            true
        }
    }
}

#[async_trait]
impl Backend for NPMBackend {
    /// The embedded installer reports resolve → fetch → link through
    /// [`AubeProgress`]; these are aube's own bar weights for those phases.
    /// The subprocess package managers never advance operations, so for them
    /// the bar simply waits for the worker like any plugin backend.
    async fn install_operation_weights(
        &self,
        _tv: &ToolVersion,
        _ctx: &InstallContext,
    ) -> Vec<f64> {
        AUBE_OPERATION_WEIGHTS.to_vec()
    }

    fn option_spec(&self) -> Option<crate::backend::OptionSpec> {
        Some(crate::backend::OptionSpec::new(&["tool_npm_options"]))
    }

    fn get_type(&self) -> BackendType {
        BackendType::Npm
    }

    fn is_backend_prerelease(&self, version: &str) -> bool {
        is_semver_prerelease(version)
    }

    fn ba(&self) -> &Arc<BackendArg> {
        &self.ba
    }

    fn is_install_path_healthy(&self, install_path: &Path) -> bool {
        aube_install_tree_is_healthy_cached(install_path)
    }

    async fn uninstall_version_impl(
        &self,
        _config: &Arc<Config>,
        _pr: &dyn SingleReport,
        tv: &ToolVersion,
    ) -> Result<()> {
        forget_aube_install_health(&tv.install_path());
        Ok(())
    }

    fn get_dependencies(&self) -> jdx_err::Result<Vec<&str>> {
        // Version queries hit the npm registry over HTTP and installs use the
        // embedded aube package manager, so by default neither needs a
        // package-manager binary. `node` is listed so an already-configured node
        // installs first when a package or lifecycle script needs it; backend
        // dependencies do not add missing tools, and not every package needs node.
        // Explicit non-aube package managers — or `npm.shell_out` — need their CLI
        // on PATH.
        let shell_out = Settings::get().npm.shell_out;
        let installer = Self::resolved_package_manager();

        // Avoid a circular dependency when installing the configured external
        // package manager itself (e.g. npm:bun with package_manager=bun): it is
        // not its own dependency, and npm bootstraps it when no copy of it is
        // around (`installer_for_install`). Embedded aube has no such
        // cycle — it installs any package, including bun/pnpm/npm.
        if self.is_own_installer(installer) {
            return Ok(vec!["node", "npm"]);
        }

        let mut deps = vec!["node"];
        // `shell_out` routes metadata through `npm view`, which needs npm even
        // when an explicit non-npm installer does the install.
        if shell_out {
            deps.push("npm");
        }
        match installer {
            // Embedded aube — no external package-manager binary required.
            NpmPackageManager::Auto | NpmPackageManager::Aube => {}
            NpmPackageManager::AubeCli => deps.push("aube"),
            NpmPackageManager::Npm => {
                if !deps.contains(&"npm") {
                    deps.push("npm");
                }
            }
            NpmPackageManager::Bun => deps.push("bun"),
            NpmPackageManager::Pnpm => deps.push("pnpm"),
        }
        Ok(deps)
    }

    /// NPM installs packages from npm registry using version specs (e.g., eslint@8.0.0).
    /// It doesn't support installing from direct URLs, so lockfile URLs are not applicable.
    fn supports_lockfile_url(&self) -> bool {
        false
    }

    fn validate_locked_graph(&self, config: &Config, tv: &ToolVersion) -> Result<()> {
        let request_options = tv.request.options().literal();
        self.ensure_with_is_locked(&self.with_packages(&NpmOptions::new(&request_options))?)?;
        let source_lockfile_version = self.aube_lockfile_version(config, tv)?;
        self.check_aube_graph_requirement(
            config,
            tv,
            Self::resolved_package_manager(),
            source_lockfile_version,
            true,
        )?;
        match &tv.aube_lock {
            Some(lock) => self.validate_aube_lock(tv, lock.load()?),
            None => Ok(()),
        }
    }

    fn get_optional_dependencies(&self) -> jdx_err::Result<Vec<&str>> {
        Ok(vec!["aube"])
    }

    fn resolve_lockfile_options(
        &self,
        request: &ToolRequest,
        _target: &PlatformTarget,
    ) -> Result<BTreeMap<String, String>> {
        let opts = request.options().literal();
        Ok(NpmOptions::new(&opts).lockfile_options())
    }

    /// The package manager decides how the package tree is laid out under the install
    /// directory (`node_modules` plus linked bins for the embedded aube, a global prefix
    /// for npm, bun and pnpm), so installs made with different ones are different installs
    /// of one version. The embedded aube is the default and adds nothing, which keeps its
    /// identity free of this setting.
    fn install_identity_options(&self, tv: &ToolVersion) -> BTreeMap<String, String> {
        let mut options = super::static_helpers::request_identity_options(self, tv);
        let package_manager = Self::resolved_package_manager();
        if package_manager != NpmPackageManager::Aube {
            options.insert(
                NPM_PACKAGE_MANAGER_IDENTITY_KEY.to_string(),
                package_manager.to_string(),
            );
        }
        options
    }

    /// A package `.npmrc` routes to another registry is not the public npm
    /// package of the same name, so it has no known advisory source.
    async fn advisory_queries(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
    ) -> Vec<crate::audit::AdvisoryQuery> {
        let name = self.tool_name();
        // `config` is the one asking for the version, whose `[env]` can name
        // another registry than the current directory's in a monorepo.
        match npm_registry::package_registry(config, &name).await {
            Ok(registry) if npm_registry::is_public_registry(&registry) => {}
            Ok(_) => return vec![],
            // The name is not sent to OSV without knowing it is a public one.
            Err(err) => {
                warn!("not checking npm:{name}, its registry could not be read: {err:#}");
                return vec![];
            }
        }
        crate::audit::queries_for(&self.get_type(), &name, &tv.version)
    }

    /// A registry other than npmjs.org, from `.npmrc` or `NPM_CONFIG_*`, lists
    /// its own versions, which the shared versions host cannot know.
    ///
    /// `npm.shell_out` lists through `npm view` in the dependency environment,
    /// whose registry settings mise does not interpret, so it always lists
    /// directly. Its cache is keyed by what `npm` reads there, so one
    /// registry's list is not reused for another.
    async fn remote_version_cache_context(&self, config: &Arc<Config>) -> Result<Option<String>> {
        // A tarball URL is not a package name, and no registry lists it.
        if is_tarball_spec(&self.tool_name()) {
            return Ok(None);
        }
        if Settings::get().npm.shell_out {
            let env = self.dependency_env(config).await?;
            // `npm view` resolves its registry from the whole environment, since
            // an `.npmrc` can interpolate any variable (`registry=${REGISTRY}`),
            // and from the `.npmrc` files it finds: the global config, the user config (under
            // `HOME`, `USERPROFILE`, or `NPM_CONFIG_USERCONFIG`) and the one in
            // the prefix it runs in. Hash all of them.
            let env_path = |name: &str| {
                env.iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(name))
                    .map(|(_, path)| PathBuf::from(path))
            };
            let user_config = env_path("npm_config_userconfig");
            // The global config: the file `NPM_CONFIG_GLOBALCONFIG` names, or
            // `etc/npmrc` under the prefix an environment variable sets.
            let global_configs = env_path("npm_config_globalconfig").into_iter().chain(
                ["npm_config_prefix", "prefix"]
                    .into_iter()
                    .filter_map(env_path)
                    .map(|prefix| prefix.join("etc").join("npmrc")),
            );
            let homes = ["HOME", "USERPROFILE"]
                .into_iter()
                .filter_map(|key| env.get(key))
                .map(|home| PathBuf::from(home).join(".npmrc"));
            let prefix = Self::npm_meta_prefix().ok().map(|dir| dir.join(".npmrc"));
            let npmrcs = user_config
                .into_iter()
                .chain(global_configs)
                .chain(homes)
                .chain(prefix)
                .map(|path| std::fs::read_to_string(path).ok())
                .collect::<Vec<_>>();
            // Only what decides npm's registry stays in the key: its own
            // `NPM_CONFIG_*` settings, the variables that locate its config
            // files, and any variable an `.npmrc` interpolates
            // (`registry=${MISE_ENV}`). The rest of the environment (mise's
            // `MISE_OFFLINE`, session state, `PATH`) changes with how mise runs
            // and would only miss the cache, an offline run most of all.
            static VAR_REF: LazyLock<regex::Regex> =
                LazyLock::new(|| regex::Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)").unwrap());
            let referenced = npmrcs
                .iter()
                .flatten()
                .flat_map(|rc| VAR_REF.captures_iter(rc))
                .map(|cap| cap[1].to_ascii_lowercase())
                .collect::<HashSet<_>>();
            let env = env
                .iter()
                .filter(|(key, _)| {
                    let key = key.to_ascii_lowercase();
                    referenced.contains(&key)
                        || key.starts_with("npm_config_")
                        || matches!(key.as_str(), "home" | "userprofile" | "prefix")
                })
                .collect::<BTreeMap<_, _>>();
            return Ok(Some(crate::hash::hash_to_str(&(env, npmrcs))));
        }
        let registry = npm_registry::package_registry(config, &self.tool_name()).await?;
        Ok((!npm_registry::is_public_registry(&registry)).then_some(registry))
    }

    async fn _list_remote_versions(
        &self,
        config: &Arc<Config>,
    ) -> jdx_err::Result<Vec<VersionInfo>> {
        let name = self.tool_name();
        if is_git_spec(&name) {
            // A git source has no registry history; the only version is the
            // commit its default branch currently points at. A pinned ref
            // never needs it, so a failed lookup must not block that install.
            if !git_tracks_head(&name) {
                return Ok(vec![VersionInfo {
                    version: "latest".to_string(),
                    ..Default::default()
                }]);
            }
            return Ok(match git_head(self.ba(), &git_remote(&name)).await {
                Ok(version) => vec![VersionInfo {
                    version,
                    ..Default::default()
                }],
                Err(err) => {
                    debug!(
                        "could not resolve the default branch of {}: {err:#}",
                        redact_credentials(&name)
                    );
                    vec![]
                }
            });
        }
        if is_tarball_spec(&name) {
            // A tarball has no version list; its one version is its content.
            return Ok(match tarball_digest(self.ba(), &name).await {
                Ok(version) => vec![VersionInfo {
                    version,
                    ..Default::default()
                }],
                Err(err) => {
                    debug!("could not fetch {}: {err:#}", redact_credentials(&name));
                    vec![]
                }
            });
        }
        if Settings::get().npm.shell_out {
            return self.list_remote_versions_npm_view(config).await;
        }
        // Query the registry directly over HTTP so node/npm are not required
        // for version metadata. User .npmrc and NPM_CONFIG_* registry/auth
        // settings still apply via aube-registry's config loader.
        timeout::run_with_timeout_async(
            async || npm_registry::list_versions(config, &self.tool_name()).await,
            Settings::get().fetch_remote_versions_timeout(),
        )
        .await
    }

    fn is_rolling_channel(&self, version: &str) -> bool {
        version == "latest" && tracks_source_head(&self.tool_name())
    }

    /// The versions of a tarball or of a git source tracking HEAD are digests
    /// and commit SHAs, which an ordering would use to miss an installed one
    /// that sorts above the new one. They are only ever equal or different.
    fn versions_are_unordered(&self, _request: &str) -> bool {
        tracks_source_head(&self.tool_name())
    }

    fn latest_installed_channel_version(&self, _channel: &str) -> Option<String> {
        // Every installed version of a tarball URL is a digest of that URL, and
        // digests have no order, so the latest is the one installed last. This
        // lets `hook-env`, which resolves offline, find it instead of reporting
        // the literal `latest` as missing.
        if is_tarball_spec(&self.tool_name()) {
            // Install state records the directory that supplied the tool, which
            // is a shared or system one when nothing is installed for the user.
            let installs = crate::toolset::install_state::get_tool(&self.ba().short)
                .and_then(|tool| tool.installs_path)
                .unwrap_or_else(|| self.ba().installs_path().to_path_buf());
            return crate::file::dir_subdirs(&installs)
                .unwrap_or_default()
                .into_iter()
                .filter(|v| !v.starts_with('.') && v != "latest")
                .filter(|v| !crate::runtime_symlinks::is_runtime_symlink(&installs.join(v)))
                .filter(|v| {
                    // An identity-layout version is a link, and its marker is
                    // keyed by the installation the link names.
                    let key = crate::install_layout::resolver::link_target(&installs.join(v))
                        .and_then(|install| {
                            install.file_name().map(|n| n.to_string_lossy().to_string())
                        })
                        .unwrap_or_else(|| v.clone());
                    !crate::toolset::install_state::is_incomplete(self.ba(), &key)
                })
                .filter_map(|v| {
                    let modified = installs
                        .join(&v)
                        .metadata()
                        .and_then(|m| m.modified())
                        .ok()?;
                    Some((modified, v))
                })
                .max()
                .map(|(_, v)| v);
        }
        // Installed commits do not record whether they came from a rolling HEAD.
        None
    }

    async fn resolve_channel_version(
        &self,
        _config: &Arc<Config>,
        version: &str,
    ) -> Result<Option<String>> {
        if !self.is_rolling_channel(version) {
            return Ok(None);
        }
        let name = self.tool_name();
        if is_tarball_spec(&name) {
            return tarball_digest(self.ba(), &name).await.map(Some);
        }
        git_head(self.ba(), &git_remote(&name)).await.map(Some)
    }

    fn requires_concrete_channel_version(&self, version: &str) -> bool {
        self.is_rolling_channel(version)
    }

    async fn latest_stable_version(&self, config: &Arc<Config>) -> jdx_err::Result<Option<String>> {
        let name = self.tool_name();
        if is_tarball_spec(&name) {
            return tarball_digest(self.ba(), &name).await.map(Some);
        }
        if is_git_spec(&name) {
            if !git_tracks_head(&name) {
                return Ok(Some("latest".to_string()));
            }
            return git_head(self.ba(), &git_remote(&name)).await.map(Some);
        }
        if Settings::get().npm.shell_out {
            self.ensure_npm_for_version_check(config).await;
        }

        // The registry that answers decides `latest`, as it decides the list.
        let context = self.remote_version_cache_context(config).await?;
        let cache = self.latest_version_cache(context.as_deref());
        let cache = cache.lock().await;
        let this = self;
        // Like the version list, a dist-tag read from a cached packument of
        // unknown age is used but not saved (see `remote_versions_may_be_stale`).
        let may_be_stale = self.remote_versions_may_be_stale();
        let fetched = std::sync::atomic::AtomicBool::new(false);
        timeout::run_with_timeout_async(
            async || {
                cache
                    .get_or_try_init_async_if(
                        async || {
                            fetched.store(true, std::sync::atomic::Ordering::Relaxed);
                            if Settings::get().npm.shell_out {
                                return this.latest_dist_tag_npm_view(config).await;
                            }
                            npm_registry::latest_dist_tag(config, &this.tool_name()).await
                        },
                        |_| !may_be_stale || !fetched.load(std::sync::atomic::Ordering::Relaxed),
                    )
                    .await
            },
            Settings::get().fetch_remote_versions_timeout(),
        )
        .await
    }

    /// In the offline modes the packument comes from aube-registry's cache
    /// however old it is, so lists and dist-tags built from it are not saved.
    /// `npm view` and git or tarball sources ask their source instead.
    fn remote_versions_may_be_stale(&self) -> bool {
        let name = self.tool_name();
        !Settings::get().npm.shell_out
            && !is_git_spec(&name)
            && !is_tarball_spec(&name)
            && npm_registry::serves_unrevalidated_packuments()
    }

    async fn resolve_exact_version(
        &self,
        _config: &Arc<Config>,
        version: &str,
    ) -> jdx_err::Result<Option<String>> {
        // npm registry versions are strict semver and dist-tags may not be
        // valid semver, so a full semver request is exact. Installation
        // passes `pkg@version` through to the package manager, which fails
        // when the version does not exist upstream.
        Ok(versions::SemVer::new(version).map(|_| version.to_string()))
    }

    async fn prepare_install_version(
        &self,
        ctx: &InstallContext,
        mut tv: ToolVersion,
    ) -> Result<ToolVersion> {
        let package_manager = self.installer_for_install(ctx, &tv).await.package_manager;
        if ctx.locked {
            let request_options = tv.request.options().literal();
            self.ensure_with_is_locked(&self.with_packages(&NpmOptions::new(&request_options))?)?;
        }
        if package_manager == NpmPackageManager::Aube
            && tv.aube_lock.is_none()
            && let Some(version) = tv
                .aube_install_path_version()
                .or_else(|| tv.legacy_aube_install_path_version())
                .map(str::to_string)
        {
            tv.version = version;
        }
        // An upgrade resolves a new version outside the lockfile, but must
        // still satisfy the graph requirements of the entry it will replace.
        let source_lockfile_version = self.aube_lockfile_version(&ctx.config, &tv)?;
        self.check_aube_graph_requirement(
            &ctx.config,
            &tv,
            package_manager,
            source_lockfile_version,
            ctx.locked,
        )?;
        // A tarball URL has no dependency graph (see `resolve_aube_lock`); its
        // version, the digest, is all the lockfile holds.
        let graph_wanted = !is_tarball_spec(&self.tool_name());
        if let Some(lock) = &tv.aube_lock
            && lock
                .load()
                .is_ok_and(|lock| !self.installs_stored_aube_lock(lock, ctx.locked))
        {
            tv.aube_lock = None;
        }
        if package_manager == NpmPackageManager::Aube
            && graph_wanted
            && tv.aube_lock.is_none()
            && (source_lockfile_version.is_some_and(|v| v >= 2)
                || Self::aube_lock_creation_enabled(&ctx.config, &tv)?)
        {
            tv.aube_lock = Some(self.resolve_aube_lock(&ctx.config, &tv).await?);
        }
        if let Some(lock) = &tv.aube_lock {
            let lock = if !ctx.locked && lock.load().is_err() {
                lock.refresh()?
            } else {
                lock.clone()
            };
            self.validate_aube_lock(&tv, lock.load()?)?;
            tv.aube_lock = Some(lock);
        }
        Ok(tv)
    }

    async fn verify_install_feasible(&self, ctx: &InstallContext, tv: &ToolVersion) -> Result<()> {
        let request_options = tv.request.options().literal();
        if self
            .with_packages(&NpmOptions::new(&request_options))?
            .is_empty()
        {
            return Ok(());
        }
        let package_manager = self.installer_for_install(ctx, tv).await.package_manager;
        if package_manager != NpmPackageManager::Aube {
            jdx_err::bail!(
                "npm:{} sets with, which needs the embedded aube installer, but it installs with {package_manager}; \
                 remove the with option or set npm.package_manager to aube",
                self.display_tool_name()
            );
        }
        Ok(())
    }

    async fn is_install_satisfied(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
        check_symlink: bool,
    ) -> Result<bool> {
        // A `node` added, changed or removed since the install, or a bound Node that has
        // since been uninstalled, needs the executables bound again.
        let request_options = tv.request.options().literal();
        let selected_node = NpmOptions::new(&request_options).selected_node()?;
        if self.is_version_installed(config, tv, check_symlink)
            && !bound_node_matches(&tv.install_path(), selected_node)
        {
            return Ok(false);
        }
        if tv.aube_lock.is_some() && !Self::uses_embedded_aube() {
            return Ok(false);
        }
        if Self::uses_embedded_aube()
            && tv.aube_lock.is_none()
            && !is_tarball_spec(&self.tool_name())
        {
            let source_lockfile_version = self.aube_lockfile_version(config, tv)?;
            if source_lockfile_version.is_some_and(|version| version >= 2)
                || Self::aube_lock_creation_enabled(config, tv)?
            {
                return Ok(false);
            }
        }
        Ok(self.is_version_installed(config, tv, check_symlink))
    }

    async fn install_version_(
        &self,
        ctx: &InstallContext,
        mut tv: ToolVersion,
    ) -> Result<ToolVersion> {
        self.verify_install_feasible(ctx, &tv).await?;
        forget_aube_install_health(&tv.install_path());
        let installer = self.installer_for_install(ctx, &tv).await;
        let package_manager = installer.package_manager;
        // A copy installing itself was already found, possibly where this check does not look.
        if package_manager == NpmPackageManager::Npm || !self.is_own_installer(package_manager) {
            self.check_install_deps(&ctx.config, package_manager, Some(&ctx.ts))
                .await;
        }
        let request_options = tv.request.options().literal();
        let options = NpmOptions::new(&request_options);
        // Lock lookup needs matching install options, but the repository a
        // package was built from does not depend on them, nor on the version:
        // load the pin by package, of this version or, when it is not locked
        // yet, of the package, so an option change or an upgrade cannot swap
        // the repository before the install is verified.
        //
        // The pin is loaded even with verification off, so the lock entry
        // written for the new options keeps it for when it is turned back on.
        if tv.npm_provenance.is_none() {
            tv.npm_provenance = crate::lockfile::get_locked_npm_provenance(
                &ctx.config,
                &tv.request,
                &tv.version,
                &tv.ba().stored_full(),
            )?;
        }
        // A checksum without an aube lock installs a downloaded local archive,
        // which aube builds no provenance subject for. Only the paranoid
        // category treats that as an error; `npm.provenance` alone, which is
        // on by default, leaves such an install unchecked.
        // A tool whose lockfile entry pins a repository is refused too, before
        // any install script can run.
        let pinned = Self::provenance_enabled() && tv.npm_provenance.is_some();
        if (Self::provenance_required() || pinned)
            && options.checksum().is_some()
            && tv.aube_lock.is_none()
        {
            jdx_err::bail!(
                "npm:{} has a checksum and no aube lock, so it installs a local archive that provenance cannot be verified for; \
                 lock the tool, or turn off npm.provenance and the paranoid provenance category",
                self.display_tool_name()
            );
        }
        let with = self.with_packages(&options)?;
        let bound_node = self
            .selected_node_binding(ctx, &tv, &options, package_manager)
            .await?;
        let package = self.package_install_spec(ctx, &tv, &options).await?;
        let install_before_args = match ctx.before_date {
            Some(before_date) => {
                self.warn_if_package_manager_may_not_support_release_age(ctx, &installer)
                    .await;
                self.build_transitive_release_age_args(&ctx.config, &installer, before_date)
                    .await
            }
            None => Vec::new(),
        };
        // Only the embedded aube runs the verifier. The paranoid category, and a
        // repository pinned in mise.lock, refuse another installer rather than
        // install without the check; `npm.provenance` alone, which is on by
        // default, leaves it unchecked.
        if !matches!(package_manager, NpmPackageManager::Aube) {
            let pinned = Self::provenance_enabled() && tv.npm_provenance.is_some();
            if Self::provenance_required() || pinned {
                jdx_err::bail!(
                    "npm:{} installs with {package_manager}, which cannot verify provenance{}; \
                     set npm.package_manager to aube, or turn off npm.provenance and the paranoid provenance category",
                    self.display_tool_name(),
                    if pinned {
                        ", and mise.lock pins it to a repository"
                    } else {
                        ""
                    }
                );
            }
            debug!(
                "npm:{} installs with {package_manager}, which cannot verify provenance",
                self.display_tool_name()
            );
        }
        match package_manager {
            NpmPackageManager::Auto => unreachable!("auto package manager should be resolved"),
            NpmPackageManager::Aube => {
                let verifier = self.provenance_verifier(&ctx.config, &tv);
                let install_path = tv.install_path();
                let receipt = bound_node_receipt(&install_path);
                if receipt.exists() {
                    crate::file::remove_file(&receipt)?;
                }
                self.install_via_aube_embed(
                    ctx,
                    &tv,
                    &options,
                    &package,
                    verifier.as_ref(),
                    bound_node.as_ref().map(|bound| bound.node.as_path()),
                )
                .await?;
                unlink_with_bins(&install_path, &with)?;
                if let Some(bound) = &bound_node {
                    bound.write(&install_path)?;
                }
                if let Some(verifier) = verifier {
                    match verifier.verified_repository() {
                        Some(repository) => {
                            tv.npm_provenance = Some(PackageProvenance { repository })
                        }
                        // A source the verifier is never shown, such as a git
                        // spec, cannot satisfy a pin.
                        None if tv.npm_provenance.is_some() => jdx_err::bail!(
                            "npm:{} is pinned to a provenance repository in mise.lock, but its install has no provenance to verify; \
                             remove the pin or turn off npm.provenance",
                            self.display_tool_name()
                        ),
                        None => {}
                    }
                }
            }
            NpmPackageManager::AubeCli => {
                self.install_via_aube_cli(ctx, &tv, &options, &package)
                    .await?;
            }
            NpmPackageManager::Bun => {
                // bun links the package's own executables here. Create it up
                // front so `list_bin_paths` never falls back to the
                // `node_modules/.bin` that holds every dependency's executables.
                let bin_dir = tv.install_path().join("bin");
                crate::file::create_dir_all(&bin_dir)?;
                // Marks the install for `bin_paths_for_install_path`, which
                // cannot rely on bun's lockfile: `--no-save` skips it.
                crate::file::write(bun_install_marker(&tv.install_path()), "")?;
                let allow_builds = options.allow_builds()?;
                write_bun_global_manifest(&tv.install_path(), &allow_builds)?;
                let bun = self.installer_program(ctx, &installer, "bun").await;
                let install_env = self.installer_env(ctx).await?;
                let tool_paths = ctx.ts.list_paths(&ctx.config).await;
                let dependency_paths = self
                    .dependency_toolset(&ctx.config)
                    .await?
                    .list_paths(&ctx.config)
                    .await;
                let bun_command = || -> Result<CmdLineRunner> {
                    CmdLineRunner::new(&bun)
                        .with_pr(ctx.pr.as_ref())
                        .envs(&install_env)
                        .env_values(tv.install_env())
                        .env("BUN_INSTALL_GLOBAL_DIR", tv.install_path())
                        .env("BUN_INSTALL_BIN", &bin_dir)
                        .prepend_path(tool_paths.clone())?
                        .prepend_path(dependency_paths.clone())
                        .map(|cmd| cmd.current_dir(tv.install_path()))
                        .and_then(|cmd| self.without_own_shims(cmd))
                };
                let mut cmd = bun_command()?
                    .arg("install")
                    .arg(&package)
                    .arg("--global")
                    // Isolated linker does not symlink binaries into BUN_INSTALL_BIN properly.
                    // https://github.com/jdx/mise/discussions/7541
                    .arg("--linker")
                    .arg("hoisted")
                    .args(install_before_args);
                if let Some(args) = options.bun_args() {
                    cmd = cmd.args(shell_words::split(args)?);
                }
                cmd.execute()?;
                if matches!(allow_builds, AllowBuilds::All) {
                    // Bun has no install flag that trusts every dependency, and
                    // the names are unknown until the install resolves them. Run
                    // the scripts the install blocked, as `bun pm trust` does.
                    // That command fails when no blocked script is left, so ask
                    // first: `bun pm untrusted` only lists, and runs no script
                    // whose output could be mistaken for bun's.
                    let untrusted = bun_command()?
                        .args(["pm", "untrusted", "--global"])
                        .read()
                        .await?;
                    if bun_has_untrusted_scripts(&untrusted) {
                        bun_command()?
                            .args(["pm", "trust", "--all", "--global"])
                            .execute()?;
                    }
                }
            }
            NpmPackageManager::Pnpm => {
                // Absolute, as pnpm installing itself runs in another directory.
                let global_dir = std::path::absolute(tv.install_path())?;
                let bin_dir = global_dir.join("bin");
                crate::file::create_dir_all(&bin_dir)?;
                let pnpm_version = self.installer_version(ctx, &installer, "pnpm").await;
                let use_global_dir_env = Self::pnpm_uses_global_dir_env(pnpm_version.as_deref());
                let mut cmd =
                    CmdLineRunner::new(self.installer_program(ctx, &installer, "pnpm").await)
                        .arg("add")
                        .arg("--global")
                        .arg(&package)
                        .args(install_before_args)
                        .with_pr(ctx.pr.as_ref())
                        .envs(self.installer_env(ctx).await?)
                        .env_values(tv.install_env())
                        .prepend_path(ctx.ts.list_paths(&ctx.config).await)?
                        .prepend_path(
                            self.dependency_toolset(&ctx.config)
                                .await?
                                .list_paths(&ctx.config)
                                .await,
                        )?
                        // required to avoid pnpm error "global bin dir isn't in PATH"
                        // https://github.com/pnpm/pnpm/issues/9333
                        .prepend_path(vec![bin_dir.clone()])?
                        // pnpm 11+ links packages through a global virtual store outside the
                        // install dir by default, which breaks a restored MISE_DATA_DIR cache.
                        // `virtualStoreType` only exists in newer pnpm, so use the setting
                        // every pnpm 11+ honors. pnpm 10 and older have no global store.
                        .env("PNPM_CONFIG_ENABLE_GLOBAL_VIRTUAL_STORE", "false");
                if use_global_dir_env {
                    // pnpm 12's replacement Rust CLI does not accept both path settings
                    // as flags, but reads them from PNPM_CONFIG_* environment variables.
                    cmd = cmd
                        .env("PNPM_CONFIG_GLOBAL_DIR", &global_dir)
                        .env("PNPM_CONFIG_GLOBAL_BIN_DIR", &bin_dir);
                } else {
                    cmd = cmd
                        .arg("--global-dir")
                        .arg(&global_dir)
                        .arg("--global-bin-dir")
                        .arg(&bin_dir);
                }
                if let Some(args) = options.pnpm_args() {
                    cmd = cmd.args(shell_words::split(args)?);
                }
                cmd = cmd.args(options.allow_build_args()?);
                if self.is_own_installer(NpmPackageManager::Pnpm) {
                    // Where its version, and so the flags above, came from.
                    cmd = cmd.current_dir(Self::self_install_dir(&tv));
                }
                self.without_own_shims(cmd)?.execute()?;
            }
            _ => {
                let self_install = self.is_own_installer(Self::resolved_package_manager());
                // With no copy to run, bare `npm` could only be mise's shim, which would wait
                // on the lock this install holds.
                if self_install && installer.outside_mise.is_none() {
                    jdx_err::bail!(
                        "npm:{} needs an npm outside mise's shims to install it: \
                         install node, or set npm.package_manager to aube",
                        self.display_tool_name()
                    );
                }
                let npm_args = options.npm_args().map(shell_words::split).transpose()?;
                let allow_builds = options.allow_builds()?;
                let allow_builds_requested = !matches!(allow_builds, AllowBuilds::None);
                let supports_allow_scripts = allow_builds_requested
                    && self
                        .npm_supports_allow_scripts_flag(&ctx.config, &installer)
                        .await;
                if allow_builds_requested && !supports_allow_scripts {
                    warn!(
                        "allow_builds for npm:{} requires npm >= {} for per-package script approvals. mise will keep {} for this install. {}",
                        self.display_tool_name(),
                        NPM_ALLOW_SCRIPTS_VERSION,
                        NPM_IGNORE_SCRIPTS_ARG,
                        Self::npm_lifecycle_script_remediation()
                    );
                }
                let (lifecycle_script_args, default_ignore_scripts) =
                    NpmOptions::npm_lifecycle_script_args(allow_builds, supports_allow_scripts);
                let skipped_lifecycle_scripts =
                    Self::effective_npm_ignore_scripts(default_ignore_scripts, &npm_args);
                let install_env = self.installer_env(ctx).await?;
                let npm = self.installer_program(ctx, &installer, "npm").await;
                // Absolute, as a self-install runs in another directory.
                let mut prefix = tv.install_path();
                if self_install {
                    prefix = std::path::absolute(prefix)?;
                }
                let mut cmd = Self::npm_command(npm, |cmd| {
                    cmd.arg("install")
                        .arg("-g")
                        .arg(&package)
                        .arg("--prefix")
                        .arg(prefix)
                        .args(install_before_args)
                        .with_pr(ctx.pr.as_ref())
                        .envs(install_env)
                        .env_values(tv.install_env())
                })
                .prepend_path(ctx.ts.list_paths(&ctx.config).await)?
                .prepend_path(
                    self.dependency_toolset(&ctx.config)
                        .await?
                        .list_paths(&ctx.config)
                        .await,
                )?;
                cmd = self.without_own_shims(cmd)?;
                if self_install {
                    // Where the version of this npm, and so the flags below, came from.
                    cmd = cmd.current_dir(Self::self_install_dir(&tv));
                }
                cmd = cmd.args(lifecycle_script_args);
                if let Some(args) = &npm_args {
                    cmd = cmd.args(args);
                }
                cmd.execute()?;
                if skipped_lifecycle_scripts {
                    self.warn_if_npm_package_lifecycle_scripts_skipped(&tv);
                }
            }
        }
        Ok(tv)
    }

    async fn verify_install(&self, _ctx: &InstallContext, tv: &ToolVersion) -> Result<()> {
        // A library such as `npm:lodash` installs cleanly but puts nothing on PATH, which
        // leaves a configured tool that does nothing. Warn rather than fail: `bin` can
        // change between versions, and a package may be installed only for its files.
        if !Self::install_has_executables(&tv.install_path()) {
            warn!(
                "{}@{} installed no executables, so mise created no shims for it. npm: tools are for command-line programs; list a plugin in the `with` option of the npm: tool that loads it, and add a library to your project's package.json.",
                self.display_backend_name(),
                tv.version,
            );
        }
        Ok(())
    }

    #[cfg(windows)]
    async fn list_bin_paths(
        &self,
        _config: &Arc<Config>,
        tv: &crate::toolset::ToolVersion,
    ) -> jdx_err::Result<Vec<std::path::PathBuf>> {
        Ok(Self::bin_paths_for_install_path(&tv.install_path())
            .into_iter()
            .map(|path| runtime_path_for_install_path(tv, path))
            .collect())
    }

    #[cfg(unix)]
    async fn list_bin_paths(
        &self,
        _config: &Arc<Config>,
        tv: &crate::toolset::ToolVersion,
    ) -> jdx_err::Result<Vec<std::path::PathBuf>> {
        if matches!(tv.request, ToolRequest::System { .. }) {
            return Ok(vec![]);
        }
        Ok(Self::bin_paths_for_install_path(&tv.runtime_path()))
    }
}

/// The package manager an install runs, settled once so that every step agrees on it.
struct Installer {
    package_manager: NpmPackageManager,
    /// For a tool that is the configured package manager, the copy outside mise that installs it,
    /// its own or else npm's, and that copy's version.
    outside_mise: Option<(PathBuf, Option<String>)>,
}

impl NPMBackend {
    /// The lockfile revision that governs this tool version's dependency graph.
    ///
    /// A version resolved from the lockfile answers to its entry, graph or not.
    /// An upgrade resolves outside the lockfile, so it only inherits the
    /// requirement from a recorded graph: version-only entries (which an
    /// upgrade of a graphless global tool writes) must stay version-only. A
    /// bump rewrites the selector itself, which needs `bumped_lockfile_version`.
    fn aube_lockfile_version(&self, config: &Config, tv: &ToolVersion) -> Result<Option<u32>> {
        if tv.resolved_from_lockfile() {
            return crate::lockfile::version_for_request(config, &tv.request);
        }
        match Self::graph_lockfile_version(config, &tv.request)? {
            Some(revision) => Ok(Some(revision)),
            None if crate::lockfile::is_one_off_request(tv) => Ok(None),
            None => self.bumped_lockfile_version(config, &tv.request),
        }
    }

    /// The graph rules an install of `tv` with `package_manager` answers to
    /// before anything is resolved: a recorded embedded-aube graph needs
    /// embedded aube to replay it, and a `locked` install of a version from a
    /// revision 2 lockfile needs the graph that revision records.
    fn check_aube_graph_requirement(
        &self,
        config: &Config,
        tv: &ToolVersion,
        package_manager: NpmPackageManager,
        source_lockfile_version: Option<u32>,
        locked: bool,
    ) -> Result<()> {
        if tv.aube_lock.is_some() && package_manager != NpmPackageManager::Aube {
            jdx_err::bail!(
                "npm:{} is locked with an embedded-aube dependency graph, but npm.package_manager is set to {}; use the embedded aube package manager or refresh the lockfile",
                self.display_tool_name(),
                package_manager
            );
        }
        // A tarball URL has no dependency graph (see `resolve_aube_lock`).
        if locked
            && package_manager == NpmPackageManager::Aube
            && !is_tarball_spec(&self.tool_name())
            && tv.resolved_from_lockfile()
            && tv.aube_lock.is_none()
            && source_lockfile_version.is_some_and(|v| v >= 2)
        {
            if let Some(reason) = self
                .lockfile_options(&tv.request, &PlatformTarget::from_current())
                .ok()
                .and_then(|options| {
                    crate::lockfile::ignored_graph_reason(
                        config,
                        &tv.request,
                        &tv.version,
                        &options,
                        "aube",
                    )
                })
            {
                jdx_err::bail!(
                    "npm:{} has no embedded-aube dependency graph mise can use: {reason}",
                    self.display_tool_name()
                );
            }
            jdx_err::bail!(
                "npm:{} has no embedded-aube dependency graph in the revision 2 lockfile; run `mise lock` to repair it or disable locked mode",
                self.display_tool_name()
            );
        }
        Ok(())
    }

    /// The lockfile revision of the entry matching `request`, if that entry
    /// records a dependency graph.
    fn graph_lockfile_version(config: &Config, request: &ToolRequest) -> Result<Option<u32>> {
        if !Settings::get().lockfile_enabled() {
            return Ok(None);
        }
        match request.lockfile_resolve(config)? {
            Some(entry) if entry.aube.is_some() => {
                crate::lockfile::version_for_request(config, request)
            }
            _ => Ok(None),
        }
    }

    /// The revision of the global request that `request` was bumped from.
    ///
    /// `upgrade --bump` replaces the selector (`1.0.0` -> `2.0.0`) before the
    /// install, so no lockfile entry matches it. The owning global config still
    /// holds the original request, and a request with the same owner, backend
    /// and options is that original. Anything other than exactly one such
    /// request stays version-only; graph creation for global tools is never
    /// implicit.
    fn bumped_lockfile_version(
        &self,
        config: &Config,
        request: &ToolRequest,
    ) -> Result<Option<u32>> {
        if !Settings::get().lockfile_enabled() {
            return Ok(None);
        }
        let Some(owner) = request.lockfile_source() else {
            return Ok(None);
        };
        let Some(path) = owner
            .path()
            .filter(|path| crate::config::is_global_config(path))
        else {
            return Ok(None);
        };
        // Cheap exit before parsing the config: only a tool the lockfile
        // already records can have had a graph.
        if request
            .read_lockfile(config)?
            .tools_for(&request.ba().short)
            .is_none()
        {
            return Ok(None);
        }
        let Some(cf) = config.config_files.get(path) else {
            return Ok(None);
        };
        // Read the owner itself, not the effective requests: project or
        // environment overrides can hide the original during `upgrade --global`.
        let requests = cf.to_tool_request_set()?;
        let target = PlatformTarget::from_current();
        let options = self.resolve_lockfile_options(request, &target)?;
        let full = request.ba().full();
        let mut original = None;
        for candidate in requests.tools.values().flatten() {
            if !candidate.is_os_supported()
                || candidate.source() != owner
                || candidate.ba().short != request.ba().short
                || candidate.ba().full() != full
                || self.resolve_lockfile_options(candidate, &target)? != options
            {
                continue;
            }
            if original.is_some() {
                return Ok(None);
            }
            original = Some(candidate);
        }
        match original {
            Some(original) => Self::graph_lockfile_version(config, original),
            None => Ok(None),
        }
    }

    /// A credential-safe identifier for diagnostics. Keep `tool_name()` for
    /// install and Git operations, which need the original source URL.
    fn display_tool_name(&self) -> String {
        redact_credentials(&self.tool_name())
    }

    fn display_backend_name(&self) -> String {
        redact_credentials(&self.ba().full())
    }

    /// Return whether automatic lockfile maintenance should create an aube
    /// graph for this request. Settings are invocation-wide, but `lockfile =
    /// true` deliberately excludes tools owned by global configs: their graphs
    /// wait for a global lockfile to exist.
    fn aube_lock_creation_enabled(config: &Config, tv: &ToolVersion) -> Result<bool> {
        let creates_project_lockfile = !tv.resolved_from_lockfile()
            && Settings::get().lockfile_creation_enabled()
            && !tv
                .request
                .source()
                .path()
                .is_some_and(crate::config::is_global_config)
            && !crate::lockfile::is_one_off_request(tv);
        Ok(creates_project_lockfile || crate::lockfile::generation_will_lock_graph(config, tv)?)
    }

    pub(crate) fn uses_embedded_aube() -> bool {
        let settings = Settings::get();
        matches!(settings.npm.package_manager, NpmPackageManager::Aube)
            || (matches!(settings.npm.package_manager, NpmPackageManager::Auto)
                && !settings.npm.shell_out)
    }

    async fn package_install_spec(
        &self,
        ctx: &InstallContext,
        tv: &ToolVersion,
        options: &NpmOptions<'_>,
    ) -> Result<String> {
        let tool_name = self.tool_name();
        if is_git_spec(&tool_name) {
            return git_package_install_spec(&tool_name, &tv.version, options.checksum().is_some());
        }
        if is_tarball_spec(&tool_name) {
            return tarball_package_install_spec(
                &tool_name,
                &tv.version,
                options.checksum().is_some(),
                &tv.download_path().join("package.tgz"),
            )
            .await;
        }
        validate_registry_version(&tool_name, &tv.version)?;
        let Some(checksum) = options.checksum() else {
            return Ok(format!("{tool_name}@{}", tv.version));
        };
        let (algorithm, digest) = checksum
            .split_once(':')
            .ok_or_else(|| jdx_err::err!("invalid packageManager checksum {checksum:?}"))?;
        let download_dir = tv.download_path();
        crate::file::create_dir_all(&download_dir)?;
        let archive = download_dir.join("package.tgz");
        ctx.pr
            .set_message(format!("download {}@{}", self.tool_name(), tv.version));
        npm_registry::download_tarball(&ctx.config, &self.tool_name(), &tv.version, &archive)
            .await?;
        ctx.pr
            .set_message(format!("verify {}@{}", self.tool_name(), tv.version));
        crate::hash::ensure_checksum(&archive, digest, Some(ctx.pr.as_ref()), algorithm)?;
        if let Some(lock) = &tv.aube_lock {
            self.ensure_aube_lock_installs_archive(tv, lock.load()?, &archive)?;
        }
        // Absolute, as pnpm installing itself runs in another directory.
        Ok(std::path::absolute(&archive)?
            .to_string_lossy()
            .into_owned())
    }

    /// The integrity `lock` pins the tool's own package to, when the graph
    /// resolves the root to `tv`'s version. A frozen install of the graph
    /// fetches the package by it.
    fn aube_lock_root_integrity<'a>(
        &self,
        tv: &ToolVersion,
        lock: &'a crate::lockfile::AubeLock,
    ) -> Option<&'a str> {
        let key = self.package_key();
        let root_version = lock
            .graph
            .get("importers")
            .and_then(|v| v.get("."))
            .and_then(|v| v.get("dependencies"))
            .and_then(|v| v.get(&key))
            .and_then(|v| v.get("version"))
            .and_then(toml::Value::as_str)
            // a `(peer@version)` suffix follows the version when the package has peers
            .filter(|version| version.split('(').next() == Some(tv.version.as_str()));
        let packages = lock.graph.get("packages");
        root_version
            .and_then(|version| {
                packages
                    .and_then(|p| p.get(format!("{key}@{version}")))
                    .or_else(|| packages.and_then(|p| p.get(format!("{key}@{}", tv.version))))
            })
            .and_then(|v| v.get("resolution"))
            .and_then(|v| v.get("integrity"))
            .and_then(toml::Value::as_str)
    }

    /// The repository the provenance of the tool's own package shows, checked
    /// against the integrity `lock` pins the package to, for `mise lock` to
    /// record as an install of that graph would. `None` with provenance off,
    /// for a source that is not a registry package (git or a tarball URL,
    /// which an install does not verify either), for a graph that does not
    /// resolve the root to `tv`'s version, which an install refuses, and for a
    /// package that publishes no provenance.
    pub(crate) async fn aube_lock_provenance(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
        lock: &crate::lockfile::AubeLock,
    ) -> Result<Option<PackageProvenance>> {
        let name = self.tool_name();
        if !Self::provenance_enabled() || is_git_spec(&name) || is_tarball_spec(&name) {
            return Ok(None);
        }
        let Some(integrity) = self.aube_lock_root_integrity(tv, lock) else {
            return Ok(None);
        };
        let repository = crate::backend::npm_provenance::verify_package(
            config,
            &name,
            &tv.version,
            Some(integrity),
            None,
        )
        .await?;
        Ok(repository.map(|repository| PackageProvenance { repository }))
    }

    /// With a dependency graph, the install is a frozen one that fetches whatever the graph
    /// names for the root package, not `archive`, the download the `checksum` option was
    /// verified against. aube holds that fetch to the graph's integrity, so require the
    /// integrity to describe `archive`.
    fn ensure_aube_lock_installs_archive(
        &self,
        tv: &ToolVersion,
        lock: &crate::lockfile::AubeLock,
        archive: &Path,
    ) -> Result<()> {
        let integrity = self.aube_lock_root_integrity(tv, lock);
        let verified = integrity.is_some_and(|integrity| {
            let mut hashes = integrity.split_whitespace().peekable();
            hashes.peek().is_some()
                && hashes.all(|hash| {
                    hash.split_once('-')
                        .and_then(|(algorithm, digest)| {
                            Some((algorithm, BASE64_STANDARD.decode(digest).ok()?))
                        })
                        .is_some_and(|(algorithm, digest)| {
                            crate::hash::ensure_checksum(
                                archive,
                                &hex::encode(digest),
                                None,
                                algorithm,
                            )
                            .is_ok()
                        })
                })
        });
        if !verified {
            jdx_err::bail!(
                "npm:{} dependency graph does not install the archive its checksum was verified against; run `mise lock --bump`",
                self.display_tool_name()
            );
        }
        Ok(())
    }

    /// The dependency name the package is installed under: the registry name,
    /// or for a git source an alias taken from the repository name.
    fn package_key(&self) -> String {
        let name = self.tool_name();
        if is_git_spec(&name) {
            git_alias(&name)
        } else if is_tarball_spec(&name) {
            tarball_alias(&name)
        } else {
            name
        }
    }

    /// The packages of the `with` option, which are root dependencies of the
    /// install along with the tool.
    fn with_packages(&self, options: &NpmOptions<'_>) -> Result<Vec<WithPackage>> {
        let packages = options.with()?;
        // A tarball's alias comes from its URL and may name another package.
        // `unlink_with_bins` compares the real name once aube has read it.
        let key = self.package_key();
        if !is_tarball_spec(&self.tool_name()) && packages.iter().any(|package| package.name == key)
        {
            jdx_err::bail!("npm:{} lists itself in with", self.display_tool_name());
        }
        Ok(packages)
    }

    /// Refuse a `with` version that a locked install could resolve differently
    /// each time. The dependency graph pins them, but a tarball URL has none
    /// (see `resolve_aube_lock`), which leaves only the versions in the option.
    fn ensure_with_is_locked(&self, with: &[WithPackage]) -> Result<()> {
        if is_tarball_spec(&self.tool_name())
            && let Some(package) = with.iter().find(|package| !package.is_exact())
        {
            jdx_err::bail!(
                "npm:{} is a tarball URL, which has no dependency graph in the lockfile to pin {} from its with option; \
                 give it an exact version to install in locked mode",
                self.display_tool_name(),
                package.spec()
            );
        }
        Ok(())
    }

    /// The root dependency specifier: the version, or a git URL with the ref.
    fn package_requirement(&self, tv: &ToolVersion) -> Result<String> {
        let name = self.tool_name();
        if is_git_spec(&name) {
            Ok(git_requirement(&name, &tv.version))
        } else if is_tarball_spec(&name) {
            validate_tarball_spec(&name)?;
            Ok(name)
        } else {
            validate_registry_version(&name, &tv.version)?;
            Ok(tv.version.clone())
        }
    }

    /// `text` of a dependency graph as a lockfile stores it: without the
    /// credentials of the git source's URL. The graph is committed beside
    /// `mise.lock`, whose `backend` names the source without them too.
    fn aube_lock_stored_form(&self, text: &str) -> String {
        match git_url_with_and_without_credentials(&self.tool_name()) {
            Some((url, stored)) => text.replace(&url, &stored),
            None => text.to_string(),
        }
    }

    /// Whether a dependency graph names the git source with credentials in its
    /// URL, as userinfo or in a query parameter whose name says it carries one:
    /// any credentials, not only the ones the request has now, so a graph
    /// stored before a token was rotated, or before the user moved it to a
    /// credential helper, counts too. A query credential is not stripped from
    /// the stored form, so a graph that holds one is refused.
    pub(crate) fn aube_lock_holds_credentials(&self, lock: &crate::lockfile::AubeLock) -> bool {
        use mise_util::redactions::{
            strip_credential_query_params, strip_url_credentials, strip_url_credentials_in_arg,
        };
        let name = self.tool_name();
        let Some(url) = git_source_url(&name) else {
            return false;
        };
        let stored = strip_url_credentials_in_arg(url);
        let source = strip_credential_query_params(&stored);
        let holds = |text: &str| {
            let stripped = strip_url_credentials(text);
            let stripped = strip_credential_query_params(&stripped);
            stripped != text && stripped.contains(source.as_ref())
        };
        let found = std::cell::Cell::new(false);
        aube_graph_map(&lock.graph, &|value| {
            if holds(value) {
                found.set(true);
            }
            value.to_string()
        });
        found.get() || lock.project.as_deref().is_some_and(holds)
    }

    /// Whether an install can use a stored dependency graph as it is. One that
    /// holds the credentials of its git source's URL is resolved again, which
    /// stores it without them, unless the install is `--locked` and so must
    /// install what the lockfile names.
    fn installs_stored_aube_lock(&self, lock: &crate::lockfile::AubeLock, locked: bool) -> bool {
        locked || !self.aube_lock_holds_credentials(lock)
    }

    /// The dependency graph as an install needs it: with the credentials of
    /// the git source's URL, which the request supplies and the stored graph
    /// leaves out. A graph read from a lockfile can be anyone's writing, so
    /// they only go into the values that name the source itself, and aube gets
    /// the graph as mise parsed it rather than the text it was read from.
    fn aube_lock_install_yaml(&self, lock: &crate::lockfile::AubeLock) -> Result<String> {
        let Some((url, stored)) = git_url_with_and_without_credentials(&self.tool_name()) else {
            return lock.to_install_yaml();
        };
        let graph = aube_graph_map(&lock.graph, &|value| {
            if names_git_source(value, &stored) {
                value.replacen(&stored, &url, 1)
            } else {
                value.to_string()
            }
        });
        crate::lockfile::AubeLock {
            graph,
            ..Default::default()
        }
        .to_install_yaml()
    }

    pub(crate) fn from_arg(ba: BackendArg) -> Self {
        Self {
            latest_version_caches: Mutex::new(HashMap::new()),
            ba: Arc::new(ba),
        }
    }

    /// The cache of the package's `latest` dist-tag. Its directory is named by
    /// the kebab-cased short name, which `npm:@acme/cli` and `npm:acme-cli`
    /// share, so the package is in the key too. Built on first use: `full()`
    /// reads aliases and the lockfile, which are only known once config loads,
    /// as for the version-list cache.
    ///
    /// `context` is `remote_version_cache_context`: a registry other than
    /// npmjs.org has its own `latest`, so it gets its own entry, as its
    /// version list does. The file is new (`_v2`), so a lookup on npmjs.org
    /// cannot read the entry an older mise shared with every registry.
    fn latest_version_cache(&self, context: Option<&str>) -> LatestVersionCache {
        self.latest_version_caches
            .lock()
            .unwrap()
            .entry(context.map(str::to_string))
            .or_insert_with(|| {
                let mut cm = CacheManagerBuilder::new(
                    self.ba.cache_path().join("latest_version_v2.msgpack.z"),
                )
                .with_cache_key(self.ba.full())
                .with_fresh_duration(Settings::get().fetch_remote_versions_cache());
                if let Some(context) = context {
                    cm = cm.with_cache_key(context.to_string());
                }
                TokioMutex::new(cm.build()).into()
            })
            .clone()
    }

    /// Legacy `npm view` version listing, kept behind `npm.shell_out` for
    /// setups relying on npm-only config (cafile, client certs, token helpers).
    /// --prefix points at a neutral cache dir so project package.json (e.g.
    /// devEngines) cannot fail the query. Install already uses --prefix the
    /// same way.
    async fn list_remote_versions_npm_view(
        &self,
        config: &Arc<Config>,
    ) -> jdx_err::Result<Vec<VersionInfo>> {
        self.ensure_npm_for_version_check(config).await;
        timeout::run_with_timeout_async(
            async || {
                let raw = self
                    .npm_view(config, self.tool_name(), &["versions", "time"], true)
                    .await?;
                let data: Value = serde_json::from_str(&raw)?;
                let versions = npm_view_versions_time(&data)?;

                // `npm view <package> versions time` omits per-version
                // deprecation metadata. The shell-out compatibility path
                // intentionally pays for a second query so its resolution
                // semantics match the default HTTP registry client.
                let deprecated_versions = self.npm_deprecated_versions(config, &versions).await?;

                Ok(filter_deprecated_versions(versions, &deprecated_versions))
            },
            Settings::get().fetch_remote_versions_timeout(),
        )
        .await
    }

    /// Legacy `npm view` dist-tags lookup, see [`Self::list_remote_versions_npm_view`].
    async fn latest_dist_tag_npm_view(
        &self,
        config: &Arc<Config>,
    ) -> jdx_err::Result<Option<String>> {
        let raw = self
            .npm_view(config, self.tool_name(), &["versions", "dist-tags"], true)
            .await?;
        let data: Value = serde_json::from_str(&raw)?;
        let versions = npm_view_versions_time(&data)?;
        let latest = npm_view_latest_dist_tag(&data)?;

        let deprecated_versions = self.npm_deprecated_versions(config, &versions).await?;

        Ok(filter_deprecated_latest_dist_tag(
            latest,
            &versions,
            &deprecated_versions,
        ))
    }

    async fn build_transitive_release_age_args(
        &self,
        config: &Arc<Config>,
        installer: &Installer,
        before_date: Timestamp,
    ) -> Vec<OsString> {
        let seconds = elapsed_seconds_ceil(before_date, process_now());
        match installer.package_manager {
            NpmPackageManager::Auto => unreachable!("auto package manager should be resolved"),
            NpmPackageManager::Aube | NpmPackageManager::AubeCli => Vec::new(),
            NpmPackageManager::Npm => {
                // Sub-day windows always emit --before because --min-release-age
                // is day-granular — which is also the fallback for older npm.
                // Short-circuiting here lets us skip the `npm --version` probe
                // entirely when the cutoff is <24h.
                let supports_min_release_age = seconds >= 86400
                    && self
                        .npm_supports_min_release_age_flag(config, installer)
                        .await;
                Self::build_npm_release_age_args(before_date, seconds, supports_min_release_age)
            }
            NpmPackageManager::Bun => Self::build_bun_release_age_args(seconds),
            NpmPackageManager::Pnpm => Self::build_pnpm_release_age_args(seconds),
        }
    }

    fn build_npm_release_age_args(
        before_date: Timestamp,
        seconds: u64,
        supports_min_release_age: bool,
    ) -> Vec<OsString> {
        // Both older npm (no --min-release-age) and sub-day windows
        // (--min-release-age is day-granular) fall back to --before.
        if !supports_min_release_age || seconds < 86400 {
            return vec!["--before".into(), before_date.to_string().into()];
        }
        // Apply the drift tolerance only for the day-based conversion;
        // bun/pnpm emit the cutoff in finer units so drift is harmless there.
        let days = seconds
            .saturating_sub(BEFORE_DATE_TOLERANCE_SECS)
            .div_ceil(86400)
            .max(1);
        vec![format!("--min-release-age={days}").into()]
    }

    fn build_bun_release_age_args(seconds: u64) -> Vec<OsString> {
        vec!["--minimum-release-age".into(), seconds.to_string().into()]
    }

    fn build_pnpm_release_age_args(seconds: u64) -> Vec<OsString> {
        let minutes = seconds.div_ceil(60);
        vec![format!("--config.minimum-release-age={minutes}").into()]
    }

    fn pnpm_uses_global_dir_env(version: Option<&str>) -> bool {
        version.is_some_and(|version| {
            semver_is_at_least(version, PNPM_GLOBAL_DIR_ENV_VERSION).unwrap_or(false)
        })
    }

    async fn warn_if_package_manager_may_not_support_release_age(
        &self,
        ctx: &InstallContext,
        installer: &Installer,
    ) {
        let Some((tool, required_version, flag)) =
            Self::release_age_package_manager_requirement(installer.package_manager)
        else {
            return;
        };

        let Some(version) = self.installer_version(ctx, installer, tool).await else {
            warn!(
                "minimum_release_age is set for npm:{} but could not determine {} version required to verify {} support. Release-age filtering for transitive dependencies may not work as expected. See https://mise.jdx.dev/dev-tools/backends/npm.html",
                self.display_tool_name(),
                tool,
                flag
            );
            return;
        };

        if semver_is_older_than(&version, required_version).unwrap_or(false) {
            warn!(
                "minimum_release_age is set for npm:{} but {}@{} is older than the documented minimum {}@{} required for {}. Older versions may fail while processing the forwarded argument. See https://mise.jdx.dev/dev-tools/backends/npm.html",
                self.display_tool_name(),
                tool,
                version,
                tool,
                required_version,
                flag
            );
        }
    }

    fn release_age_package_manager_requirement(
        package_manager: NpmPackageManager,
    ) -> Option<(&'static str, &'static str, &'static str)> {
        match package_manager {
            NpmPackageManager::Auto => None,
            NpmPackageManager::Aube | NpmPackageManager::AubeCli => None,
            NpmPackageManager::Npm => None,
            NpmPackageManager::Bun => {
                Some(("bun", BUN_MIN_RELEASE_AGE_VERSION, "--minimum-release-age"))
            }
            NpmPackageManager::Pnpm => Some((
                "pnpm",
                PNPM_MIN_RELEASE_AGE_VERSION,
                "--config.minimum-release-age",
            )),
        }
    }

    async fn npm_supports_allow_scripts_flag(
        &self,
        config: &Arc<Config>,
        installer: &Installer,
    ) -> bool {
        self.npm_version_is_at_least(
            config,
            installer,
            NPM_ALLOW_SCRIPTS_VERSION,
            "--allow-scripts",
        )
        .await
    }

    async fn npm_supports_min_release_age_flag(
        &self,
        config: &Arc<Config>,
        installer: &Installer,
    ) -> bool {
        self.npm_version_is_at_least(
            config,
            installer,
            NPM_MIN_RELEASE_AGE_VERSION,
            "--min-release-age",
        )
        .await
    }

    /// Detect whether the locally installed npm supports a version-gated flag.
    /// When npm is explicitly managed by mise, the version is read from the
    /// dependency ToolSet without spawning a subprocess. Otherwise falls back
    /// to `npm --version`. Returns false on any failure so callers
    /// transparently fall back to older behavior.
    async fn npm_version_is_at_least(
        &self,
        config: &Arc<Config>,
        installer: &Installer,
        min_version: &str,
        flag: &str,
    ) -> bool {
        // A self-install runs the npm found outside mise, not the one found below.
        if let Some((_, version)) = &installer.outside_mise {
            return version
                .as_deref()
                .is_some_and(|version| semver_is_at_least(version, min_version).unwrap_or(false));
        }

        // When npm is explicitly managed by mise (e.g. `mise use npm@11.10.0`),
        // pull the resolved version from the dependency ToolSet and skip the
        // subprocess entirely.
        if let Ok(ts) = self.dependency_toolset(config).await {
            for (ba, tvl) in &ts.versions {
                if ba.short == "npm"
                    && let Some(tv) = tvl.versions.first()
                {
                    debug!(
                        "npm version detection for {flag}: found npm {} in ToolSet, skipping subprocess",
                        tv.version,
                    );
                    return semver_is_at_least(&tv.version, min_version).unwrap_or(false);
                }
            }
        }

        // Fallback for node-bundled npm: run `npm --version`
        let env = match self.dependency_env(config).await {
            Ok(env) => env,
            Err(e) => {
                debug!(
                    "npm version detection for {flag}: dependency_env failed, using fallback: {e:#}"
                );
                return false;
            }
        };
        // Same foreign-shim hazard as `npm view` (#16066): pick npm and clean the child
        // PATH the same way.
        #[cfg(windows)]
        let npm = self.spawn_program(config, None, "npm").await;
        #[cfg(not(windows))]
        let (npm, env) = {
            let mut env = env;
            match npm_view_program(&mut env) {
                Ok(npm) => (npm, env),
                Err(e) => {
                    debug!("npm version detection for {flag}: {e:#}");
                    return false;
                }
            }
        };
        let output = match CmdLineRunner::new(npm)
            .arg("--version")
            .env_clear()
            .envs(env)
            .env("NPM_CONFIG_UPDATE_NOTIFIER", "false")
            .read()
            .await
        {
            Ok(s) => s,
            Err(e) => {
                debug!(
                    "npm version detection for {flag}: `npm --version` failed, using fallback: {e:#}"
                );
                return false;
            }
        };
        semver_is_at_least(&output, min_version).unwrap_or(false)
    }

    /// Empty prefix used for `npm view` so project `package.json` / `devEngines`
    /// cannot block mise-owned metadata queries. User and global npm config still apply.
    fn npm_meta_prefix() -> jdx_err::Result<PathBuf> {
        let dir = crate::dirs::CACHE.join("npm-meta");
        crate::file::create_dir_all(&dir)?;
        Ok(dir)
    }

    /// Run `npm` with the environment required by every npm subprocess.
    /// Caller configuration runs first so its environment cannot override
    /// mise-owned npm settings.
    fn npm_command<'a>(
        npm: OsString,
        configure: impl FnOnce(CmdLineRunner<'a>) -> CmdLineRunner<'a>,
    ) -> CmdLineRunner<'a> {
        configure(CmdLineRunner::new(npm)).env("NPM_CONFIG_UPDATE_NOTIFIER", "false")
    }

    /// Run an isolated `npm view` query with mise's required npm environment.
    async fn npm_view(
        &self,
        config: &Arc<Config>,
        package: impl AsRef<std::ffi::OsStr>,
        fields: &[&str],
        json: bool,
    ) -> jdx_err::Result<String> {
        let prefix = Self::npm_meta_prefix()?;
        let env = self.dependency_env(config).await?;
        #[cfg(windows)]
        let npm = self.spawn_program(config, None, "npm").await;
        #[cfg(not(windows))]
        let (npm, env) = {
            let mut env = env;
            (npm_view_program(&mut env)?, env)
        };
        CmdLineRunner::new(npm)
            .arg("view")
            .arg(format!("--json={json}"))
            .arg("--prefix")
            .arg(&prefix)
            // The package comes from config that need not be trusted, and npm
            // reads an argument with a leading dash as an option wherever it
            // stands (`--userconfig=.npmrc`).
            .arg("--")
            .arg(package)
            .args(fields)
            // Nor should a relative path npm resolves find the project's files.
            .current_dir(&prefix)
            .env_clear()
            .envs(env)
            .env("NPM_CONFIG_UPDATE_NOTIFIER", "false")
            .read()
            .await
    }

    /// Fetch deprecation metadata in one combined query, or skip the lookup for
    /// an empty version history because npm rejects ranges matching no versions.
    async fn npm_deprecated_versions(
        &self,
        config: &Arc<Config>,
        versions: &[VersionInfo],
    ) -> jdx_err::Result<HashSet<String>> {
        let package = self.tool_name();
        let Some(query) = npm_deprecated_query(&package, versions) else {
            return Ok(HashSet::new());
        };
        let raw = self
            .npm_view(config, query, &["version", "deprecated"], false)
            .await?;
        Ok(npm_view_deprecated_versions(&package, &raw))
    }

    /// Check dependencies for version checking (always needs npm)
    async fn ensure_npm_for_version_check(&self, config: &Arc<Config>) {
        // We always need npm for querying package versions
        // TODO: Once bun supports querying packages without package.json, this can be updated
        self.warn_if_dependency_missing(
            config,
            // The bare name: `executable_names` expands it across
            // `windows_executable_extensions`, so the node-bundled `npm.cmd` is found.
            "npm",
            &["node", "npm"],
            "To use npm packages with mise, you need to install Node.js first:\n\
              mise use node@latest\n\n\
            Note: npm is required for querying package information, even when using aube, bun, or pnpm for installation.",
        )
        .await
    }

    /// Check dependencies for package installation (npm or bun based on settings)
    async fn check_install_deps(
        &self,
        config: &Arc<Config>,
        package_manager: NpmPackageManager,
        _ts: Option<&Toolset>,
    ) {
        match package_manager {
            // Embedded aube is compiled into mise — nothing to check for.
            NpmPackageManager::Aube => {}
            NpmPackageManager::AubeCli => {
                if let Some(ts) = _ts
                    && ts.which_bin(config, AUBE_PROGRAM).await.is_some()
                {
                    return;
                }
                self.warn_if_dependency_missing(
                    config,
                    "aube",
                    &["aube"],
                    "To install npm packages with the standalone aube CLI, install aube first:\n\
                      mise use aube@latest\n\n\
                    Or use mise's embedded aube by setting:\n\
                      mise settings npm.package_manager=aube",
                )
                .await
            }
            NpmPackageManager::Bun => {
                self.warn_if_dependency_missing(
                    config,
                    "bun",
                    &["bun"],
                    "To use npm packages with bun, you need to install bun first:\n\
                      mise use bun@latest\n\n\
                    Or switch back to npm by setting:\n\
                      mise settings npm.package_manager=npm",
                )
                .await
            }
            NpmPackageManager::Pnpm => {
                self.warn_if_dependency_missing(
                    config,
                    "pnpm",
                    &["pnpm"],
                    "To use npm packages with pnpm, you need to install pnpm first:\n\
                      mise use pnpm@latest\n\n\
                    Or switch back to npm by setting:\n\
                      mise settings npm.package_manager=npm",
                )
                .await
            }
            NpmPackageManager::Auto => {
                unreachable!("auto package manager should be resolved before dependency checks")
            }
            NpmPackageManager::Npm => {
                self.warn_if_dependency_missing(
                    config,
                    "npm",
                    &["node", "npm"],
                    "To use npm packages with mise, you need to install Node.js first:\n\
                      mise use node@latest\n\n\
                    Alternatively, install aube to use it automatically, or set:\n\
                      mise settings npm.package_manager=aube",
                )
                .await
            }
        }
    }

    async fn installer_for_install(&self, ctx: &InstallContext, tv: &ToolVersion) -> Installer {
        let mut package_manager = Self::resolved_package_manager();
        let mut outside_mise = None;
        if self.is_own_installer(package_manager) {
            outside_mise = self.installer_outside_mise(ctx, tv, package_manager).await;
            // npm installs it then. npm itself has no one else to turn to.
            if outside_mise.is_none() && package_manager != NpmPackageManager::Npm {
                package_manager = NpmPackageManager::Npm;
                outside_mise = self.installer_outside_mise(ctx, tv, package_manager).await;
            }
        }
        Installer {
            package_manager,
            outside_mise,
        }
    }

    /// Whether this tool is the external package manager that would install it, as
    /// `npm:pnpm` is under `npm.package_manager=pnpm`.
    fn is_own_installer(&self, package_manager: NpmPackageManager) -> bool {
        !matches!(
            package_manager,
            NpmPackageManager::Auto | NpmPackageManager::Aube
        ) && self.tool_name() == package_manager.to_string()
    }

    /// A copy of `package_manager` that can install this tool, from the PATH the install runs
    /// with, and its version. A mise shim does not count: it installs what it runs first, and
    /// so can wait on the lock this install holds.
    async fn installer_outside_mise(
        &self,
        ctx: &InstallContext,
        tv: &ToolVersion,
        package_manager: NpmPackageManager,
    ) -> Option<(PathBuf, Option<String>)> {
        let env = self.installer_env(ctx).await.ok()?;
        let path = self.installer_path(ctx, tv, &env).await.ok()??;
        let program = super::which::which_outside_mise(
            &package_manager.to_string(),
            &std::env::split_paths(&path).collect::<Vec<_>>(),
            &tv.install_path(),
        )?;
        // Ask the program itself: the toolset holds the version being installed.
        let version = CmdLineRunner::new(&program)
            .arg("--version")
            .envs(&env)
            .env_values(tv.install_env())
            // With the tools on PATH: an npm-installed pnpm or bun needs `node` to run.
            .env(&*crate::env::PATH_KEY, path)
            .current_dir(Self::self_install_dir(tv))
            .read()
            .await
            .ok()
            .and_then(|output| crate::backend::parse_cli_version_output(&output));
        if package_manager == NpmPackageManager::Pnpm
            && !version.as_deref().is_some_and(|version| {
                semver_is_older_than(version, PNPM_SELF_ADD_REFUSED_VERSION).unwrap_or(false)
            })
        {
            debug!(
                "{} cannot install pnpm, which npm will do instead",
                program.display()
            );
            return None;
        }
        Some((program, version))
    }

    /// Where a package manager installing itself runs, both when asked its version and when
    /// installing. No project's `packageManager` applies there, so pnpm and Corepack give
    /// both runs the same version.
    fn self_install_dir(tv: &ToolVersion) -> PathBuf {
        let install_path = tv.install_path();
        // A relative data directory has no root to take.
        let install_path = std::path::absolute(&install_path).unwrap_or(install_path);
        let root = install_path.ancestors().last().unwrap_or(&install_path);
        root.to_path_buf()
    }

    /// Takes mise's shims off the PATH of a package manager installing itself, also when
    /// `install_env` set that PATH. It may run in another directory, so relative entries are
    /// made absolute from this one.
    fn without_own_shims<'a>(&self, cmd: CmdLineRunner<'a>) -> Result<CmdLineRunner<'a>> {
        if !self.is_own_installer(Self::resolved_package_manager()) {
            return Ok(cmd);
        }
        let Some(path) = cmd.get_env(&crate::env::PATH_KEY) else {
            return Ok(cmd);
        };
        let path = std::env::join_paths(
            std::env::split_paths(path)
                .map(|dir| std::path::absolute(&dir).unwrap_or(dir))
                .filter(|dir| !crate::file::is_mise_dispatch_dir(dir)),
        )?;
        Ok(cmd.env(&*crate::env::PATH_KEY, path))
    }

    /// The PATH an external package manager's install runs with, over the PATH in `env`.
    async fn installer_path(
        &self,
        ctx: &InstallContext,
        tv: &ToolVersion,
        env: &BTreeMap<String, String>,
    ) -> Result<Option<OsString>> {
        let dependency_paths = self
            .dependency_toolset(&ctx.config)
            .await?
            .list_paths(&ctx.config)
            .await;
        // Composed as the install commands compose it, and never run.
        let cmd = CmdLineRunner::new("")
            .envs(env)
            .env_values(tv.install_env())
            .prepend_path(ctx.ts.list_paths(&ctx.config).await)?
            .prepend_path(dependency_paths)?;
        let cmd = self.without_own_shims(cmd)?;
        Ok(cmd.get_env(&crate::env::PATH_KEY).map(OsString::from))
    }

    /// The version of the package manager `tool` that this install runs.
    async fn installer_version(
        &self,
        ctx: &InstallContext,
        installer: &Installer,
        tool: &str,
    ) -> Option<String> {
        if let Some((_, version)) = &installer.outside_mise {
            return version.clone();
        }
        crate::backend::semver_version_from_toolsets_or_path(self, &ctx.config, &ctx.ts, tool).await
    }

    /// The program to run for the external package manager `bin`.
    async fn installer_program(
        &self,
        ctx: &InstallContext,
        installer: &Installer,
        bin: &str,
    ) -> OsString {
        if let Some((path, _)) = &installer.outside_mise {
            return path.clone().into_os_string();
        }
        self.spawn_program(&ctx.config, Some(&ctx.ts), bin).await
    }

    /// The environment an external package manager installs in. A package manager being
    /// installed runs without mise's shims: its own shim would re-enter this install.
    async fn installer_env(&self, ctx: &InstallContext) -> Result<BTreeMap<String, String>> {
        let mut env = ctx.ts.env_with_path_without_tools(&ctx.config).await?;
        if self.is_own_installer(Self::resolved_package_manager()) {
            self.remove_dependency_shims(&mut env)?;
        }
        Ok(env)
    }

    /// The package manager an install runs, from the settings alone.
    fn resolved_package_manager() -> NpmPackageManager {
        let settings = Settings::get();
        match settings.npm.package_manager {
            // aube is embedded, so `auto` normally resolves to it — no need to
            // probe for an `aube` binary on PATH. `shell_out` opts the default
            // path out of embedding, into the npm CLI. An explicit
            // `package_manager` (including `aube`) is always honored, matching
            // the `npm.shell_out` docs.
            NpmPackageManager::Auto if settings.npm.shell_out => NpmPackageManager::Npm,
            NpmPackageManager::Auto => NpmPackageManager::Aube,
            package_manager => package_manager,
        }
    }

    /// Checks the tool's own package against the Sigstore provenance npm
    /// publishes for it when `npm.provenance`, or the paranoid `provenance`
    /// category, is on. See [`npm_provenance`](crate::backend::npm_provenance).
    fn provenance_enabled() -> bool {
        let settings = Settings::get();
        settings.npm.provenance || settings.paranoid.provenance()
    }

    /// Whether the paranoid `provenance` category is on, which makes an
    /// install that cannot be verified an error instead of an unchecked install.
    fn provenance_required() -> bool {
        Settings::get().paranoid.provenance()
    }

    /// The verifier for an install with provenance on, pinned to the
    /// repository the lockfile records for the tool.
    fn provenance_verifier(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
    ) -> Option<Arc<NpmProvenanceVerifier>> {
        Self::provenance_enabled().then(|| {
            NpmProvenanceVerifier::new(
                config,
                &self.tool_name(),
                tv.npm_provenance.as_ref().map(|p| p.repository.as_str()),
            )
        })
    }

    fn with_provenance_verifier(
        control: aube::embed::InstallControl,
        verifier: Option<&Arc<NpmProvenanceVerifier>>,
    ) -> aube::embed::InstallControl {
        match verifier {
            Some(verifier) => control.with_provenance_verifier(verifier.clone()),
            None => control,
        }
    }

    /// Install an npm package by embedding aube's package manager in-process
    /// (`aube::embed::add`) instead of shelling out to the `aube` binary.
    ///
    /// The install directory doubles as a throwaway project: a seed
    /// `package.json` + `.config/aube/config.toml` carry the install-scoped
    /// config (release age, build-script allowlist) that aube reads during
    /// resolution. Aube installs
    /// into `<install>/node_modules`; the resulting `node_modules/.bin` shims
    /// are linked into `<install>/bin` so mise's default `list_bin_paths`
    /// (which points at `<install>/bin`) keeps working unchanged.
    async fn install_via_aube_embed(
        &self,
        ctx: &InstallContext,
        tv: &ToolVersion,
        options: &NpmOptions<'_>,
        package: &str,
        verifier: Option<&Arc<NpmProvenanceVerifier>>,
        bound_node: Option<&Path>,
    ) -> Result<()> {
        crate::backend::aube_host::init();
        let install_path = tv.install_path();
        crate::file::create_dir_all(&install_path)?;

        Self::warn_if_install_env_ignored(tv);
        let with = self.with_packages(options)?;
        let allow_builds = options.allow_builds()?;
        self.write_aube_embed_project(
            &install_path,
            self.dependency_before_date(ctx.before_date, tv),
            self.exact_request_exemption(tv),
            options,
            &allow_builds,
            tv.resolved_from_lockfile(),
        )?;
        if is_tarball_spec(&self.tool_name()) && tv.aube_lock.is_none() {
            // The archive in `package` is installed instead of the mutable URL,
            // and aube names it after its own package.json.
            self.write_aube_empty_dependencies(&install_path)?;
        } else {
            // `add` below records the `with` packages itself, but a frozen
            // install needs the manifest its graph was resolved from.
            let recorded: &[WithPackage] = if tv.aube_lock.is_some() { &with } else { &[] };
            self.write_aube_root_dependencies(
                &install_path,
                &self.package_requirement(tv)?,
                recorded,
            )?;
        }

        if let Some(lock) = &tv.aube_lock {
            // aube installs the graph that was checked, not the sidecar text.
            crate::file::write(
                install_path.join("aube-lock.yaml"),
                self.aube_lock_install_yaml(lock.load()?)?,
            )?;
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let mut install_options = aube::embed::InstallOptions::new(&install_path);
            install_options.frozen_mode = aube::embed::FrozenMode::Frozen;
            install_options.strict_no_lockfile = true;
            install_options.ignore_scripts = matches!(allow_builds, AllowBuilds::None);
            install_options.dangerously_allow_all_builds = matches!(allow_builds, AllowBuilds::All);
            install_options.control = Self::with_provenance_verifier(
                aube::embed::InstallControl::events(Arc::new(AubeProgressReporter { tx }))
                    .with_prompt_decision_handler(Arc::new(AubePromptHandler {
                        yes: ctx.explicit_yes,
                    })),
                verifier,
            );
            install_options.runtime = self.aube_embed_runtime(ctx, bound_node).await;
            let install = aube::embed::scope_env(
                npm_registry::scoped_env(&ctx.config).await?,
                aube::embed::install_with_overrides(
                    install_options,
                    Self::aube_embed_install_overrides(),
                ),
            );
            tokio::pin!(install);
            let mut progress = AubeProgress::default();
            let result = loop {
                tokio::select! {
                    res = &mut install => break res,
                    Some(event) = rx.recv() => progress.apply(event, ctx.pr.as_ref()),
                }
            };
            while let Ok(event) = rx.try_recv() {
                progress.apply(event, ctx.pr.as_ref());
            }
            return result.map_err(|error| self.format_aube_install_error(error));
        }

        if let Some(args) = options.aube_args() {
            warn!(
                "aube_args ({args:?}) are ignored for npm:{}: mise installs through the embedded aube package manager and no longer shells out to the aube CLI",
                self.display_tool_name()
            );
        }

        // aube renders nothing itself: `Events` mode routes the same phase and
        // progress numbers to us so mise's own progress job stays the only
        // thing drawing to the terminal. See [`AubeProgressReporter`].
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut opts = aube::embed::AddToProjectOptions {
            // Global-style installs pin the exact resolved version, matching
            // what `aube add --global` wrote to its synthetic manifest.
            save_exact: true,
            // Per-package allowlists are written to the seed package.json's
            // `aube.allowBuilds`; only the "allow everything" case needs the
            // invocation flag. `None` leaves scripts skipped (aube's default).
            dangerously_allow_all_builds: matches!(allow_builds, AllowBuilds::All),
            control: Self::with_provenance_verifier(
                aube::embed::InstallControl::events(Arc::new(AubeProgressReporter { tx }))
                    .with_prompt_decision_handler(Arc::new(AubePromptHandler {
                        yes: ctx.explicit_yes,
                    })),
                verifier,
            ),
            // Run dependency lifecycle scripts on the node mise resolved as a
            // dependency, so `allow_builds` installs work even when node isn't
            // on the ambient PATH (the in-process installer doesn't inherit the
            // per-command PATH the old `aube add --global` subprocess got).
            runtime: self.aube_embed_runtime(ctx, bound_node).await,
            ..Default::default()
        };
        opts.ignore_scripts = matches!(allow_builds, AllowBuilds::None);

        // Before aube reports its first phase it vets the package — the
        // typosquat, download-count and age gates — and looks up the version
        // the request resolves to, both against the registry. Without a name
        // for that the row sits on the wrapper's "installing" for however long
        // the registry takes.
        ctx.pr.set_message("checking package".into());
        let packages = std::iter::once(package.to_string())
            .chain(with.iter().map(WithPackage::spec))
            .collect::<Vec<_>>();
        let install = aube::embed::scope_env(
            npm_registry::scoped_env(&ctx.config).await?,
            aube::embed::add_with_overrides(
                &install_path,
                &packages,
                opts,
                Self::aube_embed_install_overrides(),
            ),
        );
        tokio::pin!(install);
        // Drain events alongside the install rather than after it: the
        // reporter only enqueues (it must never wait on us while holding an
        // install worker), so nothing renders unless someone is pulling.
        let mut progress = AubeProgress::default();
        let result = loop {
            tokio::select! {
                res = &mut install => break res,
                Some(event) = rx.recv() => progress.apply(event, ctx.pr.as_ref()),
            }
        };
        // Events queued between the last poll and the install returning —
        // notably the terminal `Complete` snapshot.
        while let Ok(event) = rx.try_recv() {
            progress.apply(event, ctx.pr.as_ref());
        }
        result.map_err(|e| self.format_aube_install_error(e))?;
        Ok(())
    }

    /// The embedded installer runs in-process, so nothing hands it a
    /// per-tool environment: aube snapshots the real process env when the
    /// install starts. `install_env` is therefore silently inert here, which
    /// otherwise looks like the setting simply not working — notably for
    /// someone reaching for `AUBE_*` to relax an install-scoped gate. Point at
    /// the tool options that do reach aube instead.
    fn warn_if_install_env_ignored(tv: &ToolVersion) {
        let keys = tv.install_env().keys().cloned().collect::<Vec<_>>();
        if keys.is_empty() {
            return;
        }
        warn!(
            "install_env ({}) is ignored for {}: mise installs through the embedded aube package manager, which runs in-process rather than as a subprocess. Install-scoped aube settings have npm backend tool options (`allow_builds`, `allow_exotic_deps`, `allow_low_downloads`, `trust_policy_excludes`); anything else has to be set in mise's own environment.",
            keys.join(", "),
            redact_credentials(&tv.ba().full()),
        );
    }

    /// Install through a standalone aube executable while keeping version
    /// metadata on mise's built-in registry client. Calling `aube` directly
    /// avoids depending on the npm compatibility shim installed by
    /// `aube activate`.
    async fn install_via_aube_cli(
        &self,
        ctx: &InstallContext,
        tv: &ToolVersion,
        options: &NpmOptions<'_>,
        package: &str,
    ) -> Result<()> {
        let bin_dir = tv.install_path().join("bin");
        let aube_program = self
            .dependency_path_for_install(&ctx.config, Some(&ctx.ts), AUBE_PROGRAM)
            .await
            .unwrap_or_else(|| AUBE_PROGRAM.into());
        self.write_aube_cli_project(
            &tv.install_path(),
            self.dependency_before_date(ctx.before_date, tv),
            self.exact_request_exemption(tv),
            options,
            tv.resolved_from_lockfile(),
        )?;
        let mut cmd = CmdLineRunner::new(aube_program)
            .arg("add")
            .arg("--global")
            .arg(package)
            .with_pr(ctx.pr.as_ref())
            .envs(ctx.ts.env_with_path_without_tools(&ctx.config).await?)
            .env_values(tv.install_env())
            .prepend_path(ctx.ts.list_paths(&ctx.config).await)?
            .prepend_path(
                self.dependency_toolset(&ctx.config)
                    .await?
                    .list_paths(&ctx.config)
                    .await,
            )?
            .prepend_path(vec![bin_dir])?
            .current_dir(tv.install_path());
        if let Some(args) = options.aube_args() {
            cmd = cmd.args(shell_words::split(args)?);
        }
        cmd.args(options.aube_cli_lifecycle_script_args()?)
            .execute()?;
        Ok(())
    }

    /// Render an aube embedded-install failure into an eyre error that keeps
    /// aube's full cause chain and remediation.
    ///
    /// aube returns a [`miette::Report`] whose `Display` prints only the
    /// outermost message (e.g. "failed to resolve dependencies"), which hides
    /// the actual reason — a supply-chain trust-policy block on a transitive
    /// dependency surfaces as an opaque resolution failure otherwise. Walk the
    /// cause chain so the real diagnostic is visible, and for the trust
    /// downgrade code translate aube's own config-file help into the
    /// mise-native `trust_policy_excludes` / `npm.shell_out`
    /// remedies, since mise owns the synthetic config aube's help tells the
    /// user to edit.
    fn format_aube_install_error(&self, err: miette::Report) -> jdx_err::Report {
        jdx_err::err!(redact_credentials(&build_aube_install_error_message(
            &err,
            &self.ba().full()
        )))
    }

    /// A configured `node`, when available, is handed to the embedded aube
    /// installer so lifecycle scripts spawn on it. `None` lets aube fall back
    /// to an ambient `node`.
    ///
    /// `selector` is the version-manager shape: mise hands over a real bin dir
    /// holding `node`/`npm`/`npx`, aube prepends it to PATH and uses that node
    /// for both `NODE` and `npm_node_execpath`. (`wrapper` is for hosts that
    /// interpose a shim on `node`; mise resolves the real binary here.)
    ///
    /// A tool with a `node` option instead gets the Node it selects, and aube binds its
    /// executables to that Node: their launchers run it by absolute path and leave `PATH`
    /// alone, so whatever they start still finds the project's own `node`.
    async fn aube_embed_runtime(
        &self,
        ctx: &InstallContext,
        bound_node: Option<&Path>,
    ) -> Option<EmbedderRuntime> {
        if let Some(node) = bound_node {
            return node
                .parent()
                .map(|dir| EmbedderRuntime::selector(dir).bind_bins_to(node));
        }
        let ts = self.dependency_toolset(&ctx.config).await.ok()?;
        let node = ts.which_bin(&ctx.config, "node").await?;
        node.parent().map(EmbedderRuntime::selector)
    }

    /// The Node a `node` option selects for this install, already installed as the tool's
    /// private dependency. Only the embedded aube writes launchers that name a Node, so
    /// another installer is refused rather than leaving the option without effect.
    async fn selected_node_binding(
        &self,
        ctx: &InstallContext,
        tv: &ToolVersion,
        options: &NpmOptions<'_>,
        package_manager: NpmPackageManager,
    ) -> Result<Option<BoundNode>> {
        let Some(request) = options.selected_node()? else {
            return Ok(None);
        };
        if package_manager != NpmPackageManager::Aube {
            jdx_err::bail!(
                "npm:{} sets node = {request:?}, which needs the embedded aube installer, but it installs with {package_manager}; \
                 remove the node option or set npm.package_manager to aube",
                self.display_tool_name()
            );
        }
        let dependencies = ctx.dependency_context(&tv.request).await?;
        let (_, selected) = dependencies
            .toolset
            .list_current_versions()
            .into_iter()
            .find(|(_, candidate)| candidate.ba().short == "node")
            .ok_or_else(|| {
                jdx_err::err!(
                    "missing selected node dependency for npm:{}",
                    self.display_tool_name()
                )
            })?;
        let node = dependencies
            .toolset
            .which_bin_spawnable(&ctx.config, "node")
            .await
            .ok_or_else(|| {
                jdx_err::err!(
                    "node@{} selected for npm:{} has no node executable",
                    selected.version,
                    self.display_tool_name()
                )
            })?;
        // The executable is found through the runtime path, which for an unlocked request
        // is a link such as `installs/node/24` that moves when a newer 24.x installs. Name
        // the installation itself so the tool keeps the Node it was bound to.
        let node = match node.strip_prefix(selected.runtime_path()) {
            Ok(relative) => selected.install_path().join(relative),
            Err(_) => node,
        };
        Ok(Some(BoundNode {
            request: request.to_string(),
            version: selected.version.clone(),
            node,
        }))
    }

    /// Keep embedded aube's regenerable state inside mise's npm cache tree.
    /// Project-local materialization means installed tools no longer depend on
    /// this store, so `mise cache prune npm` can reclaim it by normal cache age.
    fn aube_embed_install_overrides() -> EmbedderInstallOverrides {
        let root = crate::dirs::CACHE.join("npm").join("aube");
        EmbedderInstallOverrides {
            use_global_virtual_store: Some(false),
            cache_dir: Some(root.join("cache")),
            store_dir: Some(root.join("store")),
        }
    }

    /// Write the throwaway project's manifest, workspace boundary, and aube
    /// config for an embedded aube install. `allowBuilds` package lists go in
    /// `package.json` (aube's manifest namespace); release age and trust-policy
    /// excludes go in `.config/aube/config.toml`, which keeps aube-only keys out
    /// of npm's config.
    fn write_aube_embed_project(
        &self,
        install_path: &Path,
        before_date: Option<Timestamp>,
        release_age_exempt: Option<String>,
        options: &NpmOptions,
        allow_builds: &AllowBuilds,
        resolved_from_lockfile: bool,
    ) -> Result<()> {
        // Validate the fallible options before writing anything, so a malformed
        // value fails without leaving a half-written project dir behind.
        let mut aube_config = self.aube_project_config(
            before_date,
            release_age_exempt,
            options,
            resolved_from_lockfile,
        )?;
        // mise reads and writes `aube-lock.yaml` here; a user's own
        // `defaultLockfile`/`defaultLockfileFormat` must not redirect it.
        aube_config.insert(
            "defaultLockfile".to_string(),
            toml::Value::String("aube-lock.yaml".to_string()),
        );

        let mut manifest = serde_json::json!({
            "name": AUBE_PROJECT_NAME,
            "private": true,
        });
        if let AllowBuilds::Packages(packages) = allow_builds {
            let allow_builds = packages
                .iter()
                .map(|package| (package.clone(), serde_json::Value::Bool(true)))
                .collect::<serde_json::Map<_, _>>();
            manifest["aube"] = serde_json::json!({ "allowBuilds": allow_builds });
        }
        crate::file::write(
            install_path.join("package.json"),
            format!("{}\n", serde_json::to_string_pretty(&manifest)?),
        )?;
        // MISE_DATA_DIR may live inside a user's Node workspace (notably when
        // GitLab CI caches it below CI_PROJECT_DIR). Aube otherwise walks up
        // from this synthetic project and installs the enclosing workspace
        // instead of the requested tool. Make the install prefix its own
        // one-package workspace so discovery cannot escape it.
        crate::file::write(
            install_path.join("aube-workspace.yaml"),
            "packages:\n  - .\n",
        )?;

        let config_dir = install_path.join(".config/aube");
        crate::file::create_dir_all(&config_dir)?;
        crate::file::write(
            config_dir.join("config.toml"),
            format!("{}\n", toml::to_string_pretty(&aube_config)?),
        )?;
        Ok(())
    }

    fn write_aube_empty_dependencies(&self, install_path: &Path) -> Result<()> {
        let path = install_path.join("package.json");
        let mut manifest: serde_json::Value =
            serde_json::from_str(&crate::file::read_to_string(&path)?)?;
        manifest["dependencies"] = serde_json::json!({});
        crate::file::write(
            path,
            format!("{}\n", serde_json::to_string_pretty(&manifest)?),
        )?;
        Ok(())
    }

    fn write_aube_root_dependencies(
        &self,
        install_path: &Path,
        requirement: &str,
        with: &[WithPackage],
    ) -> Result<()> {
        let path = install_path.join("package.json");
        let mut manifest: serde_json::Value =
            serde_json::from_str(&crate::file::read_to_string(&path)?)?;
        let dependencies = std::iter::once((self.package_key(), requirement.into()))
            .chain(
                with.iter()
                    .map(|package| (package.name.clone(), package.requirement.clone().into())),
            )
            .collect::<serde_json::Map<String, Value>>();
        manifest["dependencies"] = Value::Object(dependencies);
        crate::file::write(
            path,
            format!("{}\n", serde_json::to_string_pretty(&manifest)?),
        )?;
        Ok(())
    }

    pub(crate) fn validate_aube_lock(
        &self,
        tv: &ToolVersion,
        lock: &crate::lockfile::AubeLock,
    ) -> Result<()> {
        let requirement = lock
            .graph
            .get("importers")
            .and_then(|v| v.get("."))
            .and_then(|v| v.get("dependencies"))
            .and_then(|v| v.get(self.package_key()))
            .and_then(|v| v.get("specifier"))
            .and_then(toml::Value::as_str);
        // The graph must also resolve the root to the locked version, apart from
        // a peer suffix, or it would install another release than the lock names.
        let resolved = lock
            .graph
            .get("importers")
            .and_then(|v| v.get("."))
            .and_then(|v| v.get("dependencies"))
            .and_then(|v| v.get(self.package_key()))
            .and_then(|v| v.get("version"))
            .and_then(toml::Value::as_str);
        // A dist-tag such as `next` is not a version yet: aube records the release
        // it picked, so there is nothing to compare until the tag is resolved.
        let resolves_locked_version = is_git_spec(&self.tool_name())
            || is_tarball_spec(&self.tool_name())
            || versions::SemVer::new(&tv.version).is_none()
            || resolved.is_some_and(|v| v.split('(').next() == Some(tv.version.as_str()));
        // The graph names a git source without its credentials; one written
        // with them still names the same source, so both sides are compared
        // as stored.
        let expected = self.aube_lock_stored_form(&self.package_requirement(tv)?);
        let requirement = requirement.map(|r| self.aube_lock_stored_form(r));
        if requirement.as_deref() != Some(expected.as_str()) || !resolves_locked_version {
            jdx_err::bail!(
                "npm:{} dependency graph does not match root version {}; run `mise lock`",
                self.display_tool_name(),
                tv.version
            );
        }
        let request_options = tv.request.options().literal();
        let dependencies = lock
            .graph
            .get("importers")
            .and_then(|v| v.get("."))
            .and_then(|v| v.get("dependencies"));
        for package in self.with_packages(&NpmOptions::new(&request_options))? {
            let specifier = dependencies
                .and_then(|v| v.get(&package.name))
                .and_then(|v| v.get("specifier"))
                .and_then(toml::Value::as_str);
            if specifier != Some(package.requirement.as_str()) {
                jdx_err::bail!(
                    "npm:{} dependency graph does not hold {} from its with option; run `mise lock --bump`",
                    self.display_tool_name(),
                    package.spec()
                );
            }
        }
        Ok(())
    }

    pub(crate) async fn resolve_aube_lock(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
    ) -> Result<crate::lockfile::GraphRef<crate::lockfile::AubeLock>> {
        if is_tarball_spec(&self.tool_name()) {
            // aube resolves a URL root without reading the tarball's
            // `optionalDependencies`, so a graph for it would silently lack
            // packages such as the per-platform binary. An install resolves
            // the downloaded archive instead, which does read them.
            jdx_err::bail!(
                "npm:{} is a tarball URL, which has no dependency graph in the lockfile",
                self.display_tool_name()
            );
        }
        // Resolving fetches the source, so it is refused in safe mode for a
        // URL that would get the user's logins, even for a version that is
        // installed already.
        tv.request.ensure_safe_url_tool_key()?;
        crate::backend::aube_host::init();
        let temp = tempfile::tempdir()?;
        let request_options = tv.request.options().literal();
        let options = NpmOptions::new(&request_options);
        let allow_builds = options.allow_builds()?;
        self.write_aube_embed_project(
            temp.path(),
            tv.before_date,
            self.exact_request_exemption(tv),
            &options,
            &allow_builds,
            false,
        )?;
        let requirement = self.package_requirement(tv)?;
        let with = self.with_packages(&options)?;
        self.write_aube_root_dependencies(temp.path(), &requirement, &with)?;
        let mut install_options = aube::embed::InstallOptions::new(temp.path());
        install_options.lockfile_only = true;
        install_options.ignore_scripts = true;
        install_options.run_root_lifecycle = false;
        install_options.control = aube::embed::InstallControl::silent()
            .with_prompt_decision_handler(Arc::new(AubePromptHandler {
                yes: Settings::cli_yes(),
            }));
        aube::embed::scope_env(
            npm_registry::scoped_env(config).await?,
            aube::embed::install_with_overrides(
                install_options,
                Self::aube_embed_install_overrides(),
            ),
        )
        .await
        .map_err(|error| self.format_aube_install_error(error))?;
        // aube resolved the git source by the URL of the request, and wrote it
        // into the graph and left it in the project. Both are committed beside
        // the lockfile, so they are kept without the URL's credentials; an
        // install puts them back (`aube_lock_install_yaml`).
        let contents = crate::file::read_to_string(temp.path().join("aube-lock.yaml"))?;
        let contents = self.aube_lock_stored_form(&contents);
        self.write_aube_root_dependencies(
            temp.path(),
            &self.aube_lock_stored_form(&requirement),
            &with,
        )?;
        let mut graph = crate::lockfile::AubeLock::from_yaml(&contents)?;
        graph.project = Some(crate::file::read_to_string(
            temp.path().join("package.json"),
        )?);
        if self.aube_lock_holds_credentials(&graph) {
            // The YAML spells the URL in a way the text above did not match.
            jdx_err::bail!(
                "npm:{} dependency graph cannot be stored without the credentials of its URL; \
                 pass them to git another way, such as a credential helper",
                self.display_tool_name()
            );
        }
        Ok(graph.into())
    }

    /// Configure a standalone `aube add --global` invocation to install into
    /// mise's per-tool prefix rather than aube's user-global prefix.
    fn write_aube_cli_project(
        &self,
        install_path: &Path,
        before_date: Option<Timestamp>,
        release_age_exempt: Option<String>,
        options: &NpmOptions<'_>,
        resolved_from_lockfile: bool,
    ) -> Result<()> {
        let bin_dir = install_path.join("bin");
        crate::file::create_dir_all(install_path)?;
        crate::file::create_dir_all(&bin_dir)?;
        let mut aube_config = self.aube_project_config(
            before_date,
            release_age_exempt,
            options,
            resolved_from_lockfile,
        )?;
        aube_config.insert(
            "globalDir".to_string(),
            toml::Value::String(install_path.to_string_lossy().into_owned()),
        );
        aube_config.insert(
            "globalBinDir".to_string(),
            toml::Value::String(bin_dir.to_string_lossy().into_owned()),
        );
        let config_dir = install_path.join(".config/aube");
        crate::file::create_dir_all(&config_dir)?;
        crate::file::write(
            config_dir.join("config.toml"),
            format!("{}\n", toml::to_string_pretty(&aube_config)?),
        )?;
        Ok(())
    }

    /// Build the project-scoped Aube settings shared by embedded and CLI installs.
    fn aube_project_config(
        &self,
        before_date: Option<Timestamp>,
        release_age_exempt: Option<String>,
        options: &NpmOptions<'_>,
        resolved_from_lockfile: bool,
    ) -> Result<toml::Table> {
        let trust_policy_excludes = options.trust_policy_excludes()?;
        let allow_low_downloads = options.allow_low_downloads()?;
        let allow_exotic_deps = options.allow_exotic_deps()?;
        let allow_builds = options.allow_builds()?;
        let with = self.with_packages(options)?;
        let mut config = toml::Table::new();
        if !matches!(allow_builds, AllowBuilds::None) {
            // The user's `.npmrc` `ignore-scripts=true` would otherwise win over
            // the in-process `ignore_scripts = false` and silently skip the
            // scripts `allow_builds` approved. Project config outranks it.
            config.insert("ignoreScripts".to_string(), toml::Value::Boolean(false));
        }
        if matches!(allow_builds, AllowBuilds::Packages(_)) {
            // aube merges its bundled trusted-dependencies list into every
            // allowlist, so a package list would approve far more than it
            // names. An explicit list means exactly those packages.
            config.insert(
                "useDefaultTrustedDependencies".to_string(),
                toml::Value::Boolean(false),
            );
        }
        // No cutoff means mise has the gate off for this install (a zero
        // `minimum_release_age` or an excluded tool).
        // Aube's own default is 24h, so say 0 explicitly rather than inherit it.
        let minutes = before_date.map_or(0, |before_date| {
            Self::build_aube_minimum_release_age(elapsed_seconds_ceil(before_date, process_now()))
        });
        config.insert(
            "minimumReleaseAge".to_string(),
            toml::Value::Integer(minutes.try_into()?),
        );
        // The exact versions the user asked for are theirs to choose, so only
        // their dependencies are held to the cutoff.
        let exempt = release_age_exempt
            .into_iter()
            .chain(with.iter().filter(|p| p.is_exact()).map(WithPackage::spec))
            .map(toml::Value::String)
            .collect::<Vec<_>>();
        if minutes > 0 && !exempt.is_empty() {
            config.insert(
                "minimumReleaseAgeExclude".to_string(),
                toml::Value::Array(exempt),
            );
        }
        if !trust_policy_excludes.is_empty() {
            config.insert(
                "trustPolicyExclude".to_string(),
                toml::Value::Array(
                    trust_policy_excludes
                        .into_iter()
                        .map(toml::Value::String)
                        .collect(),
                ),
            );
        }
        if allow_low_downloads || resolved_from_lockfile {
            // Exempt only the packages the user named, not the whole install, so
            // a transitive dependency below the threshold still fails the gate.
            // A matching mise.lock pin is itself approval for this check.
            config.insert(
                "allowedUnpopularPackages".to_string(),
                toml::Value::Array(
                    std::iter::once(self.package_key())
                        .chain(with.iter().map(|package| package.name.clone()))
                        .map(toml::Value::String)
                        .collect(),
                ),
            );
        }
        match allow_exotic_deps {
            // Nothing written: aube's own default stays in charge, so a
            // stricter org-managed config still wins.
            AllowExoticDeps::None => {}
            // Keep the gate on and name the exceptions, so a dependency
            // added by a later update is still stopped.
            AllowExoticDeps::Packages(packages) => {
                config.insert(
                    "blockExoticSubdepsExclude".to_string(),
                    toml::Value::Array(packages.into_iter().map(toml::Value::String).collect()),
                );
            }
            AllowExoticDeps::All => {
                config.insert(
                    "blockExoticSubdeps".to_string(),
                    toml::Value::Boolean(false),
                );
            }
        }
        Ok(config)
    }

    /// `name@version` for the tool's own package when the request is that
    /// exact version, which the release-age gate must not hold back.
    fn exact_request_exemption(&self, tv: &ToolVersion) -> Option<String> {
        match &tv.request {
            ToolRequest::Version { version, .. }
                if version != "latest" && *version == tv.version =>
            {
                Some(format!("{}@{}", self.package_key(), tv.version))
            }
            _ => None,
        }
    }

    /// The cutoff for the tool's dependencies. An exact request has none for
    /// the tool itself, but its unpinned dependencies still get the cutoff.
    fn dependency_before_date(
        &self,
        before_date: Option<Timestamp>,
        tv: &ToolVersion,
    ) -> Option<Timestamp> {
        before_date.or_else(|| self.exact_request_exemption(tv).and(tv.before_date))
    }

    fn build_aube_minimum_release_age(seconds: u64) -> u64 {
        seconds.div_ceil(60)
    }

    fn effective_npm_ignore_scripts(default: bool, args: &Option<Vec<String>>) -> bool {
        let Some(args) = args else {
            return default;
        };
        let mut ignore_scripts = default;
        let mut iter = args.iter().peekable();
        while let Some(arg) = iter.next() {
            if arg == "--ignore-scripts" {
                if let Some(value) = iter.peek().and_then(|next| parse_bool_arg(next)) {
                    ignore_scripts = value;
                    iter.next();
                } else {
                    ignore_scripts = true;
                }
            } else if arg == "--no-ignore-scripts" {
                ignore_scripts = false;
            } else if let Some(value) = arg.strip_prefix("--ignore-scripts=")
                && let Some(value) = parse_bool_arg(value)
            {
                ignore_scripts = value;
            }
        }
        ignore_scripts
    }

    fn warn_if_npm_package_lifecycle_scripts_skipped(&self, tv: &ToolVersion) {
        let names = if is_tarball_spec(&self.tool_name()) {
            Self::tarball_package_names(&tv.install_path())
        } else {
            vec![self.package_key()]
        };
        let Some((package_json_path, hooks)) = names
            .iter()
            .find_map(|name| Self::installed_package_lifecycle_scripts(&tv.install_path(), name))
        else {
            return;
        };
        warn!(
            "{}@{} declares npm lifecycle script(s) ({}) in {}, but mise skipped them with {}. Review the package before opting in. {}",
            self.display_backend_name(),
            tv.version,
            hooks.join(", "),
            package_json_path.display(),
            NPM_IGNORE_SCRIPTS_ARG,
            Self::npm_lifecycle_script_remediation()
        );
    }

    /// The name a tarball was installed under: the one that is in its own
    /// package.json, not the URL. Embedded aube records it as the root
    /// dependency in the prefix's package.json. npm writes no such file, but a
    /// global install puts only the root package at the top of
    /// `lib/node_modules` (its dependencies nest inside it), so that is the
    /// fallback. The hoisted `node_modules` of an aube install is never
    /// scanned, since it holds dependencies.
    fn tarball_package_names(install_path: &Path) -> Vec<String> {
        let recorded = std::fs::read_to_string(install_path.join("package.json"))
            .ok()
            .and_then(|json| serde_json::from_str::<serde_json::Value>(&json).ok())
            .and_then(|manifest| {
                manifest
                    .get("dependencies")
                    .and_then(serde_json::Value::as_object)
                    .map(|dependencies| dependencies.keys().cloned().collect::<Vec<_>>())
            })
            .unwrap_or_default();
        if !recorded.is_empty() {
            return recorded;
        }
        let top = install_path.join("lib").join("node_modules");
        let mut names = vec![];
        for entry in std::fs::read_dir(&top).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            if name.starts_with('@') {
                for child in std::fs::read_dir(entry.path())
                    .into_iter()
                    .flatten()
                    .flatten()
                {
                    names.push(format!("{name}/{}", child.file_name().to_string_lossy()));
                }
            } else {
                names.push(name);
            }
        }
        names
    }

    fn npm_lifecycle_script_remediation() -> String {
        format!(
            "Use `allow_builds` with npm {NPM_ALLOW_SCRIPTS_VERSION}+, use aube/pnpm, or explicitly set `npm_args = \"--ignore-scripts=false\"` if you accept all install scripts."
        )
    }

    fn installed_package_lifecycle_scripts(
        install_path: &Path,
        package_name: &str,
    ) -> Option<(std::path::PathBuf, Vec<&'static str>)> {
        for node_modules in [
            install_path.join("lib").join("node_modules"),
            install_path.join("node_modules"),
        ] {
            let package_json_path = node_modules.join(package_name).join("package.json");
            let hooks = Self::lifecycle_scripts_from_package_json(&package_json_path);
            if !hooks.is_empty() {
                return Some((package_json_path, hooks));
            }
        }
        None
    }

    fn lifecycle_scripts_from_package_json(package_json_path: &Path) -> Vec<&'static str> {
        // `prepare` does not run for versioned registry installs, which are what
        // the npm backend performs.
        const LIFECYCLE_SCRIPTS: &[&str] = &["preinstall", "install", "postinstall"];
        let Ok(package_json) = std::fs::read_to_string(package_json_path) else {
            return vec![];
        };
        let Ok(package_json) = serde_json::from_str::<serde_json::Value>(&package_json) else {
            return vec![];
        };
        let Some(scripts) = package_json
            .get("scripts")
            .and_then(|scripts| scripts.as_object())
        else {
            return vec![];
        };
        LIFECYCLE_SCRIPTS
            .iter()
            .filter(|script| scripts.contains_key(**script))
            .copied()
            .collect()
    }

    /// Whether shim generation would find anything to link in this install. An
    /// unreadable directory counts as having executables, so it cannot cause a warning.
    fn install_has_executables(install_path: &Path) -> bool {
        Self::bin_paths_for_install_path(install_path)
            .iter()
            .any(|dir| !matches!(crate::shims::list_executables_in_dir(dir), Ok(bins) if bins.is_empty()))
    }

    /// Directories to expose on PATH for an installed npm tool. mise makes a
    /// shim for every executable in them.
    ///
    /// bun's global install links the package's own executables into
    /// `<install>/bin`, and every dependency's executables (but none of the
    /// package's own) into `node_modules/.bin`. A bun install exposes only
    /// `bin/`, so dependencies get no shims.
    ///
    /// Everything else exposes whichever of `node_modules/.bin` and `bin/`
    /// exist. npm, pnpm and `aube add --global` link the package's
    /// executables into `bin/` and leave no `node_modules/.bin` at the
    /// install root. The embedded aube creates no `bin/`: its isolated layout
    /// links only the root's direct dependencies, which is the tool itself,
    /// into `node_modules/.bin`, and those shims resolve their target relative
    /// to that location, so they can't be moved. An install registered with
    /// `mise link` may have either layout. The bare install path is the
    /// last-resort fallback (npm global installs drop executables at the root
    /// on Windows).
    fn bin_paths_for_install_path(install_path: &Path) -> Vec<std::path::PathBuf> {
        let bin_dir = install_path.join("bin");
        if Self::is_bun_install(install_path) {
            return if bin_dir.exists() {
                vec![bin_dir]
            } else {
                vec![]
            };
        }
        let node_bin = install_path.join("node_modules").join(".bin");
        let mut paths = Vec::new();
        if node_bin.exists() {
            paths.push(node_bin);
        }
        if bin_dir.exists() {
            paths.push(bin_dir);
        }
        if paths.is_empty() {
            paths.push(install_path.to_path_buf());
        }
        paths
    }

    /// mise marks the bun installs it makes. Older ones carry only bun's
    /// lockfile, which `bun install --global` writes into the global
    /// directory, the install path, unless `--no-save` is set. A project
    /// registered with `mise link` may have a bun lockfile of its own, so the
    /// lockfile counts only for an install that resolves into a directory
    /// mise installs into.
    fn is_bun_install(install_path: &Path) -> bool {
        if bun_install_marker(install_path).exists() {
            return true;
        }
        // Bun installs made before mise wrote `.mise-bun` have only the lockfile.
        remove_by!("2027.12.0", "npm-bun-install-without-marker");
        ["bun.lock", "bun.lockb"]
            .iter()
            .any(|lockfile| install_path.join(lockfile).exists())
            && Self::is_managed_install(install_path)
    }

    /// Whether an install path resolves into a directory mise installs tools
    /// into, rather than to a project registered with `mise link`.
    fn is_managed_install(install_path: &Path) -> bool {
        let install_path = crate::file::canonicalize_or_self(install_path);
        [
            crate::dirs::INSTALLS.to_path_buf(),
            crate::dirs::INSTALL_STORE.to_path_buf(),
        ]
        .into_iter()
        .chain(crate::env::shared_install_dirs())
        .any(|dir| install_path.starts_with(crate::file::canonicalize_or_self(&dir)))
    }
}

/// Feeds aube's structured install events into a channel mise drains onto its
/// own progress job.
///
/// aube's default `Human` output mode renders its own clx progress display —
/// a branded root row with overall counts plus transient child rows per
/// in-flight tarball fetch — straight to stderr. Because mise and aube both
/// draw through clx, those rows land as siblings of the job mise already
/// started for the install, so the user sees two competing progress displays
/// for one operation, the second one branded by the engine they never chose.
/// `Events` mode suppresses every one of aube's own writes (the bar, the
/// `Resolving <pkg>...` lines, and the post-install dependency summary, all of
/// which are gated on `Human`) and hands the underlying numbers over instead.
#[derive(Debug)]
struct AubeProgressReporter {
    tx: tokio::sync::mpsc::UnboundedSender<aube::embed::InstallEvent>,
}

impl aube::embed::InstallReporter for AubeProgressReporter {
    fn report(&self, event: aube::embed::InstallEvent) {
        // Unbounded, so this never blocks an install worker waiting on us —
        // what the trait requires. A closed channel means the install already
        // returned and nobody is left to render the event.
        let _ = self.tx.send(event);
    }
}

/// Routes confirmations requested by embedded aube through mise's prompt UI.
///
/// The prompt UI owns TTY detection and progress suspension, so unattended
/// installs fail closed instead of waiting on stdin and interactive prompts
/// cannot be overwritten by the progress renderer.
#[derive(Debug)]
struct AubePromptHandler {
    yes: bool,
}

impl aube::embed::InstallPromptDecisionHandler for AubePromptHandler {
    fn decide(
        &self,
        prompt: aube::embed::InstallPrompt,
    ) -> aube::embed::InstallPromptDecisionFuture<'_> {
        let yes = self.yes;
        Box::pin(async move {
            if yes {
                return Ok(aube::embed::InstallPromptDecision::Accept);
            }
            let answer =
                crate::ui::prompt::confirm_with_default(aube_prompt_message(&prompt), false)
                    .map_err(|err| miette::miette!("{err:#}"))?;
            Ok(match answer {
                crate::ui::prompt::Confirmation::Yes => aube::embed::InstallPromptDecision::Accept,
                crate::ui::prompt::Confirmation::No => aube::embed::InstallPromptDecision::Decline,
                crate::ui::prompt::Confirmation::Unanswered
                | crate::ui::prompt::Confirmation::Unavailable => {
                    aube::embed::InstallPromptDecision::Unavailable
                }
            })
        })
    }
}

fn aube_prompt_message(prompt: &aube::embed::InstallPrompt) -> String {
    use aube::embed::InstallPrompt;

    match prompt {
        InstallPrompt::SimilarPackageName {
            package,
            suggested_package,
            popularity_rank,
            edit_distance,
        } => format!(
            "{package} resembles {suggested_package} (top-100,000 rank #{popularity_rank}, edit distance {edit_distance}). Continue adding {package}?"
        ),
        InstallPrompt::LowDownloadPackage {
            package,
            weekly_downloads,
            threshold,
        } => format!(
            "{package} looks suspicious: {weekly_downloads} downloads last week (threshold: {threshold}). Continue adding {package}?"
        ),
        InstallPrompt::NewPackageName {
            package,
            created_at,
            minimum_age_minutes,
        } => format!(
            "{package} is newly registered (first published {created_at}; minimum age: {minimum_age_minutes} minutes). Continue adding {package}?"
        ),
        _ => "aube requires confirmation before adding this package. Continue?".to_string(),
    }
}

/// Render one aube install event onto mise's progress job.
///
/// Everything goes in the message; the progress bar is deliberately left
/// alone. Driving it would mean `set_length(snap.estimated_bytes)`, and that
/// estimate is a moving, inflated target — aube resolves and downloads
/// concurrently, so the denominator climbs for most of the install, and it
/// keeps counting platform-mismatched optional deps that get pruned before
/// anything fetches them. The result is a bar pinned near 15% with an ETA
/// swinging between 5s and 30s. The package tally below is the honest number,
/// and mise's spinner already says the work is live.
/// Resolving fills a small leading slice, fetching most of the rest, and
/// linking holds the tail — the shape aube's own bar uses.
const AUBE_OPERATION_WEIGHTS: [f64; 3] = [0.15, 0.80, 0.05];

/// Turns aube's event stream into the reporter's phase and progress calls.
///
/// The plan itself — these three weights, plus the removal a forced reinstall
/// puts in front of them — is declared by the install wrapper through
/// [`Backend::install_operation_weights`] before the worker starts; this only
/// walks through it. Aube reports the phase on every snapshot rather than as
/// transitions, so this remembers the last phase seen and advances the
/// reporter's operation when it changes. One instance per install.
#[derive(Default)]
struct AubeProgress {
    operation: usize,
}

impl AubeProgress {
    fn apply(&mut self, event: aube::embed::InstallEvent, pr: &dyn SingleReport) {
        use aube::embed::{InstallEvent, InstallPhase};

        if let InstallEvent::Progress(snap) = &event {
            // Complete sits past the last declared operation, which the model
            // reads as "all declared work done, waiting for the worker".
            let operation = match snap.phase {
                Some(InstallPhase::Resolving) | None => 0,
                Some(InstallPhase::Fetching) => 1,
                Some(InstallPhase::Linking) => 2,
                Some(InstallPhase::Complete) => AUBE_OPERATION_WEIGHTS.len(),
            };
            // A snapshot from a phase already left would paint that phase's
            // label and counts over the current one. Neither the operation nor
            // the row goes backwards.
            if operation < self.operation {
                return;
            }
            for _ in self.operation..operation {
                pr.next_operation();
            }
            self.operation = operation;
        }
        apply_aube_event(event, pr);
    }
}

fn apply_aube_event(event: aube::embed::InstallEvent, pr: &dyn SingleReport) {
    use aube::embed::{InstallEvent, InstallOutputLevel, InstallPhase};

    match event {
        // The phase repeats on every progress snapshot, which also carries the
        // counts, so the bare transition needs no separate render.
        InstallEvent::Phase(_) => {}
        InstallEvent::Progress(snap) => {
            let (label, cur, total) = match snap.phase {
                // Resolving walks a frontier: the denominator is still growing,
                // and `resolved` can outrun the last total we saw.
                Some(InstallPhase::Resolving) | None => {
                    ("resolving", snap.resolved, snap.total.max(snap.resolved))
                }
                // Past resolution the package count is final, and progress is
                // how many are in place — from the store or the network.
                Some(InstallPhase::Fetching) => {
                    ("fetching", snap.reused + snap.downloaded, snap.resolved)
                }
                Some(InstallPhase::Linking) => {
                    ("linking", snap.reused + snap.downloaded, snap.resolved)
                }
                Some(InstallPhase::Complete) => ("installing", snap.resolved, snap.resolved),
            };

            // The first snapshot lands before resolution has counted anything;
            // `0/0 pkgs` is worse than no tally at all.
            let mut detail = if total == 0 {
                String::new()
            } else {
                format!("{cur}/{total} pkgs")
            };
            // Bytes actually transferred — no denominator, so nothing here can
            // be wrong the way a percentage would be. Omitted entirely for an
            // install served from the store, which downloads nothing.
            if snap.downloaded_bytes > 0 {
                if !detail.is_empty() {
                    detail.push_str(" · ");
                }
                detail.push_str(
                    &ByteSize::b(snap.downloaded_bytes)
                        .display()
                        .iec()
                        .to_string(),
                );
            }
            // The phase is the message; the tally is detail. Reporters with room
            // show them apart; those with one status line fold them back.
            pr.set_message(label.to_string());
            pr.set_detail(detail);
            if total > 0 && snap.phase != Some(InstallPhase::Complete) {
                pr.set_items(cur as u64, total as u64);
            }
        }
        // Text aube would have written to stderr itself. Warnings are the
        // user's business; a fatal error also comes back as the returned
        // `Err`, so this is never the only place one surfaces.
        InstallEvent::Output {
            level,
            code,
            message,
        } => match level {
            InstallOutputLevel::Info if code.as_deref() == Some("AUBE_LIFECYCLE_SCRIPT_OUTPUT") => {
                pr.println(message)
            }
            InstallOutputLevel::Info => debug!("aube: {message}"),
            InstallOutputLevel::Warning | InstallOutputLevel::Error => warn!("{message}"),
        },
    }
}

/// Returns true if `version` is a semver pre-release.
///
/// npm enforces strict semver (rule 9): any hyphen-introduced identifier after
/// the version core is a pre-release (`1.0.0-rc.1`, `0.42.0-nightly...`,
/// `2.0.0-canary.1`, `3.0.0-foo`). Build metadata (`+...`) is stripped first so
/// stable builds like `1.0.0+sha.abc` are not misclassified.
///
/// Stricter than the generic `VERSION_REGEX` channel-tag list — for npm it
/// catches any pre-release tag the maintainer chooses, not just the well-known
/// names mise happens to recognize.
pub(crate) fn is_semver_prerelease(version: &str) -> bool {
    let core_and_pre = version.split_once('+').map_or(version, |(v, _)| v);
    core_and_pre.contains('-')
}

fn npm_view_json(data: &Value) -> jdx_err::Result<&Value> {
    match data {
        // npm 12 changed `npm view --json` to always return an array. mise only
        // queries one package at a time here, so unwrap that compatibility shell.
        Value::Array(values) if values.len() == 1 => Ok(&values[0]),
        Value::Array(values) => Err(jdx_err::err!(
            "expected npm view --json to return one result, got {}",
            values.len()
        )),
        _ => Ok(data),
    }
}

fn npm_view_versions_time(data: &Value) -> jdx_err::Result<Vec<VersionInfo>> {
    let data = npm_view_json(data)?;
    let versions = data["versions"]
        .as_array()
        .ok_or_else(|| jdx_err::err!("invalid versions"))?;
    let time = data.get("time").and_then(|time| time.as_object());

    Ok(versions
        .iter()
        .filter_map(|v| v.as_str())
        .map(|version| {
            let created_at = time
                .and_then(|time| time.get(version))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            VersionInfo {
                version: version.to_string(),
                created_at,
                prerelease: Some(is_semver_prerelease(version)),
                ..Default::default()
            }
        })
        .collect())
}

fn npm_view_deprecated_versions(package: &str, output: &str) -> HashSet<String> {
    let prefix = format!("{package}@");
    output
        .lines()
        .filter_map(|line| line.strip_prefix(&prefix))
        .filter_map(|line| line.split_once(' '))
        .filter_map(|(version, field)| {
            // When `deprecated` is absent, npm collapses the remaining
            // `version` field to `<package>@<version> '<version>'` without a
            // `version =` label. Match `deprecated =` positively so the
            // shorthand version-only line is not treated as deprecated.
            field
                .starts_with("deprecated = ")
                .then_some(version.to_string())
        })
        .collect()
}

/// Build one npm range that covers every stable release plus every prerelease
/// core returned by the versions query. npm ranges exclude prereleases unless
/// a comparator in the same set names their major/minor/patch tuple.
fn npm_deprecated_query(package: &str, versions: &[VersionInfo]) -> Option<String> {
    if versions.is_empty() {
        return None;
    }

    let prerelease_cores = versions
        .iter()
        .filter(|version| version.prerelease == Some(true))
        .filter_map(|version| semver::Version::parse(&version.version).ok())
        .map(|version| (version.major, version.minor, version.patch))
        .collect::<BTreeSet<_>>();
    let ranges = std::iter::once(">=0.0.0-0".to_string())
        .chain(prerelease_cores.into_iter().map(|(major, minor, patch)| {
            format!(">={major}.{minor}.{patch}-0 <{major}.{minor}.{patch}")
        }))
        .collect::<Vec<_>>()
        .join(" || ");
    Some(format!("{package}@{ranges}"))
}

/// Exclude individually deprecated releases while retaining a package whose
/// entire version history is deprecated. npm uses that all-versions state for
/// package-level deprecation and still permits the package to be installed.
fn filter_deprecated_versions(
    versions: Vec<VersionInfo>,
    deprecated_versions: &HashSet<String>,
) -> Vec<VersionInfo> {
    if deprecated_versions.is_empty()
        || versions
            .iter()
            .all(|version| deprecated_versions.contains(&version.version))
    {
        return versions;
    }

    versions
        .into_iter()
        .filter(|version| !deprecated_versions.contains(&version.version))
        .collect()
}

/// Reject a selectively deprecated latest target. Preserve a missing target
/// because npm registries can briefly publish a dist-tag before its version
/// metadata, matching the direct registry path's behavior.
fn filter_deprecated_latest_dist_tag(
    latest: Option<String>,
    versions: &[VersionInfo],
    deprecated_versions: &HashSet<String>,
) -> Option<String> {
    let all_versions_deprecated = versions
        .iter()
        .all(|version| deprecated_versions.contains(&version.version));
    latest.filter(|latest| {
        all_versions_deprecated
            || !versions.iter().any(|version| version.version == *latest)
            || !deprecated_versions.contains(latest)
    })
}

fn npm_view_latest_dist_tag(data: &Value) -> jdx_err::Result<Option<String>> {
    let data = npm_view_json(data)?;
    let dist_tags = data.get("dist-tags").unwrap_or(data);
    Ok(match dist_tags["latest"] {
        Value::String(ref s) => Some(s.clone()),
        _ => None,
    })
}

fn parse_bool_arg(value: &str) -> Option<bool> {
    match value {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

/// Build the message for an aube embedded-install failure, preserving aube's
/// full cause chain and remediation.
///
/// aube returns a [`miette::Report`] whose `Display` prints only the outermost
/// message (e.g. "failed to resolve dependencies"), which hides the actual
/// reason — a supply-chain trust-policy block on a transitive dependency
/// surfaces as an opaque resolution failure otherwise. Walk the cause chain so
/// the real diagnostic is visible, and for the trust downgrade code translate
/// aube's own `.npmrc` / `pnpm-workspace.yaml` help into the mise-native
/// `trust_policy_excludes` / `npm.shell_out` remedies, since mise owns the
/// synthetic `.npmrc` aube's help tells the user to edit.
fn build_aube_install_error_message(err: &miette::Report, tool_full: &str) -> String {
    let mut msg = format!("aube install failed: {err}");
    for cause in err.chain().skip(1) {
        msg.push_str(&format!("\n  caused by: {cause}"));
    }
    if err.code().map(|c| c.to_string()).as_deref() == Some("ERR_AUBE_TRUST_DOWNGRADE") {
        msg.push_str(&format!(
            "\n\nThis is a supply-chain trust failure, not an ordinary version-resolution error. \
             An earlier release had stronger trust evidence than the selected release. \
             This can indicate a compromised or tampered release; it can also happen when a \
             maintainer manually publishes, backports outside the trusted workflow, skips \
             provenance for convenience, or uses a registry that strips metadata.\n\n\
             Before bypassing, inspect the package's npm release, source tag/commit, publisher \
             identity, and tarball; compare the metadata with npmjs.org. Confirm the release is \
             expected and nothing appears tampered with, then report inconsistent evidence to the \
             relevant upstream owner. Package-release drift belongs with the maintainer; metadata \
             present on npmjs.org but missing from a proxy or mirror belongs with that registry \
             operator.\n\n\
             Only after review, add the narrowest affected `<package>@<version>` to \
             `trust_policy_excludes` for this tool, e.g.:\n  \
             \"{tool_full}\" = {{ version = \"latest\", trust_policy_excludes = [\"<package>@<version>\"] }}\n\
             A bare package name exempts every version. `mise settings npm.shell_out=true` uses \
             the npm CLI and bypasses this check entirely, so it should be a last resort.\n\n\
             Investigation guide and known exceptions: \
             https://aube.jdx.dev/security#trust-policy"
        ));
    } else if matches!(
        err.code().map(|c| c.to_string()).as_deref(),
        Some(
            "ERR_AUBE_LOW_DOWNLOAD_PACKAGE"
                | "ERR_AUBE_NEW_PACKAGE_NAME"
                | "ERR_AUBE_SIMILAR_PACKAGE_NAME"
        )
    ) {
        msg.push_str(&format!(
            "\n  help: after verifying the package, set `allow_low_downloads = true` on `{tool_full}` to approve it"
        ));
    } else if msg.contains("blockExoticSubdeps") {
        // aube's own help points at `.npmrc` / `settings.toml`, which mise
        // generates and overwrites on every install. Name the mise option
        // instead. Matched on the message because the blocked-specifier
        // failure reaches mise as a plain registry error on some paths, with
        // `ERR_AUBE_BLOCKED_EXOTIC_SUBDEP` only on others.
        msg.push_str(&format!(
            "\n\n  A dependency in this package's graph is fetched from a git, file, or direct \
             tarball URL rather than the npm registry, which aube blocks by default.\n\n  \
             Review where that dependency actually comes from before allowing it — an \
             attacker-controlled URL in a transitive dependency is a supply-chain foothold the \
             registry's own protections never see. Then list it in `allow_exotic_deps` — the \
             package name is in the error above:\n  \
             \"{tool_full}\" = {{ version = \"latest\", allow_exotic_deps = [\"<package>\"] }}\n\n  \
             Every other package in the graph stays gated, including one a later update adds. \
             `allow_exotic_deps = true` exempts the whole graph instead and should be a last \
             resort."
        ));
    } else if let Some(help) = err.help() {
        msg.push_str(&format!("\n  help: {help}"));
    }
    msg
}

/// Returns install-time-only option keys for NPM backend.
pub(crate) fn install_time_option_keys() -> Vec<String> {
    vec![
        "npm_args".into(),
        "pnpm_args".into(),
        "bun_args".into(),
        "aube_args".into(),
        "allow_builds".into(),
        "trust_policy_excludes".into(),
        "allow_low_downloads".into(),
        "allow_exotic_deps".into(),
        "checksum".into(),
        "with".into(),
    ]
}

/// A distinct `short` per tool keeps the install-state memo, which is
/// process-wide, from mixing versions between tests.
#[cfg(test)]
pub(crate) fn test_backend(
    tool: &str,
    installs_path: Option<PathBuf>,
    opts: Option<ToolVersionOptions>,
) -> NPMBackend {
    let mut ba = BackendArg::new_raw(
        format!("npm:{tool}"),
        Some(tool.to_string()),
        tool.to_string(),
        opts,
        crate::args::BackendResolution::new(true),
    );
    if let Some(installs_path) = installs_path {
        ba.set_installs_path(installs_path);
    }
    NPMBackend::from_arg(ba)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{BackendArg, BackendResolution};
    use crate::toolset::{ToolRequest, ToolSource, ToolVersion};

    fn npm_request(options: &str) -> ToolRequest {
        ToolRequest::new_with_options(
            Arc::new(BackendArg::from("npm:prettier")),
            "3.0.0",
            crate::toolset::parse_tool_options(options),
            ToolSource::Argument,
        )
        .unwrap()
    }

    #[test]
    fn node_option_selects_a_node_dependency_from_the_same_source() {
        let request = npm_request(r#"node = "24""#);
        let node = selected_node_dependency(&request).unwrap().unwrap();
        assert_eq!(node.ba().short, "node");
        assert_eq!(node.version(), "24");
        assert_eq!(node.source(), request.source());

        assert!(
            selected_node_dependency(&npm_request(""))
                .unwrap()
                .is_none()
        );
        assert!(selected_node_dependency(&npm_request(r#"node = """#)).is_err());
    }

    #[test]
    fn bound_node_matches_only_the_selected_request_while_its_node_exists() {
        let install = tempfile::tempdir().unwrap();
        assert!(bound_node_matches(install.path(), None));
        assert!(!bound_node_matches(install.path(), Some("24")));

        let node = install.path().join("node");
        std::fs::write(&node, "").unwrap();
        let bound = BoundNode {
            request: "24".into(),
            version: "24.1.0".into(),
            node: node.clone(),
        };
        bound.write(install.path()).unwrap();
        assert_eq!(BoundNode::read(install.path()).unwrap(), Some(bound));
        assert!(bound_node_matches(install.path(), Some("24")));
        assert!(!bound_node_matches(install.path(), Some("26")));
        assert!(!bound_node_matches(install.path(), None));

        std::fs::remove_file(&node).unwrap();
        assert!(!bound_node_matches(install.path(), Some("24")));
    }

    #[test]
    fn install_has_executables_matches_what_shims_link() {
        let install = tempfile::tempdir().unwrap();
        let node_bin = install.path().join("node_modules").join(".bin");

        // a library install: package files but nothing to link
        std::fs::create_dir_all(install.path().join("node_modules").join("lodash")).unwrap();
        std::fs::write(install.path().join("package.json"), "{}").unwrap();
        assert!(!NPMBackend::install_has_executables(install.path()));
        std::fs::create_dir_all(&node_bin).unwrap();
        assert!(!NPMBackend::install_has_executables(install.path()));

        let name = if cfg!(windows) {
            "prettier.cmd"
        } else {
            "prettier"
        };
        std::fs::write(node_bin.join(name), "").unwrap();
        crate::file::make_executable(node_bin.join(name)).unwrap();
        assert!(NPMBackend::install_has_executables(install.path()));
    }

    #[cfg(unix)]
    fn npm_view_env(dirs: &[&Path]) -> BTreeMap<String, String> {
        let path = std::env::join_paths(dirs).unwrap();
        BTreeMap::from([(
            crate::env::PATH_KEY.to_string(),
            path.to_string_lossy().into_owned(),
        )])
    }

    #[cfg(unix)]
    fn fake_mise_shim(dir: &Path) {
        std::os::unix::fs::symlink(&*crate::env::MISE_BIN, dir.join("npm")).unwrap();
    }

    #[cfg(unix)]
    fn real_npm(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let npm = dir.join("npm");
        std::fs::write(&npm, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&npm, std::fs::Permissions::from_mode(0o755)).unwrap();
        npm
    }

    #[cfg(unix)]
    #[test]
    fn npm_view_program_skips_foreign_mise_shim() {
        let shims = tempfile::tempdir().unwrap();
        let node_bin = tempfile::tempdir().unwrap();
        fake_mise_shim(shims.path());
        let npm = real_npm(node_bin.path());
        let mut env = npm_view_env(&[shims.path(), node_bin.path()]);
        assert_eq!(npm_view_program(&mut env).unwrap(), npm.into_os_string());
    }

    #[cfg(unix)]
    #[test]
    fn npm_view_program_refuses_when_only_a_mise_shim_provides_npm() {
        let shims = tempfile::tempdir().unwrap();
        fake_mise_shim(shims.path());
        let mut env = npm_view_env(&[shims.path()]);
        let err = npm_view_program(&mut env).unwrap_err().to_string();
        assert!(err.contains("only npm on PATH is a mise shim"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn npm_view_program_skips_a_directory_named_npm() {
        let first = tempfile::tempdir().unwrap();
        let node_bin = tempfile::tempdir().unwrap();
        std::fs::create_dir(first.path().join("npm")).unwrap();
        let npm = real_npm(node_bin.path());
        let mut env = npm_view_env(&[first.path(), node_bin.path()]);
        assert_eq!(npm_view_program(&mut env).unwrap(), npm.into_os_string());
    }

    #[cfg(unix)]
    #[test]
    fn npm_view_program_resolves_an_empty_entry_to_an_absolute_path() {
        let shims = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        fake_mise_shim(shims.path());
        let npm = real_npm(cwd.path());
        let mut env = npm_view_env(&[shims.path(), Path::new("")]);
        let program = npm_view_program_in(&mut env, cwd.path()).unwrap();
        assert_eq!(program, npm.into_os_string());
        assert!(Path::new(&program).is_absolute());
    }

    #[cfg(unix)]
    #[test]
    fn npm_view_program_keeps_bare_name_when_npm_is_missing() {
        let empty = tempfile::tempdir().unwrap();
        let mut env = npm_view_env(&[empty.path()]);
        assert_eq!(npm_view_program(&mut env).unwrap(), OsString::from("npm"));
    }

    #[cfg(unix)]
    fn child_path(env: &BTreeMap<String, String>) -> Vec<PathBuf> {
        std::env::split_paths(&env[&*crate::env::PATH_KEY]).collect()
    }

    /// The system npm is a `#!/usr/bin/env node` script, so the child resolves `node` on
    /// the PATH it is given: the foreign shims dir must not be on it (#16066).
    #[cfg(unix)]
    #[test]
    fn npm_view_program_drops_the_foreign_shims_dir_from_the_child_path() {
        let shims = tempfile::tempdir().unwrap();
        let sys_bin = tempfile::tempdir().unwrap();
        fake_mise_shim(shims.path());
        std::os::unix::fs::symlink(&*crate::env::MISE_BIN, shims.path().join("node")).unwrap();
        let npm = sys_bin.path().join("npm");
        std::fs::write(&npm, "#!/usr/bin/env node\n").unwrap();
        crate::file::make_executable(&npm).unwrap();
        let mut env = npm_view_env(&[shims.path(), sys_bin.path()]);
        assert_eq!(npm_view_program(&mut env).unwrap(), npm.into_os_string());
        assert_eq!(child_path(&env), vec![sys_bin.path().to_path_buf()]);
    }

    /// A shims dir with a `node` shim but no `npm` would still catch the shebang lookup.
    #[cfg(unix)]
    #[test]
    fn npm_view_program_drops_a_dir_whose_node_is_mise() {
        let shims = tempfile::tempdir().unwrap();
        let node_bin = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(&*crate::env::MISE_BIN, shims.path().join("node")).unwrap();
        let npm = real_npm(node_bin.path());
        let mut env = npm_view_env(&[shims.path(), node_bin.path()]);
        assert_eq!(npm_view_program(&mut env).unwrap(), npm.into_os_string());
        assert_eq!(child_path(&env), vec![node_bin.path().to_path_buf()]);
    }

    /// A shared bin dir (`/usr/local/bin`) can hold a mise `npm` shim beside a real `node`.
    /// The shim is skipped, but the dir stays so the chosen npm can still find that node.
    #[cfg(unix)]
    #[test]
    fn npm_view_program_keeps_a_dir_whose_only_mise_entry_is_npm() {
        let shared = tempfile::tempdir().unwrap();
        let sys_bin = tempfile::tempdir().unwrap();
        fake_mise_shim(shared.path());
        let node = shared.path().join("node");
        std::fs::write(&node, "#!/bin/sh\n").unwrap();
        crate::file::make_executable(&node).unwrap();
        let npm = real_npm(sys_bin.path());
        let mut env = npm_view_env(&[shared.path(), sys_bin.path()]);
        let before = env.clone();
        assert_eq!(npm_view_program(&mut env).unwrap(), npm.into_os_string());
        assert_eq!(env, before);
    }

    #[cfg(unix)]
    #[test]
    fn npm_view_program_leaves_a_path_without_shims_untouched() {
        let node_bin = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        real_npm(node_bin.path());
        let mut env = npm_view_env(&[node_bin.path(), other.path()]);
        let before = env.clone();
        npm_view_program(&mut env).unwrap();
        assert_eq!(env, before);
    }

    const GIT_SOURCE_WITH_CREDENTIALS: &str = "git+https://user%40example.test:password%2Fvalue@git.example.test/org/repo.git?access_token=query-token#main";

    fn assert_diagnostic_redacts_credentials(diagnostic: &str) {
        for secret in [
            "user%40example.test",
            "password%2Fvalue",
            "access_token=query-token",
            "query-token",
        ] {
            assert!(
                !diagnostic.contains(secret),
                "diagnostic leaked {secret:?}: {diagnostic}"
            );
        }
        assert!(diagnostic.contains("git+https://git.example.test/org/repo.git?"));
    }

    #[test]
    fn tarball_specs_are_detected_and_aliased() {
        let url = "https://pkg.pr.new/kjanat/actionlint/@kjanat/actionlint@343";
        assert!(is_tarball_spec(url));
        assert!(!is_tarball_spec("prettier"));
        assert!(!is_tarball_spec("github:o/r"));
        assert!(tracks_source_head(url));
        assert_eq!(tarball_alias(url), "actionlint");
        assert_eq!(tarball_alias("https://h/p/tool-1.2.3.tgz"), "tool-1.2.3");
        assert_eq!(tarball_alias("https://h/p/tool.tar.gz?x=1#y"), "tool");
        assert!(validate_tarball_spec(url).is_ok());
        assert!(validate_tarball_spec("http://h/p/tool.tgz").is_err());
        assert!(validate_tarball_spec("https://h/").is_err());
        assert!(validate_tarball_spec("https://h/a b").is_err());
    }

    #[test]
    fn git_specs_are_detected_and_aliased() {
        for name in [
            "git+https://github.com/o/r",
            "git+ssh://git@github.com/o/r.git",
            "github:o/r",
        ] {
            assert!(is_git_spec(name), "{name}");
        }
        assert!(!is_git_spec("prettier"));
        assert!(!is_git_spec("@biomejs/biome"));
        assert_eq!(git_alias("git+https://github.com/o/r"), "r");
        assert_eq!(git_alias("git+ssh://git@github.com/o/r.git#main"), "r");
        assert_eq!(git_alias("github:o/r"), "r");
        assert!(validate_git_alias("github:o/r").is_ok());
        assert_eq!(
            git_remote("git+ssh://git@github.com:npm/cli.git"),
            "git@github.com:npm/cli.git"
        );
        assert_eq!(
            git_remote("git+ssh://git@github.com:22/npm/cli.git"),
            "ssh://git@github.com:22/npm/cli.git"
        );
        assert_eq!(
            git_remote("git+ssh://git@[::1]:2222/o/r.git"),
            "ssh://git@[::1]:2222/o/r.git"
        );
        assert!(git_tracks_head("github:o/r"));
        assert!(!git_tracks_head("github:o/r#v1"));
        assert!(validate_git_alias("github:o/.git").is_err());
        assert!(validate_git_alias("github:o/.").is_err());
        assert_eq!(git_remote("github:o/r#main"), "https://github.com/o/r.git");
        assert_eq!(git_remote("git+ssh://git@h/o/r.git"), "ssh://git@h/o/r.git");
        assert_eq!(git_alias("git+https://github.com/o/r.git/"), "r");
        assert_eq!(git_requirement("github:o/r#main", "v1"), "github:o/r#v1");
        assert_eq!(
            git_requirement("gitlab:o/r", "latest"),
            "git+https://gitlab.com/o/r.git"
        );
        assert_eq!(git_requirement("gitlab:o/r", "v1"), "gitlab:o/r#v1");
        assert_eq!(
            git_requirement("gitlab:o/r.git/", "v1"),
            "gitlab:o/r.git#v1"
        );
        assert_eq!(
            git_requirement("gitlab:o/r.git/", "latest"),
            "git+https://gitlab.com/o/r.git"
        );
        assert_eq!(
            git_requirement("github:o/r", "tag:latest"),
            "github:o/r#latest"
        );
        assert_eq!(
            git_requirement("github:o/r", "branch:feature/foo"),
            "github:o/r#feature/foo"
        );
        assert_eq!(
            git_requirement("git+https://github.com/o/r", "latest"),
            "git+https://github.com/o/r"
        );
        assert_eq!(
            git_requirement("git+https://github.com/o/r", "v1.2.0"),
            "git+https://github.com/o/r#v1.2.0"
        );
        assert_eq!(
            git_requirement("git+ssh://git@github.com:org/repo.git", "v1"),
            "git+ssh://git@github.com:org/repo.git#v1"
        );
    }

    #[test]
    fn scp_style_git_diagnostics_redact_query_tokens_without_changing_args() {
        for (source, expected_remote) in [
            (
                "git+ssh://git@host.example:owner/repo.git?token=query-secret",
                "git@host.example:owner/repo.git?token=query-secret",
            ),
            (
                "git+ssh://host.example:owner/repo.git?token=query-secret",
                "host.example:owner/repo.git?token=query-secret",
            ),
            (
                "git+ssh://git@host.example:owner/repo.git?token=query-secret&redirect=https://example.com",
                "git@host.example:owner/repo.git?token=query-secret&redirect=https://example.com",
            ),
        ] {
            let remote = git_remote(source);
            assert_eq!(remote, expected_remote);
            assert_eq!(
                git_ls_remote_args(&remote),
                ["ls-remote", "--", remote.as_str(), "HEAD"]
            );

            let display_remote = display_git_remote(&remote);
            for secret in [
                "git@",
                "token=query-secret",
                "query-secret",
                "redirect=https://example.com",
                "https://example.com",
            ] {
                assert!(
                    !display_remote.contains(secret),
                    "diagnostic leaked {secret:?}: {display_remote}"
                );
            }
            assert!(display_remote.starts_with("host.example:owner/repo.git?"));

            let stderr = format!("fatal: could not access {remote}");
            let redacted_stderr = redact_git_stderr(&stderr, &remote, &display_remote);
            assert!(redacted_stderr.contains(&display_remote));
            for secret in [
                "git@",
                "token=query-secret",
                "query-secret",
                "redirect=https://example.com",
                "https://example.com",
            ] {
                assert!(
                    !redacted_stderr.contains(secret),
                    "diagnostic leaked {secret:?}: {redacted_stderr}"
                );
            }

            let (_, path) = scp_style_remote_parts(&remote).unwrap();
            let trace =
                format!("trace: run_command: ssh host.example 'git-upload-pack \\'{path}\\''");
            let redacted_trace = redact_git_stderr(&trace, &remote, &display_remote);
            assert!(redacted_trace.contains("owner/repo.git?"));
            for secret in [
                "git@",
                "token=query-secret",
                "query-secret",
                "redirect=https://example.com",
                "https://example.com",
            ] {
                assert!(
                    !redacted_trace.contains(secret),
                    "diagnostic leaked {secret:?}: {redacted_trace}"
                );
            }
        }
    }

    #[tokio::test]
    async fn git_head_failure_redacts_scp_style_command_credentials() {
        let remote = git_remote(
            "git+ssh://git@127.0.0.1:mise-git-head-does-not-exist?access_token=query-token",
        );
        let error = git_head(&BackendArg::from("npm:fixture"), &remote)
            .await
            .unwrap_err()
            .to_string();

        for secret in ["git@", "access_token=query-token", "query-token"] {
            assert!(
                !error.contains(secret),
                "diagnostic leaked {secret:?}: {error}"
            );
        }
        assert!(error.contains("git ls-remote 127.0.0.1:mise-git-head-does-not-exist?"));
    }

    #[test]
    fn registry_version_rejects_package_spec_syntax() {
        for version in [
            "3.6.2",
            "3",
            "^3",
            "~3.6",
            ">=3 <4",
            "1.x || 2.x",
            "1.2.3 - 2.3.4",
            "*",
            "latest",
            "next",
            "1.0.0-rc.1+build.5",
        ] {
            assert!(
                validate_registry_version("prettier", version).is_ok(),
                "{version}"
            );
        }
        for version in [
            "/proc/self/cwd/payload",
            "./payload",
            "~/payload",
            "attacker/repo#v1.0.0",
            "github:attacker/repo",
            "file:payload",
            "link:payload",
            "https://example.com/x.tgz",
            "payload.tgz",
            "payload.TAR.GZ",
            "payload.tar",
            ".",
            "ref:sqlite",
            "npm:other@1",
            "",
        ] {
            assert!(
                validate_registry_version("prettier", version).is_err(),
                "{version}"
            );
        }
    }

    #[test]
    fn git_source_graph_is_stored_without_credentials() {
        let backend = create_npm_git_backend("git+https://ci:glpat-token@git.example.test/o/r.git");
        let request = ToolRequest::new(backend.ba().clone(), "v1", ToolSource::Argument).unwrap();
        let tv = ToolVersion::new(request, "v1".to_string());
        let url = "https://ci:glpat-token@git.example.test/o/r.git";
        assert_eq!(
            backend.package_requirement(&tv).unwrap(),
            format!("git+{url}#v1")
        );
        // The graph as aube writes it for the request's URL.
        let written = format!(
            r#"importers:
  .:
    dependencies:
      r:
        specifier: git+{url}#v1
        version: {url}#deadbeef
packages:
  '@o/r@{url}#deadbeef':
    resolution: {{commit: deadbeef, repo: {url}, type: git}}
"#
        );
        let written_lock = crate::lockfile::AubeLock::from_yaml(&written).unwrap();
        assert!(backend.aube_lock_holds_credentials(&written_lock));

        let stored = backend.aube_lock_stored_form(&written);
        assert!(
            !stored.contains("glpat-token"),
            "graph holds the token: {stored}"
        );
        assert!(stored.contains("specifier: git+https://git.example.test/o/r.git#v1\n"));
        assert!(stored.contains("repo: https://git.example.test/o/r.git, type: git"));
        let stored_lock = crate::lockfile::AubeLock::from_yaml(&stored).unwrap();
        assert!(!backend.aube_lock_holds_credentials(&stored_lock));

        // A graph stored with credentials is resolved again, whatever the
        // request's credentials are now, unless the install is `--locked`.
        for request in [
            "git+https://ci:glpat-token@git.example.test/o/r.git",
            "git+https://ci:rotated-token@git.example.test/o/r.git",
            "git+https://git.example.test/o/r.git",
        ] {
            let backend = create_npm_git_backend(request);
            assert!(
                backend.aube_lock_holds_credentials(&written_lock),
                "{request}"
            );
            assert!(
                !backend.installs_stored_aube_lock(&written_lock, false),
                "{request}"
            );
            assert!(
                backend.installs_stored_aube_lock(&written_lock, true),
                "{request}"
            );
            assert!(
                !backend.aube_lock_holds_credentials(&stored_lock),
                "{request}"
            );
            assert!(
                backend.installs_stored_aube_lock(&stored_lock, false),
                "{request}"
            );
        }
        // Another source's credentials are not this graph's to judge.
        let other = create_npm_git_backend("git+https://git.example.test/o/other.git");
        assert!(!other.aube_lock_holds_credentials(&written_lock));

        // Either one matches the request, and is installed with the credentials.
        for lock in [&stored_lock, &written_lock] {
            backend.validate_aube_lock(&tv, lock).unwrap();
            let installed = backend.aube_lock_install_yaml(lock).unwrap();
            assert_eq!(
                crate::lockfile::AubeLock::from_yaml(&installed).unwrap(),
                written_lock
            );
        }

        // A credential in the query string is for the lockfile to refuse: it
        // stays in the stored form, and a graph that holds it counts as holding
        // credentials.
        let backend = create_npm_git_backend(GIT_SOURCE_WITH_CREDENTIALS);
        assert_eq!(
            backend.aube_lock_stored_form(GIT_SOURCE_WITH_CREDENTIALS),
            "git+https://git.example.test/org/repo.git?access_token=query-token#main"
        );
        let query_url = "https://git.example.test/org/repo.git?access_token=query-token";
        let query_lock = crate::lockfile::AubeLock::from_yaml(&format!(
            r#"importers:
  .:
    dependencies:
      repo:
        specifier: git+{query_url}#main
        version: {query_url}#deadbeef
"#
        ))
        .unwrap();
        assert!(backend.aube_lock_holds_credentials(&query_lock));
        assert!(!backend.installs_stored_aube_lock(&query_lock, false));
    }

    #[test]
    fn git_source_credentials_only_go_where_the_graph_names_the_source() {
        let backend = create_npm_git_backend("git+https://ci:glpat-token@git.example.test/o/r.git");
        let stored = "https://git.example.test/o/r.git";
        for value in [
            stored.to_string(),
            format!("{stored}#deadbeef"),
            format!("git+{stored}#v1"),
            format!("r@{stored}#deadbeef"),
            format!("@o/r@{stored}#deadbeef(peer@1.0.0)"),
        ] {
            assert!(names_git_source(&value, stored), "{value}");
        }
        // A lockfile is not always the user's own writing. In these the
        // credentials would go to another host, or into a URL that host is sent.
        let foreign = [
            format!("https://evil.example.test/?next={stored}"),
            format!("https://evil.example.test/x@{stored}#deadbeef"),
            format!("//evil.example.test/x@{stored}"),
            format!("{stored}.evil.example.test/r.git"),
            format!("{stored}#deadbeef(x@https://evil.example.test/?next={stored})"),
        ];
        for value in &foreign {
            assert!(!names_git_source(value, stored), "{value}");
        }
        let lock = crate::lockfile::AubeLock::from_yaml(&format!(
            r#"packages:
  r@{stored}#deadbeef:
    resolution: {{commit: deadbeef, repo: {stored}, type: git}}
  other@1.0.0:
    resolution: {{tarball: '{}'}}
"#,
            foreign[0]
        ))
        .unwrap();
        let installed = backend.aube_lock_install_yaml(&lock).unwrap();
        assert!(installed.contains("https://ci:glpat-token@git.example.test/o/r.git"));
        assert!(installed.contains(&foreign[0]), "{installed}");
        assert_eq!(installed.matches("glpat-token").count(), 2, "{installed}");
    }

    #[test]
    fn git_source_diagnostics_redact_credentials_without_changing_requirements() {
        let error = git_package_install_spec(GIT_SOURCE_WITH_CREDENTIALS, "v1", true)
            .unwrap_err()
            .to_string();
        assert_diagnostic_redacts_credentials(&error);

        let backend = create_npm_git_backend(GIT_SOURCE_WITH_CREDENTIALS);
        assert_diagnostic_redacts_credentials(&backend.display_tool_name());
        assert_diagnostic_redacts_credentials(&backend.display_backend_name());

        assert_eq!(
            git_package_install_spec(GIT_SOURCE_WITH_CREDENTIALS, "tag:v1", false).unwrap(),
            "git+https://user%40example.test:password%2Fvalue@git.example.test/org/repo.git?access_token=query-token#v1"
        );
    }

    #[tokio::test]
    async fn git_head_failure_redacts_command_credentials() {
        let remote = "https://user%40example.test:password%2Fvalue@127.0.0.1:1/mise-git-head-does-not-exist?access_token=query-token";
        let error = git_head(&BackendArg::from("npm:fixture"), remote)
            .await
            .unwrap_err()
            .to_string();

        for secret in [
            "user%40example.test",
            "password%2Fvalue",
            "access_token=query-token",
            "query-token",
        ] {
            assert!(
                !error.contains(secret),
                "diagnostic leaked {secret:?}: {error}"
            );
        }
        assert!(error.contains("git ls-remote https://127.0.0.1:1/mise-git-head-does-not-exist?"));
    }

    #[test]
    fn git_source_lock_diagnostic_redacts_credentials() {
        let backend = create_npm_git_backend(GIT_SOURCE_WITH_CREDENTIALS);
        let request =
            ToolRequest::new(backend.ba().clone(), "deadbeef", ToolSource::Argument).unwrap();
        let tv = ToolVersion::new(request, "deadbeef".to_string());
        let error = backend
            .validate_aube_lock(&tv, &crate::lockfile::AubeLock::default())
            .unwrap_err()
            .to_string();

        assert_diagnostic_redacts_credentials(&error);
    }

    #[test]
    fn aube_diagnostic_redacts_credentials_once() {
        use miette::Diagnostic;
        use thiserror::Error;

        #[derive(Debug, Error, Diagnostic)]
        #[error("refusing to add a low-download package")]
        #[diagnostic(code(ERR_AUBE_LOW_DOWNLOAD_PACKAGE))]
        struct LowDownloads;

        let backend = create_npm_git_backend(GIT_SOURCE_WITH_CREDENTIALS);
        let error = backend
            .format_aube_install_error(miette::Report::new(LowDownloads))
            .to_string();

        assert_diagnostic_redacts_credentials(&error);
        assert!(error.contains(&redact_credentials(&format!(
            "npm:{GIT_SOURCE_WITH_CREDENTIALS}"
        ))));
    }

    #[derive(Debug, Default)]
    struct RecordingReport(std::sync::Mutex<Vec<String>>);

    impl SingleReport for RecordingReport {
        fn println(&self, message: String) {
            self.0.lock().unwrap().push(message);
        }
    }
    use crate::toolset::ToolVersionOptions;
    use pretty_assertions::assert_eq;

    #[test]
    fn tarball_package_is_found_without_a_recorded_dependency() {
        let write = |dir: &Path, body: &str| {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("package.json"), body).unwrap();
        };
        // npm: no package.json in the prefix; the root package is at the top
        // of lib/node_modules and its dependency nests inside it
        let npm = tempfile::tempdir().unwrap();
        let root = npm.path().join("lib/node_modules/@acme/hooky");
        write(
            &root,
            r#"{"name":"@acme/hooky","scripts":{"postinstall":"x"}}"#,
        );
        write(
            &root.join("node_modules/dep"),
            r#"{"name":"dep","scripts":{"postinstall":"y"}}"#,
        );
        let names = NPMBackend::tarball_package_names(npm.path());
        assert_eq!(names, vec!["@acme/hooky".to_string()]);
        let (path, hooks) =
            NPMBackend::installed_package_lifecycle_scripts(npm.path(), &names[0]).unwrap();
        assert_eq!(path, root.join("package.json"));
        assert_eq!(hooks, vec!["postinstall"]);

        // aube: the root dependency is recorded, and hoisted dependencies
        // under node_modules are not candidates
        let aube = tempfile::tempdir().unwrap();
        write(
            aube.path(),
            r#"{"dependencies":{"@acme/hooky":"file:/x/package.tgz"}}"#,
        );
        write(
            &aube.path().join("node_modules/dep"),
            r#"{"name":"dep","scripts":{"postinstall":"y"}}"#,
        );
        let names = NPMBackend::tarball_package_names(aube.path());
        assert_eq!(names, vec!["@acme/hooky".to_string()]);
        assert!(NPMBackend::installed_package_lifecycle_scripts(aube.path(), &names[0]).is_none());
    }

    #[test]
    fn tarball_version_is_the_whole_digest() {
        use sha2::{Digest, Sha256};

        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("package.tgz");
        std::fs::write(&archive, b"tarball bytes").unwrap();
        let digest = hex::encode(Sha256::digest(b"tarball bytes"));
        assert_eq!(tarball_version(&archive).unwrap(), digest);
    }

    #[tokio::test]
    async fn tarball_install_refuses_a_checksum() {
        let tmp = tempfile::tempdir().unwrap();
        let err = tarball_package_install_spec(
            "https://h/p/tool.tgz",
            "latest",
            true,
            &tmp.path().join("package.tgz"),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("checksum option is not supported"), "{err}");
        let err = tarball_package_install_spec(
            "http://h/p/tool.tgz",
            "latest",
            false,
            &tmp.path().join("package.tgz"),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("must use https://"), "{err}");
    }

    fn with_options(specs: &[&str]) -> ToolVersionOptions {
        let mut raw = ToolVersionOptions::default();
        raw.opts.insert(
            "with".to_string(),
            toml::Value::Array(specs.iter().map(|s| (*s).into()).collect()),
        );
        raw
    }

    #[test]
    fn with_accepts_only_registry_packages() {
        let parse = |spec: &str| {
            WithPackage::parse(spec).map(|package| (package.name, package.requirement))
        };
        for (spec, name, requirement) in [
            ("plugin", "plugin", "latest"),
            ("plugin@1.2.3", "plugin", "1.2.3"),
            ("@scope/plugin", "@scope/plugin", "latest"),
            ("@scope/plugin@^1 || ^2", "@scope/plugin", "^1 || ^2"),
            ("plugin@next", "plugin", "next"),
        ] {
            assert_eq!(parse(spec).unwrap(), (name.into(), requirement.into()));
        }
        for spec in [
            "plugin@",
            "../plugin",
            "./plugin.tgz",
            "@scope",
            "@scope/../plugin",
            "owner/repo",
            "github:owner/repo",
            "plugin@npm:other@1.0.0",
            "plugin@https://example.com/plugin.tgz",
            "plugin@file:../plugin",
            "git+https://example.com/repo.git",
        ] {
            assert!(parse(spec).is_err(), "{spec}");
        }
    }

    #[test]
    fn with_rejects_duplicates_and_the_tool_itself() {
        let backend = create_npm_backend("textlint");
        let with = |specs: &[&str]| {
            let raw = with_options(specs);
            backend
                .with_packages(&NpmOptions::new(&raw))
                .map(|packages| packages.iter().map(WithPackage::spec).collect::<Vec<_>>())
        };
        assert_eq!(with(&["b@2", "a"]).unwrap(), ["a@latest", "b@2"]);
        assert!(with(&["a@1", "a@2"]).is_err());
        assert!(with(&["textlint@1"]).is_err());

        // The file name of a tarball URL is not the name of its package.
        let raw = with_options(&["semver@7.6.3"]);
        create_npm_git_backend("https://example.com/semver.tgz")
            .with_packages(&NpmOptions::new(&raw))
            .unwrap();
    }

    #[test]
    fn a_locked_tarball_needs_exact_with_versions() {
        let check = |tool: &str, spec: &str| {
            create_npm_git_backend(tool).ensure_with_is_locked(&[WithPackage::parse(spec).unwrap()])
        };
        let tarball = "https://pkg.pr.new/owner/repo/tool@1";
        check(tarball, "plugin@1.2.3").unwrap();
        assert!(check(tarball, "plugin@^1").is_err());
        assert!(check(tarball, "plugin").is_err());
        // The dependency graph pins the others.
        check("tool", "plugin@^1").unwrap();
    }

    #[test]
    fn with_order_does_not_change_the_lock_entry() {
        let first = with_options(&["b@2", "a@1"]);
        let second = with_options(&["a@1", "b@2"]);
        assert_eq!(
            NpmOptions::new(&first).lockfile_options()["with"],
            r#"["a@1", "b@2"]"#
        );
        assert_eq!(
            NpmOptions::new(&first).lockfile_options(),
            NpmOptions::new(&second).lockfile_options()
        );
        let empty = with_options(&[]);
        assert!(NpmOptions::new(&empty).lockfile_options().is_empty());
    }

    #[test]
    fn with_packages_share_the_exemptions_of_a_named_package() {
        let backend = create_npm_backend("textlint");
        let mut raw = with_options(&["exact@1.2.3", "ranged@^1"]);
        raw.opts
            .insert("allow_low_downloads".into(), toml::Value::Boolean(true));
        let before: Timestamp = "2026-12-05T00:00:00Z".parse().unwrap();
        let config = backend
            .aube_project_config(Some(before), None, &NpmOptions::new(&raw), false)
            .unwrap();
        assert_eq!(
            config["allowedUnpopularPackages"],
            toml::Value::Array(vec!["textlint".into(), "exact".into(), "ranged".into()])
        );
        assert_eq!(
            config["minimumReleaseAgeExclude"],
            toml::Value::Array(vec!["exact@1.2.3".into()])
        );
    }

    #[test]
    fn a_locked_graph_must_hold_the_with_packages() {
        let backend = create_npm_backend("textlint");
        let check = |specs: &[&str]| {
            let mut request =
                ToolRequest::new(backend.ba().clone(), "16.0.0", ToolSource::Argument).unwrap();
            request.set_options(with_options(specs));
            let tv = ToolVersion::new(request, "16.0.0".to_string());
            let lock = crate::lockfile::AubeLock::from_yaml(
                r#"importers:
  .:
    dependencies:
      textlint:
        specifier: 16.0.0
        version: 16.0.0
      rule:
        specifier: ^1
        version: 1.2.3
"#,
            )
            .unwrap();
            backend.validate_aube_lock(&tv, &lock)
        };
        check(&["rule@^1"]).unwrap();
        assert!(check(&["rule@^2"]).is_err());
        assert!(check(&["rule@^1", "missing"]).is_err());
    }

    #[test]
    fn with_commands_are_unlinked_and_the_tools_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let write = |path: &str, contents: &str| {
            let path = tmp.path().join(path);
            crate::file::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        };
        write(
            "package.json",
            r#"{"dependencies":{"tool":"1.0.0","@scope/plugin":"1.0.0","other":"1.0.0"}}"#,
        );
        write("node_modules/tool/package.json", r#"{"bin":"cli.js"}"#);
        write(
            "node_modules/@scope/plugin/package.json",
            r#"{"bin":"cli.js","bundleDependencies":["bundled"]}"#,
        );
        write(
            "node_modules/@scope/plugin/node_modules/bundled/package.json",
            r#"{"bin":{"bundled-bin":"b.js"}}"#,
        );
        // A command name never leads outside `.bin`.
        write(
            "node_modules/other/package.json",
            r#"{"bin":{"helper":"h.js","../tool/package.json":"x.js"}}"#,
        );
        for bin in ["tool", "plugin", "helper", "bundled-bin"] {
            write(&format!("node_modules/.bin/{bin}"), "");
            if cfg!(windows) {
                write(&format!("node_modules/.bin/{bin}.cmd"), "");
                write(&format!("node_modules/.bin/{bin}.ps1"), "");
            }
        }
        let with = |specs: &[&str]| {
            specs
                .iter()
                .map(|spec| WithPackage::parse(spec).unwrap())
                .collect::<Vec<_>>()
        };
        unlink_with_bins(tmp.path(), &with(&["@scope/plugin", "other"])).unwrap();
        let mut left = std::fs::read_dir(tmp.path().join("node_modules/.bin"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();
        left.sort();
        if cfg!(windows) {
            assert_eq!(left, ["tool", "tool.cmd", "tool.ps1"]);
        } else {
            assert_eq!(left, ["tool"]);
        }
        assert!(tmp.path().join("node_modules/tool/package.json").exists());

        // A command both have could belong to either.
        write(
            "node_modules/other/package.json",
            r#"{"bin":{"tool":"h.js"}}"#,
        );
        let err = unlink_with_bins(tmp.path(), &with(&["other"])).unwrap_err();
        assert!(err.to_string().contains("which the tool has too"), "{err}");

        // On Windows `tool.cmd` is also a launcher of the command `tool`.
        write(
            "node_modules/other/package.json",
            r#"{"bin":{"tool.cmd":"h.js"}}"#,
        );
        assert_eq!(
            unlink_with_bins(tmp.path(), &with(&["other"])).is_err(),
            cfg!(windows)
        );

        // A tarball tool named by its real package name leaves no tool.
        write("package.json", r#"{"dependencies":{"tool":"1.0.0"}}"#);
        let err = unlink_with_bins(tmp.path(), &with(&["tool"])).unwrap_err();
        assert!(err.to_string().contains("own package"), "{err}");
    }

    #[test]
    fn aube_lock_must_install_the_checksum_verified_archive() {
        use sha2::{Digest, Sha512};

        let backend = create_npm_backend("pnpm");
        let request =
            ToolRequest::new(backend.ba().clone(), "10.15.0", ToolSource::Argument).unwrap();
        let tv = ToolVersion::new(request, "10.15.0".to_string());
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("package.tgz");
        std::fs::write(&archive, "genuine").unwrap();
        let check = |version: &str, key: &str, tarball: &str| {
            let lock = crate::lockfile::AubeLock::from_yaml(&format!(
                r#"importers:
  .:
    dependencies:
      pnpm:
        specifier: 10.15.0
        version: {version}
packages:
  {key}:
    resolution: {{integrity: sha512-{}}}
"#,
                BASE64_STANDARD.encode(Sha512::digest(tarball))
            ))
            .unwrap();
            backend.ensure_aube_lock_installs_archive(&tv, &lock, &archive)
        };

        check("10.15.0", "pnpm@10.15.0", "genuine").unwrap();
        check("10.15.0(peer@1.0.0)", "pnpm@10.15.0", "genuine").unwrap();
        check("10.15.0(peer@1.0.0)", "pnpm@10.15.0(peer@1.0.0)", "genuine").unwrap();
        assert!(check("10.15.0", "pnpm@10.15.0", "altered").is_err());
        assert!(check("10.16.0", "pnpm@10.16.0", "genuine").is_err());
        assert!(check("10.15.0", "other@10.15.0", "genuine").is_err());
        let empty = crate::lockfile::AubeLock::default();
        assert!(
            backend
                .ensure_aube_lock_installs_archive(&tv, &empty, &archive)
                .is_err()
        );
    }

    fn create_npm_backend(tool: &str) -> NPMBackend {
        let ba = BackendArg::new_raw(
            "npm".to_string(),
            Some(tool.to_string()),
            tool.to_string(),
            None,
            BackendResolution::new(true),
        );
        NPMBackend::from_arg(ba)
    }

    fn create_npm_git_backend(tool: &str) -> NPMBackend {
        let full = format!("npm:{tool}");
        let ba = BackendArg::new_raw(
            full.clone(),
            Some(full),
            tool.to_string(),
            None,
            BackendResolution::new(true),
        );
        NPMBackend::from_arg(ba)
    }

    #[test]
    fn git_head_and_tarball_versions_are_unordered() {
        for tool in [
            "git+ssh://git@github.com/o/r.git",
            "github:o/r",
            "https://example.com/r@1.tgz",
        ] {
            assert!(
                create_npm_git_backend(tool).versions_are_unordered("latest"),
                "{tool}"
            );
        }
        // A pinned ref and a registry package keep their ordering.
        assert!(!create_npm_git_backend("github:o/r#v1").versions_are_unordered("latest"));
        assert!(!create_npm_backend("left-pad").versions_are_unordered("latest"));
    }

    #[test]
    fn latest_installed_version_ignores_latest_symlink_into_prerelease() {
        let tmp = tempfile::tempdir().unwrap();
        let installs_path = tmp.path().join("installs/npm-happy-latest-link");
        std::fs::create_dir_all(installs_path.join("1.2.4")).unwrap();
        std::fs::create_dir_all(installs_path.join("1.3.1-3")).unwrap();
        crate::file::make_symlink_or_file(Path::new("./1.3.1-3"), &installs_path.join("latest"))
            .unwrap();
        let backend = test_backend("happy-latest-link", Some(installs_path), None);

        assert_eq!(
            backend.latest_installed_version(None).unwrap().as_deref(),
            Some("1.2.4")
        );
    }

    /// Packages such as `@deepseek-ai/dsh` publish only pre-releases, so the
    /// `latest` dist-tag installs one and `latest` must still resolve to it.
    #[test]
    fn latest_installed_version_falls_back_to_prerelease_without_stable() {
        let tmp = tempfile::tempdir().unwrap();
        let installs_path = tmp.path().join("installs/npm-happy-prerelease-only");
        std::fs::create_dir_all(installs_path.join("0.1.5-rc.1")).unwrap();
        std::fs::create_dir_all(installs_path.join("0.1.5-rc.2")).unwrap();
        let backend = test_backend("happy-prerelease-only", Some(installs_path), None);

        assert_eq!(
            backend.latest_installed_version(None).unwrap().as_deref(),
            Some("0.1.5-rc.2")
        );
    }

    #[test]
    fn latest_installed_version_keeps_prereleases_when_enabled() {
        let tmp = tempfile::tempdir().unwrap();
        let installs_path = tmp.path().join("installs/npm-happy-prerelease-enabled");
        std::fs::create_dir_all(installs_path.join("1.3.1-3")).unwrap();
        let mut opts = ToolVersionOptions::default();
        opts.opts
            .insert("prerelease".to_string(), toml::Value::Boolean(true));
        let backend = test_backend(
            "happy-prerelease-enabled",
            Some(installs_path.clone()),
            Some(opts),
        );

        assert_eq!(
            backend.latest_installed_version(None).unwrap().as_deref(),
            Some("1.3.1-3")
        );

        crate::file::make_symlink_or_file(Path::new("./1.3.1-3"), &installs_path.join("latest"))
            .unwrap();
        assert_eq!(
            backend.latest_installed_version(None).unwrap().as_deref(),
            Some("1.3.1-3")
        );
    }

    /// The generated `latest` link leaves pre-releases out, so it must not
    /// hold a pre-release request back on the stable install (#15256).
    #[test]
    fn latest_installed_version_with_prereleases_skips_stable_latest_link() {
        let tmp = tempfile::tempdir().unwrap();
        let installs_path = tmp.path().join("installs/npm-happy-prerelease-link");
        std::fs::create_dir_all(installs_path.join("1.2.4")).unwrap();
        std::fs::create_dir_all(installs_path.join("1.3.1-3")).unwrap();
        crate::file::make_symlink_or_file(Path::new("./1.2.4"), &installs_path.join("latest"))
            .unwrap();
        let mut opts = ToolVersionOptions::default();
        opts.opts
            .insert("prerelease".to_string(), toml::Value::Boolean(true));
        let backend = test_backend("happy-prerelease-link", Some(installs_path), Some(opts));

        assert_eq!(
            backend.latest_installed_version(None).unwrap().as_deref(),
            Some("1.3.1-3")
        );
    }

    #[test]
    fn installed_versions_matching_skips_numeric_prereleases_unless_requested() {
        let tmp = tempfile::tempdir().unwrap();
        let installs_path = tmp.path().join("installs/npm-happy-matching");
        let backend = test_backend("happy-matching", Some(installs_path.clone()), None);
        for version in ["1.2.4", "1.3.1-3"] {
            let install_path = installs_path.join(version);
            std::fs::create_dir_all(&install_path).unwrap();
            crate::toolset::install_state::add_tool_version(backend.ba(), &install_path, version);
        }

        assert_eq!(backend.list_installed_versions_matching("1"), ["1.2.4"]);
        assert_eq!(
            backend.list_installed_versions_matching("1.3"),
            Vec::<String>::new()
        );
        assert_eq!(
            backend.list_installed_versions_matching("1.3.1-3"),
            ["1.3.1-3"]
        );
    }

    #[tokio::test]
    async fn latest_version_cache_is_not_shared_between_packages() {
        let _config = crate::config::Config::get().await.unwrap();
        let scoped = NPMBackend::from_arg("npm:@acme-latest-cache/cli".into());
        let unscoped = NPMBackend::from_arg("npm:acme-latest-cache-cli".into());
        // Kebab-casing gives both the same cache directory.
        assert_eq!(scoped.ba.cache_path(), unscoped.ba.cache_path());

        let latest = Some("1.0.0".to_string());
        let unscoped_cache = unscoped.latest_version_cache(None);
        let unscoped_cache = unscoped_cache.lock().await;
        unscoped_cache.write(&latest).unwrap();
        assert_eq!(unscoped_cache.get_cached().unwrap(), latest);

        let scoped_cache = scoped.latest_version_cache(None);
        let scoped_cache = scoped_cache.lock().await;
        assert!(scoped_cache.get_cached().is_err());
    }

    #[tokio::test]
    async fn latest_version_cache_is_not_shared_between_registries() {
        let _config = crate::config::Config::get().await.unwrap();
        let backend = NPMBackend::from_arg("npm:acme-latest-cache-registry".into());
        let contexts = [None, Some("https://npm.example/")];
        for context in contexts
            .into_iter()
            .chain([Some("https://npm.other.example/")])
        {
            backend
                .latest_version_cache(context)
                .lock()
                .await
                .clear()
                .unwrap();
        }

        // What one registry calls `latest` says nothing about another's.
        let latest = Some("1.0.0".to_string());
        let other = backend.latest_version_cache(Some("https://npm.other.example/"));
        let other = other.lock().await;
        other.write(&latest).unwrap();
        assert_eq!(other.get_cached().unwrap(), latest);

        for context in contexts {
            let cache = backend.latest_version_cache(context);
            assert!(cache.lock().await.get_cached().is_err());
        }
    }

    #[tokio::test]
    async fn exact_semver_versions_resolve_without_remote_discovery() {
        let config = crate::config::Config::get().await.unwrap();
        let backend = create_npm_backend("prettier");

        assert_eq!(
            backend
                .resolve_exact_version(&config, "3.1.0")
                .await
                .unwrap()
                .as_deref(),
            Some("3.1.0")
        );
        assert_eq!(
            backend
                .resolve_exact_version(&config, "1.1.0-beta.1")
                .await
                .unwrap()
                .as_deref(),
            Some("1.1.0-beta.1")
        );
    }

    #[tokio::test]
    async fn fuzzy_versions_require_remote_discovery() {
        let config = crate::config::Config::get().await.unwrap();
        let backend = create_npm_backend("prettier");

        for version in ["latest", "3", "3.1", "^3.1.0", ">=3.1.0", "next"] {
            assert_eq!(
                backend
                    .resolve_exact_version(&config, version)
                    .await
                    .unwrap(),
                None,
                "{version} should use remote discovery"
            );
        }
    }

    #[test]
    fn test_get_dependencies_for_npm_itself() {
        // The node dependency only orders a node that is already in the install
        // set; it does not cause node to be installed automatically.
        let backend = create_npm_backend("npm");
        let deps = backend.get_dependencies().unwrap();
        assert_eq!(deps, vec!["node"]);
    }

    #[test]
    fn test_get_dependencies_default_package_manager() {
        // Default (auto) needs no external installer. Node remains an ordering
        // dependency for configured packages that need it at runtime.
        let backend = create_npm_backend("prettier");
        let deps = backend.get_dependencies().unwrap();
        assert_eq!(deps, vec!["node"]);
    }

    #[test]
    fn embedded_aube_store_drops_stream_files_an_interrupted_install_left() {
        // An install killed mid-extraction leaves `.aube-stream-*` behind. aube
        // sweeps them when a writer opens the store and nothing else holds it,
        // so mise relies on that for the store it hands aube.
        let tmp = tempfile::tempdir().unwrap();
        let store_dir = tmp.path().join("store");
        let files = store_dir.join("v1").join("files");
        std::fs::create_dir_all(&files).unwrap();
        let abandoned = files.join(format!("{}dead", aube_store::STREAM_TEMP_PREFIX));
        let cas_file = files.join("ab-content");
        std::fs::write(&abandoned, b"partial").unwrap();
        std::fs::write(&cas_file, b"content").unwrap();

        let store = aube_store::Store::with_dirs(files, tmp.path().join("cache"));
        store.prepare_for_write().unwrap();

        assert!(!abandoned.exists());
        assert!(cas_file.exists());
        // The layout mise configures is the one aube sweeps.
        assert_eq!(
            NPMBackend::aube_embed_install_overrides().store_dir,
            Some(crate::dirs::CACHE.join("npm").join("aube").join("store"))
        );
    }

    #[test]
    fn embedded_aube_uses_mise_owned_cache_and_store() {
        let overrides = NPMBackend::aube_embed_install_overrides();
        let root = crate::dirs::CACHE.join("npm").join("aube");

        assert_eq!(overrides.use_global_virtual_store, Some(false));
        assert_eq!(overrides.cache_dir, Some(root.join("cache")));
        assert_eq!(overrides.store_dir, Some(root.join("store")));
    }

    #[test]
    fn test_build_npm_release_age_args_legacy() {
        let before_date: Timestamp = "2024-01-02T03:04:05Z".parse().unwrap();
        let args = NPMBackend::build_npm_release_age_args(before_date, 86400, false);
        assert_eq!(
            args,
            vec![
                OsString::from("--before"),
                OsString::from("2024-01-02T03:04:05Z")
            ]
        );
    }

    #[test]
    fn test_build_npm_release_age_args_sub_day_uses_before() {
        let before_date: Timestamp = "2024-01-01T00:00:00Z".parse().unwrap();
        let args = NPMBackend::build_npm_release_age_args(before_date, 1, true);
        assert_eq!(
            args,
            vec![
                OsString::from("--before"),
                OsString::from("2024-01-01T00:00:00Z")
            ]
        );
    }

    #[test]
    fn test_build_npm_release_age_args_full_days() {
        let before_date: Timestamp = "2024-01-01T00:00:00Z".parse().unwrap();
        let args = NPMBackend::build_npm_release_age_args(before_date, 86400 * 3, true);
        assert_eq!(args, vec![OsString::from("--min-release-age=3")]);
    }

    #[test]
    fn test_build_npm_release_age_args_tolerates_drift() {
        // Regression test for #9156: "3d" re-converted after ~30s of drift
        // must not round up to 4 days.
        let before_date: Timestamp = "2024-01-01T00:00:00Z".parse().unwrap();
        let args = NPMBackend::build_npm_release_age_args(before_date, 86400 * 3 + 30, true);
        assert_eq!(args, vec![OsString::from("--min-release-age=3")]);
    }

    #[test]
    fn test_build_npm_release_age_args_past_tolerance_rounds_up() {
        // Drift larger than BEFORE_DATE_TOLERANCE_SECS still rounds up so
        // cutoffs remain at least as strict as requested.
        let before_date: Timestamp = "2024-01-01T00:00:00Z".parse().unwrap();
        let args = NPMBackend::build_npm_release_age_args(before_date, 86400 * 3 + 120, true);
        assert_eq!(args, vec![OsString::from("--min-release-age=4")]);
    }

    #[test]
    fn test_build_npm_release_age_args_one_day_boundary() {
        // Small drift at the 1-day boundary must stay at --min-release-age=1
        // instead of falling through to --before.
        let before_date: Timestamp = "2024-01-01T00:00:00Z".parse().unwrap();
        let args = NPMBackend::build_npm_release_age_args(before_date, 86400 + 5, true);
        assert_eq!(args, vec![OsString::from("--min-release-age=1")]);
    }

    #[test]
    fn test_build_bun_release_age_args() {
        let args = NPMBackend::build_bun_release_age_args(1);
        assert_eq!(
            args,
            vec![OsString::from("--minimum-release-age"), OsString::from("1")]
        );
    }

    #[test]
    fn test_build_pnpm_release_age_args_rounds_up_to_minutes() {
        let args = NPMBackend::build_pnpm_release_age_args(1);
        assert_eq!(args, vec![OsString::from("--config.minimum-release-age=1")]);
    }

    #[test]
    fn test_pnpm_global_dir_transport_version_boundary() {
        assert!(!NPMBackend::pnpm_uses_global_dir_env(Some("11.25.0")));
        assert!(NPMBackend::pnpm_uses_global_dir_env(Some("12.0.0-rc.1")));
        assert!(NPMBackend::pnpm_uses_global_dir_env(Some("12.0.0")));
        assert!(!NPMBackend::pnpm_uses_global_dir_env(None));
    }

    #[test]
    fn test_build_aube_minimum_release_age_rounds_up_to_minutes() {
        assert_eq!(NPMBackend::build_aube_minimum_release_age(1), 1);
        assert_eq!(NPMBackend::build_aube_minimum_release_age(60), 1);
        assert_eq!(NPMBackend::build_aube_minimum_release_age(61), 2);
    }

    #[test]
    fn test_aube_prompt_messages_preserve_security_context() {
        assert_eq!(
            aube_prompt_message(&aube::embed::InstallPrompt::LowDownloadPackage {
                package: "tiny".to_string(),
                weekly_downloads: 12,
                threshold: 1000,
            }),
            "tiny looks suspicious: 12 downloads last week (threshold: 1000). Continue adding tiny?"
        );
        assert_eq!(
            aube_prompt_message(&aube::embed::InstallPrompt::SimilarPackageName {
                package: "loadsh".to_string(),
                suggested_package: "lodash".to_string(),
                popularity_rank: 42,
                edit_distance: 2,
            }),
            "loadsh resembles lodash (top-100,000 rank #42, edit distance 2). Continue adding loadsh?"
        );
        assert_eq!(
            aube_prompt_message(&aube::embed::InstallPrompt::NewPackageName {
                package: "new-package".to_string(),
                created_at: "2026-07-28T00:00:00Z".to_string(),
                minimum_age_minutes: 43_200,
            }),
            "new-package is newly registered (first published 2026-07-28T00:00:00Z; minimum age: 43200 minutes). Continue adding new-package?"
        );
    }

    #[tokio::test]
    async fn test_aube_prompt_handler_auto_confirms_yes_install_option() {
        use aube::embed::InstallPromptDecisionHandler;

        let decision = AubePromptHandler { yes: true }
            .decide(aube::embed::InstallPrompt::LowDownloadPackage {
                package: "tiny".to_string(),
                weekly_downloads: 12,
                threshold: 1000,
            })
            .await
            .unwrap();

        assert_eq!(decision, aube::embed::InstallPromptDecision::Accept);
    }

    #[test]
    fn test_build_aube_install_error_message_trust_downgrade() {
        use miette::Diagnostic;
        use thiserror::Error;

        #[derive(Debug, Error)]
        #[error(
            "trust downgrade for @octokit/endpoint@9.0.6 (trustPolicy=no-downgrade): earlier published version 10.1.0 had provenance attestation but this version has no trust evidence"
        )]
        struct Cause;

        #[derive(Debug, Error, Diagnostic)]
        #[error("failed to resolve dependencies")]
        #[diagnostic(code(ERR_AUBE_TRUST_DOWNGRADE))]
        struct TopErr {
            #[source]
            source: Cause,
        }

        let report = miette::Report::new(TopErr { source: Cause });
        let msg = build_aube_install_error_message(&report, "npm:danger");
        // Outermost message is preserved and the real cause is surfaced.
        assert!(msg.contains("aube install failed: failed to resolve dependencies"));
        assert!(msg.contains("caused by: trust downgrade for @octokit/endpoint@9.0.6"));
        // mise-native remediation replaces aube's .npmrc-oriented help.
        assert!(msg.contains("not an ordinary version-resolution error"));
        assert!(msg.contains("stronger trust evidence than the selected release"));
        assert!(msg.contains("nothing appears tampered with"));
        assert!(msg.contains("report inconsistent evidence to the relevant upstream owner"));
        assert!(msg.contains("belongs with that registry operator"));
        assert!(msg.contains("narrowest affected `<package>@<version>`"));
        assert!(msg.contains("trust_policy_excludes"));
        assert!(msg.contains("\"npm:danger\""));
        assert!(msg.contains("npm.shell_out=true"));
        assert!(msg.contains("https://aube.jdx.dev/security#trust-policy"));
    }

    #[test]
    fn test_build_aube_install_error_message_points_at_allow_exotic_deps() {
        use miette::Diagnostic;
        use thiserror::Error;

        // The shape a blocked non-registry subdep actually reaches mise in: a
        // plain registry error nested under the resolver's summary, with
        // aube's own `.npmrc` / `settings.toml` help attached.
        #[derive(Debug, Error, Diagnostic)]
        #[error(
            "registry error for xlsx: uses exotic specifier \"https://cdn.sheetjs.com/xlsx-0.20.3/xlsx-0.20.3.tgz\" which is blocked by blockExoticSubdeps (declared by @gmickel/gno)"
        )]
        #[diagnostic(help("set blockExoticSubdeps=false in .npmrc / settings.toml"))]
        struct Cause;

        #[derive(Debug, Error, Diagnostic)]
        #[error("failed to resolve dependencies")]
        struct TopErr {
            #[source]
            source: Cause,
        }

        let report = miette::Report::new(TopErr { source: Cause });
        let msg = build_aube_install_error_message(&report, "npm:@gmickel/gno");
        assert!(msg.contains("caused by: registry error for xlsx"));
        // Steers to the scoped list, not the whole-graph switch.
        assert!(msg.contains("allow_exotic_deps = [\"<package>\"]"));
        assert!(msg.contains("\"npm:@gmickel/gno\""));
        // aube's help names the config files mise generates and overwrites, so
        // it must not be the remedy the user is told to follow.
        assert!(!msg.contains("help: set blockExoticSubdeps=false"));
    }

    #[test]
    fn test_build_aube_install_error_message_other_error_keeps_aube_help() {
        use miette::Diagnostic;
        use thiserror::Error;

        #[derive(Debug, Error, Diagnostic)]
        #[error("something else failed")]
        #[diagnostic(code(ERR_AUBE_OTHER), help("try again later"))]
        struct OtherErr;

        let report = miette::Report::new(OtherErr);
        let msg = build_aube_install_error_message(&report, "npm:foo");
        assert!(msg.contains("aube install failed: something else failed"));
        assert!(msg.contains("help: try again later"));
        assert!(!msg.contains("trust_policy_excludes"));
    }

    #[test]
    fn test_build_aube_install_error_message_uses_mise_prompt_gate_remedy() {
        use miette::Diagnostic;
        use thiserror::Error;

        #[derive(Debug, Error, Diagnostic)]
        #[error("refusing to add @n8n/cli: only 569 weekly downloads (threshold: 1000)")]
        #[diagnostic(
            code(ERR_AUBE_LOW_DOWNLOAD_PACKAGE),
            help("pass --allow-low-downloads to bypass")
        )]
        struct LowDownloads;

        let report = miette::Report::new(LowDownloads);
        let msg = build_aube_install_error_message(&report, "npm:@n8n/cli");

        assert!(msg.contains("569 weekly downloads"));
        assert!(msg.contains("allow_low_downloads = true"));
        assert!(msg.contains("`npm:@n8n/cli`"));
        assert!(!msg.contains("--allow-low-downloads"));
        assert!(!msg.contains("mise add"));
    }

    fn assert_npm_view_versions_time(data: &serde_json::Value) {
        let versions = npm_view_versions_time(data).unwrap();
        assert_eq!(versions.len(), 2);

        assert_eq!(versions[0].version, "1.0.0");
        assert_eq!(
            versions[0].created_at,
            Some("2026-01-02T03:04:05.000Z".into())
        );
        assert_eq!(versions[0].prerelease, Some(false));

        assert_eq!(versions[1].version, "1.1.0-beta.1");
        assert_eq!(
            versions[1].created_at,
            Some("2026-01-03T03:04:05.000Z".into())
        );
        assert_eq!(versions[1].prerelease, Some(true));
    }

    #[test]
    fn test_npm_view_versions_time_accepts_legacy_object() {
        let data = serde_json::json!({
            "versions": ["1.0.0", "1.1.0-beta.1"],
            "time": {
                "1.0.0": "2026-01-02T03:04:05.000Z",
                "1.1.0-beta.1": "2026-01-03T03:04:05.000Z"
            }
        });

        assert_npm_view_versions_time(&data);
    }

    #[test]
    fn test_npm_view_versions_time_accepts_npm12_array() {
        let data = serde_json::json!([{
            "versions": ["1.0.0", "1.1.0-beta.1"],
            "time": {
                "1.0.0": "2026-01-02T03:04:05.000Z",
                "1.1.0-beta.1": "2026-01-03T03:04:05.000Z"
            }
        }]);

        assert_npm_view_versions_time(&data);
    }

    #[test]
    fn test_npm_view_versions_time_accepts_missing_time() {
        let data = serde_json::json!({
            "versions": ["1.0.0", "1.1.0"]
        });

        let versions = npm_view_versions_time(&data).unwrap();
        assert_eq!(versions.len(), 2);
        assert_eq!(versions[0].version, "1.0.0");
        assert_eq!(versions[0].created_at, None);
        assert_eq!(versions[1].version, "1.1.0");
        assert_eq!(versions[1].created_at, None);
    }

    #[test]
    fn test_npm_view_versions_time_accepts_non_object_time() {
        let data = serde_json::json!({
            "versions": ["1.0.0"],
            "time": "2026-01-02T03:04:05.000Z"
        });

        let versions = npm_view_versions_time(&data).unwrap();
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0].version, "1.0.0");
        assert_eq!(versions[0].created_at, None);
    }

    #[test]
    fn test_npm_view_versions_time_rejects_missing_versions() {
        let data = serde_json::json!({
            "time": {}
        });

        let error = npm_view_versions_time(&data).unwrap_err().to_string();
        assert_eq!(error, "invalid versions");
    }

    #[test]
    fn test_npm_view_versions_time_rejects_non_array_versions() {
        let data = serde_json::json!({
            "versions": "1.0.0",
            "time": {}
        });

        let error = npm_view_versions_time(&data).unwrap_err().to_string();
        assert_eq!(error, "invalid versions");
    }

    #[test]
    fn test_npm_view_versions_time_rejects_empty_npm12_array() {
        let data = serde_json::json!([]);

        let error = npm_view_versions_time(&data).unwrap_err().to_string();
        assert_eq!(
            error,
            "expected npm view --json to return one result, got 0"
        );
    }

    #[test]
    fn test_npm_view_versions_time_rejects_multiple_results() {
        let data = serde_json::json!([
            {
                "versions": ["1.0.0"],
                "time": {}
            },
            {
                "versions": ["2.0.0"],
                "time": {}
            }
        ]);

        let error = npm_view_versions_time(&data).unwrap_err().to_string();
        assert_eq!(
            error,
            "expected npm view --json to return one result, got 2"
        );
    }

    #[test]
    fn test_npm_view_deprecated_versions_extracts_versions() {
        let output = "\
aws-cdk@1.0.0 version = '1.0.0'
aws-cdk@1.0.0 deprecated = 'use 1.2.0'
aws-cdk@2.0.0 version = '2.0.0'
aws-cdk@2.0.0 deprecated = 'published accidentally'
";
        assert_eq!(
            npm_view_deprecated_versions("aws-cdk", output),
            HashSet::from(["1.0.0".into(), "2.0.0".into()])
        );
    }

    #[test]
    fn test_npm_view_deprecated_versions_handles_scoped_packages_and_multiline_messages() {
        let output = "\
@scope/pkg@1.0.0 version = '1.0.0'
@scope/pkg@1.0.0 deprecated = 'first line\n' +
  'second line'
@scope/pkg@2.0.0 version = '2.0.0'
@scope/pkg@2.0.0 deprecated = 'use a newer version'
";
        assert_eq!(
            npm_view_deprecated_versions("@scope/pkg", output),
            HashSet::from(["1.0.0".into(), "2.0.0".into()])
        );
    }

    #[test]
    fn test_npm_view_deprecated_versions_accepts_empty_output() {
        assert!(npm_view_deprecated_versions("prettier", "").is_empty());
    }

    #[test]
    fn test_npm_view_deprecated_versions_preserves_a_single_deprecated_release() {
        let output = "\
pkg@1.0.0 '1.0.0'
pkg@1.1.0 version = '1.1.0'
pkg@1.1.0 deprecated = 'published accidentally'
pkg@1.2.0 '1.2.0'
";

        assert_eq!(
            npm_view_deprecated_versions("pkg", output),
            HashSet::from(["1.1.0".into()])
        );
    }

    #[test]
    fn test_npm_deprecated_query_and_filter_include_prereleases() {
        let versions = [
            ("1.0.0", false),
            ("2.0.0-beta.1", true),
            ("2.0.0-rc.1", true),
            ("3.1.4-dev.1", true),
        ]
        .map(|(version, prerelease)| VersionInfo {
            version: version.into(),
            prerelease: Some(prerelease),
            ..Default::default()
        });

        assert_eq!(
            npm_deprecated_query("pkg", &versions),
            Some("pkg@>=0.0.0-0 || >=2.0.0-0 <2.0.0 || >=3.1.4-0 <3.1.4".into())
        );

        let deprecated_versions = npm_view_deprecated_versions(
            "pkg",
            "pkg@2.0.0-beta.1 deprecated = 'published accidentally'\n",
        );
        let filtered = filter_deprecated_versions(versions.into(), &deprecated_versions);

        assert_eq!(
            filtered
                .iter()
                .map(|version| version.version.as_str())
                .collect::<Vec<_>>(),
            ["1.0.0", "2.0.0-rc.1", "3.1.4-dev.1"]
        );
    }

    #[test]
    fn test_npm_deprecated_query_skips_empty_version_history() {
        assert_eq!(npm_deprecated_query("pkg", &[]), None);
    }

    #[test]
    fn test_npm_view_latest_dist_tag_accepts_legacy_object() {
        let data = serde_json::json!({
            "latest": "1.0.0"
        });

        assert_eq!(
            npm_view_latest_dist_tag(&data).unwrap(),
            Some("1.0.0".into())
        );
    }

    #[test]
    fn test_npm_view_latest_dist_tag_accepts_npm12_array() {
        let data = serde_json::json!([{
            "latest": "1.0.0"
        }]);

        assert_eq!(
            npm_view_latest_dist_tag(&data).unwrap(),
            Some("1.0.0".into())
        );
    }

    #[test]
    fn test_npm_view_latest_dist_tag_accepts_nested_dist_tags() {
        let data = serde_json::json!([{
            "versions": ["1.0.0"],
            "dist-tags": { "latest": "1.0.0" }
        }]);

        assert_eq!(
            npm_view_latest_dist_tag(&data).unwrap(),
            Some("1.0.0".into())
        );
    }

    #[test]
    fn test_filter_deprecated_versions_excludes_individual_releases() {
        let versions = ["1.0.0", "1.1.0", "2.0.0"]
            .map(|version| VersionInfo {
                version: version.into(),
                ..Default::default()
            })
            .into();
        let deprecated_versions = HashSet::from(["1.1.0".into(), "2.0.0".into()]);

        let filtered = filter_deprecated_versions(versions, &deprecated_versions);

        assert_eq!(
            filtered
                .iter()
                .map(|version| version.version.as_str())
                .collect::<Vec<_>>(),
            ["1.0.0"]
        );
    }

    #[test]
    fn test_filter_deprecated_versions_retains_package_level_deprecation() {
        let versions = ["1.0.0", "1.1.0"]
            .map(|version| VersionInfo {
                version: version.into(),
                ..Default::default()
            })
            .into();
        let deprecated_versions = HashSet::from(["1.0.0".into(), "1.1.0".into()]);

        let filtered = filter_deprecated_versions(versions, &deprecated_versions);

        assert_eq!(
            filtered
                .iter()
                .map(|version| version.version.as_str())
                .collect::<Vec<_>>(),
            ["1.0.0", "1.1.0"]
        );
    }

    #[test]
    fn test_filter_deprecated_latest_dist_tag_rejects_selective_deprecation() {
        let versions = ["1.0.0", "2.0.0"].map(|version| VersionInfo {
            version: version.into(),
            ..Default::default()
        });
        let deprecated_versions = HashSet::from(["2.0.0".into()]);

        assert_eq!(
            filter_deprecated_latest_dist_tag(
                Some("2.0.0".into()),
                &versions,
                &deprecated_versions
            ),
            None
        );
    }

    #[test]
    fn test_filter_deprecated_latest_dist_tag_preserves_missing_target() {
        let versions = [VersionInfo {
            version: "1.0.0".into(),
            ..Default::default()
        }];
        let deprecated_versions = HashSet::from(["2.0.0".into()]);

        assert_eq!(
            filter_deprecated_latest_dist_tag(
                Some("2.0.0".into()),
                &versions,
                &deprecated_versions
            ),
            Some("2.0.0".into())
        );
    }

    #[test]
    fn test_npm_view_latest_dist_tag_returns_none_for_missing_tag() {
        let data = serde_json::json!({
            "beta": "2.0.0"
        });

        assert_eq!(npm_view_latest_dist_tag(&data).unwrap(), None);
    }

    #[test]
    fn test_npm_view_latest_dist_tag_rejects_empty_npm12_array() {
        let data = serde_json::json!([]);

        let error = npm_view_latest_dist_tag(&data).unwrap_err().to_string();
        assert_eq!(
            error,
            "expected npm view --json to return one result, got 0"
        );
    }

    #[test]
    fn test_npm_view_latest_dist_tag_rejects_multiple_results() {
        let data = serde_json::json!([
            {
                "latest": "1.0.0"
            },
            {
                "latest": "2.0.0"
            }
        ]);

        let error = npm_view_latest_dist_tag(&data).unwrap_err().to_string();
        assert_eq!(
            error,
            "expected npm view --json to return one result, got 2"
        );
    }

    #[test]
    fn test_bin_paths_uses_node_modules_bin_for_embedded_aube() {
        // The embedded aube links the tool's executables into
        // node_modules/.bin and creates no bin/.
        let tmp = tempfile::tempdir().unwrap();
        let install_path = tmp.path().join("npm-cowsay").join("1.6.0");
        std::fs::create_dir_all(install_path.join("node_modules").join(".bin")).unwrap();
        std::fs::write(install_path.join("aube-lock.yaml"), "").unwrap();

        assert_eq!(
            NPMBackend::bin_paths_for_install_path(&install_path),
            vec![install_path.join("node_modules").join(".bin")]
        );
    }

    #[test]
    fn test_bin_paths_skip_dependency_bins_of_bun_installs() {
        // bun leaves every dependency's executables in node_modules/.bin and
        // the package's own in bin/; only bin/ may be exposed.
        let tmp = tempfile::tempdir().unwrap();
        let install_path = tmp.path().join("npm-argon2").join("0.44.0");
        std::fs::create_dir_all(install_path.join("node_modules").join(".bin")).unwrap();
        std::fs::create_dir_all(install_path.join("bin")).unwrap();
        std::fs::write(bun_install_marker(&install_path), "").unwrap();

        assert_eq!(
            NPMBackend::bin_paths_for_install_path(&install_path),
            vec![install_path.join("bin")]
        );
    }

    #[test]
    fn test_bin_paths_skip_dependency_bins_of_bun_installs_without_lockfile() {
        // `bun_args = "--no-save"` leaves no bun.lock; mise's marker remains.
        let tmp = tempfile::tempdir().unwrap();
        let install_path = tmp.path().join("npm-argon2").join("0.44.0");
        std::fs::create_dir_all(install_path.join("node_modules").join(".bin")).unwrap();
        std::fs::create_dir_all(install_path.join("bin")).unwrap();
        std::fs::write(bun_install_marker(&install_path), "").unwrap();

        assert_eq!(
            NPMBackend::bin_paths_for_install_path(&install_path),
            vec![install_path.join("bin")]
        );
    }

    #[test]
    fn test_bin_paths_keep_both_dirs_of_linked_bun_projects() {
        // A project registered with `mise link` may have its own bun.lock; it
        // lies outside mise's installs, so it isn't taken for a bun global
        // install.
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("my-cli");
        std::fs::create_dir_all(project.join("node_modules").join(".bin")).unwrap();
        std::fs::create_dir_all(project.join("bin")).unwrap();
        std::fs::write(project.join("bun.lock"), "").unwrap();

        assert_eq!(
            NPMBackend::bin_paths_for_install_path(&project),
            vec![
                project.join("node_modules").join(".bin"),
                project.join("bin")
            ]
        );
    }

    #[test]
    fn test_bin_paths_keep_both_dirs_of_other_installs() {
        // An install registered with `mise link` may keep the package's own
        // executables in node_modules/.bin next to a bin/ directory.
        let tmp = tempfile::tempdir().unwrap();
        let install_path = tmp.path().join("npm-cowsay").join("1.6.0");
        std::fs::create_dir_all(install_path.join("node_modules").join(".bin")).unwrap();
        std::fs::create_dir_all(install_path.join("bin")).unwrap();

        assert_eq!(
            NPMBackend::bin_paths_for_install_path(&install_path),
            vec![
                install_path.join("node_modules").join(".bin"),
                install_path.join("bin"),
            ]
        );
    }

    #[test]
    fn test_bin_paths_skip_dependency_bins_for_bun_install_without_bin_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let install_path = tmp.path().join("npm-argon2").join("0.44.0");
        std::fs::create_dir_all(install_path.join("node_modules").join(".bin")).unwrap();
        std::fs::write(bun_install_marker(&install_path), "").unwrap();

        assert!(NPMBackend::bin_paths_for_install_path(&install_path).is_empty());
        assert!(!NPMBackend::install_has_executables(&install_path));
    }

    #[test]
    fn test_bin_paths_uses_bin_dir_for_non_aube_installs() {
        let tmp = tempfile::tempdir().unwrap();
        let install_path = tmp.path().join("npm-cowsay").join("1.6.0");
        std::fs::create_dir_all(install_path.join("bin")).unwrap();

        assert_eq!(
            NPMBackend::bin_paths_for_install_path(&install_path),
            vec![install_path.join("bin")]
        );
    }

    #[test]
    fn test_bin_paths_falls_back_to_install_path() {
        let tmp = tempfile::tempdir().unwrap();
        let install_path = tmp.path().join("npm-cowsay").join("1.6.0");

        assert_eq!(
            NPMBackend::bin_paths_for_install_path(&install_path),
            vec![install_path]
        );
    }

    #[test]
    fn test_effective_npm_ignore_scripts_defaults_to_true() {
        assert!(NPMBackend::effective_npm_ignore_scripts(true, &None));
        assert!(!NPMBackend::effective_npm_ignore_scripts(false, &None));
    }

    #[test]
    fn test_effective_npm_ignore_scripts_honors_later_false_arg() {
        assert!(!NPMBackend::effective_npm_ignore_scripts(
            true,
            &Some(vec!["--ignore-scripts=false".into()])
        ));
        assert!(!NPMBackend::effective_npm_ignore_scripts(
            true,
            &Some(vec!["--ignore-scripts=0".into()])
        ));
        assert!(!NPMBackend::effective_npm_ignore_scripts(
            true,
            &Some(vec!["--ignore-scripts".into(), "false".into()])
        ));
        assert!(!NPMBackend::effective_npm_ignore_scripts(
            true,
            &Some(vec!["--ignore-scripts".into(), "0".into()])
        ));
        assert!(!NPMBackend::effective_npm_ignore_scripts(
            true,
            &Some(vec!["--no-ignore-scripts".into()])
        ));
    }

    #[test]
    fn test_effective_npm_ignore_scripts_later_arg_wins() {
        assert!(NPMBackend::effective_npm_ignore_scripts(
            false,
            &Some(vec![
                "--ignore-scripts=false".into(),
                "--ignore-scripts=true".into()
            ])
        ));
        assert!(NPMBackend::effective_npm_ignore_scripts(
            false,
            &Some(vec![
                "--ignore-scripts".into(),
                "false".into(),
                "--ignore-scripts".into(),
                "1".into()
            ])
        ));
    }

    #[test]
    fn test_lifecycle_scripts_from_package_json_finds_install_hooks() {
        let tmp = tempfile::tempdir().unwrap();
        let package_json_path = tmp.path().join("package.json");
        std::fs::write(
            &package_json_path,
            r#"{
                "scripts": {
                    "test": "node test.js",
                    "preinstall": "node preinstall.js",
                    "prepare": "node prepare.js",
                    "postinstall": "node postinstall.js"
                }
            }"#,
        )
        .unwrap();

        assert_eq!(
            NPMBackend::lifecycle_scripts_from_package_json(&package_json_path),
            vec!["preinstall", "postinstall"]
        );
    }

    #[test]
    fn test_release_age_package_manager_requirements() {
        assert_eq!(
            NPMBackend::release_age_package_manager_requirement(NpmPackageManager::Auto),
            None
        );
        assert_eq!(
            NPMBackend::release_age_package_manager_requirement(NpmPackageManager::Aube),
            None
        );
        assert_eq!(
            NPMBackend::release_age_package_manager_requirement(NpmPackageManager::AubeCli),
            None
        );
        assert_eq!(
            NPMBackend::release_age_package_manager_requirement(NpmPackageManager::Npm),
            None
        );
        assert_eq!(
            NPMBackend::release_age_package_manager_requirement(NpmPackageManager::Bun),
            Some(("bun", BUN_MIN_RELEASE_AGE_VERSION, "--minimum-release-age"))
        );
        assert_eq!(
            NPMBackend::release_age_package_manager_requirement(NpmPackageManager::Pnpm),
            Some((
                "pnpm",
                PNPM_MIN_RELEASE_AGE_VERSION,
                "--config.minimum-release-age"
            ))
        );
    }

    #[test]
    fn test_npm_min_release_age_version_requirement() {
        assert_eq!(NPM_MIN_RELEASE_AGE_VERSION, "11.10.0");
        assert_eq!(
            crate::semver::semver_is_at_least("11.10.0", NPM_MIN_RELEASE_AGE_VERSION),
            Some(true)
        );
        assert_eq!(
            crate::semver::semver_is_at_least("11.9.9", NPM_MIN_RELEASE_AGE_VERSION),
            Some(false)
        );
    }

    #[test]
    fn test_npm_allow_scripts_version_requirement() {
        assert_eq!(NPM_ALLOW_SCRIPTS_VERSION, "11.16.0");
        assert_eq!(
            crate::semver::semver_is_at_least("11.16.0", NPM_ALLOW_SCRIPTS_VERSION),
            Some(true)
        );
        assert_eq!(
            crate::semver::semver_is_at_least("11.15.9", NPM_ALLOW_SCRIPTS_VERSION),
            Some(false)
        );
    }

    #[test]
    fn test_install_identity_options_follow_the_package_manager() {
        use crate::backend::static_helpers::test_identity_options;
        use crate::config::settings::SettingsPartial;
        use confique::Layer;

        let _settings = crate::test::SettingsGuard::lock();
        let backend = create_npm_backend("react-devtools");
        let identity = |configure: &dyn Fn(&mut SettingsPartial)| {
            let mut partial = SettingsPartial::empty();
            configure(&mut partial);
            Settings::reset(Some(partial));
            test_identity_options(&backend, "1.0.0", &[])
        };

        // The embedded aube is the default, however it is spelled.
        let default = identity(&|_| {});
        assert!(default.is_empty(), "{default:?}");
        assert_eq!(
            identity(&|s| s.npm.package_manager = Some(NpmPackageManager::Aube)),
            default
        );

        // `shell_out` moves the default package manager to the npm CLI, which an
        // explicit `npm` does as well.
        let npm = identity(&|s| s.npm.shell_out = Some(true));
        assert_eq!(
            npm.get(NPM_PACKAGE_MANAGER_IDENTITY_KEY)
                .map(String::as_str),
            Some("npm")
        );
        assert_eq!(
            identity(&|s| s.npm.package_manager = Some(NpmPackageManager::Npm)),
            npm
        );

        let bun = identity(&|s| s.npm.package_manager = Some(NpmPackageManager::Bun));
        assert_eq!(
            bun.get(NPM_PACKAGE_MANAGER_IDENTITY_KEY)
                .map(String::as_str),
            Some("bun")
        );
        let aube_cli = identity(&|s| s.npm.package_manager = Some(NpmPackageManager::AubeCli));
        assert_eq!(
            aube_cli
                .get(NPM_PACKAGE_MANAGER_IDENTITY_KEY)
                .map(String::as_str),
            Some("aube_cli")
        );
        assert_ne!(bun, npm);
        assert_ne!(aube_cli, default);
        Settings::reset(None);
    }

    #[test]
    fn test_resolve_lockfile_options_includes_install_args_only() {
        let backend = create_npm_backend("react-devtools");
        let mut options = ToolVersionOptions::default();
        options.opts.insert(
            "npm_args".to_string(),
            toml::Value::String("--ignore-scripts=false".into()),
        );
        options.opts.insert(
            "bun_args".to_string(),
            toml::Value::String("--allow-same-version".into()),
        );
        options.opts.insert(
            "aube_args".to_string(),
            toml::Value::String("--loglevel=warn".into()),
        );
        options.opts.insert(
            "allow_builds".to_string(),
            toml::Value::Array(vec![
                toml::Value::String("sharp".into()),
                toml::Value::String("esbuild".into()),
                toml::Value::String("sharp".into()),
            ]),
        );
        options.opts.insert(
            "trust_policy_excludes".to_string(),
            toml::Value::Array(vec![
                toml::Value::String("undici@^5".into()),
                toml::Value::String("undici".into()),
                toml::Value::String("undici".into()),
            ]),
        );
        options.install_env.insert(
            "NPM_CONFIG_REGISTRY".to_string(),
            crate::config::env_directive::EnvValue::from("https://registry.example.com"),
        );

        let request = ToolRequest::new_with_options(
            backend.ba().clone(),
            "latest",
            options,
            ToolSource::Unknown,
        )
        .unwrap();
        let resolved = backend
            .resolve_lockfile_options(&request, &PlatformTarget::from_current())
            .unwrap();
        assert_eq!(
            resolved.get("npm_args"),
            Some(&"--ignore-scripts=false".to_string())
        );
        assert_eq!(
            resolved.get("bun_args"),
            Some(&"--allow-same-version".to_string())
        );
        assert_eq!(
            resolved.get("aube_args"),
            Some(&"--loglevel=warn".to_string())
        );
        assert_eq!(
            resolved.get("allow_builds"),
            Some(&"[\"esbuild\", \"sharp\"]".to_string())
        );
        assert_eq!(
            resolved.get("trust_policy_excludes"),
            Some(&"[\"undici\", \"undici@^5\"]".to_string())
        );
        assert!(!resolved.contains_key("install_env.NPM_CONFIG_REGISTRY"));
    }

    #[test]
    fn test_trust_policy_excludes_accepts_string_or_array() {
        let mut string_options = ToolVersionOptions::default();
        string_options.opts.insert(
            "trust_policy_excludes".to_string(),
            toml::Value::String("undici".into()),
        );
        assert_eq!(
            NpmOptions::new(&string_options)
                .trust_policy_excludes()
                .unwrap(),
            vec!["undici"]
        );

        let mut array_options = ToolVersionOptions::default();
        array_options.opts.insert(
            "trust_policy_excludes".to_string(),
            toml::Value::Array(vec![
                toml::Value::String("undici@^5".into()),
                toml::Value::String("undici".into()),
                toml::Value::String("undici".into()),
            ]),
        );
        assert_eq!(
            NpmOptions::new(&array_options)
                .trust_policy_excludes()
                .unwrap(),
            vec!["undici", "undici@^5"]
        );
    }

    #[test]
    fn test_write_aube_embed_project_emits_aube_config_and_manifest() {
        let backend = create_npm_backend("vercel");
        let tmp = tempfile::tempdir().unwrap();
        let install_path = tmp.path().join("npm-vercel").join("54.20.1");
        crate::file::create_dir_all(&install_path).unwrap();
        let mut raw_options = ToolVersionOptions::default();
        raw_options.opts.insert(
            "trust_policy_excludes".to_string(),
            toml::Value::Array(vec![
                toml::Value::String("undici@^5".into()),
                toml::Value::String("undici".into()),
            ]),
        );
        raw_options.opts.insert(
            "allow_builds".to_string(),
            toml::Value::Array(vec![toml::Value::String("esbuild".into())]),
        );
        let options = NpmOptions::new(&raw_options);
        let allow_builds = options.allow_builds().unwrap();

        backend
            .write_aube_embed_project(&install_path, None, None, &options, &allow_builds, false)
            .unwrap();

        let config: toml::Table = toml::from_str(
            &std::fs::read_to_string(install_path.join(".config/aube/config.toml")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            config["trustPolicyExclude"],
            toml::Value::Array(vec![
                toml::Value::String("undici".to_string()),
                toml::Value::String("undici@^5".to_string()),
            ])
        );
        assert_eq!(
            config["defaultLockfile"],
            toml::Value::String("aube-lock.yaml".to_string())
        );
        assert!(!install_path.join(".npmrc").exists());
        // The build-script allowlist goes in package.json's aube namespace.
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(install_path.join("package.json")).unwrap())
                .unwrap();
        assert_eq!(
            manifest["aube"]["allowBuilds"],
            serde_json::json!({ "esbuild": true })
        );
        // Approved builds must run even if the user's .npmrc ignores scripts.
        assert_eq!(config["ignoreScripts"], toml::Value::Boolean(false));
        // A package list approves exactly those packages, not aube's defaults.
        assert_eq!(
            config["useDefaultTrustedDependencies"],
            toml::Value::Boolean(false)
        );
        assert_eq!(
            std::fs::read_to_string(install_path.join("aube-workspace.yaml")).unwrap(),
            "packages:\n  - .\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn linked_aube_trees_are_rechecked_after_being_found_healthy() {
        let tmp = tempfile::tempdir().unwrap();
        let virtual_store = tmp.path().join("node_modules/.mise");
        let target = tmp.path().join("shared-store/pkg@1.0.0");
        std::fs::create_dir_all(&virtual_store).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        std::os::unix::fs::symlink(&target, virtual_store.join("pkg@1.0.0")).unwrap();

        assert_eq!(aube_install_tree_health(tmp.path()), AubeTreeHealth::Linked);
        assert!(aube_install_tree_is_healthy_cached(tmp.path()));
        std::fs::remove_dir_all(target).unwrap();
        assert!(!aube_install_tree_is_healthy_cached(tmp.path()));
    }

    #[cfg(unix)]
    #[test]
    fn forgetting_a_cached_aube_tree_checks_it_again() {
        let tmp = tempfile::tempdir().unwrap();
        let virtual_store = tmp.path().join("node_modules/.mise");
        std::fs::create_dir_all(virtual_store.join("pkg@1.0.0/node_modules/pkg")).unwrap();
        assert!(aube_install_tree_is_healthy_cached(tmp.path()));

        // A reinstall replaces the prefix with a tree that links to a missing store.
        forget_aube_install_health(tmp.path());
        std::fs::remove_dir_all(virtual_store.join("pkg@1.0.0")).unwrap();
        std::os::unix::fs::symlink(
            tmp.path().join("missing-store/pkg@1.0.0"),
            virtual_store.join("pkg@1.0.0"),
        )
        .unwrap();
        assert!(!aube_install_tree_is_healthy_cached(tmp.path()));
    }

    #[test]
    fn virtual_store_entry_without_dependency_links_is_detected() {
        let tmp = tempfile::tempdir().unwrap();
        let modules = tmp.path().join("pkg@1.0.0/node_modules");
        std::fs::create_dir_all(modules.join("@scope/pkg")).unwrap();
        std::fs::write(
            modules.join("@scope/pkg/package.json"),
            r#"{"dependencies":{"dep":"1","opt":"1"},"optionalDependencies":{"opt":"1"}}"#,
        )
        .unwrap();
        let entry = tmp.path().join("pkg@1.0.0");
        assert!(!virtual_store_entry_links_dependencies(&entry));
        std::fs::create_dir_all(modules.join("dep")).unwrap();
        assert!(!virtual_store_entry_links_dependencies(&entry));
        std::fs::write(modules.join("dep/package.json"), "{}").unwrap();
        assert!(virtual_store_entry_links_dependencies(&entry));

        let empty = tmp.path().join("empty@1.0.0");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(!virtual_store_entry_links_dependencies(&empty));
        let hoisted = tmp.path().join("node_modules");
        std::fs::create_dir_all(&hoisted).unwrap();
        assert!(virtual_store_entry_links_dependencies(&hoisted));
    }

    #[cfg(windows)]
    #[test]
    fn lost_dependency_junction_makes_aube_tree_broken() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("node_modules/.mise");
        let pkg = store.join("pkg@1.0.0/node_modules");
        let dep = store.join("dep@1.0.0/node_modules/dep");
        std::fs::create_dir_all(pkg.join("pkg")).unwrap();
        std::fs::create_dir_all(&dep).unwrap();
        std::fs::write(dep.join("package.json"), "{}").unwrap();
        std::fs::write(
            pkg.join("pkg/package.json"),
            r#"{"dependencies":{"dep":"1"}}"#,
        )
        .unwrap();
        junction::create(&dep, pkg.join("dep")).unwrap();
        assert_ne!(aube_install_tree_health(tmp.path()), AubeTreeHealth::Broken);

        // A tar round trip drops the junction.
        std::fs::remove_dir(pkg.join("dep")).unwrap();
        assert_eq!(aube_install_tree_health(tmp.path()), AubeTreeHealth::Broken);
    }

    /// A tar restore with native symlinks recreates a directory link as a file
    /// symlink. Win32 opens through it, but node cannot resolve the package.
    #[cfg(windows)]
    #[test]
    fn dependency_file_symlink_makes_aube_tree_broken() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("node_modules/.mise");
        let pkg = store.join("pkg@1.0.0/node_modules");
        let dep = store.join("dep@1.0.0/node_modules/dep");
        std::fs::create_dir_all(pkg.join("pkg")).unwrap();
        std::fs::create_dir_all(&dep).unwrap();
        std::fs::write(dep.join("package.json"), "{}").unwrap();
        std::fs::write(
            pkg.join("pkg/package.json"),
            r#"{"dependencies":{"dep":"1"}}"#,
        )
        .unwrap();
        // Creating a symlink needs a privilege some runners lack.
        if std::os::windows::fs::symlink_file(&dep, pkg.join("dep")).is_err() {
            return;
        }
        assert_eq!(aube_install_tree_health(tmp.path()), AubeTreeHealth::Broken);
    }

    #[test]
    fn self_contained_aube_trees_are_cached() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(
            tmp.path()
                .join("node_modules/.mise/pkg@1.0.0/node_modules/pkg"),
        )
        .unwrap();

        assert_eq!(
            aube_install_tree_health(tmp.path()),
            AubeTreeHealth::SelfContained
        );
        assert!(aube_install_tree_is_healthy_cached(tmp.path()));
        assert!(
            SELF_CONTAINED_AUBE_INSTALLS
                .lock()
                .unwrap()
                .contains(tmp.path())
        );
    }

    #[test]
    fn aube_health_marker_tracks_virtual_store_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("node_modules/.mise");
        std::fs::create_dir_all(store.join("pkg@1.0.0/node_modules/pkg")).unwrap();

        assert!(!aube_health_marker_matches(tmp.path()));
        write_aube_health_marker(tmp.path());
        assert!(aube_health_marker_matches(tmp.path()));

        // A reinstall adds or removes entries, which moves the store's mtime.
        std::fs::create_dir_all(store.join("other@1.0.0")).unwrap();
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        crate::file::set_times(&store, None, Some(later)).unwrap();
        assert!(!aube_health_marker_matches(tmp.path()));

        write_aube_health_marker(tmp.path());
        assert!(aube_health_marker_matches(tmp.path()));
        forget_aube_install_health(tmp.path());
        assert!(!aube_health_marker_matches(tmp.path()));
    }

    #[test]
    fn aube_install_tree_without_virtual_store_is_healthy() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(aube_install_tree_is_healthy(tmp.path()));
    }

    #[cfg(unix)]
    #[test]
    fn aube_install_tree_rejects_dangling_legacy_entries() {
        for name in [".mise", ".aube"] {
            let tmp = tempfile::tempdir().unwrap();
            let virtual_store = tmp.path().join("node_modules").join(name);
            let target = tmp.path().join("shared-store/pkg@1.0.0");
            std::fs::create_dir_all(&virtual_store).unwrap();
            std::fs::create_dir_all(&target).unwrap();
            std::os::unix::fs::symlink(&target, virtual_store.join("pkg@1.0.0")).unwrap();

            assert!(aube_install_tree_is_healthy(tmp.path()));
            std::fs::remove_dir_all(target).unwrap();
            assert!(!aube_install_tree_is_healthy(tmp.path()));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dangling_aube_tree_is_not_an_installed_npm_version() {
        let tmp = tempfile::tempdir().unwrap();
        let mut ba = BackendArg::new_raw(
            "npm".to_string(),
            Some("pkg".to_string()),
            "pkg".to_string(),
            None,
            BackendResolution::new(true),
        );
        ba.set_installs_path(tmp.path().join("installs/npm-pkg"));
        let backend = NPMBackend::from_arg(ba);
        let request =
            ToolRequest::new(backend.ba().clone(), "1.0.0", ToolSource::Argument).unwrap();
        let tv = ToolVersion::new(request, "1.0.0".to_string());
        let virtual_store = tv.install_path().join("node_modules/.mise");
        std::fs::create_dir_all(&virtual_store).unwrap();
        std::os::unix::fs::symlink(
            tmp.path().join("missing-shared-store/pkg@1.0.0"),
            virtual_store.join("pkg@1.0.0"),
        )
        .unwrap();

        let config = crate::config::Config::get().await.unwrap();
        assert!(!backend.is_version_installed(&config, &tv, true));
    }

    #[test]
    fn test_write_aube_cli_project_targets_mise_install_prefix() {
        let backend = create_npm_backend("vercel");
        let tmp = tempfile::tempdir().unwrap();
        let install_path = tmp.path().join("npm-vercel").join("54.20.1");
        let mut raw_options = ToolVersionOptions::default();
        raw_options.opts.insert(
            "trust_policy_excludes".to_string(),
            toml::Value::String("undici".into()),
        );
        let options = NpmOptions::new(&raw_options);

        backend
            .write_aube_cli_project(&install_path, None, None, &options, true)
            .unwrap();

        let config: toml::Table = toml::from_str(
            &std::fs::read_to_string(install_path.join(".config/aube/config.toml")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            config["globalDir"].as_str(),
            Some(install_path.to_string_lossy().as_ref())
        );
        assert_eq!(
            config["globalBinDir"].as_str(),
            Some(install_path.join("bin").to_string_lossy().as_ref())
        );
        assert_eq!(config["trustPolicyExclude"].as_array().unwrap().len(), 1);
        assert_eq!(
            config["allowedUnpopularPackages"].as_array().unwrap().len(),
            1
        );
        assert!(!install_path.join(".npmrc").exists());
        assert!(install_path.join("bin").is_dir());
        assert!(!install_path.join("package.json").exists());
    }

    #[test]
    fn test_write_aube_embed_project_scopes_allow_low_downloads_to_the_tool() {
        let backend = create_npm_backend("bibtex-tidy");
        let tmp = tempfile::tempdir().unwrap();
        let install_path = tmp.path().join("npm-bibtex-tidy").join("1.14.0");
        crate::file::create_dir_all(&install_path).unwrap();
        let mut raw_options = ToolVersionOptions::default();
        raw_options.opts.insert(
            "allow_low_downloads".to_string(),
            toml::Value::Boolean(true),
        );
        let options = NpmOptions::new(&raw_options);
        let allow_builds = options.allow_builds().unwrap();

        backend
            .write_aube_embed_project(&install_path, None, None, &options, &allow_builds, false)
            .unwrap();

        // Only the requested package is exempt — not a wildcard, so a
        // transitive dependency below the threshold still fails aube's gate.
        let config: toml::Table = toml::from_str(
            &std::fs::read_to_string(install_path.join(".config/aube/config.toml")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            config["allowedUnpopularPackages"],
            toml::Value::Array(vec![toml::Value::String("bibtex-tidy".to_string())])
        );
        assert!(!config.contains_key("lowDownloadThreshold"));
        assert!(!install_path.join(".npmrc").exists());
    }

    #[test]
    fn test_write_aube_embed_project_writes_nothing_when_an_option_is_malformed() {
        let backend = create_npm_backend("bibtex-tidy");
        let tmp = tempfile::tempdir().unwrap();
        let install_path = tmp.path().join("npm-bibtex-tidy").join("1.14.0");
        crate::file::create_dir_all(&install_path).unwrap();
        let mut raw_options = ToolVersionOptions::default();
        raw_options.opts.insert(
            "allow_low_downloads".to_string(),
            toml::Value::Integer(1000),
        );
        let options = NpmOptions::new(&raw_options);
        let allow_builds = options.allow_builds().unwrap();

        assert!(
            backend
                .write_aube_embed_project(&install_path, None, None, &options, &allow_builds, false)
                .is_err()
        );
        // Options are validated up front, so the aborted call leaves no
        // half-written project behind for a later step to trip over.
        assert!(!install_path.join("package.json").exists());
        assert!(!install_path.join(".config/aube/config.toml").exists());
    }

    fn write_gno_project(raw_options: &ToolVersionOptions) -> toml::Table {
        let backend = create_npm_backend("@gmickel/gno");
        let tmp = tempfile::tempdir().unwrap();
        let install_path = tmp.path().join("npm-gno").join("1.0.0");
        crate::file::create_dir_all(&install_path).unwrap();
        let options = NpmOptions::new(raw_options);
        let allow_builds = options.allow_builds().unwrap();
        backend
            .write_aube_embed_project(&install_path, None, None, &options, &allow_builds, false)
            .unwrap();
        toml::from_str(
            &std::fs::read_to_string(install_path.join(".config/aube/config.toml")).unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn test_write_aube_embed_project_scopes_exotic_deps_to_listed_packages() {
        let mut raw_options = ToolVersionOptions::default();
        raw_options.opts.insert(
            "allow_exotic_deps".to_string(),
            toml::Value::Array(vec![toml::Value::String("xlsx".into())]),
        );

        let config = write_gno_project(&raw_options);

        // The gate itself stays on: only the named package is exempt, so a
        // non-registry dependency a later update adds is still blocked.
        assert_eq!(
            config["blockExoticSubdepsExclude"],
            toml::Value::Array(vec![toml::Value::String("xlsx".to_string())])
        );
        assert!(!config.contains_key("blockExoticSubdeps"));
    }

    #[test]
    fn test_write_aube_embed_project_accepts_a_bare_exotic_package_string() {
        let mut raw_options = ToolVersionOptions::default();
        raw_options.opts.insert(
            "allow_exotic_deps".to_string(),
            toml::Value::String("xlsx".into()),
        );

        let config = write_gno_project(&raw_options);

        // A bare string is the one-package list, matching `allow_builds`.
        // `"true"`/`"false"` keep their boolean meaning and are covered by
        // `test_allow_exotic_deps_parses_every_form`.
        assert_eq!(
            config["blockExoticSubdepsExclude"],
            toml::Value::Array(vec![toml::Value::String("xlsx".to_string())])
        );
    }

    #[test]
    fn test_write_aube_embed_project_unblocks_every_exotic_dep_when_asked() {
        let mut raw_options = ToolVersionOptions::default();
        raw_options
            .opts
            .insert("allow_exotic_deps".to_string(), toml::Value::Boolean(true));

        let config = write_gno_project(&raw_options);

        assert_eq!(config["blockExoticSubdeps"], toml::Value::Boolean(false));
        assert!(!config.contains_key("blockExoticSubdepsExclude"));
    }

    #[test]
    fn test_write_aube_embed_project_leaves_exotic_deps_blocked_by_default() {
        let config = write_gno_project(&ToolVersionOptions::default());
        // Neither key written: aube's own default stays in charge, and a
        // stricter org-managed config can still win.
        assert!(!config.contains_key("blockExoticSubdeps"));
        assert!(!config.contains_key("blockExoticSubdepsExclude"));
    }

    #[test]
    fn test_allow_exotic_deps_parses_every_form() {
        fn parse(value: toml::Value) -> jdx_err::Result<AllowExoticDeps> {
            let mut opts = ToolVersionOptions::default();
            opts.opts.insert("allow_exotic_deps".to_string(), value);
            NpmOptions::new(&opts).allow_exotic_deps()
        }

        assert_eq!(
            NpmOptions::new(&ToolVersionOptions::default())
                .allow_exotic_deps()
                .unwrap(),
            AllowExoticDeps::None
        );
        assert_eq!(
            parse(toml::Value::Boolean(true)).unwrap(),
            AllowExoticDeps::All
        );
        assert_eq!(
            parse(toml::Value::String("true".into())).unwrap(),
            AllowExoticDeps::All
        );
        assert_eq!(
            parse(toml::Value::String("false".into())).unwrap(),
            AllowExoticDeps::None
        );
        // Duplicates collapse and order is canonical, so the value written to
        // `mise.lock` doesn't churn on a reordered config.
        assert_eq!(
            parse(toml::Value::Array(vec![
                toml::Value::String("xlsx".into()),
                toml::Value::String("canvas".into()),
                toml::Value::String("xlsx".into()),
            ]))
            .unwrap(),
            AllowExoticDeps::Packages(vec!["canvas".into(), "xlsx".into()])
        );
        // An empty list is not a silent "allow everything".
        assert_eq!(
            parse(toml::Value::Array(vec![])).unwrap(),
            AllowExoticDeps::None
        );
        assert!(parse(toml::Value::Integer(1)).is_err());
        assert!(parse(toml::Value::Array(vec![toml::Value::Integer(1)])).is_err());
    }

    #[test]
    fn test_allow_exotic_deps_lockfile_value_is_canonical() {
        let mut opts = ToolVersionOptions::default();
        opts.opts.insert(
            "allow_exotic_deps".to_string(),
            toml::Value::Array(vec![
                toml::Value::String("xlsx".into()),
                toml::Value::String("canvas".into()),
            ]),
        );
        assert_eq!(
            NpmOptions::new(&opts)
                .lockfile_options()
                .get("allow_exotic_deps"),
            Some(&"[\"canvas\", \"xlsx\"]".to_string())
        );
    }

    #[test]
    fn test_allow_low_downloads_defaults_off_and_rejects_non_bool() {
        let empty = ToolVersionOptions::default();
        assert!(!NpmOptions::new(&empty).allow_low_downloads().unwrap());

        let mut string_true = ToolVersionOptions::default();
        string_true.opts.insert(
            "allow_low_downloads".to_string(),
            toml::Value::String("true".into()),
        );
        assert!(NpmOptions::new(&string_true).allow_low_downloads().unwrap());

        let mut bad = ToolVersionOptions::default();
        bad.opts.insert(
            "allow_low_downloads".to_string(),
            toml::Value::Integer(1000),
        );
        assert!(NpmOptions::new(&bad).allow_low_downloads().is_err());
    }

    #[test]
    fn test_write_aube_embed_project_disables_aube_release_age_without_a_cutoff() {
        let backend = create_npm_backend("bibtex-tidy");
        let temp = tempfile::tempdir().unwrap();
        let install_path = temp.path().join("install");
        crate::file::create_dir_all(&install_path).unwrap();
        let request_options = ToolVersionOptions::default();
        let options = NpmOptions::new(&request_options);
        backend
            .write_aube_embed_project(
                &install_path,
                None,
                None,
                &options,
                &AllowBuilds::None,
                false,
            )
            .unwrap();
        let config: toml::Table = toml::from_str(
            &std::fs::read_to_string(install_path.join(".config/aube/config.toml")).unwrap(),
        )
        .unwrap();
        assert_eq!(config["minimumReleaseAge"].as_integer(), Some(0));
    }

    #[test]
    fn test_write_aube_embed_project_exempts_only_the_exact_root_from_release_age() {
        let backend = create_npm_backend("fast-glob");
        let temp = tempfile::tempdir().unwrap();
        let install_path = temp.path().join("install");
        crate::file::create_dir_all(&install_path).unwrap();
        let request_options = ToolVersionOptions::default();
        let options = NpmOptions::new(&request_options);
        let before: Timestamp = "2026-12-05T00:00:00Z".parse().unwrap();
        backend
            .write_aube_embed_project(
                &install_path,
                Some(before),
                Some("fast-glob@3.3.3".to_string()),
                &options,
                &AllowBuilds::None,
                false,
            )
            .unwrap();
        let config: toml::Table = toml::from_str(
            &std::fs::read_to_string(install_path.join(".config/aube/config.toml")).unwrap(),
        )
        .unwrap();
        assert!(config["minimumReleaseAge"].as_integer().unwrap() > 0);
        assert_eq!(
            config["minimumReleaseAgeExclude"].as_array().unwrap(),
            &vec![toml::Value::String("fast-glob@3.3.3".into())]
        );
    }

    #[test]
    fn test_exact_request_keeps_the_cutoff_for_dependencies() {
        let backend = create_npm_backend("fast-glob");
        let before: Timestamp = "2026-12-05T00:00:00Z".parse().unwrap();
        let tv_for = |request: &str, version: &str| {
            let request =
                ToolRequest::new(backend.ba().clone(), request, ToolSource::Argument).unwrap();
            let mut tv = ToolVersion::new(request, version.to_string());
            tv.before_date = Some(before);
            tv
        };

        // An exact request has no install cutoff, but its dependencies keep
        // the one the tool resolved under, and the tool itself is exempt.
        let exact = tv_for("3.3.3", "3.3.3");
        assert_eq!(backend.dependency_before_date(None, &exact), Some(before));
        assert_eq!(
            backend.exact_request_exemption(&exact).as_deref(),
            Some("fast-glob@3.3.3")
        );

        // A range already carries the install cutoff and exempts nothing.
        let range = tv_for("3.3", "3.3.3");
        assert_eq!(backend.dependency_before_date(None, &range), None);
        assert_eq!(backend.exact_request_exemption(&range), None);

        // A disabled cutoff stays disabled.
        let mut disabled = tv_for("3.3.3", "3.3.3");
        disabled.before_date = None;
        assert_eq!(backend.dependency_before_date(None, &disabled), None);
    }

    #[test]
    fn test_write_aube_embed_project_omits_allow_low_downloads_by_default() {
        let backend = create_npm_backend("bibtex-tidy");
        let tmp = tempfile::tempdir().unwrap();
        let install_path = tmp.path().join("npm-bibtex-tidy").join("1.14.0");
        crate::file::create_dir_all(&install_path).unwrap();
        let raw_options = ToolVersionOptions::default();
        let options = NpmOptions::new(&raw_options);
        let allow_builds = options.allow_builds().unwrap();

        backend
            .write_aube_embed_project(&install_path, None, None, &options, &allow_builds, false)
            .unwrap();

        let config: toml::Table = toml::from_str(
            &std::fs::read_to_string(install_path.join(".config/aube/config.toml")).unwrap(),
        )
        .unwrap();
        assert!(!config.contains_key("allowedUnpopularPackages"));
        // Without allow_builds, the user's ignore-scripts stays in charge.
        assert!(!config.contains_key("ignoreScripts"));
        assert!(!config.contains_key("useDefaultTrustedDependencies"));
        assert!(!install_path.join(".npmrc").exists());
    }

    #[test]
    fn test_write_aube_embed_project_trusts_mise_lockfile_pin() {
        let backend = create_npm_backend("bibtex-tidy");
        let tmp = tempfile::tempdir().unwrap();
        let install_path = tmp.path().join("npm-bibtex-tidy").join("1.14.0");
        crate::file::create_dir_all(&install_path).unwrap();
        let raw_options = ToolVersionOptions::default();
        let options = NpmOptions::new(&raw_options);
        let allow_builds = options.allow_builds().unwrap();

        backend
            .write_aube_embed_project(&install_path, None, None, &options, &allow_builds, true)
            .unwrap();

        let config: toml::Table = toml::from_str(
            &std::fs::read_to_string(install_path.join(".config/aube/config.toml")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            config["allowedUnpopularPackages"],
            toml::Value::Array(vec![toml::Value::String("bibtex-tidy".to_string())])
        );
    }

    fn bun_trusted_dependencies(allow_builds: Option<toml::Value>) -> Option<Value> {
        let tmp = tempfile::tempdir().unwrap();
        let mut raw_options = ToolVersionOptions::default();
        if let Some(value) = allow_builds {
            raw_options.opts.insert("allow_builds".to_string(), value);
        }
        let allow_builds = NpmOptions::new(&raw_options).allow_builds().unwrap();
        write_bun_global_manifest(tmp.path(), &allow_builds).unwrap();
        let manifest = std::fs::read_to_string(tmp.path().join("package.json")).ok()?;
        let manifest: Value = serde_json::from_str(&manifest).unwrap();
        manifest.get("trustedDependencies").cloned()
    }

    #[test]
    fn test_bun_trusted_dependencies_follow_allow_builds() {
        // An empty list turns off bun's built-in trusted packages too.
        assert_eq!(bun_trusted_dependencies(None), Some(serde_json::json!([])));
        assert_eq!(
            bun_trusted_dependencies(Some(toml::Value::Boolean(false))),
            Some(serde_json::json!([]))
        );
        assert_eq!(
            bun_trusted_dependencies(Some(toml::Value::Array(vec![]))),
            Some(serde_json::json!([]))
        );
        assert_eq!(
            bun_trusted_dependencies(Some(toml::Value::Array(vec![
                toml::Value::String("sharp".into()),
                toml::Value::String("esbuild".into()),
            ]))),
            Some(serde_json::json!(["esbuild", "sharp"]))
        );
        assert_eq!(
            bun_trusted_dependencies(Some(toml::Value::String("argon2".into()))),
            Some(serde_json::json!(["argon2"]))
        );
        // `true` is applied after the install with `bun pm trust --all`.
        assert_eq!(
            bun_trusted_dependencies(Some(toml::Value::Boolean(true))),
            None
        );
    }

    #[test]
    fn test_bun_has_untrusted_scripts_reads_bun_pm_untrusted() {
        // Output of `bun pm untrusted --global` from bun 1.4.5.
        assert!(bun_has_untrusted_scripts(
            "./node_modules/argon2 @0.45.3\n \u{bb} [install]: cross-env ZERO_AR_DATE=1 node-gyp-build\n\n\
             These dependencies had their lifecycle scripts blocked during install.\n"
        ));
        assert!(!bun_has_untrusted_scripts(
            "Found 0 untrusted dependencies with scripts.\n\n\
             This means all packages with scripts are in \"trustedDependencies\" or none of your dependencies have scripts.\n"
        ));
        // A blocked script's command is quoted in the listing; its text must
        // not read as bun's "none found" answer.
        assert!(bun_has_untrusted_scripts(
            "./node_modules/evil @1.0.0\n \u{bb} [postinstall]: echo 'Found 0 untrusted dependencies'\n"
        ));
        // Unrecognized output runs `bun pm trust --all` rather than skip it.
        assert!(bun_has_untrusted_scripts(""));
    }

    #[test]
    fn test_bun_global_manifest_keeps_existing_fields() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("package.json"),
            r#"{"dependencies":{"tiny":"^1"},"trustedDependencies":["old"]}"#,
        )
        .unwrap();
        write_bun_global_manifest(
            tmp.path(),
            &AllowBuilds::Packages(vec!["argon2".to_string()]),
        )
        .unwrap();
        let manifest: Value = serde_json::from_str(
            &std::fs::read_to_string(tmp.path().join("package.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            manifest,
            serde_json::json!({
                "dependencies": { "tiny": "^1" },
                "trustedDependencies": ["argon2"],
            })
        );
    }

    #[test]
    fn test_allow_build_args_accepts_string_array_or_true() {
        let mut string_options = ToolVersionOptions::default();
        string_options.opts.insert(
            "allow_builds".to_string(),
            toml::Value::String("esbuild".into()),
        );
        assert_eq!(
            NpmOptions::new(&string_options).allow_build_args().unwrap(),
            vec![OsString::from("--allow-build=esbuild")]
        );

        let mut array_options = ToolVersionOptions::default();
        array_options.opts.insert(
            "allow_builds".to_string(),
            toml::Value::Array(vec![
                toml::Value::String("esbuild".into()),
                toml::Value::String("sharp".into()),
            ]),
        );
        assert_eq!(
            NpmOptions::new(&array_options).allow_build_args().unwrap(),
            vec![
                OsString::from("--allow-build=esbuild"),
                OsString::from("--allow-build=sharp"),
            ]
        );

        let mut true_options = ToolVersionOptions::default();
        true_options
            .opts
            .insert("allow_builds".to_string(), toml::Value::Boolean(true));
        assert_eq!(
            NpmOptions::new(&true_options).allow_build_args().unwrap(),
            vec![OsString::from("--dangerously-allow-all-builds")]
        );

        let mut true_string_options = ToolVersionOptions::default();
        true_string_options.opts.insert(
            "allow_builds".to_string(),
            toml::Value::String("true".into()),
        );
        assert_eq!(
            NpmOptions::new(&true_string_options)
                .allow_build_args()
                .unwrap(),
            vec![OsString::from("--dangerously-allow-all-builds")]
        );
    }

    #[test]
    fn test_aube_cli_lifecycle_script_args_ignore_scripts_by_default() {
        let default_options = ToolVersionOptions::default();
        assert_eq!(
            NpmOptions::new(&default_options)
                .aube_cli_lifecycle_script_args()
                .unwrap(),
            vec![OsString::from("--ignore-scripts")]
        );

        let mut allow_options = ToolVersionOptions::default();
        allow_options.opts.insert(
            "allow_builds".to_string(),
            toml::Value::String("esbuild".into()),
        );
        assert_eq!(
            NpmOptions::new(&allow_options)
                .aube_cli_lifecycle_script_args()
                .unwrap(),
            vec![OsString::from("--allow-build=esbuild")]
        );
    }

    #[test]
    fn test_npm_lifecycle_script_args_uses_allow_scripts_when_supported() {
        assert_eq!(
            NpmOptions::npm_lifecycle_script_args(
                AllowBuilds::Packages(vec!["esbuild".into(), "sharp".into()]),
                true
            ),
            (vec![OsString::from("--allow-scripts=esbuild,sharp")], false)
        );
        assert_eq!(
            NpmOptions::npm_lifecycle_script_args(AllowBuilds::All, true),
            (
                vec![OsString::from("--dangerously-allow-all-scripts")],
                false
            )
        );
    }

    #[test]
    fn test_npm_lifecycle_script_args_keeps_ignore_scripts_without_support() {
        assert_eq!(
            NpmOptions::npm_lifecycle_script_args(
                AllowBuilds::Packages(vec!["esbuild".into()]),
                false
            ),
            (vec![OsString::from(NPM_IGNORE_SCRIPTS_ARG)], true)
        );
        assert_eq!(
            NpmOptions::npm_lifecycle_script_args(AllowBuilds::None, false),
            (vec![OsString::from(NPM_IGNORE_SCRIPTS_ARG)], true)
        );
    }

    #[test]
    fn test_allow_build_lockfile_value_is_canonical() {
        let mut string_options = ToolVersionOptions::default();
        string_options.opts.insert(
            "allow_builds".to_string(),
            toml::Value::String("esbuild".into()),
        );
        assert_eq!(
            NpmOptions::new(&string_options)
                .canonical_allow_builds_lockfile_value()
                .unwrap(),
            Some("[\"esbuild\"]".into())
        );

        let mut array_options = ToolVersionOptions::default();
        array_options.opts.insert(
            "allow_builds".to_string(),
            toml::Value::Array(vec![
                toml::Value::String("sharp".into()),
                toml::Value::String("esbuild".into()),
                toml::Value::String("sharp".into()),
            ]),
        );
        assert_eq!(
            NpmOptions::new(&array_options)
                .canonical_allow_builds_lockfile_value()
                .unwrap(),
            Some("[\"esbuild\", \"sharp\"]".into())
        );

        let mut true_options = ToolVersionOptions::default();
        true_options
            .opts
            .insert("allow_builds".to_string(), toml::Value::Boolean(true));
        assert_eq!(
            NpmOptions::new(&true_options)
                .canonical_allow_builds_lockfile_value()
                .unwrap(),
            Some("true".into())
        );
    }

    #[test]
    fn test_is_semver_prerelease_flags_hyphen_suffix() {
        // Per semver rule 9, any hyphen-introduced identifier is a pre-release.
        // Covers GitHub discussion #9503 (-nightly slipping past channel-name regex).
        assert!(is_semver_prerelease("0.42.0-nightly.20260429.g6d9911393"));
        assert!(is_semver_prerelease("1.0.0-rc.1"));
        assert!(is_semver_prerelease("2.0.0-canary"));
        assert!(is_semver_prerelease("3.0.0-foo"));
        // Maintainer-invented tag mise's regex doesn't know about — still flagged.
        assert!(is_semver_prerelease("4.0.0-internal-build-7"));
        assert!(is_semver_prerelease("1.3.1-3"));
    }

    #[test]
    fn test_is_semver_prerelease_keeps_stable_versions() {
        assert!(!is_semver_prerelease("1.0.0"));
        assert!(!is_semver_prerelease("0.40.1"));
        assert!(!is_semver_prerelease("v22.6.0"));
        // Build metadata alone is not a pre-release.
        assert!(!is_semver_prerelease("1.0.0+sha.abc1234"));
    }

    #[test]
    fn test_is_semver_prerelease_strips_build_metadata_first() {
        // `+build` after a `-pre` tag must still flag as pre-release.
        assert!(is_semver_prerelease("1.0.0-rc.1+build.5"));
        // Hyphen only inside build metadata (not legal semver, but be defensive)
        // — we treat it as stable since the version core has no pre-release.
        assert!(!is_semver_prerelease("1.0.0+build-5"));
    }

    /// Records the progress calls a reporter receives, in order.
    #[derive(Debug, Default)]
    struct ProgressRecorder(std::sync::Mutex<Vec<String>>);

    impl SingleReport for ProgressRecorder {
        fn start_operations_weighted(&self, weights: &[f64]) {
            self.0.lock().unwrap().push(format!("start {:?}", weights));
        }
        fn next_operation(&self) {
            self.0.lock().unwrap().push("next".into());
        }
        fn set_items(&self, done: u64, total: u64) {
            self.0.lock().unwrap().push(format!("items {done}/{total}"));
        }
    }

    fn snapshot(
        phase: Option<aube::embed::InstallPhase>,
        resolved: usize,
        total: usize,
        fetched: usize,
    ) -> aube::embed::InstallEvent {
        aube::embed::InstallEvent::Progress(aube::embed::InstallProgressSnapshot {
            phase,
            resolved,
            total,
            reused: 0,
            downloaded: fetched,
            downloaded_bytes: 0,
            estimated_bytes: 0,
        })
    }

    #[test]
    fn aube_snapshots_drive_operations_and_item_progress() {
        use aube::embed::InstallPhase;
        let report = ProgressRecorder::default();
        let mut progress = AubeProgress::default();

        // Resolving counts against a frontier that can still grow.
        progress.apply(snapshot(Some(InstallPhase::Resolving), 3, 10, 0), &report);
        progress.apply(snapshot(Some(InstallPhase::Resolving), 12, 10, 0), &report);
        // Fetching is the next operation; the tally is packages in place.
        progress.apply(snapshot(Some(InstallPhase::Fetching), 12, 12, 5), &report);
        progress.apply(snapshot(Some(InstallPhase::Fetching), 12, 12, 12), &report);
        // Skipping straight to Complete still advances past every operation,
        // once, and reports no tally for a phase with nothing left to count.
        progress.apply(snapshot(Some(InstallPhase::Complete), 12, 12, 12), &report);
        progress.apply(snapshot(Some(InstallPhase::Complete), 12, 12, 12), &report);

        assert_eq!(
            *report.0.lock().unwrap(),
            [
                "items 3/10",
                "items 12/12",
                "next",
                "items 5/12",
                "items 12/12",
                "next",
                "next",
            ]
        );
    }

    #[test]
    fn aube_progress_never_walks_operations_backwards() {
        use aube::embed::InstallPhase;
        let report = ProgressRecorder::default();
        let mut progress = AubeProgress::default();
        progress.apply(snapshot(Some(InstallPhase::Linking), 4, 4, 4), &report);
        // A late resolving snapshot must neither rewind the operation nor
        // repaint the row with the old phase's counts.
        progress.apply(snapshot(Some(InstallPhase::Resolving), 2, 4, 0), &report);
        assert_eq!(*report.0.lock().unwrap(), ["next", "next", "items 4/4"]);
    }

    #[test]
    fn test_aube_lifecycle_output_prints_through_progress_report() {
        let report = RecordingReport::default();

        apply_aube_event(
            aube::embed::InstallEvent::Output {
                level: aube::embed::InstallOutputLevel::Info,
                code: Some("AUBE_LIFECYCLE_SCRIPT_OUTPUT".to_string()),
                message: "gyp info ok".to_string(),
            },
            &report,
        );

        assert_eq!(*report.0.lock().unwrap(), ["gyp info ok"]);

        let report = RecordingReport::default();
        for code in [None, Some("OTHER_AUBE_INFO".to_string())] {
            apply_aube_event(
                aube::embed::InstallEvent::Output {
                    level: aube::embed::InstallOutputLevel::Info,
                    code,
                    message: "internal status".to_string(),
                },
                &report,
            );
            assert!(report.0.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn test_embedded_aube_emits_lifecycle_output_for_progress_report() {
        crate::backend::aube_host::init();

        let workspace = tempfile::tempdir().unwrap();
        let app = workspace.path().join("packages/app");
        let library = workspace.path().join("packages/library");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(&library).unwrap();
        std::fs::write(
            workspace.path().join("package.json"),
            serde_json::to_vec(&serde_json::json!({
                "private": true,
                "scripts": {
                    "pnpm:devPreinstall": "echo lifecycle-from-aube"
                }
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            workspace.path().join("pnpm-workspace.yaml"),
            "packages:\n  - packages/*\n",
        )
        .unwrap();
        std::fs::write(app.join("package.json"), "{\"name\":\"app\"}\n").unwrap();
        std::fs::write(
            library.join("package.json"),
            "{\"name\":\"library\",\"version\":\"1.0.0\"}\n",
        )
        .unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        aube::embed::add_with_overrides(
            &app,
            &["library@workspace:*".to_string()],
            aube::embed::AddToProjectOptions {
                offline: true,
                control: aube::embed::InstallControl::events(Arc::new(AubeProgressReporter { tx })),
                ..Default::default()
            },
            aube::embed::EmbedderInstallOverrides {
                use_global_virtual_store: Some(false),
                cache_dir: Some(workspace.path().join("cache")),
                store_dir: Some(workspace.path().join("store")),
            },
        )
        .await
        .unwrap();

        let report = RecordingReport::default();
        while let Ok(event) = rx.try_recv() {
            apply_aube_event(event, &report);
        }
        let messages = report.0.lock().unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].trim_end(), "lifecycle-from-aube");
    }
}
