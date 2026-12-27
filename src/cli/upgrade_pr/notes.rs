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
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use eyre::Result;
use futures_util::{Stream, StreamExt};
use indexmap::IndexMap;
use itertools::Itertools;
use regex::Regex;
use serde::Deserialize;

use super::deps_upgrade::{self, PlannedChange};
use super::links::Source;
use super::lock_changes::LockChange;
use super::{BODY_LIMIT, GithubRepo, PullRequest, ToolChange};

mod html;

/// Starts the comment that holds the notes.
pub(super) const MARKER: &str = "<!-- mise release notes -->";
const HEADING: &str = "### Release notes\n\nmise copied these from each project's GitHub releases. Mentions and issue references in them are disabled.\n";
/// What the comment says once the pull request updates to versions without any.
const NONE: &str =
    "mise found no release notes for the versions this pull request now updates to.\n";
/// The most packages and tools to look up for one pull request. Each takes up
/// to one request to its registry and one to GitHub.
const MAX_ITEMS: usize = 50;
/// The most releases one section shows.
const MAX_RELEASES: usize = 20;
/// How many names a section's title has.
const MAX_NAMES: usize = 5;
/// How long to wait for registries and then for GitHub.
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
}

/// What a pull request updates, the tools and what the project itself names
/// first. `direct` are the packages its manifests require.
pub(super) fn items(
    own: &GithubRepo,
    tools: &[ToolChange],
    changes: &[PlannedChange],
    lock_changes: &[LockChange],
    direct: &BTreeSet<String>,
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
            Some(Item {
                name: change.name().to_string(),
                from: change.from().to_vec(),
                to: change.to().to_vec(),
                origin: Origin::Registry(change.source()?),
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
fn release(url: &str, own: &GithubRepo) -> Option<(GithubRepo, String)> {
    let url = url::Url::parse(url).ok()?;
    let mut path = url.path_segments()?;
    let (owner, name) = (path.next()?, path.next()?);
    if path.next()? != "releases" || path.next()? != "tag" {
        return None;
    }
    let tag = urlencoding::decode(&path.join("/")).ok()?.into_owned();
    let origin = url.origin().ascii_serialization();
    let repo = GithubRepo::from_remote_url(&format!("{origin}/{owner}/{name}")).ok()?;
    let known = origin == "https://github.com" || repo.api_url == own.api_url;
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
    cargo: &BTreeMap<String, BTreeSet<String>>,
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
        Source::GitHub => repository(&format!("https://github.com/{name}")),
        // A module's path is its address; one on a domain of its own only
        // leads to its repository.
        Source::Go => repository(&format!("https://{name}")),
        // Copies locked from repositories of their own cannot be told apart.
        Source::CratesIo => cargo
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
fn tags(name: &str, version: &str) -> Vec<String> {
    let short = name.rsplit('/').next().unwrap_or(name);
    let bare = version.strip_prefix('v').unwrap_or(version);
    let mut tags = vec![];
    for name in [name, short].into_iter().dedup() {
        for between in ["@", "-v", "-", "/v", "/", "@v", "_v", "_"] {
            tags.push(format!("{name}{between}{bare}"));
        }
    }
    tags.extend([format!("v{bare}"), bare.to_string()]);
    tags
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
            .collect_vec()
    };
    let ([from], [(to, new)], 1) = (from, new.as_slice(), to.len()) else {
        return own();
    };
    // Both tags are the version after the same prefix, such as `v` or
    // `package@`, and so is every release of that package between them.
    let bare = |version: &str| version.strip_prefix('v').unwrap_or(version).to_string();
    let (from, to) = (bare(from), bare(to));
    let Some(prefix) = new.tag_name.strip_suffix(&to) else {
        return own();
    };
    let Some(old) = named(&format!("{prefix}{from}")) else {
        return own();
    };
    let numbered = |version: &str| version.starts_with(|c: char| c.is_ascii_digit());
    if old.published_at >= new.published_at || !numbered(&to) {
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
    from: Vec<String>,
    to: Vec<String>,
    repo: GithubRepo,
    releases: Vec<Release>,
}

/// The results of `stream` until `deadline`.
async fn until<T>(deadline: tokio::time::Instant, stream: impl Stream<Item = T>) -> Vec<T> {
    let mut stream = std::pin::pin!(stream);
    let mut found = vec![];
    while let Ok(Some(item)) = tokio::time::timeout_at(deadline, stream.next()).await {
        found.push(item);
    }
    found
}

/// Looks up the notes for `items`. What cannot be found is left out.
async fn sections(items: Vec<Item>) -> Vec<Section> {
    let is_crate = |item: &Item| item.origin == Origin::Registry(Source::CratesIo);
    let cargo = match items.iter().any(is_crate) {
        true => match deps_upgrade::group::source_urls("cargo").await {
            Ok(urls) => urls.unwrap_or_default(),
            Err(err) => {
                debug!("could not read where the crates come from: {err:#}");
                Default::default()
            }
        },
        false => Default::default(),
    };
    let cargo = &cargo;
    let lookups = items.into_iter().map(|item| async move {
        let (repo, tags) = match &item.origin {
            Origin::Releases(repo, tags) => {
                let tags = tags.iter().map(|tag| vec![tag.clone()]).collect();
                (Some(repo.clone()), tags)
            }
            Origin::Registry(source) => {
                let version = item.to.first().map_or("", String::as_str);
                let repo = source_of(*source, &item.name, version, cargo).await;
                let tags = item.to.iter().map(|to| tags(&item.name, to)).collect_vec();
                (
                    repo.unwrap_or_else(|err| {
                        debug!("could not read where {} comes from: {err:#}", item.name);
                        None
                    }),
                    tags,
                )
            }
        };
        Some((repo?, item, tags))
    });
    let deadline = tokio::time::Instant::now() + PATIENCE;
    let found = until(deadline, futures_util::stream::iter(lookups).buffered(8)).await;
    // Packages of one repository take one request.
    let mut repos: IndexMap<String, (GithubRepo, Vec<_>)> = IndexMap::new();
    for (repo, item, tags) in found.into_iter().flatten() {
        let key = format!("{}/{}/{}", repo.api_url, repo.owner, repo.name).to_lowercase();
        let entry = repos.entry(key).or_insert_with(|| (repo, vec![]));
        entry.1.push((item, tags));
    }
    // Without a token GitHub takes, or past its rate limit, each request
    // would fail like the first.
    let refused = AtomicBool::new(false);
    let refused = &refused;
    let lookups = repos.into_values().map(|(repo, items)| async move {
        if refused.load(Ordering::Relaxed) {
            return vec![];
        }
        // A release GitHub is asked for by its tag may be older than the ones
        // it lists. Packages have too many possible tags for that.
        let known = items
            .iter()
            .filter(|(item, _)| matches!(item.origin, Origin::Releases(..)))
            .flat_map(|(_, tags)| tags.iter().flatten())
            .unique()
            .take(5)
            .cloned()
            .collect_vec();
        let releases = match repo.releases(&known).await {
            Ok(releases) => releases,
            Err(err) => {
                debug!("could not read the releases of {}/{}: {err:#}", repo.owner, repo.name);
                if !is_missing(&err) && !refused.swap(true, Ordering::Relaxed) {
                    warn!(
                        "could not read release notes from {}, so the pull request has none from there: {err:#}",
                        repo.host
                    );
                }
                return vec![];
            }
        };
        let mut sections: Vec<Section> = vec![];
        for (item, tags) in items {
            let to = item.to.iter().cloned().zip(tags).collect_vec();
            let releases = brought(&item.from, &to, &releases)
                .into_iter()
                .filter(|release| !release.notes().is_empty())
                .cloned()
                .collect_vec();
            if releases.is_empty() {
                continue;
            }
            // Packages released together share their notes.
            match sections.iter_mut().find(|section| section.releases == releases) {
                Some(section) => section.names.push(item.name),
                None => sections.push(Section {
                    names: vec![item.name],
                    from: item.from,
                    to: item.to,
                    repo: repo.clone(),
                    releases,
                }),
            }
        }
        sections
    });
    let deadline = tokio::time::Instant::now() + PATIENCE;
    let found = until(deadline, futures_util::stream::iter(lookups).buffered(4)).await;
    found.into_iter().flatten().collect()
}

/// Whether GitHub only said that it knows no such repository.
fn is_missing(err: &eyre::Report) -> bool {
    err.to_string()
        .contains("Could not resolve to a Repository")
}

/// The comment for `sections`, within GitHub's limit. `host` is the server it
/// is posted on, and `skipped` how many updates were not looked up.
fn comment_body(sections: &[Section], skipped: usize, host: &str) -> String {
    if sections.is_empty() {
        return format!("{MARKER}\n{HEADING}\n{NONE}");
    }
    let mut body = format!("{MARKER}\n{HEADING}\n");
    let mut left_out = 0;
    // Room for the last line. What a short section leaves goes to the rest.
    let limit = BODY_LIMIT - 200;
    for (i, section) in sections.iter().enumerate() {
        let share = (limit - body.len()) / (sections.len() - i);
        match section_html(section, host, share.saturating_sub(2)) {
            Some(html) => {
                body.push_str(&html);
                body.push_str("\n\n");
            }
            None => left_out += 1,
        }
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
    const END: &str = "</details>";
    let names = section.names.iter().take(MAX_NAMES).join(", ");
    let more = match section.names.len().saturating_sub(MAX_NAMES) {
        0 => String::new(),
        more => format!(" and {more} more"),
    };
    let from = match section.from.as_slice() {
        [] => String::new(),
        from => format!("{} → ", from.join(", ")),
    };
    let mut out = format!(
        "<details><summary>{} ({})</summary>",
        html::plain(&format!("{names}{more} {from}{}", section.to.join(", "))),
        html::plain(&format!("{}/{}", section.repo.owner, section.repo.name)),
    );
    let mut shown = 0;
    for release in section.releases.iter().take(MAX_RELEASES) {
        let link = |text: &str| match html::link(&release.url, host) {
            Some(href) => format!("<a href=\"{}\">{text}</a>", html::escape(&href)),
            None => text.to_string(),
        };
        let title = format!("<h4>{}</h4>", link(&html::plain(&release.tag_name)));
        // The longest line that can follow, and the end.
        let rest = "<p></p>".len() + link("Read the rest").len() + 100 + END.len();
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
    out.push_str(END);
    Some(out)
}

/// Comments the notes for `items` on `pull`, or edits the comment that has
/// them. Only warns when it cannot: the pull request is published either way.
pub(super) async fn publish(own: &GithubRepo, pull: &PullRequest, mut items: Vec<Item>) {
    let skipped = items.len().saturating_sub(MAX_ITEMS);
    items.truncate(MAX_ITEMS);
    let sections = sections(items).await;
    let skipped = if sections.is_empty() { 0 } else { skipped };
    let body = comment_body(&sections, skipped, &own.host);
    if let Err(err) = own.put_notes(pull, &body, sections.is_empty()).await {
        warn!(
            "could not comment the release notes on pull request #{}: {err:#}",
            pull.number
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
                &[("2.1.0", &["v2.1.0"]), ("1.0.9", &["v1.0.9"])],
                &releases
            ),
            ["v2.1.0", "v1.0.9"]
        );
        assert!(brought_tags(&["2.0.0"], &[("4", &["v4"])], &releases).is_empty());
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
        let tags = tags("@babel/core", "7.1.0");
        assert_eq!(tags[0], "@babel/core@7.1.0");
        assert!(tags.contains(&"core-v7.1.0".to_string()));
        assert_eq!(tags[tags.len() - 2..], ["v7.1.0", "7.1.0"]);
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
            release("https://github.com/o/r/releases/tag/sub%2Fv1", &own),
            Some((repo("https://github.com/o/r"), "sub/v1".into()))
        );
        assert_eq!(
            release("https://ghe.example/o/r/releases/tag/v1", &own),
            Some((repo("https://ghe.example/o/r"), "v1".into()))
        );
        for url in [
            "https://evil.example/o/r/releases/tag/v1",
            "http://github.com/o/r/releases/tag/v1",
            "https://github.com/o/r/releases/v1",
            "https://releases.rs/docs/1.80.0/",
        ] {
            assert_eq!(release(url, &own), None, "{url}");
        }
    }

    fn section(name: &str, notes: &str) -> Section {
        Section {
            names: strings(&[name]),
            from: strings(&["1.0"]),
            to: strings(&["2.0"]),
            repo: repo("https://github.com/o/r"),
            releases: vec![release_of("v2.0", 2, notes), release_of("v1.5", 1, notes)],
        }
    }

    #[test]
    fn each_section_is_one_line() {
        let body = comment_body(
            &[section("a", "New: `x`"), section("<b>", "b")],
            3,
            "github.com",
        );
        let link = "https://redirect.github.com/o/r/releases/tag";
        assert_eq!(
            body,
            format!(
                "{MARKER}\n{HEADING}\n\
                <details><summary>a 1.0 → 2.0 (o/r)</summary>\
                <h4><a href=\"{link}/v2.0\">v2.0</a></h4><p>New: <code>x</code></p>\
                <h4><a href=\"{link}/v1.5\">v1.5</a></h4><p>New: <code>x</code></p></details>\n\n\
                <details><summary>&lt;b&gt; 1.0 → 2.0 (o/r)</summary>\
                <h4><a href=\"{link}/v2.0\">v2.0</a></h4><p>b</p>\
                <h4><a href=\"{link}/v1.5\">v1.5</a></h4><p>b</p></details>\n\n\
                3 more updates are not shown here.\n"
            )
        );
        assert!(comment_body(&[], 0, "github.com").contains(NONE));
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
            let body = comment_body(&sections, 0, "github.com");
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
        let before =
            "lockfileVersion: '9.0'\npackages:\n  a@1.0.0: {}\n  b@1.0.0: {}\n  gone@1.0.0: {}\n";
        let after = "lockfileVersion: '9.0'\npackages:\n  a@1.1.0: {}\n  b@1.1.0: {}\n";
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
        };
        let found = items(
            &own,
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
        );
        let names = found.iter().map(|item| item.name.as_str()).collect_vec();
        assert_eq!(names, ["node", "actions/cache", "b", "a"]);
        assert_eq!(found[1].from, ["v4.0.0"]);
        assert_eq!(found[2].origin, Origin::Registry(Source::Npm));
    }
}
