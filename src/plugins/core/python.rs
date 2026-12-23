use crate::args::BackendArg;
use crate::backend::options::BackendOptions;
use crate::backend::platform_target::PlatformTarget;
use crate::backend::static_helpers::fetch_checksum_from_shasums;
use crate::backend::static_helpers::is_not_found;
use crate::backend::static_helpers::lock_checksum;
use crate::backend::{Backend, VersionCacheManager, VersionInfo};
use crate::cache::{CacheManager, CacheManagerBuilder};
use crate::cmd::CmdLineRunner;
use crate::config::config_file::{is_ignored, is_project_dir_trusted, project_dir_trust_hint};
use crate::config::{CompilePurpose, Config, Settings, SettingsExt};
use crate::file::{ExtractOptions, ExtractionFormat, display_path};
use crate::git::{CloneOptions, Git};
use crate::http::{HTTP, HTTP_FETCH};
use crate::install_context::InstallContext;
use crate::lockfile::{PlatformInfo, ProvenanceType};
use crate::platform::Platform;
use crate::toolset::{ToolOptionSource, ToolRequest, ToolVersion, ToolVersionOptions, Toolset};
use crate::ui::progress_report::SingleReport;
use crate::{Result, lock_file::LockFile};
use crate::{dirs, file, plugins, sysconfig, versions_host};
use async_trait::async_trait;
use eyre::{bail, eyre};
use itertools::Itertools;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock as Lazy;
use std::sync::{Arc, OnceLock};
use tokio::sync::Mutex;
use versions::Versioning;
use xx::regex;

const ATTESTATION_HELP: &str = "To disable attestation verification, set MISE_PYTHON_GITHUB_ATTESTATIONS=false\n\
    or add `python.github_attestations = false` under [settings] in mise.toml";
const PBS_RELEASE_DOWNLOAD_URL: &str =
    "https://github.com/astral-sh/python-build-standalone/releases/download/";
/// PyPy's own release index. python-build-standalone ships CPython only, so this is where the
/// precompiled path has to look for a `pypy*` version.
const PYPY_VERSIONS_URL: &str = "https://downloads.python.org/pypy/versions.json";

/// One entry of PyPy's `versions.json`. Only the fields mise uses are modeled.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct PypyRelease {
    pypy_version: String,
    python_version: String,
    #[serde(default)]
    date: Option<String>,
    files: Vec<PypyFile>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct PypyFile {
    filename: String,
    arch: String,
    platform: String,
    download_url: String,
}

#[derive(Debug)]
pub(crate) struct PythonPlugin {
    ba: Arc<BackendArg>,
}

#[derive(Debug, Clone, Copy)]
struct PythonOptions<'a> {
    values: BackendOptions<'a>,
}

impl<'a> PythonOptions<'a> {
    fn new(raw: &'a ToolVersionOptions) -> Self {
        Self {
            values: BackendOptions::new(raw),
        }
    }

    fn patch_sysconfig(&self) -> bool {
        self.values.bool_with_default("patch_sysconfig", true)
    }

    fn virtualenv(&self) -> Option<&'a str> {
        self.values.str("virtualenv")
    }

    fn lockfile_options(&self) -> BTreeMap<String, String> {
        let mut opts = BTreeMap::new();
        if !self.patch_sysconfig() {
            opts.insert("patch_sysconfig".into(), "false".into());
        }
        opts
    }
}

pub(crate) fn python_path(tv: &ToolVersion) -> PathBuf {
    if cfg!(windows) {
        tv.install_path().join("python.exe")
    } else {
        tv.install_path().join("bin/python")
    }
}

/// Create the conventional `python3` entry next to `python.exe` on Windows.
///
/// The python-build-standalone Windows archives only ship `python.exe`, while
/// cross-platform scripts commonly invoke `python3`. Keeping the alias inside
/// the install directory lets normal PATH and shim discovery handle it just
/// like an upstream executable.
#[cfg(windows)]
fn install_python3_windows(tv: &ToolVersion) -> Result<()> {
    let python_exe = tv.install_path().join("python.exe");
    let python3_exe = tv.install_path().join("python3.exe");

    file::remove_all(&python3_exe)?;
    match std::fs::hard_link(&python_exe, &python3_exe) {
        Ok(()) => Ok(()),
        Err(e) => {
            debug!(
                "python: hardlink {python_exe} as {python3_exe} failed ({e}); copying executable",
                python_exe = python_exe.display(),
                python3_exe = python3_exe.display(),
            );
            std::fs::copy(&python_exe, &python3_exe)?;
            Ok(())
        }
    }
}

/// Create `pip.cmd`/`pip3.cmd` wrappers next to `python.exe` on Windows.
///
/// python-build-standalone Windows archives ship pip only as a site-packages
/// module — there is no `Scripts\pip.exe` launcher (upstream quirk), and
/// `python -m pip install --upgrade pip` is a no-op while pip is current, so
/// the launcher never appears on its own. Like the synthesized `python3.exe`
/// above, keeping the wrappers inside the install root lets normal PATH and
/// shim discovery handle them. Delegating to `python -m pip` means the
/// wrappers always dispatch to the pip currently in site-packages, so they
/// never go stale even if the user later reinstalls pip itself.
#[cfg(windows)]
fn install_pip_wrappers_windows(tv: &ToolVersion) -> Result<()> {
    // if a real pip launcher ever ships, prefer it over synthesizing wrappers
    if tv.install_path().join("Scripts").join("pip.exe").exists() {
        return Ok(());
    }
    // CRLF endings per batch-file convention; no trailing `exit /b` needed —
    // cmd returns the errorlevel of the script's last command.
    const WRAPPER: &str = "@echo off\r\n\"%~dp0python.exe\" -m pip %*\r\n";
    for name in ["pip.cmd", "pip3.cmd"] {
        file::write(tv.install_path().join(name), WRAPPER)?;
    }
    Ok(())
}

/// Sort key for Python versions that handles miniconda's two versioning schemes correctly.
///
/// Miniconda has two formats:
/// - Old format: `miniconda3-{conda_version}` (e.g., `miniconda3-3.16.0`, `miniconda3-4.7.12`)
/// - New format: `miniconda3-{python_version}-{conda_version}` (e.g., `miniconda3-3.7-4.8.2`)
///
/// Returns a tuple for sorting: (distro_priority, prefix_order, is_not_latest, conda_version, python_version)
/// distro_priority: 0 = other distros, 1 = miniconda, 2 = CPython (bare version numbers)
fn python_version_sort_key(
    version: &str,
) -> (u8, u8, bool, Option<Versioning>, Option<Versioning>) {
    // Check if this is a miniconda version and get prefix order
    let (prefix_order, version_part) = if let Some(v) = version.strip_prefix("miniconda3-") {
        (2u8, v)
    } else if let Some(v) = version.strip_prefix("miniconda2-") {
        (1u8, v)
    } else if let Some(v) = version.strip_prefix("miniconda-") {
        (0u8, v)
    } else {
        // Not miniconda - put other distros first (0), CPython (digit-starting) last (2)
        let starts_with_digit = regex!(r"^\d").is_match(version);
        return (if starts_with_digit { 2 } else { 0 }, 0, false, None, None);
    };

    // Handle "latest" specially - put first in each miniconda group
    if version_part == "latest" {
        return (1, prefix_order, false, None, None);
    }

    // Parse miniconda version: old format vs new format
    // Old format has no dash in version part: "3.16.0"
    // New format has dash separating python and conda: "3.7-4.8.2"
    let (conda_version, python_version) = if let Some(dash_pos) = version_part.find('-') {
        // New format: "3.7-4.8.2" -> python=3.7, conda=4.8.2
        let python = &version_part[..dash_pos];
        let conda = &version_part[dash_pos + 1..];
        (Versioning::new(conda), Versioning::new(python))
    } else {
        // Old format: "3.16.0" -> conda=3.16.0, no python version
        (Versioning::new(version_part), None)
    };

    (1, prefix_order, true, conda_version, python_version)
}

impl PythonPlugin {
    pub(crate) fn new() -> Self {
        let ba = Arc::new(plugins::core::new_backend_arg("python"));
        Self { ba }
    }

    fn python_build_path(&self) -> PathBuf {
        self.ba.cache_path().join("pyenv")
    }
    fn python_build_bin(&self) -> PathBuf {
        self.python_build_path()
            .join("plugins/python-build/bin/python-build")
    }
    fn lock_pyenv(&self) -> Result<fslock::LockFile> {
        LockFile::new(&self.python_build_path())
            .with_callback(|l| {
                trace!("install_or_update_pyenv {}", l.display());
            })
            .lock()
    }
    fn install_or_update_python_build(&self, ctx: Option<&InstallContext>) -> eyre::Result<()> {
        ensure_not_windows()?;
        let _lock = self.lock_pyenv();
        if self.python_build_bin().exists() {
            self.update_python_build()
        } else {
            self.install_python_build(ctx)
        }
    }
    fn install_python_build(&self, ctx: Option<&InstallContext>) -> eyre::Result<()> {
        if self.python_build_bin().exists() {
            return Ok(());
        }
        let python_build_path = self.python_build_path();
        debug!("Installing python-build to {}", python_build_path.display());
        file::remove_all(&python_build_path)?;
        file::create_dir_all(self.python_build_path().parent().unwrap())?;
        let git = Git::new(self.python_build_path());
        let pr = ctx.map(|ctx| ctx.pr.as_ref());
        let mut clone_options = CloneOptions::default();
        if let Some(pr) = pr {
            clone_options = clone_options.pr(pr);
        }
        git.clone(&Settings::get().python.pyenv_repo, clone_options)?;
        Ok(())
    }
    fn update_python_build(&self) -> eyre::Result<()> {
        // TODO: do not update if recently updated
        debug!(
            "Updating python-build in {}",
            self.python_build_path().display()
        );
        let pyenv_path = self.python_build_path();
        let git = Git::new(pyenv_path.clone());
        match plugins::core::run_fetch_task_with_timeout(move || git.update(None)) {
            Ok(_) => Ok(()),
            Err(err) => {
                warn!(
                    "failed to update python-build repo ({}), attempting self-repair by recloning",
                    err
                );
                // The cached pyenv repo can get corrupted (e.g. unable to read sha1 file).
                // Repair by removing the cache and performing a fresh clone.
                file::remove_all(&pyenv_path)?;
                // Safe to reinstall without a context; progress reporting is optional here.
                self.install_python_build(None)
            }
        }
    }
    fn python_build_definition_created_at(&self) -> eyre::Result<BTreeMap<String, String>> {
        git_python_build_definition_created_at(&self.python_build_path())
    }

    /// Runs `python-build --definitions` from the pyenv clone, cloning or updating it first.
    async fn list_python_build_definitions(&self) -> eyre::Result<Vec<VersionInfo>> {
        self.install_or_update_python_build(None)?;
        let python_build_bin = self.python_build_bin();
        let python_build_str = python_build_bin.to_string_lossy().to_string();
        let definition_created_at = self
            .python_build_definition_created_at()
            .inspect_err(|err| debug!("failed to get python-build definition timestamps: {err:#}"))
            .unwrap_or_default();
        plugins::core::run_fetch_task_with_timeout_async(async move || {
            let output = crate::cmd::cmd_read_async_inherited_env(
                &python_build_str,
                &["--definitions"],
                std::iter::empty::<(&str, &std::ffi::OsStr)>(),
            )
            .await?;
            Ok(python_build_version_infos(output.split('\n').map(|s| {
                VersionInfo {
                    version: s.to_string(),
                    created_at: definition_created_at.get(s).cloned(),
                    ..Default::default()
                }
            })))
        })
        .await
    }

    async fn fetch_precompiled_remote_versions(
        &self,
    ) -> eyre::Result<&Vec<(String, String, String)>> {
        static PRECOMPILED_CACHE: Lazy<CacheManager<Vec<(String, String, String)>>> =
            Lazy::new(|| {
                CacheManagerBuilder::new(dirs::CACHE.join("python").join("precompiled.msgpack.z"))
                    .with_fresh_duration(Settings::get().fetch_remote_versions_cache())
                    .with_cache_key(python_precompiled_platform())
                    .build()
            });
        PRECOMPILED_CACHE
            .get_or_try_init_async(async || {
                let settings = Settings::get();
                let url_path = python_precompiled_url_path(&settings);
                let raw = versions_host::python_precompiled(&url_path).await?;
                let platform = python_precompiled_platform();
                let flavor = settings.python.precompiled_flavor.clone();
                // order by version, whether it is a release candidate, date, and in the preferred order of install types
                let rank = |v: &str, date: &str, name: &str| {
                    let rc = if regex!(r"rc\d+$").is_match(v) { 0 } else { 1 };
                    let v = Versioning::new(v);
                    let date = date.parse::<i64>().unwrap_or_default();
                    let install_type = if let Some(ref flavor) = flavor {
                        // When flavor is set, prefer exact match
                        let name_without_ext = name.trim_end_matches(".tar.gz");
                        if name_without_ext.ends_with(flavor.as_str()) {
                            0
                        } else {
                            1
                        }
                    } else if name.contains("install_only_stripped") {
                        0
                    } else if name.contains("install_only") {
                        1
                    } else {
                        2
                    };
                    (v, rc, -date, install_type)
                };
                let versions = raw
                    .lines()
                    .filter(|v| v.contains(&platform))
                    .filter(|v| filter_freethreaded(v, &flavor))
                    .flat_map(parse_python_precompiled_line)
                    // multiple dates can have the same version, so sort by date and remove duplicates by unique
                    .sorted_by_cached_key(|(v, date, name)| rank(v, date, name))
                    .unique_by(|(v, _, _)| v.to_string())
                    .collect_vec();
                Ok(versions)
            })
            .await
    }

    async fn fetch_pypy_releases(&self) -> eyre::Result<&Vec<PypyRelease>> {
        static PYPY_CACHE: Lazy<CacheManager<Vec<PypyRelease>>> = Lazy::new(|| {
            CacheManagerBuilder::new(dirs::CACHE.join("python").join("pypy.msgpack.z"))
                .with_fresh_duration(Settings::get().fetch_remote_versions_cache())
                .build()
        });
        PYPY_CACHE
            .get_or_try_init_async(async || Ok(HTTP_FETCH.json(PYPY_VERSIONS_URL).await?))
            .await
    }

    /// Resolve the archive a `pypy*` version would install on `target`, for `mise lock`.
    ///
    /// The URL is always recorded when one exists; the checksum stays unset because PyPy publishes
    /// none in machine-readable form, and `verify_checksum` fills it in on first install. A target
    /// PyPy publishes no build for (or a version outside the index) is an unsupported target, so
    /// `mise lock` lists it in `unsupported_platforms` rather than failing the other platforms.
    async fn resolve_pypy_lock_info(
        &self,
        version: &str,
        target: &PlatformTarget,
    ) -> Result<PlatformInfo> {
        // Same split as fetch_precompiled_for_target: settings win for the platform we are on,
        // the target's own values describe every other one.
        let settings = Settings::get();
        let (os, arch) = if target.is_current() {
            // settings.os(), not std::env::consts::OS: `is_current` compares against
            // Platform::current(), which is built from settings.os(). Reading the host OS here
            // would let `MISE_OS=linux` on a windows host take this branch and then record a
            // win64 archive under the linux platform key.
            (settings.os(), settings.arch())
        } else {
            (target.os_name(), target.arch_name())
        };
        let no_build = || {
            eyre::Report::new(crate::errors::Error::UnsupportedTarget(format!(
                "PyPy publishes no {version} build for {}",
                target.to_key()
            )))
        };
        let (platform, arch) = pypy_platform_arch(os, arch).ok_or_else(no_build)?;
        let releases = self.fetch_pypy_releases().await?;
        let url = releases
            .iter()
            .find(|r| pypy_version_str(r).as_deref() == Some(version))
            .and_then(|r| pypy_file_for(r, platform, arch))
            .map(|f| f.download_url.clone())
            .ok_or_else(no_build)?;
        Ok(PlatformInfo {
            url: Some(url),
            ..Default::default()
        })
    }

    /// Install a `pypy*` version from PyPy's own downloads.
    ///
    /// python-build-standalone publishes CPython only, so the precompiled path cannot serve these.
    /// PyPy publishes no checksums next to its archives — they live on an HTML page — so integrity
    /// rests on `verify_checksum`, which locks the digest on first install and enforces it after,
    /// the same treatment every backend gives a source without upstream checksums. There is no
    /// provenance step for the same reason: PyPy publishes no attestations.
    async fn install_pypy(&self, ctx: &InstallContext, tv: &mut ToolVersion) -> eyre::Result<()> {
        let platform_key = self.get_platform_key();
        let url = if let Some(url) = tv
            .lock_platforms
            .get(&platform_key)
            .and_then(|pi| pi.url.clone())
        {
            debug!("using lockfile URL for platform {platform_key}: {url}");
            url
        } else {
            // mise-versions publishes what `python-build --definitions` prints, so listing does
            // not need a pyenv clone. Compiling still clones it, in `install_compiled`.
            let settings = Settings::get();
            let os = settings.os();
            let (platform, arch) = pypy_platform_arch(os, settings.arch())
                .ok_or_else(|| eyre!("pypy publishes no build for {os}-{}", settings.arch()))?;
            let releases = self.fetch_pypy_releases().await?;
            let release = releases
                .iter()
                .find(|r| pypy_version_str(r).as_deref() == Some(tv.version.as_str()))
                .ok_or_else(|| eyre!("no pypy release found for {tv}"))?;
            let file = pypy_file_for(release, platform, arch).ok_or_else(|| {
                eyre!(
                    "pypy {} publishes no {platform}/{arch} build",
                    release.pypy_version
                )
            })?;
            file.download_url.clone()
        };
        let filename = url.split('/').next_back().unwrap();

        let tarball_path = tv.download_path().join(filename);
        ctx.pr.set_message(format!("download {filename}"));
        HTTP.download_file_stored(
            &url,
            &tarball_path,
            lock_checksum(tv, &self.get_platform_key(), &url).as_deref(),
            Some(ctx.pr.as_ref()),
        )
        .await?;
        tv.lock_platforms.entry(platform_key).or_default().url = Some(url.clone());
        self.verify_checksum(ctx, tv, &tarball_path)?;

        let install = tv.install_path();
        file::remove_all(&install)?;
        file::extract_archive(
            &tarball_path,
            &install,
            ExtractionFormat::from_file_name(filename),
            &ExtractOptions {
                strip_components: 1,
                pr: Some(ctx.pr.as_ref()),
                ..Default::default()
            },
        )?;

        // The archives already carry the interpreter entrypoints — `bin/python` on unix,
        // `python.exe`/`python3.exe` at the root on windows — but no pip. python-build ran
        // `ensurepip` on its pypy definitions for exactly that reason; the wheel ships inside the
        // archive, so this needs no network. It lands `bin/pip*` on unix and `Scripts\pip.exe` on
        // windows, both of which `list_bin_paths` already exposes.
        ctx.pr.set_message("ensurepip".into());
        CmdLineRunner::new(python_path(tv))
            .with_pr(ctx.pr.as_ref())
            .args(["-m", "ensurepip", "--upgrade", "--default-pip"])
            .env("PIP_REQUIRE_VIRTUALENV", "false")
            .execute()?;

        // Belt and braces: current releases ship `bin/python` as a symlink already.
        if !install.join("bin").join("python").exists() {
            #[cfg(unix)]
            file::make_symlink(&install.join("bin/python3"), &install.join("bin/python"))?;
        }
        Ok(())
    }

    async fn install_precompiled(
        &self,
        ctx: &InstallContext,
        tv: &mut ToolVersion,
    ) -> eyre::Result<()> {
        // Only where the precompiled list is actually the source of truth. With `compile` unset on
        // unix this function is still entered, but a `pypy*` version falls through to python-build
        // below and installs fine today — no reason to change that here.
        if tv.version.starts_with("pypy") {
            if cfg!(windows)
                || Settings::get().python_compile(CompilePurpose::Inspect) == Some(false)
            {
                return self.install_pypy(ctx, tv).await;
            }
            // With `compile` unset on unix this function is still entered, but python-build owns
            // pypy there and installs it fine today. Hand over directly rather than falling
            // through: the CPython path below would pick up a pypy URL recorded in the lockfile
            // and then verify it against python-build-standalone's attestations, which it is not
            // from. It would also warn about a missing precompiled build that was never expected.
            return self.install_compiled(ctx, tv).await;
        }
        let platform_key = self.get_platform_key();
        // A locked install has refused such an entry by now. Without `--locked`, resolve the
        // build again, so the lockfile does not get the unusable one back from this install.
        // The recorded provenance stays, and the new build has to meet it.
        if let Some(info) = tv.lock_platforms.get_mut(&platform_key)
            && info.url.as_deref().is_some_and(|url| {
                !self.locked_url_suits_platform(&PlatformTarget::from_current(), url)
            })
        {
            info.url = None;
            info.url_api = None;
            info.checksum = None;
            info.size = None;
        }
        let url = if let Some(url) = tv
            .lock_platforms
            .get(&platform_key)
            .and_then(|pi| pi.url.clone())
        {
            debug!("using lockfile URL for platform {platform_key}: {url}");
            url
        } else if let Some((tag, filename)) = self.find_locked_build(tv, &platform_key).await {
            format!("{PBS_RELEASE_DOWNLOAD_URL}{tag}/{filename}")
        } else {
            let precompiled_versions = self.fetch_precompiled_remote_versions().await?;
            let precompile_info = precompiled_versions
                .iter()
                .rev()
                .find(|(v, _, _)| &tv.version == v);
            let (tag, filename) = match precompile_info {
                Some((_, tag, filename)) => (tag, filename),
                None => {
                    if cfg!(windows)
                        || Settings::get().python_compile(CompilePurpose::Inspect) == Some(false)
                    {
                        if !cfg!(windows) {
                            hint!(
                                "python_compile",
                                "To compile python from source, run",
                                "mise settings python.compile=1"
                            );
                        }
                        let platform = python_precompiled_platform();
                        bail!("no precompiled python found for {tv} on {platform}");
                    }
                    if ctx.locked {
                        bail!(
                            "no precompiled python found for {tv} and locked mode requires the locked precompiled artifact"
                        );
                    }
                    let available = precompiled_versions.iter().map(|(v, _, _)| v).collect_vec();
                    if available.is_empty() {
                        debug!("no precompiled python found for {}", tv.version);
                    } else {
                        warn!(
                            "no precompiled python found for {}, force mise to use a precompiled version with `mise settings python.compile=false`",
                            tv.version
                        );
                    }
                    trace!(
                        "available precompiled versions: {}",
                        available.into_iter().join(", ")
                    );
                    return self.install_compiled(ctx, tv).await;
                }
            };

            if cfg!(unix) {
                hint!(
                    "python_precompiled",
                    "installing precompiled python from astral-sh/python-build-standalone\n\
                    if you experience issues with this python (e.g.: running poetry), switch to python-build by running",
                    "mise settings python.compile=1"
                );
            }

            format!(
                "https://github.com/astral-sh/python-build-standalone/releases/download/{tag}/{filename}"
            )
        };
        let filename = url.split('/').next_back().unwrap();
        let install = tv.install_path();
        let download = tv.download_path();
        let tarball_path = download.join(filename);

        ctx.pr.set_message(format!("download {filename}"));
        HTTP.download_file_stored(
            &url,
            &tarball_path,
            lock_checksum(tv, &self.get_platform_key(), &url).as_deref(),
            Some(ctx.pr.as_ref()),
        )
        .await?;

        // Record the URL in lock_platforms so verify_checksum can find it
        tv.lock_platforms
            .entry(platform_key.clone())
            .or_default()
            .url = Some(url.to_string());

        // Check before verify_checksum, which may generate a new checksum from the
        // downloaded file. We only skip provenance when the lockfile already had
        // integrity data before this install.
        let has_lockfile_integrity = Self::has_precompiled_lockfile_integrity(tv, &platform_key);

        self.verify_checksum(ctx, tv, &tarball_path)?;

        let settings = Settings::get();
        if has_lockfile_integrity && !settings.force_provenance_verify() {
            Self::ensure_precompiled_provenance_setting_enabled(tv, &platform_key)?;
        } else {
            self.verify_precompiled_provenance(ctx, tv, &platform_key, &tarball_path, &url)
                .await?;
        }

        file::remove_all(&install)?;
        file::extract_archive(
            &tarball_path,
            &install,
            ExtractionFormat::from_file_name(filename),
            &ExtractOptions {
                strip_components: 1,
                pr: Some(ctx.pr.as_ref()),
                ..Default::default()
            },
        )?;
        if !install.join("bin").exists() {
            // debug builds of indygreg binaries have a different structure
            for entry in file::ls(&install.join("install"))? {
                let filename = entry.file_name().unwrap();
                file::remove_all(install.join(filename))?;
                file::rename(&entry, install.join(filename))?;
            }
        }

        let re_digits = regex!(r"\d+");
        let version_parts = tv.version.split('.').collect_vec();
        let major = re_digits
            .find(version_parts[0])
            .and_then(|m| m.as_str().parse().ok());
        let minor = re_digits
            .find(version_parts[1])
            .and_then(|m| m.as_str().parse().ok());
        let suffix = version_parts
            .get(2)
            .map(|s| re_digits.replace(s, "").to_string());
        if cfg!(unix) {
            if let (Some(major), Some(minor), Some(suffix)) = (major, minor, suffix) {
                let raw_opts = tv.request.options().literal();
                let opts = PythonOptions::new(&raw_opts);
                if opts.patch_sysconfig() {
                    sysconfig::update_sysconfig(&install, major, minor, &suffix)?;
                }
            } else {
                debug!("failed to update sysconfig with version {}", tv.version);
            }
        }

        if !install.join("bin").join("python").exists() {
            #[cfg(unix)]
            file::make_symlink(&install.join("bin/python3"), &install.join("bin/python"))?;
        }

        #[cfg(windows)]
        {
            install_python3_windows(tv)?;
            install_pip_wrappers_windows(tv)?;
        }

        Ok(())
    }

    async fn install_compiled(&self, ctx: &InstallContext, tv: &ToolVersion) -> eyre::Result<()> {
        self.install_or_update_python_build(Some(ctx))?;
        if matches!(&tv.request, ToolRequest::Ref { .. }) {
            return Err(eyre!("Ref versions not supported for python"));
        }
        ctx.pr.set_message("python-build".into());
        file::create_dir_all(tv.install_path())?;
        let mut cmd = CmdLineRunner::new(self.python_build_bin())
            // python-build looks for its definition argument as a file first,
            // so it must not start in the project's directory.
            .current_dir(tv.install_path())
            .with_pr(ctx.pr.as_ref())
            .arg(plugins::core::build_definition_name(&tv.version)?)
            .arg(tv.install_path())
            .envs(ctx.config.env().await?)
            .env_values(tv.install_env())
            .env("PIP_REQUIRE_VIRTUALENV", "false");
        if Settings::get().verbose {
            cmd = cmd.arg("--verbose");
        }
        if let Some(patch_url) = &Settings::get().python.patch_url {
            ctx.pr
                .set_message(format!("with patch file from: {patch_url}"));
            let patch = HTTP.get_text(patch_url).await?;
            cmd = cmd.arg("--patch").stdin_string(patch)
        }
        if let Some(patches_dir) = &Settings::get().python.patches_directory {
            let patch_file = patches_dir.join(format!("{}.patch", tv.version));
            if patch_file.exists() {
                ctx.pr
                    .set_message(format!("with patch file: {}", patch_file.display()));
                let contents = file::read_to_string(&patch_file)?;
                cmd = cmd.arg("--patch").stdin_string(contents);
            } else {
                warn!("patch file not found: {}", patch_file.display());
            }
        }
        cmd.execute()?;
        Ok(())
    }

    async fn install_default_packages(
        &self,
        config: &Arc<Config>,
        packages_file: &Path,
        tv: &ToolVersion,
        pr: &dyn SingleReport,
    ) -> eyre::Result<()> {
        if !packages_file.exists() {
            return Ok(());
        }
        if file::read_to_string(packages_file)
            .unwrap_or_default()
            .lines()
            .any(|package| Settings::parse_default_package_line(package).is_some())
        {
            Settings::warn_default_package_file_deprecated(
                "python.default_packages_file",
                "python package",
            );
        }
        pr.set_message("install default packages".into());
        CmdLineRunner::new(python_path(tv))
            .with_pr(pr)
            .arg("-m")
            .arg("pip")
            .arg("install")
            .arg("--upgrade")
            .arg("-r")
            .arg(packages_file)
            .envs(config.env().await?)
            .env_values(tv.install_env())
            .env("PIP_REQUIRE_VIRTUALENV", "false")
            .execute()
    }

    async fn get_virtualenv(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
    ) -> eyre::Result<Option<PathBuf>> {
        let raw_opts = tv.request.options().literal();
        let opts = PythonOptions::new(&raw_opts);
        if let Some(virtualenv) = opts.virtualenv() {
            deprecated_at!(
                "2026.7.0",
                "2027.7.0",
                "python.virtualenv",
                "the python `virtualenv` tool option is deprecated. Use `_.python.venv` in the `[env]` section instead: https://mise.jdx.dev/lang/python.html#automatic-virtualenv-activation"
            );
            let mut virtualenv: PathBuf = file::replace_path(Path::new(virtualenv));
            if virtualenv.is_absolute() {
                // Safe mode trusts no project config, so only an entry of global or system
                // config (or a CLI argument) that sets the option itself may name the
                // directory. A project's tool alias, or the project entry a runtime argument
                // inherits its options from, can layer the option onto such a request.
                let set_by_operator = tv
                    .request
                    .source()
                    .path()
                    .is_none_or(crate::config::is_global_config)
                    && matches!(
                        tv.request.option_source("virtualenv"),
                        Some(ToolOptionSource::Request | ToolOptionSource::InlineBackendArg)
                    );
                if Settings::safe_mode() && !set_by_operator {
                    debug!(
                        "virtualenv {} not activated: safe mode ignores it outside global config",
                        display_path(&virtualenv)
                    );
                    return Ok(None);
                }
            } else {
                // A relative path is joined to the project around the working directory,
                // which need not be the config that set the option (global config, or a
                // parent directory's). A file that loads without trust, such as an empty
                // .tool-versions, makes a directory that project, so the project itself has
                // to be trusted before a directory in it goes first on PATH. Without a
                // project the path would follow the working directory anywhere.
                let Some(project_root) = &config.project_root else {
                    debug!(
                        "virtualenv {} not activated: no project to resolve it against",
                        virtualenv.display()
                    );
                    return Ok(None);
                };
                if !is_project_dir_trusted(config, project_root) {
                    if Settings::safe_mode() || is_ignored(project_root) {
                        debug!(
                            "virtualenv {} not activated: {} is not trusted",
                            virtualenv.display(),
                            display_path(project_root)
                        );
                    } else {
                        warn_once!(
                            "virtualenv {venv} not activated: {root} is not trusted, {hint} to activate it",
                            venv = virtualenv.display(),
                            root = display_path(project_root),
                            hint = project_dir_trust_hint(project_root),
                        );
                    }
                    return Ok(None);
                }
                virtualenv = project_root.join(virtualenv);
            }
            if !virtualenv.exists() {
                warn!(
                    "no venv found at: {p}\n\n\
                    To create a virtualenv manually, run:\n\
                    python -m venv {p}",
                    p = display_path(&virtualenv)
                );
                return Ok(None);
            }
            // TODO: enable when it is more reliable
            // self.check_venv_python(&virtualenv, tv)?;
            Ok(Some(virtualenv))
        } else {
            Ok(None)
        }
    }

    // fn check_venv_python(&self, virtualenv: &Path, tv: &ToolVersion) -> eyre::Result<()> {
    //     let symlink = virtualenv.join("bin/python");
    //     let target = python_path(tv);
    //     let symlink_target = symlink.read_link().unwrap_or_default();
    //     ensure!(
    //         symlink_target == target,
    //         "expected venv {} to point to {}.\nTry deleting the venv at {}.",
    //         display_path(&symlink),
    //         display_path(&target),
    //         display_path(virtualenv)
    //     );
    //     Ok(())
    // }

    async fn test_python(
        &self,
        config: &Arc<Config>,
        tv: &ToolVersion,
        pr: &dyn SingleReport,
    ) -> eyre::Result<()> {
        pr.set_message("python --version".into());
        CmdLineRunner::new(python_path(tv))
            .with_pr(pr)
            .arg("--version")
            .envs(config.env().await?)
            .env_values(tv.install_env())
            .execute()
    }

    /// Fetch the best precompiled release for a specific version and platform target.
    /// Unlike `fetch_precompiled_remote_versions` which uses compile-time cfg!() macros,
    /// this takes a PlatformTarget to support cross-platform lockfile generation.
    /// Respects precompiled_arch, precompiled_os, and precompiled_flavor settings
    /// when the target matches the current platform.
    async fn fetch_precompiled_for_target(
        &self,
        version: &str,
        target: &PlatformTarget,
        locked_filename: Option<&str>,
    ) -> eyre::Result<Option<(String, String)>> {
        let settings = Settings::get();
        let platform = python_precompiled_platform_for_target(&settings, target);
        let url_path = format!("python-precompiled-{platform}.gz");
        let raw = versions_host::python_precompiled(&url_path).await?;

        let flavor = settings.python.precompiled_flavor.clone();

        // Prefer the PBS artifact already recorded in the lockfile so refreshing
        // an entry keeps the same artifact.
        let result =
            select_python_precompiled(&raw, version, &platform, flavor.as_deref(), locked_filename);
        if let Some(locked_filename) = locked_filename
            && result
                .as_ref()
                .is_some_and(|(_, filename)| filename != locked_filename)
        {
            debug!(
                "locked python-build-standalone artifact {locked_filename} not found for python {version} on {platform}, finding latest"
            );
        }
        Ok(result)
    }

    /// The build `tv`'s lockfile entry for `platform_key` pins by checksum alone, which
    /// safe mode does to a project lockfile. python-build-standalone rebuilds a version in
    /// later releases, so the newest build is not the one pinned once it has done so.
    /// `None` when the entry is not like that, or the build cannot be found: the install
    /// then selects as usual and the checksum is still enforced.
    async fn find_locked_build(
        &self,
        tv: &ToolVersion,
        platform_key: &str,
    ) -> Option<(String, String)> {
        let checksum = tv
            .lock_platforms
            .get(platform_key)
            .filter(|pi| pi.is_pinned_without_url())
            .and_then(|pi| pi.checksum.as_deref())?;
        let target = PlatformTarget::from_current();
        self.find_precompiled_by_checksum(&tv.version, &target, checksum)
            .await
            .unwrap_or_else(|err| {
                warn!("failed to look up the python build mise.lock pins: {err:#}");
                None
            })
    }

    /// The `(release, filename)` of the build of `version` for `target` that has `checksum`,
    /// looked up in the `SHA256SUMS` of each release holding one, newest first. `Ok(None)`
    /// means no release has it; a failed request is an error, as it could have hidden it.
    async fn find_precompiled_by_checksum(
        &self,
        version: &str,
        target: &PlatformTarget,
        checksum: &str,
    ) -> Result<Option<(String, String)>> {
        // SHA256SUMS can only answer for a sha256 pin.
        if !checksum.starts_with("sha256:") {
            return Ok(None);
        }
        let platform = python_precompiled_platform_for_target(&Settings::get(), target);
        let mut searched = BTreeSet::new();
        let mut failure = None;
        // The other x86_64 levels are only listed if the target's own releases do not have it.
        for index in python_precompiled_search_platforms(&platform) {
            let url_path = format!("python-precompiled-{index}.gz");
            let raw = match versions_host::python_precompiled(&url_path).await {
                Ok(raw) => raw,
                Err(err) if is_not_found(&err) => continue,
                Err(err) => {
                    failure = Some(err);
                    continue;
                }
            };
            for release in python_precompiled_releases(&raw, version, &index)
                .into_iter()
                .rev()
            {
                if !searched.insert(release.clone()) {
                    continue;
                }
                let shasums_url = format!("{PBS_RELEASE_DOWNLOAD_URL}{release}/SHA256SUMS");
                // Uncached: the cache keeps only a failure's message, which hides a 404.
                let shasums = match HTTP.get_text(&shasums_url).await {
                    Ok(shasums) => shasums,
                    Err(err) if is_not_found(&err) => continue,
                    Err(err) => {
                        failure = Some(err);
                        continue;
                    }
                };
                if let Some(filename) = python_precompiled_pinned_filename(
                    &shasums, version, &release, &platform, checksum,
                ) {
                    debug!("python {version} is pinned by checksum to {filename}");
                    return Ok(Some((release, filename)));
                }
            }
        }
        failure.map_or(Ok(None), Err)
    }

    fn github_attestations_enabled() -> bool {
        let settings = Settings::get();
        settings
            .python
            .github_attestations
            .unwrap_or(settings.github_attestations)
    }

    fn detect_precompiled_provenance(&self) -> Option<ProvenanceType> {
        // Provenance only applies to precompiled binaries, not compiled-from-source.
        // On Windows, precompiled is always used regardless of compile setting.
        let uses_precompiled =
            cfg!(windows) || Settings::get().python_compile(CompilePurpose::Inspect) != Some(true);
        if !uses_precompiled || !Self::github_attestations_enabled() {
            return None;
        }
        Some(ProvenanceType::GithubAttestations)
    }

    fn has_precompiled_lockfile_integrity(tv: &ToolVersion, platform_key: &str) -> bool {
        tv.lock_platforms
            .get(platform_key)
            .is_some_and(|pi| pi.checksum.is_some() && pi.provenance.is_some())
    }

    fn ensure_precompiled_provenance_setting_enabled(
        tv: &ToolVersion,
        platform_key: &str,
    ) -> Result<()> {
        crate::backend::ensure_provenance_setting_enabled(tv, platform_key, |provenance| {
            match provenance {
                ProvenanceType::GithubAttestations => Ok(!Self::github_attestations_enabled()),
                _ => Err(eyre!(
                    "Lockfile has unexpected provenance type {provenance} for python tool {tv}. \
                     Update the lockfile to remove the stale provenance entry."
                )),
            }
        })
    }

    async fn verify_precompiled_provenance(
        &self,
        ctx: &InstallContext,
        tv: &mut ToolVersion,
        platform_key: &str,
        tarball_path: &std::path::Path,
        url: &str,
    ) -> Result<()> {
        // Check lockfile provenance expectation before verification
        let locked_provenance = tv
            .lock_platforms
            .get_mut(platform_key)
            .and_then(|pi| pi.provenance.take());

        // Verify GitHub artifact attestations for precompiled binaries
        // Returns Ok(true) if verified, Ok(false) if skipped, Err if failed
        let verified = self
            .verify_github_artifact_attestations(ctx.pr.as_ref(), tarball_path, &tv.version, url)
            .await?;

        // Record provenance only if verification actually succeeded (not skipped)
        if verified {
            let pi = tv
                .lock_platforms
                .entry(platform_key.to_string())
                .or_default();
            pi.provenance = Some(ProvenanceType::GithubAttestations);
        }

        // Enforce lockfile provenance
        if let Some(ref expected) = locked_provenance {
            let got = tv
                .lock_platforms
                .get(platform_key)
                .and_then(|pi| pi.provenance.as_ref());
            if got.is_none_or(|g| g != expected) {
                let got_str = got
                    .map(|g| g.to_string())
                    .unwrap_or_else(|| "no verification".to_string());
                return Err(eyre!(
                    "Lockfile requires {expected} provenance for {tv} but {got_str} was used. \
                     This may indicate a downgrade attack. Enable the corresponding verification setting \
                     or update the lockfile."
                ));
            }
        }

        Ok(())
    }

    async fn verify_github_artifact_attestations(
        &self,
        pr: &dyn SingleReport,
        tarball_path: &std::path::Path,
        version: &str,
        url: &str,
    ) -> Result<bool> {
        if !Self::github_attestations_enabled() {
            debug!("GitHub artifact attestations verification disabled for Python");
            return Ok(false);
        }

        // One python-build-standalone release holds builds of several python
        // versions, all attested for its tag, so the tag alone does not name
        // the version: `url` must be that release's build of `version`, and
        // the attestation must be made for that release.
        // The URL is left out of the error: a mirror's URL can carry a login
        // or a signed query.
        let Some(tag) = python_precompiled_release_from_url(url, version) else {
            return Err(eyre!(
                "The download URL is not a python-build-standalone build of python@{version}, so its GitHub artifact attestations cannot vouch for python@{version}\n{ATTESTATION_HELP}"
            ));
        };

        pr.set_message("verify GitHub artifact attestations".to_string());

        match crate::github::sigstore::verify_attestation(
            tarball_path,
            "astral-sh",
            "python-build-standalone",
            &[tag],
            None, // Accept any workflow from repo
            None,
            true,
        )
        .await
        {
            Ok(true) => {
                pr.set_message("✓ GitHub artifact attestations verified".to_string());
                debug!(
                    "GitHub artifact attestations verified successfully for python@{}",
                    version
                );
                Ok(true)
            }
            Ok(false) => Err(eyre!(
                "GitHub artifact attestations verification failed for python@{version}\n{ATTESTATION_HELP}"
            )),
            Err(crate::github::sigstore::AttestationError::NoAttestations) => Err(eyre!(
                "No GitHub artifact attestations found for python@{version}\n{ATTESTATION_HELP}"
            )),
            Err(e) => Err(eyre!(
                "GitHub artifact attestations verification failed for python@{version}: {e}\n{ATTESTATION_HELP}"
            )),
        }
    }
}

#[async_trait]
impl Backend for PythonPlugin {
    fn ba(&self) -> &Arc<BackendArg> {
        &self.ba
    }

    fn option_spec(&self) -> Option<crate::backend::OptionSpec> {
        Some(crate::backend::OptionSpec::warn_only(&[
            "tool_core_python_options",
        ]))
    }

    fn resolves_locked_url_from_checksum(&self) -> bool {
        // Only the precompiled path checks the download against the locked checksum.
        cfg!(windows) || Settings::get().python_compile(CompilePurpose::Install) != Some(true)
    }

    async fn _list_remote_versions(&self, _config: &Arc<Config>) -> eyre::Result<Vec<VersionInfo>> {
        if cfg!(windows) || Settings::get().python_compile(CompilePurpose::Inspect) == Some(false) {
            // python-build-standalone is CPython only, so pypy comes from its own index — and only
            // the releases that publish an archive for this platform, the way the CPython list is
            // already filtered. Offering the rest would list versions that cannot install: macOS
            // arm64 is the sharp case, with builds for 43 of the 94 indexed releases.
            let mut versions = vec![];
            let settings = Settings::get();
            if let Some((platform, arch)) = pypy_platform_arch(settings.os(), settings.arch()) {
                // A failure here must not take the CPython list down with it.
                match self.fetch_pypy_releases().await {
                    Ok(releases) => versions = pypy_version_infos(releases, platform, arch),
                    // warn, not debug: this list gets cached for the whole
                    // fetch_remote_versions_cache window, so a user would see `ls-remote` lose
                    // every pypy entry with nothing to explain it. The cpython branch below uses
                    // `?`, so only this half can cache a partial answer.
                    Err(err) => {
                        warn!("failed to fetch pypy versions, listing cpython only: {err:#}")
                    }
                }
            }
            let cpython = self
                .fetch_precompiled_remote_versions()
                .await?
                .iter()
                .map(|(v, date, _)| VersionInfo {
                    version: v.clone(),
                    created_at: python_precompiled_created_at(date),
                    ..Default::default()
                })
                .collect();
            Ok(merge_pypy_and_cpython(versions, cpython))
        } else {
            // mise-versions publishes what `python-build --definitions` prints, so listing does
            // not need a pyenv clone. Compiling still clones it, in `install_compiled`.
            let settings = Settings::get();
            if python_build_definitions_may_come_from_versions_host(&settings)
                && let Some(versions) = python_build_definitions_from_versions_host(
                    versions_host::list_python_build_definitions().await,
                )
            {
                return Ok(versions);
            }
            self.list_python_build_definitions().await
        }
    }

    /// Python versions follow PEP 440, so `3.15.0a8`-style separator-less
    /// alpha suffixes are pre-releases that the shared filter wouldn't catch
    /// on its own. See `fuzzy_match_versions_pep440`.
    fn fuzzy_match_filter(
        &self,
        versions: Vec<String>,
        query: &str,
        filter_prereleases: bool,
    ) -> Vec<String> {
        crate::backend::fuzzy_match_versions_pep440(versions, query, filter_prereleases)
    }

    async fn security_info(&self) -> Vec<crate::backend::SecurityFeature> {
        use crate::backend::SecurityFeature;

        let mut features = vec![SecurityFeature::Checksum {
            algorithm: Some("sha256".to_string()),
        }];

        if self.detect_precompiled_provenance().is_some() {
            features.push(SecurityFeature::GithubAttestations {
                signer_workflow: None,
            });
        }

        features
    }

    async fn install_version_(
        &self,
        ctx: &InstallContext,
        mut tv: ToolVersion,
    ) -> Result<ToolVersion> {
        let settings = Settings::get();
        let platform_key = self.get_platform_key();
        let target = PlatformTarget::from_current();
        let rejected = |tv: &ToolVersion| {
            tv.lock_platforms
                .get(&platform_key)
                .and_then(|pi| pi.url.as_deref())
                .is_some_and(|url| !self.locked_url_suits_platform(&target, url))
        };
        let had_rejected_url = rejected(&tv);
        if cfg!(windows) || settings.python_compile(CompilePurpose::Install) != Some(true) {
            validate_python_precompiled_settings(&settings)?;
            self.install_precompiled(ctx, &mut tv).await?;
        } else {
            self.install_compiled(ctx, &tv).await?;
        }
        // python-build ran instead of replacing the URL. An entry without one would keep the
        // lockfile's, so say the build came from source, which drops it.
        let replaced_url = tv
            .lock_platforms
            .get(&platform_key)
            .is_some_and(|pi| pi.url.is_some())
            && !rejected(&tv);
        if had_rejected_url && !replaced_url {
            *tv.lock_platforms.entry(platform_key.clone()).or_default() = PlatformInfo {
                install: Some("source".to_string()),
                ..Default::default()
            };
        }
        self.test_python(&ctx.config, &tv, ctx.pr.as_ref()).await?;
        if let Err(e) = self.get_virtualenv(&ctx.config, &tv).await {
            warn!("failed to get virtualenv: {e:#}");
        }
        if let Some(default_file) = &Settings::get().python.default_packages_file {
            let default_file = file::replace_path(default_file);
            if let Err(err) = self
                .install_default_packages(&ctx.config, &default_file, &tv, ctx.pr.as_ref())
                .await
            {
                warn!("failed to install default python packages: {err:#}");
            }
        }
        Ok(tv)
    }

    #[cfg(windows)]
    async fn list_bin_paths(
        &self,
        _config: &Arc<Config>,
        tv: &ToolVersion,
    ) -> eyre::Result<Vec<PathBuf>> {
        // The install root holds python.exe/python3.exe and the synthesized
        // pip wrappers; Scripts is where pip installs console-script
        // launchers (black.exe, ...). Root stays first so interpreter/pip
        // resolution is stable. Scripts is returned unconditionally per the
        // trait contract (candidates, not existing dirs — see
        // Backend::list_bin_paths docs); it may not exist until the first
        // `pip install`.
        Ok(vec![tv.install_path(), tv.install_path().join("Scripts")])
    }

    async fn exec_env(
        &self,
        config: &Arc<Config>,
        _ts: &Toolset,
        tv: &ToolVersion,
    ) -> eyre::Result<BTreeMap<String, String>> {
        let mut hm = BTreeMap::new();
        match self.get_virtualenv(config, tv).await {
            Err(e) => warn!("failed to get virtualenv: {e}"),
            Ok(Some(virtualenv)) => {
                // Windows venvs place executables in Scripts, not bin (same
                // handling as the `_.python.venv` env directive)
                let bin = virtualenv.join(if cfg!(windows) { "Scripts" } else { "bin" });
                hm.insert("VIRTUAL_ENV".into(), virtualenv.to_string_lossy().into());
                hm.insert("MISE_ADD_PATH".into(), bin.to_string_lossy().into());
            }
            Ok(None) => {}
        };
        Ok(hm)
    }

    fn get_remote_version_cache(&self) -> Arc<Mutex<VersionCacheManager>> {
        static CACHE: OnceLock<Arc<Mutex<VersionCacheManager>>> = OnceLock::new();
        CACHE
            .get_or_init(|| {
                Arc::new(Mutex::new(
                    CacheManagerBuilder::new(
                        self.ba().cache_path().join("remote_versions.msgpack.z"),
                    )
                    .with_fresh_duration(Settings::get().fetch_remote_versions_cache())
                    .with_cache_key(
                        (Settings::get().python_compile(CompilePurpose::Inspect) == Some(false))
                            .to_string(),
                    )
                    .with_cache_key(python_precompiled_platform())
                    .build(),
                ))
            })
            .clone()
    }

    fn remote_version_cache_key(&self) -> Option<String> {
        // The precompiled list holds only the builds for this platform.
        Some(python_precompiled_platform())
    }

    /// mise used to record the build for the OS it ran on under the platform the `os`
    /// setting named, and such an entry would otherwise be reused for good.
    fn locked_url_suits_platform(&self, target: &PlatformTarget, url: &str) -> bool {
        python_precompiled_url_suits_target(&Settings::get(), target, url)
    }

    fn resolve_lockfile_options(
        &self,
        request: &ToolRequest,
        target: &PlatformTarget,
    ) -> Result<BTreeMap<String, String>> {
        let mut opts = BTreeMap::new();
        let settings = Settings::get();
        let is_current_platform = target.is_current();

        // Only include compile option if true (non-default)
        let compile = if is_current_platform {
            settings
                .python_compile(CompilePurpose::Inspect)
                .unwrap_or(false)
        } else {
            false
        };
        if compile {
            opts.insert("compile".to_string(), "true".to_string());
        }

        // Include precompiled options for all platforms to avoid splitting
        // lockfile entries between host and non-host platforms (#8390)
        if !compile {
            if let Some(arch) = settings.python.precompiled_arch.clone() {
                opts.insert("precompiled_arch".to_string(), arch);
            }
            if let Some(os) = settings.python.precompiled_os.clone() {
                opts.insert("precompiled_os".to_string(), os);
            }
            if let Some(flavor) = settings.python.precompiled_flavor.clone() {
                opts.insert("precompiled_flavor".to_string(), flavor);
            }
        }

        let raw_opts = request.options().literal();
        opts.extend(PythonOptions::new(&raw_opts).lockfile_options());
        Ok(opts)
    }

    /// A python that is compiled with `python.patch_url` or `python.patches_directory` is not
    /// the python that is built without them. They only apply when compiling is asked for, the
    /// same case in which the lockfile records `compile`; a precompiled python never sees
    /// them, so leaving them out there keeps one install per version.
    fn install_identity_options(&self, tv: &ToolVersion) -> BTreeMap<String, String> {
        let mut options = crate::backend::static_helpers::request_identity_options(self, tv);
        let settings = Settings::get();
        if settings.python_compile(CompilePurpose::Inspect) == Some(true) {
            if let Some(patch_url) = &settings.python.patch_url {
                options.insert("python.patch_url".to_string(), patch_url.to_string());
            }
            if let Some(patches_dir) = &settings.python.patches_directory {
                options.insert(
                    "python.patches_directory".to_string(),
                    patches_dir.to_string_lossy().to_string(),
                );
            }
        }
        options
    }

    async fn resolve_lock_info(
        &self,
        tv: &ToolVersion,
        target: &PlatformTarget,
    ) -> Result<PlatformInfo> {
        let version = &tv.version;
        if version.starts_with("pypy") {
            return self.resolve_pypy_lock_info(version, target).await;
        }
        let locked_filename = tv
            .lock_platforms
            .get(&target.to_key())
            .and_then(|info| info.url.as_deref())
            .and_then(|url| python_precompiled_filename_from_url(url, version));

        // A checksum-only entry (safe mode keeps no URL) pins a build. Only that build may
        // replace the entry: a newer one would re-pin it.
        let pinned = tv
            .lock_platforms
            .get(&target.to_key())
            .filter(|pi| pi.is_pinned_without_url());
        let build = if let Some(pinned) = pinned
            && let Some(checksum) = pinned.checksum.as_deref()
        {
            match self
                .find_precompiled_by_checksum(version, target, checksum)
                .await?
            {
                Some(build) => Some(build),
                None => return Ok(pinned.clone()),
            }
        } else {
            // Look up the precompiled release for this version and target platform
            self.fetch_precompiled_for_target(version, target, locked_filename.as_deref())
                .await?
        };
        let Some((tag, filename)) = build else {
            return Ok(PlatformInfo::default());
        };

        let url = format!(
            "https://github.com/astral-sh/python-build-standalone/releases/download/{tag}/{filename}"
        );

        // Fetch SHA256SUMS from the release to get the checksum
        let shasums_url = format!(
            "https://github.com/astral-sh/python-build-standalone/releases/download/{tag}/SHA256SUMS"
        );
        let mut checksum = fetch_checksum_from_shasums(&shasums_url, &filename).await;

        // Detect provenance for precompiled binaries
        let mut provenance = self.detect_precompiled_provenance();
        if provenance.is_some() {
            let artifact = crate::lockfile::generate::download_for_verification(
                &tv.request,
                &url,
                &mut checksum,
            )
            .await?;
            if !self
                .verify_github_artifact_attestations(
                    &crate::ui::progress_report::QuietReport::new(),
                    &artifact.path().join("artifact"),
                    version,
                    &url,
                )
                .await?
            {
                provenance = None;
            }
        }

        Ok(PlatformInfo {
            url: Some(url),
            checksum,
            provenance,
            ..Default::default()
        })
    }
}

/// The pyenv repository mise-versions reads python-build's definitions from.
const VERSIONS_HOST_PYENV_REPO: &str = "https://github.com/pyenv/pyenv.git";

/// mise-versions only describes the default pyenv repository; a fork set in `python.pyenv_repo`
/// can add or drop definitions, so its list has to come from the fork itself.
fn python_build_definitions_may_come_from_versions_host(settings: &Settings) -> bool {
    settings.python.pyenv_repo == VERSIONS_HOST_PYENV_REPO
}

/// The python-build listing to use from the versions host, or `None` to run python-build from a
/// pyenv clone instead: the host is turned off, has no list, or failed.
fn python_build_definitions_from_versions_host(
    host: eyre::Result<Option<Vec<VersionInfo>>>,
) -> Option<Vec<VersionInfo>> {
    match host {
        // Keep only what a pyenv clone gives, so the list cannot depend on where it came from:
        // a host `prerelease` flag would drop entries python leaves to PEP 440 matching.
        Ok(Some(versions)) => Some(python_build_version_infos(versions.into_iter().map(|v| {
            VersionInfo {
                version: v.version,
                created_at: v.created_at,
                ..Default::default()
            }
        }))),
        Ok(None) => None,
        Err(err) => {
            debug!("failed to list python-build definitions from the versions host: {err:#}");
            None
        }
    }
}

/// Shapes python-build's definitions into the python listing, wherever they came from.
fn python_build_version_infos(versions: impl IntoIterator<Item = VersionInfo>) -> Vec<VersionInfo> {
    versions
        .into_iter()
        // remove free-threaded pythons like 3.13t and 3.14t-dev
        .filter(|v| !regex!(r"\dt(-dev)?$").is_match(&v.version))
        .sorted_by_cached_key(|v| python_version_sort_key(&v.version))
        .collect()
}

/// When each definition file first appeared in the pyenv clone at `repo`.
fn git_python_build_definition_created_at(repo: &Path) -> eyre::Result<BTreeMap<String, String>> {
    let output = crate::cmd!(
        "git",
        "-C",
        repo.to_path_buf(),
        "-c",
        format!("safe.directory={}", repo.display()),
        "log",
        "--format=%cI",
        // A definition made by copying or renaming another (`3.15.0` from `3.15.0rc3`) is not an
        // addition to git's rename detection, so without this it would have no date at all.
        "--no-renames",
        "--diff-filter=A",
        "--name-only",
        "--",
        "plugins/python-build/share/python-build",
    )
    .read()?;
    Ok(parse_python_build_definition_created_at(&output))
}

fn parse_python_build_definition_created_at(output: &str) -> BTreeMap<String, String> {
    let mut created_at = BTreeMap::new();
    let mut current_timestamp = None;
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if !line.starts_with("plugins/") && crate::duration::parse_into_timestamp(line).is_ok() {
            current_timestamp = Some(line.to_string());
            continue;
        }
        if let Some(version) = line.strip_prefix("plugins/python-build/share/python-build/")
            && !version.contains('/')
            && let Some(timestamp) = &current_timestamp
        {
            created_at
                .entry(version.to_string())
                .or_insert_with(|| timestamp.clone());
        }
    }
    created_at
}

fn python_precompiled_created_at(date: &str) -> Option<String> {
    if date.len() != 8 || !date.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(format!(
        "{}-{}-{}T00:00:00Z",
        &date[..4],
        &date[4..6],
        &date[6..]
    ))
}

fn python_precompiled_filename_from_url(url: &str, version: &str) -> Option<String> {
    python_precompiled_parts_from_url(url, version).map(|(_, filename)| filename)
}

/// The python-build-standalone release `url` downloads `version` from, or
/// `None` when `url` is not that release's build of `version`.
fn python_precompiled_release_from_url(url: &str, version: &str) -> Option<String> {
    python_precompiled_parts_from_url(url, version).map(|(release, _)| release)
}

/// The release and archive name of the python-build-standalone download `url` names, when that
/// archive is the release's build of `version`. `url` is read as the download reads it, with dot
/// segments and backslashes resolved and the archive name percent-decoded, so these are the parts
/// of the file that is fetched, however the URL spells them.
fn python_precompiled_parts_from_url(url: &str, version: &str) -> Option<(String, String)> {
    let url = url::Url::parse(url).ok()?;
    let releases = url::Url::parse(PBS_RELEASE_DOWNLOAD_URL).ok()?;
    if url.origin() != releases.origin() {
        return None;
    }
    let (release, filename) = url.path().strip_prefix(releases.path())?.split_once('/')?;
    if release.len() != 8 || !release.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let filename = urlencoding::decode(filename).ok()?;
    (!filename.contains(['/', '\\'])
        && filename.starts_with(&format!("cpython-{version}+{release}-")))
    .then(|| (release.to_string(), filename.into_owned()))
}

/// Parse one line of the python-build-standalone index into `(version, release, filename)`.
///
/// mise-versions chose the line, and the whole of it becomes the last segment of the download
/// URL, so it must not get to choose anything but an asset name. A `/` or `\` in it would reach
/// another path on github.com (`/../`), and a `?` or `#` would cut the path short, so only the
/// characters python-build-standalone names its assets with are accepted.
fn parse_python_precompiled_line(line: &str) -> Option<(String, String, String)> {
    // cpython-3.9.5+20210525-… or cpython-3.9.5rc3+20210525-…
    let caps = regex!(r"^cpython-(\d+\.\d+\.[\da-z]+)\+(\d+)-[A-Za-z0-9_.+-]+$").captures(line)?;
    Some((
        caps[1].to_string(),
        caps[2].to_string(),
        caps[0].to_string(),
    ))
}

/// The releases with a build of `version` for `platform` in a python-build-standalone index.
fn python_precompiled_releases(manifest: &str, version: &str, platform: &str) -> BTreeSet<String> {
    manifest
        .lines()
        .filter(|line| line.contains(platform))
        .flat_map(parse_python_precompiled_line)
        .filter(|(candidate, _, _)| candidate == version)
        .map(|(_, release, _)| release)
        .collect()
}

/// The level of an x86_64 arch removed, so that `x86_64_v3` reads as `x86_64`.
fn python_arch_family(arch: &str) -> &str {
    ["_v2", "_v3", "_v4"]
        .iter()
        .find_map(|level| arch.strip_suffix(level))
        .unwrap_or(arch)
}

/// The platforms whose indexes can name the release of a pinned build: `platform` first,
/// then the other x86_64 levels of its OS.
fn python_precompiled_search_platforms(platform: &str) -> Vec<String> {
    let mut platforms = vec![platform.to_string()];
    if let Some((arch, os)) = platform.split_once('-')
        && python_arch_family(arch) == "x86_64"
    {
        for level in ["x86_64", "x86_64_v2", "x86_64_v3", "x86_64_v4"] {
            if level != arch {
                platforms.push(format!("{level}-{os}"));
            }
        }
    }
    platforms
}

/// The archive in a release's `SHA256SUMS` that has `checksum` and is `release`'s build of
/// `version` for the OS of `platform`. Any x86_64 microarchitecture level counts: the lock may
/// pin an `x86_64_v3` build where `platform` names the baseline one, or the other way around.
fn python_precompiled_pinned_filename(
    shasums: &str,
    version: &str,
    release: &str,
    platform: &str,
    checksum: &str,
) -> Option<String> {
    let (arch, os) = platform.split_once('-')?;
    let digest = checksum.strip_prefix("sha256:")?;
    let prefix = format!("cpython-{version}+{release}-");
    crate::hash::parse_shasums(shasums)
        .into_iter()
        .filter(|(filename, hash)| {
            hash.eq_ignore_ascii_case(digest)
                && parse_python_precompiled_line(filename).is_some()
                && filename
                    .strip_prefix(&prefix)
                    .and_then(|rest| rest.split_once('-'))
                    .is_some_and(|(candidate, rest)| {
                        python_arch_family(candidate) == python_arch_family(arch)
                            && rest
                                .strip_prefix(os)
                                .is_some_and(|rest| rest.starts_with('-'))
                    })
        })
        .map(|(filename, _)| filename)
        .min()
}

/// The `<arch>-<os>` python-build-standalone names `target`'s builds with. Settings decide for
/// the current platform, the target's own values for every other one.
fn python_precompiled_platform_for_target(settings: &Settings, target: &PlatformTarget) -> String {
    if target.is_current() {
        format!("{}-{}", python_arch(settings), python_os(settings))
    } else {
        format!(
            "{}-{}",
            python_arch_for_target(target),
            python_os_for_target(target)
        )
    }
}

/// False for a python-build-standalone `url` built for another OS than `target`'s,
/// unless `python.precompiled_os` asks for that build. The answer does not depend
/// on the host, which may not be the one that wrote the entry.
fn python_precompiled_url_suits_target(
    settings: &Settings,
    target: &PlatformTarget,
    url: &str,
) -> bool {
    if !url.contains("/python-build-standalone/releases/download/")
        || settings
            .python
            .precompiled_os
            .as_ref()
            .is_some_and(|os| url.contains(os.as_str()))
    {
        return true;
    }
    let own = match target.os_name() {
        "macos" => "-apple-darwin",
        "windows" => "-pc-windows-",
        "linux" => "-unknown-linux-",
        _ => return true,
    };
    ["-apple-darwin", "-pc-windows-", "-unknown-linux-"]
        .iter()
        .all(|os| *os == own || !url.contains(os))
}

fn select_python_precompiled(
    manifest: &str,
    version: &str,
    platform: &str,
    flavor: Option<&str>,
    locked_filename: Option<&str>,
) -> Option<(String, String)> {
    let flavor = flavor.map(str::to_string);
    let candidates = manifest
        .lines()
        .filter(|line| line.contains(platform))
        .flat_map(parse_python_precompiled_line)
        .filter(|(candidate, _, _)| candidate == version)
        .collect_vec();
    let select = |filename: Option<&str>| {
        candidates
            .iter()
            .filter(|(_, _, candidate)| {
                filename.map_or_else(
                    || filter_freethreaded(candidate, &flavor),
                    |filename| candidate == filename,
                )
            })
            .min_by_key(|(_, date, name)| {
                let install_type = if let Some(flavor) = flavor.as_deref() {
                    let name_without_ext = name.trim_end_matches(".tar.gz");
                    usize::from(!name_without_ext.ends_with(flavor))
                } else if name.contains("install_only_stripped") {
                    0
                } else if name.contains("install_only") {
                    1
                } else {
                    2
                };
                let date = date.parse::<i64>().unwrap_or_default();
                (install_type, -date)
            })
            .map(|(_, release, filename)| (release.clone(), filename.clone()))
    };
    select(locked_filename).or_else(|| select(None))
}

fn python_precompiled_url_path(settings: &Settings) -> String {
    if cfg!(windows) || cfg!(linux) || cfg!(macos) {
        format!(
            "python-precompiled-{}-{}.gz",
            python_arch(settings),
            python_os(settings)
        )
    } else {
        "python-precompiled.gz".into()
    }
}

fn validate_python_precompiled_settings(settings: &Settings) -> Result<()> {
    if let Some(arch) = &settings.python.precompiled_arch
        && let Some((precompiled_arch, precompiled_os)) = split_python_precompiled_triple(arch)
    {
        bail!(
            "invalid python.precompiled_arch={arch:?}: this looks like a target triple. \
             Set python.precompiled_arch={precompiled_arch:?} and \
             python.precompiled_os={precompiled_os:?} instead."
        );
    }
    if let Some(arch) = &settings.python.precompiled_arch
        && looks_like_python_precompiled_os_value(arch)
    {
        bail!(
            "invalid python.precompiled_arch={arch:?}: this looks like an OS value. \
             Use python.precompiled_os={arch:?} instead, and set python.precompiled_arch \
             to an architecture such as \"x86_64\" or \"aarch64\"."
        );
    }
    Ok(())
}

fn split_python_precompiled_triple(value: &str) -> Option<(&str, &str)> {
    ["-unknown-linux", "-apple-darwin", "-pc-windows"]
        .iter()
        .find_map(|os_marker| {
            let index = value.find(os_marker)?;
            (index > 0).then(|| (&value[..index], &value[index + 1..]))
        })
}

fn looks_like_python_precompiled_os_value(value: &str) -> bool {
    value.contains("unknown-linux")
        || value.contains("apple-darwin")
        || value.contains("pc-windows")
}

/// The python-build-standalone OS for the current platform. It follows the `os` setting, not
/// the OS mise was built for, because `Platform::current()` does too: `mise lock` with
/// `os = "macos"` on linux records this build under `macos-*`.
fn python_os(settings: &Settings) -> String {
    if let Some(os) = &settings.python.precompiled_os {
        return os.clone();
    }
    match settings.os() {
        "windows" => "pc-windows-msvc".into(),
        "macos" => "apple-darwin".into(),
        os => {
            let current = Platform::current();
            let libc = current.libc().unwrap_or("gnu");
            format!("unknown-{os}-{libc}")
        }
    }
}

fn python_arch(settings: &Settings) -> &str {
    if let Some(arch) = &settings.python.precompiled_arch {
        return arch.as_str();
    }
    let arch = settings.arch();
    resolve_python_arch(settings.os(), arch)
}

fn resolve_python_arch<'a>(os: &str, arch: &'a str) -> &'a str {
    let arch = match arch {
        "x64" => "x86_64",
        "arm64" => "aarch64",
        other => other,
    };
    if os == "windows" && arch != "aarch64" {
        "x86_64"
    } else if os == "linux" && arch == "x86_64" {
        if cfg!(target_feature = "avx512f") {
            "x86_64_v4"
        } else if cfg!(target_feature = "avx2") {
            "x86_64_v3"
        } else if cfg!(target_feature = "sse4.1") {
            "x86_64_v2"
        } else {
            "x86_64"
        }
    } else {
        arch
    }
}

fn python_precompiled_platform() -> String {
    let settings = Settings::get();
    let os = python_os(&settings);
    let arch = python_arch(&settings);
    if let Some(flavor) = &settings.python.precompiled_flavor {
        format!("{arch}-{os}-{flavor}")
    } else {
        format!("{arch}-{os}")
    }
}

/// Map a PlatformTarget OS to the python-build-standalone OS string.
fn python_os_for_target(target: &PlatformTarget) -> String {
    match target.os_name() {
        "macos" => "apple-darwin".to_string(),
        "windows" => "pc-windows-msvc".to_string(),
        _ => format!("unknown-linux-{}", target.libc().unwrap_or("gnu")),
    }
}

/// Map a PlatformTarget arch to the python-build-standalone arch string.
fn python_arch_for_target(target: &PlatformTarget) -> &'static str {
    match target.arch_name() {
        "arm64" => "aarch64",
        _ => "x86_64",
    }
}

/// Spell a PyPy release the way python-build's definitions do, e.g. `pypy3.10-7.3.17`, so the
/// same version string resolves whichever install path is taken.
///
/// `None` for the `nightly` entries: they point at rolling `pypy-c-jit-latest-*` artifacts on
/// buildbot, so the same version string would name different bytes on every install and the
/// recorded checksum would go stale immediately. python-build ships no nightly definitions either.
fn pypy_version_str(release: &PypyRelease) -> Option<String> {
    if !release
        .pypy_version
        .starts_with(|c: char| c.is_ascii_digit())
    {
        return None;
    }
    let mut parts = release.python_version.split('.');
    let major = parts.next()?;
    let minor = parts.next()?;
    if major.is_empty() || minor.is_empty() {
        return None;
    }
    Some(format!("pypy{major}.{minor}-{}", release.pypy_version))
}

/// Put the two halves of the python list together: pypy first, CPython after.
///
/// `python@latest` takes the tail, so CPython has to end up there. Concatenation rather than a
/// sort: each half keeps the order its own source published, and nothing here compares a pypy
/// version string against a CPython one — the two sources make no promise those are comparable.
fn merge_pypy_and_cpython(pypy: Vec<VersionInfo>, cpython: Vec<VersionInfo>) -> Vec<VersionInfo> {
    pypy.into_iter().chain(cpython).collect()
}

/// The `(platform, arch)` pair `versions.json` uses for the host, or `None` where PyPy publishes
/// no build — notably Windows on arm64.
fn pypy_platform_arch(os: &str, arch: &str) -> Option<(&'static str, &'static str)> {
    match (os, arch) {
        ("linux", "x64" | "x86_64") => Some(("linux", "x64")),
        ("linux", "arm64" | "aarch64") => Some(("linux", "aarch64")),
        ("macos", "x64" | "x86_64") => Some(("darwin", "x64")),
        ("macos", "arm64" | "aarch64") => Some(("darwin", "arm64")),
        ("windows", "x64" | "x86_64") => Some(("win64", "x64")),
        _ => None,
    }
}

/// Turn the PyPy index into version entries for `ls-remote` on `platform`/`arch`.
///
/// Releases with no archive for that pair are dropped: PyPy's platform coverage is uneven — 3.6 and
/// 3.7 have no macOS arm64 build at all — and listing one would let a bare `pypy3.7` resolve to a
/// version that then fails at download.
///
/// The order is PyPy's own: `versions.json` is newest-first, so reversing it gives oldest-first,
/// and a bare `pypy3.10` — which takes the last prefix match — lands on whatever upstream lists
/// as its most recent 3.10 build. Nothing here parses or compares the version strings; PyPy's
/// `7.3.4rc2` and friends are exactly the shapes a semver comparator gets wrong.
fn pypy_version_infos(releases: &[PypyRelease], platform: &str, arch: &str) -> Vec<VersionInfo> {
    releases
        .iter()
        .rev()
        .filter(|r| pypy_file_for(r, platform, arch).is_some())
        .filter_map(|r| {
            Some(VersionInfo {
                version: pypy_version_str(r)?,
                created_at: pypy_created_at(r.date.as_deref()),
                ..Default::default()
            })
        })
        // versions.json repeats a few releases verbatim
        .unique_by(|v| v.version.clone())
        .collect()
}

/// `versions.json` dates are plain `YYYY-MM-DD`; `created_at` wants a timestamp.
fn pypy_created_at(date: Option<&str>) -> Option<String> {
    let date = date?;
    if date.len() != 10 {
        return None;
    }
    Some(format!("{date}T00:00:00Z"))
}

fn pypy_file_for<'a>(release: &'a PypyRelease, platform: &str, arch: &str) -> Option<&'a PypyFile> {
    release
        .files
        .iter()
        .find(|f| f.platform == platform && f.arch == arch)
}

fn ensure_not_windows() -> eyre::Result<()> {
    if cfg!(windows) {
        bail!(
            "python cannot currently be compiled on windows with core:python, use vfox:python instead"
        );
    }
    Ok(())
}

fn filter_freethreaded(v: &str, flavor: &Option<String>) -> bool {
    flavor.as_ref().is_some_and(|f| f.contains("freethreaded")) || !v.contains("freethreaded")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts_with(key: &str, value: &str) -> ToolVersionOptions {
        opts_with_value(key, toml::Value::String(value.to_string()))
    }

    fn opts_with_value(key: &str, value: toml::Value) -> ToolVersionOptions {
        let mut opts = ToolVersionOptions::default();
        opts.opts.insert(key.to_string(), value);
        opts
    }

    /// Two entries in the shape `https://downloads.python.org/pypy/versions.json` publishes.
    const PYPY_VERSIONS_FIXTURE: &str = r#"[
      {
        "pypy_version": "7.3.17",
        "python_version": "3.10.14",
        "stable": true,
        "date": "2024-08-28",
        "files": [
          {"filename": "pypy3.10-v7.3.17-linux64.tar.bz2", "arch": "x64", "platform": "linux",
           "download_url": "https://downloads.python.org/pypy/pypy3.10-v7.3.17-linux64.tar.bz2"},
          {"filename": "pypy3.10-v7.3.17-aarch64.tar.bz2", "arch": "aarch64", "platform": "linux",
           "download_url": "https://downloads.python.org/pypy/pypy3.10-v7.3.17-aarch64.tar.bz2"},
          {"filename": "pypy3.10-v7.3.17-macos_arm64.tar.bz2", "arch": "arm64", "platform": "darwin",
           "download_url": "https://downloads.python.org/pypy/pypy3.10-v7.3.17-macos_arm64.tar.bz2"},
          {"filename": "pypy3.10-v7.3.17-win64.zip", "arch": "x64", "platform": "win64",
           "download_url": "https://downloads.python.org/pypy/pypy3.10-v7.3.17-win64.zip"}
        ]
      },
      {
        "pypy_version": "7.3.23",
        "python_version": "2.7.18",
        "stable": true,
        "date": "2026-05-01",
        "files": [
          {"filename": "pypy2.7-v7.3.23-linux64.tar.bz2", "arch": "x64", "platform": "linux",
           "download_url": "https://downloads.python.org/pypy/pypy2.7-v7.3.23-linux64.tar.bz2"}
        ]
      },
      {
        "pypy_version": "nightly",
        "python_version": "3.10",
        "files": [
          {"filename": "pypy-c-jit-latest-linux64.tar.bz2", "arch": "x64", "platform": "linux",
           "download_url": "https://buildbot.pypy.org/nightly/py3.10/pypy-c-jit-latest-linux64.tar.bz2"}
        ]
      }
    ]"#;

    fn pypy_fixture() -> Vec<PypyRelease> {
        serde_json::from_str(PYPY_VERSIONS_FIXTURE).unwrap()
    }

    /// The nightly entry is dropped: its `download_url` is a rolling `pypy-c-jit-latest-*`
    /// artifact, so a pinned version + recorded checksum could never stay true.
    #[test]
    fn pypy_versions_are_spelled_like_python_build_definitions() {
        let releases = pypy_fixture();
        assert_eq!(releases.len(), 3);
        assert_eq!(
            releases.iter().filter_map(pypy_version_str).collect_vec(),
            vec!["pypy3.10-7.3.17", "pypy2.7-7.3.23"]
        );
    }

    #[test]
    fn pypy_platform_arch_covers_what_pypy_publishes() {
        assert_eq!(pypy_platform_arch("linux", "x64"), Some(("linux", "x64")));
        assert_eq!(
            pypy_platform_arch("linux", "arm64"),
            Some(("linux", "aarch64"))
        );
        assert_eq!(pypy_platform_arch("macos", "x64"), Some(("darwin", "x64")));
        assert_eq!(
            pypy_platform_arch("macos", "arm64"),
            Some(("darwin", "arm64"))
        );
        assert_eq!(pypy_platform_arch("windows", "x64"), Some(("win64", "x64")));
        // pypy ships no windows arm64 build
        assert_eq!(pypy_platform_arch("windows", "arm64"), None);
    }

    #[test]
    fn pypy_file_lookup_picks_the_host_archive() {
        let releases = pypy_fixture();
        let release = &releases[0];
        assert_eq!(
            pypy_file_for(release, "win64", "x64").map(|f| f.filename.as_str()),
            Some("pypy3.10-v7.3.17-win64.zip")
        );
        assert_eq!(
            pypy_file_for(release, "darwin", "arm64").map(|f| f.filename.as_str()),
            Some("pypy3.10-v7.3.17-macos_arm64.tar.bz2")
        );
        assert!(pypy_file_for(release, "win64", "aarch64").is_none());
        // the 2.7 release publishes linux only
        assert!(pypy_file_for(&releases[1], "win64", "x64").is_none());
    }

    #[test]
    fn pypy_created_at_becomes_a_timestamp() {
        assert_eq!(
            pypy_created_at(Some("2024-08-28")).as_deref(),
            Some("2024-08-28T00:00:00Z")
        );
        assert_eq!(pypy_created_at(None), None);
        assert_eq!(pypy_created_at(Some("2024-08")), None);
    }

    /// `versions.json` repeats a handful of releases verbatim (`7.3.6rc1` appears twice for each
    /// of 2.7/3.7/3.8), which would otherwise show up twice in `ls-remote`.
    #[test]
    fn pypy_version_infos_dedupes_and_dates() {
        let mut releases = pypy_fixture();
        let dupe = releases[0].clone();
        releases.push(dupe);
        let infos = pypy_version_infos(&releases, "linux", "x64");
        // the fixture is index order, so the list is that reversed: the 3.10 release is last in
        // the input (as the duplicate) and therefore first here
        assert_eq!(
            infos.iter().map(|v| v.version.as_str()).collect_vec(),
            vec!["pypy3.10-7.3.17", "pypy2.7-7.3.23"]
        );
        assert_eq!(infos[0].created_at.as_deref(), Some("2024-08-28T00:00:00Z"));
    }

    /// The list is upstream's own order reversed, with nothing parsing the version strings.
    /// `versions.json` is newest-first, and a bare `pypy3.10` takes the last prefix match, so the
    /// newest 3.10 has to end up last among the 3.10 entries.
    #[test]
    fn pypy_version_infos_follow_the_index_order_reversed() {
        let json = r#"[
          {"pypy_version": "7.3.19", "python_version": "3.10.16", "date": "2025-02-26",
           "files": [{"filename": "a", "arch": "x64", "platform": "linux", "download_url": "u"}]},
          {"pypy_version": "7.3.17", "python_version": "3.10.14", "date": "2024-08-28",
           "files": [{"filename": "b", "arch": "x64", "platform": "linux", "download_url": "u"}]},
          {"pypy_version": "7.3.4rc2", "python_version": "2.7.18", "date": "2021-04-01",
           "files": [{"filename": "c", "arch": "x64", "platform": "linux", "download_url": "u"}]},
          {"pypy_version": "7.3.4", "python_version": "2.7.18", "date": "2021-04-04",
           "files": [{"filename": "d", "arch": "x64", "platform": "linux", "download_url": "u"}]}
        ]"#;
        let releases: Vec<PypyRelease> = serde_json::from_str(json).unwrap();
        let listed = pypy_version_infos(&releases, "linux", "x64")
            .into_iter()
            .map(|v| v.version)
            .collect_vec();

        // exactly the input read backwards — note 7.3.4 sits *before* 7.3.4rc2 upstream, and that
        // is preserved rather than "corrected" by comparing the strings
        assert_eq!(
            listed,
            vec![
                "pypy2.7-7.3.4",
                "pypy2.7-7.3.4rc2",
                "pypy3.10-7.3.17",
                "pypy3.10-7.3.19"
            ]
        );
        // a bare `pypy3.10` takes the last prefix match
        assert_eq!(
            listed.iter().rfind(|v| v.starts_with("pypy3.10-")).unwrap(),
            "pypy3.10-7.3.19"
        );
    }

    /// PyPy's platform coverage is uneven, so a version listed on one host may have no archive on
    /// another. Listing it there would let a bare `pypy2.7` resolve to something uninstallable.
    #[test]
    fn pypy_version_infos_drops_releases_with_no_archive_for_the_platform() {
        let releases = pypy_fixture();
        let listed = |platform, arch| {
            pypy_version_infos(&releases, platform, arch)
                .into_iter()
                .map(|v| v.version)
                .collect_vec()
        };
        // the 2.7 fixture release publishes linux/x64 only
        assert_eq!(listed("win64", "x64"), vec!["pypy3.10-7.3.17"]);
        assert_eq!(listed("linux", "aarch64"), vec!["pypy3.10-7.3.17"]);
        assert_eq!(
            listed("linux", "x64"),
            vec!["pypy2.7-7.3.23", "pypy3.10-7.3.17"]
        );
        // neither fixture release publishes darwin/x64
        assert!(listed("darwin", "x64").is_empty());
        // and the order is the fixture's, reversed — 2.7 sits after 3.10 in the input
        assert_eq!(
            pypy_fixture()
                .iter()
                .filter_map(pypy_version_str)
                .collect_vec(),
            vec!["pypy3.10-7.3.17", "pypy2.7-7.3.23"]
        );
    }

    /// `python@latest` resolves against the end of the list, so the merged list puts pypy first
    /// and CPython after — by concatenation, without comparing any two version strings.
    #[test]
    fn merged_list_keeps_cpython_last() {
        let vi = |v: &str| VersionInfo {
            version: v.to_string(),
            ..Default::default()
        };
        let pypy = vec![vi("pypy2.7-7.3.23"), vi("pypy3.10-7.3.17")];
        let cpython = vec![vi("3.12.0"), vi("3.13.1")];

        let merged = merge_pypy_and_cpython(pypy.clone(), cpython)
            .into_iter()
            .map(|v| v.version)
            .collect_vec();

        assert_eq!(merged.last().unwrap(), "3.13.1");
        assert!(merged[..pypy.len()].iter().all(|v| v.starts_with("pypy")));
        assert!(merged[pypy.len()..].iter().all(|v| !v.starts_with("pypy")));
    }

    #[test]
    fn python_options_reads_patch_sysconfig() {
        assert!(PythonOptions::new(&ToolVersionOptions::default()).patch_sysconfig());
        assert!(!PythonOptions::new(&opts_with("patch_sysconfig", "false")).patch_sysconfig());
        assert!(!PythonOptions::new(&opts_with("patch_sysconfig", "FALSE")).patch_sysconfig());
        assert!(!PythonOptions::new(&opts_with("patch_sysconfig", "0")).patch_sysconfig());
        assert!(
            !PythonOptions::new(&opts_with_value(
                "patch_sysconfig",
                toml::Value::Boolean(false)
            ))
            .patch_sysconfig()
        );
        assert!(PythonOptions::new(&opts_with("patch_sysconfig", "1")).patch_sysconfig());
        assert!(PythonOptions::new(&opts_with("patch_sysconfig", "00")).patch_sysconfig());
    }

    #[test]
    fn python_options_reads_virtualenv() {
        let opts = opts_with("virtualenv", ".venv");
        assert_eq!(PythonOptions::new(&opts).virtualenv(), Some(".venv"));
    }

    #[test]
    fn python_lockfile_options_include_patch_sysconfig_but_not_virtualenv() {
        let mut opts = opts_with("patch_sysconfig", "false");
        opts.opts.insert(
            "virtualenv".to_string(),
            toml::Value::String(".venv".to_string()),
        );

        assert_eq!(
            PythonOptions::new(&opts).lockfile_options(),
            BTreeMap::from([("patch_sysconfig".to_string(), "false".to_string())])
        );

        let opts = opts_with("patch_sysconfig", "true");
        assert!(PythonOptions::new(&opts).lockfile_options().is_empty());
    }

    #[test]
    fn dates_definitions_that_git_sees_as_renames() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let defs = repo.join("plugins/python-build/share/python-build");
        std::fs::create_dir_all(&defs).unwrap();
        let git = |date: &str, args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .env("GIT_COMMITTER_DATE", date)
                .env("GIT_AUTHOR_DATE", date)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        git("2026-01-01T00:00:00Z", &["init", "-q"]);
        let body = "install_package \"Python-3.15.0rc3\" \"https://example.com/py.tgz#abc\"\n";
        std::fs::write(defs.join("3.15.0rc3"), body).unwrap();
        git("2026-01-01T00:00:00Z", &["add", "."]);
        git("2026-01-01T00:00:00Z", &["commit", "-q", "-m", "rc3"]);
        std::fs::rename(defs.join("3.15.0rc3"), defs.join("3.15.0")).unwrap();
        git("2026-02-02T00:00:00Z", &["add", "-A"]);
        git("2026-02-02T00:00:00Z", &["commit", "-q", "-m", "final"]);

        let created_at = git_python_build_definition_created_at(repo).unwrap();
        // Git spells UTC `Z` or `+00:00` depending on its version, so compare instants.
        let created: jiff::Timestamp = created_at["3.15.0"].parse().unwrap();
        assert_eq!(created, "2026-02-02T00:00:00Z".parse().unwrap());
    }

    #[test]
    fn parses_python_build_definition_created_at() {
        let output = "\
2026-06-11T12:34:56+00:00
plugins/python-build/share/python-build/3.14.6
plugins/python-build/share/python-build/3.13.8

2026-06-01T01:02:03+00:00
plugins/python-build/share/python-build/3.14.5
plugins/python-build/share/python-build/patches/3.14.5/foo.patch
";

        assert_eq!(
            parse_python_build_definition_created_at(output),
            BTreeMap::from([
                (
                    "3.13.8".to_string(),
                    "2026-06-11T12:34:56+00:00".to_string()
                ),
                (
                    "3.14.5".to_string(),
                    "2026-06-01T01:02:03+00:00".to_string()
                ),
                (
                    "3.14.6".to_string(),
                    "2026-06-11T12:34:56+00:00".to_string()
                ),
            ])
        );
    }

    #[test]
    fn parses_python_precompiled_created_at() {
        assert_eq!(
            python_precompiled_created_at("20260611").as_deref(),
            Some("2026-06-11T00:00:00Z")
        );
        assert_eq!(python_precompiled_created_at("2026-06-11"), None);
        assert_eq!(python_precompiled_created_at("notadate"), None);
    }

    #[test]
    fn precompiled_parts_are_those_of_the_archive_the_url_downloads() {
        let base = "https://github.com/astral-sh/python-build-standalone/releases/download";
        let archive = "cpython-3.12.13+20260728-x86_64-unknown-linux-gnu-install_only.tar.gz";
        let other = "cpython-3.11.15+20260728-x86_64-unknown-linux-gnu-install_only.tar.gz";
        let found = Some(("20260728", archive));
        for (url, expected) in [
            (format!("{base}/20260728/{archive}"), found),
            // GitHub's own download links spell the `+` as `%2B`
            (
                format!("{base}/20260728/{}", archive.replace('+', "%2B")),
                found,
            ),
            // a dot segment that leaves the archive as it is
            (format!("{base}/20260728/./{archive}"), found),
            // dot segments, also behind backslashes, that lead to another version's archive
            (
                format!("{base}/20260728/cpython-3.12.13+20260728-x/../{other}"),
                None,
            ),
            (
                format!("{base}/20260728/cpython-3.12.13+20260728-x\\..\\{other}"),
                None,
            ),
            (
                format!("{base}/20260728/cpython-3.12.13+20260728-x%2F..%2F{other}"),
                None,
            ),
            (format!("{base}/20260728/{other}"), None),
            (format!("{base}/2026-07-28/{archive}"), None),
            (
                format!("https://example.com/releases/download/20260728/{archive}"),
                None,
            ),
        ] {
            assert_eq!(
                python_precompiled_parts_from_url(&url, "3.12.13"),
                expected.map(|(release, filename)| (release.to_string(), filename.to_string())),
                "{url}"
            );
        }
    }

    #[test]
    fn lists_python_precompiled_releases() {
        let manifest = "\
cpython-3.12.16+20261208-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz
cpython-3.12.16+20261201-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz
cpython-3.12.16+20261201-x86_64-unknown-linux-gnu-install_only.tar.gz
cpython-3.12.15+20261123-x86_64-unknown-linux-gnu-install_only.tar.gz
";
        let releases = python_precompiled_releases(manifest, "3.12.16", "x86_64-unknown-linux-gnu");
        assert_eq!(
            releases.into_iter().collect::<Vec<_>>(),
            ["20261201", "20261208"]
        );
    }

    #[test]
    fn finds_python_precompiled_archive_by_checksum_across_x86_64_levels() {
        let digest = "a".repeat(64);
        let checksum = format!("sha256:{digest}");
        let filename = "cpython-3.12.16+20261201-x86_64_v3-unknown-linux-gnu-install_only.tar.gz";
        let shasums = format!("{digest}  {filename}\n");
        let find = |platform: &str| {
            python_precompiled_pinned_filename(&shasums, "3.12.16", "20261201", platform, &checksum)
        };
        for platform in ["x86_64-unknown-linux-gnu", "x86_64_v2-unknown-linux-gnu"] {
            assert_eq!(find(platform).as_deref(), Some(filename));
        }
        let uppercase = format!("sha256:{}", digest.to_uppercase());
        assert!(
            python_precompiled_pinned_filename(
                &shasums,
                "3.12.16",
                "20261201",
                "x86_64-unknown-linux-gnu",
                &uppercase
            )
            .is_some()
        );
        assert_eq!(find("x86_64-unknown-linux-musl"), None);
        assert_eq!(find("aarch64-unknown-linux-gnu"), None);
    }

    #[test]
    fn searches_other_x86_64_levels_after_the_platform_itself() {
        assert_eq!(
            python_precompiled_search_platforms("x86_64_v3-unknown-linux-gnu"),
            [
                "x86_64_v3-unknown-linux-gnu",
                "x86_64-unknown-linux-gnu",
                "x86_64_v2-unknown-linux-gnu",
                "x86_64_v4-unknown-linux-gnu"
            ]
        );
        assert_eq!(
            python_precompiled_search_platforms("aarch64-apple-darwin"),
            ["aarch64-apple-darwin"]
        );
    }

    #[test]
    fn parses_python_precompiled_filename_from_url() {
        let url = "https://github.com/astral-sh/python-build-standalone/releases/download/20260728/cpython-3.12.13+20260728-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz";
        assert_eq!(
            python_precompiled_filename_from_url(url, "3.12.13").as_deref(),
            Some("cpython-3.12.13+20260728-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz")
        );
        assert_eq!(python_precompiled_filename_from_url(url, "3.12.12"), None);
        assert_eq!(
            python_precompiled_filename_from_url(
                "https://example.com/releases/download/20260728/cpython-3.12.13+20260728.tar.gz",
                "3.12.13"
            ),
            None
        );
    }

    #[tokio::test]
    async fn attestations_vouch_only_for_the_build_of_the_requested_version() {
        use crate::config::settings::SettingsPartial;
        use confique::Layer;

        let _guard = crate::test::SettingsGuard::lock();
        let mut partial = SettingsPartial::empty();
        partial.python.github_attestations = Some(true);
        Settings::reset(Some(partial));
        let backend = PythonPlugin::new();
        let pr = crate::ui::progress_report::QuietReport::new();
        let tarball = PathBuf::from("/nonexistent/cpython.tar.gz");
        // the same release's build of another python version, and a URL
        // outside python-build-standalone's releases
        for url in [
            "https://github.com/astral-sh/python-build-standalone/releases/download/20260728/cpython-3.11.15+20260728-x86_64-unknown-linux-gnu-install_only.tar.gz",
            "https://example.com/cpython-3.12.13+20260728-x86_64-unknown-linux-gnu-install_only.tar.gz",
            // a signed mirror URL: the error must not print its signature
            "https://ci:hunter2@mirror.example/cpython-3.12.13.tar.gz?X-Amz-Signature=sig-1234",
        ] {
            let err = backend
                .verify_github_artifact_attestations(&pr, &tarball, "3.12.13", url)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("is not a python-build-standalone build of python@3.12.13"),
                "{url}: {err}"
            );
            for secret in ["hunter2", "sig-1234", "mirror.example"] {
                assert!(!err.contains(secret), "{url}: {err}");
            }
        }
    }

    #[test]
    fn parses_python_precompiled_line() {
        let platform = "x86_64-unknown-linux-gnu";
        let filename =
            "cpython-3.12.13+20260728-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz";
        assert_eq!(
            parse_python_precompiled_line(filename),
            Some((
                "3.12.13".to_string(),
                "20260728".to_string(),
                filename.to_string()
            ))
        );
        for filename in [
            "cpython-3.14.0rc3+20260728-aarch64-apple-darwin-install_only.tar.gz",
            "cpython-3.13.5+20260728-x86_64-unknown-linux-gnu-freethreaded+pgo+lto-full.tar.zst",
            "cpython-3.12.13+20260728-x86_64-pc-windows-msvc-shared-install_only.tar.gz",
        ] {
            assert!(
                parse_python_precompiled_line(filename).is_some(),
                "{filename}"
            );
        }
        // The line ends up in the download URL, so it must not name anything but a file
        for suffix in [
            "/../../../../../../evil/payload/releases/download/v1/python.tar.gz",
            r"\..\..\..\..\..\..\evil\payload\releases\download\v1\python.tar.gz",
            "/%2e%2e/%2e%2e/20250101/cpython-3.12.12+20250101-x86_64-unknown-linux-gnu.tar.gz",
            "?x=.tar.gz",
            "#.tar.gz",
        ] {
            let line = format!("{filename}{suffix}");
            assert_eq!(parse_python_precompiled_line(&line), None, "{line}");
            assert_eq!(
                select_python_precompiled(&line, "3.12.13", platform, None, None),
                None,
                "{line}"
            );
        }
    }

    #[test]
    fn selects_locked_python_precompiled_release() {
        let manifest = "\
cpython-3.12.13+20260728-x86_64-unknown-linux-gnu-install_only.tar.gz
cpython-3.12.13+20260728-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz
cpython-3.12.13+20260728-x86_64-unknown-linux-gnu-install_only_stripped+freethreaded.tar.gz
cpython-3.12.13+20260805-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz
";
        let platform = "x86_64-unknown-linux-gnu";

        assert_eq!(
            select_python_precompiled(
                manifest,
                "3.12.13",
                platform,
                None,
                Some("cpython-3.12.13+20260728-x86_64-unknown-linux-gnu-install_only.tar.gz")
            ),
            Some((
                "20260728".to_string(),
                "cpython-3.12.13+20260728-x86_64-unknown-linux-gnu-install_only.tar.gz".to_string()
            ))
        );
        assert_eq!(
            select_python_precompiled(manifest, "3.12.13", platform, None, None),
            Some((
                "20260805".to_string(),
                "cpython-3.12.13+20260805-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz"
                    .to_string()
            ))
        );
        assert_eq!(
            select_python_precompiled(
                manifest,
                "3.12.13",
                platform,
                None,
                Some(
                    "cpython-3.12.13+20260728-x86_64-unknown-linux-gnu-install_only_stripped+freethreaded.tar.gz"
                )
            ),
            Some((
                "20260728".to_string(),
                "cpython-3.12.13+20260728-x86_64-unknown-linux-gnu-install_only_stripped+freethreaded.tar.gz"
                    .to_string()
            ))
        );
        assert_eq!(
            select_python_precompiled(
                manifest,
                "3.12.13",
                platform,
                None,
                Some(
                    "cpython-3.12.13+20250101-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz"
                )
            ),
            Some((
                "20260805".to_string(),
                "cpython-3.12.13+20260805-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz"
                    .to_string()
            ))
        );
    }

    #[test]
    fn test_python_identity_options_include_patches_only_when_compiling() {
        use crate::config::settings::SettingsPartial;
        use confique::Layer;

        let _guard = crate::test::SettingsGuard::lock();
        let backend = PythonPlugin::new();
        let identity = |compile: Option<bool>, patched: bool| {
            let mut partial = SettingsPartial::empty();
            partial.python.compile = compile;
            if patched {
                partial.python.patch_url = Some("https://example.com/fix.patch".parse().unwrap());
                partial.python.patches_directory = Some(PathBuf::from("/etc/python-patches"));
            }
            Settings::reset(Some(partial));
            crate::backend::static_helpers::test_identity_options(&backend, "3.12.1", &[])
        };

        // A precompiled python never sees the patches.
        assert_eq!(identity(Some(false), true), identity(Some(false), false));
        assert_eq!(identity(None, true), identity(None, false));

        let plain = identity(Some(true), false);
        let patched = identity(Some(true), true);
        assert_ne!(patched, plain);
        assert_eq!(
            patched.get("python.patch_url").map(String::as_str),
            Some("https://example.com/fix.patch")
        );
        assert_eq!(
            patched.get("python.patches_directory").map(String::as_str),
            Some("/etc/python-patches")
        );
        Settings::reset(None);
    }

    fn python_build_definition(version: &str, created_at: &str) -> VersionInfo {
        VersionInfo {
            version: version.to_string(),
            created_at: Some(created_at.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn test_python_build_definitions_from_versions_host_are_shaped_like_pyenv() {
        let host = vec![
            python_build_definition("3.13.0", "2024-10-07T00:00:00.000Z"),
            VersionInfo {
                prerelease: Some(true),
                rolling: true,
                release_url: Some("https://example.com/3.14.0a1".to_string()),
                ..python_build_definition("3.14.0a1", "2024-10-15T00:00:00.000Z")
            },
            python_build_definition("3.13t-dev", "2024-05-08T00:00:00.000Z"),
            python_build_definition("miniconda3-latest", "2019-01-01T00:00:00.000Z"),
            python_build_definition("3.13.0t", "2024-10-07T00:00:00.000Z"),
            python_build_definition("pypy3.10-7.3.17", "2024-08-29T00:00:00.000Z"),
        ];
        let versions = python_build_definitions_from_versions_host(Ok(Some(host)))
            .expect("a host list is used");
        // The filter, order and fields a pyenv clone's `python-build --definitions` gives.
        assert_eq!(
            versions
                .into_iter()
                .map(|v| (
                    v.version,
                    v.created_at,
                    v.prerelease,
                    v.rolling,
                    v.release_url
                ))
                .collect::<Vec<_>>(),
            [
                ("pypy3.10-7.3.17", "2024-08-29T00:00:00.000Z"),
                ("miniconda3-latest", "2019-01-01T00:00:00.000Z"),
                ("3.13.0", "2024-10-07T00:00:00.000Z"),
                ("3.14.0a1", "2024-10-15T00:00:00.000Z"),
            ]
            .map(|(v, at)| (v.to_string(), Some(at.to_string()), None, false, None))
        );
    }

    #[test]
    fn test_python_build_definitions_fall_back_to_pyenv_without_a_host_list() {
        assert!(python_build_definitions_from_versions_host(Ok(None)).is_none());
        assert!(python_build_definitions_from_versions_host(Err(eyre!("status 500"))).is_none());
    }

    #[test]
    fn test_python_build_definitions_from_versions_host_need_the_default_pyenv_repo() {
        let mut settings = Settings::default();
        settings.python.pyenv_repo = VERSIONS_HOST_PYENV_REPO.to_string();
        assert!(python_build_definitions_may_come_from_versions_host(
            &settings
        ));
        settings.python.pyenv_repo = "https://github.com/example/pyenv.git".to_string();
        assert!(!python_build_definitions_may_come_from_versions_host(
            &settings
        ));
    }

    #[test]
    fn test_versions_host_pyenv_repo_is_the_default() {
        let _guard = crate::test::SettingsGuard::lock();
        assert_eq!(Settings::get().python.pyenv_repo, VERSIONS_HOST_PYENV_REPO);
    }

    #[test]
    fn test_validate_python_precompiled_settings_rejects_os_as_arch() {
        let mut settings = Settings::default();
        settings.python.precompiled_arch = Some("unknown-linux-musl".to_string());

        let err = validate_python_precompiled_settings(&settings).unwrap_err();
        assert!(err.to_string().contains("python.precompiled_os"));
    }

    #[test]
    fn test_validate_python_precompiled_settings_rejects_triple_as_arch() {
        let mut settings = Settings::default();
        settings.python.precompiled_arch = Some("x86_64-unknown-linux-musl".to_string());

        let err = validate_python_precompiled_settings(&settings).unwrap_err();
        let err = err.to_string();
        assert!(err.contains("python.precompiled_arch=\"x86_64\""));
        assert!(err.contains("python.precompiled_os=\"unknown-linux-musl\""));
    }

    #[test]
    fn test_validate_python_precompiled_settings_accepts_arch() {
        let mut settings = Settings::default();
        settings.python.precompiled_arch = Some("x86_64".to_string());

        validate_python_precompiled_settings(&settings).unwrap();
    }

    #[test]
    fn test_python_platform_follows_os_and_arch_settings() {
        let mut settings = Settings {
            os: Some("macos".to_string()),
            arch: Some("arm64".to_string()),
            ..Default::default()
        };
        assert_eq!(python_os(&settings), "apple-darwin");
        assert_eq!(python_arch(&settings), "aarch64");

        // no microarchitecture level, which only linux builds have
        settings.arch = Some("x64".to_string());
        assert_eq!(python_arch(&settings), "x86_64");

        settings.os = Some("windows".to_string());
        assert_eq!(python_os(&settings), "pc-windows-msvc");
        assert_eq!(python_arch(&settings), "x86_64");
    }

    #[test]
    fn test_python_precompiled_url_suits_target() {
        let settings = Settings::default();
        let url = |triple: &str| {
            format!(
                "https://github.com/astral-sh/python-build-standalone/releases/download/\
                 20260101/cpython-3.14.0+20260101-aarch64-{triple}-install_only_stripped.tar.gz"
            )
        };
        let target = PlatformTarget::new(Platform::parse("macos-arm64").unwrap());
        let suits = |url: &str| python_precompiled_url_suits_target(&settings, &target, url);
        assert!(suits(&url("apple-darwin")));
        assert!(!suits(&url("unknown-linux-gnu")));
        assert!(!suits(&url("pc-windows-msvc")));
        assert!(suits(
            "https://example.com/cpython-unknown-linux-gnu.tar.gz"
        ));

        // A build `precompiled_os` asks for is kept, whichever host checks it.
        let mut settings = Settings::default();
        settings.python.precompiled_os = Some("unknown-linux-gnu".to_string());
        for platform in ["macos-arm64", "windows-x64", "linux-x64"] {
            let target = PlatformTarget::new(Platform::parse(platform).unwrap());
            let suits = |url: &str| python_precompiled_url_suits_target(&settings, &target, url);
            assert!(suits(&url("unknown-linux-gnu")), "{platform}");
        }
    }

    #[test]
    fn test_resolve_python_arch_windows_x64() {
        assert_eq!(resolve_python_arch("windows", "x64"), "x86_64");
        assert_eq!(resolve_python_arch("windows", "x86_64"), "x86_64");
    }

    #[test]
    fn test_resolve_python_arch_windows_arm64() {
        assert_eq!(resolve_python_arch("windows", "arm64"), "aarch64");
        assert_eq!(resolve_python_arch("windows", "aarch64"), "aarch64");
    }

    #[test]
    fn test_resolve_python_arch_linux_x64() {
        // Exact variant depends on CPU features at compile time,
        // but it should always start with "x86_64"
        assert!(resolve_python_arch("linux", "x64").starts_with("x86_64"));
    }

    #[test]
    fn test_resolve_python_arch_linux_arm64() {
        assert_eq!(resolve_python_arch("linux", "arm64"), "aarch64");
    }

    #[test]
    fn test_resolve_python_arch_macos() {
        assert_eq!(resolve_python_arch("macos", "arm64"), "aarch64");
        assert_eq!(resolve_python_arch("macos", "x64"), "x86_64");
    }

    #[test]
    fn test_python_os_for_target_linux_libc() {
        use crate::backend::platform_target::PlatformTarget;
        use crate::platform::Platform;

        let target = PlatformTarget::new(Platform::parse("linux-x64").unwrap());
        assert_eq!(python_os_for_target(&target), "unknown-linux-gnu");

        let target = PlatformTarget::new(Platform::parse("linux-x64-musl").unwrap());
        assert_eq!(python_os_for_target(&target), "unknown-linux-musl");
    }
}
