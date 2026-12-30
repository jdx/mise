//! Resolve literal image references. Never evaluate a file's variables. A
//! registry gets no credentials but the login saved for that registry.
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use async_trait::async_trait;
use jdx_err::{ContextCompat, Result, WrapErr, bail};
use jiff::Timestamp;
use mise_oci::tags::{MANIFESTS, MAX_PAGES, Repository, Tags, next_page};
use mise_util::yaml::Value;
use regex::Regex;
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderValue};
use serde::Deserialize;
use yaml_edit::YamlNode;

use super::super::DepsUpgrade;
use super::super::planner::{Change, Plan, Planner, Takes, cutoff};
use super::kubernetes;
use super::{included, workflow};
use crate::config::Settings;
use crate::http::{HTTP, error_code, is_github_refusal};

/// The images in Dockerfiles, workflows and Compose files.
pub(in super::super) struct Docker;

#[async_trait(?Send)]
impl Planner for Docker {
    fn name(&self) -> &'static str {
        "docker"
    }

    fn title(&self) -> &'static str {
        "Update Docker images"
    }

    fn takes(&self) -> Takes {
        Takes {
            bump: true,
            release_age: true,
            exclude_path: true,
        }
    }

    fn used(&self, root: &Path) -> Result<bool> {
        used(root, Kind::of, Reference::moves)
    }

    // Mise's own group keeps tags as they are written, and one that names docker
    // pins every image to a digest.
    fn used_by_name(&self, root: &Path) -> Result<bool> {
        used(root, Kind::of, |_| true)
    }

    async fn plan(&self, root: &Path, opts: &DepsUpgrade) -> Result<Plan> {
        plan(root, opts, Kind::of).await
    }

    async fn names(&self, root: &Path, opts: &DepsUpgrade) -> Result<BTreeSet<String>> {
        names(root, opts, Kind::of)
    }
}

/// The images Kubernetes runs. A provider of its own, since the manifests of a
/// project can be ones it copied from another, whose images are not its to
/// change: only a command or a group that names it reads them.
pub(in super::super) struct Kubernetes;

#[async_trait(?Send)]
impl Planner for Kubernetes {
    fn name(&self) -> &'static str {
        "kubernetes"
    }

    fn title(&self) -> &'static str {
        "Update Kubernetes images"
    }

    fn takes(&self) -> Takes {
        Docker.takes()
    }

    fn used(&self, _root: &Path) -> Result<bool> {
        Ok(false)
    }

    fn used_by_name(&self, root: &Path) -> Result<bool> {
        used(root, Kind::of_kubernetes, |_| true)
    }

    fn only_by_name(&self) -> bool {
        true
    }

    async fn plan(&self, root: &Path, opts: &DepsUpgrade) -> Result<Plan> {
        plan(root, opts, Kind::of_kubernetes).await
    }

    async fn names(&self, root: &Path, opts: &DepsUpgrade) -> Result<BTreeSet<String>> {
        names(root, opts, Kind::of_kubernetes)
    }
}

#[derive(Deserialize)]
struct Tag {
    name: String,
    digest: Option<String>,
    tag_last_pushed: Option<Timestamp>,
}

#[derive(Deserialize)]
struct Page {
    results: Vec<Tag>,
    next: Option<String>,
}

/// A tag whose format says which others are newer versions of it.
struct Series<'a> {
    /// The codename before a date, or the `v` before a version.
    prefix: &'a str,
    parts: Vec<u64>,
    /// The variant after a version, such as `alpine3.24`, or nothing.
    suffix: &'a str,
}

// Only advance tags whose format explicitly identifies a numeric series.
// A date suffix stays with its codename, a tag that starts with v with others
// that do, and a variant with the same variant. Ubuntu LTS stays on LTS releases.
fn series(tag: &str) -> Option<Series<'_>> {
    if let Some((name, date)) = tag.rsplit_once('-')
        && !name.is_empty()
        && date.len() == 8
        && let Some(parts) = numbers(date)
    {
        return Some(Series {
            prefix: name,
            parts,
            suffix: "",
        });
    }
    let (prefix, rest) = match tag.strip_prefix('v') {
        Some(rest) => ("v", rest),
        None => ("", tag),
    };
    let (version, suffix) = match rest.split_once('-') {
        Some((version, suffix)) if is_variant(suffix) => (version, suffix),
        Some(_) => return None,
        None => (rest, ""),
    };
    Some(Series {
        prefix,
        parts: numbers(version)?,
        suffix,
    })
}

fn numbers(text: &str) -> Option<Vec<u64>> {
    text.split('.')
        .map(|part| {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            part.parse().ok()
        })
        .collect()
}

/// Whether what follows a version names a variant of the image. A number can be
/// the rest of a date, as in `2026-01-15`, and a pre-release is a version of its
/// own: `1.2.0-rc.1` does not lead to `2.0.0-rc.1`. `dev` is a variant, since
/// some publishers call the images with a shell and a package manager that, but
/// with a number, as in `dev.1`, it is a pre-release.
fn is_variant(suffix: &str) -> bool {
    let is_digit = |c: char| c.is_ascii_digit();
    let parts = suffix.split(['-', '.', '_']).collect::<Vec<_>>();
    let numbered_dev = parts.iter().enumerate().any(|(i, part)| {
        let number = match part.get(..3) {
            Some(dev) if dev.eq_ignore_ascii_case("dev") => &part[3..],
            _ => return false,
        };
        let number = match number {
            "" => parts.get(i + 1).copied().unwrap_or_default(),
            number => number,
        };
        !number.is_empty() && number.chars().all(is_digit)
    });
    suffix.starts_with(|c: char| c.is_ascii_alphabetic())
        && !numbered_dev
        && !parts.iter().any(|part| {
            let word = part.trim_end_matches(is_digit);
            matches!(
                word.to_ascii_lowercase().as_str(),
                "a" | "alpha"
                    | "b"
                    | "beta"
                    | "canary"
                    | "cr"
                    | "ea"
                    | "m"
                    | "nightly"
                    | "pre"
                    | "preview"
                    | "rc"
                    | "snapshot"
            )
        })
}

/// Whether `new` is a later version than `old`, of any variant.
fn later(name: &str, old: &Series, new: &Series) -> bool {
    let lts = |v: &[u64]| matches!(v, [year, 4] if year % 2 == 0);
    old.prefix == new.prefix
        && old.parts.len() == new.parts.len()
        && new.parts > old.parts
        && !(name.rsplit('/').next() == Some("ubuntu") && lts(&old.parts) && !lts(&new.parts))
}

fn newer(name: &str, current: &str, candidate: &str) -> bool {
    let (Some(old), Some(new)) = (series(current), series(candidate)) else {
        return false;
    };
    old.suffix == new.suffix && later(name, &old, &new)
}

/// The newest of `tags` that would be an update of `current` but for its
/// suffix. Of several, the one with the suffix most like it.
fn other_variant<'a>(
    name: &str,
    current: &str,
    tags: impl Iterator<Item = &'a str>,
) -> Option<&'a str> {
    let old = series(current).filter(|old| !old.suffix.is_empty())?;
    let alike = |suffix: &str| {
        let pairs = suffix.bytes().zip(old.suffix.bytes());
        pairs.take_while(|(a, b)| a == b).count()
    };
    tags.filter_map(|tag| Some((tag, series(tag)?)))
        .filter(|(_, new)| new.suffix != old.suffix && later(name, &old, new))
        .max_by_key(|(_, new)| (new.parts.clone(), alike(new.suffix)))
        .map(|(tag, _)| tag)
}

/// Says that `--bump` keeps `tag` because of its suffix, when one of `tags`
/// shows that there is a newer version.
fn say_other_variant<'a>(name: &str, tag: &str, tags: impl Iterator<Item = &'a str>) {
    if let Some(other) = other_variant(name, tag, tags)
        && let Some(Series { suffix, .. }) = series(tag)
    {
        info!(
            "keeping the tag of {name}:{tag}: {other} is newer, but --bump only moves to tags that end in -{suffix}"
        );
    }
}

/// Whether `tag` looks like a version, but one `--bump` finds no newer ones of.
fn unordered(tag: &str) -> bool {
    tag.strip_prefix('v')
        .unwrap_or(tag)
        .starts_with(|c: char| c.is_ascii_digit())
        && tag.contains(['.', '-', '_'])
        && series(tag).is_none()
}

fn eligible(tag: &Tag, deadline: Option<Timestamp>) -> bool {
    tag.digest.is_some()
        && deadline.is_none_or(|cutoff| tag.tag_last_pushed.is_some_and(|date| date <= cutoff))
}

/// What an image moves to.
enum Resolution {
    /// This tag, and the digest it names.
    Found(String, String),
    /// Nothing: no release is old enough, or the registry cannot be read.
    Nothing,
    /// Nothing, since the registry gave no date to check the release age with.
    Undated,
}

async fn hub(
    name: &str,
    tag: &str,
    pinned: Option<&str>,
    bump: bool,
    deadline: Option<Timestamp>,
) -> Result<Resolution> {
    let repo = name.strip_prefix("docker.io/").unwrap_or(name);
    let repo = if repo.contains('/') {
        repo.to_owned()
    } else {
        format!("library/{repo}")
    };
    let base = format!("https://hub.docker.com/v2/repositories/{repo}/tags/");
    let exact: Tag = HTTP.json(format!("{base}{tag}")).await?;
    let undated = deadline.is_some() && exact.digest.is_some() && exact.tag_last_pushed.is_none();
    // A young tag already pinned to this digest requires no change.
    let unchanged = pinned.is_some() && exact.digest.as_deref() == pinned;
    let mut best = (unchanged || eligible(&exact, deadline)).then_some(exact);
    if bump && let Some(Series { prefix, suffix, .. }) = series(tag) {
        // The part of the name that all candidates share.
        let filter = match suffix {
            "" => prefix.to_owned(),
            suffix => format!("-{suffix}"),
        };
        let mut found = false;
        for page in 1.. {
            // Follow pagination on the same host. Do not fetch a URL supplied by a tag listing.
            let response = HTTP
                .json(format!("{base}?page_size=100&page={page}&name={filter}"))
                .await;
            let response: Page = match response {
                // Without a login, Docker Hub shows the 1000 tags pushed last.
                Err(err) if page > 1 && unavailable(&err) => {
                    debug!(
                        "choosing from the first {} pages of {repo} tags: {err:#}",
                        page - 1
                    );
                    break;
                }
                response => response?,
            };
            for candidate in response.results {
                found |= newer(&repo, tag, &candidate.name);
                let previous = best.as_ref().map_or(tag, |t| t.name.as_str());
                if eligible(&candidate, deadline) && newer(&repo, previous, &candidate.name) {
                    best = Some(candidate);
                }
            }
            if response.next.is_none() {
                break;
            }
        }
        // The tags pushed last show whether other variants have moved on.
        if !found && !suffix.is_empty() {
            match HTTP.json::<Page, _>(format!("{base}?page_size=100")).await {
                Ok(page) => {
                    say_other_variant(name, tag, page.results.iter().map(|t| t.name.as_str()));
                }
                Err(err) => debug!("cannot list the other tags of {repo}: {err:#}"),
            }
        }
    }
    Ok(match best.and_then(|t| Some((t.name, t.digest?))) {
        Some((tag, digest)) => Resolution::Found(tag, digest),
        None if undated => Resolution::Undated,
        None => Resolution::Nothing,
    })
}

/// When `ghcr.io` received the image with `digest`, which only GitHub's API says.
async fn ghcr_published(repo: &str, digest: &str) -> Result<Option<Timestamp>> {
    #[derive(Deserialize)]
    struct Version {
        name: String,
        created_at: Timestamp,
    }
    let Some((owner, package)) = repo.split_once('/') else {
        return Ok(None);
    };
    let mut failed = None;
    for kind in ["users", "orgs"] {
        let url = format!(
            "https://api.github.com/{kind}/{owner}/packages/container/{}/versions?per_page=100",
            urlencoding::encode(package)
        );
        let headers = crate::github::get_headers(url.as_str(), "https://api.github.com")?;
        for page in 1.. {
            let versions = HTTP
                .json_with_headers::<Vec<Version>, _>(format!("{url}&page={page}"), &headers)
                .await;
            let versions = match versions {
                Ok(versions) => versions,
                // The owner is a user or an organization, so one of the two can
                // be a 404 that says nothing about the package.
                Err(err) => {
                    if failed
                        .as_ref()
                        .is_none_or(|err| error_code(err) == Some(404))
                    {
                        failed = Some(err);
                    }
                    break;
                }
            };
            if let Some(version) = versions.iter().find(|v| v.name == digest) {
                return Ok(Some(version.created_at));
            }
            if versions.len() < 100 {
                return Ok(None);
            }
        }
    }
    match failed {
        Some(err) if is_github_refusal(&err) => Err(err.wrap_err(
            "GitHub only shows it to a classic token with the read:packages scope, or in a workflow with `packages: read`",
        )),
        Some(err) => Err(err),
        None => Ok(None),
    }
}

/// A registry other than Docker Hub, opened for one repository.
enum Registry {
    Ghcr(HeaderMap),
    Oci(Repository),
}

impl Registry {
    async fn open(host: &str, repo: &str) -> Result<Self> {
        #[derive(Deserialize)]
        struct Token {
            token: String,
        }
        if known(host) != "ghcr.io" {
            return Ok(Self::Oci(Repository::open(host, repo).await?));
        }
        let response: Result<Token> = HTTP
            .json(format!(
                "https://ghcr.io/token?scope=repository:{repo}:pull&service=ghcr.io"
            ))
            .await;
        let response = match response {
            // A private package, which a saved login may be able to read. That
            // reads `ghcr.io` itself, so not where `url_replacements` can
            // name a mirror.
            Err(err) if unavailable(&err) && Repository::login_saved(host) => {
                if replaces_urls() {
                    return Err(err.wrap_err(
                        "the saved ghcr.io login is not used while url_replacements is set",
                    ));
                }
                return Ok(Self::Oci(Repository::open(host, repo).await?));
            }
            response => response?,
        };
        let mut headers = HeaderMap::new();
        let mut authorization = HeaderValue::from_str(&format!("Bearer {}", response.token))?;
        authorization.set_sensitive(true);
        headers.insert(AUTHORIZATION, authorization);
        headers.insert(ACCEPT, HeaderValue::from_static(MANIFESTS));
        Ok(Self::Ghcr(headers))
    }

    async fn digest(&mut self, repo: &str, tag: &str) -> Result<String> {
        match self {
            Self::Ghcr(headers) => {
                let url = format!("https://ghcr.io/v2/{repo}/manifests/{tag}");
                let response = HTTP.head_async_with_headers(url, headers).await?;
                let digest = response.headers().get("docker-content-digest");
                Ok(digest.wrap_err("missing GHCR digest")?.to_str()?.to_owned())
            }
            Self::Oci(repository) => repository.digest(tag).await,
        }
    }

    async fn tags(&mut self, repo: &str) -> Result<Tags> {
        match self {
            Self::Ghcr(headers) => {
                let mut all = Tags::default();
                let mut query = "n=1000".to_string();
                for _ in 0..MAX_PAGES {
                    let url = format!("https://ghcr.io/v2/{repo}/tags/list?{query}");
                    let (tags, links) = HTTP.json_headers_with_headers(url, headers).await?;
                    all.extend(tags);
                    match next_page(&links) {
                        Some(next) if next != query => query = next,
                        _ => return Ok(all),
                    }
                }
                bail!("ghcr.io/{repo} has more than {MAX_PAGES} pages of tags")
            }
            Self::Oci(repository) => repository.tags().await,
        }
    }
}

fn replaces_urls() -> bool {
    let settings = Settings::get();
    settings
        .url_replacements
        .as_ref()
        .is_some_and(|urls| !urls.is_empty())
}

/// `host` without the default port, where that is a registry mise treats in a
/// way of its own. Only to tell which one it is: a login can be saved under
/// the name with the port.
fn known(host: &str) -> &str {
    match host {
        "ghcr.io:443" => "ghcr.io",
        "quay.io:443" => "quay.io",
        host => host,
    }
}

/// The names of Docker Hub's registry. An image on `docker.io` is looked up
/// without them, but a Helm chart's repository can give any of the three.
fn docker_hub(host: &str) -> bool {
    matches!(
        host,
        "docker.io" | "registry-1.docker.io" | "index.docker.io"
    )
}

/// Google's registries, whose tag listings say when each image was uploaded.
fn google(host: &str) -> bool {
    let host = host.strip_suffix(":443").unwrap_or(host);
    matches!(host, "gcr.io" | "registry.k8s.io")
        || host.ends_with(".gcr.io")
        || host.ends_with(".pkg.dev")
}

/// Quay's own API's answer about a tag.
#[derive(Deserialize)]
struct QuayTags {
    tags: Vec<QuayTag>,
}

#[derive(Deserialize)]
struct QuayTag {
    start_ts: i64,
    manifest_digest: String,
}

impl QuayTags {
    /// When the tag started to name the image with `digest`.
    fn published(&self, digest: &str) -> Option<Timestamp> {
        let tag = self.tags.iter().find(|t| t.manifest_digest == digest)?;
        Timestamp::from_second(tag.start_ts).ok()
    }
}

async fn quay_published(repo: &str, tag: &str, digest: &str) -> Result<Option<Timestamp>> {
    let url = format!(
        "https://quay.io/api/v1/repository/{repo}/tag/?onlyActiveTags=true&specificTag={tag}"
    );
    Ok(HTTP.json::<QuayTags, _>(url).await?.published(digest))
}

/// When Docker Hub received the image `tag` names.
async fn hub_published(repo: &str, tag: &str, digest: &str) -> Result<Option<Timestamp>> {
    let url = format!("https://hub.docker.com/v2/repositories/{repo}/tags/{tag}");
    let tag: Tag = HTTP.json(url).await?;
    Ok(tag
        .tag_last_pushed
        .filter(|_| tag.digest.as_deref() == Some(digest)))
}

/// A repository on a registry other than Docker Hub's own API.
pub(in super::super) struct Hosted<'a> {
    host: &'a str,
    repo: &'a str,
    registry: Registry,
    tags: Tags,
}

impl<'a> Hosted<'a> {
    pub(in super::super) async fn open(host: &'a str, repo: &'a str) -> Result<Self> {
        Ok(Self {
            host,
            repo,
            registry: Registry::open(host, repo).await?,
            tags: Tags::default(),
        })
    }

    /// Reads the tags. Google's registries date images there too.
    pub(in super::super) async fn tags(&mut self) -> Result<Vec<String>> {
        self.tags = self.registry.tags(self.repo).await?;
        Ok(self.tags.names().to_vec())
    }

    async fn digest(&mut self, tag: &str) -> Result<String> {
        self.registry.digest(self.repo, tag).await
    }

    /// When the registry received the image with `digest` that `tag` names,
    /// or None, with a note why nothing moves, if it does not say or cannot
    /// be asked.
    async fn published(&self, tag: &str, digest: &str) -> Option<Timestamp> {
        let (host, repo) = (self.host, self.repo);
        let date = match known(host) {
            "ghcr.io" => ghcr_published(repo, digest).await,
            "quay.io" => quay_published(repo, tag, digest).await,
            host if docker_hub(host) => hub_published(repo, tag, digest).await,
            _ if google(host) => Ok(self.tags.uploaded(digest)),
            // Any registry could send such a date, but only known ones count.
            _ => Ok(None),
        };
        match date {
            Ok(Some(date)) => return Some(date),
            Ok(None) => info!(
                "{host} does not say when it received {repo}:{tag}, so its release age cannot be checked"
            ),
            Err(err) => warn!("cannot read the release date of {host}/{repo}:{tag}: {err:#}"),
        }
        None
    }

    /// When the registry received what `tag` names.
    pub(in super::super) async fn dated(&mut self, tag: &str) -> Result<Option<Timestamp>> {
        let digest = self.digest(tag).await?;
        Ok(self.published(tag, &digest).await)
    }
}

/// Moves `tag` on a registry other than Docker Hub: to the newest one of its
/// series with `bump`, or else to what it names now, unless that is too new or
/// the registry does not say how old it is.
async fn oci(
    host: &str,
    repo: &str,
    tag: &str,
    pinned: Option<&str>,
    bump: bool,
    deadline: Option<Timestamp>,
) -> Result<Resolution> {
    let mut registry = Hosted::open(host, repo).await?;
    let bump = bump && series(tag).is_some();
    let names = match bump || (deadline.is_some() && google(host)) {
        true => registry.tags().await?,
        false => vec![],
    };
    let mut candidates: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|name| bump && newer(repo, tag, name))
        .collect();
    candidates.sort_by_key(|name| std::cmp::Reverse(series(name).map(|new| new.parts)));
    if bump && candidates.is_empty() {
        let shown = format!("{host}/{repo}");
        say_other_variant(&shown, tag, names.iter().map(String::as_str));
    }
    candidates.push(tag);
    for name in candidates {
        let digest = match registry.digest(name).await {
            // A listed tag can be gone, or its image never finished.
            Err(err) if name != tag && unavailable(&err) => {
                debug!("passing over {host}/{repo}:{name}: {err:#}");
                continue;
            }
            digest => digest?,
        };
        // A young tag already pinned to this digest requires no change.
        let unchanged = name == tag && pinned == Some(digest.as_str());
        let Some(cutoff) = deadline.filter(|_| !unchanged) else {
            return Ok(Resolution::Found(name.to_owned(), digest));
        };
        match registry.published(name, &digest).await {
            Some(date) if date <= cutoff => {
                return Ok(Resolution::Found(name.to_owned(), digest));
            }
            Some(_) => {}
            // The listing has the dates of the others. Elsewhere a missing one
            // can mean that the lookup failed, which says nothing about them.
            None if name != tag && google(host) => {
                debug!("passing over {host}/{repo}:{name}, which has no date");
            }
            None => return Ok(Resolution::Undated),
        }
    }
    Ok(Resolution::Nothing)
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(super) struct Reference {
    pub(super) name: String,
    tag: Option<String>,
    digest: Option<String>,
}

impl Reference {
    /// Whether an update can move it without pinning it to a digest: it has one,
    /// or a numeric tag.
    fn moves(&self) -> bool {
        self.digest.is_some() || self.tag.as_deref().is_some_and(|tag| series(tag).is_some())
    }

    /// The registry and the repository on it, or None on Docker Hub.
    fn registry(&self) -> Option<(&str, &str)> {
        let (host, repo) = self.name.split_once('/')?;
        (host != "docker.io" && host.contains(['.', ':'])).then_some((host, repo))
    }

    /// The image and tag, the same for every way to write them.
    fn key(&self) -> (String, String) {
        let name = self.name.strip_prefix("docker.io/").unwrap_or(&self.name);
        let name = name.strip_prefix("library/").unwrap_or(name);
        let tag = self.tag.as_deref().unwrap_or("latest");
        (name.to_owned(), tag.to_owned())
    }

    fn matches(&self, names: &[String]) -> bool {
        names.iter().any(|s| {
            s == &self.name
                || self
                    .tag
                    .as_ref()
                    .is_some_and(|t| s == &format!("{}:{t}", self.name))
        })
    }

    async fn resolve(&self, bump: bool, cutoff: Option<Timestamp>) -> Result<Resolution> {
        let tag = self.tag.as_deref().unwrap_or("latest");
        if let Some((host, repo)) = self.registry() {
            oci(host, repo, tag, self.digest.as_deref(), bump, cutoff).await
        } else {
            hub(&self.name, tag, self.digest.as_deref(), bump, cutoff).await
        }
    }
}

/// `image`, a reference to `name`, as a description shows it next to the name:
/// its tag, and the start of its digest.
fn shown(name: &str, image: &str) -> String {
    let rest = image.strip_prefix(name).unwrap_or(image);
    let (tag, digest) = match rest.split_once("@sha256:") {
        Some((tag, digest)) => (tag, digest.get(..7)),
        None => (rest, None),
    };
    let tag = tag.strip_prefix(':').unwrap_or("latest");
    match digest {
        Some(digest) => format!("{tag} ({digest})"),
        None => tag.to_string(),
    }
}

pub(super) struct Image<'a> {
    pub(super) text: Cow<'a, str>,
    /// Where the reference is, or only its tag when `split`.
    span: Range<usize>,
    pub(super) reference: Reference,
    split: Option<Split>,
}

/// An image whose name, tag and digest are values of their own. It gets no
/// digest it does not have: that would take a new line.
struct Split {
    digest: Option<Range<usize>>,
}

impl Image<'_> {
    /// Where it starts, to put images in the order of their file.
    pub(super) fn start(&self) -> usize {
        self.span.start
    }

    /// Writes the reference with `tag` and `digest` over this one in `text`.
    pub(super) fn replace(&self, text: &mut String, to: &str, tag: &str, digest: &str) {
        let Some(split) = &self.split else {
            return text.replace_range(self.span.clone(), to);
        };
        let mut edits = vec![(self.span.clone(), tag.to_string())];
        match &split.digest {
            Some(span) => edits.push((span.clone(), digest.to_string())),
            // The tag can carry the digest too.
            None if self.reference.digest.is_some() => edits[0].1 = format!("{tag}@{digest}"),
            None => {}
        }
        edits.sort_by_key(|(span, _)| std::cmp::Reverse(span.start));
        for (span, value) in edits {
            text.replace_range(span, &value);
        }
    }
}

/// An image a Kustomize `images` entry sets: its `name`, or the `newName` it
/// gives that, with the `newTag` and `digest` at these places in `text`.
pub(super) fn split_image<'a>(
    text: &str,
    name: &str,
    tag: Range<usize>,
    digest: Option<Range<usize>>,
) -> Option<Image<'a>> {
    let mut full = format!("{name}:{}", &text[tag.clone()]);
    if let Some(digest) = &digest {
        full = format!("{full}@{}", &text[digest.clone()]);
    }
    let reference = image(&full, 0)?.reference;
    Some(Image {
        text: full.into(),
        span: tag,
        reference,
        split: Some(Split { digest }),
    })
}

fn image(raw: &str, start: usize) -> Option<Image<'_>> {
    static IMAGE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"^(?P<name>(?:[a-z0-9][a-z0-9.-]*:[0-9]+/)?[a-z0-9][a-z0-9._-]*(?:/[a-z0-9][a-z0-9._-]*)*)(?::(?P<tag>[A-Za-z0-9_][A-Za-z0-9_.-]*))?(?:@(?P<digest>sha256:[0-9a-f]{64}))?$"
    ).unwrap()
    });
    let caps = IMAGE.captures(raw)?;
    let name = &caps["name"];
    // Podman's name for the images on this machine, not a registry.
    if name.starts_with("localhost/") {
        return None;
    }
    Some(Image {
        text: raw.into(),
        span: start..start + raw.len(),
        split: None,
        reference: Reference {
            name: name.into(),
            tag: caps.name("tag").map(|m| m.as_str().to_owned()),
            digest: caps.name("digest").map(|m| m.as_str().to_owned()),
        },
    })
}

/// The image a YAML scalar names, with where it is in `text`.
// Read only the image scalar's original bytes. Parsing the YAML gives flow
// mappings and block mappings the same treatment without reformatting either.
pub(super) fn scalar_image<'a>(text: &'a str, node: &YamlNode) -> Option<Image<'a>> {
    let span = scalar_span(text, node)?;
    image(&text[span.clone()], span.start)
}

/// Where the value of a YAML scalar is in `text`, without its quotes.
pub(in super::super) fn scalar_span(text: &str, node: &YamlNode) -> Option<Range<usize>> {
    if !node.is_scalar() {
        return None;
    }
    let pos = node.byte_range();
    let span = pos.start as usize..pos.end as usize;
    match text.get(span.clone())?.as_bytes() {
        [b'\'', .., b'\''] | [b'"', .., b'"'] => Some(span.start + 1..span.end - 1),
        _ => Some(span),
    }
}

fn workflow_images(text: &str) -> Result<Vec<Image<'_>>> {
    let doc = text.parse::<yaml_edit::Document>()?;
    let Some(jobs) = doc.get("jobs").and_then(|j| j.as_mapping().cloned()) else {
        return Ok(Vec::new());
    };
    let mut results = Vec::new();
    let mut visit = |node: YamlNode| results.extend(scalar_image(text, &node));
    for job in jobs.values() {
        if let Some(container) = job.get("container") {
            visit(container.get("image").unwrap_or(container));
        }
        if let Some(services) = job.get("services").and_then(|s| s.as_mapping().cloned()) {
            for service in services.values() {
                if let Some(node) = service.get("image") {
                    visit(node);
                }
            }
        }
    }
    results.sort_by_key(Image::start);
    Ok(results)
}

/// The images a Compose file's services pull. One a service builds is the
/// project's own, also where another service runs it by name.
/// `built` is what the Compose files next to it build.
fn compose_images<'a>(text: &'a str, built: &Built) -> Result<Vec<Image<'a>>> {
    // Whether a service builds its image can come from an alias, a merge key or
    // another service, so that is read with those resolved. The scalars to edit
    // are then found where they are written.
    let resolved: Vec<Value> = mise_util::yaml::from_lockfile_str(text)?;
    let written = compose_services(&resolved);
    let mut pulled = BTreeSet::new();
    let mut own = built.images.clone();
    for (name, service) in &written {
        let service = Service::new(&written, service);
        if !service.local() && !built.services.contains(*name) {
            pulled.insert(*name);
        } else if let Some(name) = service.get("image").and_then(Value::as_str) {
            own.extend(image(name, 0).map(|image| image.reference.key()));
        }
    }
    let mut results = Vec::new();
    for doc in yaml_edit::YamlFile::parse(text).to_result()?.documents() {
        let anchors = yaml_edit::AnchorRegistry::from_document(&doc);
        let services = doc.get("services");
        let Some(services) = services.and_then(|node| merged(node, &anchors)) else {
            continue;
        };
        for name in &pulled {
            let service = services.get(*name).and_then(|node| merged(node, &anchors));
            let node = service.and_then(|service| service.get("image"));
            results.extend(node.and_then(|node| scalar_image(text, &node)));
        }
    }
    results.retain(|image| !own.contains(&image.reference.key()));
    results.sort_by_key(Image::start);
    // Services can share one by an anchor.
    results.dedup_by_key(|i| i.start());
    Ok(results)
}

/// The services of a Compose file by name, as each is written.
fn compose_services(resolved: &[Value]) -> Vec<(&str, &Value)> {
    resolved
        .iter()
        .filter_map(|doc| doc.get("services")?.as_mapping())
        .flatten()
        .filter_map(|(name, service)| Some((name.as_str()?, service)))
        .collect()
}

/// What the other Compose files in a directory build. Compose merges services of
/// the same name when it reads several, as it does with an override file.
#[derive(Debug, Default)]
struct Built {
    services: BTreeSet<String>,
    /// The images they name, by `Reference::key`.
    images: BTreeSet<(String, String)>,
}

impl Built {
    /// Adds what `text`, a file next to the Compose file `file`, builds.
    fn read(&mut self, file: &str, text: &str) -> Result<()> {
        let resolved: Vec<Value> = mise_util::yaml::from_lockfile_str(text)?;
        let written = compose_services(&resolved);
        for (name, service) in &written {
            let service = Service::new(&written, service);
            if !service.builds() {
                continue;
            }
            self.services.insert((*name).to_owned());
            if let Some(name) = service.get("image").and_then(Value::as_str) {
                self.images
                    .extend(image(name, 0).map(|name| name.reference.key()));
                // It does not use the image of a service it extends.
                continue;
            }
            let extends = service.chain.iter().filter_map(|s| s.get("extends"));
            self.services.extend(extends.filter_map(|extends| {
                let from = extends.get("file")?.as_str()?;
                let base = extends.get("service")?.as_str()?;
                (from.trim_start_matches("./") == file).then(|| base.to_owned())
            }));
        }
        Ok(())
    }

    /// Reads those of `compose` that are next to the Compose file at `path`.
    fn next_to(path: &Path, compose: &BTreeMap<PathBuf, String>) -> Self {
        let mut built = Self::default();
        let file = path.file_name().and_then(|file| file.to_str());
        for (other, text) in compose {
            if other != path && other.parent() == path.parent() {
                // One that is not YAML has a warning of its own.
                if let Err(err) = built.read(file.unwrap_or_default(), text) {
                    debug!("not reading what {} builds: {err:#}", other.display());
                }
            }
        }
        built
    }
}

/// The mapping `node` is or names by an alias, with what its merge keys add.
/// Its values are the nodes where they are written.
pub(super) fn merged(
    node: yaml_edit::YamlNode,
    anchors: &yaml_edit::AnchorRegistry,
) -> Option<yaml_edit::MergedMapping<'_>> {
    let node = match node.as_alias() {
        Some(alias) => anchors.resolve_alias(alias).ok()?,
        None => node,
    };
    yaml_edit::MergedMapping::new(node.as_mapping()?.clone(), anchors).ok()
}

/// A Compose service with those it extends in the same file, nearest first.
struct Service<'a> {
    chain: Vec<&'a Value>,
    /// Whether it also extends one in another file, which is not read.
    elsewhere: bool,
}

impl<'a> Service<'a> {
    fn new(services: &[(&str, &'a Value)], service: &'a Value) -> Self {
        let mut chain = vec![service];
        let mut seen = BTreeSet::new();
        let mut elsewhere = false;
        while let Some(extends) = chain.last().and_then(|service| service.get("extends")) {
            if extends.get("file").is_some() {
                elsewhere = true;
                break;
            }
            let base = extends
                .as_str()
                .or_else(|| extends.get("service")?.as_str())
                .filter(|base| seen.insert(*base));
            match services.iter().find(|(name, _)| Some(*name) == base) {
                Some((_, base)) => chain.push(base),
                None => break,
            }
        }
        Self { chain, elsewhere }
    }

    /// The nearest value of `key`. `!reset null` and `!reset []` take away what
    /// the service would inherit.
    fn get(&self, key: &str) -> Option<&'a Value> {
        let value = self.chain.iter().find_map(|service| service.get(key))?;
        let empty = value.as_sequence().is_some_and(<[Value]>::is_empty);
        (*value != Value::Null && !empty).then_some(value)
    }

    /// Whether it runs an image that is built or loaded on the machine.
    fn builds(&self) -> bool {
        let policy = self.get("pull_policy").and_then(Value::as_str);
        self.get("build").is_some() || matches!(policy, Some("build" | "never"))
    }

    /// Whether it does, or the other file could say so.
    fn local(&self) -> bool {
        self.elsewhere || self.builds()
    }
}

fn dockerfile_images(text: &str) -> Vec<Image<'_>> {
    static FROM: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"(?i)^[ \t]*(?:FROM[ \t]+(?:--platform=\S+[ \t]+)?|#[ \t]*syntax[ \t]*=[ \t]*)(\S+)(?:[ \t]+AS[ \t]+([\w.-]+))?[ \t]*(?:#.*)?$"
    ).unwrap()
    });
    static HEREDOC: LazyLock<Regex> = LazyLock::new(|| {
        // Consume quoted strings and here-strings before looking for redirection.
        Regex::new(r#""(?:\\.|[^"\\])*"|'[^']*'|\\.|<<<+|<<(-)?[ \t]*(?:"([^"]+)"|'([^']+)'|\\?([^\s;|&<>]+))"#).unwrap()
    });
    let mut stages = BTreeSet::new();
    let mut results = Vec::new();
    let mut offset = 0;
    let mut escape = '\\';
    let mut heredocs = std::collections::VecDeque::<(String, bool)>::new();
    let mut directives = true;
    let mut instruction = String::new();
    let mut offsets = Vec::new();
    for line in text.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let line = line.trim_end_matches(['\n', '\r']);
        if let Some((end, tabs)) = heredocs.front() {
            if (if *tabs {
                line.trim_start_matches('\t')
            } else {
                line
            }) == end
            {
                heredocs.pop_front();
            }
            continue;
        }
        let content = line.trim();
        if let Some(comment) = content.strip_prefix('#') {
            // Directives and ordinary comments never continue onto the
            // next line, even when their last character is the escape.
            if !directives {
                continue;
            }
            if let Some((key, value)) = comment.split_once('=')
                && key.trim().eq_ignore_ascii_case("escape")
                && value.trim() == "\x60"
            {
                escape = '\x60';
            } else if let Some(raw) = FROM.captures(line).and_then(|caps| caps.get(1))
                && let Some(found) = image(raw.as_str(), start + raw.start())
            {
                results.push(found);
            }
            continue;
        }
        directives = false;
        if content.is_empty() {
            continue;
        }
        // Parse the logical instruction, retaining physical offsets for edits.
        offsets.push((instruction.len(), start));
        if let Some(prefix) = line.trim_end().strip_suffix(escape) {
            instruction.push_str(prefix);
            continue;
        }
        instruction.push_str(line);
        if let Some(caps) = FROM.captures(&instruction) {
            let raw = caps.get(1).unwrap();
            if !raw.as_str().eq_ignore_ascii_case("scratch")
                && !stages.contains(&raw.as_str().to_ascii_lowercase())
                && let Some(&(pos, base)) =
                    offsets.iter().rev().find(|(pos, _)| *pos <= raw.start())
            {
                let begin = base + (raw.start() - pos);
                // Never write through a line continuation within the image itself.
                if let Some(value) = text.get(begin..begin + raw.len())
                    && value == raw.as_str()
                    && let Some(found) = image(value, begin)
                {
                    results.push(found);
                }
            }
            if let Some(stage) = caps.get(2) {
                stages.insert(stage.as_str().to_ascii_lowercase());
            }
        } else if instruction.split_whitespace().next().is_some_and(|s| {
            matches!(
                s.to_ascii_uppercase().as_str(),
                "RUN" | "COPY" | "ADD" | "ONBUILD"
            )
        }) {
            for m in HEREDOC.captures_iter(&instruction) {
                if let Some(marker) = m.get(2).or_else(|| m.get(3)).or_else(|| m.get(4)) {
                    heredocs.push_back((marker.as_str().to_owned(), m.get(1).is_some()));
                }
            }
        }
        instruction.clear();
        offsets.clear();
    }
    results
}

/// A kind of file that names images.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    Compose,
    Dockerfile,
    Kustomization,
    Manifest,
    Workflow,
}

impl Kind {
    fn of(path: &Path) -> Option<Self> {
        if workflow(path) {
            return Some(Self::Workflow);
        }
        let name = path.file_name()?.to_str()?;
        if name == "Dockerfile" || name.starts_with("Dockerfile.") || name.ends_with(".Dockerfile")
        {
            return Some(Self::Dockerfile);
        }
        let stem = name
            .strip_suffix(".yaml")
            .or_else(|| name.strip_suffix(".yml"))?;
        (stem == "compose" || stem.starts_with("compose.") || stem.starts_with("docker-compose"))
            .then_some(Self::Compose)
    }

    /// The files the `kubernetes` provider reads. Any YAML file can be a
    /// manifest, which its contents tell.
    fn of_kubernetes(path: &Path) -> Option<Self> {
        let name = path.file_name()?.to_str()?;
        match name {
            "kustomization.yaml" | "kustomization.yml" | "Kustomization" => {
                Some(Self::Kustomization)
            }
            _ => (name.ends_with(".yaml") || name.ends_with(".yml")).then_some(Self::Manifest),
        }
    }

    /// The images `text`, the file at `path`, names. `compose` are all the
    /// Compose files the update reads.
    fn images<'a>(
        self,
        compose: &BTreeMap<PathBuf, String>,
        path: &Path,
        text: &'a str,
    ) -> Result<Vec<Image<'a>>> {
        let images = match self {
            Self::Dockerfile => return Ok(dockerfile_images(text)),
            Self::Workflow => {
                return workflow_images(text)
                    .wrap_err_with(|| format!("reading {}", path.display()));
            }
            Self::Compose => compose_images(text, &Built::next_to(path, compose)),
            Self::Kustomization => kubernetes::kustomization_images(text),
            Self::Manifest => kubernetes::manifest_images(text),
        };
        // A template, such as a Helm chart's, is not YAML yet.
        Ok(images.unwrap_or_else(|err| {
            if self == Self::Manifest && text.contains("{{") {
                debug!("not updating images in {}: {err:#}", path.display());
            } else {
                warn_once!("not updating images in {}: {err:#}", path.display());
            }
            vec![]
        }))
    }
}

/// Which kind of file, if any, a provider reads a path as.
type KindOf = fn(&Path) -> Option<Kind>;

/// The files the update reads, and what kind each is.
fn image_files(
    root: &Path,
    exclude_path: &[PathBuf],
    kind: KindOf,
) -> Result<Vec<(PathBuf, Kind)>> {
    Ok(included(root, exclude_path)?
        .into_iter()
        .filter_map(|path| kind(&path).map(|kind| (path, kind)))
        .collect())
}

/// The text of the Compose files among `files`. All are read before any image
/// is looked up, since each can say what another one's services build.
fn compose_files(root: &Path, files: &[(PathBuf, Kind)]) -> Result<BTreeMap<PathBuf, String>> {
    let compose = files.iter().filter(|(_, kind)| *kind == Kind::Compose);
    let read =
        |(path, _): &(PathBuf, Kind)| Ok((path.clone(), std::fs::read_to_string(root.join(path))?));
    compose.map(read).collect()
}

/// The text of the file at `path`, which `compose` can already have.
fn read(root: &Path, path: &Path, compose: &BTreeMap<PathBuf, String>) -> Result<String> {
    match compose.get(path) {
        Some(text) => Ok(text.clone()),
        None => Ok(std::fs::read_to_string(root.join(path))?),
    }
}

/// Whether a file at `root` references an image that is `wanted`.
fn used(root: &Path, kind: KindOf, wanted: impl Fn(&Reference) -> bool) -> Result<bool> {
    let files = image_files(root, &[], kind)?;
    let compose = compose_files(root, &files)?;
    for (path, kind) in &files {
        let text = read(root, path, &compose)?;
        let mut references = kind.images(&compose, path, &text)?.into_iter();
        if references.any(|image| wanted(&image.reference)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The names of the images the files reference, read without resolving any.
fn names(root: &Path, opts: &DepsUpgrade, kind: KindOf) -> Result<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    let files = image_files(root, &opts.exclude_path, kind)?;
    let compose = compose_files(root, &files)?;
    for (path, kind) in &files {
        let text = read(root, path, &compose)?;
        let references = kind.images(&compose, path, &text)?;
        names.extend(references.into_iter().map(|image| image.reference.name));
    }
    Ok(names)
}

/// Whether the registry answered that there is no such image, or none it
/// shows without a login, such as one that is only built on this machine.
pub(in super::super) fn unavailable(err: &jdx_err::Report) -> bool {
    err.chain()
        .filter_map(|err| err.downcast_ref::<reqwest::Error>()?.status())
        .any(|status| matches!(status.as_u16(), 401 | 403 | 404))
}

async fn plan(root: &Path, opts: &DepsUpgrade, kind: KindOf) -> Result<Plan> {
    let mut plan = Plan::default();
    let mut cache = BTreeMap::<Reference, Resolution>::new();
    let mut kept = BTreeSet::new();
    let cutoff = cutoff(opts)?;
    let files = image_files(root, &opts.exclude_path, kind)?;
    let compose = compose_files(root, &files)?;
    for (path, kind) in &files {
        let text = read(root, path, &compose)?;
        let mut next = text.clone();
        let images = kind.images(&compose, path, &text)?;
        // A Compose file without one can still say what another builds, so the
        // plan has to notice when it changes.
        if images.is_empty() && *kind != Kind::Compose {
            continue;
        }
        for image in images.into_iter().rev() {
            let r = &image.reference;
            let keep_tag = opts.keep_tags || image.split.is_some();
            if (!opts.package.is_empty() && !r.matches(&opts.package))
                || r.matches(&opts.exclude_package)
            {
                continue;
            }
            if opts.bump
                && let Some(tag) = r.tag.as_deref().filter(|tag| unordered(tag))
                && kept.insert((r.name.clone(), tag.to_owned()))
            {
                info!(
                    "keeping the tag of {}:{tag}: --bump moves versions such as 1.27 or 1.27-alpine, and no pre-releases",
                    r.name
                );
            }
            if keep_tag && !r.moves() {
                continue;
            }
            let deadline = cutoff.filter(|_| !r.matches(&opts.age_exclude));
            let resolution = match cache.entry(r.clone()) {
                std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::btree_map::Entry::Vacant(e) => {
                    let resolution = match r.resolve(opts.bump, deadline).await {
                        // One image nobody can pull must not hold up the others,
                        // nor must a registry this machine cannot reach.
                        Err(err)
                            if unavailable(&err)
                                || r.registry()
                                    .is_some_and(|(host, _)| known(host) != "ghcr.io") =>
                        {
                            warn!("keeping {}: {err:#}", image.text);
                            Resolution::Nothing
                        }
                        resolution => {
                            resolution.wrap_err_with(|| format!("resolving {}", image.text))?
                        }
                    };
                    e.insert(resolution)
                }
            };
            let undated = matches!(resolution, Resolution::Undated);
            let (to, breaking, deferred) = if let Resolution::Found(tag, digest) = resolution {
                if !digest
                    .strip_prefix("sha256:")
                    .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
                {
                    bail!("invalid digest for {}", r.name)
                }
                let suffix = if r.tag.is_some() {
                    format!(":{tag}")
                } else {
                    String::new()
                };
                let to = match keep_tag && r.digest.is_none() {
                    true => format!("{}{suffix}", r.name),
                    false => format!("{}{suffix}@{digest}", r.name),
                };
                if to == image.text {
                    continue;
                }
                let breaking = r
                    .tag
                    .as_deref()
                    .and_then(series)
                    .zip(series(tag))
                    .is_some_and(|(old, new)| {
                        matches!(old.prefix, "" | "v") && old.parts[0] != new.parts[0]
                    });
                image.replace(&mut next, &to, tag, digest);
                (to, breaking, false)
            } else {
                (image.text.to_string(), false, true)
            };
            let shown = (shown(&r.name, &image.text), shown(&r.name, &to));
            plan.changes.push(Change {
                path: path.clone(),
                name: r.name.clone(),
                from: image.text.to_string(),
                to,
                breaking,
                deferred,
                undated,
                shown: Some(shown),
                release: None,
            });
        }
        plan.edit(root, path, text, next);
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_stages_variables_and_images_of_this_machine() {
        let input = "# syntax=docker/dockerfile:1\nFROM ${BASE} AS builder\nFROM builder\nFROM --platform=$P alpine:3.19 AS final\nFROM final\nFROM scratch\nFROM localhost/team/thing:1\nFROM registry.example.com/team/thing:1\nFROM localhost:5000/thing:1\n";
        let found = dockerfile_images(input);
        assert_eq!(
            found
                .iter()
                .map(|i| &input[i.span.clone()])
                .collect::<Vec<_>>(),
            [
                "docker/dockerfile:1",
                "alpine:3.19",
                "registry.example.com/team/thing:1",
                "localhost:5000/thing:1",
            ]
        );
    }

    #[test]
    fn descriptions_show_the_tag_and_the_start_of_the_digest() {
        let digest = "0123456789abcdef".repeat(4);
        let image = |tag: &str| format!("ghcr.io/org/app{tag}@sha256:{digest}");
        assert_eq!(shown("python", "python:3.14"), "3.14");
        assert_eq!(shown("ghcr.io/org/app", &image(":v1")), "v1 (0123456)");
        assert_eq!(shown("ghcr.io/org/app", &image("")), "latest (0123456)");
    }

    #[test]
    fn images_that_can_move_on_their_tag() {
        let moves = |text: &str| image(text, 0).unwrap().reference.moves();
        assert!(moves("python:3.12"));
        assert!(moves("debian:bookworm-20260101"));
        assert!(moves(&format!(
            "ghcr.io/org/app:v1@sha256:{}",
            "a".repeat(64)
        )));
        assert!(!moves("alpine:edge"));
        assert!(!moves("postgres"));
        assert!(moves("ghcr.io/org/app:1.2"));
        assert!(moves("registry.k8s.io/pause:v3.9"));
        assert!(!moves("quay.io/org/app:latest"));
    }

    #[test]
    fn which_registry_an_image_is_on() {
        for (text, name, registry) in [
            ("postgres:16", "postgres", None),
            ("org/app", "org/app", None),
            ("docker.io/org/app:1", "docker.io/org/app", None),
            (
                "ghcr.io/org/app:1",
                "ghcr.io/org/app",
                Some(("ghcr.io", "org/app")),
            ),
            (
                "public.ecr.aws/docker/library/alpine:3",
                "public.ecr.aws/docker/library/alpine",
                Some(("public.ecr.aws", "docker/library/alpine")),
            ),
            (
                "registry:5000/app:1",
                "registry:5000/app",
                Some(("registry:5000", "app")),
            ),
        ] {
            let reference = image(text, 0).unwrap().reference;
            assert_eq!(reference.name, name);
            assert_eq!(reference.registry(), registry, "{text}");
        }
        assert!(image("localhost/app:1", 0).is_none());
        assert!(image("https://quay.io/app:1", 0).is_none());
        assert!(image("quay.io:$PORT/app:1", 0).is_none());
        assert!(google("us-docker.pkg.dev") && google("eu.gcr.io") && google("gcr.io:443"));
        assert_eq!(
            (known("ghcr.io:443"), known("ghcr.io:8443")),
            ("ghcr.io", "ghcr.io:8443")
        );
        assert!(!google("evilgcr.io") && !google("gcr.io.example.com"));
    }

    #[test]
    fn names_of_docker_hub() {
        for host in ["docker.io", "registry-1.docker.io", "index.docker.io"] {
            assert!(docker_hub(host), "{host}");
        }
        assert!(!docker_hub("registry.example.com"));
        assert!(!docker_hub("docker.io.example.com"));
    }

    #[test]
    fn quay_dates_the_image_a_tag_names() {
        let tags: QuayTags = serde_json::from_str(
            r#"{"tags": [{"name": "v1", "start_ts": 1577836800, "manifest_digest": "sha256:a", "size": null}], "page": 1}"#,
        )
        .unwrap();
        assert_eq!(
            tags.published("sha256:a").unwrap().to_string(),
            "2020-01-01T00:00:00Z"
        );
        assert_eq!(tags.published("sha256:b"), None);
    }

    #[test]
    fn targets_workflow_jobs_and_services_only() {
        let input = "jobs:\n  checks:\n    container:\n      image: 'alpine:edge'\n    services:\n      db:\n        image: postgres:16\n    steps:\n      - with:\n          image: ignored\n      - run: |\n          container: ignored\n  build:\n    container: ghcr.io/org/app:latest\n";
        assert_eq!(
            workflow_images(input)
                .unwrap()
                .iter()
                .map(|i| &*i.text)
                .collect::<Vec<_>>(),
            ["alpine:edge", "postgres:16", "ghcr.io/org/app:latest"]
        );
    }

    #[test]
    fn compose_services_that_pull_an_image() {
        let input = "x-base: &base\n  image: base:1\nservices:\n  app:\n    build: .\n    image: app:1\n  worker: # runs what app builds\n    image: app:1\n  local:\n    image: tool:1\n    pull_policy: never\n  db:\n    image: 'postgres:16' # keep\n    environment:\n      image: ignored\n  cache: {image: \"redis:7\"}\n  anchored:\n    image: &img ghcr.io/org/app:v1\n  alias:\n    image: *img\n  variable:\n    image: ${REPO}/app:1\n  default:\n    image: \"postgres:${TAG:-16}\"\n  merged:\n    <<: *base\n  override: !reset null\nvolumes:\n  image: ignored\n";
        assert_eq!(
            compose_images(input, &Built::default())
                .unwrap()
                .iter()
                .map(|i| &input[i.span.clone()])
                .collect::<Vec<_>>(),
            ["base:1", "postgres:16", "redis:7", "ghcr.io/org/app:v1"]
        );
        assert!(
            compose_images("volumes: {}\n", &Built::default())
                .unwrap()
                .is_empty()
        );
        assert!(compose_images("", &Built::default()).unwrap().is_empty());
        assert!(compose_images("services:\n  a: {{ image }\n  - b\n", &Built::default()).is_err());
    }

    #[test]
    fn compose_services_that_build_an_image() {
        let pulled = |input: &str| {
            let images = compose_images(input, &Built::default()).unwrap();
            images
                .iter()
                .map(|i| i.text.to_string())
                .collect::<Vec<_>>()
        };
        for own in [
            // The built service names the image by an alias.
            "a: {image: &img postgres:16}\n  b: {build: ., image: *img}",
            "a: {image: docker.io/library/postgres:16}\n  b: {build: ., image: 'postgres:16'}",
            "a: {image: 'postgres'}\n  b: {build: ., image: 'postgres:latest'}",
            "a: &a {build: .}\n  b: {<<: *a, image: 'postgres:16'}",
            "a: {pull_policy: never}\n  b: {extends: a, image: 'postgres:16'}",
            "a: {build: .}\n  b: {extends: {service: a}, image: 'postgres:16'}",
            "a: {build: .}\n  b: {extends: a, pull_policy: missing, image: 'postgres:16'}",
            "b: {extends: {service: a, file: other.yaml}, image: 'postgres:16'}",
            // The built service gets the image from the one it extends.
            "a: {image: 'postgres:16'}\n  b: {extends: a}\n  c: {extends: b, build: .}",
        ] {
            assert!(pulled(&format!("services:\n  {own}\n")).is_empty(), "{own}");
        }
        for other in [
            "a: {build: !reset null, image: 'postgres:16'}",
            "a: {build: !reset [], image: 'postgres:16'}",
            "a: {pull_policy: always, image: 'postgres:16'}",
            "a: {build: .}\n  b: {extends: a, build: !reset null, image: 'postgres:16'}",
            "a: {pull_policy: never}\n  b: {extends: a, pull_policy: always, image: 'postgres:16'}",
            "a: {extends: b, image: 'postgres:16'}\n  b: {extends: a}",
        ] {
            assert_eq!(
                pulled(&format!("services:\n  {other}\n")),
                ["postgres:16"],
                "{other}"
            );
        }
    }

    #[test]
    fn compose_services_that_a_file_next_to_it_builds() {
        let built = |text| {
            let mut built = Built::default();
            built.read("compose.yaml", text).unwrap();
            built
        };
        let services = |text| built(text).services.into_iter().collect::<Vec<_>>();
        assert_eq!(
            services(
                "services:\n  app: {build: .}\n  db: {environment: {A: b}}\n  tool: {pull_policy: never}\n"
            ),
            ["app", "tool"]
        );
        assert_eq!(
            services(
                "services:\n  dev: {build: ., extends: {file: ./compose.yaml, service: app}}\n  b: {build: ., extends: {file: other.yaml, service: c}}\n  d: {extends: {file: compose.yaml, service: e}}\n"
            ),
            ["app", "b", "dev"]
        );
        assert_eq!(
            services(
                "services:\n  dev: {build: ., image: dev:1, extends: {file: compose.yaml, service: app}}\n"
            ),
            ["dev"]
        );
        let other = built("services:\n  app: {build: .}\n  tool: {build: ., image: 'tool:1'}\n");
        let input = "services:\n  app: {image: 'app:1'}\n  worker: {image: 'app:1'}\n  runs: {image: 'tool:1'}\n  db: {image: 'postgres:16'}\n";
        let images = compose_images(input, &other).unwrap();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].text, "postgres:16");
    }

    #[test]
    fn compose_images_written_outside_a_service() {
        let input = "x-image: &img postgres:16\nx-app: &app\n  image: 'redis:7.2' # shared\n  restart: always\nx-unused: {image: node:20}\nservices:\n  db: {image: *img}\n  a: {<<: *app}\n  b:\n    <<: [*app]\n    command: run\n  c: *app\n  d: {<<: *app, image: nginx:1}\n";
        let images = compose_images(input, &Built::default()).unwrap();
        let spans = images.iter().map(|i| &input[i.span.clone()]);
        assert_eq!(
            spans.collect::<Vec<_>>(),
            ["postgres:16", "redis:7.2", "nginx:1"]
        );
        for input in [
            "x-services: &svc\n  db: {image: postgres:16}\nservices: *svc\n",
            "x-services: &svc\n  db: {image: postgres:16}\nservices:\n  <<: *svc\n",
        ] {
            assert_eq!(compose_images(input, &Built::default()).unwrap().len(), 1);
        }
        // One that a service builds is left alone there too.
        let input =
            "x-app: &app {image: 'redis:7.2'}\nservices:\n  a: *app\n  b: {<<: *app, build: .}\n";
        assert!(compose_images(input, &Built::default()).unwrap().is_empty());
    }

    #[test]
    fn files_that_name_images() {
        for (path, kind) in [
            ("Dockerfile", Some(Kind::Dockerfile)),
            ("app/Dockerfile.dev", Some(Kind::Dockerfile)),
            ("dev.Dockerfile", Some(Kind::Dockerfile)),
            (".github/workflows/ci.yml", Some(Kind::Workflow)),
            ("compose.yaml", Some(Kind::Compose)),
            ("compose.override.yml", Some(Kind::Compose)),
            ("deploy/docker-compose.yml", Some(Kind::Compose)),
            ("docker-compose-dev.yaml", Some(Kind::Compose)),
            ("composer.yaml", None),
            ("compose.json", None),
            ("docker-compose.yml.j2", None),
            ("values.yaml", None),
        ] {
            assert_eq!(Kind::of(Path::new(path)), kind, "{path}");
        }
    }

    #[test]
    fn skips_heredocs_continuations_and_commented_stage_aliases() {
        let input = "FROM \x24{BASE} AS build # stage\r\nFROM build\r\nRUN <<-'EOF'\nFROM sample\n\tEOF\nCOPY <<FILE /test\nFROM example\nFILE\nRUN echo \\\n  FROM hidden\nFROM alpine:edge\n";
        assert_eq!(
            dockerfile_images(input)
                .iter()
                .map(|i| &input[i.span.clone()])
                .collect::<Vec<_>>(),
            ["alpine:edge"]
        );
    }

    #[test]
    fn escape_directive_does_not_consume_the_first_stage() {
        let text = "# syntax=docker/dockerfile:1\n# escape=\x60\n# comment \x60\nFROM ubuntu:24.04 AS alpine\nFROM alpine\nFROM \x60\n  debian:stable\n";
        assert_eq!(
            dockerfile_images(text)
                .iter()
                .map(|i| &text[i.span.clone()])
                .collect::<Vec<_>>(),
            ["docker/dockerfile:1", "ubuntu:24.04", "debian:stable"]
        );
    }

    #[test]
    fn reads_continued_stages_and_skips_quoted_operators() {
        let text = "RUN echo \"<<EOF\"\nRUN cat <<<word\nFROM ubuntu:24.04 \\\n AS alpine\nFROM alpine\nFROM \\\n debian:stable\n";
        assert_eq!(
            dockerfile_images(text)
                .iter()
                .map(|i| &text[i.span.clone()])
                .collect::<Vec<_>>(),
            ["ubuntu:24.04", "debian:stable"]
        );
    }

    #[test]
    fn workflow_flow_mappings_keep_quotes_and_skip_multiline_strings() {
        let input = "jobs:\r\n  ci:\r\n    services: {db: {image: 'postgres:16'}}\r\n    container: {image: \"alpine:edge\"}\r\n    name: |\r\n      container: ignored\r\n";
        assert_eq!(
            workflow_images(input)
                .unwrap()
                .iter()
                .map(|i| &input[i.span.clone()])
                .collect::<Vec<_>>(),
            ["postgres:16", "alpine:edge"]
        );
    }

    #[test]
    fn preserves_numeric_precision_and_release_series() {
        assert!(newer("library/alpine", "3.9", "3.10"));
        assert!(!newer("library/alpine", "3.9", "3.10.1"));
        assert!(!newer("library/ubuntu", "24.04", "25.04"));
        assert!(!newer("team/ubuntu", "24.04", "24.10"));
        assert!(newer("library/ubuntu", "24.04", "26.04"));
        assert!(newer("library/ubuntu", "noble-20260101", "noble-20260201"));
        assert!(!newer("library/ubuntu", "noble-20260101", "next-20260201"));
        assert!(!newer("library/alpine", "edge", "latest"));
        assert!(newer("pause", "v1.9.2", "v1.10.0"));
        assert!(!newer("pause", "v1.9.2", "1.10.0"));
        assert!(!newer("pause", "v1.9.2", "v1.10.0-rc.1"));
    }

    #[test]
    fn a_variant_moves_to_the_same_variant_only() {
        let app = |current, candidate| newer("team/app", current, candidate);
        assert!(app("26.10.0-alpine", "26.12.0-alpine"));
        assert!(!app("26.10.0-alpine", "26.12.0"));
        assert!(!app("26.10.0", "26.12.0-alpine"));
        assert!(!app("26.10.0-alpine", "26.12.0-alpine3.24"));
        assert!(!app("26.10.0-alpine", "26.12-alpine"));
        assert!(!app("26.10.0-alpine", "v26.12.0-alpine"));
        assert!(app("v1.9-slim-trixie", "v1.10-slim-trixie"));
        // As long as a date.
        assert!(app("3.13-bookworm", "3.14-bookworm"));
        assert!(app("3.13-dev", "3.14-dev"));
        assert!(app("3.13-dev-alpine3", "3.14-dev-alpine3"));
        assert!(!newer("library/ubuntu", "24.04-slim", "25.04-slim"));
        for (current, candidate) in [
            ("1.2.0-rc.1", "2.0.0-rc.1"),
            ("19-beta1", "20-beta1"),
            ("3.16-rc-alpine", "3.17-rc-alpine"),
            ("1.2.0-dev.1", "1.3.0-dev.1"),
            ("1.2.0-dev1", "1.3.0-dev1"),
            ("2026-01-15", "2027-01-15"),
        ] {
            assert!(!app(current, candidate), "{current}");
            assert!(unordered(current), "{current}");
        }
        for tag in ["latest", "alpine", "3.14", "3.14-slim", "noble-20260101"] {
            assert!(!unordered(tag), "{tag}");
        }
    }

    #[test]
    fn finds_a_newer_version_of_another_variant() {
        let other = |current: &str, tags: &[&'static str]| {
            other_variant("team/app", current, tags.iter().copied())
        };
        let tags = ["18-alpine3.24", "19", "19-alpine3.24", "19-trixie", "20-rc"];
        assert_eq!(other("18-alpine3.23", &tags), Some("19-alpine3.24"));
        assert_eq!(other("19-alpine3.23", &tags), None);
        assert_eq!(other("18", &tags), None);
    }
}
