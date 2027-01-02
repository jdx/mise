use jdx_err::{Result, bail};

use crate::config::Config;
use crate::config::Settings;
use crate::config::SettingsExt;
use crate::system;
use crate::system::history::OperationScope;
use crate::system::host::{Config as BootstrapHostConfig, reload_config};
use crate::system::package_plugin::PackagePluginManager;
#[cfg(unix)]
use crate::system::packages::SystemPackageManager;
#[cfg(unix)]
use crate::system::packages::brew;
use crate::system::packages::pacman_prune::{self, PrunePackage, PruneScope};
use crate::system::packages::{apt_prune, dnf_prune};
use crate::ui::prompt;

#[derive(Clone, Copy)]
enum Distro {
    Apt,
    Dnf,
    Pacman(PruneScope),
}

impl Distro {
    async fn apply(self, plan: &[PrunePackage]) -> Result<()> {
        match self {
            Self::Apt => apt_prune::apply_prune_plan(plan).await,
            Self::Dnf => dnf_prune::apply_prune_plan(plan).await,
            Self::Pacman(_) => pacman_prune::apply_prune_plan(plan),
        }
    }
}

/// Uninstall packages that no config declares
///
/// For `brew` (the default), removes every linked formula that is neither
/// declared nor needed by a declared formula or cask, including formulae you
/// installed with Homebrew itself. Run with `--dry-run` first, or record
/// existing formulae with `mise bootstrap packages import`.
///
/// For `pacman` and `aur`, removes every repository (`pacman`) or foreign
/// (`aur`) package that is neither declared, listed in
/// `system_packages.pacman_keep_files` (read from global settings only), nor
/// needed by a package that stays,
/// including packages you installed yourself. `base`, pacman, sudo, mise, the
/// AUR helper and installed kernels always stay.
///
/// For `apt` and `dnf`, removes every package that is neither declared nor
/// needed by a package that stays, including packages you installed yourself.
/// The package manager, sudo, mise, installed kernels and the packages the
/// distribution protects always stay.
///
/// For `brew-cask`, removes only casks mise installed and can prove are
/// unchanged. For a package plugin that supports uninstalling, removes only
/// packages mise installed. A package is kept while the current config, or any
/// trusted config mise has tracked, still declares it. Prune fails if a tracked
/// config cannot be read.
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise bootstrap packages prune --dry-run",
        help = "Preview which Homebrew formulae would be removed"
    ),
    example(
        "mise bootstrap packages prune --yes",
        help = "Remove them without a prompt"
    ),
    example(
        "mise bootstrap packages prune --manager brew-cask --dry-run",
        help = "Preview which casks would be removed"
    ),
    example(
        "mise bootstrap packages prune --manager apt --dry-run",
        help = "Preview which apt packages would be removed"
    ),
    example(
        "mise bootstrap packages prune --manager dnf --dry-run",
        help = "Preview which dnf packages would be removed"
    ),
    example(
        "mise bootstrap packages prune --manager pacman --dry-run",
        help = "Preview which Arch repository packages would be removed"
    ),
    example(
        "mise bootstrap packages prune --manager aur --dry-run",
        help = "Preview which AUR packages would be removed"
    ),
    example(
        "mise bootstrap packages prune --manager brew-cask --zap --dry-run",
        help = "Preview which casks and `zap` files would be removed"
    ),
    example(
        "mise bootstrap packages prune --manager vscode --dry-run",
        help = "Preview removals for a package plugin named vscode"
    )
)]
pub(crate) struct SystemPrune {
    /// Package manager to prune: `brew`, `brew-cask`, `apt`, `dnf`, `pacman`,
    /// `aur`, or a package plugin
    #[usage(long, short, default = "brew")]
    manager: String,

    /// Show what would be removed without removing anything
    #[usage(long, short = 'n')]
    pub(crate) dry_run: bool,

    /// Skip the confirmation prompt
    #[usage(long, short)]
    yes: bool,

    /// Remove `brew-cask` casks that mise installed even when it cannot prove
    /// they are unchanged, such as self-updating apps or casks with install
    /// scripts
    ///
    /// mise removes the files it recorded installing that are still in place,
    /// but not what a cask's own install scripts created.
    #[usage(long)]
    force: bool,

    /// Also move to the Trash the preferences, caches and other files each
    /// pruned `brew-cask` cask lists in its `zap` stanza (macOS only)
    ///
    /// Only files inside your home directory are touched, empty directories
    /// are removed, and no scripts or system changes run. Use `--dry-run` to
    /// see every path first.
    #[usage(long)]
    zap: bool,
}

impl SystemPrune {
    pub(crate) async fn run(self) -> Result<()> {
        OperationScope::wrap("bootstrap packages prune", self.dry_run, self.run_inner()).await
    }

    async fn run_inner(self) -> Result<()> {
        if Settings::get()
            .system_packages
            .managers
            .as_ref()
            .is_some_and(|enabled| !enabled.contains(&self.manager))
        {
            bail!(
                "manager '{}' is excluded by the system_packages.managers setting",
                self.manager
            );
        }
        if self.force && self.manager != "brew-cask" {
            bail!("--force only applies to --manager brew-cask");
        }
        if self.zap && self.manager != "brew-cask" {
            bail!("--zap only applies to --manager brew-cask");
        }
        if self.zap && !cfg!(target_os = "macos") {
            bail!("--zap is only supported on macOS");
        }
        if Settings::safe_mode() {
            bail!(
                "{}: cannot prune in safe mode, which ignores what project configs declare",
                self.manager
            );
        }
        match self.manager.as_str() {
            "brew" => self.run_brew().await,
            "brew-cask" => self.run_brew_cask().await,
            "apt" => self.run_distro(Distro::Apt).await,
            "dnf" => self.run_distro(Distro::Dnf).await,
            "pacman" => self.run_distro(Distro::Pacman(PruneScope::Pacman)).await,
            "aur" => self.run_distro(Distro::Pacman(PruneScope::Aur)).await,
            _ => self.run_plugin().await,
        }
    }

    async fn run_distro(self, distro: Distro) -> Result<()> {
        // removing only needs the distribution's manager, so `aur` doesn't
        // require an AUR helper
        let name = match distro {
            Distro::Apt => "apt",
            Distro::Dnf => "dnf",
            Distro::Pacman(_) => "pacman",
        };
        let manager = system::packages::all_managers()
            .into_iter()
            .find(|manager| manager.name() == name)
            .ok_or_else(|| jdx_err::err!("unknown bootstrap package manager '{name}'"))?;
        if let Some(reason) = manager.unavailable_reason_async().await {
            bail!("{} is not available: {reason}", self.manager);
        }
        if matches!(distro, Distro::Dnf) && system::packages::dnf::ostree_booted() {
            bail!("dnf: cannot prune a host booted from an ostree image");
        }
        let plan = self.distro_plan(distro, &*Config::get().await?).await?;
        if plan.is_empty() {
            info!("{}: nothing to prune", self.manager);
            return Ok(());
        }
        let remove = plan
            .iter()
            .map(|package| format!("{}@{}", package.name, package.version))
            .collect::<Vec<_>>();
        if self.dry_run {
            for package in &remove {
                miseprintln!("remove {}:{package}", self.manager);
            }
            return Ok(());
        }
        if !self.yes && !Settings::get().yes {
            // the list can include most of the system, so never assume consent
            if !console::user_attended_stderr() {
                bail!(
                    "{}: refusing to prune {} packages without confirmation; preview them with \
                     --dry-run, then pass --yes",
                    self.manager,
                    remove.len()
                );
            }
            let msg = format!("{}: prune {}?", self.manager, remove.join(", "));
            if !prompt::confirm_or_fail(msg, "mise system prune")? {
                info!("{}: skipped", self.manager);
                return Ok(());
            }
        }
        // declarations may have changed while the prompt was open, so only
        // remove what was approved and is still undeclared
        let current = self.distro_plan(distro, &*reload_config().await?).await?;
        let plan = pacman_prune::still_approved(&plan, &current);
        if plan.is_empty() {
            info!("{}: nothing to prune", self.manager);
            return Ok(());
        }
        distro.apply(&plan).await?;
        info!("{}: pruned {} packages", self.manager, plan.len());
        Ok(())
    }

    /// What prune would remove, given what `config` and the tracked configs
    /// declare now.
    async fn distro_plan(
        &self,
        distro: Distro,
        config: &BootstrapHostConfig,
    ) -> Result<Vec<PrunePackage>> {
        if Settings::safe_mode() {
            bail!(
                "{}: cannot prune in safe mode, which ignores what project configs declare",
                self.manager
            );
        }
        let managers: &[&str] = match distro {
            Distro::Apt => &["apt"],
            Distro::Dnf => &["dnf"],
            // a package may be declared under either manager, whichever is pruned
            Distro::Pacman(_) => &["pacman", "aur"],
        };
        let mut declared = system::prune_declarations(config, &self.manager, managers).await?;
        let mut has_declaration = managers.iter().any(|manager| declared.declares(manager));
        let mut keep = managers
            .iter()
            .flat_map(|manager| declared.take(manager))
            .map(|request| request.name)
            .collect::<Vec<_>>();
        if matches!(distro, Distro::Pacman(_)) {
            let keep_files =
                pacman_prune::read_keep_files(&Settings::get().system_packages.pacman_keep_files)?;
            has_declaration |= !keep_files.is_empty();
            keep.extend(keep_files);
        }
        if !has_declaration {
            bail!(
                "no config declares a `{}:` package, so prune would remove almost everything",
                managers.join(":` or `")
            );
        }
        Ok(match distro {
            Distro::Apt => apt_prune::prune_plan(&keep).await?,
            Distro::Dnf => dnf_prune::prune_plan(&keep).await?,
            Distro::Pacman(scope) => pacman_prune::prune_plan(scope, &keep).await?,
        })
    }

    async fn run_plugin(self) -> Result<()> {
        let discovered = system::packages::all_managers()
            .into_iter()
            .find(|manager| manager.name() == self.manager)
            .ok_or_else(|| jdx_err::err!("unknown bootstrap package manager '{}'", self.manager))?;
        if !discovered.is_plugin() {
            bail!(
                "package manager '{}' does not support pruning",
                self.manager
            );
        }
        if let Some(reason) = discovered.unavailable_reason_async().await {
            bail!("{} is not available: {reason}", self.manager);
        }
        let manager = PackagePluginManager::new(self.manager.clone())?;
        let config = Config::get().await?;
        let configured = system::prune_declarations(&*config, &self.manager, &[&self.manager])
            .await?
            .take(&self.manager);
        let plan = manager.prune_plan(&configured).await?;
        if plan.is_empty() {
            if !self.dry_run {
                manager.apply_prune_plan(&plan).await?;
            }
            info!("{}: nothing to prune", self.manager);
            return Ok(());
        }
        if !manager.supports_uninstall() {
            bail!(
                "package plugin '{}' does not support uninstall; add hooks/package_uninstall.lua",
                self.manager
            );
        }
        let remove = plan
            .remove
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        if self.dry_run {
            for package in &remove {
                miseprintln!("remove {}:{package}", self.manager);
            }
            return Ok(());
        }
        if !self.yes && !Settings::get().yes && console::user_attended_stderr() {
            let msg = format!("{}: prune {}?", self.manager, remove.join(", "));
            if !prompt::confirm_or_fail(msg, "mise system prune")? {
                info!("{}: skipped", self.manager);
                return Ok(());
            }
        }
        let removed = manager.apply_prune_plan(&plan).await?;
        info!("{}: pruned {removed} packages", self.manager);
        Ok(())
    }

    #[cfg(unix)]
    async fn run_brew(self) -> Result<()> {
        debug_assert_eq!(self.manager, "brew");
        let manager = brew::BrewManager::new();
        if !manager.is_available() {
            bail!("brew is not available: {}", manager.unavailable_reason());
        }
        let config = Config::get().await?;
        let (mut plan, held) = brew_plan(&*config).await?;
        if plan.is_empty() {
            info!("brew: nothing to prune");
            let settings = Settings::get();
            let casks_enabled = settings
                .system_packages
                .managers
                .as_ref()
                .is_none_or(|enabled| enabled.iter().any(|manager| manager == "brew-cask"));
            if casks_enabled && brew::BrewCaskManager::new().is_available() {
                info!(
                    "To check for unused casks, run `mise bootstrap packages prune -m brew-cask --dry-run`."
                );
            }
            return Ok(());
        }
        if !held.is_empty() {
            warn!(
                "brew: mise keeps an older version of {}, because the current one cannot run here, \
                 and does not know which formulae that version needs",
                held.join(", ")
            );
        }
        if self.dry_run {
            brew::apply_prune_plan(&plan, true)?;
            return Ok(());
        }
        let remove = plan
            .remove
            .iter()
            .map(|c| format!("{}@{}", c.name, c.version))
            .collect::<Vec<_>>();
        if !self.yes && !Settings::get().yes && console::user_attended_stderr() {
            let msg = format!("brew: prune {}?", remove.join(", "));
            if !prompt::confirm_or_fail(msg, "mise system prune")? {
                info!("brew: skipped");
                return Ok(());
            }
            // a config may have changed while the prompt was open
            let (fresh, _) = brew_plan(&*reload_config().await?).await?;
            plan.remove
                .retain(|candidate| fresh.remove.contains(candidate));
        }
        let removed = plan.remove.len();
        brew::apply_prune_plan(&plan, false)?;
        info!("brew: pruned {removed} formulae");
        Ok(())
    }

    #[cfg(unix)]
    async fn run_brew_cask(self) -> Result<()> {
        debug_assert_eq!(self.manager, "brew-cask");
        let manager = brew::BrewCaskManager::new();
        if !manager.is_available() {
            bail!(
                "brew-cask is not available: {}",
                manager.unavailable_reason()
            );
        }
        let config = Config::get().await?;
        let mut plan = self.cask_plan(&*config).await?;
        if self.zap {
            brew::plan_cask_zap(&mut plan)?;
        }
        for skipped in &plan.skipped {
            warn!("brew-cask:{}: skipped: {}", skipped.token, skipped.reason);
        }
        let forceable = plan
            .skipped
            .iter()
            .filter(|skipped| skipped.forceable)
            .map(|skipped| skipped.token.as_str())
            .collect::<Vec<_>>();
        if !forceable.is_empty() {
            info!(
                "brew-cask: to remove {} anyway, run again with --force",
                forceable.join(", ")
            );
        }
        for candidate in &plan.remove {
            if let Some(reason) = &candidate.forced {
                warn!("brew-cask:{}: forcing removal: {reason}", candidate.token);
            }
            for note in candidate.zap.iter().flat_map(|zap| &zap.notes) {
                warn!("brew-cask:{}: {note}", candidate.token);
            }
        }
        if plan.is_empty() {
            info!("brew-cask: nothing to prune");
            return Ok(());
        }
        if self.dry_run {
            brew::apply_cask_prune_plan(&plan, true)?;
            return Ok(());
        }
        let remove = plan
            .remove
            .iter()
            .map(|candidate| format!("{}@{}", candidate.token, candidate.version))
            .collect::<Vec<_>>();
        if !self.yes && !Settings::get().yes && console::user_attended_stderr() {
            if self.zap {
                // Show every path before asking.
                brew::apply_cask_prune_plan(&plan, true)?;
            }
            let msg = format!("brew-cask: prune {}?", remove.join(", "));
            if !prompt::confirm_or_fail(msg, "mise system prune")? {
                info!("brew-cask: skipped");
                return Ok(());
            }
            // A config may have changed while the prompt was open. Only drop casks: the
            // approved ones keep the `zap` paths that were shown.
            let fresh = self.cask_plan(&*reload_config().await?).await?;
            plan.remove.retain(|approved| {
                fresh.remove.iter().any(|candidate| {
                    candidate.token == approved.token && candidate.version == approved.version
                })
            });
        }
        let removed = brew::apply_cask_prune_plan(&plan, false)?;
        info!("brew-cask: pruned {removed} casks");
        Ok(())
    }

    /// What prune would remove according to the configs as they are now.
    #[cfg(unix)]
    async fn cask_plan(&self, config: &BootstrapHostConfig) -> Result<brew::CaskPrunePlan> {
        let configured = system::prune_declarations(config, "brew-cask", &["brew-cask"])
            .await?
            .take("brew-cask");
        brew::cask_prune_plan(&configured, self.force).await
    }

    #[cfg(not(unix))]
    async fn run_brew(self) -> Result<()> {
        let _ = self.manager;
        bail!("brew prune is not supported on windows")
    }

    #[cfg(not(unix))]
    async fn run_brew_cask(self) -> Result<()> {
        let _ = self.manager;
        bail!("brew-cask prune is not supported on windows")
    }
}

/// What prune would remove according to the configs as they are now, and the
/// casks that may need some of it, because they stay at an older version.
#[cfg(unix)]
async fn brew_plan(config: &BootstrapHostConfig) -> Result<(brew::PrunePlan, Vec<String>)> {
    let mut declared = system::prune_declarations(config, "brew", &["brew", "brew-cask"]).await?;
    let configured_casks = declared.take("brew-cask");
    // A cask's formula dependencies belong to no config's formula options.
    let cask_dependencies = brew::cask_formula_dependencies(&configured_casks).await?;
    match brew::prune_plan(
        &cask_dependencies.formulae,
        &declared.brew_groups,
        &declared.brew_taps,
    )
    .await
    {
        Ok(plan) => Ok((plan, cask_dependencies.held)),
        Err(err) => Err(with_declaring_config_files(config, err).await),
    }
}

/// Prune keeps packages declared by every tracked config, so a formula that
/// cannot be resolved may come from a project other than the current one.
/// Name the config files that declare it.
#[cfg(unix)]
async fn with_declaring_config_files(
    config: &BootstrapHostConfig,
    err: jdx_err::Report,
) -> jdx_err::Report {
    let Some(name) = brew::failed_formula_name(&err).map(str::to_string) else {
        return err;
    };
    match system::config_files_declaring_package(config, "brew", &name).await {
        Ok(paths) if !paths.is_empty() => {
            let paths = paths
                .iter()
                .map(crate::file::display_path)
                .collect::<Vec<_>>()
                .join(", ");
            err.wrap_err(format!("brew:{name} is declared in {paths}"))
        }
        Ok(_) => err,
        Err(lookup_err) => {
            debug!("brew: could not find the config declaring {name}: {lookup_err:#}");
            err
        }
    }
}
