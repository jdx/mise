//! Import/prune helpers for declarative Homebrew bootstrap packages.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use jdx_err::{WrapErr, bail};
use serde::Deserialize;
use walkdir::WalkDir;

use super::{api, pour, prefix, resolve};
use crate::PackageRequest;
use jdx_err::Result;
use mise_ui::progress_report::SingleReport;
use mise_util::file;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledFormula {
    pub name: String,
    pub version: String,
    pub tap: Option<String>,
    pub installed_on_request: bool,
}

impl InstalledFormula {
    pub(crate) fn package_name(&self) -> String {
        match &self.tap {
            Some(tap) => format!("{tap}/{}", self.name),
            None => self.name.clone(),
        }
    }

    pub fn config_key(&self) -> String {
        format!("brew:{}", self.package_name())
    }

    pub fn tap_entry_with_urls(
        &self,
        configured_taps: &BTreeMap<String, String>,
    ) -> Result<Option<(String, String)>> {
        self.tap
            .as_ref()
            .map(|tap| {
                configured_taps
                    .get(tap)
                    .cloned()
                    .map(Ok)
                    .unwrap_or_else(|| default_tap_url(tap))
                    .map(|url| (tap.clone(), url))
            })
            .transpose()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PruneCandidate {
    pub name: String,
    pub version: String,
    pub keg: PathBuf,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PrunePlan {
    pub remove: Vec<PruneCandidate>,
}

impl PrunePlan {
    pub fn is_empty(&self) -> bool {
        self.remove.is_empty()
    }
}

#[derive(Debug, Default, Deserialize)]
struct InstallReceipt {
    #[serde(default)]
    homebrew_version: Option<String>,
    #[serde(default)]
    installed_on_request: Option<bool>,
    #[serde(default)]
    source: Option<ReceiptSource>,
    #[serde(default)]
    runtime_dependencies: Option<Vec<ReceiptDependency>>,
}

#[derive(Debug, Default, Deserialize)]
struct ReceiptDependency {
    #[serde(default)]
    full_name: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ReceiptSource {
    #[serde(default)]
    tap: Option<String>,
}

pub fn default_tap_url(tap: &str) -> Result<String> {
    let mut parts = tap.split('/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(owner), Some(repo), None) if !owner.is_empty() && !repo.is_empty() => {
            Ok(format!("https://github.com/{owner}/homebrew-{repo}.git"))
        }
        _ => bail!(
            "tap '{tap}' must be in <owner>/<repo> format; supply an explicit URL for non-standard taps"
        ),
    }
}

pub fn linked_formulae(include_all: bool) -> Result<Vec<InstalledFormula>> {
    let opt = prefix::prefix().join("opt");
    let mut formulae = BTreeMap::new();
    for entry in file::ls(&opt)? {
        if !entry
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink())
        {
            continue;
        }
        let Some(name) = entry
            .file_name()
            .and_then(|f| f.to_str())
            .map(str::to_string)
        else {
            continue;
        };
        let Some((version, keg)) = linked_keg(&entry) else {
            continue;
        };
        let rack = file::desymlink_path(&prefix::cellar().join(&name));
        if !keg.starts_with(rack) {
            continue;
        }
        let receipt = read_receipt(&keg)?;
        let installed_on_request = receipt
            .as_ref()
            .and_then(|r| r.installed_on_request)
            .unwrap_or(false);
        if !include_all && !installed_on_request {
            continue;
        }
        let tap = receipt
            .and_then(|r| r.source.and_then(|s| s.tap))
            .filter(|tap| tap != "homebrew/core");
        formulae.insert(
            name.clone(),
            InstalledFormula {
                name,
                version,
                tap,
                installed_on_request,
            },
        );
    }
    Ok(formulae.into_values().collect())
}

/// The brew packages one config declares, with the formula options that same
/// config selects for them.
pub type PruneGroup = (Vec<PackageRequest>, BTreeMap<String, Vec<String>>);

/// `groups` are resolved each with its own options, and `others` (packages no
/// config's options apply to, such as a cask's formula dependencies) with none;
/// what is kept is the union of the closures.
pub async fn prune_plan(
    others: &[PackageRequest],
    groups: &[PruneGroup],
    tap_urls: &BTreeMap<String, String>,
) -> Result<PrunePlan> {
    let mut keep = configured_package_closure(others, tap_urls, &BTreeMap::new()).await?;
    for (requests, formula_options) in groups {
        keep.extend(configured_package_closure(requests, tap_urls, formula_options).await?);
    }
    prune_plan_from_linked_formulae(&keep)
}

pub fn apply_prune_plan(plan: &PrunePlan, dry_run: bool) -> Result<()> {
    if dry_run {
        for candidate in &plan.remove {
            miseprintln!("remove brew:{}@{}", candidate.name, candidate.version);
        }
        return Ok(());
    }
    prefix::refuse_foreign_as_root()?;
    for candidate in &plan.remove {
        unlink_and_remove_keg(candidate)?;
    }
    prefix::setup_linux_runtime()?;
    Ok(())
}

/// Marks a keg a pour replaced, so that a later pour can still remove it if
/// this run does not. Without it, only the receipt of a keg mise poured would
/// tell it apart from one that is left to Homebrew.
const SUPERSEDED_MARKER: &str = ".mise-superseded";

pub(super) fn mark_replaced_keg(name: &str, previous: &str) {
    if env_is_set("HOMEBREW_NO_INSTALL_CLEANUP")
        || pour::linked_version(name).as_deref() == Some(previous)
    {
        return;
    }
    let keg = pour::keg_path(name, previous);
    if keg.is_dir()
        && let Err(err) = file::write(keg.join(SUPERSEDED_MARKER), "")
    {
        debug!(
            "brew: failed to mark {} as superseded: {err:#}",
            keg.display()
        );
    }
}

/// After a run's pours, remove the kegs they superseded, as the cleanup in
/// `brew upgrade` does. `poured` pairs each formula just installed with the
/// version its `opt` link pointed to before. A failure here is only a warning:
/// the new kegs are already installed and linked.
pub(super) fn remove_superseded_kegs(poured: &[(String, Option<String>)], pr: &dyn SingleReport) {
    if poured.is_empty() || env_is_set("HOMEBREW_NO_INSTALL_CLEANUP") {
        return;
    }
    let running = std::env::current_exe()
        .ok()
        .map(|exe| file::desymlink_path(&exe));
    let removed = pour::commit_lock(pr).and_then(|_lock| {
        let kegs = superseded_kegs(poured, running.as_deref())?;
        remove_unlinked_kegs(&kegs)
    });
    if let Err(err) = removed {
        warn!("brew: failed to remove superseded kegs: {err:#}");
    }
}

/// Does `HOMEBREW_NO_CLEANUP_FORMULAE` list this formula? It may be named
/// as Homebrew names it, by its full `owner/tap/name`, or by an alias.
pub(super) fn cleanup_excluded(formula: &api::Formula) -> bool {
    let list = mise_util::env::var("HOMEBREW_NO_CLEANUP_FORMULAE").unwrap_or_default();
    let tap = formula.tap.as_deref().unwrap_or("homebrew/core");
    list.split(',').map(str::trim).any(|entry| {
        let entry = entry
            .strip_prefix(tap)
            .and_then(|rest| rest.strip_prefix('/'))
            .unwrap_or(entry);
        formula.names().any(|name| name == entry)
    })
}

fn env_is_set(key: &str) -> bool {
    mise_util::env::var(key).is_ok_and(|value| !value.is_empty())
}

/// The kegs in each poured formula's rack that nothing uses any more: the one
/// the pour replaced, ones an earlier pour replaced but did not remove, and
/// older ones mise installed. Any other keg is left to Homebrew. Versions
/// are never ordered; `opt` says which keg is current.
fn superseded_kegs(
    poured: &[(String, Option<String>)],
    running: Option<&Path>,
) -> Result<Vec<PruneCandidate>> {
    let mut superseded = vec![];
    for (name, previous) in poured {
        let opt = prefix::prefix().join("opt").join(name);
        // without a working `opt` link there is no telling which keg is current
        let Some((_, current)) = linked_keg(&opt) else {
            continue;
        };
        // a keg stays while it is linked (`brew link --force` of a keg-only
        // formula) or pinned
        let in_use: Vec<PathBuf> = [
            prefix::linked_keg_record(name),
            prefix::prefix().join("var/homebrew/pinned").join(name),
        ]
        .iter()
        .filter_map(|record| linked_keg(record))
        .map(|(_, keg)| keg)
        .chain([current])
        .collect();
        for path in file::ls(&prefix::cellar().join(name))? {
            if !path.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                continue;
            }
            let Some(version) = path.file_name().and_then(|f| f.to_str()) else {
                continue;
            };
            // dot entries are staging directories
            if version.starts_with('.') || version.starts_with("HEAD") {
                continue;
            }
            let keg = file::desymlink_path(&path);
            if in_use.contains(&keg)
                // mise upgrading itself still needs its own files
                || running.is_some_and(|exe| exe.starts_with(&keg))
                // Homebrew's marker for a keg something still refers to
                || keg.join(".keepme").metadata().is_ok_and(|m| m.len() > 0)
            {
                continue;
            }
            let replaced = previous.as_deref() == Some(version);
            if replaced || keg.join(SUPERSEDED_MARKER).exists() || poured_by_mise(&keg) {
                superseded.push(PruneCandidate {
                    name: name.clone(),
                    version: version.to_string(),
                    keg,
                });
            }
        }
    }
    Ok(superseded)
}

fn poured_by_mise(keg: &Path) -> bool {
    read_receipt(keg)
        .ok()
        .flatten()
        .and_then(|receipt| receipt.homebrew_version)
        .is_some_and(|version| version.ends_with("(mise)"))
}

/// Remove superseded kegs along with the prefix links that still lead into
/// them, such as a command the new version no longer ships.
fn remove_unlinked_kegs(candidates: &[PruneCandidate]) -> Result<()> {
    if candidates.is_empty() {
        return Ok(());
    }
    let prefix_path = prefix::prefix();
    repoint_opt_aliases(candidates)?;
    let kegs: Vec<PathBuf> = candidates
        .iter()
        .map(|c| c.keg.canonicalize())
        .collect::<std::io::Result<_>>()?;
    // walk the prefix once, however many kegs there are
    let mut stale = vec![];
    for dir in pour::LINK_DIRS {
        let root = prefix_path.join(dir);
        if !root.exists() {
            continue;
        }
        for entry in WalkDir::new(&root).follow_links(false) {
            let entry = entry?;
            if !entry.file_type().is_symlink() {
                continue;
            }
            // either the link itself leads into a keg, or it gets there
            // through other links
            let end = entry.path().canonicalize().ok();
            if candidates
                .iter()
                .any(|c| symlink_points_into(entry.path(), &c.keg))
                || end.is_some_and(|end| kegs.iter().any(|keg| end.starts_with(keg)))
            {
                stale.push(entry.into_path());
            }
        }
    }
    // only once every chain has been followed to its end
    for link in stale {
        file::remove_file(&link)?;
        remove_empty_parents(&link, &prefix_path)?;
    }
    for candidate in candidates {
        file::remove_all(&candidate.keg)?;
        info!(
            "brew: removed superseded {} {}",
            candidate.name, candidate.version
        );
    }
    Ok(())
}

/// Homebrew also gives a keg `opt` links under its aliases and old names.
/// Move those that lead to a superseded keg on to the current one.
fn repoint_opt_aliases(candidates: &[PruneCandidate]) -> Result<()> {
    let opt = prefix::prefix().join("opt");
    for link in file::ls(&opt)? {
        let Some((_, target)) = linked_keg(&link) else {
            continue;
        };
        let Some(candidate) = candidates.iter().find(|c| c.keg == target) else {
            continue;
        };
        let Some((current, _)) = linked_keg(&opt.join(&candidate.name)) else {
            continue;
        };
        // replaces the link atomically, so a failure leaves the old one
        file::make_symlink(
            &Path::new("../Cellar").join(&candidate.name).join(current),
            &link,
        )?;
    }
    Ok(())
}

async fn configured_package_closure(
    configured: &[PackageRequest],
    tap_urls: &BTreeMap<String, String>,
    formula_options: &BTreeMap<String, Vec<String>>,
) -> Result<HashSet<String>> {
    if configured.is_empty() {
        return Ok(HashSet::new());
    }
    let mut keep = HashSet::new();
    for rf in resolve::resolve_closure_with_taps(
        configured,
        tap_urls,
        // the options decide a tap formula's option-gated dependencies
        formula_options,
        resolve::MetadataRuby::Available,
        resolve::ClosurePurpose::Keep,
    )
    .await?
    .formulae
    {
        keep.extend(kept_identities(&rf, |name, version| {
            pour::keg_installed(name, version).then(|| pour::linked_tap(name).unwrap_or_default())
        }));
    }
    Ok(keep)
}

/// The installed identities that a configured formula keeps. `linked_tap`
/// gives the tap of the keg linked under a name when that keg is the given
/// version (empty when its receipt names none).
fn kept_identities(
    rf: &resolve::ResolvedFormula,
    linked_tap: impl Fn(&str, &str) -> Option<String>,
) -> Vec<String> {
    let mut kept = vec![formula_package_name(&rf.formula)];
    // An install takes a keg of the resolved version as installed, whatever
    // tap poured it (such as the tap that moved this formula), so prune keeps
    // that keg too.
    if let Ok(version) = rf.formula.pkg_version()
        && let Some(tap) = linked_tap(&rf.formula.name, &version)
    {
        kept.push(match tap.as_str() {
            "" | "homebrew/core" => rf.formula.name.clone(),
            tap => format!("{tap}/{}", rf.formula.name),
        });
    }
    // Older mise wrote a core receipt when tap metadata omitted the tap.
    // Keep that short identity as well as the new qualified identity.
    if rf.tap_inferred {
        kept.push(rf.formula.name.clone());
    }
    // A formula its tap moved (`tap_migrations.json`) can still be linked
    // from a keg the old tap installed. That keg is what the config has until
    // an apply replaces it, so it is kept, and so are its receipt's
    // dependencies.
    for moved_from in &rf.moved_from {
        kept.push(moved_from.clone());
        kept.push(resolve::tap_spelling(moved_from));
    }
    kept
}

/// The formulae a kept, installed formula still links against. An installed
/// keg keeps the dependencies it was built with, and those can lag the
/// formula's current dependency list, so the receipt is the source of truth,
/// as it is for `brew autoremove`.
fn keep_receipt_dependencies(
    formulae: &[InstalledFormula],
    keep: &HashSet<String>,
) -> Result<HashSet<String>> {
    let mut kept = keep.clone();
    let mut queue: Vec<&InstalledFormula> = formulae
        .iter()
        .filter(|f| kept.contains(&f.package_name()))
        .collect();
    while let Some(formula) = queue.pop() {
        let keg = file::desymlink_path(&pour::keg_path(&formula.name, &formula.version));
        let Some(receipt) = read_receipt(&keg)? else {
            continue;
        };
        for full_name in receipt
            .runtime_dependencies
            .iter()
            .flatten()
            .filter_map(|dep| dep.full_name.as_deref())
        {
            // A receipt names a tap formula by its full name and a core one by
            // its short name, which is also how `package_name` spells them.
            let identity = full_name
                .strip_prefix("homebrew/core/")
                .unwrap_or(full_name);
            // Temporary: guarded by `remove_by!` id `legacy-brew-receipt-tap-names`
            // in src/migrate.rs.
            // Receipts written by older mise name a tap formula by its short
            // name, so a bare name matches by name; a qualified one, including an
            // explicit `homebrew/core/` one, must match the installed identity
            // exactly (a core formula's identity is its bare name).
            let qualified = identity.contains('/') || identity.len() != full_name.len();
            let matches = |f: &InstalledFormula| {
                if qualified {
                    f.package_name() == identity
                } else {
                    f.name == identity
                }
            };
            for dep in formulae.iter().filter(|f| matches(f)) {
                if kept.insert(dep.package_name()) {
                    queue.push(dep);
                }
            }
        }
    }
    Ok(kept)
}

fn prune_plan_from_linked_formulae(keep: &HashSet<String>) -> Result<PrunePlan> {
    let mut plan = PrunePlan::default();
    let formulae = linked_formulae(true)?;
    let keep = keep_receipt_dependencies(&formulae, keep)?;
    for formula in formulae {
        if keep.contains(&formula.package_name()) {
            continue;
        }
        let keg = file::desymlink_path(&pour::keg_path(&formula.name, &formula.version));
        if keg.is_dir() {
            plan.remove.push(PruneCandidate {
                name: formula.name,
                version: formula.version,
                keg,
            });
        }
    }
    Ok(plan)
}

pub(super) fn formula_package_name(formula: &api::Formula) -> String {
    match formula.tap.as_deref().filter(|tap| *tap != "homebrew/core") {
        Some(tap) => format!("{tap}/{}", formula.name),
        None => formula.name.clone(),
    }
}

/// The short names of the runtime dependencies a keg's receipt records, as
/// Homebrew reads them for an installed formula. `None` when the keg has no
/// readable receipt, or one without the list.
pub(super) fn receipt_dependency_names(keg: &Path) -> Option<HashSet<String>> {
    let receipt = read_receipt(keg).ok()??;
    Some(
        receipt
            .runtime_dependencies?
            .into_iter()
            .filter_map(|dep| dep.full_name)
            .map(|name| name.rsplit('/').next().unwrap_or_default().to_string())
            .collect(),
    )
}

fn read_receipt(keg: &Path) -> Result<Option<InstallReceipt>> {
    let path = keg.join("INSTALL_RECEIPT.json");
    if !path.exists() {
        return Ok(None);
    }
    let body = file::read_to_string(&path)?;
    serde_json::from_str(&body)
        .map(Some)
        .wrap_err_with(|| format!("failed to parse {}", path.display()))
}

fn linked_keg(opt_link: &Path) -> Option<(String, PathBuf)> {
    let target = std::fs::read_link(opt_link).ok()?;
    let target = if target.is_absolute() {
        target
    } else {
        opt_link.parent()?.join(target)
    };
    let keg = file::desymlink_path(&target);
    if !keg.is_dir() {
        return None;
    }
    let version = keg.file_name()?.to_string_lossy().to_string();
    Some((version, keg))
}

fn unlink_and_remove_keg(candidate: &PruneCandidate) -> Result<()> {
    let links = links_into_keg(&candidate.name, &candidate.keg)?;
    let prefix_path = prefix::prefix();
    for link in links {
        std::fs::remove_file(&link)
            .wrap_err_with(|| format!("failed rm: {}", file::display_path(&link)))?;
        let linked_dir = prefix::linked_keg_record(&candidate.name)
            .parent()
            .unwrap()
            .to_path_buf();
        let stop = if link.parent() == Some(linked_dir.as_path()) {
            &linked_dir
        } else {
            &prefix_path
        };
        remove_empty_parents(&link, stop)?;
    }
    file::remove_all(&candidate.keg)?;
    let rack = prefix::cellar().join(&candidate.name);
    file::remove_dir(&rack)?;
    Ok(())
}

/// Remove the prefix links into a rebuilt keg whose files it no longer ships.
pub(super) fn remove_dangling_links(name: &str, keg: &Path) -> Result<()> {
    let prefix_path = prefix::prefix();
    for link in links_into_keg(name, keg)? {
        if !link.exists() {
            file::remove_file(&link)?;
            remove_empty_parents(&link, &prefix_path)?;
        }
    }
    Ok(())
}

/// Unlink a keg from the prefix, keeping its `opt/<name>` link.
pub(super) fn remove_public_links(name: &str, keg: &Path) -> Result<()> {
    let prefix_path = prefix::prefix();
    let opt = prefix_path.join("opt").join(name);
    for link in links_into_keg(name, keg)? {
        if link != opt {
            file::remove_file(&link)?;
            remove_empty_parents(&link, &prefix_path)?;
        }
    }
    Ok(())
}

fn links_into_keg(name: &str, keg: &Path) -> Result<Vec<PathBuf>> {
    let prefix_path = prefix::prefix();
    let mut links = BTreeSet::new();
    let opt = prefix_path.join("opt").join(name);
    if symlink_points_into(&opt, keg) {
        links.insert(opt);
    }
    let linked = prefix::linked_keg_record(name);
    if symlink_points_into(&linked, keg) {
        links.insert(linked);
    }
    for dir in pour::LINK_DIRS {
        let root = prefix_path.join(dir);
        if !root.exists() {
            continue;
        }
        for entry in WalkDir::new(&root).follow_links(false) {
            let entry = entry?;
            if entry.file_type().is_symlink() && symlink_points_into(entry.path(), keg) {
                links.insert(entry.path().to_path_buf());
            }
        }
    }
    Ok(links.into_iter().collect())
}

fn symlink_points_into(link: &Path, keg: &Path) -> bool {
    if !link
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink())
    {
        return false;
    }
    let Ok(target) = std::fs::read_link(link) else {
        return false;
    };
    // resolve one hop only, like link_keg's ownership checks — a Cellar
    // dylib alias is itself a relative symlink, and chasing the chain
    // resolved it against the CWD, leaving such links behind as dangling
    let target =
        pour::lexical_normalize(&link.parent().unwrap_or_else(|| Path::new("/")).join(target));
    // canonicalize the parent only, for path spelling (/var -> /private/var);
    // the final component must stay unresolved
    let resolved = match (target.parent(), target.file_name()) {
        (Some(dir), Some(name)) => canonicalize_existing(dir).join(name),
        _ => target.clone(),
    };
    resolved.starts_with(file::desymlink_path(keg))
}

/// `dir` with its deepest existing ancestor canonicalized. A rebuild can drop
/// whole directories, and their links must still be recognized.
fn canonicalize_existing(dir: &Path) -> PathBuf {
    dir.ancestors()
        .find_map(|ancestor| {
            let real = std::fs::canonicalize(ancestor).ok()?;
            Some(real.join(dir.strip_prefix(ancestor).ok()?))
        })
        .unwrap_or_else(|| dir.to_path_buf())
}

fn remove_empty_parents(path: &Path, stop: &Path) -> Result<()> {
    let mut current = path.parent();
    while let Some(dir) = current {
        if dir == stop || dir.parent() == Some(stop) || !dir.starts_with(stop) {
            break;
        }
        file::remove_dir(dir)?;
        if dir.exists() {
            break;
        }
        current = dir.parent();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[test]
    fn a_moved_formula_keeps_the_keg_its_old_tap_installed() {
        let rf = resolve::ResolvedFormula {
            formula: serde_json::from_value(serde_json::json!({
                "name": "tart", "tap": "openai/tools", "versions": {"stable": "1.0"},
            }))
            .unwrap(),
            tap_raw_base: None,
            tap_inferred: false,
            on_request: true,
            moved_from: vec!["CirrusLabs/homebrew-cli/tart".to_string()],
            dependencies: Default::default(),
        };
        assert_eq!(
            kept_identities(&rf, |_, _| None),
            [
                "openai/tools/tart",
                "CirrusLabs/homebrew-cli/tart",
                "cirruslabs/cli/tart"
            ]
        );
        // the config names the new tap, and the old tap's keg of the same
        // version is what an install keeps
        let rf = resolve::ResolvedFormula {
            moved_from: vec![],
            ..rf
        };
        assert_eq!(
            kept_identities(&rf, |name, version| {
                (name == "tart" && version == "1.0").then(|| "cirruslabs/cli".to_string())
            }),
            ["openai/tools/tart", "cirruslabs/cli/tart"]
        );
        assert_eq!(
            kept_identities(&rf, |_, _| Some(String::new())),
            ["openai/tools/tart", "tart"]
        );
    }

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct BrewPrefixGuard {
        previous: Option<String>,
    }

    impl BrewPrefixGuard {
        fn set(prefix: &Path) -> Self {
            let previous = mise_util::env::var("MISE_SYSTEM_BREW_PREFIX").ok();
            mise_util::env::set_var("MISE_SYSTEM_BREW_PREFIX", prefix);
            Self { previous }
        }
    }

    impl Drop for BrewPrefixGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(previous) => mise_util::env::set_var("MISE_SYSTEM_BREW_PREFIX", previous),
                None => mise_util::env::remove_var("MISE_SYSTEM_BREW_PREFIX"),
            }
        }
    }

    /// Sets or clears a variable for one test, restoring it afterwards. Hold
    /// `ENV_LOCK` while one is alive.
    struct EnvGuard {
        key: &'static str,
        previous: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: Option<&str>) -> Self {
            let previous = mise_util::env::var(key).ok();
            match value {
                Some(value) => mise_util::env::set_var(key, value),
                None => mise_util::env::remove_var(key),
            }
            Self { key, previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(previous) => mise_util::env::set_var(self.key, previous),
                None => mise_util::env::remove_var(self.key),
            }
        }
    }

    fn write_keg(prefix: &Path, name: &str, version: &str, receipt: &str) -> Result<PathBuf> {
        let keg = prefix.join("Cellar").join(name).join(version);
        file::create_dir_all(keg.join("bin"))?;
        file::write(keg.join("bin").join(name), "")?;
        file::write(keg.join("INSTALL_RECEIPT.json"), receipt)?;
        let opt = prefix.join("opt");
        file::create_dir_all(&opt)?;
        let opt_target = Path::new("../Cellar").join(name).join(version);
        let opt_link = opt.join(name);
        file::make_symlink(&opt_target, &opt_link)?;
        let bin = prefix.join("bin");
        file::create_dir_all(&bin)?;
        let bin_target = Path::new("../Cellar")
            .join(name)
            .join(version)
            .join("bin")
            .join(name);
        let bin_link = bin.join(name);
        file::make_symlink(&bin_target, &bin_link)?;
        Ok(file::desymlink_path(&keg))
    }

    fn write_linked_record(prefix: &Path, name: &str, version: &str) -> Result<()> {
        let linked = prefix.join("var/homebrew/linked");
        file::create_dir_all(&linked)?;
        file::make_symlink(
            &Path::new("../../../Cellar").join(name).join(version),
            &linked.join(name),
        )?;
        Ok(())
    }

    #[test]
    fn linked_formulae_default_keeps_only_requested_formulae() -> Result<()> {
        let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
        let tmp = tempfile::tempdir()?;
        let _guard = BrewPrefixGuard::set(tmp.path());
        write_keg(
            tmp.path(),
            "jq",
            "1.7",
            r#"{"installed_on_request":true,"source":{"tap":"homebrew/core"}}"#,
        )?;
        write_keg(
            tmp.path(),
            "onigmo",
            "6.2.0",
            r#"{"installed_on_request":false,"source":{"tap":"homebrew/core"}}"#,
        )?;

        assert_eq!(
            linked_formulae(false)?,
            vec![InstalledFormula {
                name: "jq".to_string(),
                version: "1.7".to_string(),
                tap: None,
                installed_on_request: true,
            }]
        );
        assert_eq!(linked_formulae(true)?.len(), 2);
        Ok(())
    }

    #[test]
    fn linked_formulae_infers_tapped_config_entries() -> Result<()> {
        let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
        let tmp = tempfile::tempdir()?;
        let _guard = BrewPrefixGuard::set(tmp.path());
        write_keg(
            tmp.path(),
            "widget",
            "1.0.0",
            r#"{"installed_on_request":true,"source":{"tap":"acme/tools"}}"#,
        )?;

        let formula = linked_formulae(false)?.pop().unwrap();
        assert_eq!(formula.config_key(), "brew:acme/tools/widget");
        assert_eq!(
            formula.tap_entry_with_urls(&BTreeMap::new())?,
            Some((
                "acme/tools".to_string(),
                "https://github.com/acme/homebrew-tools.git".to_string(),
            ))
        );
        assert_eq!(
            formula.tap_entry_with_urls(&BTreeMap::from([(
                "acme/tools".to_string(),
                "https://brew.example.com/acme/tools.git".to_string(),
            )]))?,
            Some((
                "acme/tools".to_string(),
                "https://brew.example.com/acme/tools.git".to_string(),
            ))
        );
        Ok(())
    }

    #[test]
    fn prune_plan_removes_unconfigured_linked_formulae() -> Result<()> {
        let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
        let tmp = tempfile::tempdir()?;
        let _guard = BrewPrefixGuard::set(tmp.path());
        write_keg(
            tmp.path(),
            "keep",
            "1.0.0",
            r#"{"installed_on_request":true,"source":{"tap":"homebrew/core"}}"#,
        )?;
        let remove = write_keg(
            tmp.path(),
            "remove",
            "2.0.0",
            r#"{"installed_on_request":true,"source":{"tap":"homebrew/core"}}"#,
        )?;
        let keep = HashSet::from(["keep".to_string()]);

        assert_eq!(
            prune_plan_from_linked_formulae(&keep)?,
            PrunePlan {
                remove: vec![PruneCandidate {
                    name: "remove".to_string(),
                    version: "2.0.0".to_string(),
                    keg: remove,
                }],
            }
        );
        Ok(())
    }

    #[test]
    fn prune_plan_uses_tap_qualified_keep_keys() -> Result<()> {
        let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
        let keep = HashSet::from(["acme/tools/widget".to_string()]);

        {
            let tmp = tempfile::tempdir()?;
            let _guard = BrewPrefixGuard::set(tmp.path());
            let core_widget = write_keg(
                tmp.path(),
                "widget",
                "1.0.0",
                r#"{"installed_on_request":true,"source":{"tap":"homebrew/core"}}"#,
            )?;

            assert_eq!(
                prune_plan_from_linked_formulae(&keep)?,
                PrunePlan {
                    remove: vec![PruneCandidate {
                        name: "widget".to_string(),
                        version: "1.0.0".to_string(),
                        keg: core_widget,
                    }],
                }
            );
        }

        {
            let tmp = tempfile::tempdir()?;
            let _guard = BrewPrefixGuard::set(tmp.path());
            write_keg(
                tmp.path(),
                "widget",
                "1.0.0",
                r#"{"installed_on_request":true,"source":{"tap":"acme/tools"}}"#,
            )?;

            assert_eq!(
                prune_plan_from_linked_formulae(&keep)?,
                PrunePlan { remove: vec![] }
            );
        }

        Ok(())
    }

    #[test]
    fn prune_plan_removes_formulae_only_needed_by_unconfigured_roots() -> Result<()> {
        let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
        let tmp = tempfile::tempdir()?;
        let _guard = BrewPrefixGuard::set(tmp.path());
        let readline = write_keg(
            tmp.path(),
            "readline",
            "8.2.0",
            r#"{"installed_on_request":false,"source":{"tap":"homebrew/core"}}"#,
        )?;
        let unused = write_keg(
            tmp.path(),
            "unused",
            "1.0.0",
            r#"{"installed_on_request":false,"source":{"tap":"homebrew/core"}}"#,
        )?;
        let external = write_keg(
            tmp.path(),
            "external",
            "2.0.0",
            r#"{"installed_on_request":true,"source":{"tap":"homebrew/core"},"runtime_dependencies":[{"full_name":"readline"}]}"#,
        )?;

        assert_eq!(
            prune_plan_from_linked_formulae(&HashSet::new())?,
            PrunePlan {
                remove: vec![
                    PruneCandidate {
                        name: "external".to_string(),
                        version: "2.0.0".to_string(),
                        keg: external,
                    },
                    PruneCandidate {
                        name: "readline".to_string(),
                        version: "8.2.0".to_string(),
                        keg: readline,
                    },
                    PruneCandidate {
                        name: "unused".to_string(),
                        version: "1.0.0".to_string(),
                        keg: unused,
                    }
                ],
            }
        );
        Ok(())
    }

    #[test]
    fn prune_plan_keeps_receipt_dependencies_of_kept_formulae() -> Result<()> {
        let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
        let tmp = tempfile::tempdir()?;
        let _guard = BrewPrefixGuard::set(tmp.path());
        write_keg(
            tmp.path(),
            "wp-cli",
            "2.0.0",
            r#"{"installed_on_request":true,"source":{"tap":"homebrew/core"},"runtime_dependencies":[{"full_name":"icu4c@77"}]}"#,
        )?;
        write_keg(
            tmp.path(),
            "icu4c@77",
            "77.1",
            r#"{"installed_on_request":false,"source":{"tap":"homebrew/core"},"runtime_dependencies":[{"full_name":"zlib"}]}"#,
        )?;
        write_keg(
            tmp.path(),
            "zlib",
            "1.3",
            r#"{"installed_on_request":false,"source":{"tap":"homebrew/core"}}"#,
        )?;
        let unused = write_keg(
            tmp.path(),
            "unused",
            "1.0.0",
            r#"{"installed_on_request":false,"source":{"tap":"homebrew/core"}}"#,
        )?;
        let keep = HashSet::from(["wp-cli".to_string()]);

        assert_eq!(
            prune_plan_from_linked_formulae(&keep)?,
            PrunePlan {
                remove: vec![PruneCandidate {
                    name: "unused".to_string(),
                    version: "1.0.0".to_string(),
                    keg: unused,
                }],
            }
        );
        Ok(())
    }

    #[test]
    fn prune_plan_does_not_keep_a_core_formula_for_a_tap_receipt_dependency() -> Result<()> {
        let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
        let tmp = tempfile::tempdir()?;
        let _guard = BrewPrefixGuard::set(tmp.path());
        write_keg(
            tmp.path(),
            "app",
            "1.0.0",
            r#"{"installed_on_request":true,"source":{"tap":"homebrew/core"},"runtime_dependencies":[{"full_name":"acme/tools/widget"}]}"#,
        )?;
        let widget = write_keg(
            tmp.path(),
            "widget",
            "2.0.0",
            r#"{"installed_on_request":false,"source":{"tap":"homebrew/core"}}"#,
        )?;
        let keep = HashSet::from(["app".to_string()]);

        assert_eq!(
            prune_plan_from_linked_formulae(&keep)?,
            PrunePlan {
                remove: vec![PruneCandidate {
                    name: "widget".to_string(),
                    version: "2.0.0".to_string(),
                    keg: widget,
                }],
            }
        );
        Ok(())
    }

    #[test]
    fn prune_plan_does_not_keep_a_tap_formula_for_a_core_receipt_dependency() -> Result<()> {
        let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
        let tmp = tempfile::tempdir()?;
        let _guard = BrewPrefixGuard::set(tmp.path());
        write_keg(
            tmp.path(),
            "app",
            "1.0.0",
            r#"{"installed_on_request":true,"source":{"tap":"homebrew/core"},"runtime_dependencies":[{"full_name":"homebrew/core/widget"}]}"#,
        )?;
        let widget = write_keg(
            tmp.path(),
            "widget",
            "2.0.0",
            r#"{"installed_on_request":false,"source":{"tap":"acme/tools"}}"#,
        )?;
        let keep = HashSet::from(["app".to_string()]);

        assert_eq!(
            prune_plan_from_linked_formulae(&keep)?,
            PrunePlan {
                remove: vec![PruneCandidate {
                    name: "widget".to_string(),
                    version: "2.0.0".to_string(),
                    keg: widget,
                }],
            }
        );
        Ok(())
    }

    #[test]
    fn unlink_and_remove_keg_removes_links_and_keg() -> Result<()> {
        let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
        let tmp = tempfile::tempdir()?;
        let _guard = BrewPrefixGuard::set(tmp.path());
        let keg = write_keg(
            tmp.path(),
            "jq",
            "1.7",
            r#"{"installed_on_request":true,"source":{"tap":"homebrew/core"}}"#,
        )?;
        let candidate = PruneCandidate {
            name: "jq".to_string(),
            version: "1.7".to_string(),
            keg: keg.clone(),
        };
        write_linked_record(tmp.path(), "jq", "1.7")?;

        unlink_and_remove_keg(&candidate)?;

        assert!(!tmp.path().join("bin").join("jq").exists());
        assert!(!tmp.path().join("opt").join("jq").exists());
        assert!(
            tmp.path()
                .join("var/homebrew/linked/jq")
                .symlink_metadata()
                .is_err()
        );
        assert!(tmp.path().join("bin").exists());
        assert!(tmp.path().join("opt").exists());
        assert!(!keg.exists());
        assert!(!tmp.path().join("Cellar").join("jq").exists());
        Ok(())
    }

    /// a prefix link to a Cellar dylib alias resolves through a relative
    /// symlink chain and must still be removed, not left dangling
    #[test]
    fn unlink_and_remove_keg_removes_dylib_alias_links() -> Result<()> {
        let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
        let tmp = tempfile::tempdir()?;
        let _guard = BrewPrefixGuard::set(tmp.path());
        let keg = write_keg(
            tmp.path(),
            "foo",
            "1.0",
            r#"{"installed_on_request":true,"source":{"tap":"homebrew/core"}}"#,
        )?;
        file::create_dir_all(keg.join("lib"))?;
        file::write(keg.join("lib").join("libfoo.1.dylib"), "")?;
        file::make_symlink(
            Path::new("libfoo.1.dylib"),
            &keg.join("lib").join("libfoo.dylib"),
        )?;
        let lib = tmp.path().join("lib");
        file::create_dir_all(&lib)?;
        for name in ["libfoo.1.dylib", "libfoo.dylib"] {
            file::make_symlink(
                &Path::new("../Cellar/foo/1.0/lib").join(name),
                &lib.join(name),
            )?;
        }
        let candidate = PruneCandidate {
            name: "foo".to_string(),
            version: "1.0".to_string(),
            keg: keg.clone(),
        };

        unlink_and_remove_keg(&candidate)?;

        assert!(lib.join("libfoo.1.dylib").symlink_metadata().is_err());
        assert!(lib.join("libfoo.dylib").symlink_metadata().is_err());
        assert!(!keg.exists());
        Ok(())
    }

    const MISE_RECEIPT: &str = r#"{"homebrew_version":"5.1.15 (mise)"}"#;
    const BREW_RECEIPT: &str = r#"{"homebrew_version":"6.0.20"}"#;

    /// Kegs of one formula, the last of them current.
    fn write_rack(prefix: &Path, name: &str, kegs: &[(&str, &str)]) -> Result<()> {
        for (version, receipt) in kegs {
            for link in [prefix.join("opt").join(name), prefix.join("bin").join(name)] {
                if link.symlink_metadata().is_ok() {
                    file::remove_file(&link)?;
                }
            }
            write_keg(prefix, name, version, receipt)?;
        }
        Ok(())
    }

    fn versions(kegs: &[PruneCandidate]) -> BTreeSet<&str> {
        kegs.iter().map(|k| k.version.as_str()).collect()
    }

    #[test]
    fn superseded_kegs_are_the_replaced_one_and_mise_leftovers() -> Result<()> {
        let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
        let tmp = tempfile::tempdir()?;
        let _guard = BrewPrefixGuard::set(tmp.path());
        write_rack(
            tmp.path(),
            "jq",
            &[
                ("brew-old", BREW_RECEIPT),
                ("mise-old", MISE_RECEIPT),
                ("previous", BREW_RECEIPT),
                ("HEAD-abc", MISE_RECEIPT),
                (".mise-extract-1", MISE_RECEIPT),
                ("current", MISE_RECEIPT),
            ],
        )?;

        let poured = [("jq".to_string(), Some("previous".to_string()))];
        assert_eq!(
            versions(&superseded_kegs(&poured, None)?),
            BTreeSet::from(["mise-old", "previous"])
        );

        // without `opt` nothing says which keg is current
        file::remove_file(tmp.path().join("opt/jq"))?;
        assert!(superseded_kegs(&poured, None)?.is_empty());
        Ok(())
    }

    #[test]
    fn superseded_kegs_keeps_kegs_in_use() -> Result<()> {
        let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
        let tmp = tempfile::tempdir()?;
        let _guard = BrewPrefixGuard::set(tmp.path());
        write_rack(
            tmp.path(),
            "jq",
            &[
                ("linked", MISE_RECEIPT),
                ("pinned", MISE_RECEIPT),
                ("running", MISE_RECEIPT),
                ("keepme", MISE_RECEIPT),
                ("current", MISE_RECEIPT),
            ],
        )?;
        write_linked_record(tmp.path(), "jq", "linked")?;
        let pinned = tmp.path().join("var/homebrew/pinned");
        file::create_dir_all(&pinned)?;
        file::make_symlink(Path::new("../../../Cellar/jq/pinned"), &pinned.join("jq"))?;
        let rack = tmp.path().join("Cellar/jq");
        file::write(rack.join("keepme/.keepme"), "/some/ref\n")?;
        let running = file::desymlink_path(&rack.join("running/bin/jq"));

        let poured = [("jq".to_string(), None)];
        assert!(superseded_kegs(&poured, Some(&running))?.is_empty());
        Ok(())
    }

    #[test]
    fn a_replaced_homebrew_keg_stays_eligible_for_a_later_pour() -> Result<()> {
        let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
        let tmp = tempfile::tempdir()?;
        let _guard = BrewPrefixGuard::set(tmp.path());
        let _cleanup = EnvGuard::set("HOMEBREW_NO_INSTALL_CLEANUP", None);
        write_rack(
            tmp.path(),
            "jq",
            &[("1.0", BREW_RECEIPT), ("2.0", MISE_RECEIPT)],
        )?;

        // a run that replaced 1.0 but removed nothing
        mark_replaced_keg("jq", "1.0");

        let later = [("jq".to_string(), Some("2.0".to_string()))];
        assert_eq!(
            versions(&superseded_kegs(&later, None)?),
            BTreeSet::from(["1.0"])
        );
        Ok(())
    }

    #[test]
    fn a_replaced_keg_survives_a_commit_lock_failure_and_goes_later() -> Result<()> {
        let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
        let tmp = tempfile::tempdir()?;
        let _guard = BrewPrefixGuard::set(tmp.path());
        let _cleanup = EnvGuard::set("HOMEBREW_NO_INSTALL_CLEANUP", None);
        write_rack(
            tmp.path(),
            "jq",
            &[("1.0", BREW_RECEIPT), ("2.0", MISE_RECEIPT)],
        )?;
        mark_replaced_keg("jq", "1.0");
        // a file where the lock directory belongs makes taking the lock fail
        let locks = tmp.path().join("var/homebrew/locks");
        file::create_dir_all(locks.parent().unwrap())?;
        file::write(&locks, "")?;
        let report = mise_ui::progress_report::QuietReport::new();
        let old = tmp.path().join("Cellar/jq/1.0");

        remove_superseded_kegs(&[("jq".to_string(), Some("1.0".to_string()))], &report);
        assert!(old.exists());

        file::remove_file(&locks)?;
        remove_superseded_kegs(&[("jq".to_string(), Some("2.0".to_string()))], &report);
        assert!(!old.exists());
        Ok(())
    }

    #[test]
    fn remove_superseded_kegs_removes_the_old_keg_and_its_leftover_links() -> Result<()> {
        let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
        let tmp = tempfile::tempdir()?;
        let _guard = BrewPrefixGuard::set(tmp.path());
        // the user's own opt-outs must not reach the test
        let _cleanup = EnvGuard::set("HOMEBREW_NO_INSTALL_CLEANUP", None);
        write_rack(
            tmp.path(),
            "jq",
            &[("1.0", MISE_RECEIPT), ("2.0", MISE_RECEIPT)],
        )?;
        // a command only the old version shipped
        let rack = tmp.path().join("Cellar/jq");
        file::write(rack.join("1.0/bin/gone"), "")?;
        let gone = tmp.path().join("bin/gone");
        file::make_symlink(Path::new("../Cellar/jq/1.0/bin/gone"), &gone)?;
        // and a link that reaches it through that one
        let chained = tmp.path().join("bin/chained");
        file::make_symlink(Path::new("gone"), &chained)?;
        // an `opt` link Homebrew made for an alias of the formula
        let alias = tmp.path().join("opt/jq-alias");
        file::make_symlink(Path::new("../Cellar/jq/1.0"), &alias)?;

        remove_superseded_kegs(
            &[("jq".to_string(), Some("1.0".to_string()))],
            &mise_ui::progress_report::QuietReport::new(),
        );

        assert!(!rack.join("1.0").exists());
        assert!(rack.join("2.0").exists());
        assert!(gone.symlink_metadata().is_err());
        assert!(chained.symlink_metadata().is_err());
        assert!(tmp.path().join("bin/jq").exists());
        assert!(tmp.path().join("opt/jq").exists());
        assert_eq!(std::fs::read_link(&alias)?, Path::new("../Cellar/jq/2.0"));
        Ok(())
    }

    #[test]
    fn cleanup_exclusions_match_short_full_and_alias_names() -> Result<()> {
        let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
        let formula: api::Formula = serde_json::from_value(serde_json::json!({
            "name": "widget",
            "tap": "acme/tools",
            "aliases": ["gadget"],
            "versions": {"stable": "1.0"},
        }))?;
        for (list, excluded) in [
            ("widget", true),
            ("jq, acme/tools/widget", true),
            ("gadget", true),
            ("other/tools/widget", false),
            ("", false),
        ] {
            let _env = EnvGuard::set("HOMEBREW_NO_CLEANUP_FORMULAE", Some(list));
            assert_eq!(cleanup_excluded(&formula), excluded, "{list}");
        }
        Ok(())
    }

    #[test]
    fn apply_prune_plan_dry_run_removes_nothing() -> Result<()> {
        let _lock = mise_util::testing::lock_ignoring_poison(&ENV_LOCK);
        let tmp = tempfile::tempdir()?;
        let _guard = BrewPrefixGuard::set(tmp.path());
        let keg = write_keg(
            tmp.path(),
            "jq",
            "1.7",
            r#"{"installed_on_request":true,"source":{"tap":"homebrew/core"}}"#,
        )?;
        let plan = PrunePlan {
            remove: vec![PruneCandidate {
                name: "jq".to_string(),
                version: "1.7".to_string(),
                keg: keg.clone(),
            }],
        };
        write_linked_record(tmp.path(), "jq", "1.7")?;

        apply_prune_plan(&plan, true)?;

        assert!(tmp.path().join("bin").join("jq").exists());
        assert!(tmp.path().join("opt").join("jq").exists());
        assert!(tmp.path().join("var/homebrew/linked/jq").is_symlink());
        assert!(keg.exists());
        Ok(())
    }
}
