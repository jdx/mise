//! The source SRI is the artifact checksum. The record also binds the
//! attribute, system, derivation, output, version and predicted main program.
use super::super::{admission::admit, hosted, install, nixpkgs};
use super::{CatalogVersions, Output, PlatformInfo, Record, Source, check_pin, target};
use crate::backend::version_match::fuzzy_match_versions;
use crate::ui::resolve_progress;
use base64::{Engine, prelude::BASE64_STANDARD};
use itertools::Itertools;
use jdix_lib::nix::InstallError;
use jdix_lib::nix::nixpkgs::{
    LargeSource, Record as NixpkgsRecord, SelectError, Tool, select_tool,
};
use jdx_err::{Result, ensure, err};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};

pub(super) const PREFIX: &str = "nixpkgs-v1-sha256:";
/// The record of a package that the cache did not have, so that mise builds it. Older versions
/// of mise refuse such an entry, and nobody can take it for one that the cache signed.
pub(super) const BUILD_PREFIX: &str = "nixpkgs-build-v1-sha256:";

/// The prefix of a record made by evaluating nixpkgs.
fn record_prefix(record: &str) -> Option<&'static str> {
    [PREFIX, BUILD_PREFIX]
        .into_iter()
        .find(|prefix| record.starts_with(prefix))
}

pub(in super::super) fn is_build(info: Option<&PlatformInfo>) -> bool {
    info.and_then(|info| info.nix_record.as_deref())
        .is_some_and(|record| record.starts_with(BUILD_PREFIX))
}

pub(super) fn checksum(hash: &str) -> Result<String> {
    Ok(format!("sha256:{}", hex::encode(nixpkgs::digest(hash)?)))
}

#[derive(Debug, thiserror::Error)]
#[error("verified hosted Nix shard has no matching version")]
pub(super) struct MissingVersion;

pub(super) fn fallback<T>(lookup: &Result<T>) -> bool {
    lookup.as_ref().is_err_and(|e| {
        e.is::<hosted::Absent>() || e.is::<hosted::Unavailable>() || e.is::<MissingVersion>()
    })
}

/// The pinned nixpkgs answered, and it cannot provide the requested tool.
/// Looking elsewhere or trying again does not change that, so this is the
/// whole message, without the lookup steps that led to it.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(super) struct Refused(String);

/// A lookup in the pinned nixpkgs that followed a miss in the hosted index
/// failed. Name both steps, unless the answer is about the tool itself.
pub(in super::super) fn fallback_error(error: jdx_err::Report) -> jdx_err::Report {
    if error.is::<Refused>() || error.is::<nixpkgs::NoSpace>() {
        return error;
    }
    error.wrap_err("no hosted Nix index entry available and pinned nixpkgs selection failed")
}

/// The nixpkgs package for a program or another common name, where nixpkgs has no package
/// of that name. Each one has the program. Leave out a name that several packages could
/// stand for.
fn package_for(name: &str) -> Option<&'static str> {
    Some(match name {
        "aws" => "awscli2",
        "awk" => "gawk",
        "az" => "azure-cli",
        "btm" => "bottom",
        "difft" => "difftastic",
        "dot" => "graphviz",
        "dotnet" => "dotnet-sdk",
        "erl" => "erlang",
        "gcloud" => "google-cloud-sdk",
        "golang" => "go",
        "gpg" => "gnupg",
        "grep" => "gnugrep",
        "http" => "httpie",
        "hx" => "helix",
        "iex" => "elixir",
        "java" => "jdk",
        "magick" => "imagemagick",
        "make" => "gnumake",
        "mvn" => "maven",
        "node" | "npm" | "npx" => "nodejs",
        "nu" => "nushell",
        "nvim" => "neovim",
        "pip" => "python3Packages.pip",
        "postgres" | "psql" => "postgresql",
        "protoc" => "protobuf",
        "redis-server" => "redis",
        "rg" => "ripgrep",
        "sed" => "gnused",
        "sqlite3" => "sqlite",
        "ssh" => "openssh",
        "tar" => "gnutar",
        "tsc" => "typescript",
        _ => return None,
    })
}

/// Say what is wrong with the tool the user named, where the evaluator only
/// says what stopped it. `exists` tells whether nixpkgs provides a package, and is only
/// asked about one to suggest.
fn explain(attr: &str, error: SelectError, exists: impl FnOnce(&str) -> bool) -> jdx_err::Report {
    let reason = error.to_string();
    // The evaluator adds positions inside nixpkgs on later lines.
    let first = reason.lines().next().unwrap_or_default();
    let missing = |name: &str| first.ends_with(&format!("missing attribute {name:?}"));
    let message = if matches!(error, SelectError::InvalidRequest) {
        format!(
            "nix:{attr} is not a nixpkgs attribute path, such as nix:jq or nix:python3Packages.pip"
        )
    } else if attr.split('.').any(missing) {
        match package_for(attr).filter(|package| exists(package)) {
            Some(package) => format!("nixpkgs has no package {attr}. Use nix:{package} instead"),
            None => format!(
                "nixpkgs has no package {attr}. Find its name at https://search.nixos.org/packages"
            ),
        }
    } else if let Some((_, refusal)) = reason.split_once("Refusing to evaluate package ") {
        // What follows is advice on Nix settings, which mise does not read.
        let refusal: Vec<_> = refusal
            .lines()
            .map(str::trim)
            .take_while(|line| {
                !line.is_empty() && !line.starts_with("a) ") && !line.starts_with("See also")
            })
            .collect();
        format!(
            "nixpkgs does not allow nix:{attr}, and mise has no setting to allow it. Use another backend. \
             nixpkgs says: package {}",
            refusal.join(" ")
        )
    } else if first.ends_with("exceeds evaluator limits") {
        format!(
            "nix:{attr} is too large for mise to evaluate from nixpkgs. Use another backend for it"
        )
    } else if missing("type") {
        // Every package has a type. A group of packages has none.
        format!(
            "nix:{attr} is not a package in nixpkgs. Find its name at https://search.nixos.org/packages"
        )
    } else if matches!(error, SelectError::InvalidOutput) {
        format!("mise cannot install nix:{attr} from nixpkgs. Use another backend for it")
    } else {
        return jdx_err::Report::new(error).wrap_err(format!("cannot use nix:{attr}"));
    };
    Refused(message).into()
}

fn locked_source(info: &PlatformInfo) -> Result<nixpkgs::Source> {
    let hex = info
        .checksum
        .as_deref()
        .and_then(|s| s.strip_prefix("sha256:"))
        .ok_or_else(|| err!("missing nixpkgs checksum"))?;
    let hash = format!("sha256-{}", BASE64_STANDARD.encode(hex::decode(hex)?));
    let source = nixpkgs::locked_source(&hash)?;
    ensure!(
        info.url == source.url(),
        "mise.lock differs from the pinned nixpkgs revision or origin"
    );
    Ok(source)
}

// A lock chooses the lookup path before any refresh. An explicit source
// conflict or a malformed lock is never an invitation to try another one.
pub(super) fn replay(source: Source, info: Option<&PlatformInfo>) -> Result<bool> {
    let Some(info) = info else {
        return Ok(source == Source::Nixpkgs);
    };
    if let Some(prefix) = info.nix_record.as_deref().and_then(record_prefix) {
        check_pin(Some(info), prefix)?;
        locked_source(info)?;
        Ok(true)
    } else {
        ensure!(
            source != Source::Nixpkgs,
            "cannot replay a catalog lock with MISE_NIX_INDEX=nixpkgs"
        );
        Ok(false)
    }
}

pub(super) async fn versions(name: &str, platform: &str) -> Result<CatalogVersions> {
    let version = evaluate(name, platform, None, None, false)
        .await?
        .version()
        .to_owned();
    Ok(CatalogVersions {
        versions: vec![version.clone()],
        preferred: Some(version),
    })
}

// Only memoize the evaluator result. Source::with_source returns verified
// bytes for every lookup, including a cache hit.
// Rebuild the origin, version check and lock identity outside the memo.
const MAX_TOOLS: usize = 32;
const MAX_RETAINED_VERSION_BYTES: usize = 4096;

#[derive(Clone, PartialEq, Eq)]
struct Key {
    source: String,
    system: String,
    attr: String,
}

/// Lookups of different tools run at the same time. Lookups of the same tool
/// wait for one evaluation and share it.
struct Tools {
    state: Mutex<State>,
    ended: Condvar,
}

struct State {
    /// The newest results first, at most [MAX_TOOLS].
    results: VecDeque<(Key, Arc<Tool>)>,
    /// What lookups are evaluating now, each key once.
    running: Vec<(Key, Pending)>,
}

/// Set when the evaluation succeeds. Waiting lookups hold it too, so they get
/// a result that is not retained.
type Pending = Arc<OnceLock<Arc<Tool>>>;

/// An evaluation that others wait for, until dropped.
struct Running<'a>(&'a Tools, &'a Key);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.state().running.retain(|(key, _)| key != self.1);
        self.0.ended.notify_all();
    }
}

impl Tools {
    const fn new() -> Self {
        Self {
            state: Mutex::new(State {
                results: VecDeque::new(),
                running: Vec::new(),
            }),
            ended: Condvar::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn select(&self, source: &LargeSource<'_>, system: &str, attr: &str) -> Result<Arc<Tool>> {
        let key = Key {
            source: source.nar_hash().into(),
            system: system.into(),
            attr: attr.into(),
        };
        self.share(&key, || {
            let _permit = admit();
            resolve_progress::status("evaluating nixpkgs");
            let select = |attr: &str| select_tool(source, system, attr);
            select(attr).map_err(|error| explain(attr, error, |other| select(other).is_ok()))
        })
    }

    /// The result for `key`, from `evaluate` if no other lookup has it. After
    /// a failure the next waiting lookup evaluates, and the rest keep waiting.
    fn share(&self, key: &Key, evaluate: impl FnOnce() -> Result<Tool>) -> Result<Arc<Tool>> {
        let mut state = self.state();
        loop {
            if let Some((_, tool)) = state.results.iter().find(|(k, _)| k == key) {
                return Ok(Arc::clone(tool));
            }
            let Some((_, pending)) = state.running.iter().find(|(k, _)| k == key) else {
                break;
            };
            let pending = Arc::clone(pending);
            state = self.ended.wait(state).unwrap_or_else(|e| e.into_inner());
            if let Some(tool) = pending.get() {
                return Ok(Arc::clone(tool));
            }
        }
        let pending = Pending::default();
        state.running.push((key.clone(), Arc::clone(&pending)));
        drop(state);
        let _running = Running(self, key);
        let tool = Arc::new(evaluate()?);
        let _ = pending.set(Arc::clone(&tool));
        // Unlike store paths and program names, versions are arbitrary strings.
        // Still accept unusually large values, but don't retain them.
        if tool.output().record().version.len() <= MAX_RETAINED_VERSION_BYTES {
            let results = &mut self.state().results;
            results.push_front((key.clone(), Arc::clone(&tool)));
            results.truncate(MAX_TOOLS);
        }
        Ok(tool)
    }
}

/// The attributes that can have `version` where `attr` has another one, such as nodejs_22
/// for nodejs@22 and python312 for python3@3.12. Exact ones first.
fn versioned_names(attr: &str, version: &str) -> Vec<String> {
    let base = attr.trim_end_matches(|c: char| c.is_ascii_digit() || c == '_');
    // A request for v22 also matches 22.22.3.
    let version = version.strip_prefix(['v', 'V']).unwrap_or(version);
    let numbers: Vec<_> = version
        .split('.')
        .take(2)
        .take_while(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        .collect();
    (1..=numbers.len())
        .rev()
        .map(|count| &numbers[..count])
        .flat_map(|numbers| {
            // Such as julia_112 for 1.12, which is the first name again for one number.
            let joined = format!("{base}_{}", numbers.concat());
            [
                Some(format!("{base}_{}", numbers.join("_"))),
                Some(format!("{base}{}", numbers.concat())),
                (numbers.len() > 1).then_some(joined),
            ]
        })
        .flatten()
        .filter(|name| !base.is_empty() && name != attr)
        .collect()
}

/// The attributes that can have an older release than `version` of `attr`, newest first: up
/// to three minor and two major releases back.
fn older_names(attr: &str, version: &str) -> Vec<String> {
    let mut numbers = version
        .split('.')
        .map_while(|part| part.parse::<u32>().ok());
    let Some(major) = numbers.next() else {
        return Vec::new();
    };
    let minors = numbers
        .next()
        .into_iter()
        .flat_map(|minor| (1..=3).filter_map(move |back| minor.checked_sub(back)))
        .map(|minor| format!("{major}.{minor}"));
    let majors = (1..=2)
        .filter_map(|back| major.checked_sub(back))
        .filter(|major| *major > 0)
        .map(|major| major.to_string());
    minors
        .chain(majors)
        .flat_map(|older| versioned_names(attr, &older))
        .unique()
        .collect()
}

/// Whether `found` is surely an older version than `selected`: the first of their numbers that
/// differs is smaller. An unversioned name can have a newer release, as python3 for python312.
/// No other text has an order, so this says no there.
fn is_older(found: &str, selected: &str) -> bool {
    let number = |part: &str| part.parse::<u64>().ok();
    found
        .split('.')
        .zip(selected.split('.'))
        .map_while(|(found, selected)| Some((number(found)?, number(selected)?)))
        .find(|(found, selected)| found != selected)
        .is_some_and(|(found, selected)| found < selected)
}

/// Whether two packages have the same program in different versions. A name with a number
/// says nothing: odin is a compiler and odin2 a synthesizer.
fn same_program(a: &Tool, b: &Tool) -> bool {
    let (one, two) = (a.record(), b.record());
    if one.main_program == two.main_program {
        return true;
    }
    // python3.14 and python3.12 are both of python3. boltctl of one bolt and bolt of another
    // are of unrelated packages.
    let stem = |program: &str| {
        program
            .replace(|c: char| c.is_ascii_digit() || "._-".contains(c), "")
            .to_lowercase()
    };
    stem(&one.main_program) == stem(&two.main_program)
        && package_name(&one.selection)
            .is_some_and(|name| package_name(&two.selection).is_some_and(|other| name == other))
}

/// The name of a package without its version, if its store path has both.
fn package_name(record: &NixpkgsRecord) -> Option<&str> {
    let (_, name) = record
        .store_path
        .strip_prefix("/nix/store/")?
        .split_once('-')?;
    let (name, _) = name.split_once(&format!("-{}", record.version))?;
    (!name.is_empty() && !record.version.is_empty()).then_some(name)
}

/// What to use instead of `tool` for `version`, which it doesn't have. Only for an error:
/// this evaluates other packages.
fn versioned_tool(
    tool: &Tool,
    version: &str,
    select: impl Fn(&str) -> Option<Tool>,
) -> Option<Tool> {
    let selected = &tool.output().record().version;
    versioned_names(&tool.record().selection.attr, version)
        .into_iter()
        .filter_map(|name| select(&name))
        .find(|found| {
            // nodejs_22 can lack 22.1, so match what was asked for, as a request does.
            let has = &found.output().record().version;
            has != selected
                && !fuzzy_match_versions(vec![has.clone()], version, true).is_empty()
                && same_program(tool, found)
        })
}

/// The selection for `attr`, and the output that this name stands for if that is another one,
/// as `nc` of libressl for netcat. With a lockfile entry this is what the entry has, so that an
/// entry from before mise knew such outputs still works. The entry of another platform decides
/// too, so that a tool has the same programs everywhere. `select` evaluates `attr` for a system.
fn locked_choice(
    tool: Arc<Tool>,
    locked: Option<&PlatformInfo>,
    select: impl Fn(&str) -> Result<Arc<Tool>>,
) -> Result<(Arc<Tool>, Option<Arc<Tool>>)> {
    let Some(named) = tool.named_output().map(Arc::new) else {
        return Ok((tool, None));
    };
    let Some((info, digest)) = locked.and_then(|info| {
        let (_, digest) = info.nix_record.as_deref()?.rsplit_once(':')?;
        Some((info, digest))
    }) else {
        return Ok((tool, Some(named)));
    };
    let is = |tool: &Tool| Ok::<_, jdx_err::Report>(record_digest(&info.url, tool)? == digest);
    if is(&tool)? {
        return Ok((tool, None));
    }
    if is(&named)? {
        return Ok((named, None));
    }
    let own = &tool.output().record().system;
    let mut failure = None;
    for (_, system) in SYSTEMS {
        if system == own {
            continue;
        }
        let other = match select(system) {
            Ok(other) => other,
            // nixpkgs does not have it there, so the entry is not from there.
            Err(error) if error.is::<Refused>() => continue,
            Err(error) => {
                failure = Some(error);
                continue;
            }
        };
        if is(&other)? {
            return Ok((tool, None));
        }
        if let Some(other) = other.named_output()
            && is(&other)?
        {
            return Ok((named, None));
        }
    }
    // A new selection could be another output than the one that the entry has.
    if let Some(error) = failure {
        return Err(error.wrap_err(format!(
            "cannot find out which output of nix:{} is in mise.lock",
            tool.output().record().attr
        )));
    }
    Ok((tool, Some(named)))
}

/// The platforms that nixpkgs has packages for, and what it calls them.
const SYSTEMS: [(&str, &str); 3] = [
    ("linux-x64", "x86_64-linux"),
    ("linux-arm64", "aarch64-linux"),
    ("macos-arm64", "aarch64-darwin"),
];

/// The output that a name stands for, on the platform of the selection and on all that have it.
#[derive(Debug, Clone)]
pub(super) struct Named {
    pub(super) own: Arc<Tool>,
    pub(super) all: Vec<(&'static str, Arc<Tool>)>,
    /// The default outputs on the platforms in `all`.
    pub(super) default: Vec<(&'static str, Arc<Tool>)>,
    /// Platforms where mise could not find out what the package is.
    pub(super) unknown: Vec<&'static str>,
}

impl Named {
    fn new(own: Arc<Tool>, select: impl Fn(&str) -> Result<Arc<Tool>>) -> Self {
        let (mut all, mut default, mut unknown) = (vec![], vec![], vec![]);
        for (platform, system) in SYSTEMS {
            match select(system) {
                Ok(tool) => {
                    if let Some(named) = tool.named_output() {
                        all.push((platform, Arc::new(named)));
                        default.push((platform, tool));
                    }
                }
                // A platform without the package is in no lockfile entry.
                Err(error) if error.is::<Refused>() => {}
                Err(error) => {
                    debug!("{}: {platform}: {error:#}", own.output().record().attr);
                    unknown.push(platform);
                }
            }
        }
        Self {
            own,
            all,
            default,
            unknown,
        }
    }
}

/// What a lockfile entry has of a selection from the nixpkgs at `url`.
fn record_digest(url: &Option<String>, tool: &Tool) -> Result<String> {
    let record = serde_json::to_vec(&(url, tool.record()))?;
    Ok(hex::encode(Sha256::digest(record)))
}

/// If the package has another version and `suggest` is set, the error names a package that
/// has `version`. That evaluates more packages.
pub(super) async fn evaluate(
    name: &str,
    platform: &str,
    version: Option<&str>,
    locked: Option<&PlatformInfo>,
    suggest: bool,
) -> Result<Output> {
    let (platform, system) = target(name, platform)?;
    let attr = name.to_owned();
    let source = locked.map(locked_source).transpose()?;
    let locked = locked.cloned();
    let has_version = version.is_some();
    let wanted = version.filter(|_| suggest).map(str::to_owned);
    let ((tool, named, instead), url) = resolve_progress::spawn_blocking(move || -> Result<_> {
        let lookup = |source: &LargeSource<'_>| {
            static TOOLS: Tools = Tools::new();
            let tool = TOOLS.select(source, system, &attr)?;
            let (tool, named) = locked_choice(tool, locked.as_ref(), |system| {
                TOOLS.select(source, system, &attr)
            })?;
            // Only a selection of a version is for a lockfile or an install.
            let named = named
                .filter(|_| has_version)
                .map(|own| Named::new(own, |system| TOOLS.select(source, system, &attr)));
            // Not kept in TOOLS, which has the tools that were asked for.
            let candidate = |attr: &str| {
                let _permit = admit();
                select_tool(source, system, attr).ok()
            };
            let instead = wanted
                .as_deref()
                .filter(|version| *version != tool.output().record().version)
                .and_then(|version| versioned_tool(&tool, version, candidate));
            Ok((tool, named, instead))
        };
        if let Some(source) = source {
            Ok((source.with_source(lookup)?, source.url()))
        } else {
            let found = nixpkgs::with_source(lookup)?;
            let pin = &found.0.output().record().source_nar_hash;
            ensure!(
                pin == &nixpkgs::source_hash()?,
                "nixpkgs source changed during selection"
            );
            let url = nixpkgs::locked_source(pin)?.url();
            Ok((found, url))
        }
    })
    .await??;
    let mut output = from_tool(tool, platform, version, url, instead.as_ref())?;
    output.named = named;
    Ok(output)
}

/// Why `mise lock` leaves out `platform`, if `error` is that it cannot provide `version` of
/// the tool there while another platform can.
///
/// One revision can give a package another version string per platform, such as openjdk
/// 21.0.13.1+2 on Linux and 21.0.13.1 on macOS. The hosted index can also have a version for
/// some platforms that the pinned nixpkgs does not have. If no platform has `version`, it is
/// from another revision instead. While the hosted index can't be reached, it may have
/// `version`. `pinned` is the lockfile entry whose nixpkgs was used instead of the current one.
pub(in super::super) async fn left_out(
    error: &jdx_err::Report,
    name: &str,
    platform: &str,
    version: &str,
    pinned: Option<&PlatformInfo>,
) -> Option<String> {
    // Without evaluation, safe mode has only the hosted index to lock from.
    let not_evaluated = error.is::<nixpkgs::SafeMode>();
    let about_tool = error.is::<Refused>() || error.is::<SelectError>();
    if !(about_tool || not_evaluated) || error.is::<hosted::Unavailable>() {
        return None;
    }
    let (platform, _) = target(name, platform).ok()?;
    let mut elsewhere = false;
    for other in ["linux-x64", "linux-arm64", "macos-arm64"] {
        if other != platform
            && Output::fetch(name, other, version, pinned, false)
                .await
                .is_ok()
        {
            elsewhere = true;
            break;
        }
    }
    if !elsewhere {
        return None;
    }
    let reason = if not_evaluated {
        "the hosted Nix index does not have it, and safe mode does not evaluate nixpkgs".into()
    } else if let Ok(provided) = evaluate(name, platform, None, pinned, false).await {
        format!(
            "pinned nixpkgs provides nix:{name}@{} there",
            provided.version()
        )
    } else {
        "pinned nixpkgs does not provide it there".into()
    };
    Some(format!(
        "nix:{name}@{version} is not available for {platform}: {reason}"
    ))
}

/// What to say about `error`, from installing `output`: only the reason if the package has no
/// program. If the cache has no build of it, the error says that and names an older release
/// that the cache does have. With `build`, the user lets mise build the tool, but not the
/// lockfile.
pub(in super::super) async fn explain_not_built(
    output: &Output,
    build: bool,
    error: jdx_err::Report,
) -> jdx_err::Report {
    let Record::Native(tool) = &output.record else {
        return error;
    };
    if let Some(InstallError::Local(cause)) = error.downcast_ref() {
        let cause = cause.to_string();
        if cause.contains(" has no program to run") {
            // The whole answer. That it was found while publishing does not matter.
            return Refused(cause).into();
        }
    }
    if !error.is::<install::NotBuilt>() {
        return error;
    }
    debug!("{error:#}");
    let instead = older_build(Arc::clone(tool), output.platform)
        .await
        .unwrap_or_else(|err| {
            debug!("cannot look for an older release: {err:#}");
            None
        })
        .map_or_else(String::new, |(attr, version)| {
            format!("nix:{attr}, which provides {version}, or ")
        });
    Refused(format!(
        "pinned nixpkgs has no prebuilt package of nix:{}@{} for {}, and mise does not build \
         it. Use {instead}another backend for it. {}",
        output.name(),
        output.version(),
        output.platform,
        if build {
            format!(
                "mise.lock expects a prebuilt one. To build it, run `mise lock nix:{}` first",
                output.name()
            )
        } else {
            to_build(output.name(), output.version())
        },
    ))
    .into()
}

/// How to let mise build a tool.
pub(in super::super) fn to_build(name: &str, version: &str) -> String {
    format!(
        "To build it on this machine, set `\"nix:{name}\" = {{ version = \"{version}\", \
         build = true }}`. A build can take long and needs several GB of disk space"
    )
}

/// The attribute and version of an older release of `tool` that the cache has.
async fn older_build(tool: Arc<Tool>, platform: &'static str) -> Result<Option<(String, String)>> {
    let (_, system) = target(tool.output().record().attr.as_str(), platform)?;
    let cache = install::transport();
    tokio::task::spawn_blocking(move || {
        let selected = &tool.record().selection;
        let select = |source: &LargeSource<'_>, attr: &str| {
            let _permit = admit();
            select_tool(source, system, attr).ok()
        };
        nixpkgs::locked_source(&selected.source_nar_hash)?.with_source(|source| {
            Ok(older_names(&selected.attr, &selected.version)
                .into_iter()
                .filter_map(|attr| select(source, &attr))
                .find(|found| {
                    let record = found.output().record();
                    is_older(&record.version, &selected.version)
                        && same_program(&tool, found)
                        && install::has_build(&cache, &record.store_path)
                })
                .map(|found| {
                    let record = found.output().record();
                    (record.attr.clone(), record.version.clone())
                }))
        })
    })
    .await?
}

/// What to say if the attribute names an output that is not the installed one.
pub(super) fn ignored_output(tool: &Tool) -> Option<String> {
    let asked = tool.ignored_output()?;
    let selected = tool.output().record();
    Some(format!(
        "nix:{} names the output `{asked}`, but mise installs `{}`, the output with the programs",
        selected.attr, selected.output
    ))
}

pub(super) fn from_tool(
    tool: Arc<Tool>,
    platform: &'static str,
    version: Option<&str>,
    url: Option<String>,
    instead: Option<&Tool>,
) -> Result<Output> {
    let record = tool.record();
    let selected = &record.selection;
    ensure!(
        selected.version != "latest",
        "expected a concrete Nix version for {}",
        selected.attr
    );
    if let Some(version) = version.filter(|v| *v != selected.version) {
        let instead = instead.map_or_else(String::new, |tool| {
            let selection = &tool.record().selection;
            format!(
                "use nix:{}, which provides {}, ",
                selection.attr, selection.version
            )
        });
        return Err(Refused(format!(
            "nix:{attr}@{version} is not available: pinned nixpkgs provides nix:{attr}@{} on \
             {platform}. Request that version, {instead}or use another backend for {version}",
            selected.version,
            attr = selected.attr,
        ))
        .into());
    }
    let digest = record_digest(&url, &tool)?;
    Ok(Output {
        record: Record::Native(tool),
        identity: format!("{PREFIX}{digest}"),
        url,
        platform,
        man: None,
        build: false,
        named: None,
        not_named: None,
    })
}

/// The digest of the output with the man pages of `tool`, made as the one of the tool.
pub(super) fn man_identity(tool: &Tool, url: Option<&str>) -> Option<String> {
    let record = tool.man_output()?.record();
    let data = serde_json::to_vec(&(url, record)).expect("a record is plain data");
    Some(format!("{PREFIX}{}", hex::encode(Sha256::digest(data))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::AssertUnwindSafe;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    fn archive(version: &str) -> Vec<u8> {
        let mut nar = Vec::new();
        let module = r#"{ system, ... }: let d = derivation {
          inherit system; name = "sample"; builder = "/unused"; outputs = [ "out" "bin" ];
        } // { version = "rolling"; meta.mainProgram = "sample"; };
        in { inherit d; alias = d; }"#
            .replace("rolling", version);
        for token in [
            "nix-archive-1",
            "(",
            "type",
            "directory",
            "entry",
            "(",
            "name",
            "default.nix",
            "node",
            "(",
            "type",
            "regular",
            "contents",
            &module,
            ")",
            ")",
            ")",
        ] {
            nar.extend((token.len() as u64).to_le_bytes());
            nar.extend(token.as_bytes());
            nar.resize(nar.len().next_multiple_of(8), 0);
        }
        nar
    }

    #[test]
    fn memo_reuses_only_verified_selections_and_evicts_old_entries() -> Result<()> {
        let tools = Tools::new();
        let bytes = archive("rolling");
        let pin =
            |bytes: &[u8]| format!("sha256-{}", BASE64_STANDARD.encode(Sha256::digest(bytes)));
        let hash = pin(&bytes);
        let source = LargeSource::verify(&bytes, &hash)?;
        let first = tools.select(&source, "x86_64-linux", "d")?;
        let hit = tools.select(&LargeSource::verify(&bytes, &hash)?, "x86_64-linux", "d")?;
        assert!(Arc::ptr_eq(&first, &hit));
        assert!(tools.select(&source, "x86_64-linux", "absent").is_err());
        let long = archive(&"x".repeat(MAX_RETAINED_VERSION_BYTES + 1));
        assert!(LargeSource::verify(&long, &hash).is_err());
        let oversized = LargeSource::verify(&long, &pin(&long))?;
        tools.select(&oversized, "x86_64-linux", "d")?;
        assert_eq!(tools.state().results.len(), 1);

        for i in 0..MAX_TOOLS {
            let version = i.to_string();
            let other = archive(&version);
            let source = LargeSource::verify(&other, &pin(&other))?;
            let next = tools.select(&source, "x86_64-linux", "d")?;
            assert_eq!(next.output().record().version, version);
        }
        assert_eq!(tools.state().results.len(), MAX_TOOLS);
        let again = tools.select(&source, "x86_64-linux", "d")?;
        assert!(!Arc::ptr_eq(&first, &again));
        assert_eq!(first.record(), again.record());
        Ok(())
    }

    #[test]
    fn a_named_output_that_is_not_installed_is_reported() -> Result<()> {
        let bytes = jdix_store::source::nar_from_files([(
            "default.nix",
            br#"{ system, ... }: let
              d = derivation {
                inherit system; name = "sample"; builder = "/unused"; outputs = [ "bin" "dev" ];
              };
              named = output: output // { version = "1"; };
            in { sample = named d // { bin = named d.bin; dev = named d.dev; }; }"#
                .as_slice(),
            false,
        )])?;
        let source = LargeSource::verify(&bytes, &jdix_store::source::nar_hash(&bytes))?;
        let message = |attr: &str| -> Result<_> {
            Ok(ignored_output(&select_tool(&source, "x86_64-linux", attr)?))
        };
        assert_eq!(message("sample")?, None);
        assert_eq!(message("sample.bin")?, None);
        assert_eq!(
            message("sample.dev")?.as_deref(),
            Some(
                "nix:sample.dev names the output `dev`, but mise installs `bin`, the output with \
                 the programs"
            )
        );
        Ok(())
    }

    #[test]
    fn man_pages_are_only_installed_if_the_lock_names_them() -> Result<()> {
        let bytes = jdix_store::source::nar_from_files([(
            "default.nix",
            br#"{ system, ... }: { d = derivation {
              inherit system; name = "sample"; builder = "/unused"; outputs = [ "bin" "man" ];
            } // { version = "1"; meta.outputsToInstall = [ "bin" "man" ]; }; }"#
                .as_slice(),
            false,
        )])?;
        let source = LargeSource::verify(&bytes, &jdix_store::source::nar_hash(&bytes))?;
        let tool = Arc::new(select_tool(&source, "x86_64-linux", "d")?);
        let output = || from_tool(Arc::clone(&tool), "linux-x64", None, None, None);
        // As an earlier mise locked it.
        let old = output()?.lock();
        assert_eq!(old.nix_man, None);
        let kept = output()?.keep_man(&old);
        assert!(kept.man_output().is_none());
        assert_eq!(kept.lock(), old);
        kept.check_lock(Some(&old))?;

        let mut named = old.clone();
        named.nix_man = man_identity(&tool, None);
        assert!(named.nix_man.is_some() && named.nix_man != named.nix_record);
        let kept = output()?.keep_man(&named);
        assert_eq!(kept.man_output().unwrap().record().output, "man");
        assert_eq!(kept.lock(), named);
        kept.check_lock(Some(&named))?;
        check_pin(Some(&named), PREFIX)?;
        // A build has only the output with the programs, whenever it is selected.
        for built in [
            output()?.keep_man(&named).with_build(true),
            output()?.with_build(true).keep_man(&named),
        ] {
            assert!(built.man_output().is_none());
            assert_eq!(built.lock().nix_man, None);
        }
        // The receipt of the tool stays, so nothing is installed again.
        assert_eq!(super::super::receipt(&named)?, super::super::receipt(&old)?);

        let mut wrong = named.clone();
        wrong.nix_man = Some(format!("{PREFIX}{}", "0".repeat(64)));
        let kept = output()?.keep_man(&wrong);
        assert!(kept.check_lock(Some(&wrong)).is_err());
        wrong.nix_man = Some("other".into());
        assert!(check_pin(Some(&wrong), PREFIX).is_err());
        Ok(())
    }

    #[test]
    fn older_releases_have_the_names_that_nixpkgs_gives_them() {
        let names = older_names("julia", "1.13.0");
        assert_eq!(names[..3], ["julia_1_12", "julia112", "julia_112"]);
        let has = |names: &[String], name| names.iter().any(|found| found == name);
        assert!(has(&names, "julia_110"));
        assert!(!has(&names, "julia_19"));
        assert!(has(&older_names("nodejs", "24.0.1"), "nodejs_22"));
        assert!(has(&older_names("python314", "3.14.2"), "python313"));
        // At most this many packages are evaluated for an error.
        assert_eq!(older_names("sample", "24.15.0").len(), 15);
        for version in ["", "unstable", "2026-12", "0", "1"] {
            assert_eq!(older_names("sample", version), Vec::<String>::new());
        }
    }

    #[test]
    fn only_a_smaller_number_makes_a_version_older() {
        for (found, selected) in [
            ("1.12.5", "1.13.0"),
            ("1.9", "1.10"),
            ("3.12.9", "3.12.10"),
            ("1.12.5", "1.13.0-rc1"),
            ("2025.12", "2026.1"),
        ] {
            assert!(is_older(found, selected), "{found} {selected}");
            assert!(!is_older(selected, found), "{selected} {found}");
        }
        for (a, b) in [
            ("1.2", "1.2"),
            ("1.2", "1.2.3"),
            ("1.2-a", "1.2-b"),
            ("a", "1"),
        ] {
            assert!(!is_older(a, b) && !is_older(b, a), "{a} {b}");
        }
    }

    #[test]
    fn overlapping_lookups_of_one_tool_share_an_evaluation() -> Result<()> {
        let bytes = archive("rolling");
        let hash = format!("sha256-{}", BASE64_STANDARD.encode(Sha256::digest(&bytes)));
        let source = LargeSource::verify(&bytes, &hash)?;
        let tools = Tools::new();
        let select = |attr| tools.select(&source, "x86_64-linux", attr);
        let found = std::thread::scope(|scope| {
            let lookups: Vec<_> = (0..4)
                .flat_map(|_| ["d", "alias", "absent"])
                .map(|attr| (attr, scope.spawn(move || select(attr))))
                .collect();
            lookups
                .into_iter()
                .map(|(attr, lookup)| (attr, lookup.join().unwrap()))
                .collect::<Vec<_>>()
        });
        for (attr, tool) in found {
            if attr == "absent" {
                assert!(tool.is_err());
            } else {
                assert!(Arc::ptr_eq(&tool?, &select(attr)?));
            }
        }
        // A failure is not kept, so it can be tried again.
        assert_eq!(tools.state().results.len(), 2);
        assert!(tools.state().running.is_empty());
        Ok(())
    }

    #[test]
    fn a_waiting_lookup_gets_a_result_that_is_not_retained() -> Result<()> {
        let bytes = archive(&"x".repeat(MAX_RETAINED_VERSION_BYTES + 1));
        let hash = format!("sha256-{}", BASE64_STANDARD.encode(Sha256::digest(&bytes)));
        let source = LargeSource::verify(&bytes, &hash)?;
        let key = Key {
            source: hash.clone(),
            system: "x86_64-linux".into(),
            attr: "d".into(),
        };
        let tools = Tools::new();
        let (first, second) = std::thread::scope(|scope| -> Result<_> {
            let mut second = None;
            let first = tools.share(&key, || {
                second = Some(scope.spawn(|| tools.share(&key, || Err(err!("evaluated again")))));
                // The state, this lookup and the waiting one hold it.
                let deadline = Instant::now() + Duration::from_secs(20);
                while Arc::strong_count(&tools.state().running[0].1) < 3 {
                    ensure!(Instant::now() < deadline, "the second lookup did not wait");
                    std::thread::yield_now();
                }
                Ok(select_tool(&source, "x86_64-linux", "d")?)
            })?;
            Ok((first, second.unwrap().join().unwrap()?))
        })?;
        assert!(Arc::ptr_eq(&first, &second));
        assert!(tools.state().results.is_empty());
        Ok(())
    }

    #[test]
    fn a_running_lookup_is_shared_however_many_others_end() -> Result<()> {
        let bytes = archive("rolling");
        let hash = format!("sha256-{}", BASE64_STANDARD.encode(Sha256::digest(&bytes)));
        let source = LargeSource::verify(&bytes, &hash)?;
        let evaluate = || Ok(select_tool(&source, "x86_64-linux", "d")?);
        let key = |attr: &str| Key {
            source: hash.clone(),
            system: "x86_64-linux".into(),
            attr: attr.into(),
        };
        let slow = key("slow");
        let tools = Tools::new();
        let (first, second) = std::thread::scope(|scope| -> Result<_> {
            let (started, start) = mpsc::channel();
            let (release, released) = mpsc::channel::<()>();
            let (tools, slow, evaluate) = (&tools, &slow, &evaluate);
            let first = scope.spawn(move || {
                tools.share(slow, || {
                    started.send(()).unwrap();
                    // Also ends if this test fails and drops the sender.
                    let _ = released.recv();
                    evaluate()
                })
            });
            start.recv()?;
            for i in 0..=MAX_TOOLS {
                tools.share(&key(&i.to_string()), evaluate)?;
            }
            let second = scope.spawn(|| tools.share(slow, || Err(err!("evaluated again"))));
            // If it does not wait, let it get ahead.
            std::thread::sleep(Duration::from_millis(20));
            drop(release);
            Ok((first.join().unwrap()?, second.join().unwrap()?))
        })?;
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(tools.state().results.len(), MAX_TOOLS);
        Ok(())
    }

    #[test]
    fn lookups_that_waited_for_a_failure_evaluate_one_at_a_time() {
        let key = Key {
            source: String::new(),
            system: String::new(),
            attr: "absent".into(),
        };
        let tools = Tools::new();
        let (running, total) = (AtomicUsize::new(0), AtomicUsize::new(0));
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..5 {
                        let result = tools.share(&key, || {
                            assert_eq!(running.fetch_add(1, SeqCst), 0);
                            std::thread::sleep(Duration::from_millis(1));
                            running.fetch_sub(1, SeqCst);
                            total.fetch_add(1, SeqCst);
                            Err(err!("absent"))
                        });
                        assert!(result.is_err());
                    }
                });
            }
        });
        assert_eq!(total.into_inner(), 20);
        let ended = std::panic::catch_unwind(AssertUnwindSafe(|| {
            tools.share(&key, || panic!("the evaluator panicked"))
        }));
        assert!(ended.is_err());
        assert!(tools.state().running.is_empty());
    }

    #[test]
    fn evaluated_lock_binds_source_system_attribute_and_version() -> Result<()> {
        let bytes = archive("rolling");
        let hash = format!("sha256-{}", BASE64_STANDARD.encode(Sha256::digest(&bytes)));
        let source = LargeSource::verify(&bytes, &hash)?;
        let tools = Tools::new();
        let resolve = |name, version, url| {
            from_tool(
                tools.select(&source, "x86_64-linux", name)?,
                "linux-x64",
                version,
                url,
                None,
            )
        };
        let output = resolve("d", None, None)?;
        assert_eq!(output.version(), "rolling");
        let mut lock = output.lock();
        assert!(lock.url.is_none());
        assert_eq!(lock.checksum, Some(checksum(&hash)?));
        check_pin(Some(&lock), PREFIX)?;
        resolve("d", Some("rolling"), None)?.check_lock(Some(&lock))?;
        assert!(resolve("d", Some("roll"), None).is_err());
        assert!(
            resolve("alias", None, None)?
                .check_lock(Some(&lock))
                .is_err()
        );
        let changed = resolve("d", None, Some("https://example.invalid/source".into()))?;
        assert!(changed.check_lock(Some(&lock)).is_err());
        let other = from_tool(
            tools.select(&source, "aarch64-darwin", "d")?,
            "macos-arm64",
            None,
            None,
            None,
        )?;
        assert!(other.check_lock(Some(&lock)).is_err());
        lock.nix_record = Some(format!("{PREFIX}{}", "0".repeat(64)));
        assert!(output.check_lock(Some(&lock)).is_err());
        lock.checksum = Some(format!("sha256:{}", "0".repeat(64)));
        assert!(replay(Source::Hosted, Some(&lock)).is_err());
        Ok(())
    }

    #[test]
    fn another_version_names_the_package_that_has_it() -> Result<()> {
        let module = r#"{ system, ... }:
        let
          package = name: version: program: derivation {
            inherit system; name = "${name}-${version}"; builder = "/unused";
          } // { inherit version; meta.mainProgram = program; };
          mk = name: version: package name version name;
        in {
          node = mk "node" "24.15.0"; node_24 = mk "node" "24.15.0"; node_22 = mk "node" "22.22.3";
          node_21 = throw "end of life"; node_2 = mk "node" "22.22.3";
          python3 = package "python3" "3.13.1" "python3.13";
          python312 = package "python3" "3.12.9" "python3.12";
          jdk = package "zulu" "25.0.1+9" "java"; jdk21 = package "openjdk" "21.0.13+2" "java";
          # Other programs whose names only look like versions.
          odin = mk "odin" "2026-12"; odin2 = package "odin2" "2.4.1" "Odin2";
          f3 = mk "f3" "10.0"; f2 = mk "f2" "2.2.2";
          bolt = package "bolt" "0.9.10" "boltctl"; bolt_19 = mk "bolt" "19.1.7";
        }"#;
        let nar = jdix_store::source::nar_from_files([("default.nix", module.as_bytes(), false)])?;
        let hash = jdix_store::source::nar_hash(&nar);
        let source = LargeSource::verify(&nar, &hash)?;
        let tools = Tools::new();
        let select = |attr: &str| tools.select(&source, "x86_64-linux", attr);
        for (attr, version, instead) in [
            ("node", "22", Some("nix:node_22, which provides 22.22.3")),
            ("node", "22.22", Some("nix:node_22, which provides 22.22.3")),
            // The name fits, but not the version.
            ("node", "22.1", None),
            ("node", "22.1.0", None),
            ("node", "22.2", None),
            ("python312", "3.11", None),
            ("node_24", "22", Some("nix:node_22, which provides 22.22.3")),
            (
                "python3",
                "3.12",
                Some("nix:python312, which provides 3.12.9"),
            ),
            ("jdk", "21", Some("nix:jdk21, which provides 21.0.13+2")),
            // One that can't be used, has another version or has the same as the tool.
            ("node", "21", None),
            ("node", "2", None),
            ("node", "24.1", None),
            ("node", "20", None),
            ("node", "lts", None),
            ("odin", "2", None),
            ("f3", "2", None),
            ("bolt", "19", None),
        ] {
            let tool = select(attr)?;
            let found = versioned_tool(&tool, version, |attr| {
                select_tool(&source, "x86_64-linux", attr).ok()
            });
            let error = from_tool(tool, "linux-x64", Some(version), None, found.as_ref())
                .map(|_| ())
                .unwrap_err();
            assert!(error.is::<Refused>());
            let error = error.to_string();
            let hint = instead.map_or_else(String::new, |instead| format!("use {instead}, "));
            assert!(
                error.ends_with(&format!(
                    "Request that version, {hint}or use another backend for {version}"
                )),
                "{error}"
            );
        }
        Ok(())
    }

    #[test]
    fn a_refused_tool_names_the_problem_and_not_nix_settings() {
        use jdix_lib::nix::nixpkgs::select_tool;
        let module = r#"{ system, ... }: {
          unfree = throw "Refusing to evaluate package 'x-1' in /src/x.nix:1 because it has an unfree license\n  a) To temporarily allow unfree packages, set NIXPKGS_ALLOW_UNFREE=1";
          broken = throw "Refusing to evaluate package 'y-1' because it has problems:\n  - broken: This package is broken.\n\n  See also https://example.invalid";
          other = throw "some other failure";
          nested = { };
          ripgrep = derivation {
            inherit system; name = "ripgrep"; builder = "/unused";
          } // { version = "16.0.0"; meta.mainProgram = "rg"; };
        }"#;
        let nar = jdix_store::source::nar_from_files([("default.nix", module.as_bytes(), false)])
            .unwrap();
        let hash = jdix_store::source::nar_hash(&nar);
        let source = LargeSource::verify(&nar, &hash).unwrap();
        let error = |attr| {
            let select = |attr: &str| select_tool(&source, "x86_64-linux", attr);
            explain(attr, select(attr).unwrap_err(), |other| {
                select(other).is_ok()
            })
        };
        let program = error("rg");
        assert!(program.is::<Refused>());
        assert_eq!(
            program.to_string(),
            "nixpkgs has no package rg. Use nix:ripgrep instead"
        );
        // This nixpkgs has no nodejs to suggest.
        for attr in ["ripgerp", "nested.ripgerp", "nested.rg", "node"] {
            assert_eq!(
                error(attr).to_string(),
                format!(
                    "nixpkgs has no package {attr}. Find its name at https://search.nixos.org/packages"
                )
            );
        }
        // A set such as python3Packages.
        let group = error("nested");
        assert!(group.is::<Refused>(), "{group:?}");
        assert!(group.to_string().contains("not a package in nixpkgs"));
        assert!(
            error("a/b")
                .to_string()
                .contains("not a nixpkgs attribute path")
        );
        let unfree = error("unfree");
        assert!(unfree.is::<Refused>());
        assert!(
            unfree
                .to_string()
                .ends_with("because it has an unfree license")
        );
        assert!(
            error("broken")
                .to_string()
                .ends_with("has problems: - broken: This package is broken.")
        );
        let other = error("other");
        assert!(!other.is::<Refused>());
        assert!(format!("{other:#}").contains("some other failure"));
    }

    #[test]
    fn a_lockfile_entry_keeps_its_output() -> Result<()> {
        // As nixpkgs' `libressl.nc`, which is `netcat`.
        let module = r#"{ system, ... }:
        let
          package = derivation {
            inherit system; name = "tls-4.4"; builder = "/unused"; outputs = [ "bin" "nc" ];
          } // { version = "4.4"; meta.mainProgram = "nc"; };
        in {
          tls = package;
          netcat = package // {
            inherit (package.nc) outputName outPath; outputSpecified = true;
          };
        }"#;
        let nar = jdix_store::source::nar_from_files([("default.nix", module.as_bytes(), false)])?;
        let hash = jdix_store::source::nar_hash(&nar);
        let source = LargeSource::verify(&nar, &hash)?;
        let tools = Tools::new();
        let choose = |system: &'static str, attr: &str, locked: Option<&PlatformInfo>| {
            let tool = tools.select(&source, system, attr)?;
            let (tool, named) =
                locked_choice(tool, locked, |system| tools.select(&source, system, attr))?;
            Ok::<_, jdx_err::Report>((from_tool(tool, "linux-x64", None, None, None)?, named))
        };
        let selected = |output: &Output| output.tool().unwrap().output().record().output.clone();
        let (x64, arm64, macos) = ("x86_64-linux", "aarch64-linux", "aarch64-darwin");
        assert!(choose(x64, "tls", None)?.1.is_none());
        // A new selection can have either. Both kinds of entries go on working.
        let (old, named) = choose(x64, "netcat", None)?;
        assert_eq!(selected(&old), "bin");
        let new = from_tool(named.unwrap(), "linux-x64", None, None, None)?;
        assert_eq!(selected(&new), "nc");
        for (output, name) in [(old, "bin"), (new, "nc")] {
            let mut output = output;
            for build in [false, true] {
                output = output.with_build(build);
                let entry = output.lock();
                let (again, undecided) = choose(x64, "netcat", Some(&entry))?;
                again.with_build(build).check_lock(Some(&entry))?;
                assert!(undecided.is_none());
                // Another platform gets the same output.
                for system in [arm64, macos] {
                    let (other, undecided) = choose(system, "netcat", Some(&entry))?;
                    assert_eq!(selected(&other), name);
                    assert!(undecided.is_none());
                }
            }
        }
        // An entry that is neither decides nothing, and an install refuses it.
        let mut entry = choose(x64, "netcat", None)?.0.lock();
        entry.nix_record = Some(format!("{PREFIX}{}", "0".repeat(64)));
        let (output, named) = choose(x64, "netcat", Some(&entry))?;
        assert!(named.is_some() && output.check_lock(Some(&entry)).is_err());
        // It decides nothing either if nixpkgs does not have the package elsewhere. But if mise
        // cannot tell, the entry could be one that has the other output.
        let own = tools.select(&source, x64, "netcat")?;
        let named = |error: fn() -> jdx_err::Report| {
            let named = Named::new(own.clone(), |system| match system {
                "aarch64-darwin" => Err(error()),
                _ => tools.select(&source, x64, "netcat"),
            });
            let all: Vec<_> = named.all.iter().map(|(platform, _)| *platform).collect();
            (all, named.unknown)
        };
        let linux = vec!["linux-x64", "linux-arm64"];
        assert_eq!(
            named(|| Refused("not there".into()).into()),
            (linux.clone(), vec![])
        );
        assert_eq!(
            named(|| err!("cannot read nixpkgs")),
            (linux, vec!["macos-arm64"])
        );
        let choose = |error: fn() -> jdx_err::Report| {
            let tool = tools.select(&source, x64, "netcat")?;
            locked_choice(tool, Some(&entry), |_| Err(error()))
        };
        assert!(choose(|| Refused("not there".into()).into())?.1.is_some());
        let error = choose(|| err!("cannot read nixpkgs")).unwrap_err();
        assert!(format!("{error:#}").contains("which output of nix:netcat is in mise.lock"));
        Ok(())
    }

    #[tokio::test]
    async fn a_package_without_a_program_says_only_that() -> Result<()> {
        let bytes = archive("1.3");
        let hash = format!("sha256-{}", BASE64_STANDARD.encode(Sha256::digest(&bytes)));
        let source = LargeSource::verify(&bytes, &hash)?;
        let tool = Arc::new(select_tool(&source, "x86_64-linux", "d")?);
        let output = from_tool(tool, "linux-x64", None, None, None)?;
        let publish = |reason: &str| InstallError::from(std::io::Error::other(reason.to_owned()));
        let reason = "the package d has no program to run, so it can't be installed as a tool";
        let error = explain_not_built(&output, false, publish(reason).into()).await;
        assert_eq!(format!("{error:#}"), reason);
        let error = explain_not_built(&output, false, publish("another problem").into()).await;
        assert!(error.is::<InstallError>());
        Ok(())
    }

    #[test]
    fn only_unlocked_automatic_lookups_can_change_sources() -> Result<()> {
        let lock = Output::lookup("jq", "linux-x64")?.lock();
        let automatic = Source::from_index(None)?;
        assert!(automatic.allows_fallback(None));
        assert!(!automatic.allows_fallback(Some(&lock)));
        for name in ["hosted", "nixpkgs"] {
            assert!(!Source::from_index(Some(name.as_ref()))?.allows_fallback(None));
        }
        assert!(Source::from_index(Some("".as_ref())).is_err());
        assert!(fallback::<()>(&Err(hosted::Absent.into())));
        assert!(fallback::<()>(&Err(MissingVersion.into())));
        assert!(fallback::<()>(&Err(hosted::Unavailable.into())));
        let missing = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert!(!fallback::<()>(&Err(missing.into())));
        Ok(())
    }

    #[test]
    fn explicit_and_automatic_selections_do_not_override_catalog_locks() -> Result<()> {
        let lock = Output::lookup("jq", "linux-x64")?.lock();
        assert!(replay(Source::Nixpkgs, None)?);
        assert!(!replay(Source::Hosted, None)?);
        assert!(!replay(Source::Hosted, Some(&lock))?);
        assert!(replay(Source::Nixpkgs, Some(&lock)).is_err());
        assert!(!fallback::<()>(&Err(super::super::unsupported(
            "jq",
            "linux-x64"
        ))));
        Ok(())
    }
}
