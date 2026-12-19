//! Runtime dependency closure resolution, topologically sorted (deps first).

use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};

use eyre::{Report, bail};
use futures_util::stream::{self, StreamExt};

use super::api::{self, Formula};
use super::tag;
use crate::PackageRequest;
use eyre::Result;
use mise_settings::Settings;

#[derive(Debug, Clone)]
pub(super) struct ResolvedFormula {
    pub formula: Formula,
    pub tap_raw_base: Option<String>,
    pub tap_inferred: bool,
    /// directly requested in config (vs pulled in as a dependency)
    pub on_request: bool,
}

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
/// whichever spelling resolved it first.
fn configured_options<'a>(
    formula: &Formula,
    formula_options: &'a BTreeMap<String, Vec<String>>,
) -> Result<Option<&'a Vec<String>>> {
    let tap = formula.tap.as_deref().filter(|tap| *tap != "homebrew/core");
    let mut found: Option<&Vec<String>> = None;
    for name in formula.names() {
        let key = match tap {
            Some(tap) => format!("{tap}/{name}"),
            None => name.to_string(),
        };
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
/// tap formula's tap evaluates its definition with them selected. An alias or
/// old name can hide the formula's own options here; those are caught once the
/// formula is fetched, by `configured_options`.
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
    by_name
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
    provision_ruby: bool,
    purpose: ClosurePurpose,
) -> Result<Vec<ResolvedFormula>> {
    let mut tap_urls = configured_taps.clone();
    // Keep explicit request URLs available for callers without a tap config.
    for req in roots {
        if let (Some(tap), Some(url)) = (api::tap_name(&req.name), &req.tap_url) {
            tap_urls.entry(tap).or_insert_with(|| url.clone());
        }
    }
    let roots = roots
        .iter()
        .map(|req| {
            let tap_name = api::tap_name(&req.name)
                .or_else(|| req.tap_url.as_deref().and_then(api::tap_name_from_url));
            let tap_url = req
                .tap_url
                .clone()
                .or_else(|| tap_name.as_ref().and_then(|tap| tap_urls.get(tap).cloned()));
            FormulaKey::new(req.name.clone(), tap_name, tap_url)
        })
        .collect::<Vec<_>>();
    resolve_closure(&roots, &tap_urls, formula_options, provision_ruby, purpose).await
}

/// Resolve the runtime closure of `roots` into install order (dependencies
/// before dependents). Names are resolved through the API, so aliases map to
/// their canonical formula.
async fn resolve_closure(
    roots: &[FormulaKey],
    tap_urls: &BTreeMap<String, String>,
    formula_options: &BTreeMap<String, Vec<String>>,
    provision_ruby: bool,
    purpose: ClosurePurpose,
) -> Result<Vec<ResolvedFormula>> {
    let host_tag = tag::host_tag();
    let mut formulae: HashMap<FormulaKey, ResolvedFormula> = HashMap::new();
    // alias (or canonical name) -> canonical name, so repeated alias
    // occurrences in the dep graph don't re-fetch from the API
    let mut canonical: HashMap<FormulaKey, FormulaKey> = HashMap::new();
    let mut on_request: HashSet<FormulaKey> = HashSet::new();
    let mut runtime_only_keys: HashSet<FormulaKey> = HashSet::new();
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
                let options = options_for_key(&key, formula_options);
                let result =
                    fetch_validated_formula(&key, requested, provision_ruby, &options).await;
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
            let (mut formula, effective_tap_name, effective_tap_url) = match result {
                Ok(resolved) => resolved,
                Err(err) => {
                    failed.push((key, requested, err));
                    continue;
                }
            };
            if let Some(canonical_key) = canonical.get(&key).cloned() {
                if requested {
                    on_request.insert(canonical_key);
                }
                continue;
            }
            let canonical_key = FormulaKey::new(
                formula.name.clone(),
                effective_tap_name.clone(),
                effective_tap_url.clone(),
            );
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
                if let Some(options) = configured_options(&formula, formula_options)? {
                    // A tap definition was evaluated with the options the key
                    // spelled; one reached by another of its names is evaluated
                    // again with the formula's own, so its option-gated
                    // dependencies match what the build sees.
                    let mut wanted = options.clone();
                    wanted.sort();
                    wanted.dedup();
                    if formula.from_tap_source && wanted != options_for_key(&key, formula_options) {
                        let (again, _, _) =
                            fetch_validated_formula(&key, requested, provision_ruby, &wanted)
                                .await?;
                        let selected_tap = formula.tap.clone();
                        formula = again;
                        if formula.tap.is_none() {
                            formula.tap = selected_tap;
                        }
                    }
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
            bail!("unresolved dependency: {}", key.name);
        };
        ctx.visiting.push(key.clone());
        let tag = dep_tag(&resolved.formula, ctx.host_tag);
        for dep in closure_deps(&resolved.formula, &tag, ctx.runtime_only.contains(key)) {
            let dep_key = key.dependency(dep, ctx.tap_urls);
            let dep_key = ctx.canonical.get(&dep_key).cloned().unwrap_or(dep_key);
            visit(&dep_key, ctx)?;
        }
        ctx.visiting.pop();
        ctx.done.insert(key.clone());
        ctx.sorted.push(ResolvedFormula {
            on_request: ctx.on_request.contains(key),
            ..resolved.clone()
        });
        Ok(())
    }
    let mut keys: Vec<FormulaKey> = formulae.keys().cloned().collect();
    keys.sort_by(|a, b| {
        a.tap_name
            .cmp(&b.tap_name)
            .then_with(|| a.tap_url.cmp(&b.tap_url))
            .then_with(|| a.name.cmp(&b.name))
    }); // deterministic order
    let mut visit_ctx = VisitContext {
        host_tag: &host_tag,
        tap_urls,
        formulae: &formulae,
        canonical: &canonical,
        done: &mut done,
        visiting: &mut visiting,
        on_request: &on_request,
        runtime_only: &runtime_only_keys,
        sorted: &mut sorted,
    };
    for key in keys {
        visit(&key, &mut visit_ctx)?;
    }
    Ok(sorted)
}

async fn fetch_validated_formula(
    key: &FormulaKey,
    requested: bool,
    provision_ruby: bool,
    options: &[String],
) -> Result<(Formula, Option<String>, Option<String>)> {
    let resolved = fetch_formula_with_fallback(key, requested, provision_ruby, options).await?;
    validate_formula_identity(&resolved.0)?;
    Ok(resolved)
}

async fn fetch_formula_with_fallback(
    key: &FormulaKey,
    requested: bool,
    provision_ruby: bool,
    options: &[String],
) -> Result<(Formula, Option<String>, Option<String>)> {
    if !requested && key.tap_name.is_some() && api::split_tap_name(&key.name).is_none() {
        // Exact names, and aliases the bulk index on disk already knows
        // (`pkg-config` for `pkgconf`): a sibling formula from the same tap
        // 404s here, and resolving that through the alias index would
        // download it for nothing. Other aliases are resolved by the core
        // fallback below.
        match api::formula_exact_or_indexed_alias(&key.name).await {
            Ok(formula) => return Ok((formula, None, None)),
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
        provision_ruby,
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
            Ok((formula, effective_tap_name, effective_tap_url))
        }
        Err(err) if key.tap_name.is_some() && api::split_tap_name(&key.name).is_none() => {
            debug!(
                "brew: {} unavailable in tap metadata ({err}); falling back to core metadata",
                key.name
            );
            Ok((api::formula(&key.name).await?, None, None))
        }
        Err(err) => Err(err),
    }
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
            vec![(alias_key, true, eyre::eyre!("redundant alias failed"))],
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
            vec![(key, false, eyre::eyre!("metadata failed"))],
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
            configured_options(&formula, &by_alias).unwrap(),
            Some(&vec!["with-extras".to_string()])
        );
        // a bare name is a core formula, not this tap's
        let core = options(&[("widget", "with-extras")]);
        assert_eq!(configured_options(&formula, &core).unwrap(), None);
        let conflicting = options(&[
            ("acme/tools/widget", "with-extras"),
            ("acme/tools/gadget", "with-docs"),
        ]);
        assert!(configured_options(&formula, &conflicting).is_err());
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
}
