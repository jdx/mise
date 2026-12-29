//! Known vulnerabilities in tool versions, looked up in [OSV.dev](https://osv.dev).
//!
//! OSV collects advisories from GitHub, PyPA, RustSec, the Go vulnerability
//! database, NVD and more under one schema. A package registry tool (`npm:`,
//! `pipx:`, `cargo:`, ...) is looked up by its package name; a tool released
//! from a git repository (`github:`, `aqua:`, node, python, ...) by the
//! repository and the version, which OSV matches against its release tags. OSV
//! decides whether a version is affected, so mise orders versions itself only to
//! find the release that fixes one, and for GitHub Actions, whose versions OSV
//! does not match.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use itertools::Itertools;
use jdx_err::{Result, WrapErr, ensure};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::args::BackendArg;
use crate::backend::ABackend;
use crate::backend::backend_type::BackendType;
use crate::config::{Config, Settings};
use crate::install_layout::catalog;
use crate::toolset::{ToolSource, ToolVersion};

mod release;
pub mod sarif;

pub use release::{Release, composer, nuget};

const OSV_API: &str = "https://api.osv.dev/v1";
/// Where OSV publishes every advisory of an ecosystem in one archive.
const OSV_EXPORT: &str = "https://osv-vulnerabilities.storage.googleapis.com";
/// The most queries `/v1/querybatch` takes in one request.
const OSV_BATCH_LIMIT: usize = 1000;

/// A package as OSV names it: an ecosystem and a name within it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct OsvPackage {
    pub ecosystem: String,
    pub name: String,
}

impl OsvPackage {
    pub fn new(ecosystem: &str, name: impl Into<String>) -> Self {
        Self {
            ecosystem: ecosystem.to_string(),
            name: name.into(),
        }
    }

    /// A git repository, which OSV matches against release tags.
    fn git(url: &str) -> Self {
        Self::new("GIT", url)
    }
}

/// One lookup for a tool version.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AdvisoryQuery {
    /// Names the tool may be published under, best first. With more than
    /// one, the first that OSV has any record of is used.
    pub packages: Vec<OsvPackage>,
    pub version: String,
}

impl AdvisoryQuery {
    fn new(package: OsvPackage, version: impl Into<String>) -> Self {
        Self {
            packages: vec![package],
            version: version.into(),
        }
    }
}

/// The OSV lookups for `version` of a tool, given its backend type and tool
/// name. Empty when mise knows no advisory source for the tool.
pub fn queries_for(backend: &BackendType, tool_name: &str, version: &str) -> Vec<AdvisoryQuery> {
    match backend {
        // A git source or a tarball URL is not a registry package, and its
        // name can carry credentials that must not be sent anywhere. npm
        // package names never contain a `:`.
        BackendType::Npm if tool_name.contains(':') => vec![],
        BackendType::Npm => vec![AdvisoryQuery::new(
            OsvPackage::new("npm", tool_name),
            version,
        )],
        BackendType::Gem => vec![AdvisoryQuery::new(
            OsvPackage::new("RubyGems", tool_name),
            version,
        )],
        BackendType::Dotnet => vec![AdvisoryQuery::new(
            OsvPackage::new("NuGet", tool_name),
            version,
        )],
        BackendType::Pipx => pipx_queries(tool_name, version),
        BackendType::Cargo => cargo_queries(tool_name, version),
        BackendType::Go => go_module_query(tool_name, version).into_iter().collect(),
        BackendType::Github | BackendType::Aqua => match tool_name.split_once('/') {
            Some((owner, repo)) if !repo.contains('/') => github_queries(owner, repo, version),
            _ => vec![],
        },
        // GitLab paths are case-insensitive, and OSV matches repository URLs
        // exactly, as it stores them: lowercase.
        BackendType::Gitlab => vec![AdvisoryQuery::new(
            OsvPackage::git(&format!("https://gitlab.com/{tool_name}").to_lowercase()),
            version,
        )],
        BackendType::Packslip => crate::backend::packslip::project_name(tool_name)
            .ok()
            .and_then(|project| {
                // Only a github.com project has a repository here, and a
                // subproject such as `github.com/oxc-project/oxc/oxlint` is
                // released from it.
                let (_, owner, repo) = packslip::model::repository(&project)?;
                Some(github_queries(owner, repo, version))
            })
            .unwrap_or_default(),
        BackendType::Core => core_queries(tool_name, version),
        _ => vec![],
    }
}

/// The lookups for a tool released from `github.com/<owner>/<repo>`, whose
/// release `version`. Go programs are also looked up as Go modules, where the
/// Go vulnerability database has fixed versions.
///
/// The version is sent as it is, not as the release tag: OSV matches it
/// against the repository's tags loosely, so `1.7` finds the same advisories
/// as `jq-1.7`, and `20.0.0` the same as `v20.0.0`.
pub fn github_queries(owner: &str, repo: &str, version: &str) -> Vec<AdvisoryQuery> {
    let repo = repo.trim_end_matches(".git");
    if owner.is_empty() || repo.is_empty() {
        return vec![];
    }
    let module = format!("github.com/{owner}/{repo}");
    let mut modules = vec![];
    if let Some(major) = major_version(version).filter(|major| *major >= 2) {
        modules.push(OsvPackage::new("Go", format!("{module}/v{major}")));
    }
    modules.push(OsvPackage::new("Go", module));
    vec![
        AdvisoryQuery {
            packages: modules,
            version: version.to_string(),
        },
        // OSV stores GitHub repository URLs in lowercase and matches them exactly.
        AdvisoryQuery::new(
            OsvPackage::git(&format!("https://github.com/{owner}/{repo}").to_lowercase()),
            version,
        ),
    ]
}

fn core_queries(tool_name: &str, version: &str) -> Vec<AdvisoryQuery> {
    // Only plain release numbers: `python = "pypy3.10-7.3.15"` is not CPython.
    if !version.starts_with(|c: char| c.is_ascii_digit()) {
        return vec![];
    }
    let repo = match tool_name {
        "go" => {
            return vec![AdvisoryQuery::new(OsvPackage::new("Go", "stdlib"), version)];
        }
        "node" => "nodejs/node",
        "python" => "python/cpython",
        "deno" => "denoland/deno",
        "bun" => "oven-sh/bun",
        "erlang" => "erlang/otp",
        _ => return vec![],
    };
    vec![AdvisoryQuery::new(
        OsvPackage::git(&format!("https://github.com/{repo}")),
        version,
    )]
}

fn pipx_queries(tool_name: &str, version: &str) -> Vec<AdvisoryQuery> {
    let source = tool_name.strip_prefix("git+").unwrap_or(tool_name);
    let github_path = source
        .strip_prefix("https://github.com/")
        .or_else(|| (!source.contains(':') && source.contains('/')).then_some(source));
    if let Some(path) = github_path {
        let path = path.split(['@', '#']).next().unwrap_or_default();
        return match path
            .trim_end_matches('/')
            .split('/')
            .collect_vec()
            .as_slice()
        {
            [owner, repo] => vec![AdvisoryQuery::new(
                OsvPackage::git(
                    &format!(
                        "https://github.com/{owner}/{}",
                        repo.trim_end_matches(".git")
                    )
                    .to_lowercase(),
                ),
                version,
            )],
            _ => vec![],
        };
    }
    if source.contains(':') {
        return vec![];
    }
    let name = source.split('[').next().unwrap_or(source);
    vec![AdvisoryQuery::new(
        OsvPackage::new("PyPI", normalize_pypi_name(name)),
        version,
    )]
}

fn cargo_queries(tool_name: &str, version: &str) -> Vec<AdvisoryQuery> {
    if let Some(path) = tool_name.strip_prefix("https://github.com/") {
        return match path
            .trim_end_matches('/')
            .split('/')
            .collect_vec()
            .as_slice()
        {
            [owner, repo] => github_queries(owner, repo, version)
                .into_iter()
                .filter(|q| q.packages.iter().all(|p| p.ecosystem == "GIT"))
                .collect(),
            _ => vec![],
        };
    }
    if tool_name.contains(['/', ':']) {
        return vec![];
    }
    vec![AdvisoryQuery::new(
        OsvPackage::new("crates.io", tool_name),
        version,
    )]
}

/// A `go:` tool names a package, and the module holding it is one of the
/// package path's prefixes, longest first.
fn go_module_query(tool_name: &str, version: &str) -> Option<AdvisoryQuery> {
    let parts = tool_name.split('/').collect_vec();
    let packages = (2..=parts.len())
        .rev()
        .map(|i| OsvPackage::new("Go", parts[..i].join("/")))
        .collect_vec();
    (!packages.is_empty()).then(|| AdvisoryQuery {
        packages,
        version: version.to_string(),
    })
}

/// PyPI compares names after lowercasing and folding runs of `-`, `_` and
/// `.` into one `-` (PEP 503).
fn normalize_pypi_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.trim().chars() {
        if matches!(c, '-' | '_' | '.') {
            if !out.ends_with('-') {
                out.push('-');
            }
        } else {
            out.push(c.to_ascii_lowercase());
        }
    }
    out
}

/// The leading number of a version such as `2.40.1` or `v2.40.1`.
fn major_version(version: &str) -> Option<u64> {
    let digits = version
        .trim_start_matches('v')
        .split(|c: char| !c.is_ascii_digit())
        .next()?;
    digits.parse().ok()
}

/// Whether `version` names a release that OSV could know about, rather
/// than a request mise resolves elsewhere (`ref:main`, `path:...`).
fn is_release(version: &str) -> bool {
    !version.is_empty()
        && !matches!(version, "latest" | "system")
        && ![
            "ref:", "path:", "sub-", "prefix:", "tag:", "rev:", "branch:",
        ]
        .iter()
        .any(|p| version.starts_with(p))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, strum::Display)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum Severity {
    Low,
    Medium,
    High,
    Critical,
}

/// A CVSS vector from an advisory, with the base score it works out to.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Cvss {
    pub vector: String,
    pub score: f64,
    /// The rating on the vector's own version's scale: CVSS v2 has no
    /// "critical", so a 9.5 there is "high".
    #[serde(skip)]
    severity: Option<Severity>,
}

impl Cvss {
    /// The base score of a vector such as `CVSS:4.0/AV:N/AC:L/AT:N/...`, or
    /// `None` if it is not a CVSS v2, v3 or v4 vector.
    fn new(vector: &str) -> Option<Self> {
        let parsed: cvss::Cvss = cvss4_base(vector)
            .as_deref()
            .unwrap_or(vector)
            .parse()
            .ok()?;
        let severity = match parsed.severity() {
            cvss::Severity::None => None,
            cvss::Severity::Low => Some(Severity::Low),
            cvss::Severity::Medium => Some(Severity::Medium),
            cvss::Severity::High => Some(Severity::High),
            cvss::Severity::Critical => Some(Severity::Critical),
        };
        Some(Self {
            vector: vector.to_string(),
            score: parsed.score(),
            severity,
        })
    }
}

/// A CVSS v4 vector with only its base metrics. The crate's v4 score takes
/// threat and environmental metrics into account, such as `MVC:N`, which an
/// advisory's base score leaves out. Its v2 and v3 scores are already base
/// scores.
fn cvss4_base(vector: &str) -> Option<String> {
    const BASE: [&str; 11] = [
        "AV", "AC", "AT", "PR", "UI", "VC", "VI", "VA", "SC", "SI", "SA",
    ];
    let rest = vector.strip_prefix("CVSS:4.0/")?;
    let metrics = rest
        .split('/')
        .filter(|m| m.split_once(':').is_some_and(|(k, _)| BASE.contains(&k)));
    Some(std::iter::once("CVSS:4.0").chain(metrics).join("/"))
}

/// A request for a tool version.
#[derive(Debug, Clone)]
pub struct Asked {
    pub source: ToolSource,
    /// The tool as `source` names it.
    pub requested: Arc<BackendArg>,
    /// The version as `source` asks for it, such as `20` for `20.18.1`.
    pub requested_version: String,
}

/// One advisory that affects one tool version.
#[derive(Debug, Clone, Serialize)]
pub struct Finding {
    #[serde(skip)]
    pub ba: Arc<BackendArg>,
    pub tool: String,
    pub version: String,
    pub id: String,
    pub aliases: Vec<String>,
    pub severity: Option<Severity>,
    /// The advisory's CVSS vector and its base score, when it gives one.
    pub cvss: Option<Cvss>,
    pub summary: String,
    /// Versions that fix the advisory, as the advisory lists them. Empty when
    /// it names fixes only as commits.
    pub fixed: Vec<String>,
    pub url: String,
    /// What asked for this version: a config file, an argument or an
    /// environment variable.
    pub source: ToolSource,
    /// The tool as `source` names it, which `ba` need not be.
    #[serde(skip)]
    pub requested: Arc<BackendArg>,
    /// The version as `source` asks for it, such as `20` for `20.18.1`.
    #[serde(skip)]
    pub requested_version: String,
    /// The other sources that ask for this version, such as other projects of
    /// a monorepo.
    #[serde(skip)]
    pub also_asked_by: Vec<Asked>,
}

/// A tool version that was not looked up.
#[derive(Debug, Clone, Serialize)]
pub struct Unchecked {
    #[serde(skip)]
    pub ba: Arc<BackendArg>,
    pub tool: String,
    pub version: String,
    pub source: ToolSource,
}

#[derive(Debug, Default)]
pub struct Report {
    pub findings: Vec<Finding>,
    pub unchecked: Vec<Unchecked>,
    /// How many tool versions were looked up.
    pub checked: usize,
    /// Whether a finding affects each item scanned, in the order given. A
    /// finding for one advisory source does not affect an item of the same
    /// tool and version with another.
    pub affected: Vec<bool>,
}

impl Report {
    /// Says which tool versions were not looked up, so that no findings is
    /// not read as a clean result for them.
    pub fn log_unchecked(&self) {
        if !self.unchecked.is_empty() {
            info!(
                "not checked, no known advisory source: {}",
                self.unchecked
                    .iter()
                    .map(|u| format!("{}@{}", u.tool, u.version))
                    .join(", ")
            );
        }
    }
}

/// The tool's name to show, without any credentials a URL in it carries.
fn display_name(backend: &ABackend) -> String {
    crate::install_layout::resolver::redact_credentials(backend.id())
}

/// The OSV lookups for a resolved tool version, which also say what it is
/// released as: `mise sbom` identifies tools by them. Empty for a version that
/// is no release, or a tool with no advisory source.
pub async fn advisory_queries(
    config: &Arc<Config>,
    backend: &ABackend,
    tv: &ToolVersion,
) -> Vec<AdvisoryQuery> {
    // An installed version can be named by its install directory, such as
    // `4.17.15~aube~<digest>` for an npm package locked with its graph.
    // OSV knows the release.
    let mut release = tv.clone();
    release.strip_install_path_identity();
    if !is_release(&release.version) {
        return vec![];
    }
    // No config asks for this version, so only its install record can say which
    // registry it came from. The current config may name another one.
    // One this user may not look for could name a private registry, so it counts.
    let recorded_dir = matches!(tv.request.source(), ToolSource::Unknown)
        .then_some(tv.install_path.as_deref())
        .flatten()
        .filter(|dir| catalog::has_receipt(dir) || catalog::receipt_hidden(dir));
    let Some(dir) = recorded_dir else {
        return backend.advisory_queries(config, &release).await;
    };
    match crate::install_layout::resolver::recorded_options(dir) {
        Some(options) => {
            backend
                .installed_advisory_queries(config, &release, &options)
                .await
        }
        // A record that cannot be read may name a private registry.
        None => vec![],
    }
}

/// Looks up every tool version in `items` in OSV, each with the backend it
/// resolved to and the config that asks for it. A tool version listed twice is looked up once, unless its
/// entries have different advisory sources (one from a GitHub Enterprise
/// `api_url`, one from public GitHub).
pub async fn scan(items: Vec<(ABackend, ToolVersion, Arc<Config>)>) -> Result<Report> {
    ensure!(
        !mise_util::network::offline(&Settings::get()),
        "checking for vulnerabilities needs OSV.dev, but offline mode is enabled"
    );
    let mut report = Report::default();
    let mut planned = vec![];
    // Each item's index in `planned`, or None when it is not looked up.
    let mut item_plan = vec![];
    let mut listed = HashMap::new();
    for (backend, tv, config) in items {
        // The report keeps the version's name as it was given.
        let queries = advisory_queries(&config, &backend, &tv).await;
        let source = tv.request.source().clone();
        let requested = tv.request.ba().clone();
        let requested_version = tv.request.version();
        let version = tv.version;
        let key = (backend.id().to_string(), version.clone(), queries.clone());
        if let Some(plan) = listed.get(&key) {
            if let Some(i) = *plan {
                let (.., asked): &mut (_, _, _, Vec<Asked>) = &mut planned[i];
                if asked.iter().all(|a| a.source != source) {
                    asked.push(Asked {
                        source,
                        requested,
                        requested_version,
                    });
                }
            }
            item_plan.push(*plan);
            continue;
        }
        let plan = if queries.is_empty() {
            report.unchecked.push(Unchecked {
                ba: backend.ba().clone(),
                tool: display_name(&backend),
                version,
                source,
            });
            None
        } else {
            let asked = vec![Asked {
                source,
                requested,
                requested_version,
            }];
            planned.push((backend, version, queries, asked));
            Some(planned.len() - 1)
        };
        listed.insert(key, plan);
        item_plan.push(plan);
    }
    report.checked = planned.len();

    let alternatives = planned
        .iter()
        .flat_map(|(_, _, queries, ..)| queries)
        .filter(|q| q.packages.len() > 1)
        .flat_map(|q| q.packages.iter().cloned())
        .unique()
        .collect_vec();
    let known = known_packages(alternatives).await?;

    let mut lookups = vec![];
    for (i, (_, _, queries, ..)) in planned.iter().enumerate() {
        for query in queries {
            let package = match query.packages.as_slice() {
                [only] => Some(only),
                many => many.iter().find(|p| known.contains(*p)),
            };
            if let Some(package) = package {
                lookups.push((i, package.clone(), query.version.clone()));
            }
        }
    }
    let results = crate::parallel::parallel(lookups, |(i, package, version)| async move {
        let vulns = query(&package, &version).await?;
        Ok((i, package, vulns))
    })
    .await?;

    let mut seen: Vec<HashSet<String>> = vec![HashSet::new(); planned.len()];
    let mut hit = vec![false; planned.len()];
    for (i, package, vulns) in results {
        let (backend, version, _, asked) = &planned[i];
        let (first, others) = asked
            .split_first()
            .expect("a planned version was asked for");
        for vuln in vulns {
            let names = std::iter::once(&vuln.id)
                .chain(&vuln.aliases)
                .cloned()
                .collect_vec();
            let fixed = vuln.fixed_versions(&package);
            if names.iter().any(|n| seen[i].contains(n)) {
                // The same advisory under another id: keep the first, but
                // take the fixed versions if only this one lists them.
                if let Some(existing) = report.findings.iter_mut().find(|f| {
                    Arc::ptr_eq(&f.ba, backend.ba())
                        && f.version == *version
                        && std::iter::once(&f.id)
                            .chain(&f.aliases)
                            .any(|n| names.contains(n))
                }) {
                    if existing.fixed.is_empty() {
                        existing.fixed = fixed;
                    }
                    if existing.severity.is_none() {
                        existing.severity = vuln.severity();
                    }
                    if existing.cvss.is_none() {
                        existing.cvss = vuln.cvss();
                    }
                }
                seen[i].extend(names);
                continue;
            }
            seen[i].extend(names);
            hit[i] = true;
            report.findings.push(Finding {
                ba: backend.ba().clone(),
                tool: display_name(backend),
                version: version.clone(),
                severity: vuln.severity(),
                cvss: vuln.cvss(),
                summary: vuln.summary(),
                url: format!("https://osv.dev/vulnerability/{}", vuln.id),
                fixed,
                aliases: vuln.aliases,
                id: vuln.id,
                source: first.source.clone(),
                requested: first.requested.clone(),
                requested_version: first.requested_version.clone(),
                also_asked_by: others.to_vec(),
            });
        }
    }
    report.affected = item_plan
        .into_iter()
        .map(|plan| plan.is_some_and(|i| hit[i]))
        .collect();
    Ok(report)
}

#[derive(Debug, Serialize)]
struct QueryRequest<'a> {
    package: &'a OsvPackage,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    page_token: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct QueryResponse {
    #[serde(default)]
    vulns: Vec<OsvVuln>,
    next_page_token: Option<String>,
}

#[derive(Debug, Serialize)]
struct BatchRequest<'a> {
    queries: Vec<QueryRequest<'a>>,
}

#[derive(Debug, Deserialize)]
struct BatchResponse {
    #[serde(default)]
    results: Vec<BatchResult>,
}

#[derive(Debug, Default, Deserialize)]
struct BatchResult {
    #[serde(default)]
    vulns: Vec<serde_json::Value>,
    next_page_token: Option<String>,
}

/// The advisories OSV has for `version` of `package`.
async fn query(package: &OsvPackage, version: &str) -> Result<Vec<OsvVuln>> {
    let mut vulns = vec![];
    let mut page_token = None;
    loop {
        let res: QueryResponse = post(
            "query",
            &QueryRequest {
                package,
                version: Some(version),
                page_token,
            },
        )
        .await
        .wrap_err_with(|| {
            format!(
                "looking up {} {} {version} on OSV.dev",
                package.ecosystem, package.name
            )
        })?;
        vulns.extend(res.vulns);
        match res.next_page_token {
            Some(token) if !token.is_empty() => page_token = Some(token),
            _ => return Ok(vulns),
        }
    }
}

/// An advisory, as a pull request that fixes it lists it.
#[derive(Debug, Clone, Deserialize)]
#[serde(from = "OsvVuln")]
pub struct Advisory {
    pub id: String,
    pub aliases: Vec<String>,
    pub summary: String,
    pub url: String,
    vuln: Arc<OsvVuln>,
}

impl From<OsvVuln> for Advisory {
    fn from(vuln: OsvVuln) -> Self {
        Self {
            url: format!("https://osv.dev/vulnerability/{}", vuln.id),
            summary: vuln.summary(),
            aliases: vuln.aliases.clone(),
            id: vuln.id.clone(),
            vuln: Arc::new(vuln),
        }
    }
}

impl Advisory {
    /// The release that ends the range of affected versions `version` of
    /// `package` is in. None when it is in none, or when the advisory names no
    /// fix for that range.
    pub fn fix_after(&self, package: &OsvPackage, version: &Release) -> Option<Release> {
        self.vuln.fix_after(package, version)
    }

    /// Whether it affects `version` of `package`, going by what the advisory
    /// itself says. OSV answers that for most ecosystems, but not for GitHub
    /// Actions.
    pub fn affects(&self, package: &OsvPackage, version: &Release) -> bool {
        self.vuln.affects(package, version)
    }

    /// Whether it affects every version of `package` from `first` to `last`.
    pub fn affects_all(&self, package: &OsvPackage, first: &Release, last: &Release) -> bool {
        self.covers(package, Some(first), last)
    }

    /// Whether it affects every version of `package` up to `last`, so that no older
    /// one is better.
    pub fn affects_all_until(&self, package: &OsvPackage, last: &Release) -> bool {
        self.covers(package, None, last)
    }

    /// Whether it affects every version from `first`, or the very first one there
    /// is, to `last`. Not when a range has a version that cannot be ordered, which
    /// may leave some out.
    fn covers(&self, package: &OsvPackage, first: Option<&Release>, last: &Release) -> bool {
        let is_affected = |version: &Release| {
            let mut ranges = self.vuln.ranges(package);
            ranges.any(|r| r.standing(&package.ecosystem, version) != Standing::Unaffected)
        };
        let events = || self.vuln.ranges(package).flat_map(|r| &r.events);
        let is_known = |event: &OsvEvent| {
            let versions = [&event.introduced, &event.fixed, &event.last_affected];
            let mut versions = versions.into_iter().flatten();
            versions.all(|at| Release::parse(&package.ecosystem, at).is_some())
        };
        let has_start = match first {
            Some(first) => is_affected(first),
            None => events().any(|e| matches!(e.introduced.as_deref(), Some("0" | "0.0.0"))),
        };
        // Being affected can only end where a range does.
        let is_inside = |end: &Release| first.is_none_or(|first| end >= first) && end <= last;
        let goes_on = |event: &OsvEvent| {
            let parse = |at: &Option<String>| Release::parse(&package.ecosystem, at.as_ref()?);
            let fixed = parse(&event.fixed);
            let last_affected = parse(&event.last_affected);
            fixed.is_none_or(|end| !is_inside(&end) || is_affected(&end))
                && last_affected.is_none_or(|end| match end.next_patch() {
                    Some(next) => !is_inside(&next) || is_affected(&next),
                    // Nothing says which version is next.
                    None => !is_inside(&end) || end == *last,
                })
        };
        events().all(is_known) && has_start && is_affected(last) && events().all(goes_on)
    }

    /// Whether it affects some version of `package`.
    pub fn is_about(&self, package: &OsvPackage) -> bool {
        self.vuln.affected(package).next().is_some()
    }

    /// Whether it affects any version of `package` from `first` to `last`.
    pub fn affects_any(&self, package: &OsvPackage, first: &Release, last: &Release) -> bool {
        let affected = || self.vuln.affected(package);
        let events = self.vuln.ranges(package).flat_map(|r| &r.events);
        let starts = events.filter_map(|event| event.introduced.as_ref());
        let mut versions = starts
            .chain(affected().flat_map(|a| &a.versions))
            .filter_map(|version| Release::parse(&package.ecosystem, version));
        self.affects(package, first)
            || versions.any(|v| *first <= v && v <= *last && self.affects(package, &v))
    }

    /// Whether `other` is about the same vulnerability, under any id.
    pub fn is_same(&self, other: &Self) -> bool {
        let names = |advisory: &Self| {
            let aliases = advisory.aliases.iter().cloned();
            aliases.chain([advisory.id.clone()]).collect::<HashSet<_>>()
        };
        !names(self).is_disjoint(&names(other))
    }
}

/// The ids of the advisories for each version of a package in `packages`, in
/// their order. Many versions take one request.
pub async fn advisory_ids(packages: &[(OsvPackage, String)]) -> Result<Vec<Vec<String>>> {
    let mut ids = vec![vec![]; packages.len()];
    let mut pending = (0..packages.len()).map(|i| (i, None)).collect_vec();
    while !pending.is_empty() {
        let mut next = vec![];
        for chunk in pending.chunks(OSV_BATCH_LIMIT) {
            let queries = chunk
                .iter()
                .map(|(i, page_token): &(usize, Option<String>)| QueryRequest {
                    package: &packages[*i].0,
                    version: Some(&packages[*i].1),
                    page_token: page_token.clone(),
                })
                .collect();
            let res: BatchResponse = post("querybatch", &BatchRequest { queries })
                .await
                .wrap_err("looking up packages on OSV.dev")?;
            ensure!(
                res.results.len() == chunk.len(),
                "OSV.dev answered {} of {} package lookups",
                res.results.len(),
                chunk.len()
            );
            for ((i, _), result) in chunk.iter().zip(res.results) {
                let found = result.vulns.iter().filter_map(|v| v["id"].as_str());
                ids[*i].extend(found.map(str::to_string));
                if let Some(token) = result.next_page_token.filter(|t| !t.is_empty()) {
                    next.push((*i, Some(token)));
                }
            }
        }
        pending = next;
    }
    Ok(ids)
}

/// The advisories with these ids.
pub async fn advisories(ids: Vec<String>) -> Result<Vec<Advisory>> {
    crate::parallel::parallel(ids, |id| async move {
        let mut url = Url::parse(OSV_API)?;
        url.path_segments_mut()
            .expect("an https URL has a path")
            .extend(["vulns", &id]);
        let advisory = crate::http::HTTP.json(url).await;
        advisory.wrap_err_with(|| format!("reading {id} on OSV.dev"))
    })
    .await
}

/// Every advisory OSV has for `ecosystem`. That names no package to OSV, so it
/// also works for ones that may be private. Only for a small ecosystem.
pub async fn ecosystem_advisories(ecosystem: &str) -> Result<Vec<Advisory>> {
    let mut url = Url::parse(OSV_EXPORT)?;
    url.path_segments_mut()
        .expect("an https URL has a path")
        .extend([ecosystem, "all.zip"]);
    let read = async {
        let bytes = crate::http::HTTP.get_bytes(url).await?;
        read_export(bytes.as_ref())
    };
    read.await
        .wrap_err_with(|| format!("reading the {ecosystem} advisories of OSV.dev"))
}

/// The advisories in an archive of an ecosystem, without the withdrawn ones,
/// which OSV's API leaves out itself.
fn read_export(bytes: &[u8]) -> Result<Vec<Advisory>> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))?;
    let mut advisories = vec![];
    for i in 0..archive.len() {
        let file = archive.by_index(i)?;
        if !file.name()?.ends_with(".json") {
            continue;
        }
        let vuln: OsvVuln = serde_json::from_reader(std::io::BufReader::new(file))?;
        if vuln.withdrawn.is_none() {
            advisories.push(vuln.into());
        }
    }
    Ok(advisories)
}

/// Which of `packages` OSV has any advisory for, in any version.
pub async fn known_packages(packages: Vec<OsvPackage>) -> Result<HashSet<OsvPackage>> {
    let mut known = HashSet::new();
    let mut pending = packages.iter().map(|p| (p, None)).collect_vec();
    while !pending.is_empty() {
        let mut next = vec![];
        for chunk in pending.chunks(OSV_BATCH_LIMIT) {
            let res: BatchResponse = post(
                "querybatch",
                &BatchRequest {
                    queries: chunk
                        .iter()
                        .map(|(package, page_token)| QueryRequest {
                            package,
                            version: None,
                            page_token: page_token.clone(),
                        })
                        .collect(),
                },
            )
            .await
            .wrap_err("looking up packages on OSV.dev")?;
            ensure!(
                res.results.len() == chunk.len(),
                "OSV.dev answered {} of {} package lookups",
                res.results.len(),
                chunk.len()
            );
            for ((package, _), result) in chunk.iter().zip(res.results) {
                if !result.vulns.is_empty() {
                    known.insert((*package).clone());
                } else if let Some(token) = result.next_page_token.filter(|t| !t.is_empty()) {
                    // OSV stopped before finding any: ask again from there.
                    next.push((*package, Some(token)));
                }
            }
        }
        pending = next;
    }
    Ok(known)
}

async fn post<T: DeserializeOwned, B: Serialize>(path: &str, body: &B) -> Result<T> {
    let mut url = Url::parse(&format!("{OSV_API}/{path}"))?;
    crate::http::apply_url_replacements(&mut url);
    let client = crate::http::HTTP.reqwest()?;
    crate::http::retry_async("POST", &url, || async {
        Ok(client
            .post(url.clone())
            .json(body)
            .send()
            .await?
            .error_for_status()?
            .json::<T>()
            .await?)
    })
    .await
}

/// The parts of an OSV record mise reads.
/// <https://ossf.github.io/osv-schema/>
#[derive(Debug, Default, Deserialize)]
struct OsvVuln {
    id: String,
    #[serde(default)]
    aliases: Vec<String>,
    summary: Option<String>,
    details: Option<String>,
    #[serde(default)]
    severity: Vec<OsvSeverity>,
    #[serde(default)]
    affected: Vec<OsvAffected>,
    database_specific: Option<OsvDatabaseSpecific>,
    withdrawn: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OsvSeverity {
    r#type: String,
    score: String,
}

#[derive(Debug, Deserialize)]
struct OsvAffected {
    package: Option<OsvPackage>,
    #[serde(default)]
    ranges: Vec<OsvRange>,
    #[serde(default)]
    versions: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct OsvRange {
    r#type: String,
    #[serde(default)]
    events: Vec<OsvEvent>,
}

#[derive(Debug, Deserialize)]
struct OsvEvent {
    introduced: Option<String>,
    fixed: Option<String>,
    last_affected: Option<String>,
}

/// What a range says about a version.
#[derive(Debug, PartialEq, Eq)]
enum Standing {
    Unaffected,
    /// With the release that ends the range, if it names one.
    Affected(Option<Release>),
}

impl OsvRange {
    /// Where `version` stands in a range of `ecosystem`. A range with a version
    /// that the ecosystem cannot order rules nothing out, and names no fix.
    fn standing(&self, ecosystem: &str, version: &Release) -> Standing {
        #[derive(PartialEq, Eq, PartialOrd, Ord)]
        enum Event {
            Introduced,
            Fixed,
            LastAffected,
        }
        let mut events = vec![];
        for event in &self.events {
            for (at, event) in [
                (&event.introduced, Event::Introduced),
                (&event.fixed, Event::Fixed),
                (&event.last_affected, Event::LastAffected),
            ] {
                let Some(at) = at else { continue };
                // Every version comes after this one, also a prerelease of it.
                let is_start = matches!(at.as_str(), "0" | "0.0.0");
                let Some(at) = Release::parse(ecosystem, at) else {
                    return Standing::Affected(None);
                };
                events.push((at, event, is_start));
            }
        }
        events.sort();
        let mut affected = false;
        for (at, event, is_start) in events {
            match event {
                Event::Introduced if at <= *version || is_start => affected = true,
                Event::Fixed if at <= *version => affected = false,
                Event::LastAffected if at < *version => affected = false,
                Event::Fixed if affected => return Standing::Affected(Some(at)),
                _ => break,
            }
        }
        match affected {
            true => Standing::Affected(None),
            false => Standing::Unaffected,
        }
    }
}

#[derive(Debug, Deserialize)]
struct OsvDatabaseSpecific {
    /// Each database decides what goes here, so it need not be a string.
    severity: Option<serde_json::Value>,
}

impl OsvVuln {
    fn summary(&self) -> String {
        self.summary
            .as_deref()
            .or(self.details.as_deref())
            .and_then(|s| s.lines().map(str::trim).find(|l| !l.is_empty()))
            .unwrap_or_default()
            .to_string()
    }

    /// The rating the advisory database gives, or else the one its CVSS
    /// vector scores.
    fn severity(&self) -> Option<Severity> {
        let rated = self
            .database_specific
            .as_ref()
            .and_then(|d| d.severity.as_ref()?.as_str())
            .and_then(|s| match s.to_ascii_uppercase().as_str() {
                "LOW" => Some(Severity::Low),
                "MODERATE" | "MEDIUM" => Some(Severity::Medium),
                "HIGH" => Some(Severity::High),
                "CRITICAL" => Some(Severity::Critical),
                _ => None,
            });
        rated.or_else(|| self.cvss()?.severity)
    }

    /// The newest CVSS vector the advisory gives that mise can score.
    fn cvss(&self) -> Option<Cvss> {
        ["CVSS_V4", "CVSS_V3", "CVSS_V2"].iter().find_map(|kind| {
            self.severity
                .iter()
                .filter(|s| s.r#type == *kind)
                .find_map(|s| Cvss::new(&s.score))
        })
    }

    /// The fixed versions the advisory lists for `package`. Fixes in a
    /// `GIT` range are commits, not versions, so those are left out.
    fn fixed_versions(&self, package: &OsvPackage) -> Vec<String> {
        self.ranges(package)
            .flat_map(|r| &r.events)
            .filter_map(|e| e.fixed.clone())
            .unique()
            .collect()
    }

    /// What it says about each group of versions of `package`.
    fn affected(&self, package: &OsvPackage) -> impl Iterator<Item = &OsvAffected> {
        self.affected
            .iter()
            .filter(|a| a.package.as_ref().is_some_and(|p| same_package(p, package)))
    }

    /// The ranges of versions of `package` it affects.
    fn ranges(&self, package: &OsvPackage) -> impl Iterator<Item = &OsvRange> {
        self.affected(package)
            .flat_map(|a| &a.ranges)
            .filter(|r| r.r#type != "GIT")
    }

    fn fix_after(&self, package: &OsvPackage, version: &Release) -> Option<Release> {
        let ranges = self.ranges(package);
        let fixes = ranges.filter_map(|r| match r.standing(&package.ecosystem, version) {
            Standing::Affected(fix) => fix,
            Standing::Unaffected => None,
        });
        fixes.max()
    }

    fn affects(&self, package: &OsvPackage, version: &Release) -> bool {
        let mut listed = self.affected(package).flat_map(|a| &a.versions);
        let is_listed =
            listed.any(|v| Release::parse(&package.ecosystem, v).is_some_and(|v| v == *version));
        let is_affected =
            |r: &OsvRange| r.standing(&package.ecosystem, version) != Standing::Unaffected;
        is_listed || self.ranges(package).any(is_affected)
    }
}

/// Whether two names are the same package, by the registry's own rules.
fn same_package(a: &OsvPackage, b: &OsvPackage) -> bool {
    a.ecosystem == b.ecosystem
        && match a.ecosystem.as_str() {
            "PyPI" => normalize_pypi_name(&a.name) == normalize_pypi_name(&b.name),
            // crates.io treats `-` and `_` as the same character.
            "crates.io" => a
                .name
                .replace('_', "-")
                .eq_ignore_ascii_case(&b.name.replace('_', "-")),
            _ => a.name.eq_ignore_ascii_case(&b.name),
        }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use serde_json::json;

    #[test]
    fn an_advisory_can_affect_part_of_what_a_tag_stands_for() {
        let package = OsvPackage::new("GitHub Actions", "a/b");
        let affects = |events: serde_json::Value| {
            let affected = json!({
                "package": { "ecosystem": "GitHub Actions", "name": "a/b" },
                "ranges": [{ "type": "ECOSYSTEM", "events": events }],
            });
            let vuln = json!({ "id": "GHSA-1", "affected": [affected] });
            let advisory = Advisory::from(serde_json::from_value::<OsvVuln>(vuln).unwrap());
            let release = |v| Release::parse("GitHub Actions", v).unwrap();
            let (first, last) = (release("1.0.0"), release("1.9999.0"));
            (
                advisory.affects_all(&package, &first, &last),
                advisory.affects_any(&package, &first, &last),
            )
        };
        assert_eq!(affects(json!([{"introduced": "0"}])), (true, true));
        assert_eq!(
            affects(json!([{"introduced": "0"}, {"fixed": "2.0.0"}])),
            (true, true)
        );
        assert_eq!(
            affects(json!([{"introduced": "0"}, {"fixed": "1.0.0"}])),
            (false, false)
        );
        assert_eq!(
            affects(json!([{"introduced": "1.2.0"}, {"fixed": "1.3.0"}])),
            (false, true)
        );
        // Both ends are affected, but not what is between them.
        let gap = json!([
            {"introduced": "0"}, {"fixed": "1.1.0"}, {"introduced": "1.2.0"}, {"fixed": "2.0.0"}
        ]);
        assert_eq!(affects(gap), (false, true));
        let gap = json!([
            {"introduced": "0"}, {"last_affected": "1.1.0"}, {"introduced": "1.2.0"}
        ]);
        assert_eq!(affects(gap), (false, true));
    }

    #[test]
    fn no_older_version_is_better_when_all_are_affected() {
        let package = OsvPackage::new("PyPI", "a");
        let is_kept = |events: serde_json::Value| {
            let affected = json!({
                "package": { "ecosystem": "PyPI", "name": "a" },
                "ranges": [{ "type": "ECOSYSTEM", "events": events }],
            });
            let vuln = json!({ "id": "GHSA-1", "affected": [affected] });
            let advisory = Advisory::from(serde_json::from_value::<OsvVuln>(vuln).unwrap());
            advisory.affects_all_until(&package, &Release::parse("PyPI", "1.0.2").unwrap())
        };
        assert!(is_kept(json!([{"introduced": "0"}])));
        assert!(is_kept(json!([{"introduced": "0"}, {"fixed": "1.0.3"}])));
        // 1.0.0 does not have it, so the version may move back there.
        assert!(!is_kept(json!([{"introduced": "1.0.1"}])));
        assert!(!is_kept(json!([
            {"introduced": "0"}, {"fixed": "1.0.0"}, {"introduced": "1.0.1"}
        ])));
        assert!(!is_kept(json!([
            {"introduced": "0"}, {"last_affected": "1.0.0"}, {"introduced": "1.0.1"}
        ])));
        assert!(is_kept(
            json!([{"introduced": "0"}, {"last_affected": "1.0.2"}])
        ));
        assert!(!is_kept(json!([{"introduced": "x"}])));
        assert!(!is_kept(json!([{"introduced": "0"}, {"fixed": "???"}])));
    }

    #[test]
    fn a_fix_ends_the_range_the_version_is_in() {
        let package = OsvPackage::new("npm", "a");
        let vuln: OsvVuln = serde_json::from_value(serde_json::json!({
            "id": "X",
            "affected": [{
                "package": { "ecosystem": "npm", "name": "a" },
                "ranges": [
                    { "type": "GIT", "events": [{ "introduced": "0" }, { "fixed": "abc" }] },
                    { "type": "SEMVER", "events": [
                        { "introduced": "0" }, { "fixed": "1.2.4" },
                        { "introduced": "2.0.0" }, { "fixed": "2.0.1" },
                        { "introduced": "3.0.0" }, { "last_affected": "3.1.0" },
                        { "introduced": "4.0.0" },
                    ] },
                ],
            }],
        }))
        .unwrap();
        let fix = |version: &str| {
            let fix = vuln.fix_after(&package, &Release::parse("npm", version).unwrap());
            fix.map(|fix| fix.to_string())
        };
        assert_eq!(fix("1.2.3").as_deref(), Some("1.2.4"));
        assert_eq!(fix("2.0.0").as_deref(), Some("2.0.1"));
        // In no range, or in one without a fix.
        for version in [
            "1.2.4", "1.9.0", "2.0.1", "3.0.5", "3.1.0", "3.2.0", "4.5.0",
        ] {
            assert_eq!(fix(version), None, "{version}");
        }
    }

    #[test]
    fn ranges_follow_the_order_of_their_ecosystem() {
        let vuln = |ecosystem: &str, versions: &[&str], events: serde_json::Value| -> OsvVuln {
            serde_json::from_value(serde_json::json!({
                "id": "X",
                "affected": [{
                    "package": { "ecosystem": ecosystem, "name": "a" },
                    "versions": versions,
                    "ranges": [{ "type": "ECOSYSTEM", "events": events }],
                }],
            }))
            .unwrap()
        };
        let check = |ecosystem: &str, events: &[(&str, &str)], version: &str| {
            let events = events.iter().map(|(k, v)| serde_json::json!({ *k: v }));
            let vuln = vuln(ecosystem, &[], events.collect());
            let package = OsvPackage::new(ecosystem, "a");
            let version = Release::parse(ecosystem, version).unwrap();
            let fix = vuln.fix_after(&package, &version).map(|f| f.to_string());
            (vuln.affects(&package, &version), fix)
        };
        let until = |to| [("introduced", "0"), ("fixed", to)];
        let fixed = |to: &str| (true, Some(to.to_string()));
        assert_eq!(check("PyPI", &until("3.1.5"), "3.1.4"), fixed("3.1.5"));
        assert_eq!(check("PyPI", &until("2.0"), "2.0rc1"), fixed("2.0"));
        assert_eq!(check("PyPI", &until("2.0"), "2.0.0"), (false, None));
        assert_eq!(check("PyPI", &until("2.0"), "2.0.post1"), (false, None));
        assert_eq!(
            check("RubyGems", &until("3.0.9.1"), "3.0.9"),
            fixed("3.0.9.1")
        );
        assert_eq!(
            check("RubyGems", &until("3.0.9.1"), "3.0.10"),
            (false, None)
        );
        assert_eq!(
            check("GitHub Actions", &until("41"), "v40.2.1"),
            fixed("41.0.0")
        );
        assert_eq!(
            check("GitHub Actions", &until("41"), "v41.0.0"),
            (false, None)
        );
        let last = [("introduced", "0"), ("last_affected", "3.0.0")];
        assert_eq!(check("GitHub Actions", &last, "3.0.0"), (true, None));
        assert_eq!(check("GitHub Actions", &last, "3.0.1"), (false, None));
        // What cannot be ordered is not taken for unaffected.
        assert_eq!(check("PyPI", &until("???"), "1.0"), (true, None));
        // Some advisories only list the versions.
        let package = OsvPackage::new("GitHub Actions", "a");
        let vuln = vuln("GitHub Actions", &["1"], serde_json::json!([]));
        let affects = |v| vuln.affects(&package, &Release::parse("GitHub Actions", v).unwrap());
        assert!(affects("1.0.0"));
        assert!(!affects("1.0.1"));
    }

    #[test]
    fn an_export_leaves_out_withdrawn_advisories() {
        use std::io::Write;
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(vec![]));
        for (name, contents) in [
            ("A.json", r#"{"id": "A"}"#),
            (
                "B.json",
                r#"{"id": "B", "withdrawn": "2026-01-01T00:00:00Z"}"#,
            ),
            ("README", "no advisory"),
        ] {
            zip.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(contents.as_bytes()).unwrap();
        }
        let bytes = zip.finish().unwrap().into_inner();
        let ids = read_export(&bytes).unwrap().into_iter().map(|a| a.id);
        assert_eq!(ids.collect_vec(), ["A"]);
        assert!(read_export(b"not a zip").is_err());
    }

    fn names(queries: &[AdvisoryQuery]) -> Vec<Vec<(String, String)>> {
        queries
            .iter()
            .map(|q| {
                q.packages
                    .iter()
                    .map(|p| (p.ecosystem.clone(), p.name.clone()))
                    .collect()
            })
            .collect()
    }

    fn pkg(ecosystem: &str, name: &str) -> (String, String) {
        (ecosystem.to_string(), name.to_string())
    }

    #[test]
    fn package_registry_tools_use_their_package_name() {
        assert_eq!(
            names(&queries_for(&BackendType::Npm, "@scope/pkg", "1.0.0")),
            vec![vec![pkg("npm", "@scope/pkg")]]
        );
        assert_eq!(
            names(&queries_for(
                &BackendType::Pipx,
                "Black_Formatter[d]",
                "1.0.0"
            )),
            vec![vec![pkg("PyPI", "black-formatter")]]
        );
        assert_eq!(
            names(&queries_for(&BackendType::Cargo, "ripgrep", "14.0.0")),
            vec![vec![pkg("crates.io", "ripgrep")]]
        );
        assert_eq!(
            names(&queries_for(&BackendType::Gem, "rails", "7.0.0")),
            vec![vec![pkg("RubyGems", "rails")]]
        );
        assert_eq!(
            names(&queries_for(
                &BackendType::Dotnet,
                "GitVersion.Tool",
                "5.0.0"
            )),
            vec![vec![pkg("NuGet", "GitVersion.Tool")]]
        );
    }

    #[test]
    fn pipx_git_sources_use_the_repository() {
        for name in [
            "git+https://github.com/PSF/black.git@main",
            "psf/black",
            "https://github.com/psf/black",
        ] {
            assert_eq!(
                names(&queries_for(&BackendType::Pipx, name, "24.1.0")),
                vec![vec![pkg("GIT", "https://github.com/psf/black")]],
                "{name}"
            );
        }
        assert!(queries_for(&BackendType::Pipx, "git+https://example.com/a/b", "1").is_empty());
    }

    #[test]
    fn go_tools_try_each_module_prefix() {
        assert_eq!(
            names(&queries_for(
                &BackendType::Go,
                "github.com/golangci/golangci-lint/v2/cmd/golangci-lint",
                "2.1.0"
            )),
            vec![vec![
                pkg(
                    "Go",
                    "github.com/golangci/golangci-lint/v2/cmd/golangci-lint"
                ),
                pkg("Go", "github.com/golangci/golangci-lint/v2/cmd"),
                pkg("Go", "github.com/golangci/golangci-lint/v2"),
                pkg("Go", "github.com/golangci/golangci-lint"),
                pkg("Go", "github.com/golangci"),
            ]]
        );
    }

    #[test]
    fn github_tools_use_the_lowercased_repository_and_go_modules() {
        let queries = queries_for(&BackendType::Github, "Cli/Cli", "2.40.0");
        assert_eq!(
            names(&queries),
            vec![
                vec![
                    pkg("Go", "github.com/Cli/Cli/v2"),
                    pkg("Go", "github.com/Cli/Cli")
                ],
                vec![pkg("GIT", "https://github.com/cli/cli")],
            ]
        );
        assert_eq!(
            names(&queries_for(
                &BackendType::Github,
                "BurntSushi/ripgrep",
                "1.0.0"
            )),
            vec![
                vec![pkg("Go", "github.com/BurntSushi/ripgrep")],
                vec![pkg("GIT", "https://github.com/burntsushi/ripgrep")],
            ]
        );
    }

    #[test]
    fn core_tools_with_advisory_sources() {
        assert_eq!(
            names(&queries_for(&BackendType::Core, "go", "1.22.0")),
            vec![vec![pkg("Go", "stdlib")]]
        );
        assert_eq!(
            names(&queries_for(&BackendType::Core, "node", "20.0.0")),
            vec![vec![pkg("GIT", "https://github.com/nodejs/node")]]
        );
        assert!(queries_for(&BackendType::Core, "python", "pypy3.10-7.3.15").is_empty());
        assert!(queries_for(&BackendType::Core, "zig", "0.13.0").is_empty());
        assert!(queries_for(&BackendType::Asdf, "node", "20.0.0").is_empty());
    }

    #[test]
    fn non_release_versions_are_not_looked_up() {
        assert!(is_release("1.2.3"));
        assert!(is_release("2024.01.15"));
        assert!(!is_release("ref:main"));
        assert!(!is_release("path:/opt/node"));
        assert!(!is_release("latest"));
        assert!(!is_release("system"));
    }

    #[test]
    fn cvss_scores() {
        let score = |v| Cvss::new(v).unwrap().score;
        assert_eq!(score("CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:H/A:H"), 9.8);
        assert_eq!(score("CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:N/I:H/A:N"), 7.5);
        assert_eq!(score("CVSS:3.1/AV:N/AC:L/PR:N/UI:R/S:C/C:L/I:L/A:N"), 6.1);
        assert_eq!(score("CVSS:3.0/AV:L/AC:H/PR:H/UI:R/S:U/C:L/I:N/A:N"), 1.8);
        assert_eq!(score("CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:C/C:H/I:H/A:H"), 10.0);
        assert_eq!(
            score("CVSS:4.0/AV:N/AC:L/AT:N/PR:N/UI:N/VC:H/VI:H/VA:H/SC:N/SI:N/SA:N"),
            9.3
        );
        assert_eq!(
            score("CVSS:4.0/AV:N/AC:L/AT:P/PR:N/UI:N/VC:N/VI:N/VA:L/SC:N/SI:N/SA:N"),
            6.3
        );
        // Threat and environmental metrics do not change the base score.
        let cvss = Cvss::new(
            "CVSS:4.0/AV:N/AC:L/AT:N/PR:N/UI:N/VC:H/VI:H/VA:H/SC:N/SI:N/SA:N/E:U/MVC:N/MVI:N/MVA:N",
        )
        .unwrap();
        assert_eq!(cvss.score, 9.3);
        assert_eq!(cvss.severity, Some(Severity::Critical));
        assert!(cvss.vector.ends_with("/MVA:N"));
        assert_eq!(Cvss::new("CVSS:4.0/AV:N/AC:L/AT:N"), None);
        assert_eq!(Cvss::new("not a vector"), None);
    }

    #[test]
    fn severity_from_a_cvss_v4_vector() {
        // An advisory converted from a CVE record that gives only CVSS v4.
        let vuln: OsvVuln = serde_json::from_value(serde_json::json!({
            "id": "CVE-2026-70405",
            "severity": [{"type": "CVSS_V4", "score": "CVSS:4.0/AV:N/AC:L/AT:P/PR:N/UI:N/VC:N/VI:N/VA:L/SC:N/SI:N/SA:N"}],
        }))
        .unwrap();
        assert_eq!(vuln.severity(), Some(Severity::Medium));
        assert_eq!(vuln.cvss().unwrap().score, 6.3);
        // With both, the v4 vector is the one reported.
        let vuln: OsvVuln = serde_json::from_value(serde_json::json!({
            "id": "CVE-z",
            "severity": [
                {"type": "CVSS_V3", "score": "CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:H/A:H"},
                {"type": "CVSS_V4", "score": "CVSS:4.0/AV:N/AC:L/AT:P/PR:N/UI:N/VC:N/VI:N/VA:L/SC:N/SI:N/SA:N"},
            ],
        }))
        .unwrap();
        assert!(vuln.cvss().unwrap().vector.starts_with("CVSS:4.0/"));
    }

    #[test]
    fn severity_from_a_cvss_v2_vector() {
        // OSV gives v2 vectors without a `CVSS:2.0/` prefix, and v2's scale
        // has no "critical": a 10.0 is "high".
        let vuln: OsvVuln = serde_json::from_value(serde_json::json!({
            "id": "CVE-v2",
            "severity": [{"type": "CVSS_V2", "score": "AV:N/AC:L/Au:N/C:C/I:C/A:C"}],
        }))
        .unwrap();
        let cvss = vuln.cvss().unwrap();
        assert_eq!(cvss.vector, "AV:N/AC:L/Au:N/C:C/I:C/A:C");
        assert_eq!(cvss.score, 10.0);
        assert_eq!(vuln.severity(), Some(Severity::High));
        assert_eq!(Cvss::new("AV:N/AC:L/Au:N/C:P/I:P/A:P").unwrap().score, 7.5);
    }

    #[test]
    fn severity_prefers_the_database_rating() {
        let vuln: OsvVuln = serde_json::from_value(serde_json::json!({
            "id": "GHSA-x",
            "severity": [{"type": "CVSS_V3", "score": "CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:H/A:H"}],
            "database_specific": {"severity": "MODERATE"},
        }))
        .unwrap();
        assert_eq!(vuln.severity(), Some(Severity::Medium));
        let vuln: OsvVuln = serde_json::from_value(serde_json::json!({
            "id": "CVE-x",
            "severity": [{"type": "CVSS_V3", "score": "CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:N/I:H/A:N"}],
        }))
        .unwrap();
        assert_eq!(vuln.severity(), Some(Severity::High));
        let vuln: OsvVuln = serde_json::from_value(serde_json::json!({
            "id": "CVE-y",
            "severity": [{"type": "CVSS_V3", "score": "CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:N/I:H/A:N"}],
            "database_specific": {"severity": 7},
        }))
        .unwrap();
        assert_eq!(vuln.severity(), Some(Severity::High));
    }

    #[test]
    fn fixed_versions_come_from_the_queried_package() {
        let vuln: OsvVuln = serde_json::from_value(serde_json::json!({
            "id": "GHSA-x",
            "details": "\nFirst line.\nSecond line.",
            "affected": [
                {
                    "package": {"ecosystem": "npm", "name": "lodash"},
                    "ranges": [{"type": "SEMVER", "events": [{"introduced": "0"}, {"fixed": "4.17.21"}]}],
                },
                {
                    "package": {"ecosystem": "npm", "name": "lodash-es"},
                    "ranges": [{"type": "SEMVER", "events": [{"introduced": "0"}, {"fixed": "4.17.22"}]}],
                },
                {
                    "package": {"ecosystem": "npm", "name": "lodash"},
                    "ranges": [{"type": "GIT", "events": [{"introduced": "0"}, {"fixed": "abc123"}]}],
                },
            ],
        }))
        .unwrap();
        assert_eq!(
            vuln.fixed_versions(&OsvPackage::new("npm", "lodash")),
            vec!["4.17.21".to_string()]
        );
        assert_eq!(vuln.summary(), "First line.");

        let vuln: OsvVuln = serde_json::from_value(serde_json::json!({
            "id": "PYSEC-x",
            "affected": [{
                "package": {"ecosystem": "PyPI", "name": "Demo_Package"},
                "ranges": [{"type": "ECOSYSTEM", "events": [{"introduced": "0"}, {"fixed": "2.0"}]}],
            }],
        }))
        .unwrap();
        assert_eq!(
            vuln.fixed_versions(&OsvPackage::new("PyPI", "demo-package")),
            vec!["2.0".to_string()]
        );
    }

    #[test]
    fn npm_sources_that_are_not_registry_packages_are_not_looked_up() {
        for name in [
            "https://user:secret@example.com/pkg.tgz",
            "git+https://github.com/a/b.git",
            "github:a/b",
        ] {
            assert!(
                queries_for(&BackendType::Npm, name, "1.0.0").is_empty(),
                "{name}"
            );
        }
    }

    #[test]
    fn packslip_subprojects_use_their_repository() {
        assert_eq!(
            names(&queries_for(
                &BackendType::Packslip,
                "oxc-project/oxc/oxlint",
                "1.0.0"
            )),
            vec![
                vec![pkg("Go", "github.com/oxc-project/oxc")],
                vec![pkg("GIT", "https://github.com/oxc-project/oxc")],
            ]
        );
    }
}
