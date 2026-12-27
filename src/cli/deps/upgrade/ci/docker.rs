//! Resolve literal Docker Hub and GHCR image references. Never evaluate
//! Dockerfile variables or send a registry request to a host from the file.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use async_trait::async_trait;
use eyre::{ContextCompat, Result, WrapErr, bail};
use jiff::Timestamp;
use regex::Regex;
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderValue};
use serde::Deserialize;

use super::super::DepsUpgrade;
use super::super::planner::{Change, Plan, Planner, Takes, cutoff};
use super::{files, workflow};
use crate::http::HTTP;

/// The Docker Hub and GHCR images in Dockerfiles and workflows.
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
        used(root)
    }

    async fn plan(&self, root: &Path, opts: &DepsUpgrade) -> Result<Plan> {
        plan(root, opts).await
    }

    async fn names(&self, root: &Path, opts: &DepsUpgrade) -> Result<BTreeSet<String>> {
        names(root, opts)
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
    // A young tag already pinned to this digest requires no change.
    let unchanged = pinned.is_some() && exact.digest.as_deref() == pinned;
    let mut best = (unchanged || eligible(&exact, deadline)).then_some(exact);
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
        for page in 1.. {
            let Ok(versions) = HTTP
                .json_with_headers::<Vec<Version>, _>(format!("{url}&page={page}"), &headers)
                .await
            else {
                break;
            };
            if let Some(version) = versions.iter().find(|v| v.name == digest) {
                return Some(version.created_at);
            }
            if versions.len() < 100 {
                return None;
            }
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
    /// Whether an update can move it without pinning it to a digest.
    fn moves(&self) -> bool {
        let numeric = self.tag.as_deref().is_some_and(|tag| series(tag).is_some());
        self.digest.is_some() || (numeric && !self.name.starts_with("ghcr.io/"))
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
        if let Some(repo) = self.name.strip_prefix("ghcr.io/") {
            ghcr(repo, tag, self.digest.as_deref(), cutoff).await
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

struct Image<'a> {
    text: &'a str,
    span: std::ops::Range<usize>,
    reference: Reference,
}

fn image(raw: &str, start: usize) -> Option<Image<'_>> {
    static IMAGE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"^(?P<name>[a-z0-9][a-z0-9._-]*(?:/[a-z0-9][a-z0-9._-]*)*)(?::(?P<tag>[A-Za-z0-9_][A-Za-z0-9_.-]*))?(?:@(?P<digest>sha256:[0-9a-f]{64}))?$"
    ).unwrap()
    });
    let caps = IMAGE.captures(raw)?;
    let name = &caps["name"];
    if name.split_once('/').is_some_and(|(host, _)| {
        (host.contains('.') || host == "localhost") && !matches!(host, "ghcr.io" | "docker.io")
    }) {
        return None;
    }
    Some(Image {
        text: raw,
        span: start..start + raw.len(),
        reference: Reference {
            name: name.into(),
            tag: caps.name("tag").map(|m| m.as_str().to_owned()),
            digest: caps.name("digest").map(|m| m.as_str().to_owned()),
        },
    })
}

// Read only the image scalar's original bytes. Parsing the YAML gives flow
// mappings and block mappings the same treatment without reformatting either.
fn workflow_images(text: &str) -> Result<Vec<Image<'_>>> {
    let doc = text.parse::<yaml_edit::Document>()?;
    let Some(jobs) = doc.get("jobs").and_then(|j| j.as_mapping().cloned()) else {
        return Ok(Vec::new());
    };
    let mut results = Vec::new();
    let mut visit = |node: yaml_edit::YamlNode| {
        if !node.is_scalar() {
            return;
        }
        let pos = node.byte_range();
        let start = pos.start as usize;
        let Some(raw) = text.get(start..pos.end as usize) else {
            return;
        };
        let (value, offset) = match raw.as_bytes() {
            [b'\'', .., b'\''] | [b'"', .., b'"'] => (&raw[1..raw.len() - 1], 1),
            _ => (raw, 0),
        };
        if let Some(found) = image(value, start + offset) {
            results.push(found);
        }
    };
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
    results.sort_by_key(|i| i.span.start);
    Ok(results)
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

/// The workflows and Dockerfiles the update reads, and whether each is a workflow.
fn image_files(root: &Path, exclude_path: &[PathBuf]) -> Result<Vec<(PathBuf, bool)>> {
    let mut paths = files(root, false).collect::<Result<Vec<_>>>()?;
    paths.sort();
    Ok(paths
        .into_iter()
        .filter(|path| {
            !exclude_path
                .iter()
                .any(|p| path.starts_with(p.strip_prefix(".").unwrap_or(p)))
        })
        .filter_map(|path| {
            let yaml = workflow(&path);
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            (yaml
                || name == "Dockerfile"
                || name.starts_with("Dockerfile.")
                || name.ends_with(".Dockerfile"))
            .then_some((path, yaml))
        })
        .collect())
}

/// Whether a file at `root` references an image an update can move while it
/// keeps its tag: one with a digest, or a numeric tag on Docker Hub.
fn used(root: &Path) -> Result<bool> {
    for (path, yaml) in image_files(root, &[])? {
        let text = std::fs::read_to_string(root.join(&path))?;
        let references = if yaml {
            workflow_images(&text).wrap_err_with(|| format!("reading {}", path.display()))?
        } else {
            dockerfile_images(&text)
        };
        if references.iter().any(|image| image.reference.moves()) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The names of the images the files reference, read without resolving any.
fn names(root: &Path, opts: &DepsUpgrade) -> Result<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    for (path, yaml) in image_files(root, &opts.exclude_path)? {
        let text = std::fs::read_to_string(root.join(&path))?;
        let references = if yaml {
            workflow_images(&text).wrap_err_with(|| format!("reading {}", path.display()))?
        } else {
            dockerfile_images(&text)
        };
        names.extend(references.into_iter().map(|image| image.reference.name));
    }
    Ok(names)
}

async fn plan(root: &Path, opts: &DepsUpgrade) -> Result<Plan> {
    let mut plan = Plan::default();
    let mut cache = BTreeMap::<Reference, Resolution>::new();
    let cutoff = cutoff(opts)?;
    for (path, yaml) in image_files(root, &opts.exclude_path)? {
        let text = std::fs::read_to_string(root.join(&path))?;
        let mut next = text.clone();
        let references = if yaml {
            workflow_images(&text).wrap_err_with(|| format!("reading {}", path.display()))?
        } else {
            dockerfile_images(&text)
        };
        for image in references.into_iter().rev() {
            let r = image.reference;
            if (!opts.package.is_empty() && !r.matches(&opts.package))
                || r.matches(&opts.exclude_package)
                || (opts.keep_tags && !r.moves())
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
                let to = match opts.keep_tags && r.digest.is_none() {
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
                    .is_some_and(|((prefix, old), (_, new))| prefix.is_empty() && old[0] != new[0]);
                next.replace_range(image.span, &to);
                (to, breaking, false)
            } else {
                (image.text.to_owned(), false, true)
            };
            let shown = (shown(&r.name, image.text), shown(&r.name, &to));
            plan.changes.push(Change {
                path: path.clone(),
                name: r.name,
                from: image.text.into(),
                to,
                breaking,
                deferred,
                shown: Some(shown),
                release: None,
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
        let found = dockerfile_images(input);
        assert_eq!(
            found
                .iter()
                .map(|i| &input[i.span.clone()])
                .collect::<Vec<_>>(),
            ["docker/dockerfile:1", "alpine:3.19"]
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
        assert!(!moves("ghcr.io/org/app:1.2"));
    }

    #[test]
    fn targets_workflow_jobs_and_services_only() {
        let input = "jobs:\n  checks:\n    container:\n      image: 'alpine:edge'\n    services:\n      db:\n        image: postgres:16\n    steps:\n      - with:\n          image: ignored\n      - run: |\n          container: ignored\n  build:\n    container: ghcr.io/org/app:latest\n";
        assert_eq!(
            workflow_images(input)
                .unwrap()
                .iter()
                .map(|i| i.text)
                .collect::<Vec<_>>(),
            ["alpine:edge", "postgres:16", "ghcr.io/org/app:latest"]
        );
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
        assert!(newer("library/ubuntu", "24.04", "26.04"));
        assert!(newer("library/ubuntu", "noble-20260101", "noble-20260201"));
        assert!(!newer("library/ubuntu", "noble-20260101", "next-20260201"));
        assert!(!newer("library/alpine", "edge", "latest"));
    }
}
