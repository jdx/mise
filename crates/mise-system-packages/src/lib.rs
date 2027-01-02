//! Host package managers (apk, apt, aur, brew, brew-cask, choco, flatpak, flatpak-user, macos-app, macports, mas, scoop, snap, windows-capability, winget, zypper) for the `[bootstrap.packages]` config section.
//!
//! These are host-owned, unversioned packages — deliberately separate from
//! the `Backend` system, which manages per-project, version-pinned dev tools.

#[macro_use]
mod macros;

use std::sync::Arc;

use async_trait::async_trait;

use crate::options::ManagerPackageOptions;
use crate::updates::PackageUpdate;
use jdx_err::Result;

pub mod apk;
pub mod apt;
pub mod apt_prune;
pub mod apt_sources;
pub(crate) mod aur;
#[cfg(unix)]
pub mod brew;
pub(crate) mod choco;
pub mod dnf;
pub mod dnf_prune;
pub mod dnf_repos;
pub(crate) mod flatpak;
pub mod host;
pub mod macports;
pub mod mas;
pub mod nix;
pub mod options;
pub(crate) mod pacman;
pub mod pacman_prune;
pub(crate) mod scoop;
pub mod snap;
pub mod updates;
pub mod windows_capability;
pub mod winget;
pub(crate) mod zypper;

/// A single package entry from `[bootstrap.packages]` — the part after the
/// `manager:` prefix of a `"manager:package" = "version"` config entry.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PackageRequest {
    /// package name as written in the spec (apt: may carry an `:arch`
    /// qualifier like "gcc:arm64"; brew/brew-cask: full name incl. "@17")
    pub name: String,
    /// version pin from the config value (`"latest"` parses to None). Each
    /// manager renders this into its native pin syntax at install time
    /// (apt: `name=version`, dnf: `name-version`).
    pub version: Option<String>,
    /// manager-specific source URL. Currently used by brew tapped formulae
    /// and casks: `[bootstrap.brew.taps]` can attach a git URL to
    /// `owner/tap/name`.
    pub tap_url: Option<String>,
    /// Desired declarative state. Explicit CLI package requests are always
    /// present; table-form config entries may request removal.
    pub desired: PackageDesiredState,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum PackageDesiredState {
    #[default]
    Present,
    Absent,
}

impl std::fmt::Display for PackageRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.version {
            Some(v) => write!(f, "{}@{}", self.name, v),
            None => write!(f, "{}", self.name),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackageState {
    Installed {
        version: String,
    },
    /// Installed cask whose upstream definition declares `auto_updates`.
    /// The version is the cask receipt version, not necessarily the live app
    /// bundle version after it has updated itself.
    #[cfg(unix)]
    InstalledAutoUpdates {
        version: String,
    },
    Missing,
    /// installed, but a manager-owned record needs local repair
    NeedsRepair {
        installed: String,
    },
    /// installed, but not built with the options the config declares
    #[cfg(unix)]
    OptionsMismatch {
        installed: String,
    },
    /// installed, but the version pinned in config doesn't match
    VersionMismatch {
        installed: String,
    },
    /// The manager is available on this host, but this individual package is
    /// not supported on the current platform.
    #[cfg(unix)]
    Unavailable {
        reason: String,
        /// The package is for another platform, as in a config that macOS and
        /// Linux share. A run that installs the whole config skips it quietly;
        /// one that should work here but cannot be installed gets a warning.
        other_platform: bool,
    },
    /// The package's definition could not be fetched or evaluated, such as a
    /// cask whose tap is down. Its state is unknown, and this one entry must
    /// not hide the state of the others.
    Unresolved {
        reason: String,
    },
}

impl PackageState {
    pub fn is_installed(&self) -> bool {
        match self {
            Self::Installed { .. } => true,
            #[cfg(unix)]
            Self::InstalledAutoUpdates { .. } => true,
            _ => false,
        }
    }

    /// The version on this machine, whether or not it is the one the config
    /// asks for.
    pub fn installed_version(&self) -> Option<&str> {
        match self {
            Self::Installed { version } => Some(version),
            #[cfg(unix)]
            Self::InstalledAutoUpdates { version } => Some(version),
            Self::NeedsRepair { installed } | Self::VersionMismatch { installed } => {
                Some(installed)
            }
            #[cfg(unix)]
            Self::OptionsMismatch { installed } => Some(installed),
            _ => None,
        }
    }

    pub fn auto_updates(&self) -> bool {
        match self {
            #[cfg(unix)]
            Self::InstalledAutoUpdates { .. } => true,
            _ => false,
        }
    }

    #[cfg(unix)]
    pub(crate) fn unavailable(reason: impl Into<String>) -> Self {
        Self::Unavailable {
            reason: reason.into(),
            other_platform: true,
        }
    }

    /// A package for this platform that this machine is too old, too new or
    /// of the wrong kind for.
    #[cfg(unix)]
    pub(crate) fn incompatible(reason: impl Into<String>) -> Self {
        Self::Unavailable {
            reason: reason.into(),
            other_platform: false,
        }
    }

    /// Why a package meant for this platform cannot be installed on this
    /// machine.
    pub fn incompatible_reason(&self) -> Option<&str> {
        #[cfg(unix)]
        if let Self::Unavailable {
            reason,
            other_platform: false,
        } = self
        {
            return Some(reason);
        }
        None
    }

    pub fn is_unavailable(&self) -> bool {
        match self {
            #[cfg(unix)]
            Self::Unavailable { .. } => true,
            _ => false,
        }
    }

    pub fn is_unresolved(&self) -> bool {
        matches!(self, Self::Unresolved { .. })
    }

    pub fn unresolved_reason(&self) -> Option<&str> {
        if let Self::Unresolved { reason } = self {
            return Some(reason);
        }
        None
    }

    pub fn unavailable_reason(&self) -> Option<&str> {
        #[cfg(unix)]
        if let Self::Unavailable { reason, .. } = self {
            return Some(reason);
        }
        None
    }
}

/// Who maintains an installed package, as `status --json` reports it.
///
/// This is the decision `apply` and `upgrade` make for the package, not a
/// promise about every updater: an app that updates itself is still
/// [`Self::Mise`] here, and says so separately with `auto_updates`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageManagement {
    /// mise installs, upgrades and prunes it.
    Mise,
    /// Homebrew installed it, so mise counts it as installed and leaves it alone.
    Homebrew,
    /// The decision could not be determined, such as when Homebrew's records
    /// for the package could not be read.
    Unknown,
}

impl PackageManagement {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mise => "mise",
            Self::Homebrew => "homebrew",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone)]
pub struct PackageStatus {
    pub request: PackageRequest,
    pub state: PackageState,
    /// human-readable name for a package whose identifier is opaque, such as
    /// a Mac App Store ID
    pub display_name: Option<String>,
}

#[derive(Debug, Default)]
pub struct InstallOpts {
    /// print what would be done without doing it
    pub dry_run: bool,
    /// force a package manager metadata refresh before installing
    pub update: bool,
    /// ask before changes the package prompt does not cover, such as
    /// adding `[bootstrap.apt.sources]` or `[bootstrap.dnf.repos]`
    pub ask: bool,
}

// `?Send`: the brew manager's source-build path drives the toolset
// machinery (to provision ruby), which holds non-Send shell state across
// awaits. The driver awaits managers sequentially on one task, so the
// futures never cross threads.
#[async_trait(?Send)]
pub trait SystemPackageManager: Send + Sync {
    /// config key, e.g. "apt", "brew"
    fn name(&self) -> &str;

    /// whether this manager can run on this machine (OS + required binaries).
    /// Entries for unavailable managers are silently skipped so configs can be
    /// shared across platforms.
    fn is_available(&self) -> bool;

    /// human-readable reason `is_available()` is false, for `status`/`doctor`
    fn unavailable_reason(&self) -> String;

    /// Return why this manager cannot run, or `None` when it is available.
    ///
    /// The async form lets plugin managers resolve host binaries from mise's
    /// global toolset as well as the process PATH and shims. Built-in managers
    /// use the synchronous checks above by default.
    async fn unavailable_reason_async(&self) -> Option<String> {
        (!self.is_available()).then(|| self.unavailable_reason())
    }

    /// Query installed state. Must be side-effect free and never elevate.
    async fn installed(&self, pkgs: &[PackageRequest]) -> Result<Vec<PackageStatus>>;

    /// Bring the repositories this manager installs from to their declared
    /// state, before installed state is queried. Runs for dry runs too, which
    /// print what would change. apt declares them in `[bootstrap.apt.sources]`
    /// and dnf in `[bootstrap.dnf.repos]`.
    async fn apply_sources(
        &self,
        _manager_options: &ManagerPackageOptions,
        _opts: &InstallOpts,
    ) -> Result<()> {
        Ok(())
    }

    /// Prepare for a mutating package operation before querying installed state.
    ///
    /// This hook is never called for status or dry-run operations. Managers may
    /// use it for mutation prerequisites that their read-only query cannot
    /// perform, such as accepting repository agreements. With `opts.ask`, a
    /// manager asks before a change the package prompt does not cover.
    async fn prepare_mutation(&self, _pkgs: &[PackageRequest], _opts: &InstallOpts) -> Result<()> {
        Ok(())
    }

    /// Reconcile packages that are already installed with the manager's options,
    /// after installed state is queried and before anything is installed.
    ///
    /// Never called for status, upgrade or dry-run operations. brew-cask uses it to hand
    /// casks installed earlier to Homebrew when `homebrew_metadata` is set.
    async fn reconcile_installed(
        &self,
        _statuses: &[PackageStatus],
        _manager_options: &ManagerPackageOptions,
    ) -> Result<()> {
        Ok(())
    }

    /// Whether each name exists as an installable package, positionally.
    ///
    /// This is *availability*, not installed state — [`Self::installed`]
    /// cannot answer it (apt's asks dpkg, which only knows what is already on
    /// the box). Used to resolve a plugin's candidate package names, where the
    /// same capability is packaged under different names across distro
    /// releases. Must be side-effect free and never elevate.
    ///
    /// The default reports every name as available, which makes candidate
    /// resolution pick the first one — the behavior before candidate lists
    /// existed. Managers override it where the query is cheap.
    async fn available(&self, names: &[String]) -> Result<Vec<bool>> {
        Ok(vec![true; names.len()])
    }

    /// Install the given packages (already filtered to missing, mismatched, or repairable).
    async fn install(&self, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()>;

    /// Remove packages declared with `state = "absent"`.
    async fn remove(&self, _pkgs: &[PackageRequest], _opts: &InstallOpts) -> Result<()> {
        jdx_err::bail!(
            "{} does not support declarative package removal",
            self.name()
        )
    }

    fn supports_remove(&self) -> bool {
        false
    }

    /// Query installed state with manager-specific declarative options.
    ///
    /// `macos-app` resolves no metadata of its own, so its status query needs
    /// the inline declaration the same way its install does. Managers without
    /// additional package options use the ordinary query unchanged.
    async fn installed_with_options(
        &self,
        pkgs: &[PackageRequest],
        _manager_options: &ManagerPackageOptions,
    ) -> Result<Vec<PackageStatus>> {
        self.installed(pkgs).await
    }

    /// Who maintains an installed package, for managers where mise can leave a
    /// package it finds installed to another tool. `None` means the manager
    /// has no such distinction, or the package is not installed.
    async fn management(
        &self,
        _status: &PackageStatus,
        _manager_options: &ManagerPackageOptions,
    ) -> Option<PackageManagement> {
        None
    }

    /// Why an installed package stays at its version although the manager
    /// offers another one, when that version cannot run on this machine.
    /// `None` when nothing is held back for that.
    async fn held_back(
        &self,
        _status: &PackageStatus,
        _manager_options: &ManagerPackageOptions,
    ) -> Option<String> {
        None
    }

    /// Upgrade with manager-specific declarative options, for the same reason
    /// [`Self::installed_with_options`] exists.
    async fn upgrade_with_options(
        &self,
        pkgs: &[PackageRequest],
        opts: &InstallOpts,
        _manager_options: &ManagerPackageOptions,
    ) -> Result<()> {
        self.upgrade(pkgs, opts).await
    }

    /// Install with manager-specific declarative options. Managers without
    /// additional package options use the ordinary install path unchanged.
    async fn install_with_options(
        &self,
        pkgs: &[PackageRequest],
        opts: &InstallOpts,
        _manager_options: &ManagerPackageOptions,
    ) -> Result<()> {
        self.install(pkgs, opts).await
    }

    /// Whether the user said no to a prompt of the manager's own, so an upgrade
    /// that changed nothing is not reported as already up to date.
    fn upgrade_declined(&self) -> bool {
        false
    }

    /// Upgrade the given packages (already filtered to installed ones).
    /// Defaults to `install` — for brew that is exactly right (pouring a
    /// formula whose current version differs replaces the old keg), and apt/
    /// dnf/pacman override to refresh metadata first and use their native
    /// upgrade invocation.
    async fn upgrade(&self, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        self.install(pkgs, opts).await
    }

    /// Can `install` satisfy a version pin? pacman (Arch repos only carry
    /// the latest version) and brew (bottles only exist for a formula's
    /// current version) cannot — their pins are status-only, and the
    /// install command skips them with a warning instead of failing the
    /// rest of the batch.
    fn supports_version_pins(&self) -> bool {
        true
    }

    /// The version in an installed state, without what this manager adds to it
    /// for display.
    fn bare_version<'a>(&self, installed: &'a str) -> &'a str {
        installed
    }

    /// What this manager offers for `installed`, positionally. Every status is
    /// of a package that is on this machine and declared present.
    ///
    /// Must never elevate, install, or ask for a refresh of the package index
    /// that installs read: without an upgrade, that leads to partial upgrades
    /// on Arch. dnf renews its cache by itself once that expires. Versions are ordered by the manager's own rules. A package whose
    /// answer cannot be told is unknown, never current.
    async fn updates(
        &self,
        installed: &[PackageStatus],
        _manager_options: &ManagerPackageOptions,
    ) -> Result<Vec<PackageUpdate>> {
        let reason = if self.is_plugin() {
            "package plugins can't report updates yet".to_string()
        } else {
            format!("mise can't check {} for updates yet", self.name())
        };
        Ok(vec![PackageUpdate::unknown(reason); installed.len()])
    }

    /// Whether this manager is supplied by a package plugin.
    fn is_plugin(&self) -> bool {
        false
    }

    /// The package a `[bootstrap.packages]` name resolves to, when this
    /// manager accepts more than one spelling for a single package.
    ///
    /// `[bootstrap.packages]` keys on the literal spec, so `winget:Git.Git`
    /// and `winget:git.git` are two config entries even though WinGet matches
    /// both to one package. The default `None` compares names verbatim, which
    /// is right for dnf, pacman and apk: there two spellings really are two
    /// packages, and a config may legitimately declare both. apt compares
    /// names verbatim too, except that `name:<native arch>` is `name`. A manager
    /// that folds spellings returns the folded form, and
    /// [`check_name_conflicts`] rejects entries that fold together but
    /// disagree about the package.
    fn package_identity(&self, _name: &str) -> Option<String> {
        None
    }
}

/// Rejects two `[bootstrap.packages]` entries that name one package but
/// disagree about it.
///
/// A manager that folds spellings (see
/// [`SystemPackageManager::package_identity`]) receives one [`PackageRequest`]
/// per spelling, each carrying its own desired state and version pin. Neither
/// disagreement has a defined outcome, so both are rejected rather than
/// silently resolved:
///
/// * On state, the driver computes its removal and install sets from the same
///   pre-removal status snapshot and removes first. An absent declaration
///   therefore wins for a package that is installed and a present one wins for
///   a package that is missing — the result follows the machine rather than
///   the config.
/// * On version, both pins reach the manager in a single invocation, and which
///   pin survives is that manager's arbitrary ordering.
pub fn check_name_conflicts(
    manager: &dyn SystemPackageManager,
    pkgs: &[PackageRequest],
) -> Result<()> {
    let mgr = manager.name();
    let identities = pkgs
        .iter()
        .map(|pkg| manager.package_identity(&pkg.name))
        .collect::<Vec<_>>();
    for (index, pkg) in pkgs.iter().enumerate() {
        let Some(identity) = &identities[index] else {
            continue;
        };
        let rest = pkgs[index + 1..].iter().zip(&identities[index + 1..]);
        for (other, other_identity) in rest {
            if other_identity.as_ref() != Some(identity) {
                continue;
            }
            if pkg.desired != other.desired {
                let (present, absent) = match pkg.desired {
                    PackageDesiredState::Present => (&pkg.name, &other.name),
                    PackageDesiredState::Absent => (&other.name, &pkg.name),
                };
                jdx_err::bail!(
                    "[bootstrap.packages]: '{mgr}:{present}' and '{mgr}:{absent}' name the same \
                     package but ask for opposite states; declare it once"
                );
            }
            if pkg.desired == PackageDesiredState::Present && pkg.version != other.version {
                jdx_err::bail!(
                    "[bootstrap.packages]: '{mgr}:{}' and '{mgr}:{}' name the same package but \
                     ask for different versions ({} and {}); declare it once",
                    pkg.name,
                    other.name,
                    pkg.version.as_deref().unwrap_or("latest"),
                    other.version.as_deref().unwrap_or("latest"),
                );
            }
        }
    }
    Ok(())
}

pub fn builtin_managers() -> Vec<Arc<dyn SystemPackageManager>> {
    vec![
        Arc::new(apk::ApkManager::new()),
        Arc::new(apt::AptManager::new()),
        Arc::new(aur::AurManager::new()),
        #[cfg(unix)]
        Arc::new(brew::BrewManager::new()),
        #[cfg(unix)]
        Arc::new(brew::BrewCaskManager::new()),
        #[cfg(unix)]
        Arc::new(brew::BrewCaskManager::new_macos_app()),
        Arc::new(choco::ChocoManager::new()),
        Arc::new(dnf::DnfManager::new()),
        Arc::new(flatpak::FlatpakManager::new()),
        Arc::new(flatpak::FlatpakManager::new_user()),
        Arc::new(macports::MacportsManager),
        Arc::new(mas::MasManager::new()),
        Arc::new(nix::NixManager),
        Arc::new(pacman::PacmanManager::new()),
        Arc::new(scoop::ScoopManager::new()),
        Arc::new(snap::SnapManager),
        Arc::new(windows_capability::WindowsCapabilityManager),
        Arc::new(winget::WingetManager::new()),
        Arc::new(zypper::ZypperManager),
    ]
}

pub fn is_builtin_manager_name(name: &str) -> bool {
    builtin_managers()
        .iter()
        .any(|manager| manager.name() == name)
}

pub fn all_managers() -> Vec<Arc<dyn SystemPackageManager>> {
    let mut managers = builtin_managers();
    let builtins = managers
        .iter()
        .map(|manager| manager.name().to_string())
        .collect::<std::collections::HashSet<_>>();
    for name in host::package_plugin_names() {
        if builtins.contains(&name) {
            warn!(
                "package plugin '{name}' collides with a built-in package manager; ignoring plugin"
            );
            continue;
        }
        match host::load_package_plugin(&name) {
            Ok(manager) => managers.push(manager),
            Err(err) => warn!("failed to load package plugin '{name}': {err:#}"),
        }
    }
    managers
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stands in for apt/dnf/pacman/apk, where two spellings are two packages.
    struct VerbatimManager;

    #[async_trait(?Send)]
    impl SystemPackageManager for VerbatimManager {
        fn name(&self) -> &str {
            "verbatim"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn unavailable_reason(&self) -> String {
            unreachable!()
        }
        async fn installed(&self, _pkgs: &[PackageRequest]) -> Result<Vec<PackageStatus>> {
            unreachable!()
        }
        async fn install(&self, _pkgs: &[PackageRequest], _opts: &InstallOpts) -> Result<()> {
            unreachable!()
        }
    }

    /// Stands in for winget/scoop/choco, where names fold to one package.
    struct FoldingManager;

    #[async_trait(?Send)]
    impl SystemPackageManager for FoldingManager {
        fn name(&self) -> &str {
            "folding"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn unavailable_reason(&self) -> String {
            unreachable!()
        }
        fn package_identity(&self, name: &str) -> Option<String> {
            Some(name.to_ascii_lowercase())
        }
        async fn installed(&self, _pkgs: &[PackageRequest]) -> Result<Vec<PackageStatus>> {
            unreachable!()
        }
        async fn install(&self, _pkgs: &[PackageRequest], _opts: &InstallOpts) -> Result<()> {
            unreachable!()
        }
    }

    fn request(name: &str, version: Option<&str>, desired: PackageDesiredState) -> PackageRequest {
        PackageRequest {
            name: name.to_string(),
            version: version.map(str::to_string),
            tap_url: None,
            desired,
        }
    }

    #[test]
    fn folded_names_with_opposite_states_are_rejected() {
        let pkgs = vec![
            request("Git.Git", None, PackageDesiredState::Present),
            request("git.git", None, PackageDesiredState::Absent),
        ];
        let err = check_name_conflicts(&FoldingManager, &pkgs).unwrap_err();
        let msg = err.to_string();
        // both spellings are named, so the config lines are findable
        assert!(msg.contains("'folding:Git.Git'"), "{msg}");
        assert!(msg.contains("'folding:git.git'"), "{msg}");
        assert!(msg.contains("opposite states"), "{msg}");

        // the pair is rejected whichever order it is declared in
        let reversed = vec![pkgs[1].clone(), pkgs[0].clone()];
        assert_eq!(
            check_name_conflicts(&FoldingManager, &reversed)
                .unwrap_err()
                .to_string(),
            msg
        );
    }

    #[test]
    fn folded_names_with_different_versions_are_rejected() {
        let pkgs = vec![
            request("Git.Git", Some("2.43.0"), PackageDesiredState::Present),
            request("git.git", None, PackageDesiredState::Present),
        ];
        let msg = check_name_conflicts(&FoldingManager, &pkgs)
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("different versions (2.43.0 and latest)"),
            "{msg}"
        );
    }

    #[test]
    fn folded_names_that_agree_are_left_alone() {
        let present = vec![
            request("Git.Git", Some("2.43.0"), PackageDesiredState::Present),
            request("git.git", Some("2.43.0"), PackageDesiredState::Present),
        ];
        assert!(check_name_conflicts(&FoldingManager, &present).is_ok());

        // two absent declarations carry no version to disagree about
        let absent = vec![
            request("Git.Git", None, PackageDesiredState::Absent),
            request("git.git", Some("2.43.0"), PackageDesiredState::Absent),
        ];
        assert!(check_name_conflicts(&FoldingManager, &absent).is_ok());
    }

    #[test]
    fn verbatim_names_that_differ_only_by_case_are_two_packages() {
        let pkgs = vec![
            request("Git", None, PackageDesiredState::Present),
            request("git", None, PackageDesiredState::Absent),
        ];
        assert!(check_name_conflicts(&VerbatimManager, &pkgs).is_ok());
    }

    #[test]
    fn winget_folds_package_ids() {
        let winget = winget::WingetManager::new();
        assert_eq!(
            winget.package_identity("Git.Git"),
            Some("git.git".to_string())
        );
    }

    #[test]
    fn apt_compares_package_names_verbatim() {
        let apt = apt::AptManager::new();
        // case matters: Git and git are two packages
        assert_eq!(apt.package_identity("Git"), Some("Git".to_string()));
        assert_ne!(apt.package_identity("Git"), apt.package_identity("git"));
        // another architecture is another package
        assert_ne!(
            apt.package_identity("gcc:s390x-nonnative"),
            apt.package_identity("gcc")
        );
    }
}

#[cfg(test)]
mod test_harness {
    //! The tests below mise have no config system to load settings from and no fixture tree, so
    //! they read the `settings.toml` defaults and use a directory under `test/` as the home
    //! directory.

    mise_util::run_before_main!(init);

    fn init() {
        // The cask tests need ancestors that are not world-writable, so not
        // `/tmp`: under the crate, or, for a checkout under `/tmp`, under the
        // real home.
        let crate_home = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test");
        let home = std::env::var_os("HOME")
            .map(|h| std::path::PathBuf::from(h).join(".cache/mise-system-packages-tests"))
            .filter(|_| !trusted_ancestors(&crate_home))
            // A home that cannot be written to falls back to the crate.
            .filter(|h| {
                trusted_ancestors(h) && create_private_dir(h).is_ok() && trusted_ancestors(h)
            })
            .unwrap_or(crate_home);
        let home = mise_util::testing::slot_home(&home);
        create_private_dir(&home).unwrap();
        mise_util::env::set_var("HOME", &home);
        mise_util::testing::enable(home);
        mise_settings::set_loader(mise_settings::load_defaults);
        mise_util::cache::set_base_cache_keys(vec!["mise-system-packages-tests".to_string()]);
        mise_util::user_agent::set("mise-system-packages-tests".to_string());
        mise_util::deprecation::set_version(env!("CARGO_PKG_VERSION"));
        mise_util::env::set_mise_env(|| &[]);
        mise_util::shells::set_implicit_inline_shell(|| true);
        // Without mise's toolset, the host's tools are whatever is on PATH.
        crate::host::register(crate::host::Host {
            provision_ruby: || {
                Box::pin(async { jdx_err::bail!("ruby cannot be provisioned in these tests") })
            },
            installed_ruby: || Box::pin(async { Ok(compatible_ruby_on_path().await) }),
            tool_bin: |name| Box::pin(async move { Ok(mise_util::file::which(name)) }),
            package_plugin_names: Vec::new,
            load_package_plugin: |name| jdx_err::bail!("no package plugin {name} in these tests"),
        });
    }

    /// `path` and any parents it lacks, readable only by this user, so the
    /// umask cannot leave them open to others.
    fn create_private_dir(path: &std::path::Path) -> std::io::Result<()> {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(path)
    }

    /// Whether every directory above `path` that exists passes the cask
    /// code's trusted walk: owned by root or this user, not world-writable,
    /// and writable by its group only when that is one of this user's groups.
    fn trusted_ancestors(path: &std::path::Path) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let uid = nix::unistd::geteuid().as_raw();
            let gid = nix::unistd::getegid().as_raw();
            let groups = crate::brew::current_process_groups().unwrap_or_default();
            // With symlinks resolved, as the trusted walk sees the path: its
            // deepest part that exists, whose ancestors all exist.
            let Some(existing) = path.ancestors().find_map(|dir| dir.canonicalize().ok()) else {
                return false;
            };
            existing.ancestors().all(|dir| {
                std::fs::metadata(dir).is_ok_and(|meta| {
                    let mode = meta.mode();
                    (meta.uid() == 0 || meta.uid() == uid)
                        && mode & 0o002 == 0
                        && (mode & 0o020 == 0 || meta.gid() == gid || groups.contains(&meta.gid()))
                })
            })
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            true
        }
    }

    /// Ruby-backed tests skip without a usable Ruby, so offer one only if it can run the shims.
    async fn compatible_ruby_on_path() -> Option<std::path::PathBuf> {
        #[cfg(unix)]
        {
            let ruby = mise_util::file::which("ruby")?;
            crate::brew::tap::ruby_is_compatible(&ruby)
                .await
                .then_some(ruby)
        }
        #[cfg(not(unix))]
        {
            None
        }
    }
}
