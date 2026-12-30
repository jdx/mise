//! The release notes of the versions a pull request updates to, in a comment
//! mise writes on it once and edits afterwards.
//!
//! They are not in the description: GitHub can use that as the message of a
//! squash or merge commit, and other people's notes, with whatever trailers
//! and references they hold, would become part of the history. No setting
//! makes a comment part of a commit.
//!
//! The comment comes after the pull request is published, so nothing that goes
//! wrong here stops an update. [`html`] keeps the notes from doing anything but
//! being read.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use indexmap::IndexMap;
use itertools::Itertools;
use jdx_err::{Result, err};
use regex::Regex;
use serde::Deserialize;

use super::deps_upgrade::{self, PlannedChange};
use super::forge::{Forge, PullRequest};
use super::github::GithubRepo;
use super::links::Source;
use super::lock_changes::LockChange;
use super::{BODY_LIMIT, ToolChange};
use crate::backend::{go_private_modules, names_from_public_registry};
use crate::cli::deps::upgrade::advisories::{is_private_module, module_globs};

mod html;

/// Starts the comment that holds the notes.
pub(super) const MARKER: &str = "<!-- mise release notes -->";
const HEADING: &str = "### Release notes\n\nmise copied these from each project's GitHub releases. Mentions and issue references in them are disabled.\n";
/// What the comment says once the pull request updates to versions without any.
const NONE: &str =
    "mise found no release notes for the versions this pull request now updates to.\n";
/// What it says instead when some could not be looked up.
const UNREAD: &str =
    "mise could not read the release notes of the versions this pull request now updates to.\n";
/// The most packages and tools to look up for one pull request. Each takes up
/// to one request to its registry and one to GitHub.
const MAX_ITEMS: usize = 50;
/// The most tags to ask one repository for besides the releases it lists.
const MAX_TAGS: usize = 100;
/// The most releases one section shows.
const MAX_RELEASES: usize = 20;
/// How many names a section's title has.
const MAX_NAMES: usize = 5;
/// How long to wait for cargo, then for registries, and then for GitHub.
const PATIENCE: Duration = Duration::from_secs(45);

/// A tool or package and the versions it moves between.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Item {
    name: String,
    from: Vec<String>,
    to: Vec<String>,
    origin: Origin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Origin {
    /// The release of each version in `to`, by its tag.
    Releases(GithubRepo, Vec<String>),
    /// A registry that can say where the package is developed.
    Registry(Source),
    /// A registry that may not be asked: whether the package is from there
    /// could not be told, so it counts as not read.
    Untold(Source),
}

/// The packages of lockfiles, and whether others may be asked about them.
type Named = BTreeMap<(PathBuf, String), bool>;

fn named_by(change: &LockChange) -> (PathBuf, String) {
    (change.path().to_path_buf(), change.name().to_string())
}

/// Which npm packages and Go modules in `changes` the project at `root` gets
/// from the public registry or proxy. A lockfile does not always say so, and
/// the name of any other is nobody else's to know. Without those for which that
/// cannot be told.
async fn named(root: &Path, changes: &[LockChange]) -> Named {
    let changes = changes
        .iter()
        .filter(|change| matches!(change.source(), Some(Source::Npm | Source::Go)))
        .collect_vec();
    if changes.is_empty() {
        return Named::new();
    }
    let named =
        async {
            // `[env]` can choose the registry.
            let (env, removed) = deps_upgrade::group::planning_env().await?;
            let (npm, go): (Vec<_>, Vec<_>) = changes
                .into_iter()
                .partition(|change| change.source() == Some(Source::Npm));
            let mut named = Named::new();
            if !go.is_empty() {
                // Without an answer from Go, any module could be private.
                let private = go_private_modules(&env, &removed).await;
                match private.and_then(|patterns| module_globs(&patterns)) {
                    Some(globs) => named.extend(go.into_iter().map(|change| {
                        (named_by(change), !is_private_module(change.name(), &globs))
                    })),
                    None => debug!("could not tell which Go modules are public"),
                }
            }
            for (path, names) in npm.into_iter().map(named_by).into_group_map() {
                let names: BTreeSet<_> = names.into_iter().collect();
                let lockfile = root.join(&path);
                let public =
                    names_from_public_registry(&env, &removed, &lockfile, names.clone()).await?;
                named.extend(names.into_iter().map(|name| {
                    let is_public = public.contains(&name);
                    ((path.clone(), name), is_public)
                }));
            }
            Ok::<_, jdx_err::Report>(named)
        };
    match tokio::time::timeout(PATIENCE, named).await {
        Ok(Ok(named)) => named,
        Ok(Err(err)) => {
            debug!("could not tell which packages are public: {err:#}");
            Named::new()
        }
        Err(_) => {
            debug!("it took too long to tell which packages are public");
            Named::new()
        }
    }
}

/// What a pull request updates, the tools and what the project itself names
/// first. `direct` are the packages its manifests require, and `asked` what
/// [`named`] found.
fn items(
    own: Option<&GithubRepo>,
    tools: &[ToolChange],
    changes: &[PlannedChange],
    lock_changes: &[LockChange],
    direct: &BTreeSet<String>,
    asked: &Named,
) -> Vec<Item> {
    let tools = tools.iter().filter_map(|tool| {
        let releases = tool
            .release_urls
            .iter()
            .map(|url| release(url.as_deref()?, own));
        let (repos, tags): (Vec<_>, Vec<_>) =
            releases.collect::<Option<Vec<_>>>()?.into_iter().unzip();
        let repo = repos.into_iter().dedup().exactly_one().ok()?;
        Some(Item {
            name: tool.name.clone(),
            from: tool.from.clone(),
            to: tool.to.clone(),
            origin: Origin::Releases(repo, tags),
        })
    });
    // An action. A package's own release is not known until its registry says
    // where it comes from, and its lockfile names the versions.
    let actions = changes.iter().filter_map(|change| {
        let (repo, tag) = release(change.release.as_deref()?, own)?;
        let (from, to) = change.shown();
        Some(Item {
            name: change.name.clone(),
            from: vec![from.to_string()],
            to: vec![to.to_string()],
            origin: Origin::Releases(repo, vec![tag]),
        })
    });
    let named = |change: &&LockChange| {
        !direct.contains(change.name()) && !changes.iter().any(|c| c.name == change.name())
    };
    let packages = lock_changes
        .iter()
        // A package that is gone has no new version to read about.
        .filter(|change| !change.to().is_empty())
        .sorted_by_key(named)
        .filter_map(|change| {
            // Only a name and version that are safe in an address have a page.
            change.page(change.to().first()?)?;
            let source = change.source()?;
            let origin = match (source, asked.get(&named_by(change))) {
                (Source::Npm | Source::Go, Some(false)) => return None,
                (Source::Npm | Source::Go, None) => Origin::Untold(source),
                _ => Origin::Registry(source),
            };
            Some(Item {
                name: change.name().to_string(),
                from: change.from().to_vec(),
                to: change.to().to_vec(),
                origin,
            })
        });
    let mut items = vec![];
    // The same update in several files.
    for item in tools.chain(actions).chain(packages) {
        if !items.contains(&item) {
            items.push(item);
        }
    }
    items
}

/// The repository and tag of the GitHub release at `url`, on github.com or the
/// server the pull request is on.
fn release(url: &str, own: Option<&GithubRepo>) -> Option<(GithubRepo, String)> {
    let url = url::Url::parse(url).ok()?;
    let mut path = url.path_segments()?;
    let (owner, name) = (path.next()?, path.next()?);
    if path.next()? != "releases" || path.next()? != "tag" {
        return None;
    }
    let tag = urlencoding::decode(&path.join("/")).ok()?.into_owned();
    let origin = url.origin().ascii_serialization();
    let repo = GithubRepo::from_remote_url(&format!("{origin}/{owner}/{name}")).ok()?;
    let known =
        origin == "https://github.com" || own.is_some_and(|own| repo.api_url == own.api_url);
    (known && !tag.is_empty()).then_some((repo, tag))
}

/// The github.com repository `text` names, as registries have it: a web or git
/// address, with or without the path of a directory, or `github:owner/repo`.
fn repository(text: &str) -> Option<GithubRepo> {
    static GITHUB: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)^(?:git\+)?(?:(?:https?|git|ssh)://(?:[^@/]+@)?(?:www\.)?github\.com[/:]|git@github\.com:|github:)([a-z0-9-]+)/([a-z0-9._-]+)",
        )
        .unwrap()
    });
    let found = GITHUB.captures(text.trim())?;
    let (owner, name) = (&found[1], &found[2]);
    let name = name.strip_suffix(".git").unwrap_or(name);
    if matches!(
        owner.to_ascii_lowercase().as_str(),
        "sponsors" | "orgs" | "users" | "apps" | "marketplace"
    ) {
        return None;
    }
    GithubRepo::from_remote_url(&format!("https://github.com/{owner}/{name}")).ok()
}

/// Where `version` of `name` is developed, as its registry says. `cargo` is
/// what `cargo metadata` said for the locked crates.
async fn source_of(
    source: Source,
    name: &str,
    version: &str,
    cargo: Option<&BTreeMap<String, BTreeSet<String>>>,
) -> Result<Option<GithubRepo>> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Repository {
        Address(String),
        Table { url: Option<String> },
    }
    #[derive(Deserialize)]
    struct Npm {
        repository: Option<Repository>,
    }
    #[derive(Deserialize)]
    struct PyPi {
        info: PyPiInfo,
    }
    #[derive(Deserialize)]
    struct PyPiInfo {
        project_urls: Option<BTreeMap<String, Option<String>>>,
        home_page: Option<String>,
    }
    #[derive(Deserialize)]
    struct Gem {
        source_code_uri: Option<String>,
        homepage_uri: Option<String>,
    }
    let http = &crate::http::HTTP;
    Ok(match source {
        // The page of a release is known already, from the lockfile.
        Source::Packagist => None,
        Source::GitHub => repository(&format!("https://github.com/{name}")),
        // A module's path is its address; one on a domain of its own only
        // leads to its repository.
        Source::Go => repository(&format!("https://{name}")),
        // Copies locked from repositories of their own cannot be told apart.
        Source::CratesIo => cargo
            .ok_or_else(|| err!("cargo did not say"))?
            .get(name)
            .and_then(|urls| urls.iter().exactly_one().ok())
            .and_then(|url| repository(url)),
        Source::Npm => {
            let url = format!("https://registry.npmjs.org/{name}/{version}");
            let package: Npm = http.json(url).await?;
            match package.repository {
                Some(Repository::Address(url) | Repository::Table { url: Some(url) }) => {
                    repository(&url)
                }
                _ => None,
            }
        }
        Source::PyPi => {
            let url = format!("https://pypi.org/pypi/{name}/{version}/json");
            let package: PyPi = http.json(url).await?;
            let urls = package.info.project_urls.unwrap_or_default();
            // Projects name their addresses freely, and one can link to
            // another project's repository.
            let rank = |label: &str| {
                let label = label.to_ascii_lowercase();
                ["source", "repo", "code", "github", "home"]
                    .iter()
                    .position(|word| label.contains(word))
            };
            urls.iter()
                .filter_map(|(label, url)| Some((rank(label)?, url.as_deref()?)))
                .sorted()
                .map(|(_, url)| url)
                .chain(package.info.home_page.as_deref())
                .find_map(repository)
        }
        Source::RubyGems => {
            let url = format!("https://rubygems.org/api/v1/gems/{name}.json");
            let gem: Gem = http.json(url).await?;
            [gem.source_code_uri, gem.homepage_uri]
                .iter()
                .flatten()
                .find_map(|url| repository(url))
        }
    })
}

/// The tags a release of `version` of the package `name` may have. The ones
/// that name the package come first: a repository can hold several.
fn tags(source: Source, name: &str, version: &str) -> Vec<String> {
    if source == Source::Go {
        return vec![go_tag(name, version)];
    }
    let short = name.rsplit('/').next().unwrap_or(name);
    let bare = bare(version);
    let mut tags = vec![];
    for name in [name, short].into_iter().dedup() {
        for between in ["@", "-v", "-", "/v", "/", "@v", "_v", "_"] {
            tags.push(format!("{name}{between}{bare}"));
        }
    }
    tags.extend([format!("v{bare}"), bare.to_string()]);
    tags
}

/// The one tag Go reads `version` of the github.com module `name` from: the
/// module's directory in the repository, without the one a major version adds
/// to its path, comes before the version.
fn go_tag(name: &str, version: &str) -> String {
    static MAJOR: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^v(?:[2-9]|[1-9][0-9]+)$").unwrap());
    // The host, the owner and the repository come before the directory.
    let mut directory = name.split('/').skip(3).collect_vec();
    if directory.last().is_some_and(|last| MAJOR.is_match(last)) {
        directory.pop();
    }
    let version = format!("v{}", bare(version));
    directory.into_iter().chain([version.as_str()]).join("/")
}

/// A release as GitHub's GraphQL API describes it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Release {
    pub tag_name: String,
    #[serde(default)]
    pub is_draft: bool,
    #[serde(default)]
    pub is_prerelease: bool,
    /// In UTC, all in one format, so they compare as text.
    pub published_at: Option<String>,
    pub url: String,
    pub description: Option<String>,
}

impl Release {
    fn notes(&self) -> &str {
        self.description.as_deref().unwrap_or_default().trim()
    }
}

/// `version` without the `v` some write before it, and without what Go adds to
/// a major version that the module's path does not name.
fn bare(version: &str) -> &str {
    let version = version.strip_suffix("+incompatible").unwrap_or(version);
    version.strip_prefix('v').unwrap_or(version)
}

/// The tag of `from`, when `tag` is the one of `to`: both are the version after
/// the same prefix, such as `v` or `package@`.
fn old_tag(from: &str, to: &str, tag: &str) -> Option<String> {
    let prefix = tag.strip_suffix(bare(to))?;
    Some(format!("{prefix}{}", bare(from)))
}

/// The releases an update brings, the newest first: those published after the
/// old version's up to the new one's, by their dates. Nothing here reads which
/// version is newer. When the old version's release is not among `releases`,
/// or more than one version moved, only the new versions' own count.
fn brought<'a>(
    from: &[String],
    to: &[(String, Vec<String>)],
    releases: &'a [Release],
) -> Vec<&'a Release> {
    let named = |tag: &str| releases.iter().find(|release| release.tag_name == tag);
    let new = to
        .iter()
        .filter_map(|(version, tags)| Some((version, tags.iter().find_map(|tag| named(tag))?)))
        .collect_vec();
    let own = || {
        new.iter()
            .map(|(_, release)| *release)
            .unique_by(|release| &release.tag_name)
            .sorted_by(|a, b| b.published_at.cmp(&a.published_at))
            .collect_vec()
    };
    let ([from], [(to, new)], 1) = (from, new.as_slice(), to.len()) else {
        return own();
    };
    let Some(old) = old_tag(from, to, &new.tag_name).and_then(|tag| named(&tag)) else {
        return own();
    };
    // Every release of that package has the same prefix.
    let to = bare(to);
    let prefix = new.tag_name.strip_suffix(to).unwrap_or_default();
    let numbered = |version: &str| version.starts_with(|c: char| c.is_ascii_digit());
    if old.published_at >= new.published_at || !numbered(to) {
        return own();
    }
    releases
        .iter()
        .filter(|release| {
            release.tag_name.strip_prefix(prefix).is_some_and(numbered)
                && release.published_at > old.published_at
                && release.published_at <= new.published_at
                && (new.is_prerelease || !release.is_prerelease)
        })
        .sorted_by(|a, b| b.published_at.cmp(&a.published_at))
        .collect()
}

/// Notes to show under one title.
#[derive(Debug, PartialEq, Eq)]
struct Section {
    names: Vec<String>,
    /// The [`Item::id`] of each.
    ids: Vec<String>,
    from: Vec<String>,
    to: Vec<String>,
    repo: GithubRepo,
    releases: Vec<Release>,
    /// Whether there may be others in between that GitHub did not list.
    gaps: bool,
}

/// What `lookups` find within `patience`, in their order, `at_once` at a time.
/// One that is still going then is left out.
async fn within<T, F: Future<Output = T>>(
    patience: Duration,
    lookups: impl IntoIterator<Item = F>,
    at_once: usize,
) -> Vec<T> {
    let deadline = tokio::time::Instant::now() + patience;
    let lookups = lookups
        .into_iter()
        .enumerate()
        .map(|(i, lookup)| async move { (i, lookup.await) });
    let stream = futures_util::stream::iter(lookups).buffer_unordered(at_once);
    let mut stream = std::pin::pin!(stream);
    let mut found = vec![];
    while let Ok(Some(item)) = tokio::time::timeout_at(deadline, stream.next()).await {
        found.push(item);
    }
    found.sort_by_key(|(i, _)| *i);
    found.into_iter().map(|(_, item)| item).collect()
}

/// The tags to ask GitHub for by name, for the versions of `item` that are not
/// among `releases`: a repository can have more releases than it lists at once.
fn unlisted(item: &Item, tags: &[Vec<String>], releases: &[Release]) -> Vec<String> {
    let listed = |tag: &String| releases.iter().any(|release| release.tag_name == *tag);
    let mut missing = tags
        .iter()
        .filter(|tags| !tags.iter().any(listed))
        .flatten()
        .cloned()
        .collect_vec();
    // The old version's release says which ones came after it.
    if let ([from], [to], [tags]) = (item.from.as_slice(), item.to.as_slice(), tags) {
        let new = tags
            .iter()
            .filter(|tag| missing.contains(tag) || listed(tag));
        let old = new.filter_map(|tag| old_tag(from, to, tag));
        missing.extend(old.filter(|tag| !listed(tag)).collect_vec());
    }
    missing
}

/// The releases of `repo` that `items` may need, and the listed ones, which
/// come first. The second value is how many are listed.
async fn releases_for(
    repo: &GithubRepo,
    items: &[(Item, Vec<Vec<String>>)],
) -> Result<(Vec<Release>, usize)> {
    let (mut releases, more) = repo.releases().await?;
    let listed = releases.len();
    if more {
        let missing = items
            .iter()
            .flat_map(|(item, tags)| unlisted(item, tags, &releases))
            .unique()
            .take(MAX_TAGS)
            .collect_vec();
        if !missing.is_empty() {
            releases.extend(repo.tagged_releases(&missing).await?);
        }
    }
    Ok((releases, listed))
}

/// Whether a crate can be among the updates that are looked up. `items` can
/// have some that are still to be left out, which do not count.
fn needs_cargo(items: &[Item]) -> bool {
    items
        .iter()
        .filter(|item| !matches!(item.origin, Origin::Untold(_)))
        .take(MAX_ITEMS)
        .any(|item| item.origin == Origin::Registry(Source::CratesIo))
}

/// Where cargo says the project's crates are developed. It reads the updated
/// lockfile.
async fn crate_urls() -> Option<BTreeMap<String, BTreeSet<String>>> {
    let urls = deps_upgrade::group::source_urls("cargo");
    match tokio::time::timeout(PATIENCE, urls).await {
        Ok(Ok(urls)) => return urls,
        Ok(Err(err)) => debug!("could not read where the crates come from: {err:#}"),
        Err(_) => debug!("cargo took too long to say where the crates come from"),
    }
    None
}

/// Looks up the notes for `items`. What cannot be found is left out. Also the
/// [`Item::id`] of each that was looked up, whether or not it has notes.
async fn sections(
    items: Vec<Item>,
    cargo: Option<&BTreeMap<String, BTreeSet<String>>>,
) -> (Vec<Section>, BTreeSet<String>) {
    let lookups = items.into_iter().map(|item| async move {
        let (repo, tags) = match &item.origin {
            Origin::Releases(repo, tags) => {
                let tags = tags.iter().map(|tag| vec![tag.clone()]).collect();
                (Some(repo.clone()), tags)
            }
            Origin::Untold(_) => return None,
            Origin::Registry(source) => {
                let version = item.to.first().map_or("", String::as_str);
                let repo = match source_of(*source, &item.name, version, cargo).await {
                    Ok(repo) => repo,
                    Err(err) => {
                        debug!("could not read where {} comes from: {err:#}", item.name);
                        return None;
                    }
                };
                let tags = item
                    .to
                    .iter()
                    .map(|to| tags(*source, &item.name, to))
                    .collect_vec();
                (repo, tags)
            }
        };
        Some((repo, item, tags))
    });
    let mut read = BTreeSet::new();
    // Packages of one repository take one request.
    let mut repos: IndexMap<String, (GithubRepo, Vec<_>)> = IndexMap::new();
    for (repo, item, tags) in within(PATIENCE, lookups, 8).await.into_iter().flatten() {
        let Some(repo) = repo else {
            read.insert(item.id());
            continue;
        };
        let key = format!("{}/{}/{}", repo.api_url, repo.owner, repo.name).to_lowercase();
        let entry = repos.entry(key).or_insert_with(|| (repo, vec![]));
        entry.1.push((item, tags));
    }
    // Servers that refused the token, or a request past the rate limit: each
    // request after that would fail like the first.
    let refused = Mutex::new(BTreeSet::new());
    let failed = Mutex::new(vec![]);
    let (refused, failed) = (&refused, &failed);
    let lookups = repos.into_values().map(|(repo, items)| async move {
        if refused.lock().unwrap().contains(&repo.api_url) {
            return None;
        }
        let ids = items.iter().map(|(item, _)| item.id()).collect_vec();
        match releases_for(&repo, &items).await {
            Ok((releases, listed)) => Some((in_sections(&repo, items, &releases, listed), ids)),
            Err(err) => {
                let name = format!("{}/{}", repo.owner, repo.name);
                debug!("could not read the releases of {name}: {err:#}");
                if is_missing(&err) {
                    return Some((vec![], ids));
                }
                if is_refused(&err) {
                    refused.lock().unwrap().insert(repo.api_url.clone());
                }
                failed.lock().unwrap().push((repo.host.clone(), name, err));
                None
            }
        }
    });
    let mut sections = vec![];
    for (found, ids) in within(PATIENCE, lookups, 4).await.into_iter().flatten() {
        sections.extend(found);
        read.extend(ids);
    }
    let failed = failed.lock().unwrap();
    if let Some((host, name, err)) = failed.first() {
        let more = match failed.len() {
            1 => String::new(),
            count => format!(" and {} more", count - 1),
        };
        warn!("could not read release notes from {host} for {name}{more}: {err:#}");
    }
    (sections, read)
}

/// The notes in `releases` of `repo` for each of `items`. The first `listed`
/// are its latest ones, without a gap.
fn in_sections(
    repo: &GithubRepo,
    items: Vec<(Item, Vec<Vec<String>>)>,
    releases: &[Release],
    listed: usize,
) -> Vec<Section> {
    let mut sections: Vec<Section> = vec![];
    for (item, tags) in items {
        let id = item.id();
        let to = item.to.iter().cloned().zip(tags).collect_vec();
        // The old version's release was asked for by its tag, so what came
        // right after it may not be listed either.
        let gaps = match (item.from.as_slice(), to.as_slice()) {
            ([from], [(to, tags)]) => releases[listed..].iter().any(|release| {
                tags.iter()
                    .any(|tag| old_tag(from, to, tag).as_ref() == Some(&release.tag_name))
            }),
            _ => false,
        };
        let releases = brought(&item.from, &to, releases)
            .into_iter()
            .filter(|release| !release.notes().is_empty())
            .cloned()
            .collect_vec();
        if releases.is_empty() {
            continue;
        }
        // Packages released together share their notes.
        let same = sections.iter_mut().find(|section| {
            section.releases == releases && section.from == item.from && section.to == item.to
        });
        match same {
            Some(section) => {
                section.names.push(item.name);
                section.ids.push(id);
            }
            None => sections.push(Section {
                names: vec![item.name],
                ids: vec![id],
                from: item.from,
                to: item.to,
                repo: repo.clone(),
                releases,
                gaps,
            }),
        }
    }
    sections
}

/// Whether GitHub only said that it knows no such repository.
fn is_missing(err: &jdx_err::Report) -> bool {
    err.to_string()
        .contains("Could not resolve to a Repository")
}

/// Whether GitHub turned down whoever asked, and not only this request.
fn is_refused(err: &jdx_err::Report) -> bool {
    let err = err.to_string();
    ["401", "403", "429"]
        .iter()
        .any(|status| err.starts_with(&format!("GitHub answered {status}")))
        || err.to_ascii_lowercase().contains("rate limit")
}

impl Item {
    /// Names the update in the comment, whatever was found for it. Packages of
    /// two registries can have one name.
    fn id(&self) -> String {
        let source = match &self.origin {
            Origin::Releases(repo, tags) => {
                format!("{}/{}/{}@{tags:?}", repo.host, repo.owner, repo.name)
            }
            Origin::Registry(source) | Origin::Untold(source) => format!("{source:?}"),
        };
        let update = (&self.name, &self.from, &self.to, source);
        let mut id = crate::hash::hash_blake3_to_str(&format!("{update:?}"));
        id.truncate(16);
        id
    }
}

/// Before the ids of a section's updates, at the end of its line.
const IDS: &str = "<!-- mise notes: ";
const IDS_END: &str = " -->";

/// A section in the text of a comment.
struct Written<'a> {
    ids: Vec<&'a str>,
    /// The end of its title, which names the repository.
    repo: &'a str,
    notes: &'a str,
}

/// The sections in the text of a comment. No notes can add one: a section is a
/// single line, without comments in it.
fn written(body: &str) -> impl Iterator<Item = Written<'_>> {
    body.lines().filter_map(|line| {
        let line = line.trim_end().strip_prefix("<details><summary>")?;
        let (title, line) = line.split_once("</summary>")?;
        let (notes, ids) = line.rsplit_once(IDS)?;
        Some(Written {
            ids: ids.strip_suffix(IDS_END)?.split(' ').collect(),
            repo: title.rsplit_once(" (")?.1.strip_suffix(')')?,
            notes,
        })
    })
}

/// An update a comment is about.
struct Update {
    /// The [`Item::id`].
    id: String,
    name: String,
    from: Vec<String>,
    to: Vec<String>,
    /// Whether it was looked up, with or without a result.
    read: bool,
}

/// A section's line up to its notes. `repo` is HTML.
fn heading(names: &[impl AsRef<str>], from: &[String], to: &[String], repo: &str) -> String {
    let shown = names.iter().take(MAX_NAMES).map(AsRef::as_ref).join(", ");
    let more = match names.len().saturating_sub(MAX_NAMES) {
        0 => String::new(),
        more => format!(" and {more} more"),
    };
    let from = match from {
        [] => String::new(),
        from => format!("{} → ", from.join(", ")),
    };
    let title = html::plain(&format!("{shown}{more} {from}{}", to.join(", ")));
    format!("<details><summary>{title} ({repo})</summary>")
}

/// The comment for `sections`, within GitHub's limit. `updates` are the ones it
/// is about. Of those that could not be looked up, the notes in `now`, the text
/// it has, stay. `host` is the server it is posted on, and `skipped` how many
/// updates were not looked up on purpose.
fn comment_body(
    sections: &[Section],
    updates: &[Update],
    skipped: usize,
    host: &str,
    now: &str,
) -> String {
    let mut body = format!("{MARKER}\n{HEADING}\n");
    // Room for the last line.
    let mut room = BODY_LIMIT - 200 - body.len();
    // Each with the place of its first update.
    let mut lines: Vec<(usize, String)> = vec![];
    let mut unread = updates
        .iter()
        .enumerate()
        .filter(|(_, update)| !update.read)
        .collect_vec();
    let partial = !unread.is_empty();
    for old in written(now) {
        // It can also be about updates that were looked up again, or are gone.
        let (kept, rest): (Vec<_>, Vec<_>) = unread
            .into_iter()
            .partition(|(_, update)| old.ids.contains(&update.id.as_str()));
        unread = rest;
        let Some((place, first)) = kept.first() else {
            continue;
        };
        let names = kept.iter().map(|(_, update)| &update.name).collect_vec();
        let ids = kept.iter().map(|(_, update)| &update.id).join(" ");
        let line = format!(
            "{}{}{IDS}{ids}{IDS_END}",
            heading(&names, &first.from, &first.to, old.repo),
            old.notes
        );
        if line.len() + 2 <= room {
            room -= line.len() + 2;
            lines.push((*place, line));
        }
    }
    let mut left_out = 0;
    // What a short section leaves goes to the rest.
    for (i, section) in sections.iter().enumerate() {
        let share = room / (sections.len() - i);
        match section_html(section, host, share.saturating_sub(2)) {
            Some(line) => {
                room -= line.len() + 2;
                let place = updates.iter().position(|u| section.ids.contains(&u.id));
                lines.push((place.unwrap_or(usize::MAX), line));
            }
            None => left_out += 1,
        }
    }
    if lines.is_empty() && left_out == 0 {
        body.push_str(if partial { UNREAD } else { NONE });
        return body;
    }
    lines.sort_by_key(|(place, _)| *place);
    for (_, line) in &lines {
        body.push_str(line);
        body.push_str("\n\n");
    }
    if left_out + skipped > 0 {
        body.push_str(&format!(
            "{} more updates are not shown here.\n",
            left_out + skipped
        ));
    }
    body
}

/// `section` on one line of at most `limit` bytes, folded away. None if not
/// even the start of its first notes fits.
fn section_html(section: &Section, host: &str, limit: usize) -> Option<String> {
    const GAPS: &str = "<p>Some releases in between may be missing.</p>";
    let end = format!("</details>{IDS}{}{IDS_END}", section.ids.join(" "));
    let repo = html::plain(&format!("{}/{}", section.repo.owner, section.repo.name));
    let mut out = heading(&section.names, &section.from, &section.to, &repo);
    let mut shown = 0;
    for release in section.releases.iter().take(MAX_RELEASES) {
        let link = |text: &str| match html::link(&release.url, host) {
            Some(href) => format!("<a href=\"{}\">{text}</a>", html::escape(&href)),
            None => text.to_string(),
        };
        let title = format!("<h4>{}</h4>", link(&html::plain(&release.tag_name)));
        // The longest line that can follow, and the end.
        let rest = "<p></p>".len() + link("Read the rest").len() + 100 + GAPS.len() + end.len();
        let room = limit.saturating_sub(out.len() + title.len() + rest);
        let notes = html::render(release.notes(), host, room);
        if notes.text.is_empty() {
            break;
        }
        out.push_str(&title);
        out.push_str(&notes.text);
        shown += 1;
        if notes.cut {
            out.push_str(&format!("<p>{}</p>", link("Read the rest")));
            break;
        }
    }
    if shown == 0 {
        return None;
    }
    if section.releases.len() > shown {
        out.push_str(&format!(
            "<p>{} older releases are not shown.</p>",
            section.releases.len() - shown
        ));
    }
    if section.gaps {
        out.push_str(GAPS);
    }
    out.push_str(&end);
    Some(out)
}

/// What a pull request updates, whose notes are to be looked up.
pub(super) struct Updates {
    pub tools: Vec<ToolChange>,
    pub changes: Vec<PlannedChange>,
    pub lock_changes: Vec<LockChange>,
    /// The packages the project's manifests require.
    pub direct: BTreeSet<String>,
}

/// The notes a published pull request is to get, with all that takes the
/// project's updated files to find out.
pub(super) struct Pending {
    /// The commit they are for.
    head: String,
    updates: Updates,
    cargo: Option<BTreeMap<String, BTreeSet<String>>>,
}

/// Prepares the notes for the pull request at `head`. The rest waits for
/// others, or runs what the project's `[env]` does, so it can come once the
/// checkout is as it was.
pub(super) async fn prepare(own: &dyn Forge, head: String, updates: Updates) -> Pending {
    let Updates {
        tools,
        changes,
        lock_changes,
        direct,
    } = &updates;
    let items = items(
        own.github(),
        tools,
        changes,
        lock_changes,
        direct,
        &Named::new(),
    );
    let cargo = match needs_cargo(&items) {
        true => crate_urls().await,
        false => None,
    };
    Pending {
        head,
        updates,
        cargo,
    }
}

/// Comments the `pending` notes on `pull`, or edits the comment that has them.
/// `root` is the project's checkout. Only warns when it cannot: the pull
/// request is published either way.
pub(super) async fn publish(own: &dyn Forge, pull: &PullRequest, root: &Path, pending: Pending) {
    let Pending {
        head,
        updates:
            Updates {
                tools,
                changes,
                lock_changes,
                direct,
            },
        cargo,
    } = pending;
    let asked = named(root, &lock_changes).await;
    let mut items = items(
        own.github(),
        &tools,
        &changes,
        &lock_changes,
        &direct,
        &asked,
    );
    let skipped = items.len().saturating_sub(MAX_ITEMS);
    items.truncate(MAX_ITEMS);
    let mut updates = items
        .iter()
        .map(|item| Update {
            id: item.id(),
            name: item.name.clone(),
            from: item.from.clone(),
            to: item.to.clone(),
            read: false,
        })
        .collect_vec();
    let (sections, read) = sections(items, cargo.as_ref()).await;
    for update in &mut updates {
        update.read = read.contains(&update.id);
    }
    let body = |now: &str| comment_body(&sections, &updates, skipped, own.host(), now);
    // The lookup takes a while, in which another run can publish newer versions
    // and their notes.
    match own.head(pull.number).await {
        Ok(now) if now != head => {
            debug!(
                "{} changed, so its notes were left alone",
                own.label(pull.number)
            );
            return;
        }
        Ok(_) => {}
        Err(err) => {
            warn!(
                "could not check that {} is still the one the release notes are for, so they were left alone: {err:#}",
                own.label(pull.number)
            );
            return;
        }
    }
    if let Err(err) = own.put_notes(pull, body, sections.is_empty()).await {
        warn!(
            "could not comment the release notes on {}: {err:#}",
            own.label(pull.number)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(url: &str) -> GithubRepo {
        GithubRepo::from_remote_url(url).unwrap()
    }

    fn release_of(tag: &str, day: u32, notes: &str) -> Release {
        Release {
            tag_name: tag.into(),
            is_draft: false,
            is_prerelease: false,
            published_at: Some(format!("2026-01-{day:02}T00:00:00Z")),
            url: format!("https://github.com/o/r/releases/tag/{tag}"),
            description: Some(notes.into()),
        }
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    fn brought_tags(from: &[&str], to: &[(&str, &[&str])], releases: &[Release]) -> Vec<String> {
        let to = to
            .iter()
            .map(|(version, tags)| (version.to_string(), strings(tags)))
            .collect_vec();
        brought(&strings(from), &to, releases)
            .into_iter()
            .map(|release| release.tag_name.clone())
            .collect()
    }

    #[test]
    fn dates_say_which_releases_lie_between() {
        let mut releases = vec![
            release_of("v3.0.0", 9, ""),
            release_of("v2.1.0", 7, ""),
            release_of("v2.1.0-rc.1", 6, ""),
            release_of("tool-v9.0.0", 5, ""),
            release_of("v1.0.9", 4, ""),
            release_of("nightly", 4, ""),
            release_of("v2.0.0", 3, ""),
            release_of("v1.0.8", 2, ""),
        ];
        releases[2].is_prerelease = true;
        // From the old version's date to the new one's, of the same package.
        assert_eq!(
            brought_tags(&["2.0.0"], &[("2.1.0", &["v2.1.0"])], &releases),
            ["v2.1.0", "v1.0.9"]
        );
        // A tag with the prefix in its version, as of a GitHub action.
        assert_eq!(
            brought_tags(&["v2.0.0"], &[("v2.1.0", &["v2.1.0"])], &releases),
            ["v2.1.0", "v1.0.9"]
        );
        // Without the old release, or with one published later, only its own.
        for from in [&["1.9.9"][..], &["3.0.0"], &[], &["2.0.0", "1.0.8"]] {
            assert_eq!(
                brought_tags(from, &[("2.1.0", &["v2.1.0"])], &releases),
                ["v2.1.0"],
                "{from:?}"
            );
        }
        assert_eq!(
            brought_tags(
                &["2.0.0", "1.0.8"],
                &[("1.0.9", &["v1.0.9"]), ("2.1.0", &["v2.1.0"])],
                &releases
            ),
            ["v2.1.0", "v1.0.9"]
        );
        assert!(brought_tags(&["2.0.0"], &[("4", &["v4"])], &releases).is_empty());
    }

    #[test]
    fn releases_that_are_not_listed_are_asked_for_by_tag() {
        let item = |from: &str| Item {
            name: "a".into(),
            from: strings(&[from]),
            to: strings(&["2.0"]),
            origin: Origin::Registry(Source::Npm),
        };
        let tags = [strings(&["a@2.0", "v2.0"])];
        let missing = |from: &str, listed: &[&str]| {
            let listed = listed
                .iter()
                .map(|tag| release_of(tag, 1, ""))
                .collect_vec();
            unlisted(&item(from), &tags, &listed)
        };
        assert!(missing("1.0", &["v2.0", "v1.0"]).is_empty());
        assert_eq!(missing("1.0", &["v2.0"]), ["v1.0"]);
        assert_eq!(
            missing("1.0", &["v3.0"]),
            ["a@2.0", "v2.0", "a@1.0", "v1.0"]
        );
    }

    #[test]
    fn only_packages_that_move_alike_share_a_section() {
        let item = |name: &str, from: &str| {
            let item = Item {
                name: name.into(),
                from: strings(&[from]),
                to: strings(&["2.0"]),
                origin: Origin::Registry(Source::Npm),
            };
            (item, vec![strings(&["v2.0"])])
        };
        let sections = in_sections(
            &repo("https://github.com/o/r"),
            vec![item("a", "1.0"), item("b", "1.0"), item("c", "1.5")],
            &[release_of("v2.0", 2, "notes"), release_of("v1.5", 1, "")],
            1,
        );
        let names = sections.iter().map(|s| s.names.join(",")).collect_vec();
        assert_eq!(names, ["a,b", "c"]);
        // Only the last one's old release is not among the listed ones.
        assert_eq!(sections.iter().map(|s| s.gaps).collect_vec(), [false, true]);
        let html = section_html(&sections[1], "github.com", 1000).unwrap();
        assert!(html.contains("may be missing"));
    }

    /// Updates with their names as ids, the ones ending in `?` not looked up.
    fn updates(names: &[&str]) -> Vec<Update> {
        let update = |name: &&str| Update {
            id: name.trim_end_matches('?').into(),
            name: name.trim_end_matches('?').into(),
            from: strings(&["1.0"]),
            to: strings(&["2.0"]),
            read: !name.ends_with('?'),
        };
        names.iter().map(update).collect()
    }

    #[test]
    fn a_failed_lookup_keeps_the_notes_of_the_same_update() {
        let shared = |names: &[&str], notes: &str| Section {
            names: strings(names),
            ids: strings(names),
            ..section("", notes)
        };
        let write = |sections: &[Section], names: &[&str], now: &str| {
            comment_body(sections, &updates(names), 0, "github.com", now)
        };
        let now = write(
            &[shared(&["a", "b"], "old"), section("c", "old c")],
            &["a", "b", "c", "d?"],
            "",
        );
        let now = now.replace('\n', "\r\n");
        // Later only d can be looked up: it joins the others.
        let next = write(&[section("d", "new d")], &["a?", "b?", "c?", "d"], &now);
        let at = |text: &str| next.find(text).unwrap_or_else(|| panic!("{text}: {next}"));
        assert!(at("a, b 1.0 → 2.0 (o/r)") < at("<p>old</p>"));
        assert!(at("<p>old</p>") < at("old c") && at("old c") < at("new d"));
        // b fails, a is now released with c: each is there once, and what was
        // looked up is new.
        let next = write(&[shared(&["a", "c"], "new")], &["a", "b?", "c", "d"], &now);
        assert!(next.contains("<summary>b 1.0 → 2.0 (o/r)</summary>"));
        assert!(next.contains("a, c 1.0") && !next.contains("old c"));
        assert_eq!(written(&next).count(), 2);
        // One that has no notes any more is gone though another failed.
        let next = write(&[], &["a", "b", "c?", "d"], &now);
        assert!(next.contains("old c") && !next.contains("<p>old</p>"));
        // So are those the pull request no longer makes.
        assert!(write(&[], &["x?"], &now).contains(UNREAD));
        assert!(write(&[], &["x"], &now).contains(NONE));
        // Two comments' worth of notes still fit in one.
        let long = "word ".repeat(BODY_LIMIT / 4);
        let now = write(&[section("c", &long)], &["c", "d?"], "");
        let next = write(&[section("d", &long)], &["c?", "d"], &now);
        assert!(now.len() <= BODY_LIMIT && next.len() <= BODY_LIMIT);
        assert_eq!(written(&next).count(), 1);
    }

    #[test]
    fn a_failure_of_one_repository_is_not_a_refusal() {
        for (message, refused) in [
            ("GitHub answered 401 Unauthorized to POST x: ", true),
            ("GitHub answered 403 Forbidden to POST x: ", true),
            ("GitHub answered: API rate limit exceeded", true),
            ("GitHub answered 502 Bad Gateway to POST x: 403", false),
            ("GitHub answered: Something went wrong", false),
        ] {
            assert_eq!(is_refused(&jdx_err::err!(message)), refused, "{message}");
        }
    }

    #[tokio::test]
    async fn a_slow_lookup_does_not_lose_the_others() {
        let lookup = |i: u64| async move {
            if i == 0 {
                std::future::pending::<()>().await;
            }
            // The first of the rest is the last to finish.
            tokio::time::sleep(Duration::from_millis(5 * (4 - i))).await;
            i
        };
        let found = within(Duration::from_millis(200), (0..4).map(lookup), 4).await;
        assert_eq!(found, [1, 2, 3]);
        let found = within(Duration::from_secs(30), (1..3).map(lookup), 2).await;
        assert_eq!(found, [1, 2]);
    }

    #[test]
    fn versions_need_no_order() {
        let releases = vec![
            release_of("nightly-b", 3, ""),
            release_of("2026-01-02", 2, ""),
            release_of("nightly-a", 1, ""),
        ];
        assert_eq!(
            brought_tags(&["nightly-a"], &[("nightly-b", &["nightly-b"])], &releases),
            ["nightly-b"]
        );
    }

    #[test]
    fn a_package_has_its_own_tags_first() {
        let tags = tags(Source::Npm, "@babel/core", "7.1.0");
        assert_eq!(tags[0], "@babel/core@7.1.0");
        assert!(tags.iter().any(|i| i == "core-v7.1.0"));
        assert_eq!(tags[tags.len() - 2..], ["v7.1.0", "7.1.0"]);
    }

    #[test]
    fn a_go_module_has_the_tag_of_its_directory() {
        for (name, version, tag) in [
            ("github.com/acme/repo", "v1.2.0", "v1.2.0"),
            ("github.com/acme/repo/v2", "v2.0.0", "v2.0.0"),
            ("github.com/acme/repo/sub", "v1.2.0", "sub/v1.2.0"),
            ("github.com/acme/repo/sub/v2", "v2.0.0", "sub/v2.0.0"),
            ("github.com/acme/repo/a/b/v12", "v12.1.0", "a/b/v12.1.0"),
            // Not a major version's directory.
            ("github.com/acme/repo/api/v1", "v0.3.0", "api/v1/v0.3.0"),
            ("github.com/acme/repo", "v3.1.0+incompatible", "v3.1.0"),
        ] {
            assert_eq!(tags(Source::Go, name, version), [tag], "{name}");
        }
        assert_eq!(
            old_tag("v2.0.0+incompatible", "v3.1.0+incompatible", "v3.1.0").as_deref(),
            Some("v2.0.0")
        );
    }

    #[test]
    fn repositories_are_read_from_what_registries_say() {
        for text in [
            "https://github.com/o/r",
            "git+https://github.com/o/r.git",
            "git://github.com/o/r.git",
            "git+ssh://git@github.com/o/r.git",
            "git@github.com:o/r.git",
            "github:o/r",
            "https://www.github.com/o/r/tree/main/packages/a",
            "https://github.com/o/r#readme",
        ] {
            assert_eq!(
                repository(text),
                Some(repo("https://github.com/o/r")),
                "{text}"
            );
        }
        for text in [
            "https://gitlab.com/o/r",
            "https://github.com/sponsors/o",
            "https://github.com.example.com/o/r",
            "https://example.com/github.com/o/r",
            "https://github.com/o",
            "",
        ] {
            assert_eq!(repository(text), None, "{text}");
        }
    }

    #[test]
    fn releases_are_read_from_known_servers() {
        let own = repo("https://ghe.example/acme/app");
        assert_eq!(
            release("https://github.com/o/r/releases/tag/sub%2Fv1", Some(&own)),
            Some((repo("https://github.com/o/r"), "sub/v1".into()))
        );
        assert_eq!(
            release("https://ghe.example/o/r/releases/tag/v1", Some(&own)),
            Some((repo("https://ghe.example/o/r"), "v1".into()))
        );
        for url in [
            "https://evil.example/o/r/releases/tag/v1",
            "http://github.com/o/r/releases/tag/v1",
            "https://github.com/o/r/releases/v1",
            "https://releases.rs/docs/1.80.0/",
        ] {
            assert_eq!(release(url, Some(&own)), None, "{url}");
        }
    }

    fn section(name: &str, notes: &str) -> Section {
        Section {
            names: strings(&[name]),
            ids: strings(&[name]),
            from: strings(&["1.0"]),
            to: strings(&["2.0"]),
            repo: repo("https://github.com/o/r"),
            releases: vec![release_of("v2.0", 2, notes), release_of("v1.5", 1, notes)],
            gaps: false,
        }
    }

    #[test]
    fn each_section_is_one_line() {
        let body = comment_body(
            &[section("a", "New: `x`"), section("<b>", "b")],
            &[],
            3,
            "github.com",
            "",
        );
        let link = "https://redirect.github.com/o/r/releases/tag";
        assert_eq!(
            body,
            format!(
                "{MARKER}\n{HEADING}\n\
                <details><summary>a 1.0 → 2.0 (o/r)</summary>\
                <h4><a href=\"{link}/v2.0\">v2.0</a></h4><p>New: <code>x</code></p>\
                <h4><a href=\"{link}/v1.5\">v1.5</a></h4><p>New: <code>x</code></p></details>{IDS}a{IDS_END}\n\n\
                <details><summary>&lt;b&gt; 1.0 → 2.0 (o/r)</summary>\
                <h4><a href=\"{link}/v2.0\">v2.0</a></h4><p>b</p>\
                <h4><a href=\"{link}/v1.5\">v1.5</a></h4><p>b</p></details>{IDS}<b>{IDS_END}\n\n\
                3 more updates are not shown here.\n"
            )
        );
        assert!(comment_body(&[], &[], 0, "github.com", "").contains(NONE));
        assert!(comment_body(&[], &updates(&["a?"]), 0, "github.com", "").contains(UNREAD));
    }

    #[test]
    fn the_comment_stays_within_githubs_limit() {
        let paragraph = "Some *long* notes\n\n";
        // One alone is more than a comment holds.
        let long = paragraph.repeat(BODY_LIMIT / paragraph.len() + 1);
        let some = paragraph.repeat(10);
        for (count, notes) in [(1, &long), (3, &long), (50, &long), (2000, &some)] {
            let mut sections = vec![section("short", "short notes")];
            sections.extend((0..count).map(|i| section(&format!("p{i}"), notes)));
            let body = comment_body(&sections, &[], 0, "github.com", "");
            assert!(body.len() <= BODY_LIMIT, "{count}: {}", body.len());
            assert_eq!(
                body.matches("<details>").count(),
                body.matches("</details>").count()
            );
            if count <= 50 {
                assert!(body.contains("short notes"));
                assert_eq!(body.matches("<details>").count(), count + 1);
                assert!(body.contains("Read the rest"));
                // What there is room for is used.
                assert!(body.len() > BODY_LIMIT * 9 / 10, "{count}: {}", body.len());
            } else {
                assert!(body.contains("more updates are not shown here."));
            }
        }
    }

    #[test]
    fn what_the_project_names_comes_first() {
        let own = repo("https://github.com/acme/app");
        let before = "lockfileVersion: '9.0'\npackages:\n  a@1.0.0: {}\n  '@acme/x@1.0.0': {}\n  b@1.0.0: {}\n  gone@1.0.0: {}\n";
        let after = "lockfileVersion: '9.0'\npackages:\n  a@1.1.0: {}\n  '@acme/x@1.1.0': {}\n  b@1.1.0: {}\n";
        let locked = super::super::lock_changes::changes(
            std::path::Path::new("pnpm-lock.yaml"),
            before,
            after,
        )
        .unwrap();
        let tool = |name: &str, url: Option<&str>| ToolChange {
            name: name.into(),
            from: strings(&["1"]),
            to: strings(&["2"]),
            release_urls: vec![url.map(str::to_string)],
        };
        let action = |path: &str| PlannedChange {
            path: path.into(),
            name: "actions/cache".into(),
            from: "abc".into(),
            to: "def".into(),
            shown: Some(("v4.0.0".into(), "v5.0.0".into())),
            release: Some("https://github.com/actions/cache/releases/tag/v5.0.0".into()),
            planner: Some("github-actions"),
        };
        // Its own registry's packages are not looked up in the public one.
        let asked = |names: &[(&str, bool)]| {
            let named = names.iter().map(|(name, is_public)| {
                let id = (PathBuf::from("pnpm-lock.yaml"), name.to_string());
                (id, *is_public)
            });
            named.collect::<Named>()
        };
        let known = asked(&[("a", true), ("b", true), ("@acme/x", false)]);
        assert_eq!(locked.len(), 4);
        let found = items(
            Some(&own),
            &[
                tool(
                    "node",
                    Some("https://github.com/nodejs/node/releases/tag/v2"),
                ),
                tool("rust", Some("https://releases.rs/docs/2/")),
                tool("other", None),
            ],
            &[action("a.yml"), action("b.yml")],
            &locked,
            &BTreeSet::from(["b".to_string()]),
            &known,
        );
        let names = found.iter().map(|item| item.name.as_str()).collect_vec();
        assert_eq!(names, ["node", "actions/cache", "b", "a"]);
        assert_eq!(found[1].from, ["v4.0.0"]);
        assert_eq!(found[2].origin, Origin::Registry(Source::Npm));
        // When nothing says which ones are public, none is asked about, and
        // each still is the update it was.
        let direct = BTreeSet::new();
        let untold = items(Some(&own), &[], &[], &locked, &direct, &asked(&[]));
        let is_untold = |item: &Item| item.origin == Origin::Untold(Source::Npm);
        assert_eq!(untold.iter().filter(|item| is_untold(item)).count(), 3);
        let same = |item: &&Item| item.name == "a";
        assert_eq!(
            untold.iter().find(same).map(Item::id),
            found.iter().find(same).map(Item::id)
        );
        // A Go module that is private is not either.
        let go = super::super::lock_changes::changes(
            std::path::Path::new("go.mod"),
            "module m\nrequire github.com/acme/x v1.0.0\nrequire github.com/o/y v1.0.0\n",
            "module m\nrequire github.com/acme/x v1.1.0\nrequire github.com/o/y v1.1.0\n",
        )
        .unwrap();
        let known = go.iter().map(|change| {
            let is_public = !change.name().starts_with("github.com/acme");
            (named_by(change), is_public)
        });
        let found = items(Some(&own), &[], &[], &go, &direct, &known.collect());
        let names = found.iter().map(|item| item.name.as_str()).collect_vec();
        assert_eq!(names, ["github.com/o/y"]);
    }

    #[test]
    fn cargo_is_asked_only_for_crates_that_are_looked_up() {
        let item = |origin: Origin| Item {
            name: "a".into(),
            from: strings(&["1.0"]),
            to: strings(&["2.0"]),
            origin,
        };
        let gem = || item(Origin::Registry(Source::RubyGems));
        let untold = || item(Origin::Untold(Source::Npm));
        let with_crate = |mut items: Vec<Item>| {
            items.push(item(Origin::Registry(Source::CratesIo)));
            needs_cargo(&items)
        };
        assert!(!needs_cargo(&[gem()]));
        assert!(with_crate(vec![gem(); MAX_ITEMS - 1]));
        assert!(!with_crate(vec![gem(); MAX_ITEMS]));
        // These may be left out, which makes room for the crate.
        assert!(with_crate(vec![untold(); MAX_ITEMS]));
    }

    #[tokio::test]
    async fn a_package_that_may_be_private_is_not_looked_up() {
        let item = Item {
            name: "a".into(),
            from: strings(&["1.0"]),
            to: strings(&["2.0"]),
            origin: Origin::Untold(Source::Npm),
        };
        let (sections, read) = sections(vec![item], None).await;
        assert!(sections.is_empty() && read.is_empty());
    }
}
