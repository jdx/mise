//! Runtime dependency closure resolution, topologically sorted (deps first).

use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};

use futures_util::stream::{self, StreamExt};
use jdx_err::{Report, WrapErr, bail};

use super::api::{self, Formula};
use super::tag;
use crate::PackageRequest;
use jdx_err::Result;
use mise_settings::Settings;

#[derive(Debug, Clone)]
pub(super) struct ResolvedFormula {
    pub formula: Formula,
    pub tap_raw_base: Option<String>,
    pub tap_inferred: bool,
    /// directly requested in config (vs pulled in as a dependency)
    pub on_request: bool,
    /// The tapped names it was asked for by that a tap's
    /// `tap_migrations.json` moved to the tap it was resolved from, the first
    /// one asked for first.
    pub moved_from: Vec<String>,
    /// Each dependency as the formula names it, mapped to the formula
    /// resolution chose for it, as `<tap>/<name>` (`homebrew/core/<name>` for
    /// a core formula). Builds and receipts follow these edges rather than
    /// matching names again.
    pub dependencies: HashMap<String, String>,
}

/// Where a tap definition with no published metadata gets the Ruby that
/// evaluates it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MetadataRuby {
    /// Install one when none is on this machine.
    Provision,
    /// Use one already here; a definition that needs one fails the closure.
    Available,
    /// A dry run: use one already here, and set aside a formula whose
    /// definition needs one instead of failing, so the rest is still planned.
    Plan,
}

impl MetadataRuby {
    fn provisions(self) -> bool {
        self == Self::Provision
    }
}

/// A resolved closure, and in a [`MetadataRuby::Plan`] the formulae it could
/// not resolve without a Ruby.
#[derive(Debug, Default)]
pub(super) struct Closure {
    pub formulae: Vec<ResolvedFormula>,
    /// Each set-aside formula's name and the reason.
    pub unplanned: Vec<(String, String)>,
    /// Identities of installed formulae a dependency was left out for, because
    /// their keg's receipt does not list it. Pouring one of these needs the
    /// closure resolved again.
    pub trimmed: HashSet<String>,
}

/// A formula's metadata and the tap identity it resolved under.
struct Fetched {
    formula: Formula,
    tap_name: Option<String>,
    tap_url: Option<String>,
    moved_from: Vec<String>,
}

impl Fetched {
    fn core(formula: Formula) -> Self {
        Self {
            formula,
            tap_name: None,
            tap_url: None,
            moved_from: vec![],
        }
    }
}

/// How many tap migrations one lookup follows, in case two taps name each
/// other.
const MAX_TAP_MIGRATIONS: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FormulaKey {
    name: String,
    tap_name: Option<String>,
    tap_url: Option<String>,
}

impl FormulaKey {
    fn new(name: String, tap_name: Option<String>, tap_url: Option<String>) -> Self {
        Self {
            name,
            tap_name,
            tap_url,
        }
    }

    /// The name with its tap, as the config spells a tapped formula.
    fn display_name(&self) -> String {
        match &self.tap_name {
            Some(tap) if api::split_tap_name(&self.name).is_none() => {
                format!("{tap}/{}", self.name)
            }
            _ => self.name.clone(),
        }
    }

    fn dependency(&self, name: &str, tap_urls: &BTreeMap<String, String>) -> Self {
        if api::split_tap_name(name).is_none() {
            return Self::new(name.to_owned(), self.tap_name.clone(), self.tap_url.clone());
        }

        let tap_name = api::tap_name(name);
        let tap_url = tap_name.as_ref().and_then(|tap| {
            if Some(tap) == self.tap_name.as_ref() {
                self.tap_url.clone()
            } else {
                tap_urls.get(tap).cloned()
            }
        });
        Self::new(name.to_owned(), tap_name, tap_url)
    }
}

/// The options the config declares for `formula`, under any of its names. They
/// belong to the formula, so they apply when it is a dependency too, and
/// whichever spelling resolved it first. A formula its old tap moved
/// (`moved_from`) also takes the options declared under the name it was asked
/// for.
fn configured_options<'a>(
    formula: &Formula,
    moved_from: &[String],
    formula_options: &'a BTreeMap<String, Vec<String>>,
) -> Result<Option<&'a Vec<String>>> {
    let tap = formula.tap.as_deref().filter(|tap| *tap != "homebrew/core");
    let mut found: Option<&Vec<String>> = None;
    let names = formula.names().map(|name| match tap {
        Some(tap) => format!("{tap}/{name}"),
        None => name.to_string(),
    });
    for key in names.chain(moved_from.iter().cloned()) {
        let Some(options) = formula_options.get(&key) else {
            continue;
        };
        let same = |a: &[String], b: &[String]| {
            a.iter().collect::<HashSet<_>>() == b.iter().collect::<HashSet<_>>()
        };
        if found.is_some_and(|found| !same(found, options)) {
            bail!(
                "{}: [bootstrap.packages] declares different options under its names",
                formula.name
            );
        }
        found = Some(options);
    }
    Ok(found)
}

/// The options the config names for `key`, as it is spelled in the queue: a
/// tap formula's definition is evaluated with them selected. A tap definition
/// reports only the name it was asked for, never aliases, so this is the whole
/// lookup for it.
fn options_for_key(
    key: &FormulaKey,
    formula_options: &BTreeMap<String, Vec<String>>,
) -> Vec<String> {
    let full = match &key.tap_name {
        Some(tap) if api::split_tap_name(&key.name).is_none() => format!("{tap}/{}", key.name),
        _ => key.name.clone(),
    };
    let mut options = formula_options.get(&full).cloned().unwrap_or_default();
    options.sort();
    options.dedup();
    options
}

fn accept_resolved_alias_failures(
    failed: Vec<(FormulaKey, bool, Report)>,
    canonical: &HashMap<FormulaKey, FormulaKey>,
    on_request: &mut HashSet<FormulaKey>,
) -> Result<()> {
    for (key, requested, err) in failed {
        let Some(canonical_key) = canonical.get(&key).cloned() else {
            return Err(err);
        };
        if requested {
            on_request.insert(canonical_key);
        }
    }
    Ok(())
}

/// Every name in the closure mapped to the formula it refers to. A name
/// claimed by several formulae resolves by canonical name, then alias, then
/// old name, the same precedence as the alias index.
pub(super) fn formulae_by_name(
    closure: &[ResolvedFormula],
) -> HashMap<Cow<'_, str>, &ResolvedFormula> {
    fn names<'a>(formula: &Formula, name: &'a str) -> [Cow<'a, str>; 2] {
        let tap = formula.tap.as_deref().unwrap_or("homebrew/core");
        [Cow::Borrowed(name), Cow::Owned(format!("{tap}/{name}"))]
    }

    let mut by_name = HashMap::new();
    for rf in closure {
        for name in names(&rf.formula, &rf.formula.name) {
            by_name.insert(name, rf);
        }
    }
    for rf in closure {
        for alias in &rf.formula.aliases {
            for name in names(&rf.formula, alias) {
                by_name.entry(name).or_insert(rf);
            }
        }
    }
    for rf in closure {
        for oldname in &rf.formula.oldnames {
            for name in names(&rf.formula, oldname) {
                by_name.entry(name).or_insert(rf);
            }
        }
    }
    // The tapped name a dependent asked for before its old tap moved the
    // formula (`tap_migrations.json`). A dependent that names it without a
    // tap reaches it through [`dependency`].
    for rf in closure {
        for moved_from in &rf.moved_from {
            by_name
                .entry(Cow::Owned(tap_spelling(moved_from)))
                .or_insert(rf);
        }
    }
    by_name
}

/// The formula `dependent` means by `dep` in `by_name`: the one resolution
/// chose for it. For a closure without recorded edges, a name is matched
/// directly, and a name without a tap that no formula in the closure has is
/// looked up in the dependent's own tap, where resolution looked for it.
pub(super) fn dependency<'a>(
    by_name: &HashMap<Cow<'_, str>, &'a ResolvedFormula>,
    dependent: &ResolvedFormula,
    dep: &str,
) -> Option<&'a ResolvedFormula> {
    if let Some(found) = dependent
        .dependencies
        .get(dep)
        .and_then(|identity| by_name.get(identity.as_str()))
    {
        return Some(*found);
    }
    if let Some(found) = by_name.get(dep) {
        return Some(*found);
    }
    let dependent = &dependent.formula;
    if api::split_tap_name(dep).is_some() {
        return by_name.get(tap_spelling(dep).as_str()).copied();
    }
    let tap = dependent
        .tap
        .as_deref()
        .filter(|tap| *tap != "homebrew/core")?;
    by_name
        .get(tap_spelling(&format!("{tap}/{dep}")).as_str())
        .copied()
}

/// Homebrew can change a formula's dependencies without changing its version,
/// so a keg that is already installed may have been poured without one the
/// formula lists today, and does not link it. Like Homebrew, take what an
/// installed keg needs from its receipt, and drop the formulae that only such
/// a dependency led to. `recorded` returns the receipt's names for a formula
/// whose current keg is installed.
///
/// Only declared dependencies between core formulae are dropped: a tap formula
/// can name a dependency in ways a receipt does not. A dependency `linked`
/// reports as having a linked keg stays too. Receipts mise wrote do not list
/// `uses_from_macos` dependencies, so on Linux an old keg can link one that its
/// formula has since moved to `dependencies`.
fn without_unrecorded_dependencies(
    formulae: Vec<ResolvedFormula>,
    host_tag: &str,
    recorded: impl Fn(&Formula) -> Option<HashSet<String>>,
    linked: impl Fn(&Formula) -> bool,
) -> (Vec<ResolvedFormula>, HashSet<String>) {
    let by_identity: HashMap<String, &ResolvedFormula> = formulae
        .iter()
        .map(|rf| (formula_identity(&rf.formula), rf))
        .collect();
    let is_core = |formula: &Formula| formula_identity(formula).starts_with("homebrew/core/");
    let reachable = |recorded: &dyn Fn(&Formula) -> Option<HashSet<String>>| {
        let mut seen: HashSet<String> = HashSet::new();
        let mut trimmed: HashSet<String> = HashSet::new();
        let mut queue: Vec<String> = formulae
            .iter()
            .filter(|rf| rf.on_request)
            .map(|rf| formula_identity(&rf.formula))
            .collect();
        while let Some(identity) = queue.pop() {
            let Some(rf) = by_identity.get(&identity) else {
                continue;
            };
            if !seen.insert(identity.clone()) {
                continue;
            }
            let names = recorded(&rf.formula).filter(|_| is_core(&rf.formula));
            let declared = rf.formula.dependencies_for(&dep_tag(&rf.formula, host_tag));
            for (name, dependency) in &rf.dependencies {
                let unrecorded = names.as_ref().is_some_and(|names| {
                    declared.contains(name)
                        && by_identity.get(dependency).is_some_and(|dep| {
                            is_core(&dep.formula)
                                && !dep.formula.names().any(|n| names.contains(n))
                                && !linked(&dep.formula)
                        })
                });
                if unrecorded {
                    trimmed.insert(identity.clone());
                } else {
                    queue.push(dependency.clone());
                }
            }
        }
        (seen, trimmed)
    };
    // only what the receipts cut off, not anything no edge leads to anyway
    let (all, _) = reachable(&|_| None);
    let (needed, trimmed) = reachable(&recorded);
    let dropped: HashSet<String> = all.difference(&needed).cloned().collect();
    drop(by_identity);
    let kept = formulae
        .into_iter()
        .filter(|rf| !dropped.contains(&formula_identity(&rf.formula)))
        .collect();
    (kept, trimmed)
}

/// A formula's name with its tap, as [`formulae_by_name`] indexes it.
pub(super) fn formula_identity(formula: &Formula) -> String {
    let tap = formula.tap.as_deref().unwrap_or("homebrew/core");
    format!("{tap}/{}", formula.name)
}

/// The resolution state a response for an already resolved formula updates.
struct Resolved<'a> {
    formulae: &'a mut HashMap<FormulaKey, ResolvedFormula>,
    canonical: &'a mut HashMap<FormulaKey, FormulaKey>,
    on_request: &'a mut HashSet<FormulaKey>,
    runtime_only: &'a mut HashSet<FormulaKey>,
}

/// What [`merge_resolved`] left to do with a response.
#[derive(Debug, PartialEq)]
enum Merge {
    /// another name resolved the formula, and this one now leads to it
    Merged,
    /// another name resolved it with other options: resolve it again with
    /// these old names
    Replaced(Vec<String>),
    /// nothing resolved it yet
    New(Vec<String>),
}

/// Fold a response for `key`, a formula that resolved as `canonical_key`,
/// into a formula another name already resolved. The other name's old names
/// are kept, and `key` leads to the formula from then on. When the names
/// together select other options than the ones it was resolved with, it is
/// taken out to be resolved again from this response, which was evaluated
/// with this name's options.
fn merge_resolved(
    key: &FormulaKey,
    canonical_key: &FormulaKey,
    requested: bool,
    moved_from: Vec<String>,
    state: &mut Resolved<'_>,
    formula_options: &BTreeMap<String, Vec<String>>,
) -> Result<Merge> {
    let existing_key = [state.canonical.get(key), Some(key), Some(canonical_key)]
        .into_iter()
        .flatten()
        .find(|k| state.formulae.contains_key(*k))
        .cloned();
    let Some(existing_key) = existing_key else {
        return Ok(Merge::New(moved_from));
    };
    let existing = state
        .formulae
        .get_mut(&existing_key)
        .expect("found just above");
    let mut combined = existing.moved_from.clone();
    merge_moved_from(&mut combined, moved_from);
    let wanted = configured_options(&existing.formula, &combined, formula_options)?
        .cloned()
        .unwrap_or_default();
    if !same_options(&wanted, &existing.formula.selected_options) {
        state.formulae.remove(&existing_key);
        state.runtime_only.remove(&existing_key);
        // The formula is resolved again under `canonical_key`: names that led
        // to the removed entry lead there, and a request for it stays one.
        for target in state.canonical.values_mut() {
            if *target == existing_key {
                *target = canonical_key.clone();
            }
        }
        if existing_key != *canonical_key {
            state
                .canonical
                .insert(existing_key.clone(), canonical_key.clone());
        }
        if state.on_request.remove(&existing_key) {
            state.on_request.insert(canonical_key.clone());
        }
        return Ok(Merge::Replaced(combined));
    }
    existing.moved_from = combined;
    // the closure walk looks this name up by its key
    state
        .canonical
        .entry(key.clone())
        .or_insert_with(|| existing_key.clone());
    if requested {
        state.on_request.insert(existing_key);
    }
    Ok(Merge::Merged)
}

/// Whether two option lists select the same options.
fn same_options(a: &[String], b: &[String]) -> bool {
    a.iter().collect::<HashSet<_>>() == b.iter().collect::<HashSet<_>>()
}

/// Add the names in `more` that `moved_from` does not have yet.
fn merge_moved_from(moved_from: &mut Vec<String>, more: Vec<String>) {
    for name in more {
        if !moved_from.contains(&name) {
            moved_from.push(name);
        }
    }
}

/// A tapped name with its tap spelled one way, as Homebrew's `Tap.fetch`
/// matches taps: lowercase, and without the repository's `homebrew-` prefix.
pub(super) fn tap_spelling(name: &str) -> String {
    let Some((owner, repo, formula)) = api::split_tap_name(name) else {
        return name.to_string();
    };
    let repo = repo.to_lowercase();
    let repo = repo.strip_prefix("homebrew-").unwrap_or(&repo);
    format!("{}/{repo}/{formula}", owner.to_lowercase())
}

/// The `variations` entry that applies to what will actually be installed:
/// the selected bottle tag (which may be older than the host's), or the
/// host's own tag for formulae that will be built from source. Shared with
/// source.rs so the build environment walks the same dependency lists this
/// resolution installed.
pub(super) fn dep_tag(formula: &Formula, host_tag: &str) -> String {
    if super::source::has_bottle(formula)
        && let Some((tag, _)) = super::source::select_bottle(formula)
    {
        return tag;
    }
    host_tag.to_string()
}

/// Runtime dependencies, including libraries Homebrew gets from macOS but
/// must install separately on Linux.
pub(super) fn runtime_deps<'a>(formula: &'a Formula, tag: &str) -> Vec<&'a String> {
    let mut deps: Vec<&String> = formula.dependencies_for(tag).iter().collect();
    if cfg!(target_os = "linux") {
        deps.extend(
            formula
                .uses_from_macos_for(tag)
                .iter()
                .filter_map(|dep| dep.runtime_name()),
        );
    }
    deps
}

/// The keg whose npm `Language::Node.setup_npm_environment` puts on PATH: the
/// `node`, else the first `node@N`, that the formula itself installs or builds
/// with. It is the name that dependency installs as, so an alias resolves to
/// its keg, and a test-only dependency is never chosen.
pub(super) fn node_keg<'a>(
    by_name: &HashMap<Cow<'_, str>, &'a ResolvedFormula>,
    rf: &ResolvedFormula,
    tag: &str,
) -> Option<&'a str> {
    install_deps(&rf.formula, tag)
        .into_iter()
        .filter_map(|dep| dependency(by_name, rf, dep))
        .map(|dep| dep.formula.name.as_str())
        .filter(|name| *name == "node" || name.starts_with("node@"))
        .min_by_key(|name| *name != "node")
}

/// dependencies that must be installed before this formula: runtime deps
/// always, plus build deps when the formula will be built from source
pub(super) fn install_deps<'a>(formula: &'a Formula, tag: &str) -> Vec<&'a String> {
    let mut deps = runtime_deps(formula, tag);
    if !super::source::has_bottle(formula) {
        deps.extend(formula.build_dependencies_for(tag));
        if cfg!(target_os = "linux") {
            deps.extend(
                formula
                    .uses_from_macos_for(tag)
                    .iter()
                    .filter_map(|dep| dep.build_name()),
            );
        }
    }
    deps
}

/// What a resolved closure is for, which decides whether it carries build
/// dependencies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClosurePurpose {
    /// Formulae to pour or build: build dependencies of a formula that will
    /// be built from source in this run.
    Install,
    /// Formulae that prune keeps: nothing is built, so like `brew autoremove`
    /// only runtime dependencies are kept.
    Keep,
}

/// Whether only the runtime dependencies of `formula` belong in the closure.
/// A formula whose current keg is already installed is neither poured nor
/// built, so like Homebrew it needs no build dependencies, even when it has
/// no bottle.
fn runtime_only(
    purpose: ClosurePurpose,
    formula: &Formula,
    keg_installed: impl Fn(&str, &str) -> bool,
) -> bool {
    purpose == ClosurePurpose::Keep || current_keg_installed(formula, keg_installed)
}

/// The dependencies the closure needs for `formula`: its runtime ones when
/// `runtime_only`, otherwise those of [`install_deps`].
fn closure_deps<'a>(formula: &'a Formula, tag: &str, runtime_only: bool) -> Vec<&'a String> {
    if runtime_only {
        runtime_deps(formula, tag)
    } else {
        install_deps(formula, tag)
    }
}

/// whether the formula's current version (revision included) is installed and
/// linked, as `keg_installed` reports it for a name and version
fn current_keg_installed(formula: &Formula, keg_installed: impl Fn(&str, &str) -> bool) -> bool {
    formula
        .pkg_version()
        .is_ok_and(|version| keg_installed(&formula.name, &version))
}

pub(super) async fn resolve_closure_with_taps(
    roots: &[PackageRequest],
    configured_taps: &BTreeMap<String, String>,
    formula_options: &BTreeMap<String, Vec<String>>,
    ruby: MetadataRuby,
    purpose: ClosurePurpose,
) -> Result<Closure> {
    let mut tap_urls = configured_taps.clone();
    // Keep explicit request URLs available for callers without a tap config.
    for req in roots {
        if let (Some(tap), Some(url)) = (api::tap_name(&req.name), &req.tap_url) {
            tap_urls.entry(tap).or_insert_with(|| url.clone());
        }
    }
    let roots = roots
        .iter()
        .map(|req| root_key(req, &tap_urls))
        .collect::<Vec<_>>();
    resolve_closure(&roots, &tap_urls, formula_options, ruby, purpose).await
}

fn root_key(req: &PackageRequest, tap_urls: &BTreeMap<String, String>) -> FormulaKey {
    let tap_name = api::tap_name(&req.name)
        .or_else(|| req.tap_url.as_deref().and_then(api::tap_name_from_url));
    let tap_url = req
        .tap_url
        .clone()
        .or_else(|| tap_name.as_ref().and_then(|tap| tap_urls.get(tap).cloned()));
    FormulaKey::new(req.name.clone(), tap_name, tap_url)
}

/// The formula a request names, as its tap defines it now, without its
/// dependencies. A tap whose definition needs a Ruby that is not on this
/// machine is an error: asking installs nothing.
pub(super) async fn current_formula(
    req: &PackageRequest,
    tap_urls: &BTreeMap<String, String>,
    formula_options: &BTreeMap<String, Vec<String>>,
) -> Result<Formula> {
    let key = root_key(req, tap_urls);
    let ruby = MetadataRuby::Available;
    fetch_validated_formula(&key, true, ruby, tap_urls, formula_options)
        .await
        .map(|fetched| fetched.formula)
}

/// Resolve the runtime closure of `roots` into install order (dependencies
/// before dependents). Names are resolved through the API, so aliases map to
/// their canonical formula.
async fn resolve_closure(
    roots: &[FormulaKey],
    tap_urls: &BTreeMap<String, String>,
    formula_options: &BTreeMap<String, Vec<String>>,
    ruby: MetadataRuby,
    purpose: ClosurePurpose,
) -> Result<Closure> {
    let host_tag = tag::host_tag();
    let mut formulae: HashMap<FormulaKey, ResolvedFormula> = HashMap::new();
    // alias (or canonical name) -> canonical name, so repeated alias
    // occurrences in the dep graph don't re-fetch from the API
    let mut canonical: HashMap<FormulaKey, FormulaKey> = HashMap::new();
    let mut on_request: HashSet<FormulaKey> = HashSet::new();
    let mut runtime_only_keys: HashSet<FormulaKey> = HashSet::new();
    // whether a formula was resolved again with other options, which can
    // leave dependencies of the first resolution that nothing needs
    let mut replaced = false;
    // set aside in a dry run for want of a Ruby, by the key they were asked by
    let mut unplanned_keys: HashSet<FormulaKey> = HashSet::new();
    // Dependencies that failed to resolve, reported when the closure walk
    // reaches them: one that only a formula resolved again with other
    // options needed is not part of the closure.
    let mut failed_dependencies: HashMap<FormulaKey, Report> = HashMap::new();
    let mut unplanned: Vec<(String, String)> = vec![];
    let mut queue: Vec<(FormulaKey, bool)> = roots.iter().cloned().map(|key| (key, true)).collect();
    while !queue.is_empty() {
        // Resolve one dependency frontier at a time. Formulae within the
        // frontier are independent, so their metadata can be fetched
        // concurrently; the next frontier is discovered from these results.
        let mut pending: Vec<(FormulaKey, bool)> = vec![];
        let mut pending_positions: HashMap<FormulaKey, usize> = HashMap::new();
        while let Some((key, requested)) = queue.pop() {
            if let Some(canonical_key) = canonical.get(&key).cloned() {
                if requested {
                    on_request.insert(canonical_key);
                }
                continue;
            }
            if unplanned_keys.contains(&key) {
                continue;
            }
            if let Some(index) = pending_positions.get(&key).copied() {
                pending[index].1 |= requested;
            } else {
                pending_positions.insert(key.clone(), pending.len());
                pending.push((key, requested));
            }
        }

        let fetches: Vec<_> = pending
            .into_iter()
            .enumerate()
            .map(|(index, (key, requested))| async move {
                let result =
                    fetch_validated_formula(&key, requested, ruby, tap_urls, formula_options).await;
                (index, key, requested, result)
            })
            .collect();
        let mut fetched = stream::iter(fetches)
            .buffer_unordered(mise_util::jobs::normalize(Settings::get().jobs).max(1))
            .collect::<Vec<_>>()
            .await;
        // buffer_unordered returns completion order. Restore the frontier's
        // deterministic stack order before aliases and dependencies are added.
        fetched.sort_by_key(|(index, ..)| *index);

        let mut failed = vec![];
        for (_, key, requested, result) in fetched {
            let Fetched {
                mut formula,
                tap_name: effective_tap_name,
                tap_url: effective_tap_url,
                moved_from,
            } = match result {
                Ok(resolved) => resolved,
                Err(err) => {
                    failed.push((key, requested, err));
                    continue;
                }
            };
            let canonical_key = FormulaKey::new(
                formula.name.clone(),
                effective_tap_name.clone(),
                effective_tap_url.clone(),
            );
            let moved_from = match merge_resolved(
                &key,
                &canonical_key,
                requested,
                moved_from,
                &mut Resolved {
                    formulae: &mut formulae,
                    canonical: &mut canonical,
                    on_request: &mut on_request,
                    runtime_only: &mut runtime_only_keys,
                },
                formula_options,
            )? {
                Merge::Merged => continue,
                Merge::Replaced(moved_from) => {
                    replaced = true;
                    moved_from
                }
                Merge::New(moved_from) => moved_from,
            };
            canonical.insert(key.clone(), canonical_key.clone());
            canonical.insert(canonical_key.clone(), canonical_key.clone());
            for alias in &formula.aliases {
                canonical.insert(
                    FormulaKey::new(
                        alias.clone(),
                        effective_tap_name.clone(),
                        effective_tap_url.clone(),
                    ),
                    canonical_key.clone(),
                );
            }
            // an alias another formula already claimed outranks an old name
            for oldname in &formula.oldnames {
                canonical
                    .entry(FormulaKey::new(
                        oldname.clone(),
                        effective_tap_name.clone(),
                        effective_tap_url.clone(),
                    ))
                    .or_insert_with(|| canonical_key.clone());
            }
            if let Entry::Vacant(entry) = formulae.entry(canonical_key.clone()) {
                let tap_inferred = formula.tap.is_none() && effective_tap_name.is_some();
                if tap_inferred {
                    formula.tap.clone_from(&effective_tap_name);
                }
                // before the dependencies are read: options mean a source
                // build, which needs the build dependencies
                if let Some(options) = configured_options(&formula, &moved_from, formula_options)? {
                    formula.select_options(options)?;
                }
                let tag = dep_tag(&formula, &host_tag);
                let runtime_only = runtime_only(purpose, &formula, |name, version| {
                    super::pour::keg_installed(name, version)
                        && super::pour::built_with(name, &formula.selected_options)
                });
                if runtime_only {
                    runtime_only_keys.insert(canonical_key.clone());
                }
                for dep in closure_deps(&formula, &tag, runtime_only) {
                    queue.push((canonical_key.dependency(dep, tap_urls), false));
                }
                entry.insert(ResolvedFormula {
                    formula,
                    tap_raw_base: tap_raw_base(&canonical_key),
                    tap_inferred,
                    on_request: false,
                    moved_from,
                    dependencies: HashMap::new(),
                });
            }
            if requested {
                on_request.insert(canonical_key);
            }
        }
        // A frontier may contain both a canonical name and one of its aliases
        // before either response teaches us that they are the same formula.
        // Accept a failed redundant request when another response resolved its
        // key, but preserve errors for genuinely unresolved formulae.
        let failed = if ruby == MetadataRuby::Plan {
            set_aside_unplannable(failed, &canonical, &mut unplanned_keys, &mut unplanned)
        } else {
            failed
        };
        let failed = failed
            .into_iter()
            .filter_map(|(key, requested, err)| {
                if requested || canonical.contains_key(&key) {
                    return Some((key, requested, err));
                }
                failed_dependencies.insert(key, err);
                None
            })
            .collect();
        accept_resolved_alias_failures(failed, &canonical, &mut on_request)?;
    }

    // depth-first post-order = dependencies first
    let mut sorted: Vec<ResolvedFormula> = vec![];
    let mut done: HashSet<FormulaKey> = HashSet::new();
    let mut visiting: Vec<FormulaKey> = vec![];
    struct VisitContext<'a> {
        host_tag: &'a str,
        tap_urls: &'a BTreeMap<String, String>,
        formulae: &'a HashMap<FormulaKey, ResolvedFormula>,
        canonical: &'a HashMap<FormulaKey, FormulaKey>,
        done: &'a mut HashSet<FormulaKey>,
        visiting: &'a mut Vec<FormulaKey>,
        on_request: &'a HashSet<FormulaKey>,
        runtime_only: &'a HashSet<FormulaKey>,
        unplanned: &'a HashSet<FormulaKey>,
        reached_unplanned: &'a mut HashSet<FormulaKey>,
        failed: &'a mut HashMap<FormulaKey, Report>,
        sorted: &'a mut Vec<ResolvedFormula>,
    }
    fn visit(key: &FormulaKey, ctx: &mut VisitContext<'_>) -> Result<()> {
        if ctx.done.contains(key) {
            return Ok(());
        }
        if ctx.visiting.iter().any(|n| n == key) {
            // dependency cycles exist in homebrew/core (rare, e.g. mutual
            // optional deps); break the cycle rather than erroring
            debug!("dependency cycle involving {}, breaking", key.name);
            return Ok(());
        }
        let Some(resolved) = ctx.formulae.get(key) else {
            // reported, with the reason, as a formula the dry run could not plan
            if ctx.unplanned.contains(key) {
                ctx.reached_unplanned.insert(key.clone());
                return Ok(());
            }
            if let Some(err) = ctx.failed.remove(key) {
                return Err(err);
            }
            bail!("unresolved dependency: {}", key.name);
        };
        ctx.visiting.push(key.clone());
        let tag = dep_tag(&resolved.formula, ctx.host_tag);
        let mut dependencies = HashMap::new();
        for dep in closure_deps(&resolved.formula, &tag, ctx.runtime_only.contains(key)) {
            let dep_key = key.dependency(dep, ctx.tap_urls);
            let dep_key = ctx.canonical.get(&dep_key).cloned().unwrap_or(dep_key);
            if let Some(chosen) = ctx.formulae.get(&dep_key) {
                dependencies.insert(dep.clone(), formula_identity(&chosen.formula));
            }
            visit(&dep_key, ctx)?;
        }
        ctx.visiting.pop();
        ctx.done.insert(key.clone());
        ctx.sorted.push(ResolvedFormula {
            on_request: ctx.on_request.contains(key),
            dependencies,
            ..resolved.clone()
        });
        Ok(())
    }
    // After a replacement, only what the requested formulae reach is part of
    // the closure: the replaced formula's old dependencies may not be.
    let mut keys: Vec<FormulaKey> = formulae
        .keys()
        .filter(|key| !replaced || on_request.contains(*key))
        .cloned()
        .collect();
    keys.sort_by(|a, b| {
        a.tap_name
            .cmp(&b.tap_name)
            .then_with(|| a.tap_url.cmp(&b.tap_url))
            .then_with(|| a.name.cmp(&b.name))
    }); // deterministic order
    let mut reached_unplanned: HashSet<FormulaKey> = HashSet::new();
    let mut visit_ctx = VisitContext {
        host_tag: &host_tag,
        tap_urls,
        formulae: &formulae,
        canonical: &canonical,
        done: &mut done,
        visiting: &mut visiting,
        on_request: &on_request,
        runtime_only: &runtime_only_keys,
        unplanned: &unplanned_keys,
        reached_unplanned: &mut reached_unplanned,
        failed: &mut failed_dependencies,
        sorted: &mut sorted,
    };
    for key in keys {
        visit(&key, &mut visit_ctx)?;
    }
    // A dependency set aside for want of a Ruby may not be in the plan after
    // all: a formula resolved again with other options may no longer need it,
    // and a later frontier may have resolved its name as another formula's
    // alias. Report only those the walk reached unresolved, and the requested
    // ones whose name did not lead to a formula in the plan.
    let reported: HashSet<String> = unplanned_keys
        .iter()
        .filter(|key| {
            reached_unplanned.contains(*key)
                || (roots.contains(*key)
                    && !canonical
                        .get(*key)
                        .is_some_and(|resolved| done.contains(resolved)))
        })
        .map(FormulaKey::display_name)
        .collect();
    unplanned.retain(|(name, _)| reported.contains(name));
    let recorded = |formula: &Formula| {
        let pkg_version = formula.pkg_version().ok()?;
        if !super::pour::keg_installed(&formula.name, &pkg_version)
            || !super::pour::built_with(&formula.name, &formula.selected_options)
        {
            return None;
        }
        let keg = super::pour::keg_path(&formula.name, &pkg_version);
        super::maintenance::receipt_dependency_names(&mise_util::file::desymlink_path(&keg))
    };
    // `opt` is what a keg that uses it loads; a leftover unlinked keg is not
    let linked = |formula: &Formula| super::pour::linked_version(&formula.name).is_some();
    let (formulae, trimmed) = without_unrecorded_dependencies(sorted, &host_tag, recorded, linked);
    Ok(Closure {
        formulae,
        unplanned,
        trimmed,
    })
}

/// In a dry run, take the failures that only lacked a Ruby out of `failed`
/// and record them as unplanned, unless another request resolved the same
/// formula.
fn set_aside_unplannable(
    failed: Vec<(FormulaKey, bool, Report)>,
    canonical: &HashMap<FormulaKey, FormulaKey>,
    unplanned_keys: &mut HashSet<FormulaKey>,
    unplanned: &mut Vec<(String, String)>,
) -> Vec<(FormulaKey, bool, Report)> {
    failed
        .into_iter()
        .filter_map(|(key, requested, err)| {
            if canonical.contains_key(&key) || !super::tap::RubyRequired::caused(&err) {
                return Some((key, requested, err));
            }
            let reason = err
                .chain()
                .find(|cause| cause.is::<super::tap::RubyRequired>())
                .map_or_else(|| format!("{err:#}"), ToString::to_string);
            unplanned.push((key.display_name(), reason));
            unplanned_keys.insert(key);
            None
        })
        .collect()
}

async fn fetch_validated_formula(
    key: &FormulaKey,
    requested: bool,
    ruby: MetadataRuby,
    tap_urls: &BTreeMap<String, String>,
    formula_options: &BTreeMap<String, Vec<String>>,
) -> Result<Fetched> {
    let options = options_for_key(key, formula_options);
    let fetched =
        fetch_formula_with_fallback(key, requested, ruby, tap_urls, formula_options, &options, 0)
            .await?;
    validate_formula_identity(&fetched.formula)?;
    Ok(fetched)
}

async fn fetch_formula_with_fallback(
    key: &FormulaKey,
    requested: bool,
    ruby: MetadataRuby,
    tap_urls: &BTreeMap<String, String>,
    formula_options: &BTreeMap<String, Vec<String>>,
    options: &[String],
    migrations: usize,
) -> Result<Fetched> {
    if !requested && key.tap_name.is_some() && api::split_tap_name(&key.name).is_none() {
        // Exact names, and aliases the bulk index on disk already knows
        // (`pkg-config` for `pkgconf`): a sibling formula from the same tap
        // 404s here, and resolving that through the alias index would
        // download it for nothing. Other aliases are resolved by the core
        // fallback below.
        match api::formula_exact_or_indexed_alias(&key.name).await {
            Ok(formula) => return Ok(Fetched::core(formula)),
            Err(err) => {
                debug!(
                    "brew: {} unavailable in core metadata ({err}); trying parent tap metadata",
                    key.name
                );
            }
        }
    }
    match api::formula_with_tap_name(
        &key.name,
        key.tap_name.as_deref(),
        key.tap_url.as_deref(),
        ruby.provisions(),
        options,
    )
    .await
    {
        Ok(formula) => {
            let effective_tap_name = match formula.tap.as_deref() {
                Some("homebrew/core") => None,
                Some(tap) => Some(tap.to_string()),
                None => key.tap_name.clone(),
            };
            let effective_tap_url = effective_tap_name.as_ref().and(key.tap_url.clone());
            Ok(Fetched {
                formula,
                tap_name: effective_tap_name,
                tap_url: effective_tap_url,
                moved_from: vec![],
            })
        }
        Err(err) if super::tap::MissingTapFormula::caused(&err) => {
            let moved = match migrated_key(key, tap_urls, migrations).await {
                Ok(Some(moved)) => moved,
                Ok(None) => return core_fallback(key, err).await,
                // a dependency named without a tap still has core to try
                Err(lookup) if is_untapped_dependency_name(key) => {
                    debug!("brew: {lookup:#}");
                    // what the tap says about it beats core not having it,
                    // but not core failing to answer
                    return match core_fallback(key, err).await {
                        Err(core) if api::is_not_found(&core) => Err(lookup),
                        result => result,
                    };
                }
                Err(lookup) => return Err(lookup),
            };
            // the options the config gives the name it asked for, and the
            // name it moved to
            let mut moved_options = options.to_vec();
            moved_options.extend(options_for_key(&moved, formula_options));
            moved_options.sort();
            moved_options.dedup();
            let mut fetched = Box::pin(fetch_formula_with_fallback(
                &moved,
                requested,
                ruby,
                tap_urls,
                formula_options,
                &moved_options,
                migrations + 1,
            ))
            .await?;
            // the whole chain, from the name asked for first
            fetched.moved_from.insert(0, key.display_name());
            Ok(fetched)
        }
        Err(err) => core_fallback(key, err).await,
    }
}

/// Which error to report when neither a dependency's tap nor core resolved it.
/// Core not having it says nothing new about a tap definition that only lacked
/// a Ruby, and a dry run sets that one aside, so that error is kept.
fn core_fallback_error(tap_err: Report, core_err: Report) -> Report {
    if super::tap::RubyRequired::caused(&tap_err) {
        tap_err
    } else {
        core_err
    }
}

/// A name without a tap, resolved in the tap of the formula that names it.
fn is_untapped_dependency_name(key: &FormulaKey) -> bool {
    key.tap_name.is_some() && api::split_tap_name(&key.name).is_none()
}

/// A dependency named without a tap may be a core formula its tap does not
/// carry.
async fn core_fallback(key: &FormulaKey, err: Report) -> Result<Fetched> {
    if is_untapped_dependency_name(key) {
        debug!(
            "brew: {} unavailable in tap metadata ({err}); falling back to core metadata",
            key.name
        );
        return match api::formula(&key.name).await {
            Ok(formula) => Ok(Fetched::core(formula)),
            Err(core_err) => Err(core_fallback_error(err, core_err)),
        };
    }
    Err(err)
}

/// The key `key` resolves as once its tap's `tap_migrations.json` has moved
/// it, as `brew` follows a migration: `brew:cirruslabs/cli/tart` installs
/// `openai/tools/tart`. The new tap is fetched from the URL the config gives
/// it, if any, not from the old tap's.
async fn migrated_key(
    key: &FormulaKey,
    tap_urls: &BTreeMap<String, String>,
    migrations: usize,
) -> Result<Option<FormulaKey>> {
    let tap_name = key.tap_name.clone().or_else(|| api::tap_name(&key.name));
    let Some(tap_name) = tap_name else {
        return Ok(None);
    };
    let Some((owner, tap)) = api::split_tap(&tap_name) else {
        return Ok(None);
    };
    let name = api::split_tap_name(&key.name).map_or(key.name.as_str(), |(.., name)| name);
    let migration = super::tap::tap_migration(owner, tap, name, key.tap_url.as_deref())
        .await
        .wrap_err_with(|| format!("failed to resolve Homebrew tap formula '{tap_name}/{name}'"))?;
    let Some(migration) = migration else {
        return Ok(None);
    };
    migration_key(key, migration, tap_urls, migrations).map(Some)
}

/// The key a formula resolves as in the tap `migration` moved it to.
fn migration_key(
    key: &FormulaKey,
    migration: super::tap::TapMigration,
    tap_urls: &BTreeMap<String, String>,
    migrations: usize,
) -> Result<FormulaKey> {
    let from = key.display_name();
    let to = migration.full_name();
    if migration.is_cask() {
        bail!(
            "brew: {from} has moved to {to}, a cask (the tap's tap_migrations.json); \
             declare it as a cask instead"
        );
    }
    if migrations >= MAX_TAP_MIGRATIONS {
        bail!("brew: {from} moves to {to}, after {migrations} tap migrations already; giving up");
    }
    debug!("brew: {from} has moved to {to} (the tap's tap_migrations.json)");
    Ok(if migration.is_core() {
        FormulaKey::new(migration.name, None, None)
    } else {
        let tap_url = tap_urls.get(&migration.tap).cloned();
        FormulaKey::new(to, Some(migration.tap), tap_url)
    })
}

/// Fetched metadata names the formula's rack and keg (`Cellar/<name>/<version>`),
/// so its name and version each have to be one plain path component.
fn validate_formula_identity(formula: &Formula) -> Result<()> {
    let fields = [
        ("name", Some(&formula.name)),
        ("version", formula.versions.stable.as_ref()),
    ];
    for (field, value) in fields {
        if let Some(value) = value
            && !super::is_normal_formula_component(value)
        {
            bail!(
                "brew: refusing formula metadata whose {field} {value:?} is not a single path \
                 component; mise installs a formula into Cellar/<name>/<version>, so fix the \
                 formula's metadata in its tap or API source"
            );
        }
    }
    Ok(())
}

fn tap_raw_base(key: &FormulaKey) -> Option<String> {
    let tap_name = key.tap_name.as_ref()?;
    let formula_name = format!("{tap_name}/x");
    let (owner, tap, _) = api::split_tap_name(&formula_name)?;
    api::tap_raw_base(owner, tap, key.tap_url.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolved(json: serde_json::Value) -> ResolvedFormula {
        ResolvedFormula {
            formula: serde_json::from_value(json).unwrap(),
            tap_raw_base: None,
            tap_inferred: false,
            on_request: false,
            moved_from: vec![],
            dependencies: HashMap::new(),
        }
    }

    #[test]
    fn formula_identity_must_be_one_path_component_each() {
        let formula = |name: &str, stable: Option<&str>| -> Formula {
            serde_json::from_value(serde_json::json!({
                "name": name, "versions": {"stable": stable},
            }))
            .unwrap()
        };
        for (name, stable) in [
            ("hello", Some("1.0")),
            ("openssl@3", Some("3.6.0")),
            ("libfoo", None),
        ] {
            validate_formula_identity(&formula(name, stable)).unwrap();
        }
        for (name, stable) in [
            ("/home/alice/", Some("Documents")),
            ("helper/1.0/home", Some(".ssh")),
            ("../outside", Some("1.0")),
            ("hello/", Some("1.0")),
            ("a\\b", Some("1.0")),
            ("a\0b", Some("1.0")),
            ("", Some("1.0")),
            ("hello", Some("..")),
            ("hello", Some(".")),
            ("hello", Some("1.0/../..")),
            ("hello", Some("/tmp")),
        ] {
            let err = validate_formula_identity(&formula(name, stable)).unwrap_err();
            assert!(err.to_string().contains("single path component"), "{err}");
        }
    }

    #[test]
    fn formula_dependencies_use_their_own_explicit_tap() {
        let parent_url = "https://github.com/qmk/homebrew-qmk.git";
        let avr_url = "https://github.com/example/custom-avr.git";
        let tap_urls = BTreeMap::from([("osx-cross/avr".into(), avr_url.into())]);
        let parent = FormulaKey::new(
            "qmk".into(),
            Some("qmk/qmk".into()),
            Some(parent_url.into()),
        );

        for (name, tap, url) in [
            ("unqualified", Some("qmk/qmk"), Some(parent_url)),
            ("qmk/qmk/sibling", Some("qmk/qmk"), Some(parent_url)),
            (
                "osx-cross/avr/avr-gcc@8",
                Some("osx-cross/avr"),
                Some(avr_url),
            ),
            (
                "osx-cross/arm/arm-none-eabi-gcc@8",
                Some("osx-cross/arm"),
                None,
            ),
            ("homebrew/core/git", None, None),
        ] {
            assert_eq!(
                parent.dependency(name, &tap_urls),
                FormulaKey::new(name.into(), tap.map(str::to_owned), url.map(str::to_owned))
            );
        }
    }

    #[test]
    fn formulae_by_name_prefers_canonical_then_alias_then_old_name() {
        let closure = [
            resolved(serde_json::json!({
                "name": "renamed", "oldnames": ["shared", "openssl@3"],
                "tap": "example/tap",
                "versions": {"stable": "1"},
            })),
            resolved(serde_json::json!({
                "name": "openssl@3", "aliases": ["shared"],
                "versions": {"stable": "3"},
            })),
        ];
        let by_name = formulae_by_name(&closure);
        let name_of = |n: &str| by_name[n].formula.name.as_str();
        assert_eq!(name_of("openssl@3"), "openssl@3");
        assert_eq!(name_of("shared"), "openssl@3");
        assert_eq!(name_of("renamed"), "renamed");
        assert_eq!(name_of("example/tap/renamed"), "renamed");
        assert_eq!(name_of("example/tap/shared"), "renamed");
        assert_eq!(name_of("homebrew/core/shared"), "openssl@3");
    }

    #[test]
    fn linux_bottle_includes_uses_from_macos_runtime_dependencies_only() {
        let formula: Formula = serde_json::from_value(serde_json::json!({
            "name": "freetype",
            "versions": {"stable": "1.0"},
            "dependencies": ["libpng"],
            "build_dependencies": ["pkgconf"],
            "uses_from_macos": [
                "bzip2",
                {"bison": "build"},
                {"sqlite": "test"},
                {"optional-tool": "optional"},
                {"recommended-tool": "recommended"}
            ],
            "bottle": {
                "stable": {
                    "files": {
                        "x86_64_linux": {
                            "cellar": ":any",
                            "url": "https://example.com/freetype.tar.gz",
                            "sha256": "0000000000000000000000000000000000000000000000000000000000000000"
                        },
                        "arm64_linux": {
                            "cellar": ":any",
                            "url": "https://example.com/freetype-arm64.tar.gz",
                            "sha256": "0000000000000000000000000000000000000000000000000000000000000000"
                        }
                    }
                }
            },
            "variations": {
                "x86_64_linux": {"dependencies": ["libpng", "zlib-ng-compat"]},
                "arm64_linux": {"dependencies": ["libpng", "zlib-ng-compat"]}
            }
        }))
        .unwrap();

        if !cfg!(target_os = "linux") {
            return;
        }
        assert!(super::super::source::has_bottle(&formula));
        let tag = dep_tag(&formula, &tag::host_tag());
        let install: Vec<&str> = install_deps(&formula, &tag)
            .iter()
            .map(|name| name.as_str())
            .collect();

        assert_eq!(
            install,
            ["libpng", "zlib-ng-compat", "bzip2", "recommended-tool"]
        );
    }

    #[test]
    fn node_keg_follows_the_formulas_own_node_dependency() {
        let dep = |name: &str, aliases: &[&str]| {
            resolved(serde_json::json!({
                "name": name, "aliases": aliases, "versions": { "stable": "1" },
            }))
        };
        let closure = [
            dep("node", &["nodejs", "node@26"]),
            dep("node@24", &[]),
            dep("yarn", &[]),
        ];
        let by_name = formulae_by_name(&closure);
        let keg = |deps: &[&str]| {
            let app = resolved(serde_json::json!({
                "name": "app", "versions": { "stable": "1" }, "build_dependencies": deps,
            }));
            node_keg(&by_name, &app, "arm64_sequoia").map(str::to_string)
        };
        assert_eq!(keg(&["yarn", "node@24"]).as_deref(), Some("node@24"));
        assert_eq!(keg(&["node@26"]).as_deref(), Some("node"));
        assert_eq!(keg(&["node@24", "nodejs"]).as_deref(), Some("node"));
        assert_eq!(keg(&["yarn"]), None);
    }

    #[test]
    fn linux_source_build_includes_build_dependencies() {
        let formula: Formula = serde_json::from_value(serde_json::json!({
            "name": "freetype",
            "versions": {"stable": "1.0"},
            "dependencies": ["libpng"],
            "build_dependencies": ["pkgconf"],
            "uses_from_macos": [
                "bzip2",
                {"bison": "build"},
                {"sqlite": "test"},
                {"optional-tool": "optional"}
            ]
        }))
        .unwrap();

        let install: Vec<&str> = install_deps(&formula, &tag::host_tag())
            .iter()
            .map(|name| name.as_str())
            .collect();
        if cfg!(target_os = "linux") {
            assert_eq!(install, ["libpng", "bzip2", "pkgconf", "bison"]);
        } else {
            assert_eq!(install, ["libpng", "pkgconf"]);
        }
    }

    #[test]
    fn installed_formula_without_bottle_needs_only_runtime_dependencies() {
        let formula: Formula = serde_json::from_value(serde_json::json!({
            "name": "qmk",
            "versions": {"stable": "1.1.8"},
            "dependencies": ["avrdude"],
            "build_dependencies": ["rust"]
        }))
        .unwrap();
        assert!(!super::super::source::has_bottle(&formula));
        let tag = tag::host_tag();
        let names = |deps: Vec<&String>| deps.into_iter().cloned().collect::<Vec<_>>();

        assert_eq!(names(closure_deps(&formula, &tag, true)), ["avrdude"]);
        assert_eq!(
            names(closure_deps(&formula, &tag, false)),
            ["avrdude", "rust"]
        );
    }

    #[test]
    fn only_the_current_version_counts_as_installed() {
        let formula = |version: &str, revision: u32| -> Formula {
            serde_json::from_value(serde_json::json!({
                "name": "qmk",
                "versions": {"stable": version},
                "revision": revision,
            }))
            .unwrap()
        };
        // 1.1.8 is the keg on disk (installed and linked)
        let keg_installed = |name: &str, version: &str| name == "qmk" && version == "1.1.8";

        assert!(current_keg_installed(&formula("1.1.8", 0), keg_installed));
        // an upgrade to a new version or revision still has to be installed
        assert!(!current_keg_installed(&formula("1.1.9", 0), keg_installed));
        assert!(!current_keg_installed(&formula("1.1.8", 1), keg_installed));
    }

    #[test]
    fn installed_keg_does_not_need_dependencies_added_after_it_was_poured() {
        let formula = |name: &str, on_request: bool, deps: &[&str]| {
            let mut rf = resolved(serde_json::json!({
                "name": name,
                "versions": {"stable": "1.0"},
                "dependencies": deps,
            }));
            rf.on_request = on_request;
            rf.dependencies = deps
                .iter()
                .map(|d| (d.to_string(), format!("homebrew/core/{d}")))
                .collect();
            rf
        };
        // curl's keg predates libpsl, which brought in libidn2
        let closure = || {
            vec![
                formula("libidn2", false, &[]),
                formula("libpsl", false, &["libidn2"]),
                formula("zstd", false, &[]),
                formula("curl", true, &["libpsl", "zstd"]),
            ]
        };
        let names = |(formulae, _): (Vec<ResolvedFormula>, HashSet<String>)| {
            formulae
                .into_iter()
                .map(|rf| rf.formula.name)
                .collect::<Vec<_>>()
        };
        let tag = tag::host_tag();
        let poured_without_libpsl =
            |f: &Formula| (f.name == "curl").then(|| HashSet::from(["zstd".to_string()]));

        assert_eq!(
            names(without_unrecorded_dependencies(
                closure(),
                &tag,
                poured_without_libpsl,
                |_| false
            )),
            ["zstd", "curl"]
        );
        let (_, trimmed) =
            without_unrecorded_dependencies(closure(), &tag, poured_without_libpsl, |_| false);
        assert_eq!(trimmed, HashSet::from(["homebrew/core/curl".to_string()]));
        // a keg with no receipt, or none installed yet, needs what the formula lists
        assert_eq!(
            names(without_unrecorded_dependencies(
                closure(),
                &tag,
                |_| None,
                |_| false
            )),
            ["libidn2", "libpsl", "zstd", "curl"]
        );
        // a linked dependency stays, whatever an old receipt left out
        assert_eq!(
            names(without_unrecorded_dependencies(
                closure(),
                &tag,
                poured_without_libpsl,
                |f| f.name == "libpsl"
            )),
            ["libidn2", "libpsl", "zstd", "curl"]
        );
        // a dependency requested by itself stays
        let mut requested = closure();
        requested[1].on_request = true;
        assert_eq!(
            names(without_unrecorded_dependencies(
                requested,
                &tag,
                poured_without_libpsl,
                |_| false
            )),
            ["libidn2", "libpsl", "zstd", "curl"]
        );
    }

    #[test]
    fn prune_keeps_only_runtime_dependencies_even_before_an_upgrade() {
        let formula: Formula = serde_json::from_value(serde_json::json!({
            "name": "qmk",
            "versions": {"stable": "1.1.9"},
        }))
        .unwrap();
        // 1.1.8 is installed, so an install of 1.1.9 has to build it
        let keg_installed = |_: &str, version: &str| version == "1.1.8";

        assert!(!runtime_only(
            ClosurePurpose::Install,
            &formula,
            keg_installed
        ));
        assert!(runtime_only(ClosurePurpose::Keep, &formula, keg_installed));
    }

    #[test]
    fn failed_alias_is_accepted_after_canonical_resolution() {
        let canonical_key = FormulaKey::new("canonical".into(), None, None);
        let alias_key = FormulaKey::new("alias".into(), None, None);
        let canonical = HashMap::from([(alias_key.clone(), canonical_key.clone())]);
        let mut on_request = HashSet::new();

        accept_resolved_alias_failures(
            vec![(alias_key, true, jdx_err::err!("redundant alias failed"))],
            &canonical,
            &mut on_request,
        )
        .unwrap();

        assert_eq!(on_request, HashSet::from([canonical_key]));
    }

    #[test]
    fn failed_unresolved_formula_is_preserved() {
        let key = FormulaKey::new("missing".into(), None, None);
        let err = accept_resolved_alias_failures(
            vec![(key, false, jdx_err::err!("metadata failed"))],
            &HashMap::new(),
            &mut HashSet::new(),
        )
        .unwrap_err();

        assert_eq!(err.to_string(), "metadata failed");
    }

    /// Options belong to the formula, however it was reached.
    #[test]
    fn configured_options_follow_every_name_of_a_formula() {
        let formula: Formula = serde_json::from_value(serde_json::json!({
            "name": "widget",
            "tap": "acme/tools",
            "aliases": ["gadget"],
            "versions": {"stable": "1.0"},
        }))
        .unwrap();
        let options = |keys: &[(&str, &str)]| {
            keys.iter()
                .map(|(key, option)| (key.to_string(), vec![option.to_string()]))
                .collect::<BTreeMap<_, _>>()
        };
        let by_alias = options(&[("acme/tools/gadget", "with-extras")]);
        assert_eq!(
            configured_options(&formula, &[], &by_alias).unwrap(),
            Some(&vec!["with-extras".to_string()])
        );
        // a bare name is a core formula, not this tap's
        let core = options(&[("widget", "with-extras")]);
        assert_eq!(configured_options(&formula, &[], &core).unwrap(), None);
        let conflicting = options(&[
            ("acme/tools/widget", "with-extras"),
            ("acme/tools/gadget", "with-docs"),
        ]);
        assert!(configured_options(&formula, &[], &conflicting).is_err());
    }

    /// A tap definition is first evaluated with the options its queue key
    /// spells: the tapped name, or the fully qualified one, never a core name.
    #[test]
    fn options_for_key_reads_the_spelled_name() {
        let options: BTreeMap<String, Vec<String>> = [
            ("acme/tools/widget", vec!["with-b", "with-a", "with-a"]),
            ("jq", vec!["with-core"]),
        ]
        .into_iter()
        .map(|(key, options)| {
            (
                key.to_string(),
                options.into_iter().map(String::from).collect(),
            )
        })
        .collect();
        let tapped = |name: &str| FormulaKey::new(name.into(), Some("acme/tools".into()), None);
        assert_eq!(
            options_for_key(&tapped("widget"), &options),
            ["with-a", "with-b"]
        );
        assert_eq!(
            options_for_key(&tapped("acme/tools/widget"), &options),
            ["with-a", "with-b"]
        );
        assert!(options_for_key(&tapped("other"), &options).is_empty());
        let core = FormulaKey::new("jq".into(), None, None);
        assert_eq!(options_for_key(&core, &options), ["with-core"]);
    }

    #[test]
    fn a_migrated_formula_resolves_in_its_new_tap() {
        use super::super::tap::TapMigration;
        let moved = |tap: &str, name: &str| TapMigration {
            tap: tap.to_string(),
            name: name.to_string(),
        };
        let old_url = "https://github.com/cirruslabs/homebrew-cli.git";
        let new_url = "https://github.com/example/tools-mirror.git";
        let tap_urls = BTreeMap::from([("openai/tools".into(), new_url.into())]);
        let root = FormulaKey::new(
            "cirruslabs/cli/tart".into(),
            Some("cirruslabs/cli".into()),
            Some(old_url.into()),
        );
        assert_eq!(
            migration_key(&root, moved("openai/tools", "tart"), &tap_urls, 0).unwrap(),
            FormulaKey::new(
                "openai/tools/tart".into(),
                Some("openai/tools".into()),
                Some(new_url.into()),
            )
        );
        // the new tap is fetched from its own default URL, never the old tap's
        assert_eq!(
            migration_key(&root, moved("openai/tools", "tart"), &BTreeMap::new(), 0)
                .unwrap()
                .tap_url,
            None
        );

        // a dependency named without its tap
        let dependency = FormulaKey::new("softnet".into(), Some("cirruslabs/cli".into()), None);
        assert_eq!(dependency.display_name(), "cirruslabs/cli/softnet");
        assert_eq!(
            migration_key(&dependency, moved("homebrew/core", "softnet"), &tap_urls, 0).unwrap(),
            FormulaKey::new("softnet".into(), None, None)
        );

        let cask = migration_key(&root, moved("homebrew/cask", "tart"), &tap_urls, 0)
            .unwrap_err()
            .to_string();
        assert!(cask.contains("declare it as a cask"), "{cask}");
        let looping = migration_key(
            &root,
            moved("openai/tools", "tart"),
            &tap_urls,
            MAX_TAP_MIGRATIONS,
        )
        .unwrap_err()
        .to_string();
        assert!(looping.contains("giving up"), "{looping}");
    }

    /// A dry run sets aside a formula only when Ruby was all it lacked, and
    /// not when another request already resolved the same formula.
    #[test]
    fn a_dry_run_sets_aside_only_formulae_that_need_ruby() {
        use super::super::tap::RubyRequired;
        let tapped = |name: &str| {
            FormulaKey::new(
                format!("acme/tools/{name}"),
                Some("acme/tools".into()),
                None,
            )
        };
        let needs_ruby = |name: &str| {
            Report::from(RubyRequired {
                name: name.to_string(),
                refused: vec![],
                provisioned_refused: false,
            })
            .wrap_err(format!("failed to resolve Homebrew tap formula '{name}'"))
        };
        let canonical = HashMap::from([(tapped("w"), tapped("widget-cli"))]);
        let failed = vec![
            (tapped("widget"), true, needs_ruby("widget")),
            (tapped("gadget"), true, jdx_err::err!("tap is down")),
            (tapped("w"), true, needs_ruby("w")),
        ];
        let mut unplanned_keys = HashSet::new();
        let mut unplanned = vec![];
        let kept = set_aside_unplannable(failed, &canonical, &mut unplanned_keys, &mut unplanned);

        assert_eq!(
            kept.into_iter().map(|(key, ..)| key).collect::<Vec<_>>(),
            [tapped("gadget"), tapped("w")]
        );
        assert_eq!(unplanned_keys, HashSet::from([tapped("widget")]));
        assert_eq!(unplanned.len(), 1);
        assert_eq!(unplanned[0].0, "acme/tools/widget");
        assert!(
            unplanned[0]
                .1
                .starts_with("evaluating the tap definition for widget requires Ruby 3"),
            "{}",
            unplanned[0].1
        );
    }

    #[test]
    fn a_dependency_that_needs_ruby_keeps_that_error_when_core_lacks_it() {
        use super::super::tap::RubyRequired;
        let needs_ruby = || {
            Report::from(RubyRequired {
                name: "helper".to_string(),
                refused: vec![],
                provisioned_refused: false,
            })
        };
        let core = || jdx_err::err!("no core formula 'helper'");
        assert!(RubyRequired::caused(&core_fallback_error(
            needs_ruby(),
            core()
        )));
        let err = core_fallback_error(jdx_err::err!("tap is down"), core());
        assert_eq!(err.to_string(), "no core formula 'helper'");
    }

    /// A moved formula is found by the name its dependents asked for, and
    /// takes the options declared under that name.
    #[test]
    fn a_moved_formula_keeps_the_name_it_was_asked_by() {
        let mut moved = resolved(serde_json::json!({
            "name": "helper-ng", "tap": "new/tools", "versions": {"stable": "1.0"},
        }));
        // two old spellings, as a chain or two dependents can leave them
        moved.moved_from = vec![
            "old/tools/helper".to_string(),
            "Middle/homebrew-Tools/helper-v2".to_string(),
        ];
        let other = resolved(serde_json::json!({
            "name": "helper", "tap": "elsewhere/tools", "versions": {"stable": "2.0"},
        }));
        let closure = [moved, other];
        let by_name = formulae_by_name(&closure);
        for name in [
            "helper-ng",
            "new/tools/helper-ng",
            "old/tools/helper",
            "middle/tools/helper-v2",
        ] {
            assert_eq!(
                by_name.get(name).map(|rf| rf.formula.name.as_str()),
                Some("helper-ng"),
                "{name}"
            );
        }

        let dependent = |tap: &str, edges: &[(&str, &str)]| {
            let mut rf = resolved(serde_json::json!({
                "name": "app", "tap": tap, "versions": {"stable": "1.0"},
            }));
            rf.dependencies = edges
                .iter()
                .map(|(dep, identity)| (dep.to_string(), identity.to_string()))
                .collect();
            rf
        };
        let found = |by_name: &HashMap<Cow<'_, str>, &ResolvedFormula>,
                     dependent: &ResolvedFormula,
                     dep: &str| {
            dependency(by_name, dependent, dep).map(|rf| rf.formula.name.clone())
        };
        // the edge resolution recorded wins over a formula of the same name
        let app = dependent("old/tools", &[("helper", "new/tools/helper-ng")]);
        assert_eq!(
            found(&by_name, &app, "helper").as_deref(),
            Some("helper-ng")
        );
        // without one, a bare name means the formula of that name
        let app = dependent("old/tools", &[]);
        assert_eq!(found(&by_name, &app, "helper").as_deref(), Some("helper"));
        assert_eq!(
            found(&by_name, &app, "OLD/tools/helper").as_deref(),
            Some("helper-ng")
        );
        // and a name the closure lacks is looked up in the dependent's tap,
        // in any spelling of it
        let only_moved = [closure[0].clone()];
        let by_name = formulae_by_name(&only_moved);
        for tap in ["old/tools", "Old/homebrew-Tools"] {
            assert_eq!(
                found(&by_name, &dependent(tap, &[]), "helper").as_deref(),
                Some("helper-ng"),
                "{tap}"
            );
        }
        assert_eq!(
            found(&by_name, &dependent("other/tools", &[]), "helper"),
            None
        );

        let options =
            BTreeMap::from([("old/tools/helper".to_string(), vec!["with-x".to_string()])]);
        assert_eq!(
            configured_options(&closure[0].formula, &closure[0].moved_from, &options).unwrap(),
            Some(&vec!["with-x".to_string()])
        );
        assert_eq!(
            configured_options(&closure[0].formula, &[], &options).unwrap(),
            None
        );
    }

    #[test]
    fn a_name_that_reaches_a_resolved_formula_leads_to_it() {
        let core = FormulaKey::new("openssl@3".into(), None, None);
        let mut formulae = HashMap::from([(
            core.clone(),
            resolved(serde_json::json!({"name": "openssl@3", "versions": {"stable": "3.0"}})),
        )]);
        let mut canonical = HashMap::from([(core.clone(), core.clone())]);
        let mut on_request = HashSet::new();
        let mut runtime_only = HashSet::new();
        let mut state = Resolved {
            formulae: &mut formulae,
            canonical: &mut canonical,
            on_request: &mut on_request,
            runtime_only: &mut runtime_only,
        };
        // a tap formula's bare dependency, which core supplies
        let from_tap = FormulaKey::new("openssl@3".into(), Some("acme/tools".into()), None);
        let merge = merge_resolved(
            &from_tap,
            &core,
            false,
            vec![],
            &mut state,
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(merge, Merge::Merged);
        assert_eq!(state.canonical.get(&from_tap), Some(&core));

        let new = FormulaKey::new("zlib".into(), None, None);
        let merge =
            merge_resolved(&new, &new, false, vec![], &mut state, &BTreeMap::new()).unwrap();
        assert_eq!(merge, Merge::New(vec![]));
    }

    #[test]
    fn an_old_name_with_options_resolves_the_formula_again() {
        let new = FormulaKey::new("new/tools/widget".into(), Some("new/tools".into()), None);
        let mut formulae = HashMap::from([(
            new.clone(),
            resolved(serde_json::json!({
                "name": "widget", "tap": "new/tools", "versions": {"stable": "1.0"},
                "options": ["with-x"],
            })),
        )]);
        let mut canonical = HashMap::new();
        let mut on_request = HashSet::new();
        let mut runtime_only = HashSet::from([new.clone()]);
        let mut state = Resolved {
            formulae: &mut formulae,
            canonical: &mut canonical,
            on_request: &mut on_request,
            runtime_only: &mut runtime_only,
        };
        let old = FormulaKey::new("old/tools/widget".into(), Some("old/tools".into()), None);
        let options =
            BTreeMap::from([("old/tools/widget".to_string(), vec!["with-x".to_string()])]);
        let merge = merge_resolved(
            &old,
            &new,
            true,
            vec!["old/tools/widget".to_string()],
            &mut state,
            &options,
        )
        .unwrap();
        assert_eq!(merge, Merge::Replaced(vec!["old/tools/widget".to_string()]));
        assert!(state.formulae.is_empty());
        assert!(state.runtime_only.is_empty());

        // resolved again under another key: what led to the removed entry,
        // and the request for it, follow
        let alias = FormulaKey::new("gadget".into(), Some("new/tools".into()), None);
        let elsewhere = FormulaKey::new("widget".into(), Some("new/tools".into()), None);
        state.formulae.insert(
            new.clone(),
            resolved(serde_json::json!({
                "name": "widget", "tap": "new/tools", "versions": {"stable": "1.0"},
            })),
        );
        state.canonical.insert(alias.clone(), new.clone());
        state.on_request.insert(new.clone());
        let merge = merge_resolved(
            &alias,
            &elsewhere,
            false,
            vec!["old/tools/widget".to_string()],
            &mut state,
            &options,
        )
        .unwrap();
        assert!(matches!(merge, Merge::Replaced(_)));
        assert_eq!(state.canonical[&alias], elsewhere);
        assert_eq!(state.canonical[&new], elsewhere);
        assert!(state.on_request.contains(&elsewhere));
        assert!(!state.on_request.contains(&new));
    }

    #[test]
    fn moved_names_merge_without_repeats() {
        let mut moved_from = vec!["old/tools/helper".to_string()];
        merge_moved_from(
            &mut moved_from,
            vec![
                "old/tools/helper".to_string(),
                "other/tools/helper".to_string(),
            ],
        );
        assert_eq!(moved_from, ["old/tools/helper", "other/tools/helper"]);
    }
}
