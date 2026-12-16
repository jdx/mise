//! Resolve literal Docker Hub and GHCR image references. Never evaluate
//! Dockerfile variables or send a registry request to a host from the file.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::LazyLock;

use eyre::{ContextCompat, Result, WrapErr, bail};
use jiff::Timestamp;
use regex::Regex;
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderValue};
use serde::Deserialize;

use super::{Change, DepsUpgrade, Plan, cutoff, files, workflow};
use crate::http::HTTP;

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

// Only advance tags whose format explicitly identifies a numeric series.
// A date suffix stays with its codename. Ubuntu LTS stays on LTS releases.
fn series(tag: &str) -> Option<(&str, Vec<u64>)> {
    let (prefix, numbers) = match tag.rsplit_once('-') {
        Some((name, date)) if date.len() == 8 && !name.is_empty() => (name, date),
        None => ("", tag),
        _ => return None,
    };
    let parts = numbers
        .split('.')
        .map(|part| {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            part.parse().ok()
        })
        .collect::<Option<Vec<_>>>()?;
    Some((prefix, parts))
}

fn newer(name: &str, current: &str, candidate: &str) -> bool {
    let (Some((prefix, old)), Some((other, new))) = (series(current), series(candidate)) else {
        return false;
    };
    let lts = |v: &[u64]| matches!(v, [year, 4] if year % 2 == 0);
    prefix == other
        && old.len() == new.len()
        && new > old
        && !(name == "library/ubuntu" && lts(&old) && !lts(&new))
}

fn eligible(tag: &Tag, deadline: Option<Timestamp>) -> bool {
    tag.digest.is_some()
        && deadline.is_none_or(|cutoff| tag.tag_last_pushed.is_some_and(|date| date <= cutoff))
}

type Resolution = Option<(String, String)>;

async fn hub(name: &str, tag: &str, bump: bool, deadline: Option<Timestamp>) -> Result<Resolution> {
    let repo = name.strip_prefix("docker.io/").unwrap_or(name);
    let repo = if repo.contains('/') {
        repo.to_owned()
    } else {
        format!("library/{repo}")
    };
    let base = format!("https://hub.docker.com/v2/repositories/{repo}/tags/");
    let exact: Tag = HTTP.json(format!("{base}{tag}")).await?;
    let mut best = eligible(&exact, deadline).then_some(exact);
    if bump && let Some((prefix, _)) = series(tag) {
        for page in 1.. {
            // Follow pagination on the same host. Do not fetch a URL supplied by a tag listing.
            let response: Page = HTTP
                .json(format!("{base}?page_size=100&page={page}&name={prefix}"))
                .await?;
            for candidate in response.results {
                let previous = best.as_ref().map_or(tag, |t| t.name.as_str());
                if eligible(&candidate, deadline) && newer(&repo, previous, &candidate.name) {
                    best = Some(candidate);
                }
            }
            if response.next.is_none() {
                break;
            }
        }
    }
    Ok(best.and_then(|t| Some((t.name, t.digest?))))
}

async fn published(repo: &str, digest: &str) -> Option<Timestamp> {
    #[derive(Deserialize)]
    struct Version {
        name: String,
        created_at: Timestamp,
    }
    let (owner, package) = repo.split_once('/')?;
    for kind in ["users", "orgs"] {
        let url = format!(
            "https://api.github.com/{kind}/{owner}/packages/container/{}/versions?per_page=100",
            urlencoding::encode(package)
        );
        let headers = crate::github::get_headers(url.as_str(), "https://api.github.com").ok()?;
        if let Ok(versions) = HTTP
            .json_with_headers::<Vec<Version>, _>(url, &headers)
            .await
        {
            return versions
                .into_iter()
                .find(|v| v.name == digest)
                .map(|v| v.created_at);
        }
    }
    None
}

async fn ghcr(
    repo: &str,
    tag: &str,
    pinned: Option<&str>,
    deadline: Option<Timestamp>,
) -> Result<Resolution> {
    #[derive(Deserialize)]
    struct Token {
        token: String,
    }
    let response: Token = HTTP
        .json(format!(
            "https://ghcr.io/token?scope=repository:{repo}:pull&service=ghcr.io"
        ))
        .await?;
    let mut headers = HeaderMap::new();
    let mut authorization = HeaderValue::from_str(&format!("Bearer {}", response.token))?;
    authorization.set_sensitive(true);
    headers.insert(AUTHORIZATION, authorization);
    headers.insert(ACCEPT,HeaderValue::from_static("application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json"));
    let response = HTTP
        .head_async_with_headers(
            format!("https://ghcr.io/v2/{repo}/manifests/{tag}"),
            &headers,
        )
        .await?;
    let digest = response
        .headers()
        .get("docker-content-digest")
        .wrap_err("missing GHCR digest")?
        .to_str()?;
    if let Some(cutoff) = deadline
        && Some(digest) != pinned
        && published(repo, digest)
            .await
            .is_none_or(|date| date > cutoff)
    {
        return Ok(None);
    }
    Ok(Some((tag.to_owned(), digest.to_owned())))
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct Reference {
    name: String,
    tag: Option<String>,
    digest: Option<String>,
}

impl Reference {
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
        if let Some(repo) = self.name.strip_prefix("ghcr.io/") {
            ghcr(repo, tag, self.digest.as_deref(), cutoff).await
        } else {
            hub(&self.name, tag, bump, cutoff).await
        }
    }
}

struct Image<'a> {
    text: &'a str,
    span: std::ops::Range<usize>,
    reference: Reference,
}

fn references(text: &str, yaml: bool) -> Vec<Image<'_>> {
    static IMAGE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r##"(?mi)^(?:(?P<docker>[ \t]*(?:FROM[ \t]+(?:--platform=[^\s]+[ \t]+)?|#[ \t]*syntax[ \t]*=[ \t]*))|[ \t]+(?:image|container):[ \t]+['"]?)(?P<ref>(?P<name>[a-z0-9][a-z0-9._-]*(?:/[a-z0-9][a-z0-9._-]*)*)(?::(?P<tag>[\w.-]+))?(?:@(?P<digest>sha256:[0-9a-f]{64}))?)(?:['"]?(?:[ \t]+as[ \t]+(?P<stage>[\w.-]+))?[ \t]*(?:#[^\r\n]*)?\r?$)"##
    ).unwrap()
    });
    static STAGE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^[ \t]*FROM[ \t]+(?:--platform=\S+[ \t]+)?\S+[ \t]+AS[ \t]+([\w.-]+)\s*$")
            .unwrap()
    });
    let mut stages = BTreeSet::new();
    let mut results = Vec::new();
    let mut parents = Vec::<(usize, &str)>::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let line = line.trim_end_matches(['\n', '\r']);
        if yaml {
            let content = line.trim_start();
            if content.is_empty() || content.starts_with('#') {
                continue;
            }
            let indent = line.len() - content.len();
            while parents.last().is_some_and(|(n, _)| *n >= indent) {
                parents.pop();
            }
            let Some((key, value)) = content.split_once(':') else {
                continue;
            };
            if value.trim().is_empty() || value.trim_start().starts_with('#') {
                parents.push((indent, key));
                continue;
            }
            // Do not rewrite a step's inputs, environment or script body.
            if !matches!(
                (parents.as_slice(), key),
                ([(_, "jobs"), _], "container")
                    | ([(_, "jobs"), _, (_, "container")], "image")
                    | ([(_, "jobs"), _, (_, "services"), _], "image")
            ) {
                continue;
            }
        }
        let Some(captures) = IMAGE.captures(line) else {
            if !yaml && let Some(stage) = STAGE.captures(line) {
                stages.insert(stage[1].to_ascii_lowercase());
            }
            continue;
        };
        if captures.name("docker").is_some() == yaml {
            continue;
        }
        let name = &captures["name"];
        let skip = name.eq_ignore_ascii_case("scratch")
            || name.bytes().any(|b| b.is_ascii_uppercase())
            || stages.contains(&name.to_ascii_lowercase());
        if let Some(stage) = captures.name("stage") {
            stages.insert(stage.as_str().to_ascii_lowercase());
        }
        if skip
            || name.split_once('/').is_some_and(|(host, _)| {
                (host.contains('.') || host == "localhost")
                    && !matches!(host, "ghcr.io" | "docker.io")
            })
        {
            continue;
        }
        let raw = captures.name("ref").unwrap();
        results.push(Image {
            text: raw.as_str(),
            span: start + raw.start()..start + raw.end(),
            reference: Reference {
                name: name.into(),
                tag: captures.name("tag").map(|m| m.as_str().to_owned()),
                digest: captures.name("digest").map(|m| m.as_str().to_owned()),
            },
        });
    }
    results
}

pub(super) async fn plan(root: &Path, opts: &DepsUpgrade) -> Result<Plan> {
    let mut plan = Plan::default();
    let mut cache = BTreeMap::<Reference, Resolution>::new();
    let cutoff = cutoff(opts)?;
    let mut paths = files(root).collect::<Result<Vec<_>>>()?;
    paths.sort();
    for path in paths {
        if opts.exclude_path.iter().any(|p| path.starts_with(p)) {
            continue;
        }
        let yaml = workflow(&path);
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if !(yaml
            || name == "Dockerfile"
            || name.starts_with("Dockerfile.")
            || name.ends_with(".Dockerfile"))
        {
            continue;
        }
        let text = std::fs::read_to_string(root.join(&path))?;
        let mut next = text.clone();
        for image in references(&text, yaml).into_iter().rev() {
            let r = image.reference;
            if (!opts.package.is_empty() && !r.matches(&opts.package))
                || r.matches(&opts.exclude_package)
            {
                continue;
            }
            let deadline = cutoff.filter(|_| !r.matches(&opts.age_exclude));
            let resolution = match cache.entry(r.clone()) {
                std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::btree_map::Entry::Vacant(e) => e.insert(
                    r.resolve(opts.bump, deadline)
                        .await
                        .wrap_err_with(|| format!("resolving {}", image.text))?,
                ),
            };
            let (to, breaking, deferred) = if let Some((tag, digest)) = resolution {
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
                let to = format!("{}{suffix}@{digest}", r.name);
                if to == image.text {
                    continue;
                }
                let breaking = r
                    .tag
                    .as_deref()
                    .and_then(series)
                    .zip(series(tag))
                    .is_some_and(|((prefix, old), (_, new))| prefix.is_empty() && old[0] != new[0]);
                next.replace_range(image.span, &to);
                (to, breaking, false)
            } else {
                (image.text.to_owned(), false, true)
            };
            plan.changes.push(Change {
                path: path.clone(),
                name: r.name,
                from: image.text.into(),
                to,
                breaking,
                deferred,
            });
        }
        plan.edit(root, &path, text, next);
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_stages_and_dynamic_or_unsupported_registries() {
        let input = "# syntax=docker/dockerfile:1\nFROM ${BASE} AS builder\nFROM builder\nFROM --platform=$P alpine:3.19 AS final\nFROM final\nFROM scratch\nFROM registry.example.com/team/thing:1\n";
        let found = references(input, false);
        assert_eq!(
            found
                .iter()
                .map(|i| &input[i.span.clone()])
                .collect::<Vec<_>>(),
            ["docker/dockerfile:1", "alpine:3.19"]
        );
    }

    #[test]
    fn targets_workflow_jobs_and_services_only() {
        let input = "jobs:\n  checks:\n    container:\n      image: 'alpine:edge'\n    services:\n      db:\n        image: postgres:16\n    steps:\n      - with:\n          image: ignored\n      - run: |\n          container: ignored\n  build:\n    container: ghcr.io/org/app:latest\n";
        assert_eq!(
            references(input, true)
                .iter()
                .map(|i| i.text)
                .collect::<Vec<_>>(),
            ["alpine:edge", "postgres:16", "ghcr.io/org/app:latest"]
        );
    }

    #[test]
    fn preserves_numeric_precision_and_release_series() {
        assert!(newer("library/alpine", "3.9", "3.10"));
        assert!(!newer("library/alpine", "3.9", "3.10.1"));
        assert!(!newer("library/ubuntu", "24.04", "25.04"));
        assert!(newer("library/ubuntu", "24.04", "26.04"));
        assert!(newer("library/ubuntu", "noble-20260101", "noble-20260201"));
        assert!(!newer("library/ubuntu", "noble-20260101", "next-20260201"));
        assert!(!newer("library/alpine", "edge", "latest"));
    }
}
