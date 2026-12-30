//! Updates the charts a Helm chart depends on: the requirements in Chart.yaml
//! and the versions Chart.lock holds. The lock's digest is worked out here, as
//! Helm does, so that no chart is downloaded and the lock gets the version the
//! release age allows rather than the newest one.
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use async_trait::async_trait;
use jdx_err::{OptionExt, Result, WrapErr, bail};
use jiff::Timestamp;
use regex::Regex;
use semver::{Comparator, Op, Version, VersionReq};
use serde::{Deserialize, Serialize};
use yaml_edit::{Document, YamlFile, YamlNode};

use super::DepsUpgrade;
use super::ci::docker::{Hosted, scalar_span, unavailable};
use super::ci::included;
use super::planner::{Change, Plan, Planner, Takes, cutoff};
use crate::http::HTTP;

pub(super) struct Helm;

#[async_trait(?Send)]
impl Planner for Helm {
    fn name(&self) -> &'static str {
        "helm"
    }

    fn title(&self) -> &'static str {
        "Update Helm chart dependencies"
    }

    fn takes(&self) -> Takes {
        Takes {
            bump: true,
            release_age: true,
            exclude_path: true,
        }
    }

    fn used(&self, root: &Path) -> Result<bool> {
        Ok(!names(root, &[])?.is_empty())
    }

    fn locks(&self, root: &Path) -> Result<Vec<PathBuf>> {
        // By name, so that a chart mise cannot read still counts.
        let mut files = included(root, &[])?;
        files.retain(|path| path.ends_with("Chart.yaml") || path.ends_with("Chart.lock"));
        Ok(files)
    }

    async fn plan(&self, root: &Path, opts: &DepsUpgrade) -> Result<Plan> {
        plan(root, opts).await
    }

    async fn names(&self, root: &Path, opts: &DepsUpgrade) -> Result<BTreeSet<String>> {
        names(root, &opts.exclude_path)
    }
}

/// One entry of `dependencies`. The order of the fields, and which are left
/// out when empty, is Helm's: the digest is of this as JSON.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Dependency {
    name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    version: String,
    #[serde(default)]
    repository: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    condition: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tags: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    enabled: bool,
    #[serde(
        default,
        rename = "import-values",
        skip_serializing_if = "Vec::is_empty"
    )]
    import_values: Vec<ImportValue>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    alias: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
enum ImportValue {
    Key(String),
    Pair(BTreeMap<String, String>),
}

impl Dependency {
    /// Where its releases are listed, or None when that is not a remote
    /// repository this file names: one on disk, or an alias of one that
    /// only this machine's Helm knows.
    fn source(&self) -> Option<Source> {
        let repository = self.repository.trim_end_matches('/');
        if let Some(path) = repository.strip_prefix("oci://") {
            // A chart can sit at the root of its registry.
            return Some(match path.split_once('/') {
                Some((host, path)) => Source::Oci(host.into(), format!("{path}/{}", self.name)),
                None => Source::Oci(path.into(), self.name.clone()),
            });
        }
        (repository.starts_with("https://") || repository.starts_with("http://"))
            .then(|| Source::Index(format!("{repository}/index.yaml")))
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Source {
    /// The index of an HTTP repository.
    Index(String),
    /// A registry, and the repository of the chart on it.
    Oci(String, String),
}

impl Source {
    /// The host, for messages: the rest of an address can hold a login.
    fn host(&self) -> String {
        let url = match self {
            Self::Index(url) => url.clone(),
            Self::Oci(host, _) => format!("https://{host}"),
        };
        let url = reqwest::Url::parse(&url).ok();
        let host = url
            .as_ref()
            .and_then(|url| Some((url.host_str()?, url.port())));
        match host {
            Some((host, Some(port))) => format!("{host}:{port}"),
            Some((host, None)) => host.to_string(),
            None => "its repository".to_string(),
        }
    }
}

/// A released version of a chart, as its repository writes it.
#[derive(Clone, Debug, PartialEq)]
struct Release {
    version: Version,
    text: String,
    created: Option<Timestamp>,
}

impl Release {
    fn new(text: &str, created: Option<Timestamp>) -> Option<Self> {
        Some(Self {
            version: version(text)?,
            text: text.to_string(),
            created,
        })
    }
}

/// A chart's version. Helm takes one that starts with `v`.
fn version(text: &str) -> Option<Version> {
    Version::parse(text.strip_prefix('v').unwrap_or(text)).ok()
}

/// Where a chart's releases came from, read once per run.
enum Listing {
    /// The charts of an HTTP repository, by name.
    Index(BTreeMap<String, Vec<Release>>),
    Oci(Vec<Release>),
}

impl Listing {
    async fn read(source: &Source) -> Result<Self> {
        #[derive(Deserialize)]
        struct Index {
            #[serde(default)]
            entries: BTreeMap<String, Vec<Entry>>,
        }
        #[derive(Deserialize)]
        struct Entry {
            version: String,
            #[serde(default)]
            created: Option<String>,
        }
        match source {
            Source::Index(url) => {
                let text = HTTP.get_text(url.as_str()).await?;
                let indexes: Vec<Index> = mise_util::yaml::from_lockfile_str(&text)?;
                let index = indexes.into_iter().next().wrap_err("the index is empty")?;
                let releases = |entries: Vec<Entry>| {
                    let release = |entry: &Entry| {
                        let created = entry.created.as_ref().and_then(|date| date.parse().ok());
                        Release::new(&entry.version, created)
                    };
                    entries.iter().filter_map(release).collect()
                };
                let entries = index.entries.into_iter();
                Ok(Self::Index(
                    entries.map(|(name, e)| (name, releases(e))).collect(),
                ))
            }
            Source::Oci(host, repo) => {
                let tags = Hosted::open(host, repo).await?.tags().await?;
                // A tag cannot hold the + of a version, so Helm writes _.
                let release = |tag: &String| Release::new(&tag.replace('_', "+"), None);
                Ok(Self::Oci(tags.iter().filter_map(release).collect()))
            }
        }
    }

    fn releases(&self, name: &str) -> &[Release] {
        match self {
            Self::Index(charts) => charts.get(name).map_or(&[], Vec::as_slice),
            Self::Oci(releases) => releases,
        }
    }
}

/// A requirement as Helm reads it: any of several sets of comparators. None
/// for one mise does not read, such as `!=1.0.0`.
struct Requirement(Vec<VersionReq>);

impl Requirement {
    fn parse(text: &str) -> Option<Self> {
        static COMPARATOR: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                r"^[\s,]*(?P<op>>=|=>|<=|=<|[=><~^])?\s*v?(?P<major>\d+|[xX*])(?:\.(?P<minor>\d+|[xX*]))?(?:\.(?P<patch>\d+|[xX*]))?(?:-(?P<pre>[0-9A-Za-z.-]+))?(?:\+[0-9A-Za-z.-]+)?(?:[\s,]+|$)",
            )
            .unwrap()
        });
        let set = |text: &str| {
            let mut rest = text.trim();
            let mut comparators = vec![];
            let mut any = false;
            while !rest.is_empty() {
                let caps = COMPARATOR.captures(rest)?;
                // x, X and * stand for any number.
                let part = |name| caps.name(name)?.as_str().parse::<u64>().ok();
                rest = &rest[caps[0].len()..];
                let Some(major) = part("major") else {
                    any = true;
                    continue;
                };
                let minor = part("minor");
                let op = match caps.name("op").map(|op| op.as_str()) {
                    None | Some("=") => Op::Exact,
                    Some(">") => Op::Greater,
                    Some("<") => Op::Less,
                    Some(">=" | "=>") => Op::GreaterEq,
                    Some("<=" | "=<") => Op::LessEq,
                    Some("~") => Op::Tilde,
                    _ => Op::Caret,
                };
                comparators.push(Comparator {
                    op,
                    major,
                    minor,
                    patch: minor.and_then(|_| part("patch")),
                    pre: match caps.name("pre") {
                        Some(pre) => semver::Prerelease::new(pre.as_str()).ok()?,
                        None => semver::Prerelease::EMPTY,
                    },
                });
            }
            (any || !comparators.is_empty()).then_some(VersionReq { comparators })
        };
        static HYPHEN: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^\s*([^\s<>=~^]+)\s+-\s+([^\s<>=~^]+)\s*$").unwrap());
        text.split("||")
            .map(|text| set(&HYPHEN.replace(text, ">=$1 <=$2")))
            .collect::<Option<Vec<_>>>()
            .map(Self)
    }

    fn allows(&self, version: &Version) -> bool {
        self.0.iter().any(|set| set.matches(version))
    }
}

/// The lowest version `text` can stand for, when it is one version, or one
/// range with a single version in it.
fn base(text: &str) -> Option<Version> {
    let parts = SINGLE.captures(text)?;
    let part = |name| {
        let part = parts.name(name)?.as_str();
        part.parse::<u64>().ok()
    };
    let mut version = Version::new(
        part("major")?,
        part("minor").unwrap_or(0),
        part("patch").unwrap_or(0),
    );
    if let Some(pre) = parts.name("pre") {
        version.pre = semver::Prerelease::new(pre.as_str()).ok()?;
    }
    Some(version)
}

static SINGLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?P<op>[~^=]?\s*)(?P<v>v?)(?P<major>\d+)(?:\.(?P<minor>\d+|[xX*]))?(?:\.(?P<patch>\d+|[xX*]))?(?:-(?P<pre>[0-9A-Za-z.-]+))?(?:\+[0-9A-Za-z.-]+)?$",
    )
    .unwrap()
});

/// `requirement` moved to `release` in the same form: a caret stays a caret,
/// and `1.2.x` becomes `2.0.x`. None for a form with more than one version.
fn moved(requirement: &str, release: &Release) -> Option<String> {
    let parts = SINGLE.captures(requirement)?;
    let op = &parts["op"];
    let Version {
        major,
        minor,
        patch,
        ..
    } = release.version;
    let numbers = [("minor", minor), ("patch", patch)];
    let full = numbers.iter().all(|(name, _)| {
        parts
            .name(name)
            .is_some_and(|p| p.as_str().parse::<u64>().is_ok())
    });
    if full && (op.is_empty() || op.starts_with('=')) {
        return Some(format!("{op}{}", release.text));
    }
    let mut text = format!("{op}{}{major}", &parts["v"]);
    for (name, number) in numbers {
        match parts.name(name).map(|part| part.as_str()) {
            None => break,
            Some(part) if part.parse::<u64>().is_ok() => text.push_str(&format!(".{number}")),
            Some(any) => text.push_str(&format!(".{any}")),
        }
    }
    if full && !release.version.pre.is_empty() {
        text.push_str(&format!("-{}", release.version.pre));
    }
    Some(text)
}

/// Whether going from `old` to `new` can break what uses the chart.
fn breaking(old: &Version, new: &Version) -> bool {
    old.major != new.major || (old.major == 0 && old.minor != new.minor)
}

/// The digest Helm gives a lock: of the requirements and what they locked.
fn lock_digest(requirements: &[Dependency], locked: &[Dependency]) -> Result<String> {
    use sha2::{Digest, Sha256};
    // Go writes these characters as escapes. They are only in strings here.
    let json = serde_json::to_string(&[requirements, locked])?
        .replace('&', "\\u0026")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    Ok(format!("sha256:{}", hex::encode(Sha256::digest(json))))
}

/// A file with a list of dependencies, and where each one's version is in it.
struct Listed {
    path: PathBuf,
    text: String,
    dependencies: Vec<Dependency>,
    spans: Vec<Option<Range<usize>>>,
    digest: Option<Range<usize>>,
}

impl Listed {
    fn read(root: &Path, path: PathBuf) -> Result<Self> {
        #[derive(Deserialize)]
        struct File {
            #[serde(default)]
            dependencies: Option<Vec<Dependency>>,
        }
        let text = std::fs::read_to_string(root.join(&path))?;
        let file: File = mise_util::yaml::from_str(&text)?;
        let dependencies = file.dependencies.unwrap_or_default();
        let doc = YamlFile::parse(&text).to_result()?.documents().next();
        let entries: Vec<YamlNode> = doc
            .as_ref()
            .and_then(|doc| doc.get("dependencies"))
            .and_then(|list| Some(list.as_sequence()?.values().collect()))
            .unwrap_or_default();
        if entries.len() != dependencies.len() {
            bail!("could not find every dependency");
        }
        let spans = entries.iter().zip(&dependencies).map(|(entry, dep)| {
            let node = entry.get("version")?;
            let span = scalar_span(&text, &node)?;
            // An unquoted 1.10 is the number 1.1, and Helm refuses it.
            let quoted = node.byte_range().start as usize != span.start;
            let plain = quoted || dep.version.parse::<f64>().is_err();
            (plain && text[span.clone()] == dep.version).then_some(span)
        });
        let digest = |doc: &Document| scalar_span(&text, &doc.get("digest")?);
        Ok(Self {
            spans: spans.collect(),
            digest: doc.as_ref().and_then(digest),
            path,
            dependencies,
            text,
        })
    }

    /// The text with the versions of `dependencies`, and `digest` if any.
    fn with(&self, dependencies: &[Dependency], digest: Option<&str>) -> String {
        let mut edits: Vec<_> = self
            .spans
            .iter()
            .zip(dependencies)
            .filter_map(|(span, dep)| Some((span.clone()?, dep.version.as_str())))
            .chain(self.digest.clone().zip(digest))
            .collect();
        edits.sort_by_key(|(span, _)| std::cmp::Reverse(span.start));
        let mut text = self.text.clone();
        for (span, value) in edits {
            text.replace_range(span, value);
        }
        text
    }
}

struct Chart {
    manifest: Listed,
    lock: Option<Listed>,
}

/// The charts under `root` whose dependencies mise can update.
fn charts(root: &Path, exclude_path: &[PathBuf]) -> Result<Vec<Chart>> {
    let files: BTreeSet<PathBuf> = included(root, exclude_path)?.into_iter().collect();
    // Packages that are committed stay so when they are excluded.
    let committed_files = included(root, &[])?;
    let mut charts: Vec<Chart> = vec![];
    // Chart directories another chart fetched, which are not this project's.
    let mut fetched = BTreeSet::new();
    let mut paths: Vec<_> = committed_files
        .iter()
        .filter(|path| path.ends_with("Chart.yaml"))
        .collect();
    // A chart comes before the ones inside it.
    paths.sort_by_key(|path| path.components().count());
    for path in paths {
        let dir = path.parent().unwrap_or(Path::new(""));
        if fetched.iter().any(|fetched| dir.starts_with(fetched)) {
            continue;
        }
        let included = files.contains(path);
        let manifest = match Listed::read(root, path.clone()) {
            Ok(manifest) => manifest,
            // A template of a chart is not one yet.
            Err(err) => {
                if included {
                    warn_once!("not updating {}: {err:#}", path.display());
                }
                continue;
            }
        };
        let committed: Vec<PathBuf> = manifest
            .dependencies
            .iter()
            .filter(|dep| dep.source().is_some())
            .map(|dep| dir.join("charts").join(&dep.name))
            .filter(|dep| {
                let manifest = dep.join("Chart.yaml");
                committed_files.contains(&manifest)
                    || committed_files.iter().any(|file| {
                        let (Some(file), Some(name)) = (file.to_str(), dep.to_str()) else {
                            return false;
                        };
                        let rest = file.strip_suffix(".tgz").and_then(|f| f.strip_prefix(name));
                        rest.and_then(|rest| rest.strip_prefix('-'))
                            .is_some_and(|text| version(text).is_some())
                    })
            })
            .collect();
        // Those are left alone whatever keeps mise from updating this one.
        fetched.extend(committed.iter().cloned());
        if !included || !manifest.dependencies.iter().any(|d| d.source().is_some()) {
            continue;
        }
        if !committed.is_empty() {
            warn_once!(
                "not updating {}: the charts it depends on are committed next to it, so run `helm dependency update` instead",
                path.display()
            );
            continue;
        }
        let read_lock = || -> Result<Option<Listed>> {
            let lock = dir.join("Chart.lock");
            // One that mise may not write would no longer fit the chart.
            if !files.contains(&lock) && root.join(&lock).symlink_metadata().is_ok() {
                bail!("its Chart.lock is excluded, ignored by Git or a symbolic link");
            }
            let lock = files.contains(&lock).then(|| Listed::read(root, lock));
            lock.transpose()
        };
        let lock = match read_lock() {
            Ok(lock) => lock,
            Err(err) => {
                warn_once!("not updating {}: {err:#}", path.display());
                continue;
            }
        };
        if let Some(lock) = &lock
            && let Err(err) = check_lock(&manifest, lock)
        {
            warn_once!(
                "not updating {}: {err:#}; run `helm dependency update` first",
                path.display()
            );
            continue;
        }
        charts.push(Chart { manifest, lock });
    }
    charts.sort_by(|a, b| a.manifest.path.cmp(&b.manifest.path));
    Ok(charts)
}

/// Whether `lock` is the one Helm wrote for `manifest`. It also shows that
/// mise works out the digest as Helm did, before it writes one.
fn check_lock(manifest: &Listed, lock: &Listed) -> Result<()> {
    let same =
        |(a, b): (&Dependency, &Dependency)| a.name == b.name && a.repository == b.repository;
    let (required, locked) = (&manifest.dependencies, &lock.dependencies);
    let digest = lock.digest.clone().wrap_err("Chart.lock has no digest")?;
    if required.len() != locked.len()
        || !required.iter().zip(locked).all(same)
        || lock.text[digest] != lock_digest(required, locked)?
    {
        bail!("Chart.lock is out of date");
    }
    Ok(())
}

/// The names of the charts an update could move.
fn names(root: &Path, exclude_path: &[PathBuf]) -> Result<BTreeSet<String>> {
    let charts = charts(root, exclude_path)?;
    let dependencies = charts.iter().flat_map(|chart| &chart.manifest.dependencies);
    let remote = dependencies.filter(|dep| dep.source().is_some());
    Ok(remote.map(|dep| dep.name.clone()).collect())
}

/// What to do with one dependency.
#[derive(Debug, PartialEq)]
enum Choice<'a> {
    Keep,
    /// No newer release is old enough yet, or none can be read.
    Defer,
    /// A newer release cannot be dated.
    Undated,
    /// Move to this release, with this requirement.
    Move(&'a Release, String),
}

/// The releases `dep` could move to, newest first.
fn candidates<'a>(
    dep: &Dependency,
    locked: Option<&str>,
    releases: &'a [Release],
    bump: bool,
) -> Vec<&'a Release> {
    let requirement = Requirement::parse(&dep.version);
    let current = locked.and_then(version).or_else(|| base(&dep.version));
    // Without a lock or a single version to move there is nothing to compare.
    let Some(current) = current else {
        return vec![];
    };
    let allows = |release: &Release| {
        requirement
            .as_ref()
            .is_some_and(|requirement| requirement.allows(&release.version))
    };
    let mut found: Vec<_> = releases
        .iter()
        .filter(|release| release.version.cmp_precedence(&current).is_gt())
        // A prerelease moves to a later one of the same version, or a release.
        .filter(|release| {
            let Version {
                major,
                minor,
                patch,
                ..
            } = release.version;
            release.version.pre.is_empty()
                || (!current.pre.is_empty()
                    && (major, minor, patch) == (current.major, current.minor, current.patch))
        })
        // Without a lock, one the requirement allows is what Helm takes.
        .filter(|release| match allows(release) {
            true => locked.is_some(),
            false => bump && moved(&dep.version, release).is_some(),
        })
        .collect();
    found.sort_by(|a, b| b.version.cmp(&a.version));
    found
}

async fn choose<'a>(
    dep: &Dependency,
    locked: Option<&str>,
    source: &Source,
    releases: &'a [Release],
    bump: bool,
    deadline: Option<Timestamp>,
) -> Result<Choice<'a>> {
    let candidates = candidates(dep, locked, releases, bump);
    let mut registry = match source {
        Source::Oci(host, repo) if deadline.is_some() && !candidates.is_empty() => {
            let mut registry = Hosted::open(host, repo).await?;
            registry.tags().await?;
            Some(registry)
        }
        _ => None,
    };
    let deferred = !candidates.is_empty();
    let mut young = vec![];
    for &release in &candidates {
        if let Some(cutoff) = deadline {
            let created = match &mut registry {
                Some(registry) => match registry.dated(&release.text.replace('+', "_")).await {
                    // A listed tag can be gone.
                    Err(err) if unavailable(&err) => {
                        debug!("passing over {} {}: {err:#}", dep.name, release.text);
                        continue;
                    }
                    created => created?,
                },
                None => release.created,
            };
            match created {
                Some(created) if created <= cutoff => {}
                Some(_) => {
                    young.push(release);
                    continue;
                }
                None => return Ok(Choice::Undated),
            }
        }
        let allowed = Requirement::parse(&dep.version).is_some_and(|r| r.allows(&release.version));
        let requirement = match allowed {
            true => Some(dep.version.clone()),
            false => moved(&dep.version, release),
        };
        // Without a lock, Helm takes the newest release a requirement allows,
        // which must not be one that is too new. Of builds of one version it
        // can take any.
        let same = |other: &&Release| {
            *other != release && other.version.cmp_precedence(&release.version).is_eq()
        };
        let written = requirement.as_deref().and_then(Requirement::parse);
        let mut others = young
            .iter()
            .copied()
            .chain(candidates.iter().copied().filter(same));
        if locked.is_none()
            && deadline.is_some()
            && written.is_some_and(|r| others.any(|other| r.allows(&other.version)))
        {
            return Ok(Choice::Defer);
        }
        return Ok(match requirement {
            Some(requirement) => Choice::Move(release, requirement),
            None => Choice::Keep,
        });
    }
    Ok(if deferred {
        Choice::Defer
    } else {
        Choice::Keep
    })
}

async fn plan(root: &Path, opts: &DepsUpgrade) -> Result<Plan> {
    let mut plan = Plan::default();
    let mut listings = BTreeMap::<Source, Option<Listing>>::new();
    let cutoff = cutoff(opts)?;
    for chart in charts(root, &opts.exclude_path)? {
        let Chart { manifest, lock } = chart;
        let mut required = manifest.dependencies.clone();
        let mut locked = lock.as_ref().map(|lock| lock.dependencies.clone());
        for i in 0..required.len() {
            let dep = required[i].clone();
            let writable = manifest.spans[i].is_some()
                && lock.as_ref().is_none_or(|lock| lock.spans[i].is_some());
            let (Some(source), true) = (dep.source(), writable) else {
                continue;
            };
            if (!opts.package.is_empty() && !opts.package.contains(&dep.name))
                || opts.exclude_package.contains(&dep.name)
            {
                continue;
            }
            let deadline = cutoff.filter(|_| !opts.age_exclude.contains(&dep.name));
            let current = locked.as_ref().map(|locked| locked[i].version.clone());
            let keep = |err: &jdx_err::Report| {
                warn!("keeping {} {}: {err:#}", dep.name, dep.version);
            };
            if !listings.contains_key(&source) {
                let listing = Listing::read(&source)
                    .await
                    .wrap_err_with(|| format!("listing releases on {}", source.host()))
                    .inspect_err(keep);
                listings.insert(source.clone(), listing.ok());
            }
            let choice = match &listings[&source] {
                // One repository that cannot be read holds up no other.
                None => Choice::Defer,
                Some(listing) => {
                    let releases = listing.releases(&dep.name);
                    let locked = current.as_deref();
                    choose(&dep, locked, &source, releases, opts.bump, deadline)
                        .await
                        .inspect_err(keep)
                        .unwrap_or(Choice::Defer)
                }
            };
            let mut change = Change {
                path: manifest.path.clone(),
                name: dep.name.clone(),
                from: dep.version.clone(),
                to: dep.version.clone(),
                breaking: false,
                deferred: true,
                undated: false,
                shown: None,
                release: None,
            };
            match choice {
                Choice::Keep => continue,
                Choice::Defer => {}
                Choice::Undated => change.undated = true,
                Choice::Move(release, requirement) => {
                    let old = current.as_deref().and_then(version);
                    let old = old.or_else(|| base(&dep.version));
                    change.breaking = old.is_some_and(|old| breaking(&old, &release.version));
                    change.deferred = false;
                    if let Some(locked) = &mut locked {
                        locked[i].version = release.text.clone();
                    }
                    if requirement == dep.version {
                        // Only the lock moves, so that is what to show.
                        change.path = manifest.path.with_file_name("Chart.lock");
                        change.from = current.unwrap_or_default();
                        change.to = release.text.clone();
                    } else {
                        change.to = requirement.clone();
                        required[i].version = requirement;
                    }
                }
            }
            plan.changes.push(change);
        }
        if let (Some(lock), Some(locked)) = (lock, locked) {
            let digest = lock_digest(&required, &locked)?;
            let next = lock.with(&locked, Some(&digest));
            plan.edit(root, &lock.path, lock.text, next);
        }
        let next = manifest.with(&required, None);
        plan.edit(root, &manifest.path, manifest.text, next);
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn releases(versions: &[&str]) -> Vec<Release> {
        let release = |version: &&str| Release::new(version, None).unwrap();
        versions.iter().map(release).collect()
    }

    fn dependency(version: &str) -> Dependency {
        Dependency {
            name: "app".into(),
            version: version.into(),
            repository: "https://example.com/charts".into(),
            ..Default::default()
        }
    }

    #[test]
    fn requirements_as_helm_reads_them() {
        for (requirement, version, allowed) in [
            ("1.2.3", "1.2.3", true),
            ("1.2.3", "1.2.4", false),
            ("v1.2.3", "1.2.3", true),
            ("^1.2.0", "1.9.0", true),
            ("^1.2.0", "2.0.0", false),
            ("~1.2.0", "1.3.0", false),
            ("~1", "1.9.0", true),
            ("1.x.x", "1.9.0", true),
            ("1.2.*", "1.3.0", false),
            ("1", "1.4.2", true),
            ("*", "9.0.0", true),
            (">= 1.2.0, < 2.0.0", "1.9.0", true),
            (">=1.2.0 <2.0.0", "2.0.0", false),
            ("^1.0.0 || ^3.0.0", "3.1.0", true),
            ("^1.0.0 || ^3.0.0", "2.1.0", false),
            ("^1.0.0", "1.1.0-rc.1", false),
            ("1.0.0 - 2.0.0", "2.0.0", true),
            ("1.0.0 - 2.0.0", "2.0.1", false),
            ("1.0 - 2", "2.9.0", true),
        ] {
            let parsed = Requirement::parse(requirement).unwrap();
            let version = Version::parse(version).unwrap();
            assert_eq!(parsed.allows(&version), allowed, "{requirement} {version}");
        }
        for text in ["1.0.0 - ", "!=1.0.0", "latest", "", "{{ .x }}"] {
            assert!(Requirement::parse(text).is_none(), "{text}");
        }
    }

    #[test]
    fn a_requirement_keeps_its_form() {
        let release = Release::new("v2.3.4", None).unwrap();
        for (from, to) in [
            ("v1.0.0", Some("v2.3.4")),
            ("1.0.0", Some("v2.3.4")),
            ("=1.0.0", Some("=v2.3.4")),
            ("^1.0.0", Some("^2.3.4")),
            ("~v1.2", Some("~v2.3")),
            ("^1", Some("^2")),
            ("1.x.x", Some("2.x.x")),
            ("1.2.x", Some("2.3.x")),
            (">=1.0.0 <2.0.0", None),
            ("^1.0.0 || ^2.0.0", None),
        ] {
            assert_eq!(moved(from, &release).as_deref(), to, "{from}");
        }
    }

    #[test]
    fn releases_a_dependency_can_move_to() {
        let releases = releases(&["1.0.0", "1.2.0", "2.1.0-rc.1", "2.0.0", "1.10.0"]);
        let found = |requirement: &str, locked: Option<&str>, bump| {
            candidates(&dependency(requirement), locked, &releases, bump)
                .iter()
                .map(|release| release.text.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(found("^1.0.0", Some("1.0.0"), false), ["1.10.0", "1.2.0"]);
        assert_eq!(found("^1.0.0", None, false), Vec::<&str>::new());
        assert_eq!(found("^1.0.0", None, true), ["2.0.0"]);
        assert_eq!(found("^1.0.0", Some("1.2.0"), true), ["2.0.0", "1.10.0"]);
        assert_eq!(found("1.0.0", Some("1.0.0"), false), Vec::<&str>::new());
        assert_eq!(found("1.10.0", Some("1.10.0"), true), ["2.0.0"]);
        assert_eq!(found("2.0.0-beta.1", None, true), ["2.0.0"]);
        assert_eq!(found("2.1.0-beta.1", None, true), ["2.1.0-rc.1"]);
        // One with several versions is refreshed, and not rewritten.
        assert_eq!(found(">=1.0.0 <1.5.0", Some("1.0.0"), true), ["1.2.0"]);
    }

    #[test]
    fn breaking_follows_semver() {
        let breaks = |old, new| breaking(&version(old).unwrap(), &version(new).unwrap());
        assert!(breaks("1.9.0", "2.0.0"));
        assert!(!breaks("1.9.0", "1.10.0"));
        assert!(breaks("0.1.0", "0.2.0"));
        assert!(!breaks("0.1.0", "0.1.1"));
    }

    /// A chart and the lock `helm dependency update` 4.3.3 wrote for it.
    #[test]
    fn the_digest_is_the_one_helm_writes() {
        let dir = tempfile::tempdir().unwrap();
        let chart = r#"apiVersion: v2
name: demo
version: 0.1.0
dependencies:
  - name: podinfo
    version: ">=6.0.0 <6.6.0"
    repository: https://stefanprodan.github.io/podinfo
    condition: podinfo.enabled
    alias: front
    tags: [web, "a&b"]
    import-values:
      - data
      - child: service
        parent: front
  - name: argo-cd
    version: ^9.0.0
    repository: oci://ghcr.io/argoproj/argo-helm
"#;
        let lock = r#"dependencies:
- name: podinfo
  repository: https://stefanprodan.github.io/podinfo
  version: 6.5.4
- name: argo-cd
  repository: oci://ghcr.io/argoproj/argo-helm
  version: 9.7.1
digest: sha256:5c342a8b5394defea444576d3a5ccd32bc7d32eace6d856c41e611ef1cfee30c
generated: "2026-12-27T17:33:13.464545313-06:00"
"#;
        std::fs::write(dir.path().join("Chart.yaml"), chart).unwrap();
        std::fs::write(dir.path().join("Chart.lock"), lock).unwrap();
        let read = |name: &str| Listed::read(dir.path(), name.into()).unwrap();
        let (chart, lock) = (read("Chart.yaml"), read("Chart.lock"));
        check_lock(&chart, &lock).unwrap();
        // Any other requirement makes it another lock.
        let mut changed = chart;
        changed.dependencies[1].version = "^8.0.0".into();
        assert!(check_lock(&changed, &lock).is_err());
    }

    #[tokio::test]
    async fn without_a_lock_a_range_must_not_allow_a_young_release() {
        let time = |text: &str| Some(text.parse::<Timestamp>().unwrap());
        let releases: Vec<_> = [
            ("2.0.0", "2020-01-01T00:00:00Z"),
            ("2.1.0", "2030-01-01T00:00:00Z"),
        ]
        .into_iter()
        .map(|(version, created)| Release::new(version, time(created)).unwrap())
        .collect();
        let source = Source::Index(String::new());
        let deadline = time("2025-01-01T00:00:00Z");
        for (requirement, locked, moves) in [
            ("^1.0.0", None, false),
            ("^1.0.0", Some("1.0.0"), true),
            ("1.0.0", None, true),
        ] {
            let dep = dependency(requirement);
            let choice = choose(&dep, locked, &source, &releases, true, deadline);
            let choice = choice.await.unwrap();
            assert_eq!(
                matches!(choice, Choice::Move(..)),
                moves,
                "{requirement} {choice:?}"
            );
        }
        // Another build of a version is not a newer release.
        let builds = [Release::new("1.0.0+meta", None).unwrap()];
        assert_eq!(
            candidates(&dependency("^1.0.0"), Some("1.0.0"), &builds, true),
            Vec::<&Release>::new()
        );
        // Helm can take either build, so neither is chosen.
        let builds: Vec<_> = ["2.0.0+a", "2.0.0+z"]
            .into_iter()
            .map(|version| Release::new(version, time("2020-01-01T00:00:00Z")).unwrap())
            .collect();
        let dep = dependency("^1.0.0");
        let choice = choose(&dep, None, &source, &builds, true, deadline).await;
        assert_eq!(choice.unwrap(), Choice::Defer);
    }

    #[test]
    fn a_message_names_only_the_host() {
        let index = |url: &str| Source::Index(url.into()).host();
        assert_eq!(
            index("https://me:pw@charts.example/token/x?key=y"),
            "charts.example"
        );
        assert_eq!(index("http://127.0.0.1:80801/x"), "its repository");
        assert_eq!(index("http://127.0.0.1:8080/x"), "127.0.0.1:8080");
        assert_eq!(
            Source::Oci("localhost:5000".into(), "app".into()).host(),
            "localhost:5000"
        );
    }

    #[test]
    fn where_a_dependency_comes_from() {
        let source = |repository: &str| {
            Dependency {
                name: "app".into(),
                repository: repository.into(),
                ..Default::default()
            }
            .source()
        };
        assert_eq!(
            source("https://example.com/charts/"),
            Some(Source::Index(
                "https://example.com/charts/index.yaml".into()
            ))
        );
        assert_eq!(
            source("oci://ghcr.io/org/charts"),
            Some(Source::Oci("ghcr.io".into(), "org/charts/app".into()))
        );
        assert_eq!(
            source("oci://localhost:5000"),
            Some(Source::Oci("localhost:5000".into(), "app".into()))
        );
        for local in ["", "file://../app", "@bitnami", "alias:bitnami"] {
            assert_eq!(source(local), None, "{local}");
        }
    }
}
