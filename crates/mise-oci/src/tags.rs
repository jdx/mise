//! Reads a repository's tags without pulling anything, to update references
//! to its images.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use jdx_err::{ContextCompat, Result, WrapErr, bail};
use jiff::Timestamp;
use regex::Regex;
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, LINK};
use serde::Deserialize;

use crate::registry::{AuthSession, Reference};
use mise_util::http::{HTTP, buffer_body, parse_json, redact_error_url};

/// The manifests a tag can name. A registry that is not told a client takes
/// an index can answer with one platform's manifest, which has another digest.
pub const MANIFESTS: &str = "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json";

/// More pages than any repository needs, so a listing that never ends does.
pub const MAX_PAGES: usize = 1000;

/// One page of a registry's answer to `/v2/<name>/tags/list`.
#[derive(Debug, Default, Deserialize)]
pub struct Tags {
    /// A repository without tags has `null` here.
    #[serde(default)]
    tags: Option<Vec<String>>,
    /// Google's registries add what they know about each digest.
    #[serde(default)]
    manifest: BTreeMap<String, Manifest>,
}

#[derive(Debug, Deserialize)]
struct Manifest {
    #[serde(default, rename = "timeUploadedMs")]
    uploaded: Option<String>,
}

impl Tags {
    pub fn names(&self) -> &[String] {
        self.tags.as_deref().unwrap_or_default()
    }

    /// When the registry received the manifest with `digest`, if it says so.
    pub fn uploaded(&self, digest: &str) -> Option<Timestamp> {
        let ms = self.manifest.get(digest)?.uploaded.as_ref()?.parse().ok()?;
        Timestamp::from_millisecond(ms).ok().filter(|_| ms > 0)
    }

    /// Adds the next page of the listing.
    pub fn extend(&mut self, page: Self) {
        self.tags
            .get_or_insert_default()
            .extend(page.tags.unwrap_or_default());
        self.manifest.extend(page.manifest);
    }
}

/// The query of the next page a tag listing's `Link` header names. Only the
/// query is used: the header is the registry's to write, and its host and path
/// must not choose where the next request, with its authorization, goes.
pub fn next_page(headers: &HeaderMap) -> Option<String> {
    // One header can have several links. A comma inside <> is part of a URL.
    static LINKS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"<([^>]*)>((?:\s*;\s*[^\s=;,]+=(?:"(?:\\.|[^"\\])*"|[^\s;,]*))*)"#).unwrap()
    });
    static PARAM: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#";\s*([^\s=;,]+)=(?:"((?:\\.|[^"\\])*)"|([^\s;,]*))"#).unwrap()
    });
    let is_next = |params: &str| {
        PARAM.captures_iter(params).any(|param| {
            let value = param.get(2).or(param.get(3)).map_or("", |v| v.as_str());
            let mut relations = value.split_whitespace();
            param[1].eq_ignore_ascii_case("rel")
                && relations.any(|relation| relation.eq_ignore_ascii_case("next"))
        })
    };
    let links = headers
        .get_all(LINK)
        .iter()
        .filter_map(|link| link.to_str().ok());
    links
        .flat_map(|link| LINKS.captures_iter(link))
        .find(|link| is_next(&link[2]))
        .and_then(|link| Some(link[1].split_once('?')?.1.to_string()))
}

/// A repository on a registry that speaks the OCI distribution API. Requests
/// carry the login `docker login` or `podman login` saved for this registry
/// (see `crate::auth`), or none.
pub struct Repository {
    url: String,
    session: AuthSession,
}

impl Repository {
    /// Whether there is a saved login for `registry`.
    pub fn login_saved(registry: &str) -> bool {
        crate::auth::resolve_credential(registry).is_ok_and(|login| login.is_some())
    }

    pub async fn open(registry: &str, repository: &str) -> Result<Self> {
        let reference = Reference {
            registry: registry.to_string(),
            repository: repository.to_string(),
            tag: String::new(),
        };
        Ok(Self {
            url: format!("{}/v2/{repository}", reference.registry_url()),
            session: AuthSession::new(reference, "pull").await?,
        })
    }

    async fn request(
        &mut self,
        method: reqwest::Method,
        url: &str,
        accept: &str,
    ) -> Result<reqwest::Response> {
        let response = self
            .session
            .send(|auth| {
                let mut request = HTTP
                    .reqwest()?
                    .request(method.clone(), url)
                    .header(ACCEPT, accept);
                if let Some(auth) = auth {
                    request = request.header(AUTHORIZATION, auth);
                }
                Ok(request)
            })
            .await
            .wrap_err_with(|| format!("requesting {url}"))?;
        response
            .error_for_status()
            .map_err(redact_error_url)
            .wrap_err_with(|| format!("requesting {url}"))
    }

    /// The digest of the manifest `tag` names.
    pub async fn digest(&mut self, tag: &str) -> Result<String> {
        let url = format!("{}/manifests/{tag}", self.url);
        let response = self.request(reqwest::Method::HEAD, &url, MANIFESTS).await?;
        let digest = response
            .headers()
            .get("docker-content-digest")
            .wrap_err_with(|| format!("{url} has no digest"))?
            .to_str()?;
        static SHA256: LazyLock<Regex> =
            LazyLock::new(|| Regex::new("^sha256:[0-9a-f]{64}$").unwrap());
        if !SHA256.is_match(digest) {
            bail!("{url} has no SHA-256 digest");
        }
        Ok(digest.to_string())
    }

    /// Every tag of the repository.
    pub async fn tags(&mut self) -> Result<Tags> {
        let mut all = Tags::default();
        let mut query = "n=1000".to_string();
        for _ in 0..MAX_PAGES {
            let url = format!("{}/tags/list?{query}", self.url);
            let response = self
                .request(reqwest::Method::GET, &url, "application/json")
                .await?;
            let next = next_page(response.headers());
            all.extend(parse_json(&buffer_body(response).await?.bytes().await?)?);
            match next {
                Some(next) if next != query => query = next,
                _ => return Ok(all),
            }
        }
        bail!("{}/tags/list has more than {MAX_PAGES} pages", self.url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIGEST: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000000";

    fn link(value: &str) -> HeaderMap {
        [(LINK, value.parse().unwrap())].into_iter().collect()
    }

    #[test]
    fn the_next_page_is_only_a_query() {
        let next = |value| next_page(&link(value));
        assert_eq!(
            next("</v2/app/tags/list?last=1.2&n=2>; rel=\"next\"").as_deref(),
            Some("last=1.2&n=2")
        );
        assert_eq!(
            next("<https://elsewhere.example/steal?last=b>; rel=next").as_deref(),
            Some("last=b")
        );
        assert_eq!(next("</v2/app/tags/list?last=1>; rel=\"prev\""), None);
        assert_eq!(
            next(
                "</v2/app?last=a,b>; rel=\"prev\", </v2/app?last=c,d>; title=\"x, y\"; rel=\"next\""
            )
            .as_deref(),
            Some("last=c,d")
        );
        assert_eq!(
            next("<?last=1>; title=\"a; rel=next;\"; rel=\"prev\", <?last=2>; rel=\"last next\"")
                .as_deref(),
            Some("last=2")
        );
        assert_eq!(
            next(r#"<?last=1>; title="a \"; rel=next; b"; rel="prev", <?last=2>; title="\""; rel="next""#)
                .as_deref(),
            Some("last=2")
        );
        assert_eq!(next("</v2/app/tags/list>; rel=\"next\""), None);
        assert_eq!(next_page(&HeaderMap::new()), None);
    }

    #[test]
    fn upload_times_of_google_registries() {
        let tags: Tags = serde_json::from_value(serde_json::json!({
            "tags": ["1.0"],
            "manifest": {
                DIGEST: {"tag": ["1.0"], "timeUploadedMs": "1577836800000", "timeCreatedMs": "0"},
                "sha256:unknown": {"timeUploadedMs": "0"},
                "sha256:none": {},
            },
        }))
        .unwrap();
        assert_eq!(
            tags.uploaded(DIGEST).unwrap().to_string(),
            "2020-01-01T00:00:00Z"
        );
        assert_eq!(tags.uploaded("sha256:unknown"), None);
        assert_eq!(tags.uploaded("sha256:none"), None);
        assert_eq!(tags.uploaded("sha256:missing"), None);
        let empty: Tags = serde_json::from_str(r#"{"name": "app", "tags": null}"#).unwrap();
        assert!(empty.names().is_empty());
    }

    #[tokio::test]
    async fn reads_every_page_with_the_token_the_registry_asks_for() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();
        let challenge = format!("Bearer realm=\"{}/token\",service=\"{host}\"", server.url());
        server
            .mock("GET", "/v2/")
            .with_status(401)
            .with_header("www-authenticate", &challenge)
            .create_async()
            .await;
        server
            .mock("GET", "/token")
            .match_query(mockito::Matcher::UrlEncoded(
                "scope".into(),
                "repository:team/app:pull".into(),
            ))
            .with_body(r#"{"token": "anonymous"}"#)
            .create_async()
            .await;
        let page = |query: &str, body: &str| {
            (mockito::Matcher::Exact(query.to_string()), body.to_string())
        };
        for ((query, body), next) in [
            (page("n=1000", r#"{"tags": ["1", "2"]}"#), Some("last=2")),
            (page("last=2", r#"{"tags": ["3"]}"#), None),
        ] {
            let mut mock = server
                .mock("GET", "/v2/team/app/tags/list")
                .match_query(query)
                .match_header("authorization", "Bearer anonymous")
                .with_body(body);
            if let Some(next) = next {
                mock = mock.with_header(
                    "link",
                    &format!("<http://elsewhere.invalid/x?{next}>; rel=\"next\""),
                );
            }
            mock.create_async().await;
        }
        server
            .mock("HEAD", "/v2/team/app/manifests/3")
            .match_header("authorization", "Bearer anonymous")
            .with_header("docker-content-digest", DIGEST)
            .create_async()
            .await;
        let mut repository = Repository::open(&host, "team/app").await.unwrap();
        assert_eq!(repository.tags().await.unwrap().names(), ["1", "2", "3"]);
        assert_eq!(repository.digest("3").await.unwrap(), DIGEST);
        let missing = repository.digest("4").await.unwrap_err();
        assert!(format!("{missing:#}").contains("/v2/team/app/manifests/4"));
    }
}
