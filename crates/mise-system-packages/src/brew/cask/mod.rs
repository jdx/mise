use std::io::{Read, Seek, SeekFrom};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
};

use async_trait::async_trait;
use jdx_err::{WrapErr, bail, err};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;
use walkdir::WalkDir;

use super::caveats::Caveats;
use super::prefix;
use crate::options::ManagerPackageOptions;
use crate::updates::{PackageUpdate, UpdateState};
use crate::{
    InstallOpts, PackageManagement, PackageRequest, PackageState, PackageStatus,
    SystemPackageManager,
};
use jdx_err::Result;
use mise_ui::multi_progress_report::MultiProgressReport;
use mise_ui::progress_report::{ProgressIcon, SingleReport};
use mise_ui::sudo;
use mise_util::cmd::CmdLineRunner;
#[cfg(unix)]
use mise_util::file::remove_all_at;
use mise_util::file::{self, ExtractOptions, ExtractionFormat};
use mise_util::git::{CloneOptions, Git};
use mise_util::hash;
use mise_util::http::{HTTP, HTTP_FETCH};

mod app_version;
mod artifacts;
mod bulk;
mod fetch;
mod flight;
pub mod paths;
mod prestage;
mod requirements;
mod running;
mod state;
mod zap;

use app_version::*;
use artifacts::*;
use fetch::*;
use flight::*;
pub(super) use mise_brew_metadata::cask::*;
use paths::*;
use prestage::*;
use requirements::*;
use running::*;
use state::*;
pub use state::{CaskFormulae, apply_cask_prune_plan, cask_formula_dependencies, cask_prune_plan};
use zap::*;
pub use zap::{CaskZapPlan, plan_cask_zap};

const API_BASE: &str = "https://formulae.brew.sh/api";
const HOMEBREW_CASK_RAW: &str = "https://raw.githubusercontent.com/Homebrew/homebrew-cask";
const CASK_SHIM_RB: &str = include_str!("../cask_shim.rb");
/// where `app` artifacts are linked when [`APP_DIR_ENV`] is unset
const DEFAULT_APP_DIR: &str = "/Applications";
/// user-facing override for the `app` artifact destination, mirroring
/// `brew install --appdir`; see [`target_app_dir`] and
/// docs/bootstrap/packages/brew.md
const APP_DIR_ENV: &str = "MISE_BREW_CASK_OPT_APPDIR";
const MAX_NESTED_CASK_ARCHIVES: usize = 16;

/// Drives the cask install pipeline for one of two managers.
///
/// `brew-cask` resolves metadata from Homebrew and shares its Caskroom;
/// `macos-app` takes an inline declaration and records ownership under mise's
/// own state directory. Everything between those two ends — download, checksum,
/// extraction, adoption, and the app swap — is identical, so both are the same
/// manager configured differently, as with `flatpak` and `flatpak-user`.
pub struct BrewCaskManager {
    manager: CaskManager,
    /// The user was asked to install Ruby for tap definitions and said no, which
    /// also holds for the dependencies that are resolved during the install.
    ruby_declined: AtomicBool,
}

struct InstallAncestry<'a> {
    tokens: &'a BTreeSet<String>,
    /// Tokens the user asked for, so a cask requested alongside its parent is
    /// still recorded as requested when it is installed as the parent's dependency.
    requested: &'a BTreeSet<String>,
    inherited_appdir: Option<&'a Path>,
    /// Casks of this run that are already extracted.
    prestaged: &'a Prestaged,
    caveats: &'a Caveats,
}

impl<'a> InstallAncestry<'a> {
    fn root(
        requested: &'a BTreeSet<String>,
        prestaged: &'a Prestaged,
        caveats: &'a Caveats,
    ) -> Self {
        static ROOT: std::sync::LazyLock<BTreeSet<String>> =
            std::sync::LazyLock::new(BTreeSet::new);
        Self {
            tokens: &ROOT,
            requested,
            inherited_appdir: None,
            prestaged,
            caveats,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InstallMode {
    Install,
    Upgrade,
}

/// Preserves matching recorded versions in both modes and self-updating casks
/// during installation; explicit upgrades may assess their live bundle versions.
/// The tokens of the requested casks (the last segment of a tapped name).
fn requested_tokens(pkgs: &[PackageRequest]) -> BTreeSet<String> {
    pkgs.iter()
        .filter_map(|pkg| pkg.name.rsplit('/').next())
        .map(str::to_string)
        .collect()
}

const ALREADY_INSTALLED: &str = "already installed";
const ALREADY_CURRENT: &str = "already up to date";
const SKIPPED_LATEST: &str = "skipped: cask version is latest";
const SKIPPED_APP_CURRENT: &str = "skipped: installed app is current or newer";
const SKIPPED_APP_INCOMPARABLE: &str = "skipped: installed app version is incomparable";
const SKIPPED_APP_UNREADABLE: &str = "skipped: installed app version is unreadable";
const SKIPPED_PKG_CURRENT: &str = "skipped: installed package is current or newer";
const SKIPPED_PKG_INCOMPARABLE: &str =
    "skipped: installed package version is unreadable or incomparable";

fn should_skip_installed(cask: &Cask, version: &str, mode: InstallMode) -> bool {
    version == cask.version || (mode == InstallMode::Install && cask.auto_updates)
}

/// Returns a user-facing reason to preserve an installed cask, or `None` to proceed.
/// Self-updating upgrades require a single owned app with readable, outdated live
/// metadata that is not running. Receipt lookup failures propagate as errors.
fn installed_skip_reason(
    cask: &Cask,
    artifacts: &CaskArtifacts,
    previous: Option<&CaskReceipt>,
    version: Option<&str>,
    mode: InstallMode,
) -> Result<Option<&'static str>> {
    if mode == InstallMode::Upgrade && cask.version == "latest" {
        return Ok(Some(SKIPPED_LATEST));
    }
    if previous.is_some_and(|receipt| receipt.version == cask.version)
        && command_wrapper_needs_repair(cask, artifacts)?
    {
        return Ok(None);
    }
    if version.is_some_and(|version| should_skip_installed(cask, version, mode))
        && declared_apps_are_owned(cask, artifacts, previous)?
    {
        return Ok(Some(if mode == InstallMode::Install {
            ALREADY_INSTALLED
        } else {
            ALREADY_CURRENT
        }));
    }
    if mode != InstallMode::Upgrade || !cask.auto_updates {
        return Ok(None);
    }
    let Some(receipt) = previous else {
        return Ok(Some("skipped: no installed app ownership record"));
    };
    if receipt.version == cask.version {
        return Ok(Some(ALREADY_CURRENT));
    }
    if artifacts.apps.is_empty() && !artifacts.pkgs.is_empty() {
        // A pkg-only cask has no bundle to read, so the macOS package receipts
        // stand in for the live app version. An unreadable receipt skips, like
        // an unreadable app version.
        let versions = pkg_receipt_versions(&receipt.pkg_ids).unwrap_or_default();
        if let Some(reason) = pkg_upgrade_skip_reason(&cask.version, &versions) {
            return Ok(Some(reason));
        }
        // As for an app artifact, leave a running self-updater alone.
        if pkg_app_is_running(&receipt.pkg_ids) {
            return Ok(Some("skipped: installed app is running and updates itself"));
        }
        return Ok(None);
    }
    let [app] = artifacts.apps.as_slice() else {
        return Ok(Some("skipped: requires a single owned app"));
    };
    let app_path = cask_app_target_path(cask, app.target_name()?)?;
    let live_path = match receipt.apps.as_slice() {
        [owned] if paths_resolve_to_same_target(owned, &app_path) => app_path,
        // An appdir change can relocate the one bundle this receipt owns.  Do
        // not generalize this to changed artifacts, multiple apps, or an
        // incomplete receipt: those do not prove that the old bundle is the
        // same thing the new declaration will install.  The new destination
        // remains unowned and is therefore checked by install_app_for before
        // it can be replaced.
        [owned]
            if owned.parent() != app_path.parent() && owned.file_name() == app_path.file_name() =>
        {
            owned.clone()
        }
        _ => {
            return Ok(Some("skipped: app target differs from ownership record"));
        }
    };
    // A suite is a plain folder with no version of its own. Replacing it
    // blindly could downgrade it or drop what the app added to it.
    if is_suite_cask(cask) {
        return Ok(Some("skipped: installed app suite updates itself"));
    }
    let Ok(live) = read_app_version(&live_path) else {
        return Ok(Some(unreadable_app_version_reason(&live_path)));
    };
    if !app_version_outdated(
        &cask.version,
        live.short.as_deref(),
        live.build.as_deref(),
        Some(&receipt.version),
    ) {
        let (short, build) = (live.short.as_deref(), live.build.as_deref());
        return Ok(Some(if app_version_reached(&cask.version, short, build) {
            SKIPPED_APP_CURRENT
        } else {
            SKIPPED_APP_INCOMPARABLE
        }));
    }
    if app_is_running(&live_path) {
        return Ok(Some("skipped: installed app is running and updates itself"));
    }
    Ok(None)
}

/// The outcome for a cask whose current version cannot be installed here: an
/// installed version stays as it is, and without one there is nothing to offer.
fn keep_installed(cask: &Cask, reason: &str, mode: InstallMode) -> Result<String> {
    if mise_installed_cask_version(cask)?.is_none() {
        bail!("{}", blocked_message(cask, reason));
    }
    let outcome = match current_reason(cask, mode)? {
        Some(current) => current.to_string(),
        // not named, because an app that updates itself is past what mise recorded
        None => format!("kept the installed version: {} {reason}", cask.version),
    };
    info!("{}:{}: {outcome}", cask.label(), cask.token);
    Ok(outcome)
}

fn blocked_message(cask: &Cask, reason: &str) -> String {
    format!("{}:{}: {} {reason}", cask.label(), cask.token, cask.version)
}

/// Why an installed cask has no newer version to offer, whether or not that
/// version runs here.
fn current_reason(cask: &Cask, mode: InstallMode) -> Result<Option<&'static str>> {
    let installed = mise_installed_cask_version(cask)?;
    if installed.as_deref() == Some(&cask.version) {
        return Ok(Some(ALREADY_CURRENT));
    }
    // A version that cannot be installed may have artifacts mise cannot read.
    let Ok(artifacts) = cask_artifacts(cask) else {
        return Ok(None);
    };
    let reason = installed_skip_reason(
        cask,
        &artifacts,
        previous_receipt(cask)?.as_ref(),
        installed.as_deref(),
        mode,
    )?;
    Ok(reason.filter(|reason| {
        matches!(
            *reason,
            ALREADY_INSTALLED
                | ALREADY_CURRENT
                | SKIPPED_LATEST
                | SKIPPED_APP_CURRENT
                | SKIPPED_PKG_CURRENT
        )
    }))
}

/// Whether the cask installs a `suite`, which [`cask_artifacts`] lists among
/// its apps.
fn is_suite_cask(cask: &Cask) -> bool {
    has_artifact_type(cask, "suite")
}

/// Whether the cask installs an `input_method`, which [`cask_artifacts`] also
/// lists among its apps.
fn is_input_method_cask(cask: &Cask) -> bool {
    has_artifact_type(cask, "input_method")
}

fn has_artifact_type(cask: &Cask, kind: &str) -> bool {
    cask.artifacts
        .iter()
        .any(|artifact| artifact_type(artifact) == kind)
}

/// Whether any app bundle a pkg cask's receipts installed is running.
fn pkg_app_is_running(pkg_ids: &[String]) -> bool {
    pkg_receipt_apps(pkg_ids)
        .iter()
        .any(|app| app_is_running(app))
}

/// Why the installed app's version could not be read. mise refuses to read
/// through a directory that untrusted users can write to, so a bundle
/// installed that way (by an older mise or another installer) says so and how
/// to fix it. The write test matches `open_trusted_directory`: anyone may
/// write, or the group may and it is not one of the current user's.
fn unreadable_app_version_reason(app: &Path) -> &'static str {
    let writable_by_others = |path: &Path| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let Ok(metadata) = path.symlink_metadata() else {
                return false;
            };
            if !metadata.is_dir() {
                return false;
            }
            let mode = metadata.permissions().mode();
            if mode & 0o002 != 0 {
                return true;
            }
            if mode & 0o020 == 0 {
                return false;
            }
            let gid = metadata.gid();
            let uid = nix::unistd::geteuid().as_raw();
            let trusted_group = gid == nix::unistd::getegid().as_raw()
                || Some(gid) == sudo_invoking_id(uid, "SUDO_GID")
                || current_process_groups().is_ok_and(|groups| groups.contains(&gid));
            !trusted_group
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            false
        }
    };
    if writable_by_others(app) || writable_by_others(&app.join("Contents")) {
        "skipped: installed app is writable by other users; run `chmod -R go-w` on it to allow upgrades"
    } else {
        SKIPPED_APP_UNREADABLE
    }
}

/// Decides a self-updating pkg cask's upgrade from its installed package
/// receipt versions. One receipt at or past the cask version means the software
/// updated itself. A cask can list receipts with unrelated numbering (a shared
/// licensing helper, say), so incomparable ones are ignored rather than
/// blocking the upgrade, and only a comparable, older receipt triggers it.
/// Placeholder versions such as `0` are neither older nor current, so they are
/// ignored too.
fn pkg_upgrade_skip_reason(cask_version: &str, versions: &[String]) -> Option<&'static str> {
    let cask_short = cask_version.split(',').next().unwrap_or(cask_version);
    let mut outdated = false;
    for version in versions {
        if app_version_outdated(cask_version, Some(version), None, None) {
            outdated = true;
        } else if matches!(
            compare_app_versions(version, cask_short),
            Some(std::cmp::Ordering::Equal | std::cmp::Ordering::Greater)
        ) {
            return Some(SKIPPED_PKG_CURRENT);
        }
    }
    if outdated {
        None
    } else {
        Some(SKIPPED_PKG_INCOMPARABLE)
    }
}

trait CaskArtifactsExt {
    fn print_install_plan(&self, cask: &Cask) -> Result<()>;
    #[cfg(test)]
    fn app_target_paths(&self) -> Result<Vec<PathBuf>>;
    fn app_target_paths_for(&self, cask: &Cask) -> Result<Vec<PathBuf>>;
    fn binary_targets_for(&self, cask: &Cask) -> Result<Vec<PathBuf>>;
    fn font_target_paths(&self) -> Result<Vec<PathBuf>>;
    fn completion_target_paths(&self, cask: &Cask) -> Result<Vec<PathBuf>>;
    fn generic_artifact_targets(&self) -> Result<Vec<PathBuf>>;
}

impl CaskArtifactsExt for CaskArtifacts {
    fn print_install_plan(&self, cask: &Cask) -> Result<()> {
        miseprintln!("install cask {}/{}", cask.token, cask.version);
        for app in &self.apps {
            // Resolved, not raw: an absolute target in cask metadata is
            // relocated into the app directory override, so printing the
            // declared name would name a path the install never touches.
            miseprintln!(
                "link app {}",
                cask_app_target_path(cask, app.target_name()?)?.display()
            );
        }
        for binary in &self.binaries {
            miseprintln!("link binary {}", binary.target_name()?);
        }
        for wrapper in &self.command_wrappers {
            miseprintln!("link command wrapper {}", wrapper.target_name()?);
        }
        for pkg in &self.pkgs {
            miseprintln!("install pkg {}", pkg.source);
        }
        for installer in &self.installers {
            if installer.sudo {
                miseprintln!("run installer {} with sudo", installer.executable);
            } else {
                miseprintln!("run installer {}", installer.executable);
            }
        }
        for artifact in &self.generic {
            miseprintln!("install artifact {}", artifact.target);
        }
        for font in &self.fonts {
            miseprintln!("install font {}", font.source);
        }
        for completion in &self.completions {
            miseprintln!(
                "install {} completion {}",
                completion.shell.name(),
                completion.source
            );
        }
        for generated in &self.generated_completions {
            miseprintln!("generate completions from {}", generated.executable);
        }
        Ok(())
    }

    #[cfg(test)]
    fn app_target_paths(&self) -> Result<Vec<PathBuf>> {
        let mut targets = Vec::with_capacity(self.apps.len());
        let mut bundle_names = BTreeSet::new();
        for app in &self.apps {
            let name = app.target_name()?;
            let target = app_target_path(name)?;
            let bundle = app_bundle_name(name)?;
            // Explicit targets can differ in appdir but still overwrite the
            // same basename in the shared Caskroom staging directory. Reject
            // Unicode caseless matches conservatively: the appdir and Caskroom
            // may use different filesystems. Canonical caseless matching needs
            // NFD before and after case folding (lowercasing misses e.g. ϐ/β).
            // Normalize only the key, preserving the original install paths.
            let bundle_key = unicase::UniCase::new(bundle.nfd().collect::<String>())
                .to_folded_case()
                .nfd()
                .collect::<String>();
            if targets.contains(&target) || !bundle_names.insert(bundle_key) {
                bail!(
                    "brew-cask: duplicate app target '{}' (Caskroom bundle '{bundle}')",
                    target.display()
                );
            }
            targets.push(target);
        }
        Ok(targets)
    }

    fn app_target_paths_for(&self, cask: &Cask) -> Result<Vec<PathBuf>> {
        let mut targets = Vec::with_capacity(self.apps.len());
        let mut bundle_names = BTreeSet::new();
        for app in &self.apps {
            let name = app.target_name()?;
            let target = cask_app_target_path(cask, name)?;
            let bundle = app_bundle_name(name)?;
            let bundle_key = unicase::UniCase::new(bundle.nfd().collect::<String>())
                .to_folded_case()
                .nfd()
                .collect::<String>();
            if targets.contains(&target) || !bundle_names.insert(bundle_key) {
                bail!(
                    "brew-cask: duplicate app target '{}' (Caskroom bundle '{bundle}')",
                    target.display()
                );
            }
            targets.push(target);
        }
        Ok(targets)
    }

    fn binary_targets_for(&self, cask: &Cask) -> Result<Vec<PathBuf>> {
        let appdir = cask_appdir_for(cask, &self.apps)?;
        self.binaries
            .iter()
            .map(|binary| binary.target_path_for(cask, &appdir))
            .chain(
                self.command_wrappers
                    .iter()
                    .map(|wrapper| wrapper.target_path_for(cask)),
            )
            .collect()
    }

    fn font_target_paths(&self) -> Result<Vec<PathBuf>> {
        self.fonts.iter().map(font_target_path).collect()
    }

    fn completion_target_paths(&self, cask: &Cask) -> Result<Vec<PathBuf>> {
        let mut targets = self
            .completions
            .iter()
            .map(CompletionArtifact::target_path)
            .collect::<Result<Vec<_>>>()?;
        for generated in &self.generated_completions {
            targets.extend(generated.target_paths(cask)?);
        }
        targets.sort();
        targets.dedup();
        Ok(targets)
    }

    fn generic_artifact_targets(&self) -> Result<Vec<PathBuf>> {
        self.generic
            .iter()
            .map(|artifact| generic_artifact_target_path(&artifact.target))
            .collect()
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
struct CaskReceipt {
    #[serde(default)]
    schema_version: u8,
    version: String,
    /// Self-updating apps are allowed to drift from the downloaded cask. For
    /// these casks the receipt, rather than a stale Caskroom app copy, is the
    /// durable ownership record.
    #[serde(default)]
    auto_updates: bool,
    /// App bundles owned through metadata only, without a duplicate in the
    /// versioned Caskroom directory (self-updating or adopted apps).
    #[serde(default)]
    metadata_only_apps: Vec<PathBuf>,
    #[serde(default)]
    apps: Vec<PathBuf>,
    #[serde(default)]
    binaries: Vec<PathBuf>,
    #[serde(default)]
    fonts: Vec<PathBuf>,
    #[serde(default)]
    completions: Vec<PathBuf>,
    #[serde(default)]
    flight_directories: Vec<PathBuf>,
    #[serde(default)]
    generic: Vec<PathBuf>,
    #[serde(default)]
    pkg_ids: Vec<String>,
    #[serde(default)]
    targets: Vec<CaskTargetRecord>,
    #[serde(default)]
    prune_safe: bool,
    #[serde(default)]
    prune_blocker: Option<String>,
    /// Absent from receipts written before mise recorded `zap` stanzas
    #[serde(default, skip_serializing_if = "Option::is_none")]
    zap: Option<CaskZapRecord>,
    /// Whether the cask came from `homebrew/cask`. Absent from receipts written
    /// before mise recorded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    official_tap: Option<bool>,
}

impl CaskReceipt {
    /// Targets owned through the standard artifact stanzas.
    fn standard_targets(&self) -> impl Iterator<Item = &PathBuf> {
        self.apps
            .iter()
            .chain(&self.binaries)
            .chain(&self.fonts)
            .chain(&self.completions)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
struct CaskTargetRecord {
    path: PathBuf,
    fingerprint: CaskTargetFingerprint,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    uninstall: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
struct CaskTargetFingerprint {
    kind: CaskTargetKind,
    digest: String,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum CaskTargetKind {
    File,
    Directory,
    Symlink,
}

#[derive(Debug, Serialize)]
struct CaskTransactionJournal<'a> {
    schema_version: u8,
    token: &'a str,
    version: &'a str,
    completed: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct CaskPruneCandidate {
    pub token: String,
    pub version: String,
    /// Why a plain prune would have skipped this cask, when `--force` overrode
    /// it. A forced removal deletes only the recorded targets mise can still
    /// attribute to the cask, so anything the cask's own scripts set up stays.
    pub forced: Option<String>,
    /// What `--zap` removes besides the cask, set by [`plan_cask_zap`]
    pub zap: Option<CaskZapPlan>,
    version_dir: PathBuf,
    receipt: CaskReceipt,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaskPruneSkip {
    pub token: String,
    pub reason: String,
    /// Whether `--force` would remove the cask anyway. Only skips that mean
    /// "cannot prove it is unchanged" qualify; a cask mise cannot attribute
    /// to itself is never forced.
    pub forceable: bool,
}

#[derive(Debug, Default, Clone)]
pub struct CaskPrunePlan {
    pub remove: Vec<CaskPruneCandidate>,
    pub skipped: Vec<CaskPruneSkip>,
}

#[derive(Debug, Default)]
struct CaskDependencyClosure {
    casks: BTreeMap<(String, Option<String>), String>,
    formulae: BTreeMap<(String, Option<String>), PackageRequest>,
    /// Casks that stay at an older version because the current one cannot run
    /// here. The closure has the dependencies of the current version, and the
    /// older one may have others, which no receipt records.
    held: BTreeSet<String>,
}

impl CaskPrunePlan {
    pub fn is_empty(&self) -> bool {
        self.remove.is_empty()
    }
}

impl Default for BrewCaskManager {
    fn default() -> Self {
        Self::new()
    }
}

impl BrewCaskManager {
    pub fn new() -> Self {
        Self {
            manager: CaskManager::BrewCask,
            ruby_declined: AtomicBool::new(false),
        }
    }

    pub(crate) fn new_macos_app() -> Self {
        Self {
            manager: CaskManager::MacosApp,
            ruby_declined: AtomicBool::new(false),
        }
    }

    /// Whether resolving a cask may install Ruby to evaluate its tap definition.
    fn may_provision_ruby(&self, opts: &InstallOpts) -> bool {
        !opts.dry_run && !self.ruby_declined.load(Ordering::Relaxed)
    }

    /// Processes current-version cask requests in the selected install mode.
    /// Dry runs report decisions without staging; real runs report per-cask progress
    /// and stop at the first failure. Explicit version requests return an error.
    async fn install_with_manager_options(
        &self,
        pkgs: &[PackageRequest],
        opts: &InstallOpts,
        manager_options: &ManagerPackageOptions,
        mode: InstallMode,
    ) -> Result<()> {
        if self.manager.uses_homebrew_caskroom()
            && let Some(p) = pkgs.iter().find(|p| p.version.is_some())
        {
            bail!("brew casks are installed at their current version ('{p}')");
        }
        let requested = requested_tokens(pkgs);
        // printed when this returns, below everything else
        let caveats = Caveats::default();
        if opts.dry_run {
            // Gated like the real install: previewing a macos-app apply must
            // not create a Homebrew prefix that applying it never would.
            if self.manager.uses_homebrew_caskroom() {
                prefix::bootstrap(true)?;
            }
            let prestaged = Prestaged::default();
            for pkg in pkgs {
                let root = InstallAncestry::root(&requested, &prestaged, &caveats);
                self.install_one_with_ancestors(pkg, opts, None, root, manager_options, mode)
                    .await?;
            }
            return Ok(());
        }
        let mpr = MultiProgressReport::get();
        let batch = mpr.init_footer(Some(self.manager.label()), pkgs.len());
        let prestaged = prestage_archives(pkgs, mode, &mpr, self.manager, manager_options).await;
        for (index, pkg) in pkgs.iter().enumerate() {
            let pr: Box<dyn SingleReport> =
                mpr.add(&format!("{}:{}", self.manager.label(), pkg.name));
            let root = InstallAncestry::root(&requested, &prestaged, &caveats);
            match self
                .install_one_with_ancestors(pkg, opts, Some(&*pr), root, manager_options, mode)
                .await
            {
                Ok(version) => {
                    super::finish_package(&mpr, &*pr, version, index + 1, pkgs.len());
                    batch.advance(1);
                }
                Err(err) => {
                    pr.finish_with_icon("failed".to_string(), ProgressIcon::Error);
                    return Err(err);
                }
            }
        }
        batch.finish(true);
        Ok(())
    }

    /// Resolve the metadata for one request.
    ///
    /// An inline declaration short-circuits the Homebrew lookup entirely. A
    /// `macos-app` request without one is a config error, not a reason to go
    /// asking Homebrew about a token it has never heard of.
    async fn resolve_cask(
        &self,
        req: &PackageRequest,
        manager_options: &ManagerPackageOptions,
        provision_ruby: bool,
    ) -> Result<Cask> {
        resolve_cask_for(self.manager, req, manager_options, provision_ruby, None).await
    }

    /// Installs a cask while detecting dependency cycles and preserving ownership.
    /// Returns the installed version or a message explaining why it was skipped.
    /// Dependencies use install mode. The requested cask's eligibility is checked
    /// before staging and again under the installation lock before replacement.
    async fn install_one_with_ancestors(
        &self,
        req: &PackageRequest,
        opts: &InstallOpts,
        pr: Option<&dyn SingleReport>,
        ancestry: InstallAncestry<'_>,
        manager_options: &ManagerPackageOptions,
        mode: InstallMode,
    ) -> Result<String> {
        let cask = resolve_cask_for(
            self.manager,
            req,
            manager_options,
            self.may_provision_ruby(opts),
            ancestry.inherited_appdir,
        )
        .await?;
        if ancestry.tokens.contains(&cask.token) {
            bail!("brew-cask:{}: dependency cycle detected", cask.token);
        }
        let mut ancestors = ancestry.tokens.clone();
        ancestors.insert(cask.token.clone());
        // Only the Homebrew-backed manager shares the Caskroom, so only it can
        // find a token that Homebrew itself owns.
        if cask.manager.uses_homebrew_caskroom()
            && let Some(version) = homebrew_installed_version(&cask.token)?
        {
            info!(
                "brew-cask:{}: installed and managed by Homebrew; leaving unchanged",
                cask.token
            );
            return Ok(version);
        }
        let artifacts = cask_artifacts(&cask);
        if let Ok(artifacts) = &artifacts {
            validate_platform_support(&cask, artifacts)?;
        }
        // Before anything is downloaded, installed as a dependency or replaced.
        if let Some(reason) = blocked_reason(&cask, self.may_provision_ruby(opts)).await {
            return keep_installed(&cask, &reason, mode);
        }
        let mut artifacts = artifacts?;
        // Validate the whole app batch before dependencies, downloads, or hooks
        // can mutate anything, including when producing a dry-run plan.
        artifacts.app_target_paths_for(&cask)?;
        let installed_version = mise_installed_cask_version(&cask)?;
        // Read before the download for the fast-path skip and the dry-run
        // plan only. Anything that mutates must use the read taken under the
        // installation lock below, since another process can install or
        // retarget this token while the archive is in flight.
        let pre_download_ownership = previous_receipt(&cask)?;
        if let Some(reason) = installed_skip_reason(
            &cask,
            &artifacts,
            pre_download_ownership.as_ref(),
            installed_version.as_deref(),
            mode,
        )? {
            info!("brew-cask:{}: {reason}", cask.token);
            return Ok(reason.to_string());
        }
        for conflict in &cask.conflicts_with.cask {
            if !installed_versions(cask.manager, conflict).is_empty() {
                bail!(
                    "brew-cask:{}: conflicts with installed cask {}",
                    cask.token,
                    conflict
                );
            }
        }
        if !cask.depends_on.formula.is_empty() {
            let dependencies = cask
                .depends_on
                .formula
                .iter()
                .map(|name| PackageRequest {
                    name: name.clone(),
                    version: None,
                    tap_url: None,
                    desired: super::super::PackageDesiredState::Present,
                })
                .collect::<Vec<_>>();
            super::BrewManager::new()
                .install(&dependencies, opts)
                .await?;
        }
        for dependency in &cask.depends_on.cask {
            let request = PackageRequest {
                name: dependency.clone(),
                version: None,
                tap_url: None,
                desired: super::super::PackageDesiredState::Present,
            };
            Box::pin(self.install_one_with_ancestors(
                &request,
                opts,
                None,
                InstallAncestry {
                    tokens: &ancestors,
                    requested: ancestry.requested,
                    inherited_appdir: cask.appdir.as_deref(),
                    prestaged: ancestry.prestaged,
                    caveats: ancestry.caveats,
                },
                manager_options,
                InstallMode::Install,
            ))
            .await?;
        }
        // brew-cask defers to Homebrew by token, which macos-app cannot do: the
        // conflict is at the shared app directory, not the token.
        if opts.dry_run {
            warn_existing_app_targets(&cask, pre_download_ownership.as_ref(), &artifacts.apps)?;
            artifacts.print_install_plan(&cask)?;
            return Ok(cask.version);
        }
        if cask.manager.uses_homebrew_caskroom() {
            prefix::bootstrap(false)?;
        }
        // Fetched first: it needs no lock, and a failure here leaves no stage,
        // which another install of this cask may share, and no pending journal,
        // which would make the next apply replace an app that is still there.
        prepare_tap_library(&cask, &artifacts, pr).await?;
        // Held until the install ends, however it ends: dropping it removes the
        // tree and releases its lock.
        let prestaged = ancestry.prestaged.take(&cask);
        let git_stage;
        let stage = match &prestaged {
            Some(prestaged) => prestaged.path().to_path_buf(),
            None if cask.url.ends_with(".git") => {
                git_stage = fetch_git_clone_and_stage(&cask, pr)?;
                git_stage.path().to_owned()
            }
            None => {
                let archive = fetch_archive(&cask, pr).await?;
                extract_archive(&cask, &archive, pr)?
            }
        };
        // Keyed by the requested name, not `cask.token`. The two differ for a
        // tap-qualified name, a trusted alias, or an old token, and the request
        // is what the adoption opt-in was recorded against. Looking up the
        // token instead would miss the opt-in and replace the bundle, costing
        // the app its macOS TCC grants; it would also conflate two casks from
        // different taps that share a token.
        let adopt_requested = manager_options.brew_cask_adopt(&req.name);
        let adopt = adopt_requested && installed_version.is_none();
        if adopt && !cask.auto_updates {
            validate_adoptable_apps(&cask, &stage, &artifacts.apps)?;
        }
        // Both managers install into the same application directory, so the
        // shared lock is taken first, then the manager's own records lock.
        let _app_lock = lock_app_mutations()?;
        let _caskroom_lock = lock_caskroom(cask.manager)?;
        recover_flight_backups()?;
        if cask.manager.uses_homebrew_caskroom() {
            ensure_homebrew_did_not_take_ownership(&cask.token, &stage)?;
        }
        // Re-read under the lock: another process may have installed or
        // retargeted this token while the archive was downloading.
        let locked_ownership = previous_receipt(&cask)?;
        if let Some(reason) = installed_skip_reason(
            &cask,
            &artifacts,
            locked_ownership.as_ref(),
            mise_installed_cask_version(&cask)?.as_deref(),
            mode,
        )? {
            file::remove_all(stage)?;
            info!("brew-cask:{}: {reason}", cask.token);
            return Ok(reason.to_string());
        }
        let previous_binaries = previous_binary_targets(&cask)?;
        let previous_fonts = previous_font_targets(&cask)?;
        let previous_completions = previous_completion_targets(&cask)?;
        let previous_flight_symlinks = previous_flight_symlink_targets(&cask)?;
        let previous_flight_directories = previous_flight_directory_targets(&cask)?;
        let previous_generic = previous_generic_targets(&cask)?;
        let caskroom_token = caskroom_token_dir(cask.manager, &cask.token);
        let caskroom = caskroom_version_dir(cask.manager, &cask.token, &cask.version);
        let tmp_caskroom = caskroom_tmp_dir(&cask);
        file::remove_all(&tmp_caskroom)?;
        file::create_dir_all(&tmp_caskroom)?;
        let appdir = cask_appdir_for(&cask, &artifacts.apps)?;
        let mut journal = CaskTransactionJournal {
            schema_version: 1,
            token: &cask.token,
            version: &cask.version,
            completed: Vec::new(),
        };
        let mut flight_targets = FlightTargetTransaction::default();
        flight_targets.receipt_caskroom = Some(caskroom.clone());
        flight_targets.previous_symlinks = previous_flight_symlinks.iter().cloned().collect();
        flight_targets.previous_directories = previous_flight_directories.into_iter().collect();
        write_cask_journal(cask.manager, &journal)?;
        let current_completions = artifacts.completion_target_paths(&cask)?;
        for target in &current_completions {
            ensure_completion_target_replaceable(&cask, &artifacts, target)?;
        }
        // Match Homebrew's artifact phases: preflight runs before app installation.
        // An appdir-based preflight command therefore sees only a previously installed app.
        execute_flight_steps_recording(
            &cask,
            &artifacts.preflight_steps,
            &stage,
            &appdir,
            "preflight_steps",
            &mut journal,
            &mut flight_targets,
        )?;
        execute_lifecycle_hook(&cask, &stage, &appdir, "preflight", pr).await?;
        if has_lifecycle_hook(&cask, "preflight") {
            record_cask_action(cask.manager, &mut journal, "preflight_hook")?;
        }
        // Homebrew leaves artifacts from the installed version available to
        // preflight. Back them up only after preflight so guards and commands
        // can observe those links during an upgrade. A structured preflight
        // step that replaces one has already protected it transactionally.
        for target in &previous_flight_symlinks {
            flight_targets.protect(target)?;
        }
        let installers = artifacts
            .installers
            .iter()
            .map(|installer| expand_installer_artifact(&cask, installer, &stage, &appdir))
            .collect::<Vec<_>>();
        run_installers_before_durabilizing(
            &stage,
            &tmp_caskroom,
            &installers,
            &mut flight_targets,
            |index| record_cask_action(cask.manager, &mut journal, &format!("installer[{index}]")),
        )?;
        // Preflight, hooks, and installers may have launched a self-updating
        // app since the last skip check. Check before copying and again at the
        // swap in install_app; copying a large bundle takes a while. Such an
        // upgrade owns exactly one app, so a deferral has replaced nothing.
        let defer_running = mode == InstallMode::Upgrade && cask.auto_updates;
        if defer_running {
            for app in &artifacts.apps {
                if app_is_running(&cask_app_target_path(&cask, app.target_name()?)?) {
                    return leave_running_app(&cask, &mut flight_targets, &tmp_caskroom, &stage);
                }
            }
            // A relocation has no bundle at the new appdir yet. Recheck the
            // old receipt targets as well: one may have launched after the
            // first skip decision, and cleanup must never remove a running
            // self-updater.
            if let Some(receipt) = &locked_ownership {
                for app in &receipt.apps {
                    if app_is_running(app) {
                        return leave_running_app(
                            &cask,
                            &mut flight_targets,
                            &tmp_caskroom,
                            &stage,
                        );
                    }
                }
            }
            // A pkg-only cask names no app, so check the bundles its package
            // receipts installed. Nothing has been installed yet at this point.
            // The locked receipt's IDs find what the installed version put
            // down even if the cask has since changed its pkgutil patterns.
            if artifacts.apps.is_empty() && !artifacts.pkgs.is_empty() {
                let mut pkg_ids = artifacts.pkg_ids.clone();
                if let Some(receipt) = &locked_ownership {
                    pkg_ids.extend(receipt.pkg_ids.iter().cloned());
                }
                pkg_ids.sort();
                pkg_ids.dedup();
                if pkg_app_is_running(&pkg_ids) {
                    return leave_running_app(&cask, &mut flight_targets, &tmp_caskroom, &stage);
                }
            }
        }
        let mut metadata_only_apps = Vec::new();
        for (index, app) in artifacts.apps.iter().enumerate() {
            // Resolved per app: one declaration can own one target and not
            // another, and a changed artifact name points at a target that no
            // receipt covers.
            // Decided from the receipt read under the lock, not the
            // pre-download one: a concurrent retarget would otherwise leave a
            // stale receipt claiming the old target is still owned, and this
            // replacement would skip adoption entirely.
            let require_unowned = requires_unowned_target(
                cask.manager,
                cask.appdir.is_some(),
                locked_ownership.as_ref(),
                &cask_app_target_path(&cask, app.target_name()?)?,
            );
            // Taking over an unowned target is opt-in. brew-cask keeps its own
            // rule, keyed on the token having no installed version.
            let adopt = if cask.manager.uses_homebrew_caskroom() {
                adopt
            } else {
                adopt_requested && require_unowned
            };
            let suggest_adopt = adopt_would_keep_app(
                cask.manager,
                adopt_requested,
                installed_version.is_some(),
                locked_ownership.as_ref(),
                &cask_app_target_path(&cask, app.target_name()?)?,
            );
            // Nothing durable has happened yet if the journal is still empty,
            // which is what makes the cleanup below safe.
            let journal_empty = journal.completed.is_empty();
            if let Some(pr) = pr {
                let target = cask_app_target_path(&cask, app.target_name()?)?;
                pr.set_message(format!("install {}", file::display_path(&target)));
            }
            let installed = install_app_for(
                &stage,
                &tmp_caskroom,
                &cask,
                app,
                AppInstallOptions {
                    manager: cask.manager,
                    require_unowned,
                    keep_caskroom_copy: !cask.auto_updates,
                    adopt,
                    verify_adopt: !cask.auto_updates,
                    defer_if_running: defer_running,
                    suggest_adopt,
                },
            )
            .inspect_err(|_| {
                // A refusal happens before anything is staged, so the
                // transaction directory is still empty and should not be left
                // behind. `remove_dir` fails on a non-empty directory, which
                // preserves the partial state a genuine mid-install failure
                // leaves for recovery.
                let _ = file::remove_dir(&tmp_caskroom);
                // Likewise the token directory a first install created, which
                // is only removed when empty.
                let _ = file::remove_dir(&caskroom_token);
                if journal_empty {
                    // A pending journal makes the next apply report the package
                    // as not installed, which skips the already-installed fast
                    // path and replaces an identical bundle — revoking its TCC
                    // grants for a refusal that changed nothing.
                    let _ = remove_cask_journals(cask.manager, &cask.token);
                }
            })?;
            match installed {
                AppInstall::Installed {
                    metadata_only: true,
                } => metadata_only_apps.push(cask_app_target_path(&cask, app.target_name()?)?),
                AppInstall::Installed {
                    metadata_only: false,
                } => {}
                AppInstall::Running => {
                    return leave_running_app(&cask, &mut flight_targets, &tmp_caskroom, &stage);
                }
            }
            record_cask_action(cask.manager, &mut journal, &format!("app[{index}]"))?;
        }
        for (index, pkg) in artifacts.pkgs.iter().enumerate() {
            if let Some(pr) = pr {
                pr.set_message(format!("install {}", pkg.source));
            }
            install_pkg(&stage, pkg)?;
            record_cask_action(cask.manager, &mut journal, &format!("pkg[{index}]"))?;
        }
        // The receipt records the declared pkgutil patterns that this install
        // actually registered, not the full uninstall list.
        if !artifacts.pkgs.is_empty() {
            artifacts.pkg_ids = installed_pkg_receipt_ids(&artifacts.pkg_ids);
        }
        for (index, font) in artifacts.fonts.iter().enumerate() {
            stage_font(&stage, &tmp_caskroom, font)?;
            record_cask_action(cask.manager, &mut journal, &format!("font[{index}]"))?;
        }
        for (index, wrapper) in artifacts.command_wrappers.iter().enumerate() {
            stage_command_wrapper(&tmp_caskroom, &appdir, &cask, wrapper)?;
            record_cask_action(
                cask.manager,
                &mut journal,
                &format!("command_wrapper[{index}]"),
            )?;
        }
        for (index, artifact) in artifacts.generic.iter().enumerate() {
            install_generic_artifact(&stage, &tmp_caskroom, artifact, &mut flight_targets)?;
            record_cask_action(cask.manager, &mut journal, &format!("artifact[{index}]"))?;
        }
        // Postflight hooks receive the caskroom as staged_path and may modify
        // the executable payload there before its artifacts are linked.
        if artifacts
            .binaries
            .iter()
            .any(|binary| payload_backed_binary(&stage, binary))
            || artifacts.command_wrappers.iter().any(|wrapper| {
                staged_command_wrapper_executable(&stage, &appdir, &cask, wrapper).is_some_and(
                    |path| path.is_file() && path_starts_with_resolved_root(&path, &stage),
                )
            })
        {
            durabilize_stage_payload(&stage, &tmp_caskroom, &artifacts.apps)?;
        }
        execute_flight_steps_recording(
            &cask,
            &artifacts.postflight_steps,
            &tmp_caskroom,
            &appdir,
            "postflight_steps",
            &mut journal,
            &mut flight_targets,
        )?;
        execute_lifecycle_hook(&cask, &tmp_caskroom, &appdir, "postflight", pr).await?;
        if has_lifecycle_hook(&cask, "postflight") {
            record_cask_action(cask.manager, &mut journal, "postflight_hook")?;
        }
        for (index, binary) in artifacts.binaries.iter().enumerate() {
            stage_binary(&stage, &tmp_caskroom, &cask, &artifacts.apps, binary)?;
            record_cask_action(cask.manager, &mut journal, &format!("binary[{index}]"))?;
        }
        for (index, completion) in artifacts.completions.iter().enumerate() {
            stage_completion(&stage, &tmp_caskroom, &cask, &artifacts.apps, completion)?;
            record_cask_action(cask.manager, &mut journal, &format!("completion[{index}]"))?;
        }
        for (index, generated) in artifacts.generated_completions.iter().enumerate() {
            stage_generated_completions(&stage, &tmp_caskroom, &cask, &artifacts.apps, generated)?;
            record_cask_action(
                cask.manager,
                &mut journal,
                &format!("generated_completion[{index}]"),
            )?;
        }
        let current_binaries = artifacts.binary_targets_for(&cask)?;
        let current_fonts = artifacts.font_target_paths()?;
        let mut current_targets = current_binaries.clone();
        current_targets.extend(current_completions.iter().cloned());
        current_targets.extend(current_fonts.iter().cloned());
        let mut link_transaction = ArtifactLinkTransaction::begin(current_targets)?;
        let activation = replace_caskroom(&cask, &tmp_caskroom, &caskroom, || {
            retarget_transient_symlinks(&tmp_caskroom, &caskroom, &caskroom, &flight_targets)?;
            for binary in &artifacts.binaries {
                link_binary_for(&caskroom, &cask, &appdir, binary)?;
            }
            for wrapper in &artifacts.command_wrappers {
                link_command_wrapper_for(&caskroom, &cask, wrapper)?;
            }
            for target in &current_completions {
                link_completion(&cask, &artifacts, &caskroom, target)?;
            }
            for font in &artifacts.fonts {
                link_font(&caskroom, font)?;
            }
            write_receipt_with_flight_targets(
                &caskroom,
                &cask,
                &artifacts,
                flight_targets.installed_targets(),
                flight_targets.uninstall_targets(),
                flight_targets.installed_directories(),
                &metadata_only_apps,
            )?;
            Ok(())
        });
        if let Err(err) = activation {
            if let Err(rollback_err) = link_transaction.rollback() {
                return Err(err.wrap_err(format!(
                    "failed to restore external cask artifacts: {rollback_err:#}"
                )));
            }
            return Err(err);
        }
        if let Err(err) = flight_targets.commit() {
            warn!("brew-cask: failed to remove flight target backups: {err:#}");
        }
        if let Err(err) = link_transaction.commit() {
            warn!("brew-cask: failed to remove artifact link backups: {err:#}");
        }
        record_cask_action(cask.manager, &mut journal, "activated")?;
        remove_obsolete_app_targets(
            &cask,
            locked_ownership.as_ref(),
            &artifacts.app_target_paths_for(&cask)?,
        );
        remove_obsolete_binary_links(&cask, &previous_binaries, &current_binaries)?;
        remove_obsolete_completions(&cask, &previous_completions, &current_completions)?;
        remove_obsolete_fonts(&cask, &previous_fonts, &current_fonts)?;
        remove_obsolete_generic_artifacts(
            &previous_generic,
            &artifacts.generic_artifact_targets()?,
        )?;
        remove_obsolete_flight_directories(
            &flight_targets.previous_directories,
            flight_targets.installed_directories(),
        )?;
        remove_stale_versions(&caskroom_token, &cask.version)?;
        remove_cask_journals(cask.manager, &cask.token)?;
        // from here on a retry skips this cask, so nothing may fail first
        ancestry.caveats.add(
            format!("{}:{}", cask.label(), cask.token),
            cask.caveats.as_deref(),
            Some(&appdir),
        );
        file::remove_all(stage)?;
        if manager_options.brew_cask_homebrew_metadata()
            && homebrew_handoff_applies(&cask, req)
            && let Ok(appdir) = cask_target_app_dir(&cask)
            && homebrew_keeps_app_dir(&cask, &appdir)
            && let Err(err) = write_homebrew_metadata(
                &caskroom_token,
                &cask.token,
                &cask.version,
                ancestry.tokens.is_empty() || ancestry.requested.contains(&cask.token),
                &appdir,
            )
        {
            warn!(
                "brew-cask:{}: installed, but failed to write Homebrew metadata: {err:#}",
                cask.token
            );
        }
        Ok(cask.version)
    }
}

trait AppArtifactExt {
    fn target_name(&self) -> Result<&str>;
}

impl AppArtifactExt for AppArtifact {
    fn target_name(&self) -> Result<&str> {
        if let Some(target) = &self.target {
            return Ok(target);
        }
        // A nested archive source still installs as its bundle basename. Check
        // the source before taking that basename so traversal cannot be hidden.
        if self.source.contains(['\0', '\\'])
            || self.source.ends_with('/')
            || relative_artifact_path(Path::new(""), Path::new(&self.source)).is_none()
        {
            bail!("brew-cask: invalid app source '{}'", self.source);
        }
        file_name_str(Path::new(&self.source), "app source")
    }
}

trait BinaryArtifactExt {
    fn target_name(&self) -> Result<String>;
    #[cfg(test)]
    fn target_path(&self, appdir: &Path) -> Result<PathBuf>;
    fn target_path_for(&self, cask: &Cask, appdir: &Path) -> Result<PathBuf>;
}

impl BinaryArtifactExt for BinaryArtifact {
    fn target_name(&self) -> Result<String> {
        match &self.target {
            Some(target) => Ok(target.clone()),
            None => Ok(file_name_str(Path::new(&self.source), "binary source")?.to_string()),
        }
    }

    #[cfg(test)]
    fn target_path(&self, appdir: &Path) -> Result<PathBuf> {
        binary_target_path(&self.target_name()?, appdir)
    }

    fn target_path_for(&self, cask: &Cask, appdir: &Path) -> Result<PathBuf> {
        cask_binary_target_path(cask, &self.target_name()?, appdir)
    }
}

trait CommandWrapperArtifactExt {
    fn target_name(&self) -> Result<String>;
    #[cfg(test)]
    fn target_path(&self) -> Result<PathBuf>;
    fn target_path_for(&self, cask: &Cask) -> Result<PathBuf>;
    fn caskroom_path(&self, caskroom: &Path) -> PathBuf;
}

impl CommandWrapperArtifactExt for CommandWrapperArtifact {
    fn target_name(&self) -> Result<String> {
        match &self.target {
            Some(target) => Ok(target.clone()),
            None => Ok(self.name.clone()),
        }
    }

    #[cfg(test)]
    fn target_path(&self) -> Result<PathBuf> {
        binary_target_path(&self.target_name()?, &target_app_dir()?)
    }

    fn target_path_for(&self, cask: &Cask) -> Result<PathBuf> {
        let appdir = cask_target_app_dir(cask)?;
        cask_binary_target_path(cask, &self.target_name()?, &appdir)
    }

    fn caskroom_path(&self, caskroom: &Path) -> PathBuf {
        caskroom.join(".homebrew-command-wrappers").join(&self.name)
    }
}

trait CompletionArtifactExt {
    fn target_name(&self) -> Result<String>;
    fn target_path(&self) -> Result<PathBuf>;
}

impl CompletionArtifactExt for CompletionArtifact {
    fn target_name(&self) -> Result<String> {
        match &self.target {
            Some(target) => Ok(target.clone()),
            None => Ok(file_name_str(Path::new(&self.source), "completion source")?.to_string()),
        }
    }

    fn target_path(&self) -> Result<PathBuf> {
        completion_target_path(self.shell, &self.target_name()?)
    }
}

trait GeneratedCompletionArtifactExt {
    fn resolved_base_name(&self, cask: &Cask) -> String;
    fn target_paths(&self, cask: &Cask) -> Result<Vec<PathBuf>>;
}

impl GeneratedCompletionArtifactExt for GeneratedCompletionArtifact {
    fn resolved_base_name(&self, cask: &Cask) -> String {
        let name = self.base_name.clone().unwrap_or_else(|| {
            Path::new(&self.executable)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(&cask.token)
                .to_string()
        });
        if name.is_empty() {
            cask.token.clone()
        } else {
            name
        }
    }

    fn target_paths(&self, cask: &Cask) -> Result<Vec<PathBuf>> {
        let base_name = self.resolved_base_name(cask);
        self.shells
            .iter()
            .map(|shell| generated_completion_target_path(*shell, &base_name))
            .collect()
    }
}

#[async_trait(?Send)]
impl SystemPackageManager for BrewCaskManager {
    fn name(&self) -> &str {
        self.manager.label()
    }

    fn is_available(&self) -> bool {
        match self.manager {
            // Linux gets font casks; an .app bundle is macOS-only.
            CaskManager::BrewCask => cfg!(any(target_os = "macos", target_os = "linux")),
            CaskManager::MacosApp => cfg!(target_os = "macos"),
        }
    }

    fn unavailable_reason(&self) -> String {
        match self.manager {
            CaskManager::BrewCask => "only available on macos and linux".to_string(),
            CaskManager::MacosApp => "only available on macos".to_string(),
        }
    }

    fn supports_version_pins(&self) -> bool {
        // A cask exists only at its current version, so a pin cannot be
        // installed. An inline declaration names its own URL and checksum, so
        // the pin is the only thing it can install.
        !self.manager.uses_homebrew_caskroom()
    }

    /// A third-party tap cask with no published metadata is read by
    /// evaluating its Ruby definition, and the installed-state query that
    /// follows never provisions a Ruby. On a fresh Mac, whose only Ruby is too
    /// old, that query would report the cask unresolved, and the install that
    /// provisions Ruby would never run. So provision it here, but only when a
    /// cask actually needs it, and in an interactive run only once the user
    /// agrees: the install prompt comes after this, too late to decline it.
    async fn prepare_mutation(&self, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        // A probe that fails is not a reason to stop the run: casks with
        // published metadata never need Ruby, so look at what needs it.
        if !self.manager.uses_homebrew_caskroom()
            || matches!(super::tap::available_metadata_ruby().await, Ok(Some(_)))
        {
            return Ok(());
        }
        let mut needs_ruby = vec![];
        for req in pkgs {
            // A dependency counts as well: whether the cask can be installed
            // here is decided in the query that follows.
            let needed = match self
                .resolve_cask(req, &ManagerPackageOptions::None, false)
                .await
            {
                Ok(cask) => requirements::needs_ruby(&cask).await,
                Err(err) => super::tap::RubyRequired::caused(&err),
            };
            if needed {
                needs_ruby.push(req.to_string());
            }
        }
        if needs_ruby.is_empty() {
            return Ok(());
        }
        let name = self.name();
        if opts.ask {
            let msg = format!(
                "{name}: install Ruby to evaluate the tap definitions of {}?",
                needs_ruby.join(", ")
            );
            if !mise_ui::prompt::confirm(msg)?.is_yes() {
                self.ruby_declined.store(true, Ordering::Relaxed);
                return Ok(());
            }
        }
        // A failure here is not the whole run's: the query reports each
        // cask that still needs Ruby with the run's other failures.
        if let Err(err) = crate::host::provision_ruby().await {
            warn!("{name}: could not install Ruby to evaluate tap definitions: {err:#}");
        }
        Ok(())
    }

    async fn installed(&self, pkgs: &[PackageRequest]) -> Result<Vec<PackageStatus>> {
        self.installed_with_options(pkgs, &ManagerPackageOptions::None)
            .await
    }

    async fn installed_with_options(
        &self,
        pkgs: &[PackageRequest],
        manager_options: &ManagerPackageOptions,
    ) -> Result<Vec<PackageStatus>> {
        use futures_util::{StreamExt, TryStreamExt};

        // Concurrently, in order. Official casks resolve from the bulk index
        // without a request, but a third-party tap cask is a chain of GitHub
        // requests and a Ruby evaluation, about 1.3s each; one after another,
        // three of them were half of a `bootstrap packages upgrade` that had
        // nothing to do. `buffered` keeps `pkgs` order and still stops at the
        // first error in that order, as the loop it replaces did.
        let jobs = mise_util::jobs::normalize(mise_settings::Settings::get().jobs);
        futures_util::stream::iter(pkgs.iter().map(|req| async move {
            // A cask that cannot be resolved (a tap that is down, a token that
            // does not exist) is that entry's state, not the whole query's.
            let state = match self.resolve_cask(req, manager_options, false).await {
                Ok(cask) => {
                    let blocked = blocked_reason(&cask, false).await;
                    package_state(req, &cask, blocked.as_deref())?
                }
                Err(err) => PackageState::Unresolved {
                    reason: format!("{err:#}"),
                },
            };
            Ok(PackageStatus {
                request: req.clone(),
                state,
                display_name: None,
            })
        }))
        .buffered(jobs)
        .try_collect()
        .await
    }

    async fn management(
        &self,
        status: &PackageStatus,
        manager_options: &ManagerPackageOptions,
    ) -> Option<PackageManagement> {
        if matches!(status.state, PackageState::Missing)
            || status.state.is_unavailable()
            || status.state.is_unresolved()
        {
            return None;
        }
        let Ok(cask) = self
            .resolve_cask(&status.request, manager_options, false)
            .await
        else {
            return Some(PackageManagement::Unknown);
        };
        Some(cask_management(&cask))
    }

    async fn held_back(
        &self,
        status: &PackageStatus,
        manager_options: &ManagerPackageOptions,
    ) -> Option<String> {
        status.state.installed_version()?;
        let cask = self
            .resolve_cask(&status.request, manager_options, false)
            .await
            .ok()?;
        if cask_management(&cask) != PackageManagement::Mise {
            return None;
        }
        let reason = blocked_reason(&cask, false).await?;
        match current_reason(&cask, InstallMode::Upgrade) {
            Ok(None) => Some(format!("{} {reason}", cask.version)),
            _ => None,
        }
    }

    async fn reconcile_installed(
        &self,
        statuses: &[PackageStatus],
        manager_options: &ManagerPackageOptions,
    ) -> Result<()> {
        if !self.manager.uses_homebrew_caskroom() || !manager_options.brew_cask_homebrew_metadata()
        {
            return Ok(());
        }
        for status in statuses {
            if !status.state.is_installed()
                || status.request.desired != crate::PackageDesiredState::Present
            {
                continue;
            }
            let cask = match self
                .resolve_cask(&status.request, manager_options, false)
                .await
            {
                Ok(cask) => cask,
                Err(err) => {
                    warn!(
                        "brew-cask:{}: skipping Homebrew metadata handoff: {err:#}",
                        status.request.name
                    );
                    continue;
                }
            };
            if !homebrew_handoff_applies(&cask, &status.request) {
                continue;
            }
            let _caskroom_lock = lock_caskroom(cask.manager)?;
            // Re-read under the lock: Homebrew may have taken the cask meanwhile.
            // Ownership first: a Homebrew-owned cask may keep a stale or malformed mise
            // receipt that must not be read.
            if !matches!(homebrew_metadata_present(&cask.token), Ok(false)) {
                continue;
            }
            let Some(receipt) = previous_receipt(&cask)? else {
                continue;
            };
            // A third-party cask can share an official one's token and app names.
            if receipt.official_tap == Some(false) {
                info!(
                    "brew-cask:{}: stays with mise: it was installed from a third-party tap",
                    cask.token
                );
                continue;
            }
            let Some(appdir) = installed_app_dir(&cask, &receipt) else {
                info!(
                    "brew-cask:{}: stays with mise: its installed apps are not where Homebrew would put them",
                    cask.token
                );
                continue;
            };
            if let Some(version) = mise_installed_cask_version(&cask)?
                && let Err(err) = write_homebrew_metadata(
                    &caskroom_token_dir(cask.manager, &cask.token),
                    &cask.token,
                    &version,
                    true,
                    &appdir,
                )
            {
                warn!(
                    "brew-cask:{}: failed to write Homebrew metadata: {err:#}",
                    cask.token
                );
            }
        }
        Ok(())
    }

    /// Makes the decision `upgrade` makes for each cask, without acting on it.
    async fn updates(
        &self,
        installed: &[PackageStatus],
        manager_options: &ManagerPackageOptions,
    ) -> Result<Vec<PackageUpdate>> {
        use futures_util::StreamExt;

        if !self.manager.uses_homebrew_caskroom() {
            let reason = "the config declares its version and nobody publishes a newer one";
            return Ok(vec![PackageUpdate::unknown(reason); installed.len()]);
        }
        let jobs = mise_util::jobs::normalize(mise_settings::Settings::get().jobs);
        Ok(
            futures_util::stream::iter(installed.iter().map(|status| async move {
                let cask = self
                    .resolve_cask(&status.request, manager_options, false)
                    .await?;
                let blocked = blocked_reason(&cask, false).await;
                cask_update(&cask, blocked)
            }))
            .buffered(jobs)
            .map(|update: Result<_>| {
                update.unwrap_or_else(|err| PackageUpdate::failed(format!("{err:#}")))
            })
            .collect()
            .await,
        )
    }

    /// Installs casks with default manager options, preserving installed self-updaters.
    async fn install(&self, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        self.install_with_manager_options(
            pkgs,
            opts,
            &ManagerPackageOptions::None,
            InstallMode::Install,
        )
        .await
    }

    /// Installs casks with caller-supplied manager options and install-mode skip rules.
    async fn install_with_options(
        &self,
        pkgs: &[PackageRequest],
        opts: &InstallOpts,
        manager_options: &ManagerPackageOptions,
    ) -> Result<()> {
        self.install_with_manager_options(pkgs, opts, manager_options, InstallMode::Install)
            .await
    }

    /// Explicitly upgrades casks, assessing live versions for owned self-updating apps.
    async fn upgrade(&self, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        self.upgrade_with_options(pkgs, opts, &ManagerPackageOptions::None)
            .await
    }

    async fn upgrade_with_options(
        &self,
        pkgs: &[PackageRequest],
        opts: &InstallOpts,
        manager_options: &ManagerPackageOptions,
    ) -> Result<()> {
        self.install_with_manager_options(pkgs, opts, manager_options, InstallMode::Upgrade)
            .await
    }
}

/// What `upgrade` would do with an installed cask, and what keeps it from
/// upgrading one that is behind. `blocked` is [`blocked_reason`]'s answer.
fn cask_update(cask: &Cask, blocked: Option<String>) -> Result<PackageUpdate> {
    if cask.version == "latest" {
        return Ok(PackageUpdate::unknown("the cask does not say its version"));
    }
    let state = if let Some(version) = homebrew_installed_version(&cask.token)? {
        if version == cask.version {
            UpdateState::Current
        } else {
            UpdateState::Held("Homebrew manages it; upgrade it with brew".to_string())
        }
    } else if let Some(reason) = blocked {
        match current_reason(cask, InstallMode::Upgrade)? {
            Some(_) => UpdateState::Current,
            None => UpdateState::Held(reason),
        }
    } else {
        let installed = mise_installed_cask_version(cask)?;
        let reason = installed_skip_reason(
            cask,
            &cask_artifacts(cask)?,
            previous_receipt(cask)?.as_ref(),
            installed.as_deref(),
            InstallMode::Upgrade,
        )?;
        match reason {
            // a repair of the installed version is not an update
            None if installed.as_deref() == Some(&cask.version) => UpdateState::Current,
            None => UpdateState::Outdated,
            // the app updated itself
            Some(SKIPPED_APP_CURRENT | SKIPPED_PKG_CURRENT) => UpdateState::Current,
            Some(reason) => match (reason.strip_prefix("skipped: "), reason) {
                (
                    Some(why),
                    SKIPPED_APP_INCOMPARABLE | SKIPPED_APP_UNREADABLE | SKIPPED_PKG_INCOMPARABLE,
                ) => UpdateState::Unknown(why.to_string()),
                (Some(why), _) => UpdateState::Held(why.to_string()),
                (None, _) => UpdateState::Current,
            },
        }
    };
    Ok(PackageUpdate::new(state, &cask.version))
}

/// Whether install and upgrade would leave an installed cask to Homebrew.
///
/// Only the Homebrew-backed manager shares the Caskroom, so only it can find a
/// token that Homebrew itself owns.
fn cask_management(cask: &Cask) -> PackageManagement {
    if !cask.manager.uses_homebrew_caskroom() {
        return PackageManagement::Mise;
    }
    match homebrew_metadata_present(&cask.token) {
        Ok(true) => PackageManagement::Homebrew,
        Ok(false) => PackageManagement::Mise,
        Err(_) => PackageManagement::Unknown,
    }
}

/// Build a `Cask` from an inline `macos-app` declaration.
///
/// This stands in for `fetch_cask`: the rest of the pipeline consumes a `Cask`
/// and does not care whether the metadata came from Homebrew or from config.
/// Only the fields an app install reads are populated — there is no Ruby source,
/// no tap, no dependencies, and no lifecycle hooks to evaluate.
fn declared_app_cask(name: &str, spec: &crate::options::AppSpec) -> Result<Cask> {
    validate_cask_path_component("package name", name)?;
    // `version` is joined into the install-record and journal paths, so it is
    // validated exactly as fetched cask metadata is by `validate_cask_identity`.
    validate_cask_path_component("version", &spec.version)?;
    Ok(Cask {
        token: name.to_string(),
        aliases: Vec::new(),
        old_tokens: Vec::new(),
        version: spec.version.clone(),
        // An inline declaration pins one artifact, so mise always owns the
        // installed bundle and never defers to an app's own updater.
        auto_updates: false,
        url: spec.url.clone(),
        url_specs: Default::default(),
        sha256: Some(spec.sha256.clone()),
        artifacts: vec![serde_json::json!({ "app": [spec.artifact.clone()] })],
        depends_on: Default::default(),
        container: Default::default(),
        conflicts_with: Default::default(),
        ruby_source_path: None,
        ruby_source_checksum: None,
        tap_git_head: None,
        caveats: None,
        raw_base: None,
        tap_name: None,
        manager: CaskManager::MacosApp,
        appdir: None,
    })
}

/// Build a `macos-app` install from an official Homebrew cask.
///
/// The cask supplies the version, download, checksum and app; the install is
/// still a `macos-app` one, recorded under mise's state directory, so it works
/// when the Homebrew prefix belongs to someone else.
async fn cask_backed_app_cask(name: &str, token: &str) -> Result<Cask> {
    let request = PackageRequest {
        name: token.to_string(),
        version: None,
        tap_url: None,
        desired: super::super::PackageDesiredState::Present,
    };
    // `provision_ruby: false`: only official casks are accepted, and those are
    // published as JSON, so there is no Ruby to evaluate.
    let cask = fetch_cask(&request, false)
        .await
        .wrap_err_with(|| format!("macos-app:{name}: failed to read cask '{token}'"))?;
    app_cask_from_homebrew(name, cask)
}

/// Check that a fetched cask installs nothing but app bundles from a verified
/// download, and turn it into a `macos-app` install of `name`.
///
/// Everything else a cask can do (link binaries into the prefix, run a pkg
/// installer or install hooks, pull in dependencies) is what makes brew-cask
/// need the prefix, or what `macos-app` does not support, so such a cask is
/// refused rather than installed in part.
fn app_cask_from_homebrew(name: &str, cask: Cask) -> Result<Cask> {
    validate_cask_path_component("package name", name)?;
    let token = cask.token.as_str();
    let refuse = |reason: &str| {
        err!("macos-app:{name}: cask '{token}' {reason}; install it with brew-cask instead")
    };
    let artifacts = cask_artifacts(&cask)?;
    // `cask_artifacts` counts a suite among the apps, but only `app` entries are
    // carried over below.
    if is_suite_cask(&cask) {
        return Err(refuse("installs an app suite, not an app bundle"));
    }
    // Likewise counted among the apps by `cask_artifacts`.
    if is_input_method_cask(&cask) {
        return Err(refuse("installs an input method, not an app bundle"));
    }
    let mut extras = Vec::new();
    if !artifacts.binaries.is_empty() || !artifacts.command_wrappers.is_empty() {
        extras.push("binaries");
    }
    if !artifacts.pkgs.is_empty() || !artifacts.installers.is_empty() {
        extras.push("installers");
    }
    if !artifacts.generic.is_empty() {
        extras.push("files outside an app bundle");
    }
    if !artifacts.fonts.is_empty() {
        extras.push("fonts");
    }
    if !artifacts.completions.is_empty() || !artifacts.generated_completions.is_empty() {
        extras.push("shell completions");
    }
    if !artifacts.preflight_steps.is_empty()
        || !artifacts.postflight_steps.is_empty()
        || has_lifecycle_hook(&cask, "preflight")
        || has_lifecycle_hook(&cask, "postflight")
    {
        extras.push("install steps");
    }
    if !extras.is_empty() {
        return Err(refuse(&format!(
            "installs {} as well as an app",
            extras.join(", ")
        )));
    }
    if artifacts.apps.is_empty() {
        return Err(refuse("installs no app bundle"));
    }
    if !cask.depends_on.formula.is_empty() || !cask.depends_on.cask.is_empty() {
        return Err(refuse("depends on other casks or formulae"));
    }
    // `no_check` makes the shared fetcher skip verification; `macos-app` never
    // installs an unverified download, whoever declared it.
    let Some(sha256) = cask
        .sha256
        .as_deref()
        .filter(|sha| sha.len() == 64 && sha.chars().all(|c| c.is_ascii_hexdigit()))
    else {
        return Err(refuse("publishes no checksum for its download"));
    };
    if cask.url.ends_with(".git") {
        return Err(refuse("downloads a git repository, which has no checksum"));
    }
    if cask.version == "latest" {
        return Err(refuse("publishes no version"));
    }
    validate_cask_path_component("version", &cask.version)?;
    // Only the app entries are kept. The cask's uninstall and zap stanzas are
    // Homebrew's to run; `macos-app` removes the bundle it installed, as it does
    // for a declared download.
    let app_entries = cask
        .artifacts
        .iter()
        .filter(|artifact| artifact_type(artifact) == "app")
        .cloned()
        .collect();
    Ok(Cask {
        token: name.to_string(),
        aliases: Vec::new(),
        old_tokens: Vec::new(),
        version: cask.version.clone(),
        // Kept from the cask, as brew-cask does: an app that updates itself is
        // left alone at install, and upgraded only when it is behind the cask.
        auto_updates: cask.auto_updates,
        url: cask.url.clone(),
        url_specs: cask.url_specs.clone(),
        sha256: Some(sha256.to_string()),
        artifacts: app_entries,
        // What the app itself needs holds for whoever installs it.
        depends_on: CaskDependencies {
            formula: Vec::new(),
            cask: Vec::new(),
            ..cask.depends_on.clone()
        },
        // How to unpack the download, which is the same whoever installs it.
        container: cask.container.clone(),
        // Conflicts name Homebrew tokens, which mean nothing among `macos-app`
        // records keyed by the config's own names.
        conflicts_with: Default::default(),
        ruby_source_path: None,
        ruby_source_checksum: None,
        tap_git_head: None,
        caveats: cask.caveats.clone(),
        raw_base: None,
        tap_name: None,
        manager: CaskManager::MacosApp,
        appdir: None,
    })
}

/// Resolve where one request's metadata comes from.
///
/// Free-standing so the prestage pass resolves exactly as installation does.
/// Asking Homebrew for a `macos-app` token would download whatever unrelated
/// cask happens to share the name, and report it under the wrong manager.
async fn resolve_cask_for(
    manager: CaskManager,
    req: &PackageRequest,
    manager_options: &ManagerPackageOptions,
    provision_ruby: bool,
    inherited_appdir: Option<&Path>,
) -> Result<Cask> {
    let mut cask = if let Some(spec) = manager_options.macos_app_spec(&req.name) {
        declared_app_cask(&req.name, spec)?
    } else if !manager.uses_homebrew_caskroom()
        && let Some(token) = manager_options.macos_app_cask(&req.name)
    {
        cask_backed_app_cask(&req.name, token).await?
    } else if !manager.uses_homebrew_caskroom() {
        bail!(
            "macos-app:{}: no declaration found; macos-app entries require a cask, or url, sha256, artifact, and an explicit version",
            req.name
        );
    } else {
        fetch_cask(req, provision_ruby).await?
    };
    if cask.manager.uses_homebrew_caskroom() {
        cask.appdir = cask_appdir_for_request(req, manager_options, inherited_appdir);
    }
    Ok(cask)
}

fn cask_appdir_for_request(
    req: &PackageRequest,
    manager_options: &ManagerPackageOptions,
    inherited_appdir: Option<&Path>,
) -> Option<PathBuf> {
    manager_options
        .brew_cask_appdir(&req.name)
        .map(PathBuf::from)
        .or_else(|| inherited_appdir.map(PathBuf::from))
}

/// Download and extract cask archives concurrently before the serial install
/// loop runs.
///
/// Placement cannot be parallelised: it writes into the app directory and holds
/// the caskroom lock. Downloading and extracting can be: `fetch_archive` writes
/// to a content-addressed cache keyed on the URL, and each cask extracts into a
/// directory of its own, which the serial pass then consumes. This follows
/// Homebrew's `DownloadQueue`: downloads and extraction in parallel, installs
/// consuming them in order. The `jobs` setting bounds both phases together.
///
/// The same gates the install path applies are applied here, so an up-to-date
/// cask is not downloaded just to be skipped a moment later. They are called
/// rather than reimplemented; if a future gate is added and this pass misses
/// it, the cost is a wasted download, never a wrong install, because the serial
/// pass still decides what actually happens.
///
/// Every failure is swallowed. This is an optimisation, and the serial pass
/// reports the real error with its proper context and progress reporting.
async fn prestage_archives(
    pkgs: &[PackageRequest],
    mode: InstallMode,
    mpr: &MultiProgressReport,
    manager: CaskManager,
    manager_options: &ManagerPackageOptions,
) -> Prestaged {
    let prestaged = Prestaged::default();
    let jobs = mise_util::jobs::normalize(mise_settings::Settings::get().jobs);
    if jobs <= 1 || pkgs.len() <= 1 {
        return prestaged;
    }

    // Resolve metadata first. `fetch_cask` reads a cached JSON document, and
    // `provision_ruby: false` keeps this pass free of side effects: a
    // third-party tap cask simply resolves to nothing here and falls through to
    // the serial path, which provisions properly.
    let mut candidates = Vec::new();
    for pkg in pkgs {
        let Ok(cask) = MultiProgressReport::during_lookup(
            manager.label(),
            format!("fetching metadata for {}", pkg.name),
            false,
            resolve_cask_for(manager, pkg, manager_options, false, None),
        )
        .await
        else {
            continue;
        };
        // git-backed casks clone instead of downloading an archive
        if cask.url.ends_with(".git") {
            continue;
        }
        // Only a definite "not installed by Homebrew" is worth downloading for.
        // An error here (ambiguous Homebrew metadata, say) means the serial pass
        // is about to report a repair, so downloading first would be waste.
        if cask.manager.uses_homebrew_caskroom()
            && !matches!(homebrew_installed_version(&cask.token), Ok(None))
        {
            continue;
        }
        let Ok(artifacts) = cask_artifacts(&cask) else {
            continue;
        };
        // unsupported on this platform: the install path rejects it, so
        // downloading would be pure waste
        if validate_platform_support(&cask, &artifacts).is_err() {
            continue;
        }
        // the same for a cask whose apps clash, or whose requirements this
        // machine does not meet
        if artifacts.app_target_paths_for(&cask).is_err()
            || blocked_reason(&cask, false).await.is_some()
        {
            continue;
        }
        // conflicts with something already installed: likewise rejected
        if cask
            .conflicts_with
            .cask
            .iter()
            .any(|conflict| !installed_versions(cask.manager, conflict).is_empty())
        {
            continue;
        }
        // Same again: defer to the serial pass on any error rather than guessing.
        // `.ok()` here would turn a real failure into "not installed" and feed
        // the wrong input to the skip check below.
        let Ok(installed) = mise_installed_cask_version(&cask) else {
            continue;
        };
        // Ownership is per target, so the skip check needs the receipt as well
        // as the version. An unreadable receipt defers to the serial pass for
        // the same reason an unreadable version does.
        let Ok(previous) = previous_receipt(&cask) else {
            continue;
        };
        if !matches!(
            installed_skip_reason(
                &cask,
                &artifacts,
                previous.as_ref(),
                installed.as_deref(),
                mode
            ),
            Ok(None)
        ) {
            continue;
        }
        candidates.push(cask);
    }

    if candidates.len() <= 1 {
        return prestaged;
    }

    // Report each cask. Without this the footer sits at 0/N for the whole
    // pass with no byte progress, which on a cold multi-cask run looks stalled
    // precisely when this optimisation is doing the most work.
    let reports: Vec<Arc<dyn SingleReport>> = candidates
        .iter()
        // Labelled from the cask, not hardcoded: this pass resolves macos-app
        // declarations too, and reporting those under brew-cask names a
        // manager the download has nothing to do with.
        .map(|cask| Arc::from(mpr.add(&format!("{}:{} (prepare)", cask.label(), cask.token))))
        .collect();

    let futures: Vec<_> = candidates
        .iter()
        .zip(reports)
        .map(|(cask, pr)| {
            let prestaged = &prestaged;
            async move {
                match prestage(cask, pr.clone()).await {
                    Ok(Some(stage)) => {
                        prestaged.insert(cask, stage);
                        pr.finish_with_message("extracted".to_string());
                    }
                    Ok(None) => pr.finish_with_message("deferred".to_string()),
                    // Swallowed on purpose: this is an optimisation, and the
                    // serial pass reports the real error with its full context.
                    Err(err) => {
                        debug!("brew-cask:{}: not staged ahead: {err:#}", cask.token);
                        pr.finish_with_message("deferred".to_string());
                    }
                }
            }
        })
        .collect();
    let mut running = super::fetch::concurrently(futures, jobs);
    while running.next().await.is_some() {}
    drop(running);
    prestaged
}

/// Abandons an upgrade whose self-updating app is running. Failing instead
/// would leave a pending journal, and the next apply would replace the app.
fn leave_running_app(
    cask: &Cask,
    flight_targets: &mut FlightTargetTransaction,
    tmp_caskroom: &Path,
    stage: &Path,
) -> Result<String> {
    flight_targets.rollback()?;
    remove_cask_journals(cask.manager, &cask.token)?;
    file::remove_all(tmp_caskroom)?;
    file::remove_all(stage)?;
    let reason = "skipped: installed app started running during the upgrade and updates itself";
    info!("brew-cask:{}: {reason}", cask.token);
    Ok(reason.to_string())
}

/// Outcome of placing one app artifact.
#[derive(Debug, PartialEq, Eq)]
enum AppInstall {
    /// The app is in place. `metadata_only` means the caskroom keeps no copy.
    Installed { metadata_only: bool },
    /// A self-updating app was running at the swap; nothing was changed.
    Running,
}

/// How a single app bundle should be swapped into the app directory.
#[derive(Debug, Clone, Copy)]
struct AppInstallOptions {
    /// Manager driving this install, for diagnostics.
    manager: CaskManager,
    /// Keep the durable staged copy beside the install record rather than
    /// replacing it with a symlink to the installed bundle.
    keep_caskroom_copy: bool,
    /// Take over an identical bundle already at the target instead of
    /// replacing it, preserving the TCC grants keyed to its path.
    adopt: bool,
    /// Compare fingerprints before adopting. Skipped for self-updating apps,
    /// whose on-disk bundle legitimately differs from the declared artifact.
    verify_adopt: bool,
    /// Abandon the swap when the installed app is running, leaving it alone.
    defer_if_running: bool,
    /// Refuse to replace a bundle that appears at the target. Checked again
    /// here because the early check runs before the download, and the target is
    /// shared — Homebrew, another declaration, or a person can create it while
    /// the archive is in flight.
    require_unowned: bool,
    /// End the replacement warning with the `adopt` hint, because setting it
    /// would have kept the existing bundle.
    suggest_adopt: bool,
}

#[cfg(test)]
fn install_app(
    stage: &Path,
    caskroom: &Path,
    app: &AppArtifact,
    opts: AppInstallOptions,
) -> Result<AppInstall> {
    install_app_in(stage, caskroom, &target_app_dir()?, app, opts)
}

fn install_app_for(
    stage: &Path,
    caskroom: &Path,
    cask: &Cask,
    app: &AppArtifact,
    opts: AppInstallOptions,
) -> Result<AppInstall> {
    install_app_in(stage, caskroom, &cask_target_app_dir(cask)?, app, opts)
}

fn install_app_in(
    stage: &Path,
    caskroom: &Path,
    appdir: &Path,
    app: &AppArtifact,
    opts: AppInstallOptions,
) -> Result<AppInstall> {
    let AppInstallOptions {
        manager,
        require_unowned,
        keep_caskroom_copy,
        adopt,
        verify_adopt,
        defer_if_running,
        suggest_adopt,
    } = opts;
    let source = find_app(stage, &app.source).ok_or_else(|| {
        err!(
            "{}: app artifact '{}' was not found",
            manager.label(),
            app.source
        )
    })?;
    let caskroom_app = caskroom.join(app_bundle_name(app.target_name()?)?);
    file::remove_all(&caskroom_app)?;
    let logical_target = app_target_path_in(appdir, app.target_name()?)?;
    // Hold the verified appdir open for the whole mutation and address the app
    // only by name relative to that descriptor. Nothing below resolves a
    // pathname for the application directory, so a post-validation replacement
    // of any appdir component — even by the same uid — cannot redirect the
    // copy, rename, removal, permission repair, or quarantine steps.
    let parent = ensure_trusted_appdir(
        logical_target
            .parent()
            .ok_or_else(|| err!("{}: app target has no parent directory", manager.label()))?,
    )?;
    let name = logical_target
        .file_name()
        .ok_or_else(|| err!("{}: app target has no filename", manager.label()))?
        .to_owned();
    // Re-checked at the last possible moment, against the verified directory
    // descriptor rather than a pathname, so nothing that appears during the
    // download is silently replaced.
    //
    // An app at a target this entry does not own is never taken over
    // implicitly, even when its contents match. Adoption records ownership and
    // so authorizes every later replacement, which is not a claim to make on a
    // bundle Homebrew or another declaration still owns. `adopt = true` is the
    // explicit consent, and the branch below verifies the bundle is identical
    // before recording anything.
    //
    // Measure the target through the verified directory descriptor. Every step
    // of the walk is relative to `parent.fd`, so no pathname is resolved and a
    // component replaced after `ensure_trusted_appdir` cannot make us
    // fingerprint a different tree from the one `exists_at` found and the swap
    // below will touch. `logical_target` stays the path shown to the user.
    let source_fingerprint = || cask_target_fingerprint(&source);
    let target_fingerprint = || cask_target_fingerprint_at(&parent.fd, &name);
    if require_unowned && !adopt && exists_at(&parent.fd, &name)? {
        return Err(unowned_target_error(manager, &logical_target));
    }
    if adopt && exists_at(&parent.fd, &name)? {
        if verify_adopt && source_fingerprint()? != target_fingerprint()? {
            bail!(
                "{}: cannot adopt '{}': existing artifact is not identical to the declared artifact",
                manager.label(),
                logical_target.display()
            );
        }
        return Ok(AppInstall::Installed {
            metadata_only: true,
        });
    }

    // An entry that owns this target is allowed to replace what is at it, but
    // doing so when the bundle on disk already matches the staged artifact buys
    // nothing and costs every Privacy & Security grant keyed to the app's
    // identity at this path — the exact harm this manager exists to avoid.
    //
    // Reinstalling an owned target is reached whenever the recorded version is
    // not trusted. The common case is an interrupted run leaving a pending
    // transaction journal: that masks the receipt's version, so the "already
    // installed" check never fires, while the receipt still proves ownership
    // and so clears the unowned-target refusal. Comparing here keeps the
    // bundle, and its grants, when a swap would change nothing.
    //
    // Scoped to managers that arbitrate by receipt. `brew-cask` owns its target
    // by token against Homebrew's Caskroom and keeps its existing behaviour.
    if !manager.uses_homebrew_caskroom()
        && !require_unowned
        && exists_at(&parent.fd, &name)?
        && source_fingerprint()? == target_fingerprint()?
    {
        info!(
            "{}: keeping the identical bundle already at {}",
            manager.label(),
            logical_target.display()
        );
        // `ditto` would have created this on the install path.
        file::create_dir_all(caskroom)?;
        file::make_symlink(&logical_target, &caskroom_app)?;
        return Ok(AppInstall::Installed {
            metadata_only: !keep_caskroom_copy,
        });
    }

    // The bundle is copied once, from the extracted artifact straight into the
    // appdir stage. The Caskroom entry is only ever a symlink to the installed
    // app, so a full intermediate copy there would be written and deleted again.
    // Suffix hashes stay derived from the logical path so temporary and backup
    // names are stable across runs.
    let name_hash = mise_util::hash::hash_to_str(&logical_target.display().to_string());
    let old_name = replace_bundle_extension(&name, &format!("mise-old-{name_hash}"));
    // The copy keeps its final bundle name inside a hidden directory, so app
    // launchers that index the appdir never see a bundle under a staging name.
    let stage_name = std::ffi::OsString::from(format!(".mise-tmp-{name_hash}"));
    remove_app_stage_at(&parent.fd, &stage_name)?;
    let stage = create_stage_dir_at(&parent.fd, &stage_name)?;
    ditto_into(&source, &stage, &name, manager).inspect_err(|_| {
        // Nothing has been activated yet. Preserve the staging error if cleanup fails.
        let _ = remove_app_stage_at(&parent.fd, &stage_name);
    })?;
    if defer_if_running && app_is_running(&logical_target) {
        remove_app_stage_at(&parent.fd, &stage_name)?;
        file::remove_all(&caskroom_app)?;
        return Ok(AppInstall::Running);
    }
    // The earlier checks concluded this entry may put a bundle here. Only an
    // entry that owns the target may replace what is at it; otherwise the swap
    // must refuse anything that appeared while the copies ran.
    let activated = activate_app_at(
        &parent,
        &name,
        &stage,
        &old_name,
        &caskroom_app,
        &logical_target,
        if require_unowned {
            Replacement::Refuse
        } else {
            Replacement::Allow { suggest_adopt }
        },
    );
    if let Err(err) = activated {
        if err.downcast_ref::<AppTargetCollision>().is_none() {
            // A real activation failure. The swap may already have happened and
            // only the caskroom symlink failed, so leave both staged copies in
            // place for recovery and report what actually went wrong.
            return Err(err);
        }
        // Nothing was activated, so the staged copies are safe to discard.
        let _ = remove_app_stage_at(&parent.fd, &stage_name);
        let _ = file::remove_all(&caskroom_app);
        return Err(err.wrap_err(format!(
            "{}: '{}' was created by something else while this app was being staged; it was left untouched",
            manager.label(),
            logical_target.display()
        )));
    }
    // The bundle has left the staging directory; drop the empty shell.
    let _ = remove_app_stage_at(&parent.fd, &stage_name);
    // Remove macOS quarantine attribute so Gatekeeper doesn't block the app.
    let relative = Path::new(".").join(&name);
    let _ = run_in_trusted_dir(
        "xattr",
        &[
            std::ffi::OsStr::new("-r"),
            std::ffi::OsStr::new("-d"),
            std::ffi::OsStr::new("com.apple.quarantine"),
            relative.as_os_str(),
        ],
        &parent.fd,
    );
    Ok(AppInstall::Installed {
        metadata_only: !keep_caskroom_copy,
    })
}

/// Whether setting `adopt` would have kept an existing app at `target` instead
/// of replacing it, so the replacement warning should suggest it.
///
/// That is only a first `brew-cask` install over an app mise does not own,
/// with `adopt` off. An upgrade has to replace the bundle, an owned target is
/// replaced by right, and an opt-in that is already on needs no suggestion.
/// Other managers refuse an unowned target before reaching the swap.
fn adopt_would_keep_app(
    manager: CaskManager,
    adopt_requested: bool,
    installed: bool,
    previous: Option<&CaskReceipt>,
    target: &Path,
) -> bool {
    manager.uses_homebrew_caskroom()
        && !adopt_requested
        && !installed
        && !app_target_is_owned(previous, target)
}

/// Whether the previous receipt records `target` as an app this entry owns.
///
/// Ownership is per target, not per token. A receipt proves this entry owns the
/// paths that receipt records — not any path the declaration later points at.
/// Changing `artifact`, or changing the app directory, names a target the
/// receipt never covered; replacing it would clobber an app this entry has
/// never owned, while the stale receipt makes the token look installed.
fn app_target_is_owned(previous: Option<&CaskReceipt>, target: &Path) -> bool {
    previous.is_some_and(|receipt| {
        receipt
            .apps
            .iter()
            .chain(&receipt.metadata_only_apps)
            .any(|owned| paths_refer_to_same_entry(owned, target))
    })
}

/// Whether this entry must refuse to replace whatever is at `target`.
fn requires_unowned_target(
    manager: CaskManager,
    explicit_appdir: bool,
    previous: Option<&CaskReceipt>,
    target: &Path,
) -> bool {
    // Homebrew's Caskroom arbitrates token ownership, not ownership of an
    // arbitrary appdir destination.  In particular, an appdir relocation
    // must not let a prior receipt for A overwrite an unrelated bundle at B.
    //
    // With no prior receipt, brew-cask retains Homebrew's existing
    // first-install behavior: an existing app at the normal target is
    // replaced unless the user chose `adopt`. A per-cask `appdir` is a new
    // destination with no such behavior to preserve, and the user never
    // pointed mise at whatever already lives there, so it is refused unless
    // adopted.
    (!manager.uses_homebrew_caskroom() || explicit_appdir || previous.is_some())
        && !app_target_is_owned(previous, target)
}

/// Whether every app this declaration installs is already recorded as owned.
///
/// A same-version change to `artifact`, or to the app directory, leaves the
/// recorded version matching while pointing at a target no receipt covers. The
/// package is then reported installed and skipped, so the new target is never
/// installed and the unowned-target policy never runs. Treating that as not
/// installed is what makes a `macos-app` retarget take effect.
///
/// `brew-cask` is different: Homebrew's Caskroom owns its installed token, and
/// ordinary apply deliberately preserves that install even if its configured
/// appdir later changes. The unowned-target check still applies when an
/// explicit upgrade reaches mutation, so the new destination cannot be
/// overwritten merely because the old token has a receipt elsewhere.
///
fn declared_apps_are_owned(
    cask: &Cask,
    artifacts: &CaskArtifacts,
    previous: Option<&CaskReceipt>,
) -> Result<bool> {
    if cask.manager.uses_homebrew_caskroom() {
        return Ok(true);
    }
    for app in &artifacts.apps {
        if requires_unowned_target(
            cask.manager,
            cask.appdir.is_some(),
            previous,
            &cask_app_target_path(cask, app.target_name()?)?,
        ) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Compare paths as the filesystem does when both targets exist.
///
/// Receipt paths preserve their original spelling. On a case-insensitive
/// volume, lexical comparison alone can miss a receipt for `Example.app`
/// while acting on `example.app`; canonicalization recognizes that alias. On
/// case-sensitive filesystems the alternate spelling cannot resolve and stays
/// distinct. If either path is unavailable, fail closed to lexical equality.
fn paths_resolve_to_same_target(left: &Path, right: &Path) -> bool {
    left == right
        || left
            .canonicalize()
            .ok()
            .zip(right.canonicalize().ok())
            .is_some_and(|(left, right)| left == right)
}

/// Whether two spellings name the same existing, non-symlink directory entry.
///
/// This is deliberately stricter than [`paths_resolve_to_same_target`]: an
/// ownership grant must not follow a final-component symlink that replaced a
/// receipt's app bundle. Case-insensitive filesystems still resolve alternate
/// spellings to the same directory entry, while case-sensitive filesystems do
/// not. Missing entries are not ownership evidence, but are harmless for a
/// fresh install because there is nothing to replace.
#[cfg(unix)]
fn paths_refer_to_same_entry(left: &Path, right: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;

    if left == right {
        return left
            .symlink_metadata()
            .map_or(true, |metadata| !metadata.file_type().is_symlink());
    }
    let Ok(left) = left.symlink_metadata() else {
        return false;
    };
    let Ok(right) = right.symlink_metadata() else {
        return false;
    };
    !left.file_type().is_symlink()
        && !right.file_type().is_symlink()
        && left.dev() == right.dev()
        && left.ino() == right.ino()
}

#[cfg(not(unix))]
fn paths_refer_to_same_entry(left: &Path, right: &Path) -> bool {
    left == right
        && left
            .symlink_metadata()
            .map_or(true, |metadata| !metadata.file_type().is_symlink())
}

/// Flag app targets a plan cannot predict the outcome for.
///
/// Whether apply adopts the bundle in place or refuses depends on comparing it
/// against the staged artifact, which a dry run has not downloaded. Say that,
/// rather than let the plan imply a clean install.
fn warn_existing_app_targets(
    cask: &Cask,
    previous: Option<&CaskReceipt>,
    apps: &[AppArtifact],
) -> Result<()> {
    let manager = cask.manager;
    for app in apps {
        let target = cask_app_target_path(cask, app.target_name()?)?;
        if requires_unowned_target(cask.manager, cask.appdir.is_some(), previous, &target)
            && target.symlink_metadata().is_ok()
        {
            warn!(
                "{}: an app already exists at {} and is not owned by this entry; \
                 apply will refuse unless adopt = true, which takes it over only \
                 if it is identical to the download",
                manager.label(),
                target.display()
            );
        }
    }
    Ok(())
}

fn unowned_target_error(manager: CaskManager, target: &Path) -> jdx_err::Report {
    err!(
        "{}: '{}' already exists and is not owned by this entry; set adopt = true \
         to take it over if it is identical to the download, or remove it to \
         install a different build. mise will not replace it silently, because \
         swapping a bundle revokes the app's macOS Privacy & Security grants \
         (Accessibility, Screen Recording, Full Disk Access, etc.) and strands \
         any other manager's record of it",
        manager.label(),
        target.display()
    )
}

fn validate_adoptable_apps(cask: &Cask, stage: &Path, apps: &[AppArtifact]) -> Result<()> {
    let manager = cask.manager;
    for app in apps {
        let target = cask_app_target_path(cask, app.target_name()?)?;
        if target.symlink_metadata().is_err() {
            continue;
        }
        let source = find_app(stage, &app.source).ok_or_else(|| {
            err!(
                "{}: app artifact '{}' was not found",
                manager.label(),
                app.source
            )
        })?;
        if cask_target_fingerprint(&source)? != cask_target_fingerprint(&target)? {
            bail!(
                "{}: cannot adopt '{}': existing artifact is not identical to the declared artifact",
                manager.label(),
                target.display()
            );
        }
    }
    Ok(())
}

/// A failed copy may leave read-only directories in the private stage.
/// Retry without relying on the chmod command that may itself have failed.
#[cfg(unix)]
fn remove_app_stage_at<Fd: std::os::fd::AsFd>(parent: Fd, name: &std::ffi::OsStr) -> Result<()> {
    match remove_all_at(&parent, name) {
        Err(err) if is_permission_denied(&err) => {
            file::restore_owner_access_at(&parent, name)?;
            remove_all_at(parent, name)
        }
        result => result,
    }
}

/// Create the hidden staging directory `name` inside `dir` and return it opened
/// without following symlinks, so later steps address the bound inode rather
/// than re-resolving the name.
#[cfg(unix)]
fn create_stage_dir_at<Fd: std::os::fd::AsFd>(
    dir: Fd,
    name: &std::ffi::OsStr,
) -> Result<std::os::fd::OwnedFd> {
    nix::sys::stat::mkdirat(&dir, name, nix::sys::stat::Mode::S_IRWXU).wrap_err_with(|| {
        format!(
            "brew-cask: cannot create staging directory {}",
            Path::new(name).display()
        )
    })?;
    let stage = open_dir_nofollow_at(&dir, name)?;
    if nix::sys::stat::fstat(&stage)?.st_uid != nix::unistd::geteuid().as_raw() {
        bail!("brew-cask: staging directory is not owned by the current user");
    }
    Ok(stage)
}

/// Replace an app bundle's extension for a bare file name
/// (`Firefox.app` + `mise-tmp-ab12` -> `Firefox.mise-tmp-ab12`).
fn replace_bundle_extension(name: &std::ffi::OsStr, extension: &str) -> std::ffi::OsString {
    Path::new(name).with_extension(extension).into_os_string()
}

/// Whether activation may replace an app already at the target.
#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
enum Replacement {
    /// The entry does not own the target: refuse anything found there.
    Refuse,
    /// The entry may replace what is there. `suggest_adopt` ends the
    /// replacement warning with the `adopt` hint.
    Allow { suggest_adopt: bool },
}

/// Activate the staged app before replacing its Caskroom copy with a symlink.
/// A failed app swap therefore leaves the durable staged copy available for
/// recovery instead of exposing a symlink to the previous app installation.
#[cfg(unix)]
fn activate_app_at(
    parent: &TrustedOperationParent,
    name: &std::ffi::OsStr,
    stage: impl std::os::fd::AsFd,
    old_name: &std::ffi::OsStr,
    caskroom_app: &Path,
    logical_target: &Path,
    replacement: Replacement,
) -> Result<()> {
    let allow_replace = matches!(replacement, Replacement::Allow { .. });
    let replaced = swap_app_at(parent, name, stage, old_name, allow_replace)?;
    if let (true, Replacement::Allow { suggest_adopt }) = (replaced, replacement) {
        // Same class of pain as `brew reinstall --cask`: TCC is keyed to the
        // app identity at this path, so an atomic bundle swap clears grants.
        // Warned from what the swap actually did, and before the Caskroom
        // link, so neither a race nor a later failure hides it.
        warn!("{}", replacing_app_warning(logical_target, suggest_adopt));
    }
    replace_caskroom_app_with_symlink(caskroom_app, logical_target)
}

#[cfg(unix)]
fn replacing_app_warning(target: &Path, suggest_adopt: bool) -> String {
    let mut message = format!(
        "brew-cask: replacing {} — macOS may revoke Privacy & Security \
         permissions for this app (Accessibility, Screen Recording, Full \
         Disk Access, etc.); re-grant them in System Settings if prompted.",
        target.display()
    );
    if suggest_adopt {
        message.push_str(
            " To take over an existing app without replacing it, set adopt = true \
             or [bootstrap.brew] adopt = true",
        );
    }
    message
}

#[cfg(unix)]
fn replace_caskroom_app_with_symlink(caskroom_app: &Path, target: &Path) -> Result<()> {
    let suffix = mise_util::hash::hash_to_str(&caskroom_app.display().to_string());
    let staged_link = caskroom_app.with_extension(format!("mise-link-{suffix}"));
    let staged_copy = caskroom_app.with_extension(format!("mise-copy-{suffix}"));
    // The copy that used to be made here created this directory.
    file::create_dir_all(caskroom_app.parent().unwrap_or(Path::new(".")))?;
    file::remove_all(&staged_link)?;
    file::remove_all(&staged_copy)?;
    file::make_symlink(target, &staged_link)?;
    if caskroom_app.symlink_metadata().is_err() {
        // Nothing to replace: the app was copied straight into the appdir.
        return file::rename(&staged_link, caskroom_app)
            .wrap_err("failed to link Caskroom app to the installed app");
    }
    file::rename(caskroom_app, &staged_copy)?;
    if let Err(err) = file::rename(&staged_link, caskroom_app) {
        let _ = file::rename(&staged_copy, caskroom_app);
        let _ = file::remove_all(&staged_link);
        return Err(err).wrap_err("failed to replace Caskroom app copy with symlink");
    }
    if let Err(err) = file::remove_all(&staged_copy) {
        warn!(
            "brew-cask: failed to remove staged app copy {}: {err:#}",
            staged_copy.display()
        );
    }
    Ok(())
}

/// Atomically replace an app inside `parent`, restoring the previous bundle if
/// activation fails. All operations are `*at`-relative to the verified
/// descriptor, so no application directory pathname is ever re-resolved.
#[cfg(unix)]
/// An app appeared at the destination while this entry staged its own bundle.
///
/// Typed so the caller can tell it apart from an ordinary activation failure:
/// only this one means nothing was activated and the staged copies are safe to
/// discard.
#[derive(Debug)]
struct AppTargetCollision;

impl std::fmt::Display for AppTargetCollision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("an app appeared at the destination while this one was being staged")
    }
}

impl std::error::Error for AppTargetCollision {}

fn swap_app_at(
    parent: &TrustedOperationParent,
    name: &std::ffi::OsStr,
    stage: impl std::os::fd::AsFd,
    old_name: &std::ffi::OsStr,
    allow_replace: bool,
) -> Result<bool> {
    if !allow_replace {
        // This entry does not own the target, so the checks above concluded
        // nothing was there. Copying the bundle takes long enough for Homebrew
        // or a person to create one since, and the swap below would move it
        // aside and then delete it.
        //
        // `mkdirat` claims the name atomically: it either creates the directory
        // or fails with EEXIST, with no window between testing and taking. The
        // rename that follows replaces only this empty directory, which POSIX
        // allows for an empty target. A platform no-replace rename
        // (`RENAME_NOREPLACE`, `RENAME_EXCL`) would express this in one step,
        // but neither is portable across the targets mise ships.
        match nix::sys::stat::mkdirat(
            &parent.fd,
            name,
            nix::sys::stat::Mode::from_bits_truncate(0o755),
        ) {
            Ok(()) => {}
            Err(nix::errno::Errno::EEXIST) => return Err(AppTargetCollision.into()),
            Err(err) => return Err(err.into()),
        }
        if let Err(err) = nix::fcntl::renameat(&stage, name, &parent.fd, name) {
            // Drop the placeholder, or a later apply reads the empty bundle
            // left behind as a foreign app and refuses.
            let _ = nix::unistd::unlinkat(&parent.fd, name, nix::unistd::UnlinkatFlags::RemoveDir);
            return Err(err).wrap_err_with(|| {
                format!(
                    "brew-cask: failed to activate {}",
                    Path::new(name).display()
                )
            });
        }
        return Ok(false);
    }
    // Atomic swap: rename the existing target aside before putting the new one
    // in place so a failure leaves the old app intact rather than nothing.
    remove_app_at(parent, old_name)?;
    let replaced = exists_at(&parent.fd, name)?;
    if replaced {
        nix::fcntl::renameat(&parent.fd, name, &parent.fd, old_name)?;
    }
    if let Err(e) = nix::fcntl::renameat(&stage, name, &parent.fd, name) {
        // Restore the old app if the swap failed.
        if exists_at(&parent.fd, old_name)? {
            let _ = nix::fcntl::renameat(&parent.fd, old_name, &parent.fd, name);
        }
        return Err(e).wrap_err_with(|| {
            format!(
                "brew-cask: failed to activate {}",
                Path::new(name).display()
            )
        });
    }
    // The replacement is already live. A cleanup failure must not report the
    // install as failed or prevent removing quarantine.
    if let Err(err) = remove_app_at(parent, old_name) {
        warn!(
            "brew-cask: failed to remove old app backup {}: {err:#}",
            Path::new(old_name).display()
        );
    }
    Ok(replaced)
}

/// Whether `name` exists in `dir`, without following a final symlink.
#[cfg(unix)]
fn exists_at<Fd: std::os::fd::AsFd>(dir: Fd, name: &std::ffi::OsStr) -> Result<bool> {
    match nix::sys::stat::fstatat(dir, name, nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(_) => Ok(true),
        Err(nix::errno::Errno::ENOENT) => Ok(false),
        Err(err) => Err(err.into()),
    }
}

/// Remove an app bundle inside `parent`, repairing protected contents before
/// escalating ownership. Removal and repair are bound to the descriptor.
#[cfg(unix)]
fn remove_app_at(parent: &TrustedOperationParent, name: &std::ffi::OsStr) -> Result<()> {
    match remove_all_at(&parent.fd, name) {
        Ok(()) => return Ok(()),
        Err(err) if !is_permission_denied(&err) => return Err(err),
        Err(_) => {}
    }

    repair_app_permissions_at(parent, name);
    match remove_all_at(&parent.fd, name) {
        Ok(()) => return Ok(()),
        Err(err) if !is_permission_denied(&err) => return Err(err),
        Err(_) => {}
    }

    let user = mise_util::unix_accounts::user_by_uid(nix::unistd::geteuid())?
        .map(|user| user.name)
        .ok_or_else(|| err!("brew-cask: could not determine current user"))?;
    // Match Homebrew's final ownership-recovery step. Both the unprivileged and
    // the elevated attempt run with their working directory bound to the
    // verified appdir descriptor and address the bundle by a relative name, so
    // the recursive chown cannot be redirected outside the validated directory
    // by a replacement of any appdir component. sudo::run_in_dir applies the
    // same system_packages.sudo policy as sudo::run and refuses to prompt
    // without a TTY.
    //
    // `-h -P` keep the recursion inside the bundle: cask bundles legitimately
    // contain symlinks, and without these the walk would dereference one that
    // points outward and change ownership of the referent outside the verified
    // application directory.
    let relative = Path::new(".").join(name);
    let status = run_in_trusted_dir(
        "chown",
        &[
            std::ffi::OsStr::new("-R"),
            std::ffi::OsStr::new("-h"),
            std::ffi::OsStr::new("-P"),
            std::ffi::OsStr::new("--"),
            std::ffi::OsStr::new(&user),
            relative.as_os_str(),
        ],
        &parent.fd,
    );
    if !matches!(status, Ok(status) if status.success()) {
        sudo::run_in_dir(
            "chown",
            &[
                "-R".to_string(),
                "-h".to_string(),
                "-P".to_string(),
                "--".to_string(),
                user,
                relative.display().to_string(),
            ],
            &parent.fd,
        )?;
    }
    repair_app_permissions_at(parent, name);
    remove_all_at(&parent.fd, name)
}

/// Clear flags, restore owner permissions, and remove ACLs from an app bundle,
/// resolving it relative to the verified descriptor.
///
/// Every command is recursive, so `-P` is mandatory: cask bundles legitimately
/// contain symlinks, and without it a bundle symlink pointing outside the
/// application directory would have the flags or permissions of its referent
/// changed instead. macOS `chmod`/`chflags` reject `-R` together with `-h`, but
/// `-P` alone keeps the recursion from dereferencing symlink entries (verified:
/// an outward symlink's referent keeps its original mode and flags).
#[cfg(unix)]
fn repair_app_permissions_at(parent: &TrustedOperationParent, name: &std::ffi::OsStr) {
    let relative = Path::new(".").join(name);
    let run = |program: &str, args: &[&str]| {
        let mut argv: Vec<&std::ffi::OsStr> = args.iter().map(std::ffi::OsStr::new).collect();
        argv.push(relative.as_os_str());
        let _ = run_in_trusted_dir(program, &argv, &parent.fd);
    };
    run("/usr/bin/chflags", &["-R", "-P", "--", "000"]);
    run("/bin/chmod", &["-R", "-P", "--", "u+rwx"]);
    run("/bin/chmod", &["-R", "-P", "-N"]);
}

/// Return whether an eyre chain originated from an I/O permission error.
fn is_permission_denied(err: &jdx_err::Report) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|err| err.kind() == std::io::ErrorKind::PermissionDenied)
            || cause
                .downcast_ref::<nix::errno::Errno>()
                .is_some_and(|err| {
                    matches!(err, nix::errno::Errno::EACCES | nix::errno::Errno::EPERM)
                })
    })
}

/// Retry a failed artifact-target mutation with sudo on permission errors.
///
/// Cask artifact targets can live in root-owned directories — most commonly
/// `/usr/local/bin` on Apple Silicon, where casks like docker-desktop
/// hardcode absolute binary targets. Homebrew elevates its cask
/// `ln`/`mkdir`/`rm`/`mv` calls when the target directory is not writable;
/// this matches that behavior. sudo::run honors `system_packages.sudo` and
/// never prompts for a password without a TTY.
fn with_sudo_fallback(result: Result<()>, program: &str, args: &[String]) -> Result<()> {
    match result {
        Err(err) if is_permission_denied(&err) => sudo::run(program, args, &[]),
        other => other,
    }
}

fn create_dir_all_elevating(dir: &Path) -> Result<()> {
    with_sudo_fallback(
        file::create_dir_all(dir),
        "mkdir",
        &["-p".into(), "--".into(), dir.display().to_string()],
    )
}

fn make_symlink_elevating(source: &Path, link: &Path) -> Result<()> {
    with_sudo_fallback(
        file::make_symlink(source, link).map(|_| ()),
        "ln",
        &symlink_command_args(source, link),
    )
}

fn symlink_command_args(source: &Path, link: &Path) -> Vec<String> {
    let mut args = vec!["-s".into(), "-f".into()];
    if cfg!(target_os = "macos") {
        args.push("-h".into());
    } else {
        args.push("-n".into());
    }
    args.extend([
        "--".into(),
        source.display().to_string(),
        link.display().to_string(),
    ]);
    args
}

fn rename_elevating(from: &Path, to: &Path) -> Result<()> {
    with_sudo_fallback(
        file::rename(from, to),
        "mv",
        &[
            "-f".into(),
            "--".into(),
            from.display().to_string(),
            to.display().to_string(),
        ],
    )
}

fn remove_artifact_target_elevating(path: &Path) -> Result<()> {
    let Ok(metadata) = path.symlink_metadata() else {
        return Ok(());
    };
    let (result, args) = if metadata.file_type().is_symlink() {
        (
            file::remove_file(path),
            vec!["-f".into(), "--".into(), path.display().to_string()],
        )
    } else {
        (
            file::remove_all(path),
            vec![
                "-r".into(),
                "-f".into(),
                "--".into(),
                path.display().to_string(),
            ],
        )
    };
    with_sudo_fallback(result, "rm", &args)
}

fn remove_empty_directory_elevating(path: &Path) -> Result<()> {
    let Ok(metadata) = path.symlink_metadata() else {
        return Ok(());
    };
    if !metadata.is_dir() {
        return Ok(());
    }
    if path
        .read_dir()
        .is_ok_and(|mut entries| entries.next().is_some())
    {
        return Ok(());
    }
    with_sudo_fallback(
        file::remove_dir(path),
        "rmdir",
        &["--".into(), path.display().to_string()],
    )
}

/// Copy a cask artifact while preserving macOS metadata where it matters.
///
/// Linux cask support currently covers font files, which do not need the
/// resource-fork and extended-attribute handling provided by `ditto`.
fn copy_cask_artifact(from: &Path, to: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        ditto(from, to)
    }
    #[cfg(not(target_os = "macos"))]
    {
        if from.is_dir() {
            file::create_dir_all(to)?;
            file::copy_dir_all_preserve_symlinks(from, to)
        } else {
            file::copy(from, to)
        }
    }
}

/// Collected eagerly: callers mutate the tree they just walked.
fn symlinks_under(root: &Path, min_depth: usize) -> Result<Vec<PathBuf>> {
    Ok(WalkDir::new(root)
        .follow_links(false)
        .min_depth(min_depth)
        .into_iter()
        .filter_map(|entry| match entry {
            Ok(entry) if entry.file_type().is_symlink() => Some(Ok(entry.into_path())),
            Ok(_) => None,
            Err(err) => Some(Err(err)),
        })
        .collect::<std::result::Result<Vec<_>, _>>()?)
}

fn copy_staged_artifact_closure(stage: &Path, owned_stage: &Path, source: &Path) -> Result<()> {
    let stage = lexically_normalized_path(stage);
    let mut pending = vec![lexically_normalized_path(source)];
    let mut visited = BTreeSet::new();
    while let Some(source) = pending.pop() {
        let relative = staged_relative_path(&stage, &source).ok_or_else(|| {
            err!(
                "brew-cask: staged symlink target escaped extraction root: {}",
                source.display()
            )
        })?;
        if relative.components().next().is_some()
            && !source
                .parent()
                .is_some_and(|parent| path_starts_with_resolved_root(parent, &stage))
        {
            bail!(
                "brew-cask: staged symlink path escaped extraction root: {}",
                source.display()
            );
        }
        if !visited.insert(relative.to_path_buf()) {
            continue;
        }
        let destination = owned_stage.join(&relative);
        let metadata = source.symlink_metadata()?;
        if destination.symlink_metadata().is_err() {
            if let Some(parent) = destination.parent() {
                file::create_dir_all(parent)?;
            }
            if metadata.file_type().is_symlink() {
                file::make_symlink(&std::fs::read_link(&source)?, &destination)?;
            } else {
                copy_cask_artifact(&source, &destination)?;
            }
        } else if metadata.is_dir() && destination.is_dir() {
            copy_cask_artifact(&source, &destination)?;
        }

        for link in symlinks_under(&destination, 0)? {
            let link_relative = link.strip_prefix(owned_stage)?;
            let original_link = stage.join(link_relative);
            let link_source = std::fs::read_link(&link)?;
            let original_target = lexically_normalized_path(&resolve_symlink_target(
                &original_link,
                link_source.clone(),
            ));
            let Some(target_relative) = staged_relative_path(&stage, &original_target) else {
                continue;
            };
            let owned_target = owned_stage.join(&target_relative);
            pending.push(original_target);
            if link_source.is_absolute() {
                file::remove_file(&link)?;
                file::make_symlink(&owned_target, &link)?;
            }
        }
    }
    Ok(())
}

fn durabilize_staged_symlink_targets(
    stage: &Path,
    temporary_caskroom: &Path,
    targets: &mut FlightTargetTransaction,
) -> Result<()> {
    let owned_stage = temporary_caskroom.join(".homebrew-staged");
    for target in targets.installed.clone() {
        if staged_relative_path(stage, &target).is_some() {
            continue;
        }
        let Ok(metadata) = target.symlink_metadata() else {
            continue;
        };
        if !metadata.file_type().is_symlink() {
            continue;
        }
        let source = std::fs::read_link(&target)?;
        let staged_source = lexically_normalized_path(&resolve_symlink_target(&target, source));
        let Some(relative) = staged_relative_path(stage, &staged_source) else {
            continue;
        };
        let temporary_source = owned_stage.join(relative);
        copy_staged_artifact_closure(stage, &owned_stage, &staged_source)?;
        remove_artifact_target_elevating(&target)?;
        create_flight_symlink(&temporary_source, &target, FlightSudo::IfNeeded)?;
    }
    Ok(())
}

fn retarget_transient_symlinks(
    temporary_caskroom: &Path,
    installed_caskroom: &Path,
    final_caskroom: &Path,
    targets: &FlightTargetTransaction,
) -> Result<()> {
    for target in &targets.installed {
        let Ok(metadata) = target.symlink_metadata() else {
            continue;
        };
        if !metadata.file_type().is_symlink() {
            continue;
        }
        let source = std::fs::read_link(target)?;
        let resolved = resolve_symlink_target(target, source);
        let Ok(relative) = resolved.strip_prefix(temporary_caskroom) else {
            continue;
        };
        remove_artifact_target_elevating(target)?;
        create_flight_symlink(&final_caskroom.join(relative), target, FlightSudo::IfNeeded)?;
    }
    for target in symlinks_under(installed_caskroom, 1)? {
        let source = std::fs::read_link(&target)?;
        // Relative links retain the same relationship when the whole caskroom is
        // renamed. Only absolute links embed the temporary caskroom path.
        if !source.is_absolute() {
            continue;
        }
        let Ok(relative) = source.strip_prefix(temporary_caskroom) else {
            continue;
        };
        file::remove_file(&target)?;
        create_flight_symlink(&final_caskroom.join(relative), &target, FlightSudo::Never)?;
    }
    Ok(())
}

fn install_generic_artifact(
    stage: &Path,
    temporary_caskroom: &Path,
    artifact: &GenericArtifact,
    targets: &mut FlightTargetTransaction,
) -> Result<()> {
    let source = find_artifact_matching(stage, &artifact.source, |_| true)
        .ok_or_else(|| err!("brew-cask: artifact '{}' was not found", artifact.source))?;
    if !path_starts_with_resolved_root(&source, stage) {
        bail!(
            "brew-cask: refusing generic artifact source outside the extraction root: {}",
            source.display()
        );
    }
    let target = generic_artifact_target_path(&artifact.target)?;
    // Not a lexical `strip_prefix`: the lookup resolves symlinks it had to
    // traverse, so a source reached that way can be contained by the stage
    // without sharing its literal prefix — as it is whenever `stage` itself
    // has a symlinked ancestor. `staged_relative_path` retries against the
    // resolved stage, matching the containment check above.
    let relative_source = staged_relative_path(stage, &source).ok_or_else(|| {
        err!(
            "brew-cask: generic artifact source is not contained by the extraction root: {}",
            source.display()
        )
    })?;
    let caskroom_source = temporary_caskroom.join(relative_source);
    if !path_starts_with_resolved_root(&caskroom_source, temporary_caskroom) {
        bail!(
            "brew-cask: refusing to stage generic artifact through a path outside the caskroom: {}",
            caskroom_source.display()
        );
    }
    #[cfg(not(unix))]
    if let Some(parent) = target.parent() {
        file::create_dir_all(parent)?;
    }
    let elevated_target = targets.protect_generic(&target)?;
    copy_generic_artifact(&source, &target, elevated_target.as_deref())?;
    if let Some(parent) = caskroom_source.parent() {
        file::create_dir_all(parent)?;
    }
    file::make_symlink(&target, &caskroom_source)?;
    targets.record_installed(target);
    Ok(())
}

fn copy_generic_artifact(from: &Path, to: &Path, elevated_target: Option<&Path>) -> Result<()> {
    validate_generic_copy_target(to)?;
    #[cfg(unix)]
    {
        if let Some(target) = elevated_target {
            copy_generic_artifact_elevated(from, target)
        } else {
            copy_generic_artifact_unprivileged(from, to)
        }
    }
    #[cfg(not(unix))]
    {
        let _ = elevated_target;
        copy_cask_artifact(from, to)
    }
}

#[cfg(unix)]
fn copy_generic_artifact_unprivileged(from: &Path, to: &Path) -> Result<()> {
    let parent = open_trusted_operation_parent(to, true, true)?;
    let name = to
        .file_name()
        .ok_or_else(|| err!("brew-cask: generic artifact target has no filename"))?;
    let staging_name = format!(".mise-copy-{}", mise_util::rand::random_string(16));
    nix::sys::stat::mkdirat(
        &parent.fd,
        staging_name.as_str(),
        nix::sys::stat::Mode::S_IRWXU,
    )?;
    let staging_fd = open_dir_nofollow_at(&parent.fd, staging_name.as_str())?;
    let staging_stat = nix::sys::stat::fstat(&staging_fd)?;
    if staging_stat.st_uid != nix::unistd::geteuid().as_raw() || staging_stat.st_mode & 0o077 != 0 {
        bail!("brew-cask: temporary artifact directory is not private");
    }
    let staging = TrustedOperationParent { fd: staging_fd };
    let temporary_name = std::ffi::OsStr::new("payload");
    match copy_cask_artifact_at(from, &staging.fd, temporary_name) {
        Ok(()) => {
            match nix::fcntl::renameat(&staging.fd, temporary_name, &parent.fd, name)
                .wrap_err_with(|| format!("failed to install {}", to.display()))
            {
                Ok(()) => {
                    remove_private_staging_dir(&parent, &staging, staging_name.as_ref())?;
                    Ok(())
                }
                Err(err) => {
                    remove_all_at(&staging.fd, temporary_name).wrap_err_with(|| {
                            format!(
                                "failed to clean up temporary generic artifact after rename failed: {err:#}"
                            )
                        })?;
                    remove_private_staging_dir(&parent, &staging, staging_name.as_ref())?;
                    Err(err)
                }
            }
        }
        Err(err) => {
            let _ = remove_all_at(&staging.fd, temporary_name);
            let _ = remove_private_staging_dir(&parent, &staging, staging_name.as_ref());
            Err(err)
        }
    }
}

#[cfg(unix)]
fn copy_generic_artifact_elevated(from: &Path, to: &Path) -> Result<()> {
    ensure_target_absent(to)?;
    let staging = tempfile::Builder::new()
        .prefix("mise-cask-copy-")
        .tempdir()?;
    let payload = staging.path().join("payload");
    copy_cask_artifact(from, &payload)?;
    sudo::run(
        "mv",
        &[
            "--".into(),
            payload.display().to_string(),
            to.display().to_string(),
        ],
        &[],
    )
}

#[cfg(unix)]
fn ensure_strict_elevated_target(target: &Path) -> Result<PathBuf> {
    let parent = target
        .parent()
        .ok_or_else(|| err!("brew-cask: generic artifact target has no parent"))?;
    let mut existing = parent;
    loop {
        match existing.symlink_metadata() {
            Ok(_) => break,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                existing = existing.parent().ok_or_else(|| {
                    err!("brew-cask: generic artifact parent has no existing ancestor")
                })?;
            }
            Err(err) => return Err(err.into()),
        }
    }
    let trusted = open_trusted_operation_parent(&existing.join(".mise-validation"), false, false)?;
    let stable_existing = trusted.stable_path()?;
    validate_strict_elevated_ancestors(&stable_existing)?;
    let missing = parent.strip_prefix(existing)?;
    let stable_parent = stable_existing.join(missing);
    if existing != parent {
        sudo::run(
            "mkdir",
            &[
                "-p".into(),
                "--".into(),
                stable_parent.display().to_string(),
            ],
            &[],
        )?;
    }
    let stable_parent = std::fs::canonicalize(&stable_parent)?;
    validate_strict_elevated_ancestors(&stable_parent)?;
    Ok(stable_parent.join(
        target
            .file_name()
            .ok_or_else(|| err!("brew-cask: generic artifact target has no filename"))?,
    ))
}

#[cfg(unix)]
fn validate_strict_elevated_ancestors(path: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let stable_prefix = file::desymlink_path(&prefix::prefix());
    for directory in path.ancestors() {
        let metadata = directory.symlink_metadata()?;
        if !strict_elevated_directory_is_trusted(
            directory,
            &stable_prefix,
            metadata.uid(),
            metadata.mode(),
        ) {
            bail!(
                "brew-cask: refusing elevated operation through mutable directory {}",
                directory.display()
            );
        }
    }
    Ok(())
}

#[cfg(unix)]
fn strict_elevated_directory_is_trusted(
    directory: &Path,
    stable_prefix: &Path,
    uid: u32,
    mode: u32,
) -> bool {
    uid == 0
        && mode & 0o002 == 0
        // Intel Homebrew conventionally uses root:admin 0775 for /usr/local.
        // Permit that exact prefix, but require every descendant and every
        // other ancestor used by the elevated operation to be non-writable.
        && (mode & 0o020 == 0 || directory == stable_prefix)
}

#[cfg(unix)]
fn ensure_target_absent(target: &Path) -> Result<()> {
    match target.symlink_metadata() {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(_) => bail!(
            "brew-cask: refusing elevated operation because target appeared: {}",
            target.display()
        ),
        Err(err) => Err(err.into()),
    }
}

/// Opens a directory relative to `parent`, never following symlinks.
#[cfg(unix)]
fn open_dir_nofollow_at<Fd: std::os::fd::AsFd, P: nix::NixPath + ?Sized>(
    parent: Fd,
    name: &P,
) -> Result<std::os::fd::OwnedFd> {
    Ok(nix::fcntl::openat(
        parent,
        name,
        nix::fcntl::OFlag::O_RDONLY
            | nix::fcntl::OFlag::O_DIRECTORY
            | nix::fcntl::OFlag::O_NOFOLLOW,
        nix::sys::stat::Mode::empty(),
    )?)
}

#[cfg(unix)]
fn copy_cask_artifact_at<Fd: std::os::fd::AsFd>(
    from: &Path,
    parent: Fd,
    name: &std::ffi::OsStr,
) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let metadata = from.symlink_metadata()?;
    let mode = nix::sys::stat::Mode::from_bits_truncate(
        metadata.permissions().mode() as nix::libc::mode_t
    );
    if metadata.file_type().is_symlink() {
        nix::unistd::symlinkat(&std::fs::read_link(from)?, parent, name)?;
    } else if metadata.is_dir() {
        nix::sys::stat::mkdirat(&parent, name, nix::sys::stat::Mode::S_IRWXU)?;
        let fd = open_dir_nofollow_at(&parent, name)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            copy_cask_artifact_at(&entry.path(), &fd, &entry.file_name())?;
        }
        nix::sys::stat::fchmod(&fd, mode)?;
    } else if metadata.is_file() {
        let destination = nix::fcntl::openat(
            parent,
            name,
            nix::fcntl::OFlag::O_WRONLY
                | nix::fcntl::OFlag::O_CREAT
                | nix::fcntl::OFlag::O_EXCL
                | nix::fcntl::OFlag::O_NOFOLLOW,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )?;
        let mut source = std::fs::File::open(from)?;
        let mut destination = std::fs::File::from(destination);
        copy_file_contents(&mut source, &mut destination)?;
        nix::sys::stat::fchmod(&destination, mode)?;
    } else {
        bail!(
            "brew-cask: unsupported generic artifact type: {}",
            from.display()
        );
    }
    Ok(())
}

#[cfg(all(unix, target_os = "macos"))]
fn copy_file_contents(from: &mut std::fs::File, to: &mut std::fs::File) -> Result<()> {
    use std::os::fd::AsRawFd;

    // SAFETY: both descriptors remain open for the call and fcopyfile does not
    // retain them. A null state requests the default copyfile state.
    let result = unsafe {
        nix::libc::fcopyfile(
            from.as_raw_fd(),
            to.as_raw_fd(),
            std::ptr::null_mut(),
            nix::libc::COPYFILE_DATA | nix::libc::COPYFILE_METADATA,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error().into())
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn copy_file_contents(from: &mut std::fs::File, to: &mut std::fs::File) -> Result<()> {
    std::io::copy(from, to)?;
    Ok(())
}

#[cfg(unix)]
fn remove_private_staging_dir(
    parent: &TrustedOperationParent,
    staging: &TrustedOperationParent,
    staging_name: &std::ffi::OsStr,
) -> Result<()> {
    let bound = nix::sys::stat::fstat(&staging.fd)?;
    let linked = nix::sys::stat::fstatat(
        &parent.fd,
        staging_name,
        nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW,
    )?;
    if bound.st_dev != linked.st_dev || bound.st_ino != linked.st_ino {
        bail!("brew-cask: temporary artifact directory was replaced");
    }
    nix::unistd::unlinkat(
        &parent.fd,
        staging_name,
        nix::unistd::UnlinkatFlags::RemoveDir,
    )?;
    Ok(())
}

fn validate_generic_copy_target(target: &Path) -> Result<()> {
    let prefix = prefix::prefix();
    if !target.starts_with(&prefix)
        || target.strip_prefix(&prefix)?.components().next().is_none()
        || !path_starts_with_resolved_root(target, &prefix)
    {
        bail!(
            "brew-cask: refusing generic artifact copy outside Homebrew prefix: {}",
            target.display()
        );
    }
    Ok(())
}

#[cfg(unix)]
struct TrustedOperationParent {
    fd: std::os::fd::OwnedFd,
}

#[cfg(unix)]
impl TrustedOperationParent {
    fn path(&self) -> Result<PathBuf> {
        #[cfg(target_os = "linux")]
        return Ok(
            Path::new("/proc/self/fd").join(std::os::fd::AsRawFd::as_raw_fd(&self.fd).to_string())
        );
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        {
            let mut path = PathBuf::new();
            nix::fcntl::fcntl(&self.fd, nix::fcntl::FcntlArg::F_GETPATH(&mut path))?;
            Ok(path)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "ios")))]
        Ok(Path::new("/dev/fd").join(std::os::fd::AsRawFd::as_raw_fd(&self.fd).to_string()))
    }

    fn stable_path(&self) -> Result<PathBuf> {
        Ok(std::fs::canonicalize(self.path()?)?)
    }
}

#[cfg(unix)]
fn trusted_parent_is_writable(parent: &TrustedOperationParent) -> Result<bool> {
    let stat = nix::sys::stat::fstat(&parent.fd)?;
    let uid = nix::unistd::geteuid().as_raw();
    if uid == 0 {
        return Ok(true);
    }
    if stat.st_uid == uid {
        return Ok(stat.st_mode & 0o200 != 0);
    }
    let gid = nix::unistd::getegid().as_raw();
    if stat.st_gid == gid || current_process_groups()?.contains(&stat.st_gid) {
        return Ok(stat.st_mode & 0o020 != 0);
    }
    Ok(stat.st_mode & 0o002 != 0)
}

#[cfg(unix)]
pub(crate) fn current_process_groups() -> Result<Vec<nix::libc::gid_t>> {
    let groups = mise_util::unix_accounts::process_groups()?;
    Ok(groups.into_iter().map(|gid| gid.as_raw()).collect())
}

#[cfg(unix)]
fn sudo_invoking_id(effective_uid: u32, variable: &str) -> Option<u32> {
    sudo_invoking_id_from(effective_uid, mise_util::env::var(variable).ok().as_deref())
}

#[cfg(unix)]
fn sudo_invoking_id_from(effective_uid: u32, value: Option<&str>) -> Option<u32> {
    if effective_uid != 0 {
        return None;
    }
    value
        .and_then(|value| value.parse().ok())
        .filter(|id| *id != 0)
}

#[cfg(unix)]
fn open_trusted_operation_parent(
    target: &Path,
    allow_current_user: bool,
    create_missing: bool,
) -> Result<TrustedOperationParent> {
    let prefix = prefix::prefix();
    let parent = target
        .parent()
        .ok_or_else(|| err!("brew-cask: generic artifact target has no parent"))?;
    let relative_parent = parent.strip_prefix(&prefix)?;
    let resolved_prefix = file::desymlink_path(&prefix);
    open_trusted_directory(
        &resolved_prefix,
        relative_parent,
        allow_current_user,
        create_missing,
    )
}

/// Open (and optionally create) `resolved_root`/`relative` one component at a
/// time with `O_NOFOLLOW`, verifying at every step that the component is a real
/// directory owned by root or the current user and not writable by an untrusted
/// party. `resolved_root` must already be a real (symlink-free) absolute path.
///
/// Walking component-by-component with `O_NOFOLLOW` binds the operation to the
/// exact directory chain that existed when the walk ran: a symlink cannot be
/// interposed for any component, and because every ancestor is verified as
/// non-untrusted-writable an unprivileged attacker cannot plant one to begin
/// with. Callers then mutate relative to the returned directory fd.
#[cfg(unix)]
fn open_trusted_directory(
    resolved_root: &Path,
    relative: &Path,
    allow_current_user: bool,
    create_missing: bool,
) -> Result<TrustedOperationParent> {
    use nix::fcntl::{OFlag, open, openat};
    use nix::sys::stat::{Mode, SFlag, fstat};

    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW;
    let mut fd = open(resolved_root, flags, Mode::empty()).wrap_err_with(|| {
        format!(
            "brew-cask: cannot open operation directory {}",
            resolved_root.display()
        )
    })?;
    let current_uid = nix::unistd::geteuid().as_raw();
    let current_gid = nix::unistd::getegid().as_raw();
    let current_groups = current_process_groups()?;
    let sudo_uid = sudo_invoking_id(current_uid, "SUDO_UID");
    let sudo_gid = sudo_invoking_id(current_uid, "SUDO_GID");
    let verify = |fd: &std::os::fd::OwnedFd, directory: &Path| -> Result<()> {
        let stat = fstat(fd)?;
        let owner_is_user = stat.st_uid == current_uid || Some(stat.st_uid) == sudo_uid;
        let trusted_owner = stat.st_uid == 0 || (allow_current_user && owner_is_user);
        let trusted_group = stat.st_gid == current_gid
            || Some(stat.st_gid) == sudo_gid
            || current_groups.contains(&stat.st_gid);
        let writable_by_untrusted = stat.st_mode & 0o002 != 0
            || (stat.st_mode & 0o020 != 0 && (!allow_current_user || !trusted_group));
        if !SFlag::from_bits_truncate(stat.st_mode).contains(SFlag::S_IFDIR)
            || !trusted_owner
            || writable_by_untrusted
        {
            bail!(
                "brew-cask: refusing operation through untrusted directory {}",
                directory.display()
            );
        }
        Ok(())
    };
    let mut directory = resolved_root.to_path_buf();
    verify(&fd, &directory)?;
    for component in relative.components() {
        let Component::Normal(name) = component else {
            bail!("brew-cask: invalid generic artifact parent");
        };
        directory.push(name);
        fd = match openat(&fd, name, flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(nix::errno::Errno::ENOENT) if create_missing => {
                match nix::sys::stat::mkdirat(
                    &fd,
                    name,
                    Mode::S_IRWXU | Mode::S_IRGRP | Mode::S_IXGRP | Mode::S_IROTH | Mode::S_IXOTH,
                ) {
                    Ok(()) | Err(nix::errno::Errno::EEXIST) => {}
                    Err(err) => {
                        return Err(err).wrap_err_with(|| {
                            format!(
                                "brew-cask: cannot create operation directory {}",
                                directory.display()
                            )
                        });
                    }
                }
                openat(&fd, name, flags, Mode::empty()).wrap_err_with(|| {
                    format!(
                        "brew-cask: cannot open operation directory {}",
                        directory.display()
                    )
                })?
            }
            Err(err) => {
                return Err(err).wrap_err_with(|| {
                    format!(
                        "brew-cask: cannot open operation directory {}",
                        directory.display()
                    )
                });
            }
        };
        verify(&fd, &directory)?;
    }
    Ok(TrustedOperationParent { fd })
}

/// Create the appdir (if missing) using symlink-safe, trust-verified directory
/// operations and return the bound descriptor.
///
/// Every component is opened with `openat`/`O_NOFOLLOW` and trust-checked, and
/// missing components are created with `mkdirat`, so a symlink interposed on any
/// component — including a not-yet-existing tail — is rejected rather than
/// followed.
///
/// The descriptor is returned rather than dropped so the caller can address the
/// app through it. Releasing it here would reintroduce the race: a replacement
/// of an accepted (user-owned) component between validation and mutation would
/// otherwise redirect the subsequent copy, rename, removal, and ownership
/// recovery, all of which resolve pathnames again.
#[cfg(unix)]
fn ensure_trusted_appdir(appdir: &Path) -> Result<TrustedOperationParent> {
    // Anchor the walk at `/` and verify every component from there. `/` is the
    // only directory that cannot be renamed or replaced, so it is the one safe
    // pathname to open; each component below it is opened with `openat` and
    // `O_NOFOLLOW` and trust-checked before descending.
    //
    // Scanning for the deepest existing ancestor and re-opening *that* by
    // pathname would reintroduce a race: between the scan and the open, a
    // same-uid process could replace the scanned directory with another
    // same-uid-owned real directory, which would pass the ownership checks and
    // become the retained descriptor. Starting from an unreplaceable root and
    // descending only through verified descriptors removes that window.
    // The path is walked exactly as given — it is NOT canonicalized here.
    // Canonicalizing would follow a symlink planted on the appdir or its tail,
    // which is precisely the substitution this walk must reject. Configured
    // overrides are already resolved by `target_app_dir`, so production paths
    // are symlink-free and the walk succeeds; a planted symlink hits
    // `O_NOFOLLOW` and fails.
    let relative = appdir.strip_prefix(Path::new("/")).map_err(|_| {
        err!(
            "brew-cask: app directory '{}' must be an absolute path",
            appdir.display()
        )
    })?;
    // `allow_current_user` is true because a per-user appdir such as
    // `~/Applications` is legitimately owned by the invoking user.
    open_trusted_directory(Path::new("/"), relative, true, true)
}

fn run_installer_artifact(
    stage: &Path,
    installer: &InstallerArtifact,
    copied_files: &BTreeSet<PathBuf>,
) -> Result<()> {
    let executable = stage.join(&installer.executable);
    if staged_relative_path(stage, &executable).is_none() {
        bail!(
            "brew-cask: refusing installer executable outside trusted installer roots: {}",
            executable.display()
        );
    }
    if !executable.is_file() {
        bail!(
            "brew-cask: installer executable '{}' was not found",
            installer.executable
        );
    }
    let executable = file::desymlink_path(&executable);
    if !executable.starts_with(file::desymlink_path(stage)) && !copied_files.contains(&executable) {
        bail!(
            "brew-cask: refusing installer executable outside trusted installer roots: {}",
            executable.display()
        );
    }
    file::make_executable(&executable)?;
    let prefix = prefix::prefix();
    let mut paths = vec![prefix.join("bin"), prefix.join("sbin")];
    if let Some(path) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&path));
    }
    let path = std::env::join_paths(paths)?;
    if installer.sudo {
        return sudo::run(
            &executable.to_string_lossy(),
            &installer.args,
            &[("PATH".to_string(), path.to_string_lossy().into_owned())],
        );
    }
    CmdLineRunner::new(executable)
        .env("PATH", path)
        .args(&installer.args)
        .raw(true)
        .execute()
}

/// Expands the placeholders the Homebrew API leaves in installer scripts
/// (`$HOMEBREW_PREFIX`, `$APPDIR`, `$HOME`, ...).
///
/// Homebrew stages casks in the caskroom version directory, so casks often
/// name the executable as `$HOMEBREW_PREFIX/Caskroom/<token>/<version>/<path>`.
/// mise runs installers from its own stage, so that form is rewritten to the
/// stage-relative `<path>`. Arguments that name the version directory, such as
/// an install destination, are pointed at the stage too: later artifacts are
/// looked up there, and activation replaces the version directory. The metadata
/// names Homebrew's caskroom even when macos-app keeps its state elsewhere.
fn expand_installer_artifact(
    cask: &Cask,
    installer: &InstallerArtifact,
    stage: &Path,
    appdir: &Path,
) -> InstallerArtifact {
    let executable = expand_flight_template(cask, &installer.executable, stage, appdir);
    let homebrew_staged_path = prefix::prefix()
        .join("Caskroom")
        .join(&cask.token)
        .join(&cask.version);
    let executable = match Path::new(&executable).strip_prefix(&homebrew_staged_path) {
        Ok(relative)
            if !relative
                .components()
                .any(|component| matches!(component, Component::ParentDir)) =>
        {
            relative.to_string_lossy().into_owned()
        }
        _ => executable,
    };
    InstallerArtifact {
        executable,
        args: installer
            .args
            .iter()
            .map(|arg| {
                let arg = expand_flight_template(cask, arg, stage, appdir);
                redirect_staged_path(&arg, &homebrew_staged_path, stage)
            })
            .collect(),
        sudo: installer.sudo,
    }
}

/// Replaces `staged_path` in an installer argument with `stage`, including
/// after `=` in an option such as `--prefix=<path>`. A longer path that merely
/// contains it, a sibling that shares its prefix (`1.0.0-beta` for `1.0.0`),
/// and a path that climbs with `..` are kept.
fn redirect_staged_path(arg: &str, staged_path: &Path, stage: &Path) -> String {
    let Some((before, after)) = arg.split_once(&*staged_path.to_string_lossy()) else {
        return arg.to_string();
    };
    let climbs = Path::new(after)
        .components()
        .any(|component| matches!(component, Component::ParentDir));
    let starts_path = before.is_empty() || before.ends_with('=');
    let ends_component = after.is_empty() || after.starts_with('/');
    if climbs || !starts_path || !ends_component {
        return arg.to_string();
    }
    format!("{before}{}{after}", stage.display())
}

fn run_installers_before_durabilizing(
    stage: &Path,
    temporary_caskroom: &Path,
    installers: &[InstallerArtifact],
    targets: &mut FlightTargetTransaction,
    mut completed: impl FnMut(usize) -> Result<()>,
) -> Result<()> {
    for (index, installer) in installers.iter().enumerate() {
        run_installer_artifact(stage, installer, targets.copied_files())?;
        completed(index)?;
    }
    durabilize_staged_symlink_targets(stage, temporary_caskroom, targets)
}

fn generic_artifact_target_path(target: &str) -> Result<PathBuf> {
    let prefix = prefix::prefix();
    let expanded = target.replace("$HOMEBREW_PREFIX", &prefix.to_string_lossy());
    let target = PathBuf::from(expanded);
    if !target.is_absolute()
        || !target.starts_with(&prefix)
        || target.strip_prefix(&prefix)?.components().next().is_none()
        || target
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        || !path_starts_with_resolved_root(&target, &prefix)
    {
        bail!(
            "brew-cask: generic artifact target '{}' must stay below {}",
            target.display(),
            prefix.display()
        );
    }
    Ok(target)
}

/// The receipt of the currently installed version, if there is one.
fn previous_receipt(cask: &Cask) -> Result<Option<CaskReceipt>> {
    let Some(version) = installed_version(cask.manager, &cask.token) else {
        return Ok(None);
    };
    read_receipt(&caskroom_version_dir(cask.manager, &cask.token, &version))
}

fn previous_generic_targets(cask: &Cask) -> Result<Vec<CaskTargetRecord>> {
    let Some(receipt) = previous_receipt(cask)? else {
        return Ok(Vec::new());
    };
    Ok(receipt
        .targets
        .into_iter()
        .filter(|record| receipt.generic.contains(&record.path))
        .collect())
}

fn remove_obsolete_generic_artifacts(
    previous_targets: &[CaskTargetRecord],
    current_targets: &[PathBuf],
) -> Result<()> {
    let prefix = prefix::prefix();
    for record in previous_targets {
        if current_targets.contains(&record.path) || !cask_target_record_matches(record)? {
            continue;
        }
        if !path_starts_with_resolved_root(&record.path, &prefix) {
            bail!(
                "brew-cask: refusing to remove generic artifact outside {}: {}",
                prefix.display(),
                record.path.display()
            );
        }
        if let Err(err) = remove_trusted_generic_target(&record.path) {
            warn!(
                "brew-cask: leaving obsolete generic artifact {} because its parent directories are mutable: {err:#}",
                record.path.display()
            );
        }
    }
    Ok(())
}

/// Remove app bundles that the previous receipt owned but the current cask no
/// longer declares. This runs only after the replacement Caskroom and its
/// receipt are durable, so a failed upgrade leaves the old bundle untouched.
///
/// App targets are removed through a verified directory descriptor rather than
/// their path. The old receipt's fingerprint must still match, which leaves a
/// bundle a user has changed since the previous install alone.
#[cfg(unix)]
fn remove_obsolete_app_targets(cask: &Cask, previous: Option<&CaskReceipt>, current: &[PathBuf]) {
    let Some(previous) = previous else {
        return;
    };
    for path in &previous.apps {
        if current
            .iter()
            .any(|current| paths_resolve_to_same_target(current, path))
            || previous
                .metadata_only_apps
                .iter()
                .any(|metadata_only| paths_resolve_to_same_target(metadata_only, path))
        {
            continue;
        }
        let Some(record) = previous
            .targets
            .iter()
            .find(|record| paths_resolve_to_same_target(&record.path, path))
        else {
            continue;
        };
        if record.fingerprint.kind != CaskTargetKind::Directory {
            continue;
        }
        let Some(parent_path) = path.parent() else {
            continue;
        };
        let Some(name) = path.file_name() else {
            continue;
        };
        let cleanup = (|| -> Result<()> {
            if cask_target_claimed_by_another(cask.manager, &cask.token, path)? {
                return Ok(());
            }
            let parent = ensure_trusted_appdir(parent_path)?;
            if cask_target_fingerprint_at(&parent.fd, name)? != record.fingerprint {
                return Ok(());
            }
            remove_app_at(&parent, name)
        })();
        if let Err(err) = cleanup {
            warn!(
                "brew-cask: leaving obsolete app {}: {err:#}",
                path.display()
            );
        }
    }
}

#[cfg(not(unix))]
fn remove_obsolete_app_targets(cask: &Cask, previous: Option<&CaskReceipt>, current: &[PathBuf]) {
    let Some(previous) = previous else {
        return;
    };
    for path in &previous.apps {
        if current.contains(path) || previous.metadata_only_apps.contains(path) {
            continue;
        }
        let Some(record) = previous.targets.iter().find(|record| record.path == *path) else {
            continue;
        };
        if !cask_target_claimed_by_another(cask.manager, &cask.token, path).unwrap_or(true)
            && record.fingerprint.kind == CaskTargetKind::Directory
            && cask_target_record_matches(record).unwrap_or(false)
        {
            if let Err(err) = file::remove_all(path) {
                warn!(
                    "brew-cask: leaving obsolete app {}: {err:#}",
                    path.display()
                );
            }
        }
    }
}

fn remove_trusted_generic_target(target: &Path) -> Result<()> {
    let expected_parent = resolved_parent(target)?;
    match remove_trusted_generic_target_from(target, &expected_parent) {
        Ok(()) => Ok(()),
        Err(err) if is_permission_denied(&err) => {
            #[cfg(unix)]
            let operation_target = ensure_strict_elevated_target(target)?;
            #[cfg(not(unix))]
            let operation_target = target.to_path_buf();
            remove_artifact_target_elevating(&operation_target).wrap_err_with(|| {
                format!(
                    "failed to remove generic artifact after unprivileged removal failed: {err:#}"
                )
            })
        }
        Err(err) => Err(err),
    }
}

fn remove_trusted_generic_target_from(target: &Path, expected_parent: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let parent = open_trusted_operation_parent(target, true, false)?;
        validate_trusted_operation_parent(&parent, expected_parent)?;
        let name = target
            .file_name()
            .ok_or_else(|| err!("brew-cask: generic artifact target has no filename"))?;
        remove_all_at(&parent.fd, name)
    }
    #[cfg(not(unix))]
    {
        let _ = expected_parent;
        file::remove_all(target)
    }
}

#[cfg(unix)]
fn validate_trusted_operation_parent(
    parent: &TrustedOperationParent,
    expected_parent: &Path,
) -> Result<()> {
    let actual_parent = std::fs::canonicalize(parent.path()?)?;
    if actual_parent != expected_parent {
        bail!(
            "brew-cask: refusing operation through a changed generic artifact parent: {}",
            expected_parent.display()
        );
    }
    Ok(())
}

fn rename_trusted_generic_target(from: &Path, to: &Path, expected_parent: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        if from.parent() != to.parent() {
            bail!("brew-cask: generic artifact backup changed directories");
        }
        let parent = open_trusted_operation_parent(from, true, false)?;
        validate_trusted_operation_parent(&parent, expected_parent)?;
        let from_name = from
            .file_name()
            .ok_or_else(|| err!("brew-cask: generic artifact source has no filename"))?;
        let to_name = to
            .file_name()
            .ok_or_else(|| err!("brew-cask: generic artifact target has no filename"))?;
        nix::fcntl::renameat(&parent.fd, from_name, &parent.fd, to_name)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = expected_parent;
        file::rename(from, to)
    }
}

#[cfg(target_os = "macos")]
fn ditto(from: &Path, to: &Path) -> Result<()> {
    let status = std::process::Command::new("ditto")
        .arg(from)
        .arg(to)
        .status()
        .wrap_err("failed to run ditto")?;
    if !status.success() {
        bail!(
            "ditto failed copying {} to {}",
            from.display(),
            to.display()
        );
    }
    Ok(())
}

/// Run a helper with its working directory bound to `dir` via `fchdir`, so
/// relative arguments resolve from that exact directory inode.
///
/// Passing a pathname to a subprocess would let it re-resolve every component,
/// which a same-uid replacement can redirect. `fchdir` in the child pins
/// resolution to the descriptor mise already verified, so relative names cannot
/// escape the validated application directory.
#[cfg(unix)]
fn run_in_trusted_dir<Fd: std::os::fd::AsFd>(
    program: &str,
    args: &[&std::ffi::OsStr],
    dir: Fd,
) -> Result<std::process::ExitStatus> {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;

    let raw = dir.as_fd().as_raw_fd();
    let mut cmd = std::process::Command::new(program);
    cmd.args(args);
    // SAFETY: `fchdir` is async-signal-safe and only alters the child's working
    // directory. `raw` stays open in the parent for the duration of the spawn,
    // and CLOEXEC (if set) only takes effect at exec, after pre_exec runs.
    unsafe {
        cmd.pre_exec(move || {
            if nix::libc::fchdir(raw) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.status()
        .wrap_err_with(|| format!("failed to run {program}"))
}

/// Copy the bundle `from` into a freshly created directory `name` inside `dir`,
/// without ever letting the copy resolve `name` as a pathname.
///
/// `name` is created with `mkdirat` and then opened with `openat`/`O_NOFOLLOW`,
/// so the destination is guaranteed to be a real directory this call created.
/// `ditto` is then pointed at that descriptor's working directory, so it writes
/// into the bound inode rather than resolving a relative name. Without this, a
/// same-uid process could create the predictable temporary name as a symlink
/// after the preceding removal and `ditto` would follow it, copying the
/// application outside the verified application directory.
///
/// A racing creation of `name` surfaces as `EEXIST` and fails closed rather than
/// being followed.
#[cfg(unix)]
fn ditto_into<Fd: std::os::fd::AsFd>(
    from: &Path,
    dir: Fd,
    name: &std::ffi::OsStr,
    manager: CaskManager,
) -> Result<()> {
    nix::sys::stat::mkdirat(&dir, name, nix::sys::stat::Mode::S_IRWXU).wrap_err_with(|| {
        format!(
            "brew-cask: cannot create staging directory {}",
            Path::new(name).display()
        )
    })?;
    let destination = open_dir_nofollow_at(&dir, name).wrap_err_with(|| {
        format!(
            "brew-cask: cannot open staging directory {}",
            Path::new(name).display()
        )
    })?;
    let stat = nix::sys::stat::fstat(&destination)?;
    if stat.st_uid != nix::unistd::geteuid().as_raw() {
        bail!("brew-cask: staging directory is not owned by the current user");
    }
    // `ditto src dst` copies the *contents* of src into dst, so pointing it at
    // the bound directory reproduces the bundle in place.
    let status = run_in_trusted_dir(
        "ditto",
        &[from.as_os_str(), std::ffi::OsStr::new(".")],
        &destination,
    )?;
    if !status.success() {
        bail!(
            "ditto failed copying {} to {}",
            from.display(),
            Path::new(name).display()
        );
    }
    // Restore the bundle's own permissions, which the private staging mode hid.
    if let Ok(metadata) = from.symlink_metadata() {
        use std::os::unix::fs::PermissionsExt;
        let mode = nix::sys::stat::Mode::from_bits_truncate(
            metadata.permissions().mode() as nix::libc::mode_t
        );
        nix::sys::stat::fchmod(&destination, mode)?;
    }
    // Homebrew makes the bundle owner-writable when propagating quarantine.
    // Even with no attribute present, a cask's postflight `xattr -dr` fails
    // on read-only files. Stay inside the private copy and skip symlinks.
    if manager == CaskManager::BrewCask {
        let args = ["-R", "-P", "u+w", "."].map(std::ffi::OsStr::new);
        if !run_in_trusted_dir("/bin/chmod", &args, &destination)?.success() {
            bail!(
                "brew-cask: failed to make {} owner-writable",
                Path::new(name).display()
            );
        }
    }
    Ok(())
}

fn install_pkg(stage: &Path, pkg: &PkgArtifact) -> Result<()> {
    let source = find_file_artifact(stage, &pkg.source)
        .ok_or_else(|| err!("brew-cask: pkg artifact '{}' was not found", pkg.source))?;
    // Like Homebrew, hand the choices to installer as a temporary plist.
    let choices_file = if pkg.choices.is_empty() {
        None
    } else {
        let mut file = tempfile::Builder::new()
            .prefix("choices")
            .suffix(".xml")
            .tempfile()?;
        std::io::Write::write_all(&mut file, &pkg_choices_plist(&pkg.choices)?)?;
        file.as_file().sync_all()?;
        Some(file)
    };
    let args = pkg_installer_args(&source, choices_file.as_ref().map(|file| file.path()));
    sudo::run("installer", &args, &[])
}

fn pkg_installer_args(source: &Path, choices: Option<&Path>) -> Vec<String> {
    let mut args = vec![
        "-pkg".to_string(),
        source.display().to_string(),
        "-target".to_string(),
        "/".to_string(),
    ];
    if let Some(choices) = choices {
        args.push("-applyChoiceChangesXML".to_string());
        args.push(choices.display().to_string());
    }
    args
}

/// Serializes pkg choices as the XML plist array that `installer
/// -applyChoiceChangesXML` reads, matching Homebrew's `Plist::Emit.dump`.
fn pkg_choices_plist(choices: &[PkgChoice]) -> Result<Vec<u8>> {
    let choices = choices
        .iter()
        .map(|choice| {
            let mut entry = plist::Dictionary::new();
            entry.insert("choiceIdentifier".into(), choice.identifier.clone().into());
            let flag = |value: bool| plist::Value::Integer(i64::from(value).into());
            let (attribute, setting) = match &choice.change {
                PkgChoiceChange::Selected(value) => ("selected", flag(*value)),
                PkgChoiceChange::Enabled(value) => ("enabled", flag(*value)),
                PkgChoiceChange::Visible(value) => ("visible", flag(*value)),
                PkgChoiceChange::CustomLocation(path) => {
                    ("customLocation", plist::Value::String(path.clone()))
                }
            };
            entry.insert("choiceAttribute".into(), attribute.into());
            entry.insert("attributeSetting".into(), setting);
            plist::Value::Dictionary(entry)
        })
        .collect();
    let mut xml = Vec::new();
    plist::Value::Array(choices).to_writer_xml(&mut xml)?;
    Ok(xml)
}

fn stage_font(stage: &Path, caskroom: &Path, font: &FontArtifact) -> Result<()> {
    let caskroom_font = caskroom_font_path(caskroom, font)?;
    file::remove_all(&caskroom_font)?;
    if let Some(parent) = caskroom_font.parent() {
        file::create_dir_all(parent)?;
    }
    let source = find_file_artifact(stage, &font.source)
        .ok_or_else(|| err!("brew-cask: font artifact '{}' was not found", font.source))?;
    copy_cask_artifact(&source, &caskroom_font)?;
    Ok(())
}

fn link_font(caskroom: &Path, font: &FontArtifact) -> Result<()> {
    let caskroom_font = caskroom_font_path(caskroom, font)?;
    if !caskroom_font.is_file() {
        bail!("brew-cask: font artifact '{}' was not staged", font.source);
    }
    let target = font_target_path(font)?;
    if let Some(parent) = target.parent() {
        file::create_dir_all(parent)?;
    }
    // Atomic swap: rename existing font aside before copying the new one so
    // that a failure during copy leaves the old font intact.
    let old_target = target.with_extension(format!(
        "mise-old-{}",
        mise_util::hash::hash_to_str(&target.display().to_string())
    ));
    file::remove_all(&old_target)?;
    if target.exists() {
        file::rename(&target, &old_target)?;
    }
    if let Err(e) = copy_cask_artifact(&caskroom_font, &target) {
        if old_target.exists() {
            let _ = file::rename(&old_target, &target);
        }
        return Err(e);
    }
    file::remove_all(&old_target)?;
    Ok(())
}

fn caskroom_font_path(caskroom: &Path, font: &FontArtifact) -> Result<PathBuf> {
    let name = font_filename(font)?;
    Ok(caskroom.join(name))
}

fn font_filename(font: &FontArtifact) -> Result<String> {
    match &font.target {
        Some(target) => {
            let home = mise_util::dirs::HOME.to_string_lossy();
            let mut expanded = target.replace("$HOME", &home);
            if let Some(rest) = expanded.strip_prefix("~/") {
                expanded = home.to_string() + "/" + rest;
            } else if expanded == "~" {
                expanded = home.to_string();
            }
            let expanded_path = Path::new(&expanded);
            if expanded_path.is_absolute() {
                let macos_fonts_dir = mise_util::dirs::HOME.join("Library").join("Fonts");
                for fonts_dir in [font_dir(), macos_fonts_dir] {
                    if let Ok(relative) = expanded_path.strip_prefix(fonts_dir) {
                        return Ok(relative.to_string_lossy().to_string());
                    }
                }
                return Ok(file_name_str(expanded_path, "font target")?.to_string());
            }
            Ok(expanded)
        }
        None => Ok(file_name_str(Path::new(&font.source), "font source")?.to_string()),
    }
}

fn previous_font_targets(cask: &Cask) -> Result<Vec<PathBuf>> {
    Ok(previous_receipt(cask)?
        .map(|receipt| receipt.fonts)
        .unwrap_or_default())
}

fn remove_obsolete_fonts(
    cask: &Cask,
    previous_targets: &[PathBuf],
    current_targets: &[PathBuf],
) -> Result<()> {
    let token_dir = file::desymlink_path(&caskroom_token_dir(cask.manager, &cask.token));
    for target in previous_targets {
        if current_targets.contains(target) {
            continue;
        }
        if !target.is_file() {
            continue;
        }
        // Only remove the file if it was staged by us — check that it
        // resides under the platform font directory and the caskroom still has a
        // staged copy (from the previous version directory).
        let fonts_dir = font_dir();
        if !target.starts_with(&fonts_dir) {
            continue;
        }
        // Check if any version directory under the token dir contains this font
        // path, indicating it was staged by a previous version of this cask.
        let relative = target.strip_prefix(&fonts_dir).ok();
        let has_staged_copy = std::fs::read_dir(&token_dir)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_type().is_ok_and(|ft| ft.is_dir()))
            .any(|entry| relative.is_some_and(|path| entry.path().join(path).is_file()));
        if has_staged_copy {
            file::remove_file(target)?;
        }
    }
    Ok(())
}

fn font_target_path(font: &FontArtifact) -> Result<PathBuf> {
    let name = font_filename(font)?;
    let name_path = Path::new(&name);
    if name_path.is_absolute()
        || name_path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        || name_path.components().next().is_none()
    {
        bail!("brew-cask: invalid font target '{}'", name);
    }
    Ok(font_dir().join(name_path))
}

fn font_dir() -> PathBuf {
    if cfg!(target_os = "linux") {
        mise_util::env::XDG_DATA_HOME.join("fonts")
    } else {
        mise_util::dirs::HOME.join("Library").join("Fonts")
    }
}

fn stage_completion(
    stage: &Path,
    caskroom: &Path,
    cask: &Cask,
    apps: &[AppArtifact],
    completion: &CompletionArtifact,
) -> Result<()> {
    let target = completion.target_path()?;
    let caskroom_completion = caskroom_completion_path(caskroom, &target)?;
    let source = find_completion_source(stage, caskroom, cask, apps, &completion.source)?
        .ok_or_else(|| {
            err!(
                "brew-cask: {} completion artifact '{}' was not found",
                completion.shell.name(),
                completion.source
            )
        })?;
    if !file::same_file(&source, &caskroom_completion) {
        file::remove_all(&caskroom_completion)?;
        if let Some(parent) = caskroom_completion.parent() {
            file::create_dir_all(parent)?;
        }
        file::copy(&source, &caskroom_completion)?;
    }
    Ok(())
}

fn stage_generated_completions(
    stage: &Path,
    caskroom: &Path,
    cask: &Cask,
    apps: &[AppArtifact],
    completion: &GeneratedCompletionArtifact,
) -> Result<()> {
    let executable = find_generated_completion_executable(stage, caskroom, cask, apps, completion)?;
    if executable.starts_with(stage) || executable.starts_with(caskroom) {
        file::make_executable(&executable)?;
    }
    let args = expand_generated_completion_args(caskroom, cask, &completion.args);
    let base_name = completion.resolved_base_name(cask);
    for shell in &completion.shells {
        let target = generated_completion_target_path(*shell, &base_name)?;
        let caskroom_completion = caskroom_completion_path(caskroom, &target)?;
        if let Some(parent) = caskroom_completion.parent() {
            file::create_dir_all(parent)?;
        }
        let output = generate_completion_output(&executable, &args, completion, *shell)?;
        mise_util::file::write(caskroom_completion, output)?;
    }
    Ok(())
}

fn link_completion(
    cask: &Cask,
    artifacts: &CaskArtifacts,
    caskroom: &Path,
    target: &Path,
) -> Result<()> {
    let caskroom_completion = caskroom_completion_path(caskroom, target)?;
    if !caskroom_completion.is_file() {
        bail!(
            "brew-cask: completion artifact '{}' was not staged",
            target.display()
        );
    }
    if let Some(parent) = target.parent() {
        create_dir_all_elevating(parent)?;
    }
    ensure_completion_target_replaceable(cask, artifacts, target)?;
    make_symlink_elevating(&caskroom_completion, target)?;
    Ok(())
}

fn ensure_completion_target_replaceable(
    cask: &Cask,
    artifacts: &CaskArtifacts,
    target: &Path,
) -> Result<()> {
    let Ok(metadata) = target.symlink_metadata() else {
        return Ok(());
    };
    if !metadata.file_type().is_symlink() {
        bail!(
            "brew-cask: completion target '{}' already exists and is not owned by cask '{}'",
            target.display(),
            cask.token
        );
    }
    let link_target = std::fs::read_link(target)?;
    let resolved = resolve_symlink_target(target, link_target);
    let token_dir = caskroom_token_dir(cask.manager, &cask.token);
    if path_starts_with_resolved_root(&resolved, &token_dir) {
        return Ok(());
    }
    for completion in &artifacts.completions {
        if completion.target_path()? != target {
            continue;
        }
        if let Some(source) = appdir_artifact_source_for(cask, &completion.source, &artifacts.apps)?
            && file::same_file(&resolved, &source)
        {
            return Ok(());
        }
    }
    bail!(
        "brew-cask: completion target '{}' already points to '{}' and is not owned by cask '{}'",
        target.display(),
        resolved.display(),
        cask.token
    )
}

fn find_completion_source(
    stage: &Path,
    caskroom: &Path,
    cask: &Cask,
    apps: &[AppArtifact],
    source: &str,
) -> Result<Option<PathBuf>> {
    for root in [caskroom, stage] {
        if let Some(source) = generated_caskroom_artifact(root, cask, source)
            && source.is_file()
        {
            return Ok(Some(source));
        }
    }
    if let Some(source) = appdir_artifact_source_for(cask, source, apps)? {
        return Ok(Some(source));
    }
    Ok(absolute_prefixed_source(source)
        .filter(|source| source.is_file())
        .or_else(|| find_file_artifact(caskroom, source))
        .or_else(|| find_file_artifact(stage, source)))
}

fn find_generated_completion_executable(
    stage: &Path,
    caskroom: &Path,
    cask: &Cask,
    apps: &[AppArtifact],
    completion: &GeneratedCompletionArtifact,
) -> Result<PathBuf> {
    let executable = &completion.executable;
    if let Some(source) = generated_caskroom_artifact(caskroom, cask, executable)
        && source.is_file()
    {
        return Ok(source);
    }
    if let Some(source) = generated_caskroom_artifact(stage, cask, executable)
        && source.is_file()
    {
        return Ok(source);
    }
    if let Some(source) = appdir_artifact_source_for(cask, executable, apps)? {
        return Ok(source);
    }
    if let Some(source) = absolute_prefixed_source(executable) {
        if let Ok(relative) = source.strip_prefix(prefix::prefix()) {
            let caskroom_source = caskroom.join(relative);
            if caskroom_source.is_file() {
                return Ok(caskroom_source);
            }
        }
        if source.is_file() {
            return Ok(source);
        }
    }
    if let Some(source) = find_generated_completion_file(caskroom, executable)? {
        return Ok(source);
    }
    if let Some(source) = find_generated_completion_file(stage, executable)? {
        return Ok(source);
    }
    Err(err!(
        "brew-cask: completion executable '{}' was not found",
        executable
    ))
}

#[cfg(test)]
fn appdir_artifact_source(source: &str, apps: &[AppArtifact]) -> Result<Option<PathBuf>> {
    appdir_artifact_source_in(
        source,
        apps,
        |app| app_target_path(app.target_name()?),
        Path::is_file,
    )
}

fn appdir_artifact_source_for(
    cask: &Cask,
    source: &str,
    apps: &[AppArtifact],
) -> Result<Option<PathBuf>> {
    appdir_artifact_source_in(
        source,
        apps,
        |app| cask_app_target_path(cask, app.target_name()?),
        Path::is_file,
    )
}

fn appdir_artifact_source_in(
    source: &str,
    apps: &[AppArtifact],
    app_target: impl Fn(&AppArtifact) -> Result<PathBuf>,
    accepts: impl Fn(&Path) -> bool,
) -> Result<Option<PathBuf>> {
    let Some(relative) = source.strip_prefix("$APPDIR/") else {
        return Ok(None);
    };
    let relative = Path::new(relative);
    reject_appdir_escape(relative, "APPDIR artifact", source)?;
    let Some(Component::Normal(bundle)) = relative.components().next() else {
        return Ok(None);
    };
    let suffix = relative.components().skip(1).collect::<PathBuf>();
    let mut matches = Vec::new();
    for app in apps {
        let target = app_target(app)?;
        let bundle = Path::new(bundle);
        if !path_ends_with_ignore_ascii_case(Path::new(&app.source), bundle)
            && !path_ends_with_ignore_ascii_case(&target, bundle)
        {
            continue;
        }
        let path = target.join(&suffix);
        if accepts(&path) {
            matches.push(path);
        }
    }
    matches.sort();
    matches.dedup();
    single_match(&matches, "APPDIR artifact", source)
}

/// `kind` and `name` build the ambiguity error, e.g. "brew-cask: APPDIR
/// artifact 'x' is ambiguous: a, b".
fn single_match(matches: &[PathBuf], kind: &str, name: &str) -> Result<Option<PathBuf>> {
    match matches {
        [] => Ok(None),
        [path] => Ok(Some(path.clone())),
        _ => bail!(
            "brew-cask: {kind} '{name}' is ambiguous: {}",
            matches
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn find_generated_completion_file(root: &Path, executable: &str) -> Result<Option<PathBuf>> {
    let executable_path = Path::new(executable);
    let direct = root.join(executable_path);
    if direct.is_file() {
        return Ok(Some(direct));
    }
    let matches = find_file_artifacts(root, executable_path);
    single_match(&matches, "completion executable", executable)
}

fn find_file_artifacts(root: &Path, name: &Path) -> Vec<PathBuf> {
    let mut matches = WalkDir::new(root)
        .into_iter()
        .filter_entry(|entry| entry.file_name() != "__MACOSX")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.into_path())
        .filter(|path| {
            path.strip_prefix(root)
                .is_ok_and(|relative| relative.ends_with(name))
                && path.is_file()
        })
        .collect::<Vec<_>>();
    matches.sort();
    matches.dedup();
    matches
}

/// Expands `$HOMEBREW_PREFIX` in the arguments of a completion command. The
/// command may be a wrapper such as `/usr/bin/env`, which names the real
/// executable in its arguments; a path into the cask's own Caskroom version
/// directory is redirected to `caskroom`, where it is staged until installed.
fn expand_generated_completion_args(caskroom: &Path, cask: &Cask, args: &[String]) -> Vec<String> {
    args.iter()
        .map(|arg| {
            if !arg.contains("$HOMEBREW_PREFIX") {
                return arg.clone();
            }
            generated_caskroom_artifact(caskroom, cask, arg)
                .unwrap_or_else(|| {
                    PathBuf::from(
                        arg.replace("$HOMEBREW_PREFIX", &prefix::prefix().to_string_lossy()),
                    )
                })
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

fn generate_completion_output(
    executable: &Path,
    args: &[String],
    completion: &GeneratedCompletionArtifact,
    shell: CompletionShell,
) -> Result<String> {
    let mut command = std::process::Command::new(executable);
    command.args(args);
    command.env("SHELL", shell.name());
    let (shell_args, shell_env) = completion_shell_parameter(
        completion.shell_parameter_format.as_deref(),
        shell,
        executable,
    );
    command.args(shell_args);
    for (key, value) in shell_env {
        command.env(key, value);
    }
    let output = command.output().wrap_err_with(|| {
        format!(
            "failed to generate {} completions from {}",
            shell.name(),
            executable.display()
        )
    })?;
    if !output.status.success() {
        bail!(
            "brew-cask: failed to generate {} completions from {}: {}",
            shell.name(),
            executable.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn completion_shell_parameter(
    format: Option<&str>,
    shell: CompletionShell,
    executable: &Path,
) -> (Vec<String>, Vec<(String, String)>) {
    let shell_parameter = shell.parameter_name().to_string();
    match format {
        None => (vec![shell_parameter], Vec::new()),
        Some("arg") => (vec![format!("--shell={shell_parameter}")], Vec::new()),
        Some("clap") => (Vec::new(), vec![("COMPLETE".to_string(), shell_parameter)]),
        Some("click") => {
            let program = executable
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_uppercase()
                .replace('-', "_");
            (
                Vec::new(),
                vec![(
                    format!("_{program}_COMPLETE"),
                    format!("{shell_parameter}_source"),
                )],
            )
        }
        Some("cobra") => (vec!["completion".to_string(), shell_parameter], Vec::new()),
        Some("flag") => (vec![format!("--{shell_parameter}")], Vec::new()),
        Some("none") => (Vec::new(), Vec::new()),
        Some("typer") => (
            vec!["--show-completion".to_string(), shell_parameter],
            vec![(
                "_TYPER_COMPLETE_TEST_DISABLE_SHELL_DETECTION".to_string(),
                "1".to_string(),
            )],
        ),
        Some(format) => (vec![format!("{format}{shell_parameter}")], Vec::new()),
    }
}

fn absolute_prefixed_source(source: &str) -> Option<PathBuf> {
    let prefix = prefix::prefix();
    let source = source.replace("$HOMEBREW_PREFIX", &prefix.to_string_lossy());
    let source = PathBuf::from(source);
    source.is_absolute().then_some(source)
}

fn completion_target_path(shell: CompletionShell, target_name: &str) -> Result<PathBuf> {
    let prefix = prefix::prefix();
    let prefix_str = prefix.to_string_lossy();
    let target_name = target_name.replace("$HOMEBREW_PREFIX", prefix_str.as_ref());
    let path = PathBuf::from(&target_name);
    let target = if path.is_absolute() {
        path
    } else if target_name.contains('/') {
        prefix.join(path)
    } else {
        default_completion_dir(shell).join(completion_filename(shell, &target_name)?)
    };
    if target
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        bail!(
            "brew-cask: completion target '{}' must not contain '..'",
            target.display()
        );
    }
    if !target.starts_with(&prefix) {
        bail!(
            "brew-cask: completion target '{}' must be under {}",
            target.display(),
            prefix.display()
        );
    }
    Ok(target)
}

fn generated_completion_target_path(shell: CompletionShell, base_name: &str) -> Result<PathBuf> {
    match shell {
        CompletionShell::Pwsh => {
            let name = format!("_{}.ps1", base_name);
            completion_target_path(shell, &name)
        }
        _ => completion_target_path(shell, base_name),
    }
}

fn default_completion_dir(shell: CompletionShell) -> PathBuf {
    let prefix = prefix::prefix();
    match shell {
        CompletionShell::Bash => prefix.join("etc/bash_completion.d"),
        CompletionShell::Fish => prefix.join("share/fish/vendor_completions.d"),
        CompletionShell::Zsh => prefix.join("share/zsh/site-functions"),
        CompletionShell::Pwsh => prefix.join("share/pwsh/completions"),
    }
}

fn completion_filename(shell: CompletionShell, target_name: &str) -> Result<String> {
    let filename = file_name_str(Path::new(target_name), "completion target")?;
    let stem = Path::new(filename)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(filename);
    let normalized = match shell {
        CompletionShell::Bash => stem.to_string(),
        CompletionShell::Fish => {
            if filename.ends_with(".fish") {
                filename.to_string()
            } else {
                format!("{stem}.fish")
            }
        }
        CompletionShell::Zsh => {
            if filename.starts_with('_') {
                filename.to_string()
            } else {
                format!("_{stem}")
            }
        }
        CompletionShell::Pwsh => {
            if filename.ends_with(".ps1") {
                filename.to_string()
            } else {
                format!("{stem}.ps1")
            }
        }
    };
    if normalized.is_empty() {
        bail!("brew-cask: invalid completion target '{target_name}'");
    }
    Ok(normalized)
}

fn caskroom_completion_path(caskroom: &Path, target: &Path) -> Result<PathBuf> {
    let prefix = prefix::prefix();
    let relative = target.strip_prefix(&prefix).map_err(|_| {
        err!(
            "brew-cask: completion target '{}' must be under {}",
            target.display(),
            prefix.display()
        )
    })?;
    if relative.components().next().is_none() {
        bail!(
            "brew-cask: invalid completion target '{}'",
            target.display()
        );
    }
    Ok(caskroom.join(relative))
}

fn previous_completion_targets(cask: &Cask) -> Result<Vec<PathBuf>> {
    Ok(previous_receipt(cask)?
        .map(|receipt| receipt.completions)
        .unwrap_or_default())
}

fn remove_obsolete_completions(
    cask: &Cask,
    previous_targets: &[PathBuf],
    current_targets: &[PathBuf],
) -> Result<()> {
    let token_dir = caskroom_token_dir(cask.manager, &cask.token);
    let prefix = prefix::prefix();
    for target in previous_targets {
        if current_targets.contains(target) || !target.starts_with(&prefix) {
            continue;
        }
        let Ok(metadata) = target.symlink_metadata() else {
            continue;
        };
        if !metadata.file_type().is_symlink() {
            continue;
        }
        let Ok(link_target) = std::fs::read_link(target) else {
            continue;
        };
        let resolved = resolve_symlink_target(target, link_target);
        if path_starts_with_resolved_root(&resolved, &token_dir) {
            file::remove_file(target)?;
        }
    }
    Ok(())
}

/// Copy the extracted payload into the temporary caskroom, so a binary that
/// resolves its own tree from `$0` still finds that tree once staging tears the
/// stage down. Homebrew keeps the whole payload in the versioned caskroom and
/// links only the declared artifacts out of it; a cask that ships a package
/// layout — a launcher beside the helpers, resources, and manifest it execs —
/// is only installable because of that.
///
/// Entries an artifact phase already placed are left alone, and app bundles are
/// skipped entirely: `install_app` owns those, and an auto-updating cask
/// deliberately keeps no caskroom copy of its app. Entries resolving outside the
/// stage are skipped too — a preflight that installs under the prefix and leaves
/// a link behind is already durable, and `stage_binary` links into it.
fn durabilize_stage_payload(stage: &Path, caskroom: &Path, apps: &[AppArtifact]) -> Result<()> {
    let app_sources: Vec<PathBuf> = apps
        .iter()
        .filter_map(|app| find_app(stage, &app.source))
        .map(|source| file::desymlink_path(&source))
        .collect();
    // Directories are copied entry by entry so every link below them is
    // rebased from its own installed location. Their permissions are applied
    // last, so a read-only source directory can still be filled.
    let mut directory_permissions = vec![];
    let mut directories = vec![stage.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let source = entry.path();
            if !path_starts_with_resolved_root(&source, stage) {
                continue;
            }
            let resolved = file::desymlink_path(&source);
            if app_sources.contains(&resolved) {
                continue;
            }
            let Some(relative) = staged_relative_path(stage, &source) else {
                continue;
            };
            let target = caskroom.join(&relative);
            if let Ok(metadata) = target.symlink_metadata() {
                // Generic artifacts can create a shared parent directory. Fill
                // its missing entries without replacing installed files or links.
                // `source` resolves inside the stage, so following a directory
                // link here cannot leave it.
                if metadata.is_dir() && source.is_dir() {
                    directories.push(source);
                }
                continue;
            }
            if !path_starts_with_resolved_root(&target, caskroom) {
                bail!(
                    "brew-cask: refusing to stage cask payload through a path outside the caskroom: {}",
                    target.display()
                );
            }
            if let Some(parent) = target.parent() {
                file::create_dir_all(parent)?;
            }
            let is_link = entry.file_type()?.is_symlink();
            if is_link
                && !app_sources.iter().any(|app| resolved.starts_with(app))
                && let Some(resolved_relative) = staged_relative_path(stage, &resolved)
            {
                // Keep a link between payload entries a link, so a binary sees
                // postflight edits to the file it points at. A relative link
                // is kept when it reaches the same payload path from the
                // caskroom; one that does not, such as a link reached through
                // a followed directory link, or an absolute one, points at
                // its resolved entry in the caskroom instead, relative to its
                // own directory so the caskroom rename at activation leaves it
                // valid. A link into a skipped app bundle is copied, since
                // nothing would be left for it to point at.
                let link = std::fs::read_link(&source)?;
                let reached_from = |directory: &Path, root: &Path| {
                    lexically_normalized_path(&file::desymlink_path(directory).join(&link))
                        .strip_prefix(file::desymlink_path(root))
                        .ok()
                        .map(Path::to_path_buf)
                };
                let keeps_its_meaning = link.is_relative()
                    && source
                        .parent()
                        .zip(target.parent())
                        .is_some_and(|(from, to)| {
                            let staged = reached_from(from, stage);
                            staged.is_some() && staged == reached_from(to, caskroom)
                        });
                let link = if keeps_its_meaning {
                    link
                } else {
                    let installed = caskroom.join(resolved_relative);
                    target
                        .parent()
                        .and_then(|parent| relative_path_between(parent, &installed))
                        .unwrap_or(installed)
                };
                file::make_symlink(&link, &target)?;
            } else if source.is_dir() && !is_link {
                file::create_dir_all(&target)?;
                directory_permissions.push((target, entry.metadata()?.permissions()));
                directories.push(source);
            } else if source.is_dir() {
                file::copy_dir_all_preserve_symlinks(&source, &target)?;
            } else {
                file::copy(&source, &target)?;
            }
        }
    }
    for (directory, permissions) in directory_permissions.into_iter().rev() {
        std::fs::set_permissions(directory, permissions)?;
    }
    Ok(())
}

/// Whether a binary artifact takes its source from the extracted payload, and so
/// needs that payload to outlive the stage.
fn payload_backed_binary(stage: &Path, binary: &BinaryArtifact) -> bool {
    !binary.source.contains("$APPDIR")
        && find_file_artifact(stage, &binary.source)
            .is_some_and(|source| path_starts_with_resolved_root(&source, stage))
}

/// The durable payload copy for a binary whose source is stage content, if the
/// payload carries one. `find_binary_source` searches the caskroom before the
/// stage, so this reads the artifact's own source rather than that answer: the
/// point is to know the path *within the payload*, which the binary's target
/// name does not have to match.
fn payload_binary_path(stage: &Path, caskroom: &Path, binary: &BinaryArtifact) -> Option<PathBuf> {
    let source = find_file_artifact(stage, &binary.source)?;
    if !path_starts_with_resolved_root(&source, stage) {
        return None;
    }
    let payload = caskroom.join(staged_relative_path(stage, &source)?);
    (payload.is_file() && path_starts_with_resolved_root(&payload, caskroom)).then_some(payload)
}

fn stage_binary(
    stage: &Path,
    caskroom: &Path,
    cask: &Cask,
    apps: &[AppArtifact],
    binary: &BinaryArtifact,
) -> Result<()> {
    let appdir = cask_appdir_for(cask, apps)?;
    let caskroom_binary = caskroom_binary_path_for(caskroom, cask, &appdir, binary)?;
    // The payload is durable in the caskroom by now, so link into the tree the
    // binary shipped in rather than lifting it out of the siblings it resolves.
    // A payload whose own layout already puts the binary at the target path
    // needs nothing further, and must not be removed to be re-copied onto
    // itself.
    if let Some(payload) = payload_binary_path(stage, caskroom, binary) {
        // A cask can declare a binary the payload does not ship executable, so
        // the bit is set on the payload copy itself: it is what the target
        // resolves to, whether the link points at it or the layout already put
        // it at the target path.
        file::make_executable(&payload)?;
        if payload == caskroom_binary {
            return Ok(());
        }
        file::remove_all(&caskroom_binary)?;
        if let Some(parent) = caskroom_binary.parent() {
            file::create_dir_all(parent)?;
        }
        file::make_symlink(&payload, &caskroom_binary)?;
        return Ok(());
    }
    file::remove_all(&caskroom_binary)?;
    if let Some(parent) = caskroom_binary.parent() {
        file::create_dir_all(parent)?;
    }
    if binary.source.contains("$APPDIR") {
        // $APPDIR is the Applications directory where install_app placed the bundle.
        // Symlink into the installed app so the CLI wrapper can trace back to find the app.
        let app_binary = appdir_artifact_source_in(
            &binary.source,
            apps,
            |app| cask_app_target_path(cask, app.target_name()?),
            |path| path.is_file() || path.is_dir(),
        )?
        .ok_or_else(|| {
            err!(
                "brew-cask: binary artifact '{}' was not found",
                binary.source
            )
        })?;
        file::make_symlink(&app_binary, &caskroom_binary)?;
    } else {
        let source = find_binary_source(stage, caskroom, cask, binary)?;
        // Ephemeral stage content has to be copied into the caskroom before the
        // stage is torn down; a durable location is linked instead, so a CLI
        // that derives its own root from the resolved path of `$0` still finds
        // its tree. Resolve both sides: gcloud-cli's preflight leaves
        // `staged_path/google-cloud-sdk` as a link to the SDK it installed under
        // the prefix, and a lexical comparison would read that as stage content
        // and copy the launcher out of the tree it needs.
        if path_starts_with_resolved_root(&source, stage)
            || path_starts_with_resolved_root(&source, caskroom)
        {
            file::copy(&source, &caskroom_binary)?;
            file::make_executable(&caskroom_binary)?;
        } else {
            file::make_symlink(
                &durable_binary_link_target(&source, stage, caskroom),
                &caskroom_binary,
            )?;
        }
    }
    Ok(())
}

fn stage_command_wrapper(
    caskroom: &Path,
    appdir: &Path,
    cask: &Cask,
    wrapper: &CommandWrapperArtifact,
) -> Result<()> {
    let target = wrapper.caskroom_path(caskroom);
    file::remove_all(&target)?;
    if let Some(parent) = target.parent() {
        file::create_dir_all(parent)?;
    }
    let content = match (&wrapper.content, &wrapper.executable) {
        (Some(content), None) => expand_command_wrapper_content(content, appdir),
        (None, Some(executable)) => {
            let executable = expand_command_wrapper_value(executable, appdir, cask);
            let args = wrapper
                .args
                .iter()
                .map(|arg| expand_command_wrapper_value(arg, appdir, cask))
                .map(|arg| shell_escape::unix::escape(Cow::Owned(arg)).into_owned())
                .collect::<Vec<_>>();
            let env = wrapper
                .env
                .iter()
                .map(|(key, value)| {
                    let value = expand_command_wrapper_value(value, appdir, cask);
                    Ok(format!(
                        "{key}={}",
                        shell_escape::unix::escape(Cow::Owned(value))
                    ))
                })
                .collect::<Result<Vec<_>>>()?;
            let mut command = Vec::new();
            command.extend(env);
            command.push("exec".to_string());
            command.push(shell_escape::unix::escape(Cow::Owned(executable)).into_owned());
            command.extend(args);
            command.push("\"$@\"".to_string());
            format!("#!/bin/bash\n{}\n", command.join(" "))
        }
        _ => bail!(
            "brew-cask: command_wrapper '{}' must set exactly one of content or executable",
            wrapper.name
        ),
    };
    file::write(&target, content)?;
    file::make_executable(&target)?;
    Ok(())
}

fn expand_command_wrapper_content(value: &str, appdir: &Path) -> String {
    value
        .replace("$HOMEBREW_PREFIX", &prefix::prefix().to_string_lossy())
        .replace("$APPDIR", &appdir.to_string_lossy())
}

fn expand_command_wrapper_value(value: &str, appdir: &Path, cask: &Cask) -> String {
    let staged_path = caskroom_version_dir(cask.manager, &cask.token, &cask.version);
    expand_cask_template(value, &staged_path, appdir, Some(&cask.version))
}

fn staged_command_wrapper_executable(
    root: &Path,
    appdir: &Path,
    cask: &Cask,
    wrapper: &CommandWrapperArtifact,
) -> Option<PathBuf> {
    let executable = expand_command_wrapper_value(wrapper.executable.as_deref()?, appdir, cask);
    generated_caskroom_artifact(root, cask, &executable)
}

fn command_wrapper_needs_repair(cask: &Cask, artifacts: &CaskArtifacts) -> Result<bool> {
    // Repair reruns the whole install. Only do this automatically for
    // wrapper-only casks. Informational and uninstall stanzas do not run
    // during installation.
    if artifacts.command_wrappers.is_empty()
        || cask.artifacts.iter().any(|artifact| {
            !matches!(
                artifact_type(artifact).as_str(),
                "command_wrapper"
                    | "caveats"
                    | "uninstall"
                    | "uninstall_preflight"
                    | "uninstall_preflight_steps"
                    | "uninstall_postflight"
                    | "uninstall_postflight_steps"
                    | "zap"
            )
        })
    {
        return Ok(false);
    }
    let appdir = cask_appdir_for(cask, &artifacts.apps)?;
    let caskroom = caskroom_version_dir(cask.manager, &cask.token, &cask.version);
    Ok(artifacts.command_wrappers.iter().any(|wrapper| {
        staged_command_wrapper_executable(&caskroom, &appdir, cask, wrapper)
            .is_some_and(|path| !path.is_file())
    }))
}

fn find_binary_source(
    stage: &Path,
    caskroom: &Path,
    cask: &Cask,
    binary: &BinaryArtifact,
) -> Result<PathBuf> {
    // Homebrew API often records preflight/postflight wrappers as
    // `$HOMEBREW_PREFIX/Caskroom/<token>/<version>/<name>`. Map that final
    // path onto:
    //   1) temp caskroom (postflight runs with staged_path = temp caskroom)
    //   2) extract stage (preflight runs with staged_path = extract stage; e.g. VLC)
    for root in [caskroom, stage] {
        if let Some(source) = generated_caskroom_artifact(root, cask, &binary.source)
            && source.is_file()
        {
            return Ok(source);
        }
    }
    if let Some(source) = absolute_prefixed_source(&binary.source)
        && source.is_file()
    {
        return Ok(source);
    }
    find_file_artifact(caskroom, &binary.source)
        .or_else(|| find_file_artifact(stage, &binary.source))
        .ok_or_else(|| {
            err!(
                "brew-cask: binary artifact '{}' was not found",
                binary.source
            )
        })
}

/// Where to point a caskroom binary link whose source is not stage content.
///
/// A source handed to us under the stage or the temporary caskroom, yet
/// resolving outside it, has to be linked at its real location: a link at the
/// literal path dangles as soon as staging tears that directory down. This is
/// reachable both from the walk, which returns a symlink entry it matched by
/// name, and from `generated_caskroom_artifact`, which maps a hook-generated
/// path onto either root.
///
/// Sources that already sit outside both roots — the absolute paths a pkg
/// installer creates, for instance — are linked verbatim, so the recorded
/// target stays the path the cask metadata named.
fn durable_binary_link_target(source: &Path, stage: &Path, caskroom: &Path) -> PathBuf {
    if source.starts_with(stage) || source.starts_with(caskroom) {
        file::desymlink_path(source)
    } else {
        source.to_path_buf()
    }
}

fn generated_caskroom_artifact(root: &Path, cask: &Cask, source: &str) -> Option<PathBuf> {
    let prefix = prefix::prefix();
    let source = source.replace("$HOMEBREW_PREFIX", &prefix.to_string_lossy());
    let source = PathBuf::from(source);
    let final_caskroom = caskroom_version_dir(cask.manager, &cask.token, &cask.version);
    let relative = source.strip_prefix(final_caskroom).ok()?;
    if relative
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return None;
    }
    Some(root.join(relative))
}

/// Rejects an empty relative path and any component that could climb out of
/// `$APPDIR` (`..`, a root, a prefix).
fn reject_appdir_escape(relative: &Path, kind: &str, name: &str) -> Result<()> {
    if relative.components().next().is_none()
        || relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        bail!("brew-cask: {kind} '{name}' must stay below Applications");
    }
    Ok(())
}

fn resolve_symlink_target(link: &Path, target: PathBuf) -> PathBuf {
    if target.is_absolute() {
        target
    } else {
        link.parent()
            .map(|parent| parent.join(&target))
            .unwrap_or(target)
    }
}

fn durable_internal_symlink_source(stage: &Path, source: &Path, link: &Path) -> Option<PathBuf> {
    if !source.is_absolute()
        || staged_relative_path(stage, source).is_none()
        || staged_relative_path(stage, link).is_none()
    {
        return None;
    }
    relative_path_between(link.parent()?, source)
}

fn relative_path_between(from: &Path, to: &Path) -> Option<PathBuf> {
    let from = lexically_normalized_path(from);
    let to = lexically_normalized_path(to);
    let from_components = from.components().collect::<Vec<_>>();
    let to_components = to.components().collect::<Vec<_>>();
    let common = from_components
        .iter()
        .zip(&to_components)
        .take_while(|(from, to)| from == to)
        .count();
    let mut relative = PathBuf::new();
    for component in &from_components[common..] {
        match component {
            Component::Normal(_) => relative.push(".."),
            Component::CurDir => {}
            _ => return None,
        }
    }
    for component in &to_components[common..] {
        match component {
            Component::Normal(_) | Component::CurDir => relative.push(component.as_os_str()),
            _ => return None,
        }
    }
    Some(if relative.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        relative
    })
}

fn lexically_normalized_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component);
                }
            }
            _ => normalized.push(component),
        }
    }
    normalized
}

fn staged_relative_path(stage: &Path, path: &Path) -> Option<PathBuf> {
    let stage = lexically_normalized_path(stage);
    let path = lexically_normalized_path(path);
    path.strip_prefix(&stage)
        .or_else(|_| path.strip_prefix(file::desymlink_path(&stage)))
        .ok()
        .map(Path::to_path_buf)
}

fn path_starts_with_resolved_root(path: &Path, root: &Path) -> bool {
    path_with_resolved_existing_ancestor(path).starts_with(file::desymlink_path(root))
}

fn path_with_resolved_existing_ancestor(path: &Path) -> PathBuf {
    let mut base = path;
    let mut suffix = PathBuf::new();
    loop {
        if base.symlink_metadata().is_ok() {
            return file::desymlink_path(base).join(suffix);
        }
        let Some(name) = base.file_name() else {
            return path.to_path_buf();
        };
        suffix = Path::new(name).join(suffix);
        let Some(parent) = base.parent() else {
            return path.to_path_buf();
        };
        base = parent;
    }
}

#[cfg(test)]
fn cask_appdir(apps: &[AppArtifact]) -> Result<PathBuf> {
    let prefix_app_dir = prefix::prefix().join("Applications");
    for app in apps {
        if app_target_path(app.target_name()?)?.starts_with(&prefix_app_dir) {
            return Ok(prefix_app_dir);
        }
    }
    target_app_dir()
}

fn cask_appdir_for(cask: &Cask, apps: &[AppArtifact]) -> Result<PathBuf> {
    let prefix_app_dir = prefix::prefix().join("Applications");
    for app in apps {
        if cask_app_target_path(cask, app.target_name()?)?.starts_with(&prefix_app_dir) {
            return Ok(prefix_app_dir);
        }
    }
    cask_target_app_dir(cask)
}

#[cfg(test)]
fn link_binary(caskroom: &Path, appdir: &Path, binary: &BinaryArtifact) -> Result<()> {
    let caskroom_binary = caskroom_binary_path(caskroom, appdir, binary)?;
    if !caskroom_binary.is_file() && !caskroom_binary.is_dir() {
        if caskroom_binary
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.file_type().is_symlink())
        {
            let target = std::fs::read_link(&caskroom_binary)?;
            bail!(
                "brew-cask: binary artifact '{}' was staged but symlink target '{}' does not exist",
                binary.source,
                target.display()
            );
        }
        bail!(
            "brew-cask: binary artifact '{}' was not staged",
            binary.source
        );
    }
    let target = binary.target_path(appdir)?;
    if let Some(parent) = target.parent() {
        create_dir_all_elevating(parent)?;
    }
    make_symlink_elevating(&caskroom_binary, &target)?;
    Ok(())
}

fn link_binary_for(
    caskroom: &Path,
    cask: &Cask,
    appdir: &Path,
    binary: &BinaryArtifact,
) -> Result<()> {
    let caskroom_binary = caskroom_binary_path_for(caskroom, cask, appdir, binary)?;
    if !caskroom_binary.is_file() && !caskroom_binary.is_dir() {
        if caskroom_binary
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.file_type().is_symlink())
        {
            let target = std::fs::read_link(&caskroom_binary)?;
            bail!(
                "brew-cask: binary artifact '{}' was staged but symlink target '{}' does not exist",
                binary.source,
                target.display()
            );
        }
        bail!(
            "brew-cask: binary artifact '{}' was not staged",
            binary.source
        );
    }
    let target = binary.target_path_for(cask, appdir)?;
    if let Some(parent) = target.parent() {
        create_dir_all_elevating(parent)?;
    }
    make_symlink_elevating(&caskroom_binary, &target)?;
    Ok(())
}

#[cfg(test)]
fn link_command_wrapper(caskroom: &Path, wrapper: &CommandWrapperArtifact) -> Result<()> {
    let source = wrapper.caskroom_path(caskroom);
    if !source.is_file() {
        bail!(
            "brew-cask: command wrapper '{}' was not staged",
            wrapper.name
        );
    }
    let target = wrapper.target_path()?;
    if let Some(parent) = target.parent() {
        create_dir_all_elevating(parent)?;
    }
    make_symlink_elevating(&source, &target)?;
    Ok(())
}

fn link_command_wrapper_for(
    caskroom: &Path,
    cask: &Cask,
    wrapper: &CommandWrapperArtifact,
) -> Result<()> {
    let source = wrapper.caskroom_path(caskroom);
    if !source.is_file() {
        bail!(
            "brew-cask: command wrapper '{}' was not staged",
            wrapper.name
        );
    }
    let target = wrapper.target_path_for(cask)?;
    if let Some(parent) = target.parent() {
        create_dir_all_elevating(parent)?;
    }
    make_symlink_elevating(&source, &target)?;
    Ok(())
}

#[cfg(test)]
fn caskroom_binary_path(
    caskroom: &Path,
    appdir: &Path,
    binary: &BinaryArtifact,
) -> Result<PathBuf> {
    let target = binary.target_path(appdir)?;
    let roots = if is_appdir_binary_target(&binary.target_name()?) {
        let mut roots = allowed_appdir_roots()?;
        roots.extend(allowed_binary_target_roots());
        roots
    } else {
        allowed_binary_target_roots()
    };
    let relative = roots
        .iter()
        .find_map(|root| target.strip_prefix(root).ok())
        .ok_or_else(|| {
            err!(
                "brew-cask: binary target '{}' must be under {}",
                target.display(),
                allowed_binary_target_roots_display(&roots)
            )
        })?;
    if relative.components().next().is_none() {
        bail!(
            "brew-cask: invalid binary target '{}'",
            binary.target_name()?
        );
    }
    Ok(caskroom.join(relative))
}

fn caskroom_binary_path_for(
    caskroom: &Path,
    cask: &Cask,
    appdir: &Path,
    binary: &BinaryArtifact,
) -> Result<PathBuf> {
    let target = binary.target_path_for(cask, appdir)?;
    let roots = if is_appdir_binary_target(&binary.target_name()?) {
        let mut roots = allowed_appdir_roots_for(cask)?;
        roots.extend(allowed_binary_target_roots());
        roots
    } else {
        allowed_binary_target_roots()
    };
    let relative = roots
        .iter()
        .find_map(|root| target.strip_prefix(root).ok())
        .ok_or_else(|| {
            err!(
                "brew-cask: binary target '{}' must be under {}",
                target.display(),
                allowed_binary_target_roots_display(&roots)
            )
        })?;
    if relative.components().next().is_none() {
        bail!(
            "brew-cask: invalid binary target '{}'",
            binary.target_name()?
        );
    }
    Ok(caskroom.join(relative))
}

#[cfg(test)]
mod tests;
