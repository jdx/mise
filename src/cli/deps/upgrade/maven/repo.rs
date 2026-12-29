//! Maven repositories: which versions they have of a package, and since when.
//! Gradle takes its packages from them too.
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};

use itertools::Itertools;
use jdx_err::{Result, WrapErr, bail, ensure};
use jiff::Timestamp;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, LAST_MODIFIED};
use tokio::sync::OnceCell;
use url::Url;

use super::super::ci::docker::unavailable;
use super::super::pins::{Release, status};
use super::super::tools::is_there;
use super::super::xml;
use crate::http::{HTTP, same_server};

pub(in super::super) const CENTRAL: &str = "https://repo.maven.apache.org/maven2";
const MAX_REPLY: usize = 32 << 20;

/// The hosts with everyone's packages. Asking one about a package says its name
/// to the public.
const PUBLIC: [&str; 6] = [
    "repo.maven.apache.org",
    "repo1.maven.org",
    "dl.google.com",
    "maven.google.com",
    "plugins.gradle.org",
    "plugins-artifacts.gradle.org",
];

/// Where a repository is.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(in super::super) enum Place {
    Remote(Url),
    Folder(PathBuf),
    /// What the project says, when mise cannot tell where that is.
    Unknown(String),
}

/// The headers that a repository is asked with.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub(in super::super) struct Login(Vec<(String, String)>);

impl Login {
    pub(in super::super) fn basic(user: &str, password: &str) -> Self {
        use base64::Engine;
        let pair = base64::prelude::BASE64_STANDARD.encode(format!("{user}:{password}"));
        let mut login = Self::default();
        login.add(AUTHORIZATION.as_str(), &format!("Basic {pair}"));
        login
    }

    pub(in super::super) fn add(&mut self, name: &str, value: &str) {
        self.0.push((name.to_string(), value.to_string()));
    }

    fn headers(&self) -> HeaderMap {
        // Those say where mise forwards others to, which is not for a file to decide.
        let own = |(name, _): &&(String, String)| !crate::http::is_reserved_header_name(name);
        let headers = self.0.iter().filter(own).filter_map(|(name, value)| {
            let mut value = HeaderValue::from_str(value).ok()?;
            value.set_sensitive(true);
            Some((HeaderName::from_bytes(name.as_bytes()).ok()?, value))
        });
        headers.collect()
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(in super::super) struct Repo {
    pub id: String,
    pub place: Place,
    pub login: Login,
    /// Whether a file from a repository names it, and not the project or the user.
    pub fetched: bool,
    /// Whether it has no releases. One closer to the project takes the place of
    /// others by its name also then.
    pub off: bool,
}

/// The address `url` to show, which may be no valid one. All before the last `@` can
/// be a part of a password.
fn without_login(url: &str) -> String {
    match (url.split_once("://"), url.rsplit_once('@')) {
        (Some((scheme, _)), Some((_, rest))) => format!("{scheme}://[redacted]@{rest}"),
        (None, Some((_, rest))) => format!("[redacted]@{rest}"),
        (_, None) => url.to_string(),
    }
}

impl Repo {
    pub(in super::super) fn central() -> Self {
        Self::new("central", CENTRAL)
    }

    pub(in super::super) fn new(id: &str, url: &str) -> Self {
        let mut login = Login::default();
        let place = match Url::parse(&format!("{}/", url.trim_end_matches('/'))) {
            // With a property that mise cannot work out.
            _ if url.contains('$') => Place::Unknown(without_login(url)),
            // It would be asked for with an escape, which is another path.
            Ok(parsed) if parsed.scheme() != "file" && url.contains(char::is_whitespace) => {
                Place::Unknown(without_login(url))
            }
            Ok(mut url) if matches!(url.scheme(), "https" | "http") => {
                // One in the address follows the same rules as others.
                if !url.username().is_empty() {
                    let decoded = |text: &str| match urlencoding::decode(text) {
                        Ok(text) => text.into_owned(),
                        Err(_) => text.to_string(),
                    };
                    let password = decoded(url.password().unwrap_or_default());
                    login = Login::basic(&decoded(url.username()), &password);
                }
                // This works for every address with a host.
                let _ = (url.set_username(""), url.set_password(None));
                Place::Remote(url)
            }
            Ok(url) if url.scheme() == "file" => match url.to_file_path() {
                Ok(path) => Place::Folder(path),
                Err(()) => Place::Unknown(without_login(url.as_str())),
            },
            _ => Place::Unknown(without_login(url)),
        };
        Self {
            id: id.to_string(),
            place,
            login,
            fetched: false,
            off: false,
        }
    }

    pub(in super::super) fn is_public(&self) -> bool {
        match &self.place {
            Place::Remote(url) => url.host_str().is_some_and(|host| PUBLIC.contains(&host)),
            Place::Folder(_) | Place::Unknown(_) => false,
        }
    }

    pub(super) fn shares_server(&self, other: &Self) -> bool {
        match (&self.place, &other.place) {
            (Place::Remote(a), Place::Remote(b)) => same_server(a, b),
            _ => false,
        }
    }

    /// The login for `url`: only for the server of the repository, and not in the
    /// clear to another machine.
    fn headers(&self, url: &Url) -> HeaderMap {
        let Place::Remote(own) = &self.place else {
            return HeaderMap::new();
        };
        let private = url.scheme() == "https"
            || match url.host() {
                Some(url::Host::Domain(name)) => name == "localhost",
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                None => false,
            };
        match private && same_server(own, url) {
            true => self.login.headers(),
            false => HeaderMap::new(),
        }
    }

    /// Reads the file at `path`, or None when there is none.
    pub(super) async fn read(&self, path: &str) -> Result<Option<String>> {
        let base = match &self.place {
            Place::Remote(base) => base,
            Place::Folder(base) => {
                ensure!(base.is_dir(), "there is no folder {}", base.display());
                let file = base.join(path);
                return Ok(match file.try_exists()? {
                    true => Some(std::fs::read_to_string(file)?),
                    false => None,
                });
            }
            Place::Unknown(what) => bail!("mise cannot tell where {what} is"),
        };
        let url = base.join(path)?;
        let reply = HTTP
            .get_text_request(url.clone())
            .without_host_auth()
            .headers(&self.headers(&url))
            .max_bytes(MAX_REPLY)
            .send()
            .await;
        match reply {
            Ok(text) => Ok(Some(text)),
            Err(err) if status(&err) == Some(404) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// The versions it lists of `package`, or None when it has no such package.
    async fn versions(&self, package: &Package) -> Result<Option<Vec<String>>> {
        let path = format!("{}/maven-metadata.xml", package.dir());
        let Some(text) = self.read(&path).await? else {
            return Ok(None);
        };
        let doc = xml::parse(&text).wrap_err_with(|| format!("reading {path}"))?;
        let versioning = xml::children(doc.root_element(), "versioning");
        let versions = versioning.flat_map(|node| xml::children(node, "versions"));
        let versions = versions.flat_map(|node| xml::children(node, "version"));
        let versions = versions.filter_map(|node| Some(node.text()?.trim().to_string()));
        // One of snapshots alone has none, and still is about this package.
        Ok(Some(versions.collect_vec()))
    }

    /// When it got `version` of `package`.
    async fn date(&self, package: &Package, version: &str) -> Result<Option<Timestamp>> {
        let Place::Remote(base) = &self.place else {
            return Ok(None);
        };
        let (dir, artifact) = (package.dir(), &package.artifact);
        let url = base.join(&format!("{dir}/{version}/{artifact}-{version}.pom"))?;
        let headers = self.headers(&url);
        let reply = HTTP.head_without_netrc_or_host_auth(url, &headers, 1).await;
        let reply = match reply {
            Ok(reply) => reply,
            // A version without a date waits. Not every server takes a HEAD.
            Err(err) if !self.is_public() || unavailable(&err) || status(&err) == Some(405) => {
                debug!("asking {} for a date: {err:#}", self.id);
                // Once for a package: every version of it can go the same way.
                warn_once!(
                    "the repository {} does not say when versions of {package} came out",
                    self.id
                );
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        let date = reply.headers().get(LAST_MODIFIED);
        Ok(date.and_then(|date| crate::http::parse_http_date(date.to_str().ok()?)))
    }
}

/// A group and an artifact.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(in super::super) struct Package {
    pub group: String,
    pub artifact: String,
}

impl Package {
    /// None for a name that is not one, or not written out.
    pub(in super::super) fn new(group: &str, artifact: &str) -> Option<Self> {
        let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-');
        let is_name = |name: &str| {
            !name.is_empty()
                && name.bytes().all(plain)
                && !name.contains("..")
                && !name.starts_with('.')
        };
        (is_name(group) && is_name(artifact)).then(|| Self {
            group: group.to_string(),
            artifact: artifact.to_string(),
        })
    }

    pub(in super::super) fn parse(name: &str) -> Option<Self> {
        let (group, artifact) = name.split_once(':')?;
        Self::new(group, artifact)
    }

    pub(in super::super) fn dir(&self) -> String {
        format!("{}/{}", self.group.replace('.', "/"), self.artifact)
    }
}

impl std::fmt::Display for Package {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.group, self.artifact)
    }
}

/// What there is of a package.
struct Found {
    releases: Vec<Release>,
    /// The repositories that list each version.
    listed: BTreeMap<String, Vec<Repo>>,
}

/// Whether one of the private ones of `repos` has `package`, or None when one of them
/// does not say. No public one is asked.
pub(super) async fn has(repos: &[Repo], package: &Package) -> Option<bool> {
    let mut known = false;
    for repo in repos.iter().filter(|repo| !repo.is_public()).unique() {
        known |= match &repo.place {
            Place::Unknown(_) => return None,
            Place::Folder(path) if !path.is_dir() => return None,
            Place::Folder(path) => is_there(&path.join(package.dir())).ok()?,
            Place::Remote(_) => match repo.versions(package).await {
                Ok(versions) => versions.is_some(),
                Err(err) => {
                    debug!("asking {} about {package}: {err:#}", repo.id);
                    return None;
                }
            },
        };
    }
    Some(known)
}

/// Asks `repos` about `package`, or returns None to leave it as it is. A public
/// repository is asked only when all others said that they do not have it: a
/// private name is not for it, and neither is what someone else published there
/// under that name.
async fn find(repos: &[Repo], package: &Package) -> Result<Option<Found>> {
    let (public, private): (Vec<_>, Vec<_>) = repos.iter().partition(|repo| repo.is_public());
    for repos in [private, public] {
        let mut found: Option<BTreeMap<String, Release>> = None;
        let mut listed: BTreeMap<String, Vec<Repo>> = BTreeMap::new();
        for repo in repos {
            let answer = match &repo.place {
                Place::Folder(path) if !path.is_dir() => {
                    warn_once!("keeping {package}: there is no folder {}", path.display());
                    return Ok(None);
                }
                Place::Folder(path) if is_there(&path.join(package.dir()))? => {
                    warn_once!(
                        "keeping {package}: it comes from the folder {}, which mise does not update from",
                        path.display()
                    );
                    return Ok(None);
                }
                Place::Folder(_) => continue,
                Place::Unknown(what) => {
                    warn_once!(
                        "keeping {package}: mise cannot tell where the repository {} is: {what}",
                        repo.id
                    );
                    return Ok(None);
                }
                Place::Remote(_) => repo.versions(package).await,
            };
            let versions = match answer {
                Ok(Some(versions)) => versions,
                Ok(None) => continue,
                Err(err) if !repo.is_public() || unavailable(&err) => {
                    warn_once!(
                        "keeping {package}: cannot ask the repository {}: {err:#}",
                        repo.id
                    );
                    return Ok(None);
                }
                Err(err) => return Err(err.wrap_err(format!("asking {} about {package}", repo.id))),
            };
            for version in &versions {
                let known = listed.entry(version.clone()).or_default();
                known.push(repo.clone());
            }
            let releases = versions.into_iter().map(|version| {
                let page = repo.is_public().then(|| page(repo, package, &version));
                let release = Release {
                    page: page.flatten(),
                    published: None,
                    withdrawn: false,
                    version: version.clone(),
                };
                (version, release)
            });
            found.get_or_insert_default().extend(releases);
        }
        if let Some(found) = found {
            let releases = found.into_values().collect();
            return Ok(Some(Found { releases, listed }));
        }
    }
    warn_once!("keeping {package}: none of its repositories lists it");
    Ok(None)
}

fn page(repo: &Repo, package: &Package, version: &str) -> Option<String> {
    let Place::Remote(url) = &repo.place else {
        return None;
    };
    let Package { group, artifact } = package;
    match url.host_str()? {
        "repo.maven.apache.org" | "repo1.maven.org" => Some(format!(
            "https://central.sonatype.com/artifact/{group}/{artifact}/{version}"
        )),
        "plugins.gradle.org" => {
            let id = artifact.strip_suffix(".gradle.plugin")?;
            Some(format!("https://plugins.gradle.org/plugin/{id}/{version}"))
        }
        _ => None,
    }
}

/// What an answer depends on. A group is planned several times in a run.
type Asked = (Vec<Repo>, Package);
type Once<T> = Arc<OnceCell<T>>;

fn asked(repos: &[Repo], package: &Package) -> Asked {
    (repos.to_vec(), package.clone())
}

async fn found(repos: &[Repo], package: &Package) -> Result<Once<Option<Found>>> {
    static KNOWN: LazyLock<Mutex<HashMap<Asked, Once<Option<Found>>>>> =
        LazyLock::new(Default::default);
    let key = asked(repos, package);
    let answer = KNOWN.lock().unwrap().entry(key).or_default().clone();
    answer.get_or_try_init(|| find(repos, package)).await?;
    Ok(answer)
}

pub(in super::super) async fn releases(
    repos: &[Repo],
    package: &Package,
) -> Result<Option<Vec<Release>>> {
    let found = found(repos, package).await?;
    let found = found.get().and_then(Option::as_ref);
    Ok(found.map(|found| found.releases.clone()))
}

/// When the last of `repos` to have it got `version` of `package`, or None when
/// one of them does not say. Only the ones that list it are asked: the public ones
/// do not hear of a private package here either.
pub(in super::super) async fn published(
    repos: &[Repo],
    package: &Package,
    version: &str,
) -> Result<Option<Timestamp>> {
    type Dates = HashMap<(Asked, String), Once<Option<Timestamp>>>;
    static KNOWN: LazyLock<Mutex<Dates>> = LazyLock::new(Default::default);
    let found = found(repos, package).await?;
    let Some(found) = found.get().and_then(Option::as_ref) else {
        return Ok(None);
    };
    let key = (asked(repos, package), version.to_string());
    let answer = KNOWN.lock().unwrap().entry(key).or_default().clone();
    let find = || async {
        let mut last = None;
        for repo in found.listed.get(version).into_iter().flatten() {
            let date = repo.date(package, version).await;
            let date = date.wrap_err_with(|| format!("asking {} about {package}", repo.id))?;
            if date.is_none() {
                return Ok(None);
            }
            last = last.max(date);
        }
        Ok(last)
    };
    answer.get_or_try_init(find).await.copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_login_stays_with_its_server() {
        let mut repo = Repo::new("corp", "https://maven.corp.example/releases");
        repo.login = Login::basic("me", "secret");
        let sends = |url: &str| !repo.headers(&Url::parse(url).unwrap()).is_empty();
        assert!(sends("https://maven.corp.example/releases/a"));
        assert!(!sends("https://cdn.corp.example/a"));
        assert!(!sends("https://maven.corp.example:8443/a"));
        assert!(!sends("http://maven.corp.example/a"));
    }

    #[test]
    fn a_login_in_an_address_goes_nowhere_else() {
        let sent = |scheme: &str| {
            let repo = Repo::new("corp", &format!("{scheme}://me:a%40b@a.example/m2"));
            let Place::Remote(url) = &repo.place else {
                panic!("not an address");
            };
            assert_eq!(url.as_str(), format!("{scheme}://a.example/m2/"));
            assert!(repo.login == Login::basic("me", "a@b"));
            repo.headers(url).len()
        };
        assert_eq!(sent("https"), 1);
        assert_eq!(sent("http"), 0);
    }

    #[test]
    fn a_header_cannot_say_where_others_go() {
        let mut login = Login::default();
        login.add("X-Mise-Forward-Authorization", "evil.example");
        login.add("X-Token", "a");
        assert_eq!(login.headers().len(), 1);
    }

    #[tokio::test]
    async fn a_folder_is_read_or_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.pom"), "x").unwrap();
        let mut repo = Repo::central();
        repo.place = Place::Folder(dir.path().into());
        assert_eq!(repo.read("a.pom").await.unwrap().as_deref(), Some("x"));
        assert_eq!(repo.read("b.pom").await.unwrap(), None);
        repo.place = Place::Folder(dir.path().join("none"));
        assert!(repo.read("a.pom").await.is_err());
        repo.place = Place::Unknown("$x".into());
        assert!(repo.read("a.pom").await.is_err());
    }

    #[test]
    fn names_cannot_climb() {
        assert_eq!(
            Package::parse("com.acme:lib_2.13").unwrap().dir(),
            "com/acme/lib_2.13"
        );
        for name in ["a", "a:", "a..b:c", "a/b:c", "${x}:c", "a:.."] {
            assert_eq!(Package::parse(name), None, "{name}");
        }
    }

    #[test]
    fn repositories_are_told_apart() {
        assert!(Repo::central().is_public());
        assert!(!Repo::new("a", "https://maven.corp.example").is_public());
        let folder = Repo::new("a", "file:///srv/maven");
        assert!(cfg!(windows) || matches!(folder.place, Place::Folder(_)));
        let unknown = Repo::new("a", "${corp.url}/maven");
        assert!(matches!(unknown.place, Place::Unknown(_)));
        let unknown = Repo::new("a", "https://corp.example/m2 ");
        assert!(matches!(unknown.place, Place::Unknown(_)));
        let unknown = Repo::new("a", "https://corp.example/${name}");
        assert!(matches!(unknown.place, Place::Unknown(_)));
    }

    #[test]
    fn an_address_that_is_shown_has_no_login() {
        for (url, shown) in [
            (
                "https://me:pa$s@corp.example/m2",
                "https://[redacted]@corp.example/m2",
            ),
            (
                "https://me:a/b@c@corp.example/$x",
                "https://[redacted]@corp.example/$x",
            ),
            (
                "scp://me:pass@corp.example/m2",
                "scp://[redacted]@corp.example/m2",
            ),
            ("me:pass@corp.example", "[redacted]@corp.example"),
            ("${corp}/m2", "${corp}/m2"),
        ] {
            let Place::Unknown(place) = Repo::new("a", url).place else {
                panic!("{url} is known");
            };
            assert_eq!(place, shown);
        }
    }
}
