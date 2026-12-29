//! Asks package sources which versions there are, with the V3 protocol.
//! <https://learn.microsoft.com/nuget/api/registration-base-url-resource>
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};

use eyre::{OptionExt, Result, WrapErr, ensure, eyre};
use futures_util::{StreamExt, TryStreamExt, stream};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::sync::OnceCell;
use url::Url;

use super::config::{Place, Settings, Source};
use super::version::Version;
use crate::cli::deps::upgrade::ci::docker::unavailable;
use crate::cli::deps::upgrade::pins::{Release, status};
use crate::http::HTTP;

const MAX_REPLY: usize = 64 << 20;
const PAGES: usize = 4;

#[derive(Deserialize)]
struct Service {
    resources: Vec<Resource>,
}

#[derive(Deserialize)]
struct Resource {
    #[serde(rename = "@id")]
    id: String,
    #[serde(rename = "@type")]
    kind: OneOrMany,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    fn has(&self, name: &str) -> bool {
        match self {
            Self::One(one) => one == name,
            Self::Many(many) => many.iter().any(|one| one == name),
        }
    }
}

#[derive(Deserialize)]
struct Index {
    items: Vec<Page>,
}

/// The versions between two, which a long list has at another address.
#[derive(Deserialize)]
struct Page {
    #[serde(rename = "@id")]
    id: Option<String>,
    #[serde(default)]
    upper: String,
    items: Option<Vec<Leaf>>,
}

#[derive(Deserialize)]
struct Leaf {
    #[serde(rename = "catalogEntry")]
    entry: Entry,
}

#[derive(Deserialize)]
struct Entry {
    version: String,
    published: Option<String>,
    listed: Option<bool>,
}

/// The lists that hold prereleases and versions with more than SemVer 1 allows,
/// first.
const LISTS: [&str; 5] = [
    "RegistrationsBaseUrl/3.6.0",
    "RegistrationsBaseUrl/Versioned",
    "RegistrationsBaseUrl/3.4.0",
    "RegistrationsBaseUrl/3.0.0-rc",
    "RegistrationsBaseUrl",
];

/// The reply at `url`, or None when there is nothing.
async fn json<T: DeserializeOwned>(source: &Source, url: &Url) -> Result<Option<T>> {
    let reply = HTTP
        .get_text_request(url.clone())
        .without_host_auth()
        .headers(&source.headers(url))
        .max_bytes(MAX_REPLY)
        .send()
        .await;
    match reply {
        Ok(text) => {
            let reply = serde_json::from_str(text.trim_start_matches('\u{feff}'));
            Ok(Some(
                reply.wrap_err_with(|| format!("reading {}", url.path()))?,
            ))
        }
        Err(err) if status(&err) == Some(404) => Ok(None),
        // An address can have a token in its query.
        Err(err) => Err(match url.query().filter(|query| !query.is_empty()) {
            // The status in it still counts.
            Some(query) => match err.downcast::<reqwest::Error>() {
                Ok(err) => err.without_url().into(),
                Err(err) => eyre!("{}", format!("{err:#}").replace(query, "..")),
            },
            None => err,
        }),
    }
}

/// `link` from the reply at `base`, which may not lead from HTTPS to HTTP.
fn follow(base: &Url, link: &str) -> Result<Url> {
    let url = base.join(link)?;
    ensure!(
        url.scheme() == "https" || url.scheme() == base.scheme(),
        // The query can have a token.
        "expected an https address: {}{}",
        url.host_str().unwrap_or_default(),
        url.path()
    );
    Ok(url)
}

/// Where the feed at `url` has its lists, with a slash at the end.
async fn lists(source: &Source, feed: &Url) -> Result<Url> {
    // What it answers can depend on the login.
    static KNOWN: LazyLock<tokio::sync::Mutex<HashMap<Source, Url>>> =
        LazyLock::new(Default::default);
    let mut known = KNOWN.lock().await;
    if let Some(lists) = known.get(source) {
        return Ok(lists.clone());
    }
    let service: Service = json(source, feed)
        .await?
        .ok_or_eyre("there is no package source at its address")?;
    let mut kinds = LISTS.iter().filter_map(|kind| {
        let mut resources = service.resources.iter();
        resources.find(|resource| resource.kind.has(kind))
    });
    let list = kinds.next().ok_or_eyre("it does not list versions")?;
    let list = follow(feed, &format!("{}/", list.id.trim_end_matches('/')))?;
    known.insert(source.clone(), list.clone());
    Ok(list)
}

/// The versions of `package` at the feed at `url`, or None when it has no such
/// package. Those in parts of the list that end before `from` are left out.
async fn ask(
    source: &Source,
    feed: &Url,
    package: &str,
    from: &Version,
) -> Result<Option<Vec<Release>>> {
    // NuGet's older protocol is XML at an address without a file.
    ensure!(
        feed.path().ends_with(".json"),
        "mise reads only sources with version 3 of NuGet's protocol, whose address ends in .json"
    );
    let id = package.to_ascii_lowercase();
    let list = lists(source, feed).await?;
    let list = list.join(&format!("{id}/index.json"))?;
    let Some(index) = json::<Index>(source, &list).await? else {
        return Ok(None);
    };
    let pages = index.items.into_iter();
    let pages = pages.filter(|page| Version::parse(&page.upper).is_none_or(|upper| upper >= *from));
    let leaves: Vec<Vec<Leaf>> = stream::iter(pages)
        .map(async |page| -> Result<Vec<Leaf>> {
            if let Some(leaves) = page.items {
                return Ok(leaves);
            }
            let link = page.id.ok_or_eyre("the list of versions has a gap")?;
            let page: Option<Page> = json(source, &follow(&list, &link)?).await?;
            page.and_then(|page| page.items)
                .ok_or_eyre("the list of versions has a gap")
        })
        .buffered(PAGES)
        .try_collect()
        .await?;
    let releases = leaves.into_iter().flatten().map(|leaf| {
        let entry = leaf.entry;
        // Only NuGet writes what comes after a +, and it is no part of a version
        // in a project.
        let version = entry.version.split('+').next().unwrap_or_default();
        Release {
            page: source
                .is_public()
                .then(|| format!("https://www.nuget.org/packages/{package}/{version}")),
            version: version.to_string(),
            published: entry.published.and_then(|date| date.parse().ok()),
            withdrawn: entry.listed == Some(false),
        }
    });
    let releases = releases.filter(|release| Version::parse(&release.version).is_some());
    Ok(Some(releases.collect()))
}

/// Whether the folder at `path` has `package`, in either of the layouts NuGet
/// reads.
fn has(path: &Path, package: &str) -> std::io::Result<bool> {
    let id = package.to_ascii_lowercase();
    let entries = std::fs::read_dir(path)?.collect::<std::io::Result<Vec<_>>>()?;
    Ok(entries.into_iter().any(|entry| {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        let file = name.strip_suffix(".nupkg");
        name == id
            || file
                .and_then(|file| file.strip_prefix(&id)?.strip_prefix('.'))
                .is_some_and(|version| Version::parse(version).is_some())
    }))
}

/// Adds what another source has. A restore can take a version from either, so
/// one that both have is as new as the newest of the two.
fn combine(found: &mut Vec<Release>, more: Vec<Release>) {
    let versions = found.iter().map(|known| Version::parse(&known.version));
    let mut spots: BTreeMap<_, _> = versions.zip(0..).collect();
    for release in more {
        let spot = *spots
            .entry(Version::parse(&release.version))
            .or_insert(found.len());
        match found.get_mut(spot) {
            Some(known) => {
                let dates = known.published.zip(release.published);
                known.published = dates.map(|(a, b)| a.max(b));
                known.withdrawn &= release.withdrawn;
            }
            None => found.push(release),
        }
    }
}

/// What the sources say about a package.
#[derive(Clone, Default)]
pub(super) struct Listing {
    /// Its versions, or None to leave it as it is.
    pub releases: Option<Vec<Release>>,
    /// Whether it is from nuget.org, or None when that is not known.
    pub is_public: Option<bool>,
}

/// The versions of `package`. A public source is asked only about a package that
/// no other source has, and only when all of them said so: a private name is not
/// for the public one, and neither is what someone else published under it.
async fn find(settings: &Settings, package: &str, from: &Version) -> Result<Listing> {
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-');
    if package.contains("..") || !package.bytes().all(plain) {
        return Ok(Listing::default());
    }
    let sources = settings.sources_for(package);
    let (public, private): (Vec<_>, Vec<_>) =
        sources.into_iter().partition(|source| source.is_public());
    for (sources, is_public) in [(private, false), (public, true)] {
        let mut found: Option<Vec<Release>> = None;
        for source in sources {
            let feed = match &source.place {
                Place::Feed(feed) => feed,
                Place::Folder(folder) => {
                    let path = folder.display();
                    match has(folder, package) {
                        Ok(false) => continue,
                        Ok(true) => {
                            warn_once!(
                                "keeping {package}: it comes from the folder {path}, which mise does not update from"
                            );
                            return Ok(Listing {
                                releases: None,
                                is_public: Some(false),
                            });
                        }
                        Err(err) => warn_once!(
                            "keeping {package}: cannot read the NuGet source {path}: {err}"
                        ),
                    }
                    return Ok(Listing::default());
                }
                Place::Unknown => {
                    warn_once!(
                        "keeping {package}: the address of the NuGet source {} has a variable that is not set",
                        source.name
                    );
                    return Ok(Listing::default());
                }
            };
            match ask(source, feed, package, from).await {
                Ok(Some(releases)) => combine(found.get_or_insert_default(), releases),
                Ok(None) => {}
                Err(err) if !source.is_public() || unavailable(&err) => {
                    warn_once!(
                        "keeping {package}: cannot ask the NuGet source {}: {err:#}",
                        source.name
                    );
                    return Ok(Listing::default());
                }
                Err(err) => {
                    return Err(err.wrap_err(format!("asking {} about {package}", source.name)));
                }
            }
        }
        if let Some(releases) = found {
            // With a version that nuget.org does not have, it can be a private
            // package whose name someone else has there.
            let mut versions = releases.iter().map(|r| Version::parse(&r.version));
            let has_version = versions.any(|version| version.as_ref() == Some(from));
            return Ok(Listing {
                releases: Some(releases),
                is_public: (!is_public || has_version).then_some(is_public),
            });
        }
    }
    warn_once!("keeping {package}: none of its NuGet sources has it");
    Ok(Listing::default())
}

type Answer = Arc<OnceCell<Listing>>;

/// [`find`], once in a run: a group is planned several times.
pub(super) async fn listing(settings: &Settings, package: &str, from: &str) -> Result<Listing> {
    type Key = (Vec<Source>, String, String);
    static KNOWN: LazyLock<Mutex<HashMap<Key, Answer>>> = LazyLock::new(Default::default);
    let Some(version) = Version::parse(from) else {
        return Ok(Listing::default());
    };
    // With their logins, which can show different packages.
    let sources = settings.sources_for(package).into_iter().cloned();
    let key = (sources.collect(), package.to_ascii_lowercase(), from.into());
    let answer = KNOWN.lock().unwrap().entry(key).or_default().clone();
    let found = answer.get_or_try_init(|| find(settings, package, &version));
    Ok(found.await?.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_has_a_package_in_either_layout() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Corp.Auth.1.2.0.nupkg"), "").unwrap();
        std::fs::create_dir(dir.path().join("corp.log")).unwrap();
        assert!(has(dir.path(), "corp.auth").unwrap());
        assert!(has(dir.path(), "Corp.Log").unwrap());
        assert!(!has(dir.path(), "Corp").unwrap());
        assert!(has(&dir.path().join("none"), "Corp").is_err());
    }

    #[test]
    fn a_version_that_two_sources_have_is_as_new_as_the_newest() {
        let release = |version: &str, published: Option<i64>, withdrawn| Release {
            version: version.to_string(),
            published: published.map(|at| jiff::Timestamp::from_second(at).unwrap()),
            withdrawn,
            page: None,
        };
        let mut found = vec![];
        let first = [
            ("1.0", Some(5), true),
            ("2.0.0", Some(5), true),
            ("3.0.0", Some(5), true),
        ];
        let more = [
            ("1.0.0", Some(9), false),
            ("4.0.0", Some(1), false),
            ("3.0.0", None, true),
        ];
        for list in [first, more] {
            combine(
                &mut found,
                list.map(|(v, at, off)| release(v, at, off)).into(),
            );
        }
        let found = found.iter().map(|release| {
            let at = release.published.map(|at| at.as_second());
            (release.version.as_str(), at, release.withdrawn)
        });
        let expected = [
            ("1.0", Some(9), false),
            ("2.0.0", Some(5), true),
            ("3.0.0", None, true),
            ("4.0.0", Some(1), false),
        ];
        assert_eq!(found.collect::<Vec<_>>(), expected);
    }

    #[test]
    fn links_stay_on_https() {
        let feed = Url::parse("https://a.example/v3/index.json").unwrap();
        let err = follow(&feed, "http://a.example/x?sig=secret").unwrap_err();
        assert_eq!(err.to_string(), "expected an https address: a.example/x");
        assert!(follow(&feed, "https://b.example/x").is_ok());
        assert!(follow(&feed, "/x").is_ok());
    }
}
