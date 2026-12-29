use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::{collections::BTreeMap, sync::Arc};

use crate::Result;
use crate::args::BackendArg;
use crate::backend::platform_target::PlatformTarget;
use crate::backend::static_helpers::fetch_checksum_from_file;
use crate::backend::static_helpers::{lock_checksum, lock_url, resolve_lock_url};
use crate::backend::{Backend, VersionInfo, normalize_idiomatic_contents};
use crate::cmd::CmdLineRunner;
use crate::config::{Config, Settings, SettingsExt};
use crate::file::{ExtractOptions, ExtractionFormat};
use crate::http::HTTP;
use crate::install_context::InstallContext;
use crate::lockfile::PlatformInfo;
use crate::toolset::{ToolRequest, ToolVersion, Toolset};
use crate::ui::progress_report::SingleReport;
use crate::{env, file, github, plugins};
use async_trait::async_trait;
use itertools::Itertools;
use jdx_err::bail;
use tempfile::tempdir_in;
use versions::Versioning;
use xx::regex;

/// The default of `go.download_mirror`.
const DEFAULT_DOWNLOAD_MIRROR: &str = "https://dl.google.com/go";

#[derive(Debug)]
pub(super) struct GoPlugin {
    ba: Arc<BackendArg>,
}

impl GoPlugin {
    pub(super) fn new() -> Self {
        Self {
            ba: Arc::new(plugins::core::new_backend_arg("go")),
        }
    }

    /// Check if a Go version string is valid (not "1" and not beta/rc)
    /// - "1" corresponds to the `go1` tag which has no installable download
    /// - beta/rc versions are pre-release and should be excluded by default
    fn is_valid_version(v: &str) -> bool {
        v != "1" && !regex!(r"(beta|rc)[0-9]*$").is_match(v)
    }

    // Represents go binary path
    fn go_bin(&self, tv: &ToolVersion) -> PathBuf {
        tv.install_path().join("bin").join("go")
    }

    // Represents GOPATH environment variable
    fn gopath(&self, tv: &ToolVersion) -> PathBuf {
        tv.install_path().join("packages")
    }

    // Represents GOROOT environment variable
    fn goroot(&self, tv: &ToolVersion) -> PathBuf {
        let old_path = tv.install_path().join("go");
        if old_path.exists() {
            return old_path;
        }
        tv.install_path()
    }

    // Represents GOBIN environment variable
    fn gobin(&self, tv: &ToolVersion) -> PathBuf {
        tv.install_path().join("bin")
    }

    fn install_default_packages(
        &self,
        tv: &ToolVersion,
        pr: &dyn SingleReport,
    ) -> jdx_err::Result<()> {
        let settings = Settings::get();
        let default_packages_file = file::replace_path(&settings.go.default_packages_file);
        let body = file::read_to_string(default_packages_file).unwrap_or_default();
        let mut packages = body
            .lines()
            .filter_map(Settings::parse_default_package_line)
            .peekable();
        if packages.peek().is_some() {
            Settings::warn_default_package_file_deprecated(
                "go.default_packages_file",
                "go package",
            );
        }
        for package in packages {
            pr.set_message(format!("install default package: {package}"));
            let package = if package.contains('@') {
                package.to_string()
            } else {
                format!("{package}@latest")
            };
            CmdLineRunner::new(self.go_bin(tv))
                .with_pr(pr)
                .arg("install")
                .arg(package)
                .envs(self._exec_env(tv)?)
                .env_values(tv.install_env())
                .execute()?;
        }
        Ok(())
    }

    fn test_go(&self, tv: &ToolVersion, pr: &dyn SingleReport) -> jdx_err::Result<()> {
        pr.set_message("go version".into());
        CmdLineRunner::new(self.go_bin(tv))
            // run the command in the install path to prevent issues with go.mod version mismatch
            .current_dir(tv.install_path())
            .with_pr(pr)
            .arg("version")
            .env_values(tv.install_env())
            // Migration may have moved the activated Go installation aside.
            .env("GOROOT", self.goroot(tv))
            .execute()
    }

    async fn download(
        &self,
        tv: &mut ToolVersion,
        pr: &dyn SingleReport,
    ) -> jdx_err::Result<PathBuf> {
        let settings = Settings::get();
        let tarball_url = Arc::new(
            self.get_tarball_url(tv, &PlatformTarget::from_current())
                .await?
                .ok_or_else(|| jdx_err::err!("Failed to get go tarball URL"))?,
        );
        let filename = tarball_url.split('/').next_back().unwrap();
        let tarball_path = tv.download_path().join(filename);

        let tarball_url_ = tarball_url.clone();
        let checksum_handle = tokio::spawn(mise_util::untrusted_hosts::inherit_trusted_scope(
            async move {
                let checksum_url = format!("{}.sha256", tarball_url_);
                HTTP.get_text(checksum_url).await
            },
        ));
        pr.set_message(format!("download {filename}"));
        HTTP.download_file_stored(
            &*tarball_url,
            &tarball_path,
            lock_checksum(tv, &self.get_platform_key(), &tarball_url).as_deref(),
            Some(pr),
        )
        .await?;

        let platform_key = self.get_platform_key();
        // The lockfile names the archive without the login of `go.download_mirror`.
        if !settings.go.skip_checksum {
            let platform_info = tv.lock_platforms.entry(platform_key).or_default();
            platform_info.url = Some(lock_url(&tarball_url));
            if platform_info.checksum.is_none() {
                let checksum = checksum_handle.await.unwrap()?;
                platform_info.checksum = Some(format!("sha256:{checksum}"));
            }
        } else if let Some(platform_info) = tv.lock_platforms.get_mut(&platform_key) {
            // Without a checksum the entry from mise.lock is written back as it
            // came, and one an older mise wrote can hold that login.
            platform_info.url = platform_info.url.as_deref().map(lock_url);
        }
        Ok(tarball_path)
    }

    fn install(
        &self,
        tv: &ToolVersion,
        pr: &dyn SingleReport,
        tarball_path: &Path,
    ) -> jdx_err::Result<()> {
        let tarball = tarball_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        pr.set_message(format!("extract {tarball}"));
        unpack(tarball_path, &tv.install_path(), cfg!(windows), Some(pr))
    }

    fn verify(&self, tv: &ToolVersion, pr: &dyn SingleReport) -> jdx_err::Result<()> {
        self.test_go(tv, pr)?;
        if let Err(err) = self.install_default_packages(tv, pr) {
            warn!("failed to install default go packages: {err:#}");
        }
        let settings = Settings::get();
        if settings.go.set_gopath {
            warn!("setting go.set_gopath is deprecated");
        }
        Ok(())
    }

    fn _exec_env(&self, tv: &ToolVersion) -> jdx_err::Result<BTreeMap<String, String>> {
        let mut map = BTreeMap::new();
        let mut set = |k: &str, v: PathBuf| {
            map.insert(k.to_string(), v.to_string_lossy().to_string());
        };
        let settings = Settings::get();
        if sets_gobin(&settings) {
            set("GOBIN", self.gobin(tv));
        }
        if settings.go.set_goroot {
            set("GOROOT", self.goroot(tv));
        }
        if settings.go.set_gopath {
            set("GOPATH", self.gopath(tv));
        }
        Ok(map)
    }
}

#[async_trait]
impl Backend for GoPlugin {
    fn ba(&self) -> &Arc<BackendArg> {
        &self.ba
    }

    fn option_spec(&self) -> Option<crate::backend::OptionSpec> {
        Some(crate::backend::OptionSpec::warn_only(&[]))
    }

    fn resolves_locked_url_from_checksum(&self) -> bool {
        true
    }

    async fn security_info(&self) -> Vec<crate::backend::SecurityFeature> {
        use crate::backend::SecurityFeature;

        vec![SecurityFeature::Checksum {
            algorithm: Some("sha256".to_string()),
        }]
    }

    async fn _list_remote_versions(
        &self,
        _config: &Arc<Config>,
    ) -> jdx_err::Result<Vec<VersionInfo>> {
        // Extract repo name (e.g., "golang/go") from the configured URL
        // The go.repo setting is like "https://github.com/golang/go"
        let settings = Settings::get();
        let repo = settings
            .go
            .repo
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .trim_start_matches("github.com/")
            .trim_end_matches(".git")
            .trim_end_matches('/');

        // Go uses tags, not releases. When MISE_LIST_ALL_VERSIONS is set,
        // we fetch tags with dates (slower). Otherwise, use fast method without dates.
        let versions: Vec<VersionInfo> = if *env::MISE_LIST_ALL_VERSIONS {
            // Slow path: fetch tags with commit dates for versions host
            github::list_tags_with_dates(repo)
                .await?
                .into_iter()
                .filter_map(|t| t.name.strip_prefix("go").map(|v| (v.to_string(), t.date)))
                .filter(|(v, _)| Self::is_valid_version(v))
                .unique_by(|(v, _)| v.clone())
                .sorted_by_cached_key(|(v, _)| (Versioning::new(v), v.to_string()))
                .map(|(version, created_at)| VersionInfo {
                    version,
                    created_at,
                    ..Default::default()
                })
                .collect()
        } else {
            // Fast path: use git ls-remote to get all go tags efficiently
            // We can't use github::list_tags here because golang/go has 500+ tags
            // and the "go1.x" version tags aren't on the first page of API results
            let go_repo = Settings::get().go.repo.clone();
            plugins::core::run_fetch_task_with_timeout_async(async move || {
                let output =
                    crate::git::ls_remote(&["--tags", "--refs"], &go_repo, &["go*"]).await?;
                let versions: Vec<VersionInfo> = output
                    .lines()
                    .filter_map(|line| line.split("/go").last())
                    .filter(|s| !s.is_empty())
                    .filter(|s| Self::is_valid_version(s))
                    .map(|s| s.to_string())
                    .unique()
                    .sorted_by_cached_key(|v| (Versioning::new(v), v.to_string()))
                    .map(|version| VersionInfo {
                        version,
                        ..Default::default()
                    })
                    .collect();
                Ok(versions)
            })
            .await?
        };
        Ok(versions)
    }
    async fn _parse_idiomatic_file(&self, path: &Path) -> jdx_err::Result<Vec<String>> {
        let v = match path.file_name() {
            // In workspace mode a member module's own directives are not consulted, so a
            // `go.mod` covered by a workspace yields nothing and the `go.work` decides.
            Some(name) if name == "go.mod" && go_workspace_file(path).is_some() => String::new(),
            Some(name) if name == "go.mod" => parse_gomod(&file::read_to_string(path)?),
            // ...and a `go.work` that is not the workspace Go would use is not a version
            // source either, so the two arms can never both go quiet or both answer.
            Some(name) if name == "go.work" && !is_active_workspace(path) => String::new(),
            Some(name) if name == "go.work" => parse_gowork(&file::read_to_string(path)?),
            _ => {
                // .go-version
                let body = normalize_idiomatic_contents(&file::read_to_string(path)?);
                body.trim().trim_start_matches('v').to_string()
            }
        };
        if v.is_empty() {
            return Ok(vec![]);
        }
        Ok(vec![v])
    }

    async fn install_version_(
        &self,
        ctx: &InstallContext,
        mut tv: ToolVersion,
    ) -> Result<ToolVersion> {
        let tarball_path = self.download(&mut tv, ctx.pr.as_ref()).await?;
        ctx.pr.next_operation();
        self.verify_checksum(ctx, &mut tv, &tarball_path)?;
        ctx.pr.next_operation();
        self.install(&tv, ctx.pr.as_ref(), &tarball_path)?;
        self.verify(&tv, ctx.pr.as_ref())?;

        Ok(tv)
    }

    async fn uninstall_version_impl(
        &self,
        _config: &Arc<Config>,
        _pr: &dyn SingleReport,
        tv: &ToolVersion,
    ) -> jdx_err::Result<()> {
        let gopath = self.gopath(tv);
        // The root helper removes a root-owned system install, read-only module
        // cache and all, and this user could not change its permissions.
        if gopath.exists() && !crate::backend::removes_with_sudo(&tv.install_path()) {
            cmd!("chmod", "-R", "u+wx", gopath).run()?;
        }
        Ok(())
    }

    async fn list_bin_paths(
        &self,
        _config: &Arc<Config>,
        tv: &ToolVersion,
    ) -> jdx_err::Result<Vec<PathBuf>> {
        if let ToolRequest::System { .. } = tv.request {
            return Ok(vec![]);
        }
        // goroot/bin must always be included, irrespective of MISE_GO_SET_GOROOT
        Ok(vec![self.gobin(tv)])
    }

    async fn exec_env(
        &self,
        _config: &Arc<Config>,
        _ts: &Toolset,
        tv: &ToolVersion,
    ) -> jdx_err::Result<BTreeMap<String, String>> {
        self._exec_env(tv)
    }

    async fn get_tarball_url(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
    ) -> Result<Option<String>> {
        let settings = Settings::get();
        let platform = match target.os_name() {
            "macos" => "darwin",
            "linux" => "linux",
            "windows" => "windows",
            _ => "linux",
        };
        let arch = match target.arch_name() {
            "x64" => "amd64",
            "arm64" => "arm64",
            "arm" => "armv6l",
            "loongarch64" => "loong64",
            "riscv64" => "riscv64",
            other => other,
        };
        let ext = if target.os_name() == "windows" {
            "zip"
        } else {
            "tar.gz"
        };
        Ok(Some(format!(
            "{}/go{}.{}-{}.{}",
            settings.go.download_mirror, tv.version, platform, arch, ext
        )))
    }

    /// A Go install is its archive's `go/` directory.
    fn records_install_tree(&self, _tv: &ToolVersion) -> bool {
        true
    }

    /// Default packages are built with the installed Go into its `bin`.
    fn install_tree_skipped(&self, _tv: &ToolVersion) -> Option<&'static str> {
        plugins::core::lists_default_packages(&Settings::get().go.default_packages_file)
            .then_some("go.default_packages_file adds packages to it")
    }

    /// Not while `go install` writes into the install: mise points `GOBIN`
    /// at its `bin` unless `go.set_gobin` is `false` or `GOBIN` is set
    /// elsewhere, `go.set_gopath` points `GOPATH` into it, and a `GOBIN` or
    /// `GOPATH` the user set (in the environment or `[env]`) may lead there
    /// too, through a link included. A reinstall would delete what was
    /// installed there.
    fn install_tree_unchecked(&self, tv: &ToolVersion) -> Option<&'static str> {
        let settings = Settings::get();
        if settings.go.set_gopath {
            return Some("go.set_gopath puts GOPATH, and what `go install` writes, in it");
        }
        if sets_gobin(&settings) {
            return Some(
                "`go install` writes into its bin; set go.set_gobin = false, or GOBIN elsewhere, to verify it",
            );
        }
        let install = tv.install_path();
        if go_env("GOBIN").is_some_and(|gobin| leads_into(Path::new(&gobin), &install)) {
            return Some("GOBIN is inside it, so `go install` writes into it");
        }
        for (key, reason) in [
            (
                "GOMODCACHE",
                "GOMODCACHE is inside it, so go writes modules into it",
            ),
            (
                "GOCACHE",
                "GOCACHE is inside it, so go writes its build cache into it",
            ),
        ] {
            if go_env(key).is_some_and(|dir| leads_into(Path::new(&dir), &install)) {
                return Some(reason);
            }
        }
        // With no GOPATH set, go uses $HOME/go.
        let gopath = go_env("GOPATH").or_else(|| {
            configured_env("HOME").map(|home| Path::new(&home).join("go").to_string_lossy().into())
        });
        if gopath
            .is_some_and(|gopath| std::env::split_paths(&gopath).any(|p| leads_into(&p, &install)))
        {
            return Some("GOPATH is inside it, so `go install` writes into it");
        }
        None
    }

    /// What is in the install that the Go archive did not bring, as listed in
    /// [`ARCHIVE_FILES`] when it was unpacked: commands `go install` put in
    /// `bin`, a `GOPATH` and its module cache, the `packages` directory
    /// `go.set_gopath` fills, wherever they are. A tree mismatch fails rather
    /// than deleting them. An install with no list, from before mise wrote
    /// one, and a directory it cannot read count as kept: what is in them is
    /// unknown.
    fn install_tree_kept_files(&self, tv: &ToolVersion) -> Option<String> {
        let install = tv.install_path();
        // Not a FIFO or device, which could block the read.
        let listed = file::open_regular_file(install.join(ARCHIVE_FILES)).and_then(|mut f| {
            let mut listed = String::new();
            std::io::Read::read_to_string(&mut f, &mut listed).map(|_| listed)
        });
        let Ok(listed) = listed else {
            return Some(
                "anything added to it, which mise cannot tell apart from Go's own files in an install it made before listing them"
                    .to_string(),
            );
        };
        let listed: HashSet<&str> = listed.lines().collect();
        let mut kept = Vec::new();
        let mut walk = walkdir::WalkDir::new(&install)
            .min_depth(1)
            .follow_links(false)
            .sort_by_file_name()
            .into_iter();
        while let Some(entry) = walk.next() {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    let place = err
                        .path()
                        .and_then(|path| path.strip_prefix(&install).ok())
                        .map(slash_path)
                        .filter(|path| !path.is_empty())
                        .unwrap_or_else(|| "the install".to_string());
                    kept.push(format!("whatever is in {place}"));
                    continue;
                }
            };
            let path = slash_path(entry.path().strip_prefix(&install).unwrap_or(entry.path()));
            if entry.depth() == 1
                && std::fs::symlink_metadata(entry.path()).is_ok_and(|meta| {
                    crate::install_tree::is_mise_record(
                        entry.path().file_name().unwrap_or_default(),
                        &meta,
                        crate::install_tree::Rule::for_target(&PlatformTarget::from_current()),
                    )
                })
            {
                continue;
            }
            if !listed.contains(path.as_str()) {
                if entry.file_type().is_dir() {
                    walk.skip_current_dir();
                }
                kept.push(path);
            }
        }
        kept.dedup();
        if kept.is_empty() {
            return None;
        }
        let shown = kept.len().min(5);
        let mut list = kept[..shown].join(", ");
        if kept.len() > shown {
            list.push_str(&format!(" and {} more", kept.len() - shown));
        }
        Some(list)
    }

    /// Only from the default mirror: one the user configured is not sent.
    fn lists_artifacts(&self, _tv: &ToolVersion) -> bool {
        Settings::get().go.download_mirror == DEFAULT_DOWNLOAD_MIRROR
    }

    fn unpack_artifacts(
        &self,
        _tv: &ToolVersion,
        target: &PlatformTarget,
        artifacts: &[PathBuf],
        dest: &Path,
    ) -> Result<()> {
        let [archive] = artifacts else {
            bail!("mise.lock records {} artifacts for go", artifacts.len());
        };
        unpack(archive, dest, target.os_name() == "windows", None)
    }

    async fn resolve_lock_info(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
    ) -> Result<PlatformInfo> {
        let settings = Settings::get();

        // Build tarball URL
        let url = self
            .get_tarball_url(tv, target)
            .await?
            .ok_or_else(|| jdx_err::err!("Failed to get go tarball URL"))?;

        // Go provides .sha256 files alongside each tarball
        let mut checksum = if !settings.go.skip_checksum {
            let checksum_url = format!("{}.sha256", url);
            fetch_checksum_from_file(&checksum_url, "sha256").await
        } else {
            None
        };
        let download_url = crate::lockfile::LoginUrl::of(&url);
        let url = resolve_lock_url(&url, None, &mut checksum).await?;

        Ok(PlatformInfo {
            url: Some(url),
            download_url,
            checksum,
            size: None,
            url_api: None,
            conda_deps: None,
            ..Default::default()
        })
    }
}

/// The file in a Go install, beside mise's other records of it, that lists
/// what its archive brought: every file, link and directory, by its path
/// below the install, one a line.
pub(crate) const ARCHIVE_FILES: &str = ".mise-go-files";

/// Lists what the archive unpacked in `install` brought, in
/// [`ARCHIVE_FILES`], before it is moved into place, where `go install`
/// could add to it.
fn write_archive_files(install: &Path) -> Result<()> {
    // A `go` the archive has as a link could lead anywhere.
    if !std::fs::symlink_metadata(install)?.is_dir() {
        bail!("{} is not a directory", install.display());
    }
    // Replace whatever the archive has by that name, and write without
    // following a link it might be.
    let list = install.join(ARCHIVE_FILES);
    if let Ok(meta) = std::fs::symlink_metadata(&list) {
        if meta.is_dir() {
            file::remove_all(&list)?;
        } else {
            file::remove_file(&list)?;
        }
    }
    let mut paths = Vec::new();
    for entry in walkdir::WalkDir::new(install)
        .min_depth(1)
        .follow_links(false)
        .sort_by_file_name()
    {
        let entry = entry?;
        paths.push(slash_path(entry.path().strip_prefix(install)?));
    }
    paths.push(String::new());
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&list)?;
    std::io::Write::write_all(&mut out, paths.join("\n").as_bytes())?;
    Ok(())
}

fn slash_path(path: &Path) -> String {
    path.components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// `key` as `go` would get it: from the config's `[env]`, when it has been
/// resolved, from the environment mise started in, or from the file
/// `go env -w` writes.
fn go_env(key: &str) -> Option<String> {
    configured_env(key).or_else(|| {
        let file = match configured_env("GOENV") {
            Some(off) if off == "off" => return None,
            Some(file) => PathBuf::from(file),
            None => go_config_dir()?.join("go").join("env"),
        };
        persisted_go_env(&file::read_to_string(file).ok()?, key)
    })
}

/// `key` in the environment a `go` mise runs gets: the config's `[env]`,
/// when it has been resolved, over the environment mise started in, unless
/// `[env]` unsets it.
fn configured_env(key: &str) -> Option<String> {
    let config = crate::config::Config::maybe_get();
    if let Some(results) = config.as_ref().and_then(|c| c.env_results_cached()) {
        if let Some((value, _)) = results.env.get(key) {
            return Some(value.clone()).filter(|value| !value.is_empty());
        }
        if results.env_remove.contains(key) {
            return None;
        }
    }
    env::PRISTINE_ENV
        .get(key)
        .cloned()
        .filter(|value| !value.is_empty())
}

/// Go's `os.UserConfigDir()`, under which `go env -w` keeps its file, in
/// the environment a `go` mise runs gets.
fn go_config_dir() -> Option<PathBuf> {
    let home = || configured_env("HOME").map(PathBuf::from);
    if cfg!(target_os = "macos") {
        return Some(home()?.join("Library/Application Support"));
    }
    // Go uses no file when XDG_CONFIG_HOME is relative.
    match configured_env("XDG_CONFIG_HOME") {
        Some(dir) if Path::new(&dir).is_absolute() => Some(PathBuf::from(dir)),
        Some(_) => None,
        None => Some(home()?.join(".config")),
    }
}

/// `key` in a file `go env -w` wrote: one `KEY=value` a line.
fn persisted_go_env(body: &str, key: &str) -> Option<String> {
    body.lines()
        .filter_map(|line| line.split_once('='))
        .filter(|(k, _)| k.trim() == key)
        .map(|(_, value)| value.trim().to_string())
        .next_back()
        .filter(|value| !value.is_empty())
}

/// `path` with every link resolved, as far as it exists: a directory that
/// is yet to be made is resolved through its nearest existing parent.
fn resolve_path(path: &Path) -> PathBuf {
    let mut existing = path;
    let mut rest = Vec::new();
    loop {
        if let Ok(resolved) = std::fs::canonicalize(existing) {
            return rest.iter().rev().fold(resolved, |p, name| p.join(name));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name);
                existing = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Whether `path`, an absolute path, is `install` or inside it once links
/// on either side are resolved: a version link such as `installs/go/1`
/// leads into the install it points at.
fn leads_into(path: &Path, install: &Path) -> bool {
    path.is_absolute() && resolve_path(path).starts_with(resolve_path(install))
}

/// Whether mise sets `GOBIN` to the active Go install's `bin`: with
/// `go.set_gobin = true`, or when it is unset and `GOBIN` is not already set.
fn sets_gobin(settings: &Settings) -> bool {
    match settings.go.set_gobin {
        Some(set) => set,
        None => !env::PRISTINE_ENV.contains_key("GOBIN"),
    }
}

/// Unpack a Go archive, a zip when `zip`, into `install_path`: its files are
/// all under `go/`, which becomes the install.
fn unpack(
    archive: &Path,
    install_path: &Path,
    zip: bool,
    pr: Option<&dyn SingleReport>,
) -> jdx_err::Result<()> {
    let tmp_extract_path = tempdir_in(install_path.parent().unwrap())?;
    if zip {
        file::unzip(archive, tmp_extract_path.path(), &Default::default())?;
    } else {
        file::untar(
            archive,
            tmp_extract_path.path(),
            ExtractionFormat::TarGz,
            &ExtractOptions {
                pr,
                ..Default::default()
            },
        )?;
    }
    let unpacked = tmp_extract_path.path().join("go");
    write_archive_files(&unpacked)?;
    file::remove_all(install_path)?;
    file::rename(unpacked, install_path)?;
    Ok(())
}

/// A `toolchain` version: a fully-qualified Go release `major.minor.patch` (e.g.
/// `1.22.5`). Go toolchain names always carry the patch (`go1.22.5`, never `go1.22`),
/// and pre-releases are excluded from resolution, so anything else is not used as an exact
/// pin.
fn is_go_toolchain_version(v: &str) -> bool {
    regex!(r"^[0-9]+\.[0-9]+\.[0-9]+$").is_match(v)
}

/// Value of the first `<keyword> <value>` directive, ignoring `//` line comments.
///
/// `go.mod` and `go.work` share this line-oriented directive grammar, so one reader serves
/// both files.
fn directive_value(body: &str, keyword: &str) -> Option<String> {
    body.lines().find_map(|line| {
        let line = line.split("//").next().unwrap_or("");
        let mut parts = line.split_whitespace();
        if parts.next() == Some(keyword) {
            parts.next().map(|s| s.to_string())
        } else {
            None
        }
    })
}

/// The toolchain a `go.mod` or `go.work` names, when it is a real, fully-qualified release.
///
/// That is the `toolchain goX.Y.Z` line or, when the file has no `toolchain` line at all,
/// an exact `go X.Y.Z` line. Go reads the two the same way: "a `go.mod` that says
/// `go 1.21.0` with no `toolchain` line is interpreted as if it had a `toolchain go1.21.0`
/// line". `go mod tidy` and `go get` therefore delete a `toolchain` line that matches the
/// `go` line, so the exact `go` line is often the only place the version is written.
///
/// Go itself treats either line as a minimum and runs a newer local toolchain when there is
/// one, so mise reading them as exact versions is an exception to its rule against minimum
/// versions. It is made because the `go` command writes its own version into these lines
/// (`go mod init`, `go get`, `go work init`), so they record the Go the project was last
/// developed with. A `go X.Y` line without a patch names no release and is not read this way.
fn toolchain_directive(body: &str) -> Option<String> {
    match directive_value(body, "toolchain") {
        Some(toolchain) => toolchain
            .strip_prefix("go")
            .map(|s| s.to_string())
            .filter(|v| is_go_toolchain_version(v)),
        None => directive_value(body, "go").filter(|v| is_go_toolchain_version(v)),
    }
}

/// How `GOWORK` picks the workspace, mirroring the `go` command.
enum GoWorkspace {
    /// `GOWORK=off`: there is no workspace, so `go.mod` decides and any `go.work` lying
    /// around is not Go's workspace file either.
    Off,
    /// `GOWORK=<absolute file>`: this file is the workspace, wherever it lives.
    File(PathBuf),
    /// The default (`auto`, empty, or unset): search upwards for a `go.work`.
    Search,
}

fn go_workspace() -> GoWorkspace {
    match env::var("GOWORK").as_deref() {
        Ok("off") => GoWorkspace::Off,
        Ok("" | "auto") | Err(_) => GoWorkspace::Search,
        // Go requires an explicit `GOWORK` to be absolute and refuses to run otherwise
        // ("go: invalid GOWORK: not an absolute path"). A relative value therefore names no
        // workspace at all, so mise ignores it rather than honouring a setting that would
        // stop `go` from running. Go does not require a `.work` suffix, and neither does
        // this -- and it does not require the file to exist either: the workspace is
        // selected first, and only reading it fails.
        Ok(explicit) if Path::new(explicit).is_absolute() => {
            GoWorkspace::File(PathBuf::from(explicit))
        }
        Ok(_) => GoWorkspace::Search,
    }
}

/// Whether `path` is the workspace file `GOWORK` names.
///
/// Compared by canonical path so two spellings of one file -- a symlinked checkout, a path
/// through `..` -- do not read as different workspaces. A `GOWORK` naming a file that does
/// not exist canonicalizes to nothing and so matches nothing, which is the intent: the
/// workspace is real as far as selection goes, but no file mise reads is it.
fn is_named_workspace(path: &Path, named: &Path) -> bool {
    match (path.canonicalize(), named.canonicalize()) {
        (Ok(path), Ok(named)) => path == named,
        _ => false,
    }
}

/// The `go.work` that puts `go_mod` in workspace mode, if there is one.
///
/// Workspace mode is not a merge: the `go` command "consults the `toolchain` and `go` lines
/// in the current workspace's `go.work` file or, when there is no workspace, the main
/// module's `go.mod` file". A member module's own directives are not consulted at all, so a
/// `go.mod` under a workspace is not a version source for mise either. Without this, a
/// member module nearer the working directory would outrank the workspace above it, and
/// mise would activate a different toolchain from the one `go` selects.
///
/// Go looks for the workspace by walking up from the working directory. mise only ever
/// reads config files at or above the working directory, so walking up from the `go.mod`
/// reaches the same `go.work`, and stops at the same ceiling as the rest of mise's config
/// discovery.
fn go_workspace_file(go_mod: &Path) -> Option<PathBuf> {
    match go_workspace() {
        GoWorkspace::Off => None,
        // Naming a workspace is what turns workspace mode on, whether or not the file is
        // there. `go` selects it the same way and only fails later, when it reads it.
        GoWorkspace::File(named) => Some(named),
        GoWorkspace::Search => file::all_dirs(go_mod.parent()?, &env::MISE_CEILING_PATHS)
            .ok()?
            .into_iter()
            .map(|dir| dir.join("go.work"))
            .find(|p| p.is_file()),
    }
}

/// Whether a discovered `go.work` is the workspace Go would actually use.
///
/// mise finds config files by walking up from the working directory, which is also how Go
/// finds a workspace -- but only when `GOWORK` leaves it to that search. `GOWORK=off` means
/// a `go.work` in the tree is just a file, and `GOWORK=<file>` means some *other* `go.work`
/// is the workspace. Reading a discovered file in either case would pin the toolchain from a
/// workspace the `go` command is ignoring.
///
/// A `GOWORK=<file>` outside the directories mise reads is never discovered, so mise selects
/// no version rather than the wrong one; pin it in `mise.toml` if that is your setup.
fn is_active_workspace(go_work: &Path) -> bool {
    match go_workspace() {
        GoWorkspace::Off => false,
        GoWorkspace::File(named) => is_named_workspace(go_work, &named),
        GoWorkspace::Search => true,
    }
}

/// Parse a `go.work` file into a Go version request for idiomatic version resolution.
///
/// A workspace's `go.work` decides the toolchain for every module in it: the `go` command
/// "consults the `toolchain` and `go` lines in the current workspace's `go.work` file or,
/// when there is no workspace, the main module's `go.mod` file". In workspace mode the
/// member modules' own directives are not consulted at all, so reading `go.mod` there
/// answers a question Go never asks.
///
/// Only the toolchain is read: a `toolchain goX.Y.Z` line, or the exact `go X.Y.Z` line that
/// implies one (see [`toolchain_directive`]). A `go X.Y` line names no release, and unlike
/// in `go.mod` it was never read, so `ignore_minimums` has nothing to switch off here.
///
/// Returns an empty string when there is no usable `toolchain` line, so the caller skips
/// the file rather than erroring or pinning a wrong version.
fn parse_gowork(body: &str) -> String {
    toolchain_directive(body).unwrap_or_default()
}

/// Parse a `go.mod` file into a Go version request for idiomatic version resolution.
///
/// mise reads the module's toolchain as an exact version: a `toolchain goX.Y.Z` line, or
/// the exact `go X.Y.Z` line that implies one when there is no `toolchain` line (see
/// [`toolchain_directive`]).
///
/// Any other `go` line, such as `go X.Y`, declares only the *minimum* Go version the module
/// is compatible with and names no release. That is a consumer compatibility floor, the
/// same kind of declaration as `package.json`'s `engines` field, which mise ignores.
///
/// Returns an empty string when no usable version is found (malformed, pre-release, or
/// missing directive) so the caller skips the file rather than erroring or pinning a
/// wrong version.
fn parse_gomod(body: &str) -> String {
    toolchain_directive(body).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::settings::SettingsPartial;
    use crate::platform::Platform;
    use crate::toolset::ToolSource;
    use confique::Layer;
    use indoc::indoc;
    use pretty_assertions::assert_eq;

    #[test]
    fn artifacts_are_listed_only_from_the_default_mirror() {
        let _guard = crate::test::SettingsGuard::lock();
        Settings::reset(Some(SettingsPartial::empty()));
        let backend = GoPlugin::new();
        let request = ToolRequest::new(backend.ba().clone(), "1.26.8", ToolSource::Unknown)
            .expect("valid go request");
        let tv = ToolVersion::new(request, "1.26.8".to_string());
        assert!(backend.lists_artifacts(&tv));
        let mut settings = SettingsPartial::empty();
        settings.go.download_mirror = Some("https://corp.example/go".to_string());
        Settings::reset(Some(settings));
        assert!(!backend.lists_artifacts(&tv));
    }

    /// Checked only while `go install` cannot write into the install.
    #[test]
    fn install_trees_are_checked_only_with_gobin_outside_the_install() {
        let _guard = crate::test::SettingsGuard::lock();
        let backend = GoPlugin::new();
        let request = ToolRequest::new(backend.ba().clone(), "1.26.8", ToolSource::Unknown)
            .expect("valid go request");
        let tv = ToolVersion::new(request, "1.26.8".to_string());
        for (set_gobin, set_gopath, checked) in [
            (Some(true), None, false),
            (Some(false), None, true),
            (Some(false), Some(true), false),
        ] {
            let mut settings = SettingsPartial::empty();
            settings.go.set_gobin = set_gobin;
            settings.go.set_gopath = set_gopath;
            Settings::reset(Some(settings));
            assert_eq!(
                backend.install_tree_unchecked(&tv).is_none(),
                checked,
                "set_gobin = {set_gobin:?}, set_gopath = {set_gopath:?}"
            );
            // The tree is recorded either way.
            assert!(backend.install_tree_skipped(&tv).is_none());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_path_leads_into_the_install_through_links() {
        let dir = tempfile::tempdir().unwrap();
        let install = dir.path().join("installs/go/1.23.4");
        std::fs::create_dir_all(install.join("bin")).unwrap();
        std::os::unix::fs::symlink(&install, dir.path().join("installs/go/1")).unwrap();
        for path in [
            install.join("bin"),
            dir.path().join("installs/go/1/bin"),
            // Not made yet: resolved through the parent that exists.
            dir.path().join("installs/go/1/gopath/bin"),
            dir.path().join("installs/go/1.23.4/../1.23.4/bin"),
        ] {
            assert!(leads_into(&path, &install), "{}", path.display());
        }
        for path in [
            dir.path().join("gobin"),
            dir.path().join("installs/go/1.23"),
        ] {
            assert!(!leads_into(&path, &install), "{}", path.display());
        }
        assert!(!leads_into(Path::new("bin"), &install));
    }

    #[test]
    fn what_the_archive_did_not_bring_is_kept_from_a_reinstall() {
        let backend = GoPlugin::new();
        let request = ToolRequest::new(backend.ba().clone(), "1.23.4", ToolSource::Unknown)
            .expect("valid go request");
        let mut tv = ToolVersion::new(request, "1.23.4".to_string());
        let dir = tempfile::tempdir().unwrap();
        let install = dir.path();
        tv.install_path = Some(install.to_path_buf());
        let write = |path: &str| {
            std::fs::create_dir_all(install.join(path).parent().unwrap()).unwrap();
            std::fs::write(install.join(path), "").unwrap();
        };
        for path in [
            "bin/go",
            "bin/gofmt",
            "misc/README",
            "pkg/tool/x",
            "VERSION",
        ] {
            write(path);
        }
        // An install from before the list is all kept.
        assert!(backend.install_tree_kept_files(&tv).is_some());
        write_archive_files(install).unwrap();
        // mise's records, written after the list, are not kept; a directory
        // of the same name is.
        write(".mise-install.toml");
        assert_eq!(backend.install_tree_kept_files(&tv), None);
        // A changed archive file is not kept, so a reinstall repairs it.
        std::fs::write(install.join("VERSION"), "changed").unwrap();
        std::fs::remove_file(install.join("misc/README")).unwrap();
        assert_eq!(backend.install_tree_kept_files(&tv), None);
        for path in [
            "bin/gopls",
            "misc/bin/gopls",
            "pkg/gopath/pkg/mod/x",
            ".mise-tools/x",
            ".mise.checksum/x",
        ] {
            write(path);
        }
        assert_eq!(
            backend.install_tree_kept_files(&tv).as_deref(),
            Some(".mise-tools, .mise.checksum, bin/gopls, misc/bin, pkg/gopath")
        );
        for i in 0..3 {
            write(&format!("bin/tool{i}"));
        }
        assert_eq!(
            backend.install_tree_kept_files(&tv).as_deref(),
            Some(".mise-tools, .mise.checksum, bin/gopls, bin/tool0, bin/tool1 and 3 more")
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_list_replaces_a_link_the_archive_has_by_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let unpacked = dir.path().join("go");
        std::fs::create_dir_all(unpacked.join("bin")).unwrap();
        std::fs::write(unpacked.join("bin/go"), "").unwrap();
        let outside = dir.path().join("outside");
        std::fs::write(&outside, "kept").unwrap();
        std::os::unix::fs::symlink(&outside, unpacked.join(ARCHIVE_FILES)).unwrap();
        write_archive_files(&unpacked).unwrap();
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "kept");
        assert_eq!(
            std::fs::read_to_string(unpacked.join(ARCHIVE_FILES)).unwrap(),
            "bin\nbin/go\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn no_list_is_written_through_a_go_that_is_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(outside.join(ARCHIVE_FILES)).unwrap();
        std::fs::write(outside.join(ARCHIVE_FILES).join("x"), "kept").unwrap();
        std::os::unix::fs::symlink(&outside, dir.path().join("go")).unwrap();
        assert!(write_archive_files(&dir.path().join("go")).is_err());
        assert_eq!(
            std::fs::read_to_string(outside.join(ARCHIVE_FILES).join("x")).unwrap(),
            "kept"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_list_that_is_not_a_file_is_not_read() {
        let backend = GoPlugin::new();
        let request = ToolRequest::new(backend.ba().clone(), "1.23.4", ToolSource::Unknown)
            .expect("valid go request");
        let mut tv = ToolVersion::new(request, "1.23.4".to_string());
        let dir = tempfile::tempdir().unwrap();
        tv.install_path = Some(dir.path().to_path_buf());
        nix::unistd::mkfifo(
            &dir.path().join(ARCHIVE_FILES),
            nix::sys::stat::Mode::S_IRWXU,
        )
        .unwrap();
        assert!(backend.install_tree_kept_files(&tv).is_some());
    }

    #[test]
    fn go_env_w_values_are_read_from_its_file() {
        let body = "GOPATH=/a\nGOBIN = /b \nGOPATH=/c\nGOPRIVATE=\n";
        assert_eq!(persisted_go_env(body, "GOPATH").as_deref(), Some("/c"));
        assert_eq!(persisted_go_env(body, "GOBIN").as_deref(), Some("/b"));
        assert_eq!(persisted_go_env(body, "GOPRIVATE"), None);
        assert_eq!(persisted_go_env(body, "GOROOT"), None);
    }

    #[test]
    fn test_lock_info_url_has_no_mirror_credentials() {
        let _guard = crate::test::SettingsGuard::lock();
        let mut settings = SettingsPartial::empty();
        // merge mode does not download the archive for its checksum
        settings.lockfile_mode = Some("merge".to_string());
        settings.go.download_mirror = Some("https://ci:token@corp.example/go".to_string());
        settings.go.skip_checksum = Some(true);
        Settings::reset(Some(settings));

        let backend = GoPlugin::new();
        let request = ToolRequest::new(backend.ba().clone(), "1.26.8", ToolSource::Unknown)
            .expect("valid go request");
        let tv = ToolVersion::new(request, "1.26.8".to_string());
        let target = PlatformTarget::new(Platform::parse("linux-x64").unwrap());
        let info = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(backend.resolve_lock_info(&tv, &target))
            .unwrap();

        assert_eq!(
            info.url.as_deref(),
            Some("https://corp.example/go/go1.26.8.linux-amd64.tar.gz")
        );
    }

    #[test]
    fn test_skip_checksum_download_drops_an_old_lock_url_login() {
        let _guard = crate::test::SettingsGuard::lock();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut server = runtime.block_on(mockito::Server::new_async());
        let backend = GoPlugin::new();
        let request = ToolRequest::new(backend.ba().clone(), "1.26.8", ToolSource::Unknown)
            .expect("valid go request");
        let mut tv = ToolVersion::new(request, "1.26.8".to_string());
        let mirror = format!(
            "http://ci:token@{}/go-skip-checksum-{}",
            server.host_with_port(),
            std::process::id()
        );
        let mut settings = SettingsPartial::empty();
        settings.go.download_mirror = Some(mirror);
        settings.go.skip_checksum = Some(true);
        Settings::reset(Some(settings));

        let tarball_url = runtime
            .block_on(backend.get_tarball_url(&tv, &PlatformTarget::from_current()))
            .unwrap()
            .unwrap();
        let path = url::Url::parse(&tarball_url).unwrap().path().to_string();
        let archive = server.mock("GET", path.as_str()).with_body("go").create();
        // An older mise recorded the mirror's login in mise.lock.
        tv.lock_platforms.insert(
            backend.get_platform_key(),
            PlatformInfo {
                url: Some(tarball_url.clone()),
                ..Default::default()
            },
        );

        runtime
            .block_on(backend.download(&mut tv, &crate::ui::progress_report::QuietReport::new()))
            .unwrap();

        archive.assert();
        assert_eq!(
            tv.lock_platforms[&backend.get_platform_key()].url,
            Some(lock_url(&tarball_url))
        );
        assert!(!lock_url(&tarball_url).contains("token"));
    }

    #[tokio::test]
    async fn test_loongarch64_tarball_uses_go_arch_name() {
        let backend = GoPlugin::new();
        let request = ToolRequest::new(backend.ba().clone(), "1.26.8", ToolSource::Unknown)
            .expect("valid go request");
        let tv = ToolVersion::new(request, "1.26.8".to_string());
        let target = PlatformTarget::new(Platform::parse("linux-loongarch64").unwrap());

        let url = backend
            .get_tarball_url(&tv, &target)
            .await
            .unwrap()
            .unwrap();

        assert!(url.ends_with("/go1.26.8.linux-loong64.tar.gz"));
    }

    #[test]
    fn test_parse_gomod() {
        // a fully-qualified `toolchain` pin is used
        assert_eq!(
            parse_gomod(indoc! {r#"
                module example.com/m
                go 1.22
                toolchain go1.22.5
            "#}),
            "1.22.5"
        );
        // a `toolchain` pin with no `go` directive is still usable
        assert_eq!(parse_gomod("toolchain go1.22.0\n"), "1.22.0");
        // inline `//` comments and extra whitespace are ignored
        assert_eq!(
            parse_gomod("toolchain   go1.20.3   // set by go mod tidy\n"),
            "1.20.3"
        );
        // an exact `go` line with no `toolchain` line implies `toolchain go1.27.1`, which
        // is the shape `go mod tidy` leaves when the two lines match
        assert_eq!(
            parse_gomod(indoc! {r#"
                module example.com/m
                go 1.27.1
            "#}),
            "1.27.1"
        );
        assert_eq!(
            parse_gomod("go   1.20.3   // set by go mod init\n"),
            "1.20.3"
        );
        // no version directive -> empty (file skipped)
        assert_eq!(parse_gomod("module example.com/m\n"), "");
    }

    /// A `go` line that is only a minimum names no release, so it is not read. The toolchain,
    /// explicit or implied by an exact `go` line, is.
    #[test]
    fn test_parse_gomod_ignores_minimum_go_directive() {
        assert_eq!(parse_gomod("go 1.21\n"), "");
        assert_eq!(parse_gomod("go 1.21.4\n"), "1.21.4");
        assert_eq!(parse_gomod("go 1.21\ntoolchain default\n"), "");
        assert_eq!(parse_gomod("go 1.21.4\ntoolchain default\n"), "");
        assert_eq!(parse_gomod("go 1.21\ntoolchain go1.21.4\n"), "1.21.4");
        assert_eq!(parse_gomod("toolchain go1.21.4\n"), "1.21.4");
        assert_eq!(parse_gomod("go   1.20   // set by go mod tidy\n"), "");
        assert_eq!(parse_gomod("go 1.22rc1\n"), "");
        assert_eq!(parse_gomod("go 1.21\ntoolchain go1.21rc1\n"), "");
        assert_eq!(parse_gomod("go 1.22\ntoolchain go1.22\n"), "");
        assert_eq!(parse_gomod("go 1\n"), "");
    }

    #[test]
    fn test_parse_gowork() {
        // the `toolchain` pin is what a workspace declares, and the `use` block around it
        // does not get in the way
        assert_eq!(
            parse_gowork(indoc! {r#"
                go 1.24.0

                toolchain go1.24.3

                use (
                    ./api
                    ./worker
                )
            "#}),
            "1.24.3"
        );
        // inline `//` comments and extra whitespace are ignored
        assert_eq!(
            parse_gowork("toolchain   go1.24.3   // set by go work use\n"),
            "1.24.3"
        );
        // without a `toolchain` line, an exact `go` line implies `toolchain go1.24.0`, as
        // it does in `go.mod`. `go work init` writes this shape.
        assert_eq!(parse_gowork("go 1.24.0\n"), "1.24.0");
        // a `go X.Y` line names no release
        assert_eq!(parse_gowork("go 1.24\n"), "");
        // `godebug` shares the `go` prefix but is a different directive
        assert_eq!(parse_gowork("godebug default=go1.24\n"), "");
        // a toolchain that is not a real, fully-qualified toolchain name is not a pin, and
        // with a `toolchain` line present the `go` line implies nothing
        assert_eq!(parse_gowork("go 1.24.0\ntoolchain default\n"), "");
        assert_eq!(parse_gowork("go 1.24.0\ntoolchain go1.24\n"), "");
        assert_eq!(parse_gowork("go 1.24.0\ntoolchain go1.24rc1\n"), "");
        // an empty or directive-less file is skipped
        assert_eq!(parse_gowork(""), "");
        assert_eq!(parse_gowork("use ./api\n"), "");
    }
}
