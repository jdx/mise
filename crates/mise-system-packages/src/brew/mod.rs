//! Homebrew formulae without Homebrew.
//!
//! mise installs homebrew/core bottles directly into the canonical prefix
//! (/opt/homebrew on arm64 macOS, /home/linuxbrew/.linuxbrew on Linux) —
//! fetching metadata from formulae.brew.sh, downloading bottles from
//! ghcr.io, and doing the same relocation/codesigning work `brew` does at
//! pour time. mise never shells out to brew to pour a bottle; the receipts
//! it writes are brew-compatible, so a real Homebrew sees mise-poured kegs
//! as its own.
//!
//! Formulae without a usable bottle are built from source, still without
//! Homebrew: mise provisions a mise-managed ruby and evaluates the formula
//! with its own Formula-DSL shim (see source.rs and shim.rb).
//!
//! Scope: formulae only. Casks are implemented by the sibling `brew-cask`
//! manager. Services are not implemented. homebrew/core formulae use mise's
//! direct pour path; fully-qualified third-party tap formulae use published
//! metadata or mise's metadata-only Ruby shim. mise never shells out to `brew`.

use async_trait::async_trait;
use jdx_err::{WrapErr, bail};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use super::{InstallOpts, PackageRequest, PackageState, PackageStatus, SystemPackageManager};
use crate::options::ManagerPackageOptions;
use crate::updates::{PackageUpdate, UpdateState};
use caveats::Caveats;
use jdx_err::Result;
use mise_settings::Settings;
use mise_ui::multi_progress_report::MultiProgressReport;
use mise_ui::progress_report::{ProgressIcon, QuietReport, SingleReport};

mod api;
mod bulk;
mod cask;
mod caveats;
// For the test harness, which checks a test home as the cask walk would.
#[cfg(all(test, unix))]
pub(crate) use cask::current_process_groups;
mod fetch;
mod maintenance;
mod post_install;
mod pour;
mod prefix;
mod private_release;
mod relocate;
mod resolve;
mod source;
mod tag;
pub(crate) mod tap;

#[derive(Default)]
pub struct BrewManager {}
pub use api::failed_formula_name;
pub use cask::paths::package_app_dir;
pub use cask::{
    BrewCaskManager, CaskFormulae, CaskPrunePlan, apply_cask_prune_plan, cask_formula_dependencies,
    cask_prune_plan, plan_cask_zap,
};
pub use maintenance::{
    PruneGroup, PrunePlan, apply_prune_plan, default_tap_url, linked_formulae, prune_plan,
};

/// Resolve a canonical formula name or owner/tap/name to its installed opt path using local records.
/// Qualified names identify the rack by their final component; aliases and tap provenance are not resolved.
pub fn package_root(name: &str) -> Result<PathBuf> {
    let parts = name.split('/').collect::<Vec<_>>();
    if !matches!(parts.len(), 1 | 3)
        || parts.iter().any(|part| {
            part.is_empty()
                || part
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control() || matches!(c, ':' | '\\'))
                || !is_normal_formula_component(part)
        })
    {
        bail!(
            "invalid brew formula {name:?}; use brew:<formula> or brew:<owner>/<tap>/<formula> with normal, nonempty path components"
        );
    }
    if parts.len() == 3 && parts[0] == "homebrew" && parts[1] == "cask" {
        bail!("brew:{name}: the Homebrew cask namespace is unsupported for formula lookup");
    }
    let formula = request_formula_name(name);
    assert!(
        is_normal_formula_component(formula),
        "validated formula must normalize to exactly one normal path component"
    );
    pour::strict_package_root(formula)
        .wrap_err_with(|| format!("failed to locate installed brew:{name}"))
}

/// Require one normal path component so a formula name or version stays
/// within its expected rack. Separators are refused outright: `Path` would
/// drop a trailing `/` or an inner `.` and accept the rest.
fn is_normal_formula_component(name: &str) -> bool {
    let mut components = Path::new(name).components();
    !name.contains(['/', '\\', '\0'])
        && matches!(components.next(), Some(Component::Normal(_)))
        && components.next().is_none()
}

/// The formulae of a resolved closure that have no keg yet. A malformed
/// version is an error, not "already poured".
fn formulae_to_pour(
    closure: &[resolve::ResolvedFormula],
    keg_installed: impl Fn(&str, &str) -> bool,
) -> Result<Vec<resolve::ResolvedFormula>> {
    let mut to_pour = vec![];
    for rf in closure {
        let pkg_version = rf.formula.pkg_version()?;
        if !keg_installed(&rf.formula.name, &pkg_version)
            || !pour::built_with(&rf.formula.name, &rf.formula.selected_options)
        {
            to_pour.push(rf.clone());
        }
    }
    Ok(to_pour)
}

/// One warning per custom Homebrew requirement mise skips in a formula it is
/// about to pour or build.
fn unsupported_requirement_warnings(to_pour: &[resolve::ResolvedFormula]) -> Vec<String> {
    let mut warnings = vec![];
    for rf in to_pour {
        let formula = &rf.formula;
        let tap = formula
            .tap
            .as_deref()
            .map(|t| format!("{t}/"))
            .unwrap_or_default();
        for requirement in &formula.unsupported_requirements {
            warnings.push(format!(
                "ignoring unsupported Homebrew requirement {requirement} in {tap}{}; it is not enforced",
                formula.name
            ));
        }
    }
    warnings
}

/// Count completed installations, not concurrent download starts. In a
/// plain log the count belongs on the existing completion line.
fn finish_package(
    mpr: &MultiProgressReport,
    pr: &dyn SingleReport,
    version: String,
    done: usize,
    total: usize,
) {
    pr.finish_with_message(package_completion(
        version,
        done,
        total,
        mpr.use_tty_install_output(),
    ));
}

fn package_completion(version: String, done: usize, total: usize, tty: bool) -> String {
    if total > 1 && !tty {
        format!("{version} [{done}/{total}]")
    } else {
        version
    }
}

impl BrewManager {
    pub fn new() -> Self {
        Self {}
    }

    fn split_tapped<'a>(
        &self,
        pkgs: &'a [PackageRequest],
    ) -> (Vec<&'a PackageRequest>, Vec<&'a PackageRequest>) {
        pkgs.iter().partition(|p| is_tapped_formula(&p.name))
    }

    /// Repair requested roots before resolving formula metadata or pouring kegs.
    fn repair_records(
        &self,
        pkgs: &[PackageRequest],
        opts: &InstallOpts,
    ) -> Result<Vec<PackageRequest>> {
        let mut repaired = vec![];
        for request in pkgs {
            let name = request_formula_name(&request.name);
            let state = linked_package_state(&request.version, pour::linked_state(name));
            if matches!(state, PackageState::NeedsRepair { .. })
                && pour::repair_link_record(name, opts.dry_run)?
            {
                repaired.push(request.clone());
            }
        }
        Ok(repaired)
    }

    /// Pour core and tapped formulae, then remove the versions they replaced.
    /// If either group fails, the old versions stay to fall back on.
    async fn pour_all(
        &self,
        pkgs: &[PackageRequest],
        opts: &InstallOpts,
        tap_urls: &BTreeMap<String, String>,
        formula_options: &BTreeMap<String, Vec<String>>,
    ) -> Result<()> {
        let mut poured = vec![];
        // printed when this returns, below everything else
        let caveats = Caveats::default();
        let (tapped, core) = self.split_tapped(pkgs);
        if !core.is_empty() {
            let core = core
                .into_iter()
                .map(normalize_core_request)
                .collect::<Vec<_>>();
            self.install_via_pour(
                &core,
                opts,
                tap_urls,
                formula_options,
                &mut poured,
                &caveats,
            )
            .await?;
        }
        if !tapped.is_empty() {
            let tapped = tapped.into_iter().cloned().collect::<Vec<_>>();
            self.install_via_pour(
                &tapped,
                opts,
                tap_urls,
                formula_options,
                &mut poured,
                &caveats,
            )
            .await?;
        }
        // only once every dependent is in place, and after ld.so has moved
        // waits for the commit lock and walks the prefix
        mise_util::file::run_blocking(|| {
            maintenance::remove_superseded_kegs(&poured, &QuietReport::new())
        });
        Ok(())
    }

    /// Prefetch bottles concurrently, then install the closure in dependency order.
    async fn install_via_pour(
        &self,
        pkgs: &[PackageRequest],
        opts: &InstallOpts,
        tap_urls: &BTreeMap<String, String>,
        formula_options: &BTreeMap<String, Vec<String>>,
        poured: &mut Vec<(String, Option<String>)>,
        caveats: &Caveats,
    ) -> Result<()> {
        // bottles only exist for a formula's current version — versioning is
        // expressed in the formula name itself (postgresql@17); the CLI
        // filters pinned requests out before calling
        if let Some(p) = pkgs.iter().find(|p| p.version.is_some()) {
            bail!(
                "brew bottles are only published for a formula's current version ('{p}'): \
                 pin via the formula name instead (e.g. \"brew:postgresql@17\")"
            );
        }
        let roots: Vec<String> = pkgs.iter().map(|p| p.name.clone()).collect();
        // A dry run installs nothing, Ruby included, so it plans what it can
        // and names what it could not.
        let ruby = if opts.dry_run {
            resolve::MetadataRuby::Plan
        } else {
            resolve::MetadataRuby::Provision
        };
        let resolve::Closure {
            formulae: closure,
            unplanned,
            trimmed,
        } = MultiProgressReport::during_lookup(
            "brew",
            format!(
                "resolving dependencies for {} requested package(s)",
                pkgs.len()
            ),
            opts.dry_run,
            resolve::resolve_closure_with_taps(
                pkgs,
                tap_urls,
                formula_options,
                ruby,
                resolve::ClosurePurpose::Install,
            ),
        )
        .await?;
        for (name, reason) in &unplanned {
            warn!("brew: could not plan {name}: {reason}");
        }
        for rf in &closure {
            if let Some(from) = moved_request(rf, &roots) {
                let to = maintenance::formula_package_name(&rf.formula);
                // Status looks a formula up by the name the config gives, as
                // it does for an alias, so a move that renamed it is only
                // tracked once the config names the new formula.
                let renamed =
                    api::split_tap_name(from).is_some_and(|(.., name)| name != rf.formula.name);
                let tracking = if renamed {
                    ", so `mise bootstrap packages status` can track it"
                } else {
                    ""
                };
                warn!(
                    "brew: {from} has moved to {to} (its tap's tap_migrations.json); \
                     use brew:{to} instead{tracking}"
                );
            }
        }
        for rf in &closure {
            if rf.on_request
                && !roots.contains(&rf.formula.name)
                && let Some(alias) = roots
                    .iter()
                    .find(|r| rf.formula.names().any(|n| n == r.as_str()))
            {
                warn!(
                    "'{alias}' resolves to '{}' — use the canonical name in [bootstrap.packages] \
                     so `mise bootstrap packages status` can track it",
                    rf.formula.name
                );
            }
        }
        if !opts.dry_run {
            // also on a no-op install, so racks an older mise left behind
            // disappear without waiting for a bottle to be poured
            pour::remove_legacy_rack_locks();
        }
        // Decide what to pour under the commit lock, after recovery, so that
        // a concurrent rebuild that has not committed is never taken as
        // installed. A prefix that is not set up yet has nothing to wait for.
        let to_pour = if !opts.dry_run && prefix::can_commit() {
            mise_util::file::run_blocking(|| {
                let _lock = pour::commit_lock(&QuietReport::new())?;
                pour::recover_set_aside_kegs()?;
                formulae_to_pour(&closure, pour::keg_installed)
            })?
        } else {
            formulae_to_pour(&closure, pour::keg_installed)?
        };
        // resolution trusted the receipt of a keg that has since gone, so the
        // closure may lack a dependency the replacement needs
        if let Some(rf) = to_pour
            .iter()
            .find(|rf| trimmed.contains(&resolve::formula_identity(&rf.formula)))
        {
            bail!(
                "brew: {} changed while mise was resolving its dependencies; run the command again",
                rf.formula.name
            );
        }
        if to_pour.is_empty() {
            if unplanned.is_empty() {
                info!("brew: all formulae already poured");
            }
            return Ok(());
        }
        // only now: a formula that is already poured is not touched, so its
        // unenforced requirements are not worth a warning
        for message in unsupported_requirement_warnings(&to_pour) {
            warn!("{message}");
        }
        // formulae without a usable bottle are built from source by
        // evaluating their Ruby with mise's formula shim; reject the ones
        // the builder can't handle before any work happens
        let source_builds: Vec<_> = to_pour
            .iter()
            .filter(|rf| !source::has_bottle(&rf.formula))
            .collect();
        for rf in &source_builds {
            source::check_buildable(&rf.formula)?;
        }
        if opts.dry_run {
            prefix::bootstrap(true)?;
            for rf in &to_pour {
                let origin = if rf.on_request {
                    "requested"
                } else {
                    "dependency"
                };
                let moved_from =
                    moved_request(rf, &roots).or(rf.moved_from.first().map(String::as_str));
                let origin = match moved_from {
                    Some(from) => format!("{origin}, moved from {from}"),
                    None => origin.to_string(),
                };
                if source::has_bottle(&rf.formula) {
                    miseprintln!(
                        "pour {}/{} ({origin})",
                        rf.formula.name,
                        rf.formula.pkg_version()?,
                    );
                } else {
                    miseprintln!(
                        "build {}/{} from source ({origin}, {})",
                        rf.formula.name,
                        rf.formula.pkg_version()?,
                        source::missing_bottle_reason(&rf.formula),
                    );
                }
            }
            return Ok(());
        }
        if prefix::sudo_invoking_user().is_some() {
            warn!(
                "running under sudo — poured files will be owned by root; run \
                 `mise bootstrap packages apply` without sudo instead (mise elevates itself \
                 for the one-time prefix setup)"
            );
        }
        prefix::bootstrap(false)?;
        prefix::setup_linux_runtime()?;
        if !source_builds.is_empty() {
            info!(
                "brew: building from source (no bottle for this machine): {}",
                source_builds
                    .iter()
                    .map(|rf| rf.formula.name.clone())
                    .collect::<Vec<_>>()
                    .join(", "),
            );
        }
        let mpr = MultiProgressReport::get();
        // overall [cur/total] header above the per-formula clx jobs, same as
        // tool installs (no-op when only one formula is being installed)
        let batch = mpr.init_footer(Some("brew"), to_pour.len());
        let pkg_versions = to_pour
            .iter()
            .map(|rf| rf.formula.pkg_version())
            .collect::<Result<Vec<_>>>()?;
        // what each formula's `opt` points to before the pour replaces it
        let previous: Vec<_> = to_pour
            .iter()
            .map(|rf| pour::linked_version(&rf.formula.name))
            .collect();
        // Keep one report for both phases so every concurrent transfer has
        // independent progress, then the same row advances through pouring.
        let reports = to_pour
            .iter()
            .map(|rf| {
                Arc::<dyn SingleReport>::from(
                    mpr.add_ordered_transfer(&format!("brew:{}", rf.formula.name)),
                )
            })
            .collect::<Vec<_>>();
        let bottles = to_pour
            .iter()
            .map(|rf| {
                source::has_bottle(&rf.formula)
                    .then(|| source::select_bottle(&rf.formula))
                    .flatten()
                    .map(|(tag, bottle)| (tag.to_string(), bottle.clone()))
            })
            .collect::<Vec<_>>();
        // Keep each bottle's download and preparation in one bounded job so
        // extraction can begin as soon as that bottle arrives while other
        // jobs are still downloading. The existing jobs limit bounds the
        // whole pipeline rather than multiplying concurrency per phase.
        let closure = Arc::new(closure);
        let bottle_jobs = bottles
            .iter()
            .enumerate()
            .filter_map(|(index, bottle)| {
                let (tag, bottle) = bottle.as_ref()?.clone();
                let rf = to_pour[index].clone();
                let pkg_version = pkg_versions[index].clone();
                let closure = closure.clone();
                let pr = reports[index].clone();
                Some(async move {
                    let result = async {
                        let tarball = fetch::fetch_bottle(
                            &rf.formula.name,
                            &pkg_version,
                            &bottle,
                            Some(&*pr),
                        )
                        .await?;
                        tokio::task::spawn_blocking(move || {
                            pour::prepare_bottle(&rf, &tag, &bottle, &tarball, &closure, &*pr)
                        })
                        .await
                        .wrap_err("brew bottle preparation task failed")?
                    }
                    .await;
                    (index, result)
                })
            })
            .collect::<Vec<_>>();
        let mut bottle_jobs = fetch::concurrently(
            bottle_jobs,
            mise_util::jobs::normalize(Settings::get().jobs),
        );
        let mut prepared = HashMap::new();
        let mut completed = HashSet::new();
        let mut failure = None;

        // Commit bottles and build source formulae in dependency order as
        // soon as their preparation permits. Only these short commit steps
        // mutate shared prefix links; out-of-order results wait in `prepared`.
        for (index, rf) in to_pour.iter().enumerate() {
            let pkg_version = &pkg_versions[index];
            let pr = &reports[index];
            let bottle = &bottles[index];
            if prepared.contains_key(&index) {
                pr.resume();
            }
            let installed = match bottle {
                Some(_) => {
                    while !prepared.contains_key(&index) && failure.is_none() {
                        let Some((completed, result)) = bottle_jobs.next().await else {
                            unreachable!("every selected bottle has a preparation job");
                        };
                        match result {
                            Ok(bottle) => {
                                if completed > index {
                                    reports[completed].wait_for(&*reports[completed - 1]);
                                }
                                prepared.insert(completed, bottle);
                            }
                            Err(err) => {
                                reports[completed]
                                    .finish_with_icon("failed".to_string(), ProgressIcon::Error);
                                failure = Some((completed, err));
                            }
                        }
                    }
                    if failure.is_some() {
                        break;
                    }
                    let bottle = prepared
                        .remove(&index)
                        .expect("every selected bottle was prepared");
                    pour::install_prepared(bottle, &**pr).map(|()| pkg_version.clone())
                }
                None => {
                    if failure.is_some() {
                        break;
                    }
                    // Source builds must remain dependency ordered, but they
                    // can safely run alongside bottle download/preparation,
                    // which does not mutate active prefix links.
                    let build = source::build(rf, &closure, &**pr);
                    tokio::pin!(build);
                    let mut jobs_open = true;
                    loop {
                        tokio::select! {
                            // Record a ready bottle failure before a simultaneously
                            // completed source build can advance the install loop.
                            biased;
                            job = bottle_jobs.next(), if jobs_open => match job {
                                Some((completed, Ok(bottle))) => {
                                    reports[completed].wait_for(&*reports[completed - 1]);
                                    prepared.insert(completed, bottle);
                                }
                                Some((completed, Err(err))) => {
                                    reports[completed].finish_with_icon(
                                        "failed".to_string(),
                                        ProgressIcon::Error,
                                    );
                                    if failure.is_none() {
                                        failure = Some((completed, err));
                                        bottle_jobs.cancel_pending();
                                    }
                                }
                                None => jobs_open = false,
                            },
                            result = &mut build => break result.map(|()| pkg_version.clone()),
                        }
                    }
                }
            };
            let version = match installed {
                Ok(version) => version,
                Err(err) => {
                    pr.finish_with_icon("failed".to_string(), ProgressIcon::Error);
                    if failure.is_none() {
                        failure = Some((index, err));
                    }
                    break;
                }
            };
            finish_package(&mpr, &**pr, version, completed.len() + 1, to_pour.len());
            batch.advance(1);
            completed.insert(index);
            caveats.add(
                format!("brew:{}", rf.formula.name),
                rf.formula.caveats_for(tag::cask_variation_tag().as_deref()),
                None,
            );
            if !maintenance::cleanup_excluded(&rf.formula) {
                // marked at once, so that nothing failing from here on can
                // make a later pour forget the old keg
                if let Some(previous) = &previous[index] {
                    maintenance::mark_replaced_keg(&rf.formula.name, previous);
                }
                poured.push((rf.formula.name.clone(), previous[index].clone()));
            }
            // A bottle may have failed while this source build was already
            // running. Let that in-flight build finish, but do not start any
            // more prefix mutations after the earlier failure.
            if failure.is_some() {
                break;
            }
        }

        // A failed download, preparation, source build, or prefix commit must
        // not start any queued work or detach already-active blocking jobs.
        // Drain only the active set so every staging guard has cleaned up
        // before returning the first error.
        if failure.is_some() {
            bottle_jobs.cancel_pending();
        }
        while let Some((index, result)) = bottle_jobs.next().await {
            if let Err(err) = result {
                reports[index].finish_with_icon("failed".to_string(), ProgressIcon::Error);
                if failure.is_none() {
                    failure = Some((index, err));
                }
            }
        }
        if let Some((failed, err)) = failure {
            for (index, pending) in reports.iter().enumerate() {
                if index != failed && !completed.contains(&index) {
                    pending.abandon();
                }
            }
            // Render the final progress state so the propagated error is not
            // masked by live jobs.
            drop(batch);
            if let Err(runtime_err) = prefix::setup_linux_runtime() {
                return Err(err.wrap_err(format!(
                    "failed to finish Linux runtime setup after a partial brew install: {runtime_err:#}"
                )));
            }
            return Err(err);
        }
        batch.finish(true);
        // a glibc poured in this run repoints <prefix>/lib/ld.so at it
        prefix::setup_linux_runtime()?;
        Ok(())
    }
}

#[async_trait(?Send)]
impl SystemPackageManager for BrewManager {
    fn name(&self) -> &str {
        "brew"
    }

    fn is_available(&self) -> bool {
        cfg!(all(target_os = "macos", target_arch = "aarch64"))
            || cfg!(all(
                target_os = "linux",
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))
    }

    fn unavailable_reason(&self) -> String {
        "only available on arm64 macos and x86_64/arm64 linux".to_string()
    }

    fn supports_version_pins(&self) -> bool {
        false
    }

    async fn installed(&self, pkgs: &[PackageRequest]) -> Result<Vec<PackageStatus>> {
        // the prefix is the source of truth whether kegs were poured by mise
        // or by a real brew; a formula counts as installed only when its opt
        // symlink resolves to a keg — a Cellar directory without one is a
        // remnant of a failed install and must not mask a retry
        let mut statuses = Vec::with_capacity(pkgs.len());
        for req in pkgs {
            let linked_name = request_formula_name(&req.name);
            let linked = pour::linked_state(linked_name);
            let display_name = match (&linked, is_tapped_formula(&req.name)) {
                (Some(_), true) => {
                    installed_from_other_tap(&req.name, linked_name, pour::linked_tap(linked_name))
                }
                _ => None,
            };
            let state = linked_package_state(&req.version, linked);
            statuses.push(PackageStatus {
                request: req.clone(),
                state,
                display_name,
            });
        }
        Ok(statuses)
    }

    async fn installed_with_options(
        &self,
        pkgs: &[PackageRequest],
        manager_options: &ManagerPackageOptions,
    ) -> Result<Vec<PackageStatus>> {
        let mut statuses = self.installed(pkgs).await?;
        // without options too: an unfinished rebuild is never installed
        let none = BTreeMap::new();
        let formula_options = manager_options.brew_formula_options().unwrap_or(&none);
        for status in &mut statuses {
            let (PackageState::Installed { version }
            | PackageState::NeedsRepair { installed: version }) = &status.state
            else {
                continue;
            };
            if !built_as_requested(&status.request, formula_options) {
                status.state = PackageState::OptionsMismatch {
                    installed: version.clone(),
                };
            }
        }
        Ok(statuses)
    }

    /// Like `upgrade`, takes a formula as current once the keg of the version
    /// its tap has now is installed. Dependencies are not looked at.
    async fn updates(
        &self,
        installed: &[PackageStatus],
        manager_options: &ManagerPackageOptions,
    ) -> Result<Vec<PackageUpdate>> {
        use futures_util::StreamExt;

        let none = BTreeMap::new();
        let tap_urls = manager_options.brew_taps().unwrap_or(&none);
        let none = BTreeMap::new();
        let formula_options = manager_options.brew_formula_options().unwrap_or(&none);
        let jobs = mise_util::jobs::normalize(Settings::get().jobs);
        // each formula on its own, so one that fails leaves the others their answer
        Ok(
            futures_util::stream::iter(installed.iter().map(|status| async move {
                let request = normalize_core_request(&status.request);
                let formula =
                    match resolve::current_formula(&request, tap_urls, formula_options).await {
                        Err(err)
                            if api::tap_name(&request.name).is_none()
                                && request.tap_url.is_none()
                                && api::is_confirmed_missing(&err) =>
                        {
                            return Ok(PackageUpdate::unknown("Homebrew no longer has it"));
                        }
                        formula => formula?,
                    };
                formula_update(&formula, &status.state, pour::keg_installed)
            }))
            .buffered(jobs)
            .map(|update: Result<_>| {
                update.unwrap_or_else(|err| PackageUpdate::failed(format!("{err:#}")))
            })
            .collect()
            .await,
        )
    }

    async fn install(&self, pkgs: &[PackageRequest], opts: &InstallOpts) -> Result<()> {
        self.install_with_options(pkgs, opts, &ManagerPackageOptions::None)
            .await
    }

    async fn install_with_options(
        &self,
        pkgs: &[PackageRequest],
        opts: &InstallOpts,
        manager_options: &ManagerPackageOptions,
    ) -> Result<()> {
        let defaults = BTreeMap::new();
        let tap_urls = manager_options.brew_taps().unwrap_or(&defaults);
        let formula_options = manager_options
            .brew_formula_options()
            .cloned()
            .unwrap_or_default();
        let mut repaired = self.repair_records(pkgs, opts)?;
        // a repaired keg still has to be rebuilt when its options differ
        repaired.retain(|request| built_as_requested(request, &formula_options));
        let remaining = pkgs
            .iter()
            .filter(|request| !repaired.contains(request))
            .cloned()
            .collect::<Vec<_>>();
        self.pour_all(&remaining, opts, tap_urls, &formula_options)
            .await
    }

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
        let defaults = BTreeMap::new();
        let tap_urls = manager_options.brew_taps().unwrap_or(&defaults);
        let formula_options = manager_options
            .brew_formula_options()
            .cloned()
            .unwrap_or_default();
        let mut repaired = self.repair_records(pkgs, opts)?;
        // a repaired keg still has to be rebuilt when its options differ
        repaired.retain(|request| built_as_requested(request, &formula_options));
        let remaining = pkgs
            .iter()
            .filter(|request| request.version.is_none() || !repaired.contains(request))
            .cloned()
            .collect::<Vec<_>>();
        self.pour_all(&remaining, opts, tap_urls, &formula_options)
            .await
    }
}

/// What the formula's current definition means for the installed keg.
fn formula_update(
    formula: &mise_brew_metadata::Formula,
    installed: &PackageState,
    keg_installed: impl Fn(&str, &str) -> bool,
) -> Result<PackageUpdate> {
    let version = formula.pkg_version()?;
    // a keg whose links need a repair does not count as installed, but is no
    // older for that
    let state = if installed.installed_version() == Some(version.as_str())
        || keg_installed(&formula.name, &version)
    {
        UpdateState::Current
    } else {
        UpdateState::Outdated
    };
    Ok(PackageUpdate::new(state, version))
}

/// Whether the installed keg has the options the config declares for it.
fn built_as_requested(
    request: &PackageRequest,
    formula_options: &BTreeMap<String, Vec<String>>,
) -> bool {
    let mut options = formula_options
        .get(crate::options::brew_formula_key(&request.name))
        .cloned()
        .unwrap_or_default();
    options.sort();
    options.dedup();
    pour::built_with(request_formula_name(&request.name), &options)
}

/// The tapped formula a keg was installed as, when its receipt names another
/// tap than the request: a formula whose tap moved it (`tap_migrations.json`)
/// is installed from the new tap, and status shows that name beside the one
/// the config asks for.
fn installed_from_other_tap(
    request_name: &str,
    formula_name: &str,
    receipt_tap: Option<String>,
) -> Option<String> {
    let requested_tap = crate::options::brew_tap_name(request_name)?;
    let tap = receipt_tap?;
    (!same_tap(&tap, requested_tap)).then(|| format!("{tap}/{formula_name}"))
}

/// Whether two tap names name one tap: Homebrew matches them in any case,
/// with or without the repository's `homebrew-` prefix.
fn same_tap(a: &str, b: &str) -> bool {
    let spelled = |tap: &str| {
        let tap = tap.to_lowercase();
        match tap.split_once('/') {
            Some((owner, repo)) => {
                format!("{owner}/{}", repo.strip_prefix("homebrew-").unwrap_or(repo))
            }
            None => tap,
        }
    };
    spelled(a) == spelled(b)
}

/// The name in `roots` (the requested formulae) that a tap moved to `rf`
/// (`tap_migrations.json`). A dependency can name it by another old name,
/// so the request is matched rather than taking the first one recorded.
fn moved_request<'a>(rf: &resolve::ResolvedFormula, roots: &'a [String]) -> Option<&'a str> {
    if !rf.on_request {
        return None;
    }
    roots
        .iter()
        .find(|root| {
            let root = resolve::tap_spelling(root);
            rf.moved_from
                .iter()
                .any(|from| resolve::tap_spelling(from) == root)
        })
        .map(String::as_str)
}

fn is_tapped_formula(name: &str) -> bool {
    crate::options::brew_tap_name(name).is_some()
}

fn tapped_formula_name(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

fn core_formula_name(name: &str) -> &str {
    match split_formula_name(name) {
        Some(("homebrew", "core", formula)) => formula,
        _ => name,
    }
}

/// Return the formula name used by active records for core and tapped requests.
fn request_formula_name(name: &str) -> &str {
    if is_tapped_formula(name) {
        tapped_formula_name(name)
    } else {
        core_formula_name(name)
    }
}

/// Classify the active keg while preserving version mismatch precedence over repair.
fn linked_package_state(
    requested: &Option<String>,
    linked: Option<(String, bool)>,
) -> PackageState {
    match linked {
        // a pin matches the keg version exactly or up to its revision suffix
        // ("17.5" matches keg "17.5_1")
        Some((version, _))
            if requested.as_ref().is_some_and(|requested| {
                version != *requested && !version.starts_with(&format!("{requested}_"))
            }) =>
        {
            PackageState::VersionMismatch { installed: version }
        }
        Some((version, true)) => PackageState::NeedsRepair { installed: version },
        Some((version, false)) => PackageState::Installed { version },
        None => PackageState::Missing,
    }
}

fn normalize_core_request(req: &PackageRequest) -> PackageRequest {
    let mut req = req.clone();
    req.name = core_formula_name(&req.name).to_string();
    req
}

fn split_formula_name(name: &str) -> Option<(&str, &str, &str)> {
    let mut parts = name.split('/');
    let owner = parts.next()?;
    let tap = parts.next()?;
    let formula = parts.next()?;
    if parts.next().is_some() || owner.is_empty() || tap.is_empty() || formula.is_empty() {
        None
    } else {
        Some((owner, tap, formula))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_formula_is_outdated_until_its_current_keg_is_installed() {
        use crate::updates::{PackageUpdate, UpdateState};
        let formula = serde_json::from_value(serde_json::json!({
            "name": "jq", "versions": {"stable": "1.8.1"}, "revision": 1
        }))
        .unwrap();
        let update = |keg: &str| {
            let state = PackageState::Installed {
                version: keg.to_string(),
            };
            super::formula_update(&formula, &state, |name, version| {
                name == "jq" && version == keg
            })
            .unwrap()
        };
        // the links of these need a repair, whatever else is wrong with them
        let repair = |state: fn(String) -> PackageState, keg: &str| {
            let update = super::formula_update(&formula, &state(keg.to_string()), |_, _| false);
            update.unwrap().state
        };
        for state in [
            |installed| PackageState::NeedsRepair { installed },
            |installed| PackageState::OptionsMismatch { installed },
            |installed| PackageState::VersionMismatch { installed },
        ] {
            assert_eq!(repair(state, "1.7"), UpdateState::Outdated);
            assert_eq!(repair(state, "1.8.1_1"), UpdateState::Current);
        }
        assert_eq!(update("1.7"), PackageUpdate::outdated("1.8.1_1"));
        assert_eq!(
            update("1.8.1_1"),
            PackageUpdate::new(UpdateState::Current, "1.8.1_1")
        );
    }

    #[test]
    fn package_counts_only_appear_in_multi_package_logs() {
        let line = |done, total, tty| super::package_completion("tip".into(), done, total, tty);
        assert_eq!(line(1, 3, false), "tip [1/3]");
        assert_eq!(line(3, 3, false), "tip [3/3]");
        assert_eq!(line(1, 1, false), "tip");
        assert_eq!(line(1, 3, true), "tip");
    }

    fn resolved_with_requirements(name: &str, requirements: &[&str]) -> resolve::ResolvedFormula {
        resolve::ResolvedFormula {
            formula: serde_json::from_value(serde_json::json!({
                "name": name,
                "tap": "acme/tools",
                "versions": {"stable": "1.0"},
                "unsupported_requirements": requirements,
            }))
            .unwrap(),
            tap_raw_base: None,
            tap_inferred: false,
            on_request: true,
            moved_from: vec![],
            dependencies: Default::default(),
        }
    }

    /// An up-to-date formula is not touched, so it must not warn; this is the
    /// no-op `upgrade` and its dry run.
    #[test]
    fn no_warning_when_every_formula_is_already_poured() {
        let closure = [resolved_with_requirements("splash", &["SplashRequirement"])];
        let to_pour = formulae_to_pour(&closure, |_, _| true).unwrap();
        assert!(to_pour.is_empty());
        assert!(unsupported_requirement_warnings(&to_pour).is_empty());
    }

    /// A formula that will be poured, or listed by a dry run, warns.
    #[test]
    fn warns_for_a_formula_that_needs_pouring() {
        let closure = [resolved_with_requirements("splash", &["SplashRequirement"])];
        let to_pour = formulae_to_pour(&closure, |_, _| false).unwrap();
        assert_eq!(
            unsupported_requirement_warnings(&to_pour),
            [
                "ignoring unsupported Homebrew requirement SplashRequirement in \
                 acme/tools/splash; it is not enforced"
            ]
        );
    }

    /// In a batch only the formulae that need work warn.
    #[test]
    fn warns_only_for_the_missing_formulae_in_a_batch() {
        let closure = [
            resolved_with_requirements("installed", &["InstalledRequirement"]),
            resolved_with_requirements("missing", &["MissingRequirement"]),
            resolved_with_requirements("plain", &[]),
        ];
        let to_pour = formulae_to_pour(&closure, |name, _| name == "installed").unwrap();
        let warnings = unsupported_requirement_warnings(&to_pour);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("MissingRequirement in acme/tools/missing"));
    }

    use super::*;

    #[test]
    fn test_tapped_formula_detection() {
        assert!(!is_tapped_formula("jq"));
        assert!(!is_tapped_formula("postgresql@17"));
        assert!(!is_tapped_formula("homebrew/core/jq"));
        assert!(is_tapped_formula("railwaycat/emacsmacport/emacs-mac"));
        assert_eq!(core_formula_name("homebrew/core/jq"), "jq");
        assert_eq!(core_formula_name("jq"), "jq");
        assert_eq!(
            tapped_formula_name("railwaycat/emacsmacport/emacs-mac"),
            "emacs-mac"
        );
    }

    #[test]
    fn version_mismatch_takes_precedence_over_record_repair() {
        assert_eq!(
            linked_package_state(&Some("2.0".to_string()), Some(("1.0".to_string(), true))),
            PackageState::VersionMismatch {
                installed: "1.0".to_string()
            }
        );
        assert_eq!(
            linked_package_state(&Some("1.0".to_string()), Some(("1.0_1".to_string(), true))),
            PackageState::NeedsRepair {
                installed: "1.0_1".to_string()
            }
        );
    }

    #[test]
    fn the_move_warning_names_the_request() {
        let mut moved = resolved_with_requirements("helper-ng", &[]);
        moved.formula.tap = Some("new/tools".to_string());
        // a dependency's spelling was recorded first
        moved.moved_from = vec![
            "dep/tools/helper".to_string(),
            "old/tools/helper".to_string(),
        ];
        let roots = ["Old/homebrew-Tools/helper".to_string()];
        assert_eq!(
            moved_request(&moved, &roots),
            Some("Old/homebrew-Tools/helper")
        );
        // asked for by its new name: no move to warn about
        assert_eq!(
            moved_request(&moved, &["new/tools/helper-ng".to_string()]),
            None
        );
        moved.on_request = false;
        assert_eq!(moved_request(&moved, &roots), None);
    }

    #[test]
    fn status_names_the_tap_a_moved_formula_was_installed_from() {
        let other = |request: &str, receipt_tap: Option<&str>| {
            installed_from_other_tap(request, "tart", receipt_tap.map(str::to_string))
        };
        assert_eq!(
            other("cirruslabs/cli/tart", Some("openai/tools")).as_deref(),
            Some("openai/tools/tart")
        );
        assert_eq!(other("cirruslabs/cli/tart", Some("cirruslabs/cli")), None);
        assert_eq!(other("CirrusLabs/CLI/tart", Some("cirruslabs/cli")), None);
        // a receipt without a tap, or a core request, names nothing
        assert_eq!(other("cirruslabs/cli/tart", None), None);
        assert_eq!(other("tart", Some("openai/tools")), None);
    }
}
