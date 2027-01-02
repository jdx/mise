//! The source SRI is the artifact checksum. The record also binds the
//! attribute, system, derivation, output, version and predicted main program.
use super::super::{
    admission::admit, did_you_mean, flake::shown, hosted, install, nixpkgs, status,
};
use super::{CatalogVersions, Output, PlatformInfo, Record, Source, check_pin, target};
use crate::backend::version_match::fuzzy_match_versions;
use crate::ui::resolve_progress;
use base64::{Engine, prelude::BASE64_STANDARD};
use itertools::Itertools;
use jdix_lib::nix::InstallError;
use jdix_lib::nix::nixpkgs::{
    LargeSource, Record as NixpkgsRecord, SelectError, Suggestion, Suggestions, Tool, ToolError,
    Unfree, select_tool, select_tool_allowing, select_tool_suggesting,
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

/// Like [Refused], the whole message about the requested tool. But mise is what cannot use it,
/// so this does not mean that nixpkgs lacks it.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(super) struct Unusable(String);

/// Whether `error` is the answer of nixpkgs that it does not have the tool, or not for this
/// platform. Anything else only stopped the evaluation, such as a feature of Nix that mise
/// does not have. Then nothing is known about the tool.
fn is_absence(error: &jdx_err::Report) -> bool {
    use jdix_nix_eval::Error::{
        Abort, AssertionFailed, Missing, MissingAttribute, NoPackage, Throw,
    };
    if error.is::<Refused>() {
        return true;
    }
    // Such as `throw "unsupported system"`, or no source for the system in a set of them.
    matches!(error.downcast_ref(), Some(SelectError::Evaluation(cause)) if matches!(
        cause.root(),
        Throw(_)
            | Abort(_)
            | AssertionFailed
            | Missing(_)
            | MissingAttribute(_)
            | NoPackage { .. }
    ))
}

/// A lookup in the pinned nixpkgs that followed a miss in the hosted index
/// failed. Name both steps, unless the answer is about the tool itself.
pub(in super::super) fn fallback_error(error: jdx_err::Report) -> jdx_err::Report {
    if is_absence(&error) || error.is::<Unusable>() || error.is::<nixpkgs::NoSpace>() {
        return error;
    }
    error.wrap_err("no hosted Nix index entry available and pinned nixpkgs selection failed")
}

/// The nixpkgs packages for a program or another common name, where nixpkgs has no package of
/// that name. Usually one: see [package_for].
fn packages_for(name: &str) -> Vec<&'static str> {
    match name {
        // A set of packages.
        "rust" => vec!["rustc", "cargo"],
        name => package_for(name).into_iter().collect(),
    }
}

/// The nixpkgs package for a program or another common name, where nixpkgs has no package
/// of that name. Each one has the program. Leave out a name that several packages could
/// stand for.
fn package_for(name: &str) -> Option<&'static str> {
    Some(match name {
        "7z" => "p7zip",
        "7zip" | "7zz" => "_7zz",
        "aws" => "awscli2",
        "awk" => "gawk",
        "az" => "azure-cli",
        "btm" => "bottom",
        "chrome" => "google-chrome",
        "claude" => "claude-code",
        "code" | "visual-studio-code" => "vscode",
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
        "mysql" => "mysql84",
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
/// says what stopped it. `exists` tells whether nixpkgs provides a package, also an unfree one,
/// and is only asked about one that has the program `attr`. `similar` are names like the missing one.
fn explain(
    attr: &str,
    error: SelectError,
    similar: Option<Suggestion>,
    exists: impl Fn(&str) -> bool,
) -> jdx_err::Report {
    let reason = error.to_string();
    // The evaluator adds positions inside nixpkgs on later lines.
    let first = reason.lines().next().unwrap_or_default();
    let missing = |name: &str| first.ends_with(&format!("missing attribute {name:?}"));
    let instead = || {
        let packages = packages_for(attr);
        let all = !packages.is_empty() && packages.iter().all(|package| exists(package));
        all.then(|| format!("Use nix:{} instead", packages.iter().join(" and nix:")))
    };
    let message = if matches!(error, SelectError::InvalidRequest) {
        format!(
            "nix:{attr} is not a nixpkgs attribute path, such as nix:jq or nix:python3Packages.pip"
        )
    } else if let Some(not_for) = null_for(&error).and_then(not_for) {
        format!("nix:{attr} is {not_for}")
    } else if let Some(at) = attr.split('.').position(missing) {
        let instead = instead()
            .or_else(|| similar_tools(attr, at, similar))
            .unwrap_or_else(|| FIND_NAME.into());
        format!("nixpkgs has no package {attr}. {instead}")
    } else if let Some((_, refusal)) = reason.split_once("Refusing to evaluate package ") {
        // What follows is advice on Nix settings, which mise does not read.
        let refusal: Vec<_> = refusal
            .lines()
            .map(str::trim)
            .take_while(|line| {
                !line.is_empty() && !line.starts_with("a) ") && !line.starts_with("See also")
            })
            .collect();
        let refusal = refusal.join(" ");
        if let Some(message) = other_system(attr, &refusal) {
            return Refused(message).into();
        }
        // Where the package is in nixpkgs is of no use, as the path is not on this machine.
        let refusal = match refusal.split_once(" in /nix/store/") {
            Some((name, rest)) => {
                let (_, reason) = rest.split_once(' ').unwrap_or_default();
                format!("{name} {reason}")
            }
            None => refusal,
        };
        format!(
            "nixpkgs does not allow nix:{attr}, and mise has no setting to allow it. Use another backend. \
             nixpkgs says: package {refusal}"
        )
    } else if first.ends_with("exceeds evaluator limits") {
        return Unusable(format!(
            "nix:{attr} is too large for mise to evaluate from nixpkgs. Use another backend for it"
        ))
        .into();
    } else if missing("type") {
        // Every package has a type. A group of packages has none.
        let instead = instead().unwrap_or_else(|| FIND_NAME.into());
        format!("nix:{attr} is not a package in nixpkgs. {instead}")
    } else if matches!(error, SelectError::InvalidOutput) {
        return Unusable(format!(
            "mise cannot install nix:{attr} from nixpkgs. Use another backend for it"
        ))
        .into();
    } else {
        return jdx_err::Report::new(error).wrap_err(format!("cannot use nix:{attr}"));
    };
    Refused(message).into()
}

/// The system for which nixpkgs has `null` instead of the package, if that is the error.
fn null_for(error: &SelectError) -> Option<&str> {
    match error {
        SelectError::Evaluation(cause) => match cause.root() {
            jdix_nix_eval::Error::NoPackage { system, .. } => Some(system),
            _ => None,
        },
        _ => None,
    }
}

const FIND_NAME: &str = "Find its name at https://search.nixos.org/packages";

/// That a package is not there for `system`, if nixpkgs has packages for that.
fn not_for(system: &str) -> Option<&'static str> {
    Some(match system {
        "x86_64-linux" => "not available for Linux on x64",
        "aarch64-linux" => "not available for Linux on arm64",
        "aarch64-darwin" => "not available for macOS",
        _ => return None,
    })
}

/// What to say if nixpkgs refuses a package because it is for other systems. `refusal` starts with
/// the package, which can also be one that `attr` needs.
fn other_system(attr: &str, refusal: &str) -> Option<String> {
    let (name, reason) = refusal.split_once("not available on the requested hostPlatform")?;
    let name = name.trim_start_matches('\'').split('\'').next()?;
    let (_, platforms) = reason.split_once("package.meta.platforms = [")?;
    let (platforms, _) = platforms.split_once(']')?;
    // In quotes, as "aarch64-darwin".
    let platforms: Vec<_> = platforms
        .split_whitespace()
        .map(|platform| platform.trim_matches('"'))
        .collect();
    let own = reason.split_whitespace().nth(3)?.trim_matches('"');
    let only = |kernel: &str| {
        let all = platforms.iter().all(|platform| platform.ends_with(kernel));
        !platforms.is_empty() && all && !own.ends_with(kernel)
    };
    let intel_macs = !platforms.is_empty() && platforms.iter().all(|p| *p == "x86_64-darwin");
    let where_ = if intel_macs {
        "only for Intel Macs"
    } else if only("-darwin") {
        "only for macOS"
    } else if only("-linux") {
        "only for Linux"
    } else {
        not_for(own)?
    };
    let tool = attr.rsplit('.').next().unwrap_or(attr);
    let is_tool = (name.strip_prefix(tool))
        .and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(|version| version.starts_with(|c: char| c.is_ascii_digit()));
    let hint = unlikely(attr).map_or_else(String::new, |hint| format!(". {hint}"));
    Some(if is_tool {
        format!("nix:{attr} is {where_}{hint}")
    } else {
        // nixpkgs doesn't say whether that is the tool itself or something it needs.
        format!("cannot use nix:{attr}: {name} is {where_}{hint}")
    })
}

/// Ask whether the user meant one of the names in `similar`, each in the place of the part
/// `at` of `attr`.
fn similar_tools(attr: &str, at: usize, similar: Option<Suggestion>) -> Option<String> {
    let Some(Suggestion::SimilarNames(names)) = similar else {
        return None;
    };
    let mut parts: Vec<_> = attr.split('.').collect();
    // The error has only the name, so it isn't sure which of two equal parts is missing.
    if parts.iter().filter(|part| **part == parts[at]).count() > 1 {
        return None;
    }
    let mut tools = Vec::new();
    // A name with a dot can't be part of a tool's name.
    for name in names.iter().filter(|name| !name.contains('.')) {
        parts[at] = name;
        tools.push(format!("nix:{}", parts.join(".")));
    }
    (!tools.is_empty()).then(|| did_you_mean(&tools))
}

pub(super) fn locked_source(info: &PlatformInfo) -> Result<nixpkgs::Source> {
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

/// A selected tool, and the unfree packages that it needs, itself included.
struct Selected {
    tool: Arc<Tool>,
    unfree: Vec<Unfree>,
}

impl From<Tool> for Selected {
    fn from(tool: Tool) -> Self {
        Self {
            tool: Arc::new(tool),
            unfree: Vec::new(),
        }
    }
}

/// Select a tool, also if it is unfree or needs unfree packages. Whether mise installs it is
/// decided later: see [unfree]. Each of these packages is allowed by its name, so nixpkgs still
/// refuses what is broken or insecure. A free tool is evaluated as if this did not exist.
fn select_any(
    source: &LargeSource<'_>,
    system: &str,
    attr: &str,
    suggestions: &Suggestions,
) -> Result<Selected, ToolError> {
    match select_tool_suggesting(source, system, attr, suggestions) {
        // Only nixpkgs' own words say why, so ask again after any refusal.
        Err(ToolError::Refused(_)) => {
            let (tool, unfree) = select_tool_allowing(source, system, attr, |_| true)?;
            Ok(Selected {
                tool: Arc::new(tool),
                unfree,
            })
        }
        tool => tool.map(Selected::from),
    }
}

/// Lookups of different tools run at the same time. Lookups of the same tool
/// wait for one evaluation and share it.
struct Tools {
    state: Mutex<State>,
    ended: Condvar,
}

struct State {
    /// The newest results first, at most [MAX_TOOLS].
    results: VecDeque<(Key, Arc<Selected>)>,
    /// What lookups are evaluating now, each key once.
    running: Vec<(Key, Pending)>,
}

/// Set when the evaluation succeeds. Waiting lookups hold it too, so they get
/// a result that is not retained.
type Pending = Arc<OnceLock<Arc<Selected>>>;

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

    fn select(&self, source: &LargeSource<'_>, system: &str, attr: &str) -> Result<Arc<Selected>> {
        let key = Key {
            source: source.nar_hash().into(),
            system: system.into(),
            attr: attr.into(),
        };
        self.share(&key, || {
            let _permit = admit();
            let _evaluating = status::phase("evaluating nixpkgs");
            resolve_progress::status("evaluating nixpkgs");
            // Any license will do for a name in an error.
            let exists =
                |attr: &str| select_any(source, system, attr, &Suggestions::default()).is_ok();
            let suggestions = Suggestions::default();
            select_any(source, system, attr, &suggestions).map_err(|error| {
                let error = SelectError::from(error);
                let similar = suggestions.find(&error.to_string());
                explain(attr, error, similar, exists)
            })
        })
    }

    /// As [Self::select], without the unfree packages.
    fn select_only(&self, source: &LargeSource<'_>, system: &str, attr: &str) -> Result<Arc<Tool>> {
        Ok(Arc::clone(&self.select(source, system, attr)?.tool))
    }

    /// The result for `key`, from `evaluate` if no other lookup has it. After
    /// a failure the next waiting lookup evaluates, and the rest keep waiting.
    fn share(
        &self,
        key: &Key,
        evaluate: impl FnOnce() -> Result<Selected>,
    ) -> Result<Arc<Selected>> {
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
        let selected = Arc::new(evaluate()?);
        let _ = pending.set(Arc::clone(&selected));
        // Unlike store paths and program names, versions are arbitrary strings.
        // Still accept unusually large values, but don't retain them.
        if selected.tool.output().record().version.len() <= MAX_RETAINED_VERSION_BYTES {
            let results = &mut self.state().results;
            results.push_front((key.clone(), Arc::clone(&selected)));
            results.truncate(MAX_TOOLS);
        }
        Ok(selected)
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
            Err(error) if is_absence(&error) => continue,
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
    all: Vec<NamedOn>,
    /// Platforms where mise could not find out what the package is.
    pub(super) unknown: Vec<&'static str>,
}

/// The output that a name stands for on one platform.
#[derive(Debug, Clone)]
pub(super) struct NamedOn {
    pub(super) platform: &'static str,
    pub(super) named: Arc<Tool>,
    pub(super) default: Arc<Tool>,
    /// The unfree packages that it needs there, itself included.
    unfree: Vec<Unfree>,
}

impl Named {
    /// The platforms that decide whether mise takes the named output. Without `build`, one where
    /// the package needs something unfree can't be in the lockfile entry: see [unfree].
    pub(super) fn deciding(&self, build: bool) -> Vec<&NamedOn> {
        (self.all.iter())
            .filter(|on| build || on.unfree.is_empty())
            .collect()
    }

    fn new(own: Arc<Tool>, select: impl Fn(&str) -> Result<Arc<Selected>>) -> Self {
        let (mut all, mut unknown) = (vec![], vec![]);
        let version = &own.output().record().version;
        for (platform, system) in SYSTEMS {
            match select(system) {
                // Another version has a lockfile entry of its own.
                Ok(selected) if selected.tool.output().record().version != *version => {}
                Ok(selected) => {
                    if let Some(named) = selected.tool.named_output() {
                        all.push(NamedOn {
                            platform,
                            named: Arc::new(named),
                            default: Arc::clone(&selected.tool),
                            unfree: selected.unfree.clone(),
                        });
                    }
                }
                // A platform without the package is in no lockfile entry.
                Err(error) if is_absence(&error) => {}
                Err(error) => {
                    debug!("{}: {platform}: {error:#}", own.output().record().attr);
                    unknown.push(platform);
                }
            }
        }
        Self { own, all, unknown }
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
    let select = move || -> Result<_> {
        let lookup = |source: &LargeSource<'_>| {
            static TOOLS: Tools = Tools::new();
            let selected = TOOLS.select(source, system, &attr)?;
            let (tool, named) = locked_choice(selected.tool.clone(), locked.as_ref(), |system| {
                TOOLS.select_only(source, system, &attr)
            })?;
            // Only a selection of a version is for a lockfile or an install.
            let named = named
                .filter(|_| has_version)
                .map(|own| Named::new(own, |system| TOOLS.select(source, system, &attr)));
            let selected = Selected {
                tool,
                unfree: selected.unfree.clone(),
            };
            // Not kept in TOOLS, which has the tools that were asked for.
            let candidate = |attr: &str| {
                let _permit = admit();
                select_tool(source, system, attr).ok()
            };
            let instead = wanted
                .as_deref()
                .filter(|version| *version != selected.tool.output().record().version)
                .and_then(|version| versioned_tool(&selected.tool, version, candidate));
            Ok((selected, named, instead))
        };
        if let Some(source) = source {
            Ok((source.with_source(lookup)?, source.url()))
        } else {
            let found = nixpkgs::with_source(lookup)?;
            let pin = &found.0.tool.output().record().source_nar_hash;
            ensure!(
                pin == &nixpkgs::source_hash()?,
                "nixpkgs source changed during selection"
            );
            let url = nixpkgs::locked_source(pin)?.url();
            Ok((found, url))
        }
    };
    let ((found, named, instead), url) = super::answer(status::spawn_lookup(select)).await?;
    let mut output = from_tool(found.tool, platform, version, url, instead.as_ref())?;
    output.unfree = found.unfree;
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
/// `version`. If the evaluation failed, nixpkgs may have `version` there too, so the lockfile
/// must not say that the platform is unsupported.
/// `pinned` is the lockfile entry whose nixpkgs was used instead of the current one. Without
/// `build`, a platform where the tool needs an unfree package cannot provide it either.
pub(in super::super) async fn left_out(
    error: &jdx_err::Report,
    name: &str,
    platform: &str,
    version: &str,
    pinned: Option<&PlatformInfo>,
    build: bool,
) -> Option<String> {
    // Without evaluation, safe mode has only the hosted index to lock from.
    let not_evaluated = error.is::<nixpkgs::SafeMode>();
    if !(is_absence(error) || not_evaluated) || error.is::<hosted::Unavailable>() {
        return None;
    }
    let (platform, _) = target(name, platform).ok()?;
    let mut elsewhere = false;
    for other in ["linux-x64", "linux-arm64", "macos-arm64"] {
        if other != platform
            && Output::fetch(name, other, version, pinned, false)
                .await
                .is_ok_and(|output| unfree(&output, build).is_ok())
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
    } else {
        match evaluate(name, platform, None, pinned, false).await {
            // Only the license is in the way.
            Ok(provided) if provided.version() == version => error.to_string(),
            Ok(provided) => format!(
                "pinned nixpkgs provides nix:{name}@{} there",
                provided.version()
            ),
            Err(error) if is_absence(&error) => "pinned nixpkgs does not provide it there".into(),
            Err(_) => return None,
        }
    };
    Some(format!(
        "nix:{name}@{version} is not available for {platform}: {reason}"
    ))
}

/// `error` from locking a tool for `platform`, which is not the one mise runs on. If the
/// evaluation failed, say that this is not about the platform, and how to lock the others.
pub(in super::super) fn not_known(error: jdx_err::Report, platform: &str) -> jdx_err::Report {
    let evaluation = error.is::<SelectError>() || error.is::<Unusable>();
    if !evaluation || is_absence(&error) || error.is::<hosted::Unavailable>() {
        return error;
    }
    error.wrap_err(crate::errors::NotKnown(format!(
        "mise could not find out whether nixpkgs has it for {platform}. To lock it without \
         {platform}, leave that out with the tool's `os` option"
    )))
}

/// A file that jdix can't adapt to mise's own store, such as the memory image of Emacs. That is a
/// limit of mise, and trying again doesn't help.
#[derive(Debug, PartialEq)]
pub(in super::super) struct Immovable {
    file: String,
    /// The package with the file, as `emacs-30.2`, if its store path is in the error.
    pub(in super::super) package: Option<String>,
}

impl Immovable {
    /// The file that `error`, a message of jdix, is about.
    pub(in super::super) fn find(error: &str) -> Option<Self> {
        let (place, _) = error.split_once(": store reference in an unsupported binary format")?;
        // Each step puts its path in front. The last one is the file, and one before it the package.
        // Only that one: another folder above, such as MISE_NIX_ROOT, can be named like a package.
        let mut steps: Vec<_> = place.split(": ").collect();
        let path = steps.pop()?;
        let package = steps.into_iter().find_map(|step| {
            // A package can also be a single file.
            let below = path.strip_prefix(step)?;
            (below.is_empty() || below.starts_with('/')).then_some(())?;
            let (hash, name) = step.rsplit('/').next()?.split_once('-')?;
            let hashed = hash.len() == 32 && hash.bytes().all(|b| b.is_ascii_alphanumeric());
            (hashed && !name.is_empty()).then(|| shown(name))
        });
        Some(Self {
            file: shown(path.rsplit('/').next()?),
            package,
        })
    }

    /// That mise can't do `what` because of the file, and what the user can do `instead`.
    pub(in super::super) fn message(&self, what: &str, instead: &str) -> String {
        format!(
            "mise cannot {what} yet: its file {} refers to /nix/store in a format that mise \
             cannot change. {instead}",
            self.file
        )
    }
}

/// What to say if `error` is that the package has an [Immovable] file.
fn not_movable(output: &Output, error: &jdx_err::Report) -> Option<String> {
    let Some(InstallError::Local(cause)) = error.downcast_ref() else {
        return None;
    };
    Some(Immovable::find(&cause.to_string())?.message(
        &format!("install nix:{}@{}", output.name(), output.version()),
        "Use another backend for it",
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
    if let Some(message) = not_movable(output, &error) {
        debug!("{error:#}");
        return Refused(message).into();
    }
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
        "pinned nixpkgs has no prebuilt package of nix:{}@{} for {}. Use {instead}another \
         backend for it. {}",
        output.name(),
        output.version(),
        output.platform,
        if build {
            format!(
                "mise.lock expects a prebuilt one. To build it, run `mise lock nix:{}` first",
                output.name()
            )
        } else {
            // The other choice, besides another backend.
            to_build(output.name(), output.version()).replacen("To build", "Or, to build", 1)
        },
    ))
    .into()
}

/// A line for each unfree package that `output` needs, itself included. If there is one, this is
/// an error unless the user lets mise build the tool: the cache does not have it.
pub(in super::super) fn unfree(output: &Output, build: bool) -> Result<Vec<String>> {
    let lines = (output.unfree.iter())
        .map(|package| {
            format!(
                "{} is unfree: {}",
                package.name,
                package.licenses.join(", ")
            )
        })
        .collect::<Vec<_>>();
    if build || lines.is_empty() {
        return Ok(lines);
    }
    Err(Refused(format!(
        "the Nix cache does not have nix:{}@{}, because {}. {}",
        output.name(),
        output.version(),
        lines.join(", and "),
        to_build(output.name(), output.version())
    ))
    .into())
}

/// How to let mise build a tool.
pub(in super::super) fn to_build(name: &str, version: &str) -> String {
    format!(
        "To build it on this machine, set `\"nix:{name}\" = {{ version = \"{version}\", \
         build = true }}`. That is quick for a package that is only unpacked, but compiling \
         one can take hours and several GB of disk space"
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

/// What to say if `name` is a package that few people mean by it, as another program is much
/// better known.
pub(super) fn unlikely(name: &str) -> Option<&'static str> {
    match name {
        "helm" => Some(
            "nix:helm is a software synthesizer. The package manager for Kubernetes is \
             nix:kubernetes-helm",
        ),
        _ => None,
    }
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
        unfree: Vec::new(),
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
            assert_eq!(next.tool.output().record().version, version);
        }
        assert_eq!(tools.state().results.len(), MAX_TOOLS);
        let again = tools.select(&source, "x86_64-linux", "d")?;
        assert!(!Arc::ptr_eq(&first, &again));
        assert_eq!(first.tool.record(), again.tool.record());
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
    fn man_pages_that_are_installed_are_not_an_ignored_output() -> Result<()> {
        let bytes = jdix_store::source::nar_from_files([(
            "default.nix",
            br#"{ system, ... }: let
              d = derivation {
                inherit system; name = "sample"; builder = "/unused";
                outputs = [ "bin" "man" "dev" ];
              };
              named = output: output // {
                version = "1"; meta.outputsToInstall = [ "bin" "man" ];
              };
            in { sample = named d // { man = named d.man; dev = named d.dev; }; }"#
                .as_slice(),
            false,
        )])?;
        let source = LargeSource::verify(&bytes, &jdix_store::source::nar_hash(&bytes))?;
        for (attr, warns) in [("sample.man", false), ("sample.dev", true)] {
            let tool = Arc::new(select_tool(&source, "x86_64-linux", attr)?);
            let output = || from_tool(Arc::clone(&tool), "linux-x64", None, None, None);
            // With the man pages, and in a dry run, which can't tell.
            let mut with_man = output()?.lock();
            with_man.nix_man = man_identity(&tool, None);
            let with_man = output()?.keep_man(&with_man);
            assert!(with_man.man_output().is_some());
            assert_eq!(with_man.ignored_output(false).is_some(), warns);
            assert_eq!(output()?.asks_for_man(), !warns);
            assert_eq!(output()?.ignored_output(true).is_some(), warns);
            // The cache has none, or mise builds the tool.
            assert!(output()?.ignored_output(false).is_some());
            assert!(output()?.with_build(true).ignored_output(true).is_some());
        }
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
                Ok(select_tool(&source, "x86_64-linux", "d")?.into())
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
        let evaluate = || Ok(select_tool(&source, "x86_64-linux", "d")?.into());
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
            // Exercise the unwind guard without printing a backtrace for an expected panic.
            tools.share(&key, || {
                std::panic::resume_unwind(Box::new("the evaluator panicked"))
            })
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
                Arc::clone(&tools.select(&source, "x86_64-linux", name)?.tool),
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
            Arc::clone(&tools.select(&source, "aarch64-darwin", "d")?.tool),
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
            let tool = Arc::clone(&select(attr)?.tool);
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
    fn an_unfree_tool_needs_the_build_option() -> Result<()> {
        let module = r#"{ system, config, ... }:
        let
          package = pname: license: needs: derivation {
            inherit system needs; name = "${pname}-1"; builder = "/unused";
          } // { inherit pname; version = "1"; meta = { inherit license; }; };
          check = pkg: if (config.allowUnfreePredicate or (_: false)) pkg then pkg
            else throw "Refusing to evaluate package '${pkg.name}' because it has an unfree license";
          driver = check (package "driver" "mine" "");
          free = package "free" "MIT" "";
        in {
          inherit free;
          tool = check (package "tool" { fullName = "Example License"; } driver);
          needs = package "needs" "MIT" driver;
          same = if config == { } then free else throw "a free tool has another configuration";
          bad = if (config.allowUnfreePredicate or (_: false)) { pname = "bad"; }
            then throw "Refusing to evaluate package 'bad-1' because it is marked as insecure"
            else throw "Refusing to evaluate package 'bad-1' because it has an unfree license";
        }"#;
        let nar = jdix_store::source::nar_from_files([("default.nix", module.as_bytes(), false)])?;
        let source = LargeSource::verify(&nar, &jdix_store::source::nar_hash(&nar))?;
        let tools = Tools::new();
        let output = |attr: &str| -> Result<Output> {
            let selected = tools.select(&source, "x86_64-linux", attr)?;
            let mut output = from_tool(Arc::clone(&selected.tool), "linux-x64", None, None, None)?;
            output.unfree = selected.unfree.clone();
            Ok(output)
        };
        let (tool, driver) = ("tool is unfree: Example License", "driver is unfree: mine");
        for (attr, licenses) in [
            ("free", vec![]),
            ("same", vec![]),
            ("needs", vec![driver]),
            ("tool", vec![tool, driver]),
        ] {
            let output = output(attr)?;
            let mut lines = unfree(&output, true)?;
            // The order is that of the evaluation.
            lines.sort_by_key(|line| line == driver);
            assert_eq!(lines, licenses, "{attr}");
            let Err(error) = unfree(&output, false) else {
                assert!(licenses.is_empty(), "{attr}");
                continue;
            };
            assert!(error.is::<Refused>());
            let error = error.to_string();
            assert!(licenses.iter().all(|line| error.contains(line)), "{error}");
            let line = format!("`\"nix:{attr}\" = {{ version = \"1\", build = true }}`");
            assert!(error.contains(&line), "{error}");
        }
        let error = output("bad").map(|_| ()).unwrap_err().to_string();
        assert!(
            error.ends_with("because it is marked as insecure"),
            "{error}"
        );
        Ok(())
    }

    #[test]
    fn a_package_for_other_systems_names_them() {
        let refusal = |name: &str, own: &str, platforms: &str| {
            format!(
                "'{name}' in /nix/store/x/p.nix:1 because it is not available on the requested \
                 hostPlatform: hostPlatform.system = \"{own}\" package.meta.platforms = \
                 [ {platforms} ] package.meta.badPlatforms = [ ]"
            )
        };
        let mac = r#""x86_64-darwin" "aarch64-darwin""#;
        let linux = r#""x86_64-linux" "aarch64-linux""#;
        let both = format!("{mac} {linux}");
        for (attr, name, own, platforms, said) in [
            (
                "mas",
                "mas-7",
                "x86_64-linux",
                mac,
                "nix:mas is only for macOS",
            ),
            (
                "a.mas",
                "mas-7",
                "x86_64-linux",
                mac,
                "nix:a.mas is only for macOS",
            ),
            (
                "k",
                "k-1",
                "aarch64-darwin",
                linux,
                "nix:k is only for Linux",
            ),
            (
                "i",
                "i-1",
                "aarch64-darwin",
                r#""x86_64-darwin""#,
                "nix:i is only for Intel Macs",
            ),
            // Marked as bad there, or another processor.
            (
                "vlc",
                "vlc-3",
                "aarch64-darwin",
                &both,
                "nix:vlc is not available for macOS",
            ),
            (
                "x",
                "x-1",
                "aarch64-linux",
                r#""x86_64-linux""#,
                "nix:x is not available for Linux on arm64",
            ),
            // Not known to be the tool itself.
            (
                "wrapper",
                "dep-9",
                "x86_64-linux",
                mac,
                "cannot use nix:wrapper: dep-9 is only for macOS",
            ),
            (
                "x",
                "x-tools-1",
                "x86_64-linux",
                mac,
                "cannot use nix:x: x-tools-1 is only for macOS",
            ),
        ] {
            let message = other_system(attr, &refusal(name, own, platforms));
            assert_eq!(message.as_deref(), Some(said));
        }
        let helm = other_system("helm", &refusal("helm-0.9.0", "aarch64-darwin", linux)).unwrap();
        assert!(helm.starts_with("nix:helm is only for Linux. "));
        assert!(helm.ends_with("nix:kubernetes-helm"), "{helm}");
        assert_eq!(
            other_system("x", "'x-1' because it is marked as insecure"),
            None
        );
    }

    #[test]
    fn a_common_name_for_an_unfree_package_names_it() -> Result<()> {
        let module = r#"{ system, config, ... }: {
          google-chrome = if (config.allowUnfreePredicate or (_: false)) { pname = "chrome"; }
            then derivation { inherit system; name = "chrome-1"; builder = "/unused"; }
              // { version = "1"; meta.mainProgram = "chrome"; }
            else throw "Refusing to evaluate package 'chrome-1' because it has an unfree license";
        }"#;
        let nar = jdix_store::source::nar_from_files([("default.nix", module.as_bytes(), false)])?;
        let source = LargeSource::verify(&nar, &jdix_store::source::nar_hash(&nar))?;
        let error = Tools::new().select(&source, "x86_64-linux", "chrome");
        assert_eq!(
            error.err().unwrap().to_string(),
            "nixpkgs has no package chrome. Use nix:google-chrome instead"
        );
        Ok(())
    }

    #[test]
    fn a_refused_tool_names_the_problem_and_not_nix_settings() {
        use jdix_lib::nix::nixpkgs::select_tool;
        let module = r#"{ system, ... }: rec {
          unfree = throw "Refusing to evaluate package 'x-1' in /src/x.nix:1 because it has an unfree license\n  a) To temporarily allow unfree packages, set NIXPKGS_ALLOW_UNFREE=1";
          broken = throw "Refusing to evaluate package 'y-1' because it has problems:\n  - broken: This package is broken.\n\n  See also https://example.invalid";
          insecure = throw "Refusing to evaluate package 'z-1' in /nix/store/8pzpdfjsqyh9scmnn2irimk7iyfig9sr-source/z.nix:67 because it is marked as insecure";
          mac = throw "Refusing to evaluate package 'mas-7.0.0' in /nix/store/8pzpdfjsqyh9scmnn2irimk7iyfig9sr-source/m.nix:67 because it is not available on the requested hostPlatform:\n  hostPlatform.system = \"${system}\"\n  package.meta.platforms = [\n    \"aarch64-darwin\"\n  ]\n  package.meta.badPlatforms = [ ]";
          rust = { packages = throw "not evaluated"; };
          rustc = ripgrep;
          cargo = ripgrep;
          other = throw "some other failure";
          asserted = assert system == "aarch64-darwin"; { };
          sourceless = { aarch64-darwin = { }; }.${system};
          fuse = null;
          failed = "1" + 1;
          nulls = ripgrep // { type = null; };
          large = builtins.genList (n: n) 1000000000;
          unversioned = derivation { inherit system; name = "x"; builder = "/unused"; };
          nested = { ripgrep = throw "not evaluated"; };
          again = { agian = throw "not evaluated"; };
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
            let suggestions = Suggestions::default();
            let error = select_tool_suggesting(&source, "x86_64-linux", attr, &suggestions);
            let error = SelectError::from(error.unwrap_err());
            let similar = suggestions.find(&error.to_string());
            explain(attr, error, similar, |other| select(other).is_ok())
        };
        let program = error("rg");
        assert!(program.is::<Refused>());
        assert_eq!(
            program.to_string(),
            "nixpkgs has no package rg. Use nix:ripgrep instead"
        );
        for (attr, instead) in [
            ("ripgerp", "nix:ripgrep"),
            ("nested.ripgerp", "nix:nested.ripgrep"),
            ("nestd.ripgrep", "nix:nested.ripgrep"),
        ] {
            let error = error(attr);
            assert!(error.is::<Refused>());
            assert_eq!(
                error.to_string(),
                format!("nixpkgs has no package {attr}. Did you mean {instead}?")
            );
        }
        let names = |names: &[&str]| {
            let names = names.iter().map(|name| (*name).to_owned()).collect();
            similar_tools("a.b", 1, Some(Suggestion::SimilarNames(names)))
        };
        assert_eq!(
            names(&["x", "y", "z"]).unwrap(),
            "Did you mean nix:a.x, nix:a.y or nix:a.z?"
        );
        // In quotes, a name can have a dot in Nix, but not in mise.
        assert_eq!(names(&["1.2", "x"]).unwrap(), "Did you mean nix:a.x?");
        assert_eq!(names(&["1.2"]), None);
        // The first part exists and the second is missing, but the error only names "again".
        assert!(!error("again.again").to_string().contains("Did you mean"));
        // This nixpkgs has no nodejs to suggest, and nothing like the others.
        for attr in ["absent", "nested.rg", "node"] {
            assert_eq!(
                error(attr).to_string(),
                format!(
                    "nixpkgs has no package {attr}. Find its name at https://search.nixos.org/packages"
                )
            );
        }
        // Two packages together are what the name means, although it is a set of packages.
        assert_eq!(
            error("rust").to_string(),
            "nix:rust is not a package in nixpkgs. Use nix:rustc and nix:cargo instead"
        );
        let mac = error("mac");
        assert!(mac.is::<Refused>());
        assert_eq!(
            mac.to_string(),
            "cannot use nix:mac: mas-7.0.0 is only for macOS"
        );
        let fuse = error("fuse");
        assert!(fuse.is::<Refused>());
        assert_eq!(
            fuse.to_string(),
            "nix:fuse is not available for Linux on x64"
        );
        let insecure = error("insecure").to_string();
        assert!(
            insecure.ends_with("nixpkgs says: package 'z-1' because it is marked as insecure"),
            "{insecure}"
        );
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
        // Only what nixpkgs says about the package can leave a platform out of the lockfile.
        for (attr, absent) in [
            ("ripgerp", true),
            ("unfree", true),
            ("broken", true),
            ("other", true),
            ("asserted", true),
            ("sourceless", true),
            ("mac", true),
            ("fuse", true),
            ("nulls", false),
            ("failed", false),
            ("large", false),
            ("unversioned", false),
        ] {
            let error = error(attr);
            assert_eq!(is_absence(&error), absent, "{error:#}");
            // Another name is only for one that nixpkgs lacks.
            let suggests = format!("{error:#}").contains("Did you mean");
            assert_eq!(suggests, attr == "ripgerp", "{error:#}");
            assert_eq!(is_absence(&fallback_error(error)), absent, "{attr}");
        }
        let large = fallback_error(error("large")).to_string();
        assert!(
            large.starts_with("nix:large is too large for mise"),
            "{large}"
        );
        // A platform that nixpkgs does not have needs no such advice.
        for (attr, known) in [("failed", false), ("large", false), ("other", true)] {
            let error = not_known(error(attr), "macos-arm64");
            assert_eq!(!error.is::<crate::errors::NotKnown>(), known, "{error}");
        }
        let failed = format!("{:#}", error("failed"));
        assert!(
            failed.starts_with("cannot use nix:failed: cannot evaluate nixpkgs: "),
            "{failed}"
        );
    }

    #[test]
    fn a_lockfile_entry_keeps_its_output() -> Result<()> {
        // As nixpkgs' `libressl.nc`, which is `netcat`.
        let module = r#"{ system, config, ... }:
        let
          package = derivation {
            inherit system; name = "tls-4.4"; builder = "/unused"; outputs = [ "bin" "nc" ];
          } // { version = "4.4"; meta.mainProgram = "nc"; };
        in rec {
          tls = package;
          netcat = package // {
            inherit (package.nc) outputName outPath; outputSpecified = true;
          };
          # Unfree on macOS only.
          licensed = let
            pkg = netcat // { pname = "tls"; meta = { license = "mine"; mainProgram = "nc"; }; };
          in if system != "aarch64-darwin" || (config.allowUnfreePredicate or (_: false)) pkg then pkg
            else throw "Refusing to evaluate package 'tls-4.4' because it has an unfree license";
          # Another version on macOS.
          newer = netcat // { version = if system == "aarch64-darwin" then "4.5" else "4.4"; };
          unsupported = throw "unsupported system";
          sourceless = { riscv64-linux = { }; }.${system};
          none = null;
          failed = "1" + 1;
          large = builtins.genList (n: n) 1000000000;
        }"#;
        let nar = jdix_store::source::nar_from_files([("default.nix", module.as_bytes(), false)])?;
        let hash = jdix_store::source::nar_hash(&nar);
        let source = LargeSource::verify(&nar, &hash)?;
        let tools = Tools::new();
        let choose = |system: &'static str, attr: &str, locked: Option<&PlatformInfo>| {
            let select = |system: &str| tools.select_only(&source, system, attr);
            let (tool, named) = locked_choice(select(system)?, locked, select)?;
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
        let own = tools.select_only(&source, x64, "netcat")?;
        let deciding = |named: &Named, build| -> Vec<_> {
            let platforms = named.deciding(build).into_iter();
            platforms.map(|on| on.platform).collect()
        };
        for (elsewhere, absent) in [
            ("missing", true),
            ("unsupported", true),
            ("sourceless", true),
            ("none", true),
            ("failed", false),
            ("large", false),
        ] {
            let named = Named::new(own.clone(), |system| match system {
                "aarch64-darwin" => tools.select(&source, system, elsewhere),
                _ => tools.select(&source, system, "netcat"),
            });
            assert_eq!(deciding(&named, false), ["linux-x64", "linux-arm64"]);
            assert_eq!(named.unknown.is_empty(), absent, "{elsewhere}");
            let choice = locked_choice(own.clone(), Some(&entry), |system| {
                tools.select_only(&source, system, elsewhere)
            });
            if absent {
                assert!(choice?.1.is_some(), "{elsewhere}");
                continue;
            }
            assert_eq!(named.unknown, ["macos-arm64"]);
            let error = choice.unwrap_err();
            assert!(!is_absence(&error), "{error:#}");
            assert!(format!("{error:#}").contains("which output of nix:netcat is in mise.lock"));
        }
        // Where only the license is in the way, it depends on whether mise may build it.
        let own = choose(x64, "licensed", None)?.1.unwrap();
        let named = Named::new(own, |system| tools.select(&source, system, "licensed"));
        assert!(named.unknown.is_empty());
        assert_eq!(deciding(&named, false), ["linux-x64", "linux-arm64"]);
        let all = ["linux-x64", "linux-arm64", "macos-arm64"];
        assert_eq!(deciding(&named, true), all);
        // Another version can't be in the entry.
        let own = choose(x64, "newer", None)?.1.unwrap();
        let named = Named::new(own, |system| tools.select(&source, system, "newer"));
        assert!(named.unknown.is_empty());
        assert_eq!(deciding(&named, true), ["linux-x64", "linux-arm64"]);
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
        // As from jdix, which puts the package and the file in front.
        let reason = "/s/r/abc-d: /s/r/abc-d/libexec/d-1.pdmp: store reference in an \
                      unsupported binary format";
        let error = explain_not_built(&output, false, publish(reason).into()).await;
        assert_eq!(
            format!("{error:#}"),
            "mise cannot install nix:d@1.3 yet: its file d-1.pdmp refers to /nix/store in a \
             format that mise cannot change. Use another backend for it"
        );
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
