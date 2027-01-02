//! What a tool installed from a packslip declares beyond its executables.
//!
//! The backend keeps the verified statement beside each install. This
//! module reads it back and turns the `resources` it lists into things
//! mise can hand a shell: a completion script for whichever version of the
//! tool is active, from the most verifiable source the vendor offered.

pub mod completions;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use itertools::Itertools;
use jdx_err::{Result, WrapErr, bail, err};
use packslip::model::{Artifact, Resource, ResourceSource, Statement, resource_fits};
use packslip::{ResourceFile, ResourceFiles};
use reqwest::header::HeaderMap;

use crate::backend::packslip::{
    STATEMENT_FILE, is_safe_relative, locate_dir_in_install, locate_in_install, selected_artifact,
};
use crate::backend::{Backend, MISE_BINS_DIR};
use crate::cmd::CmdLineRunner;
use crate::config::{Config, Settings};
use crate::file;
use crate::github::{self, ReleaseAssetLookup};
use crate::http::{DownloadOptions, HTTP, HTTP_FETCH};
use crate::skills::{DeclaredSkills, MissingSkill, SYNC_STATE, Skill};
use crate::tool_completions::{Lookup, Script};
use crate::toolset::{ToolVersion, Toolset};
use crate::ui::progress_report::SingleReport;

/// Resources fetched from outside the artifact live here in the install.
pub(crate) const RESOURCES_DIR: &str = ".mise-packslip";
pub(crate) const MANPAGES_DIR: &str = "man";
/// A Packslip install whose executable completed but declared skills did not.
/// This is distinct from mise's generic incomplete marker, which can represent
/// any interrupted install and must never be repaired as if it were skills-only.
pub(crate) const SKILLS_INCOMPLETE_FILE: &str = "skills-incomplete";

/// The statement kept beside an install, if the tool came from a packslip.
pub(crate) fn statement(install_path: &Path) -> Result<Option<Statement>> {
    let path = install_path.join(STATEMENT_FILE);
    // One that cannot be looked at is an error: the install may well have it.
    match path.metadata() {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Ok(None),
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(err) => return Err(err).wrap_err_with(|| format!("reading {}", path.display())),
    }
    let text = file::read_to_string(&path)?;
    let statement: Statement =
        serde_json::from_str(&text).wrap_err_with(|| format!("reading {}", path.display()))?;
    statement
        .validate()
        .wrap_err_with(|| format!("{} is not a valid packslip statement", path.display()))?;
    Ok(Some(statement))
}

/// Where a resource's file is inside the install, if it is there: in the
/// unpacked artifact, or where [`fetch_files`] put it.
pub(crate) fn resource_path(install_path: &Path, resource: &Resource) -> Option<PathBuf> {
    let fetched = |sub: &str, rel: &str| {
        Some(install_path.join(RESOURCES_DIR).join(sub).join(rel)).filter(|p| p.is_file())
    };
    match resource.source()? {
        ResourceSource::Archive => locate_in_install(install_path, resource.archive.as_deref()?),
        ResourceSource::Asset => fetched("assets", asset_name(resource)?),
        ResourceSource::Repo => fetched("repo", repo_path(resource)?),
        ResourceSource::Exec => None,
    }
}

/// The asset an entry names, if it is a plain file name. A verified
/// statement is still the vendor's data: nothing in it may name a path
/// outside the install.
fn asset_name(resource: &Resource) -> Option<&str> {
    resource
        .asset
        .as_deref()
        .filter(|name| file::is_plain_file_name(name))
}

/// The repository path an entry names, if it is safe to join.
fn repo_path(resource: &Resource) -> Option<&str> {
    resource.repo.as_deref().filter(|rel| is_safe_relative(rel))
}

/// The name of a skill, if it is a plain file name and not the file
/// `sync_skills` keeps its own state in.
fn skill_name(resource: &Resource) -> Option<&str> {
    resource
        .name
        .as_deref()
        .filter(|name| file::is_plain_file_name(name) && *name != SYNC_STATE)
}

/// Where a directory resource, a skill, is inside the install, if it is
/// there: in the unpacked artifact, or where [`fetch_files`] put it.
pub(crate) fn resource_dir(install_path: &Path, resource: &Resource) -> Option<PathBuf> {
    let fetched = |sub: &str, rel: &str| {
        Some(install_path.join(RESOURCES_DIR).join(sub).join(rel)).filter(|p| p.is_dir())
    };
    let dir = match resource.source()? {
        ResourceSource::Archive => {
            locate_dir_in_install(install_path, resource.archive.as_deref()?)
        }
        ResourceSource::Asset | ResourceSource::Exec => fetched("skills", skill_name(resource)?),
        ResourceSource::Repo => fetched("repo", repo_path(resource)?),
    }?;
    // A directory without SKILL.md is not a skill. Fetching already treats
    // one as unfinished, and a directory an interrupted attempt left behind
    // must not pass for the skill and hide the sources below it.
    dir.join("SKILL.md").is_file().then_some(dir)
}

/// The `owner/repo` of a release built from a github.com repository.
fn github_repo(statement: &Statement) -> Option<String> {
    let repo = statement.predicate.source.as_ref()?.repo.as_str();
    let path = repo
        .trim_end_matches('/')
        .trim_end_matches(".git")
        .strip_prefix("https://github.com/")?;
    (path.matches('/').count() == 1).then(|| path.to_string())
}

/// Where to fetch a repository file at the release's commit, and with what
/// headers, for the forges mise knows how to read. GitHub goes through its
/// raw-content CDN rather than the contents API, whose rate limit is the
/// first thing to fail for users without a token: a token still applies to a
/// private repository there, and a missing file is a 404 rather than a login
/// page. GitLab's raw URL serves public repositories.
/// `Ok(None)` means the forge is one mise cannot read repository files from.
/// An `Err` is a real failure — a malformed token, say — and must not be
/// reported as an unsupported forge.
pub(crate) fn repo_file_request(
    statement: &Statement,
    rel: &str,
) -> Result<Option<(String, HeaderMap)>> {
    let Some(source) = statement.predicate.source.as_ref() else {
        return Ok(None);
    };
    let Some(commit) = source.commit.as_deref() else {
        return Ok(None);
    };
    let repo = source.repo.trim_end_matches('/').trim_end_matches(".git");
    let rel = url_path(rel);
    if let Some(path) = repo.strip_prefix("https://github.com/") {
        let url = format!("https://raw.githubusercontent.com/{path}/{commit}/{rel}");
        let headers = github::get_headers(&url, github::API_URL)?;
        Ok(Some((url, headers)))
    } else {
        Ok(repo.strip_prefix("https://gitlab.com/").map(|path| {
            (
                format!("https://gitlab.com/{path}/-/raw/{commit}/{rel}"),
                HeaderMap::new(),
            )
        }))
    }
}

/// A repository path as URL path segments: each segment percent-encoded,
/// so a `?` or `#` in a name cannot rewrite the query or fragment and
/// reach past the commit the URL pins.
pub(crate) fn url_path(rel: &str) -> String {
    rel.split('/')
        .map(|segment| urlencoding::encode(segment).into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

fn headers_for(url: &str) -> Result<HeaderMap> {
    if url.starts_with("https://github.com/")
        || url.starts_with("https://api.github.com/")
        || url.starts_with("https://raw.githubusercontent.com/")
    {
        github::get_headers(url, github::API_URL)
    } else {
        Ok(HeaderMap::new())
    }
}

/// Why a file a packslip names could not be fetched where it says it is.
enum Unreachable {
    /// The request failed outright — for a private repository, the 404 GitHub
    /// answers a browser-facing release URL with.
    Failed(jdx_err::Report),
    /// The request succeeded and GitHub returned its sign-in page instead of
    /// the file, which is the other way it refuses a private release.
    SignIn,
}

impl Unreachable {
    fn into_error(self, url: &str) -> jdx_err::Report {
        match self {
            Self::Failed(err) => err,
            Self::SignIn => err!(
                "GitHub answered {url} with its sign-in page instead of the file, so the token mise is using cannot read that repository"
            ),
        }
    }
}

/// The authenticated endpoint to retry an unreachable GitHub download through.
///
/// A packslip carries the browser-facing URL of every file it signs, and GitHub
/// refuses those for a private repository no matter which token is sent, so the
/// asset has to be fetched from its API endpoint instead — and only the release
/// metadata knows that endpoint. The lookup runs after the browser URL has
/// already failed, so a public install still makes the one request it makes
/// today and a private one pays a single extra release read rather than being
/// unusable. It is not conditioned on the status code: the fetch did not
/// produce the file either way, and a private repository's refusal is
/// indistinguishable from a real 404 without asking GitHub.
///
/// Authentication stays transport-only. Nothing here decides what gets
/// installed: the signature, project identity, and digest checks all run
/// afterwards over the bytes that arrive, so an asset that no longer matches
/// what was signed is still refused.
///
/// When there is nothing to retry, the error says why. Where the browser URL
/// failed with an error that would pass, GitHub is asked again without mise's
/// cache: if its release does not carry the file, the file is missing, and
/// waiting does not bring it.
async fn retry_url(url: &str, reason: Unreachable) -> Result<String> {
    let api_url = match github::release_asset_api_url(url, false).await {
        Some(api_url) => api_url,
        None => {
            let lookup = match &reason {
                Unreachable::Failed(err) if crate::http::is_unavailable(err) => {
                    github::recheck_release_asset(url).await
                }
                _ => ReleaseAssetLookup::Unknown,
            };
            match lookup {
                ReleaseAssetLookup::Found(api_url) => api_url,
                ReleaseAssetLookup::Absent => bail!("the GitHub release has no file at {url}"),
                ReleaseAssetLookup::Unknown => return Err(reason.into_error(url)),
            }
        }
    };
    match &reason {
        Unreachable::Failed(err) => {
            debug!("{url} could not be fetched ({err}), retrying at {api_url}")
        }
        Unreachable::SignIn => debug!("{url} served a sign-in page, retrying at {api_url}"),
    }
    Ok(api_url)
}

/// Whether GitHub served its sign-in page at a release URL rather than the file.
///
/// A private repository usually answers a browser-facing release URL with 404,
/// but it can also return the sign-in page with a 200. A packslip names sigstore
/// documents and binary artifacts, never an HTML document, so a page arriving
/// from a release URL is always the refusal and never the file.
fn is_sign_in_page(url: &str, body: &[u8]) -> bool {
    if github::release_asset_from_url(url).is_none() {
        return false;
    }
    let head = &body[..body.len().min(512)];
    let head = String::from_utf8_lossy(head);
    let head = head
        .trim_start_matches('\u{feff}')
        .trim_start()
        .to_ascii_lowercase();
    head.starts_with("<!doctype html") || head.starts_with("<html")
}

/// The same check against a file that has just been downloaded. A file mise
/// cannot read back is left to the digest check that follows.
fn downloaded_sign_in_page(url: &str, dest: &Path) -> bool {
    use std::io::Read;
    if github::release_asset_from_url(url).is_none() {
        return false;
    }
    let mut head = [0u8; 512];
    let Ok(mut file) = std::fs::File::open(dest) else {
        return false;
    };
    let Ok(read) = file.read(&mut head) else {
        return false;
    };
    is_sign_in_page(url, &head[..read])
}

/// Most bytes a packslip manifest may hold. It is read whole into memory
/// before anything has verified it, and a genuine one is a few tens of KiB.
pub(crate) const MAX_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;

/// Download a file a packslip names, falling back to the authenticated GitHub
/// release-asset endpoint when its browser URL is unreachable. See [`retry_url`].
/// With `max_bytes`, the download fails once more than that has arrived.
pub(crate) async fn download_file(
    url: &str,
    dest: &Path,
    pin: Option<&str>,
    pr: Option<&dyn SingleReport>,
    max_bytes: Option<u64>,
) -> Result<()> {
    let options = DownloadOptions {
        max_bytes,
        max_retries: github::release_asset_from_url(url).map(|_| github::BROWSER_ASSET_MAX_RETRIES),
        ..Default::default()
    };
    let reason = match HTTP
        .download_file_linked_with_options(url, dest, &headers_for(url)?, pin, pr, options)
        .await
    {
        Ok(_) if !downloaded_sign_in_page(url, dest) => return Ok(()),
        Ok(_) => Unreachable::SignIn,
        Err(err) => Unreachable::Failed(err),
    };
    let api_url = retry_url(url, reason).await?;
    HTTP.download_file_linked_with_options(
        &api_url,
        dest,
        &headers_for(&api_url)?,
        pin,
        pr,
        DownloadOptions {
            max_retries: None,
            ..options
        },
    )
    .await
    .map(|_| ())
}

/// Fetch a document a packslip names — a manifest or a signed release list —
/// with the same fallback [`download_file`] uses. It fails once more than
/// [`MAX_MANIFEST_BYTES`] has arrived.
pub(crate) async fn fetch_text(url: &str) -> Result<String> {
    let mut request = HTTP_FETCH
        .get_text_request(url)
        .headers(&headers_for(url)?)
        .max_bytes(MAX_MANIFEST_BYTES as usize);
    if github::release_asset_from_url(url).is_some() {
        request = request.max_retries(github::BROWSER_ASSET_MAX_RETRIES);
    }
    let reason = match request.send().await {
        Ok(text) if !is_sign_in_page(url, text.as_bytes()) => return Ok(text),
        Ok(_) => Unreachable::SignIn,
        Err(err) => Unreachable::Failed(err),
    };
    let api_url = retry_url(url, reason).await?;
    HTTP_FETCH
        .get_text_request(&api_url)
        .headers(&headers_for(&api_url)?)
        .max_bytes(MAX_MANIFEST_BYTES as usize)
        .send()
        .await
}

/// Fetch the files the statement sources from separate release assets and
/// from the source repository, so they are on disk before a shell asks for
/// one. An asset must match the digest the statement signed; a repository
/// file is pinned by the commit it is fetched at, and a skill's files are held
/// to their signed digests too where the statement lists them. `signed` is the
/// payload `statement` was read from, when it is at hand: `Statement` itself
/// leaves those digests out.
pub(crate) async fn fetch_files(
    tv: &ToolVersion,
    statement: &Statement,
    signed: Option<&[u8]>,
    artifact: Option<&Artifact>,
    pr: &dyn SingleReport,
) -> Result<()> {
    let fetched = fetch_files_inner(tv, statement, signed, artifact, pr, false).await?;
    let install_path = tv.install_path();
    note_unavailable_skills(&install_path, &fetched.unavailable_skills)?;
    // Kept until no skill is left to fetch, whatever a retry came to: one
    // without it would take the listed files unchecked.
    let kept = install_path.join(RESOURCES_DIR).join(SIGNED_PAYLOAD_FILE);
    match signed {
        Some(signed) if fetched.lists_still_needed => {
            // Replaced whole, and only when it changes: it is the one copy, and
            // a retry that stops halfway must not leave a part of it.
            if (Settings::get().skills.fetch || kept.exists())
                && std::fs::read(&kept).ok().as_deref() != Some(signed)
            {
                file::create_dir_all(install_path.join(RESOURCES_DIR))?;
                file::write_atomic(&kept, signed)?;
            }
        }
        _ if kept.exists() => file::remove_file(kept)?,
        _ => {}
    }
    mark_fallback(&tv.install_path(), fetched.from_first_sources)
}

/// The payload of a packslip that lists a skill's files, kept in
/// [`RESOURCES_DIR`] while any skill is still to be fetched, as after an
/// outage: the install's own statement does not hold the digests a retry must
/// check against.
const SIGNED_PAYLOAD_FILE: &str = "signed-statement.json";

/// The repository files an install leaves out because the packslip lists the
/// files of the skill they are in, kept in [`RESOURCES_DIR`]: without it, one
/// of them looks the same as a file that could not be fetched. `mise lock` and
/// an install write the same list, so it is part of the tree they record.
const LEFT_OUT_FILE: &str = "left-out.json";

fn left_out_files(install_path: &Path) -> std::collections::BTreeSet<String> {
    std::fs::read(install_path.join(RESOURCES_DIR).join(LEFT_OUT_FILE))
        .ok()
        .and_then(|list| serde_json::from_slice(&list).ok())
        .unwrap_or_default()
}

/// The payload an install with a missing skill kept, for [`fetch_files`].
pub(crate) fn kept_payload(install_path: &Path) -> Result<Option<Vec<u8>>> {
    let path = install_path.join(RESOURCES_DIR).join(SIGNED_PAYLOAD_FILE);
    match std::fs::read(&path) {
        Ok(payload) => Ok(Some(payload)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).wrap_err_with(|| format!("reading {}", path.display())),
    }
}

/// For `install_tree_complete`: an install with a fallback skill is not a
/// baseline. Failing closed: an install that cannot say so is an error, not
/// a baseline.
fn mark_fallback(install_path: &Path, from_first_sources: bool) -> Result<()> {
    if from_first_sources {
        return Ok(());
    }
    file::write(install_path.join(FALLBACK_FILE), "")
        .wrap_err("cannot mark the install as using a fallback skill source")
}

/// Written in an install where a skill came from a lower source than its
/// first, which failed: its files are not what a lock made with the first
/// source records.
pub(crate) const FALLBACK_FILE: &str = ".mise-packslip-fallback";

/// Like [`fetch_files`], and says whether everything the statement sources
/// from outside the artifact is on disk when it ends: a source that failed
/// does not count when a later one supplied the file or skill, as an install
/// takes it. A skill a setting leaves out does not count either: the settings
/// are part of the tree's identity.
/// It is for `mise lock`, which does not run the unpacked tool: a skill the
/// install would generate by running it is an error here.
pub(crate) async fn fetch_files_complete(
    tv: &ToolVersion,
    statement: &Statement,
    signed: &[u8],
    artifact: Option<&Artifact>,
    pr: &dyn SingleReport,
) -> Result<bool> {
    let fetched = fetch_files_inner(tv, statement, Some(signed), artifact, pr, true).await?;
    Ok(fetched.from_first_sources && fetched_resources_present(tv, statement, artifact))
}

/// What fetching the files of an install came to.
struct Fetched {
    /// Every skill came from the first of its sources that applies here.
    from_first_sources: bool,
    /// Skills still missing only because their sources could not be reached:
    /// each source that was tried failed that way, so a later try can succeed.
    unavailable_skills: std::collections::BTreeSet<String>,
    /// The packslip lists the files of a skill, and a later install would fetch
    /// something again: a skill is missing, or is there only from a fallback.
    lists_still_needed: bool,
}

/// One try at a skill's source.
struct SkillAttempt {
    index: usize,
    /// The source could not be reached, as opposed to answering that the
    /// skill is missing or serving the wrong thing.
    unavailable: bool,
}

async fn fetch_files_inner(
    tv: &ToolVersion,
    statement: &Statement,
    signed: Option<&[u8]>,
    artifact: Option<&Artifact>,
    pr: &dyn SingleReport,
    for_lock: bool,
) -> Result<Fetched> {
    let signed_files = match signed {
        Some(signed) => ResourceFiles::read(signed)?,
        None => ResourceFiles::default(),
    };
    let base = tv.install_path().join(RESOURCES_DIR);
    let fetch_skills = Settings::get().skills.fetch;
    let mut resources = selected_resources(statement, artifact);
    resources.sort_by_key(|r| match r.source() {
        Some(ResourceSource::Archive) => 0,
        Some(ResourceSource::Asset) => 1,
        Some(ResourceSource::Repo) => 2,
        Some(ResourceSource::Exec) => 3,
        None => 4,
    });
    // Whether every skill came from the first of its sources that applies
    // here. Judged by what each source did, not by files: sources of a skill
    // unpack into one directory.
    let run_exec = Settings::get().packslip.exec;
    let mut first_of = std::collections::BTreeMap::new();
    for (index, resource) in resources.iter().enumerate() {
        if resource.kind == "skill"
            && let Some(name) = skill_name(resource)
            && (run_exec || !matches!(resource.source(), Some(ResourceSource::Exec)))
        {
            first_of.entry(name).or_insert(index);
        }
    }
    let listed_skills: Vec<(&str, &[ResourceFile])> = resources
        .iter()
        .filter_map(|r| Some((repo_path(r)?, signed_files.of(statement, r)?)))
        .collect();
    // A retry without the payload still leaves out what the install did.
    let mut left_out = match signed {
        Some(_) => std::collections::BTreeSet::new(),
        None => left_out_files(&tv.install_path()),
    };
    let mut from_first_sources = true;
    let mut attempted: Option<SkillAttempt> = None;
    let mut failed: Vec<SkillAttempt> = vec![];
    for (index, resource) in resources.iter().copied().enumerate() {
        if let Some(done) = attempted.take() {
            note_skill_source(
                &resources,
                done,
                &first_of,
                &tv.install_path(),
                &mut from_first_sources,
                &mut failed,
            );
        }
        // Sources are alternatives, not a set to collect: once a higher
        // source has the skill on disk, the ones below it are not fetched
        // and, in particular, a shipped skill never runs the tool.
        if resource.kind == "skill"
            && resources[..index].iter().any(|higher| {
                higher.kind == "skill"
                    && skill_name(higher) == skill_name(resource)
                    && resource_dir(&tv.install_path(), higher).is_some()
            })
        {
            continue;
        }
        // An entry scoped to another platform is not for this install.
        if let Some(artifact) = artifact
            && !resource_fits(resource, artifact)
        {
            continue;
        }
        if resource.kind == "skill" && !fetch_skills {
            debug!(
                "{}: skills are not fetched (skills.fetch is off)",
                tv.style()
            );
            continue;
        }
        if resource.kind == "skill" {
            attempted = Some(SkillAttempt {
                index,
                unavailable: false,
            });
        }
        match resource.source() {
            Some(ResourceSource::Asset) => {
                let Some(name) = asset_name(resource) else {
                    warn!(
                        "{}: the packslip names an asset {:?}, which is not a plain file name",
                        tv.style(),
                        resource.asset.as_deref().unwrap_or_default()
                    );
                    continue;
                };
                let dest = base.join("assets").join(name);
                let expected = statement.digest_of(name);
                // A run that stopped between downloading and checking leaves a
                // file nothing has verified, so one that is already here is
                // held to the signed digest too, and fetched again if it fails.
                if dest.exists()
                    && !packslip::digest_file(&dest)
                        .is_ok_and(|(actual, _)| expected == Some(actual.as_str()))
                {
                    file::remove_all(&dest)?;
                }
                if !dest.exists() {
                    let Some(url) = &resource.url else {
                        warn!("{}: asset {name} has no download URL", tv.style());
                        continue;
                    };
                    pr.set_message(format!("fetch {name}"));
                    file::create_dir_all(dest.parent().unwrap_or(&base))?;
                    // The tool is installed by now and the asset is an extra:
                    // one that cannot be fetched is reported, not fatal. One
                    // that arrives with the wrong digest is another matter.
                    let signed = expected.map(|sha256| format!("sha256:{sha256}"));
                    if let Err(err) =
                        download_file(url, &dest, signed.as_deref(), Some(pr), None).await
                    {
                        let _ = file::remove_all(&dest);
                        if let Some(attempt) = &mut attempted {
                            attempt.unavailable = crate::http::is_unavailable(&err);
                        }
                        warn!("{}: could not fetch {name}: {err}", tv.style());
                        continue;
                    }
                    let (actual, _) = packslip::digest_file(&dest)?;
                    if expected != Some(actual.as_str()) {
                        let _ = file::remove_all(&dest);
                        bail!(
                            "{name}: sha256 is {actual}, the packslip says {}",
                            expected.unwrap_or("it is not a subject")
                        );
                    }
                }
                // The archive and the unpacked skill are separate: an archive
                // left by an earlier attempt still needs unpacking.
                if resource.kind == "skill"
                    && let Some(skill) = skill_name(resource)
                {
                    let dir = base.join("skills").join(skill);
                    // Like the other skill sources: a skill that cannot be
                    // unpacked is reported, and the tool still installs. The
                    // digest check above stays fatal.
                    if !dir.join("SKILL.md").is_file()
                        && let Err(err) = unpack_skill(&dest, &dir, pr)
                    {
                        warn!("{}: could not unpack skill {skill}: {err}", tv.style());
                    }
                }
            }
            Some(ResourceSource::Repo) if resource.kind == "skill" => {
                let commit = statement
                    .predicate
                    .source
                    .as_ref()
                    .and_then(|s| s.commit.as_deref());
                let (Some(rel), Some(commit)) = (repo_path(resource), commit) else {
                    warn!(
                        "{}: skill {:?} in the source repository is not pinned by a commit, or its path is not safe to fetch",
                        tv.style(),
                        resource.repo.as_deref().unwrap_or_default()
                    );
                    continue;
                };
                let dest = base.join("repo").join(rel);
                // A finished skill holds SKILL.md; a bare directory may be
                // no more than a parent that fetching a file created. One whose
                // files the packslip lists is held to them here too, since a
                // resource of its own can be a file in this directory.
                let listed = signed_files.of(statement, resource);
                if dest.join("SKILL.md").is_file() {
                    if listed.is_none()
                        || check_signed_skills(&dest, rel, &listed_skills, false).is_ok()
                    {
                        continue;
                    }
                    file::remove_all(&dest)?;
                }
                let Some(repo) = github_repo(statement) else {
                    warn!(
                        "{}: skill {rel} lives in the source repository, which mise can only read on github.com",
                        tv.style()
                    );
                    continue;
                };
                // Built beside its final place and moved there whole, so a
                // half-fetched skill never passes for a finished one.
                let fetched = match staging_dir(&dest) {
                    Ok(staging) => {
                        let source = RepoCommit::github(&repo, commit);
                        // mise-versions may leave out a skill inside this
                        // one, which has to be there: its place is replaced.
                        let check_mirrored =
                            |dir: &Path| check_signed_skills(dir, rel, &listed_skills, true);
                        // Only a skill whose files are signed can be checked.
                        let checked: Option<SkillCheck> =
                            listed.is_some().then_some(&check_mirrored as SkillCheck);
                        let built = fetch_skill_dir(source, rel, &staging, pr, checked)
                            .await
                            // This replaces the skills inside it too.
                            .and_then(|()| {
                                check_signed_skills(&staging, rel, &listed_skills, false)
                            });
                        into_place(&staging, &dest, built)
                    }
                    Err(err) => Err(err),
                };
                if let Err(err) = fetched {
                    // As for an asset: files that arrive with the wrong digest
                    // are not a failed fetch.
                    if err.is::<WrongSkillFile>() {
                        return Err(err.wrap_err(format!(
                            "skill {rel} from the source repository does not match the packslip"
                        )));
                    }
                    if let Some(attempt) = &mut attempted {
                        attempt.unavailable = crate::http::is_unavailable(&err);
                    }
                    warn!(
                        "{}: could not fetch skill {rel} from the source repository: {err}",
                        tv.style()
                    );
                }
            }
            Some(ResourceSource::Exec) if resource.kind == "skill" => {
                let Some(skill) = skill_name(resource) else {
                    continue;
                };
                let dir = base.join("skills").join(skill);
                if dir.join("SKILL.md").is_file() {
                    continue;
                }
                if !Settings::get().packslip.exec {
                    debug!(
                        "{}: skill {skill} is generated by running the tool; packslip.exec is off",
                        tv.style()
                    );
                    continue;
                }
                let Some((program, args)) = resource.exec.split_first() else {
                    continue;
                };
                if for_lock {
                    // The binary here can be another platform's or a stand-in.
                    bail!(
                        "skill {skill} is generated by running the tool, which mise lock does not do"
                    );
                }
                let Some(path) = installed_bin(&tv.install_path(), program) else {
                    warn!(
                        "{}: skill {skill} is generated by {program}, which the install does not hold",
                        tv.style()
                    );
                    continue;
                };
                pr.set_message(format!("generate skill {skill}"));
                let generated = match run_resource_command(
                    &path,
                    args,
                    &resource.env,
                    &tv.install_path(),
                    std::time::Duration::from_secs(5),
                )
                .await
                {
                    // Written beside its place and moved whole, like a fetched skill.
                    Ok(text) => staging_dir(&dir).and_then(|staging| {
                        let written = file::write(staging.join("SKILL.md"), text);
                        into_place(&staging, &dir, written)
                    }),
                    Err(err) => Err(err),
                };
                if let Err(err) = generated {
                    warn!("{}: could not generate skill {skill}: {err}", tv.style());
                }
            }
            Some(ResourceSource::Repo) => {
                let Some(rel) = repo_path(resource) else {
                    warn!(
                        "{}: the packslip names a repository path {:?}, which is not safe to fetch",
                        tv.style(),
                        resource.repo.as_deref().unwrap_or_default()
                    );
                    continue;
                };
                let dest = base.join("repo").join(rel);
                let in_skill = in_listed_skill(rel, &listed_skills);
                // A directory is not the file, but is nothing to fetch over. In
                // a listed skill it is still recorded below.
                if dest.is_file() || left_out.contains(rel) || (dest.exists() && in_skill.is_none())
                {
                    continue;
                }
                let Some((url, headers)) = repo_file_request(statement, rel)? else {
                    warn!(
                        "{}: {rel} comes from the source repository, which mise cannot read files from",
                        tv.style()
                    );
                    continue;
                };
                // Agents read a skill's directory, so nothing goes into one that
                // its signed list does not name. SKILL.md comes only with the
                // whole skill, since it marks the skill as finished.
                let expected = match in_skill {
                    Some((_, None)) => {
                        warn!(
                            "{}: {rel} is in a skill's directory, but the packslip does not list it there",
                            tv.style()
                        );
                        left_out.insert(rel.to_string());
                        continue;
                    }
                    Some(("SKILL.md", _)) => {
                        left_out.insert(rel.to_string());
                        continue;
                    }
                    Some((_, file)) => file,
                    None => None,
                };
                pr.set_message(format!("fetch {rel}"));
                file::create_dir_all(dest.parent().unwrap_or(&base))?;
                if let Err(err) = HTTP
                    .download_file_with_headers(&url, &dest, &headers, Some(pr))
                    .await
                {
                    warn!(
                        "{}: could not fetch {rel} from the source repository: {err}",
                        tv.style()
                    );
                } else if let Some(expected) = expected
                    && let Err(err) = check_skill_file(&dest, expected)
                {
                    let _ = file::remove_all(&dest);
                    return Err(err);
                }
            }
            _ => {}
        }
    }
    if let Some(done) = attempted.take() {
        note_skill_source(
            &resources,
            done,
            &first_of,
            &tv.install_path(),
            &mut from_first_sources,
            &mut failed,
        );
    }
    let install_path = tv.install_path();
    // A file that arrived with its skill is not left out, whichever of the two
    // came first and whether it took a retry. The record then only depends on
    // the release, which a locked digest of the tree needs.
    left_out.retain(|rel| !base.join("repo").join(rel).is_file());
    let left_out_file = base.join(LEFT_OUT_FILE);
    if left_out.is_empty() {
        file::remove_file_if_exists(&left_out_file)?;
    } else {
        file::create_dir_all(&base)?;
        file::write(&left_out_file, serde_json::to_string(&left_out)?)?;
    }
    let listed_skill_missing = resources.iter().enumerate().any(|(index, listed)| {
        signed_files.of(statement, listed).is_some()
            && !resources[..=index].iter().any(|r| {
                r.kind == "skill"
                    && skill_name(r) == skill_name(listed)
                    && resource_dir(&install_path, r).is_some()
            })
    });
    // A retry for any skill goes through every resource again, so a missing
    // skill without a list needs the lists of the others too.
    let skill_missing = || {
        !required_missing_skills(
            statement,
            &install_path,
            &tv.ba().to_string(),
            &tv.version,
            artifact,
        )
        .is_empty()
    };
    Ok(Fetched {
        from_first_sources,
        unavailable_skills: unavailable_skills(&resources, &failed, run_exec, &install_path),
        lists_still_needed: listed_skill_missing || (!listed_skills.is_empty() && skill_missing()),
    })
}

/// The skills that are missing though none of their sources said no. A source
/// that answered with an error, a missing file or the wrong bytes keeps its
/// skill out of the list: waiting does not fix that one.
fn unavailable_skills(
    resources: &[&Resource],
    failed: &[SkillAttempt],
    run_exec: bool,
    install_path: &Path,
) -> std::collections::BTreeSet<String> {
    let mut by_name = std::collections::BTreeMap::<&str, bool>::new();
    for attempt in failed {
        let resource = resources[attempt.index];
        // The archive is not fetched here, and a disabled command was not run.
        let tried = match resource.source() {
            Some(ResourceSource::Archive) => false,
            Some(ResourceSource::Exec) => run_exec,
            _ => true,
        };
        if tried && let Some(name) = skill_name(resource) {
            *by_name.entry(name).or_insert(true) &= attempt.unavailable;
        }
    }
    by_name
        .into_iter()
        .filter(|(name, unavailable)| {
            *unavailable
                && !resources.iter().any(|r| {
                    r.kind == "skill"
                        && skill_name(r) == Some(name)
                        && resource_dir(install_path, r).is_some()
                })
        })
        .map(|(name, _)| name.to_string())
        .collect()
}

/// A skill source that was tried and left the skill in place supplied it:
/// when it is not the skill's first source, the first one failed. One that
/// left nothing goes to `failed`.
fn note_skill_source(
    resources: &[&Resource],
    attempt: SkillAttempt,
    first_of: &std::collections::BTreeMap<&str, usize>,
    install_path: &Path,
    from_first_sources: &mut bool,
    failed: &mut Vec<SkillAttempt>,
) {
    let resource = resources[attempt.index];
    if resource_dir(install_path, resource).is_none() {
        failed.push(attempt);
    } else if let Some(name) = skill_name(resource)
        && first_of.get(name) != Some(&attempt.index)
    {
        *from_first_sources = false;
    }
}

/// Whether a skill of the install exists only because the tool was run to
/// generate it, with no archive or fetched source holding it: its text can
/// change from one run to the next, so an install tree must not count it.
pub(crate) fn has_exec_generated_skill(
    install_path: &Path,
    statement: &Statement,
    artifact: Option<&Artifact>,
) -> bool {
    let skills: Vec<_> = selected_resources(statement, artifact)
        .into_iter()
        .filter(|r| r.kind == "skill")
        .collect();
    skills
        .iter()
        .filter(|r| matches!(r.source(), Some(ResourceSource::Exec)))
        .filter(|r| resource_dir(install_path, r).is_some())
        .any(|exec| {
            !skills.iter().any(|other| {
                skill_name(other) == skill_name(exec)
                    && !matches!(other.source(), Some(ResourceSource::Exec))
                    && resource_dir(install_path, other).is_some()
            })
        })
}

/// Whether everything [`fetch_files`] fetches, and every declared skill, is
/// in the install now. The final state, not what each fetch reported: an
/// asset archive that unpacked without `SKILL.md` has no skill, and a later
/// source may still have supplied one. A file in [`LEFT_OUT_FILE`] was not
/// fetched on purpose, so it is not missing.
pub(crate) fn fetched_resources_present(
    tv: &ToolVersion,
    statement: &Statement,
    artifact: Option<&Artifact>,
) -> bool {
    let install_path = tv.install_path();
    let resources = selected_resources(statement, artifact);
    let left_out = left_out_files(&install_path);
    let was_left_out = |r: &Resource| repo_path(r).is_some_and(|rel| left_out.contains(rel));
    let files = resources
        .into_iter()
        .filter(|r| r.kind != "skill")
        .filter(|r| {
            matches!(
                r.source(),
                Some(ResourceSource::Asset | ResourceSource::Repo)
            )
        })
        .all(|r| resource_path(&install_path, r).is_some() || was_left_out(r));
    files
        && required_missing_skills(
            statement,
            &install_path,
            &tv.ba().to_string(),
            &tv.version,
            artifact,
        )
        .is_empty()
}

/// Put every usable static man page into the layout `man` expects below one
/// MANPATH root. Release assets and repository files otherwise land flat or in
/// arbitrary source-tree paths, while an archive is not required to use a
/// `share/man/manN` layout.
pub(crate) fn install_man_pages(
    install_path: &Path,
    statement: &Statement,
    artifact: Option<&Artifact>,
) -> Result<()> {
    let root = install_path.join(RESOURCES_DIR).join(MANPAGES_DIR);
    let mut resources: Vec<_> = selected_resources(statement, artifact)
        .into_iter()
        .filter(|resource| resource.kind == "man")
        .collect();
    resources.sort_by_key(|resource| match resource.source() {
        Some(ResourceSource::Archive) => 0,
        Some(ResourceSource::Asset) => 1,
        Some(ResourceSource::Repo) => 2,
        _ => 3,
    });

    let mut installed = std::collections::BTreeSet::new();
    for resource in resources {
        let Some(source) = resource_path(install_path, resource) else {
            continue;
        };
        let Some(name) = source.file_name().and_then(|name| name.to_str()) else {
            debug!("ignoring a packslip man page without a UTF-8 file name");
            continue;
        };
        let Some(section) = man_section(name) else {
            warn!(
                "ignoring packslip man page {name:?}: its file name does not end in a man section"
            );
            continue;
        };
        let target = root.join(format!("man{section}")).join(name);
        // The resource order is an ordered fallback list. Once a higher-ranked
        // source supplied this page, a lower-ranked one must not replace it.
        if !installed.insert(target.clone()) {
            continue;
        }
        file::create_dir_all(target.parent().unwrap_or(&root))?;
        file::make_symlink_or_copy(&source, &target)?;
    }
    Ok(())
}

/// Return the leading section identifier encoded in a conventional man-page
/// file name. Subsections such as `3pm` still live in the `man3` directory.
fn man_section(name: &str) -> Option<char> {
    let uncompressed = [".gz", ".bz2", ".xz", ".zst", ".lzma"]
        .into_iter()
        .find_map(|suffix| name.strip_suffix(suffix))
        .unwrap_or(name);
    let (_, section) = uncompressed.rsplit_once('.')?;
    section
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric())
        .then(|| section.chars().next())
        .flatten()
}

/// Return the normalized man root when this install contains Packslip pages.
pub(crate) fn manpath(install_path: &Path) -> Option<PathBuf> {
    let path = install_path.join(RESOURCES_DIR).join(MANPAGES_DIR);
    path.is_dir().then_some(path)
}

/// An executable of the install, by the name the packslip gave it.
fn installed_bin(install_path: &Path, program: &str) -> Option<PathBuf> {
    if !is_safe_relative(program) {
        return None;
    }
    let linked = install_path.join(MISE_BINS_DIR).join(program);
    if linked.exists() {
        return Some(linked);
    }
    locate_in_install(install_path, program)
}

/// Unpack a skill shipped as its own archive, dropping a lone top-level
/// directory the way artifacts are unpacked.
fn unpack_skill(archive: &Path, dir: &Path, pr: &dyn SingleReport) -> Result<()> {
    let name = archive.file_name().unwrap_or_default().to_string_lossy();
    let format = file::ExtractionFormat::from_file_name(&name);
    if !format.is_archive() {
        bail!("skill asset {name} is not an archive mise can unpack");
    }
    let strip_components = usize::from(file::should_strip_components(archive, format)?);
    let staging = staging_dir(dir)?;
    let unpacked = file::extract_archive(
        archive,
        &staging,
        format,
        &file::ExtractOptions {
            strip_components,
            pr: Some(pr),
            ..Default::default()
        },
    )
    .and_then(|()| file::ensure_symlinks_stay_within(&staging));
    into_place(&staging, dir, unpacked)
}

/// A fresh sibling directory to build a skill in, so `dir` only ever
/// exists once it is complete and an interrupted attempt cannot pass for
/// a finished one on the next install.
pub(crate) fn staging_dir(dir: &Path) -> Result<PathBuf> {
    let name = dir.file_name().unwrap_or_default().to_string_lossy();
    let staging = dir.with_file_name(format!(".{name}.partial"));
    if staging.exists() {
        file::remove_all(&staging)?;
    }
    file::create_dir_all(&staging)?;
    Ok(staging)
}

/// Move a finished staging directory to where it belongs, or clean it up
/// when building it failed.
pub(crate) fn into_place(staging: &Path, dir: &Path, built: Result<()>) -> Result<()> {
    if let Err(err) = built {
        let _ = file::remove_all(staging);
        return Err(err);
    }
    if dir.exists() {
        file::remove_all(dir)?;
    }
    std::fs::rename(staging, dir).wrap_err_with(|| {
        format!(
            "moving {} into place at {}",
            staging.display(),
            dir.display()
        )
    })
}

/// A file of a skill directory is not the one the packslip signed.
#[derive(Debug, thiserror::Error)]
#[error("{path}: sha256 is {actual}, the packslip says {expected}")]
struct WrongSkillFile {
    path: String,
    actual: String,
    expected: String,
}

/// Hold the skill `rel`, fetched into `dir`, and every skill of `skills` inside
/// it to the files the packslip lists for each. The innermost skill a file is in
/// decides about it: a file on that list must be there with its digest, and any
/// other is removed. So are the directories this leaves empty, which not every
/// source of the files shows: what is left depends on the lists alone.
///
/// With `required`, the skills inside all have to be there. Otherwise one with no
/// SKILL.md may miss files: it is still to be fetched, and its directory can be
/// there for a file that is a resource of its own.
fn check_signed_skills(
    dir: &Path,
    rel: &str,
    skills: &[(&str, &[ResourceFile])],
    required: bool,
) -> Result<()> {
    let lists: Vec<(PathBuf, BTreeMap<PathBuf, &ResourceFile>)> = skills
        .iter()
        .filter_map(|(skill, files)| {
            let root = match within_dir(skill, rel) {
                Some(inner) => dir.join(inner),
                None if *skill == rel => dir.to_path_buf(),
                None => return None,
            };
            let files = files.iter().map(|f| (root.join(&f.path), f)).collect();
            Some((root, files))
        })
        .collect();
    // Whether the innermost list that applies to a path has it, if one applies.
    let listed = |path: &Path| {
        lists
            .iter()
            .filter(|(root, _)| path.starts_with(root))
            .max_by_key(|(root, _)| root.components().count())
            .map(|(_, files)| files.contains_key(path))
    };
    for (root, files) in &lists {
        let whole = required || root == dir || root.join("SKILL.md").is_file();
        for (path, file) in files {
            if listed(path) != Some(true) {
                continue;
            }
            if path.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
                check_skill_file(path, file)?;
            } else if whole {
                bail!("the packslip lists {}, which was not found", file.path);
            }
        }
    }
    for entry in walkdir::WalkDir::new(dir).min_depth(1).contents_first(true) {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type().is_dir() {
            if listed(path).is_some() && std::fs::read_dir(path)?.next().is_none() {
                std::fs::remove_dir(path)?;
            }
        } else if listed(path) == Some(false) {
            debug!("{} is not in the packslip", path.display());
            file::remove_file(path)?;
        }
    }
    Ok(())
}

fn check_skill_file(path: &Path, listed: &ResourceFile) -> Result<()> {
    let (actual, _) = packslip::digest_file(path)?;
    if actual != listed.digest.sha256 {
        return Err(WrongSkillFile {
            path: listed.path.clone(),
            actual,
            expected: listed.digest.sha256.clone(),
        }
        .into());
    }
    Ok(())
}

/// The path of `rel` within the directory `dir`, both repository paths. Names
/// that differ only in case count as the same directory, as they are one on
/// macOS and Windows; an install of a release holds the same files everywhere.
fn within_dir<'a>(rel: &'a str, dir: &str) -> Option<&'a str> {
    dir.split('/').try_fold(rel, |rest, name| {
        let (first, rest) = rest.split_once('/')?;
        (first.to_lowercase() == name.to_lowercase()).then_some(rest)
    })
}

/// For a repository path inside the directory of a skill that lists its files:
/// the path within that directory, and its entry in the list, if it has one. A
/// skill inside another's directory decides about its own files. A path that
/// spells the directory in another case is not in the list.
fn in_listed_skill<'a, 'b>(
    rel: &'a str,
    skills: &[(&str, &'b [ResourceFile])],
) -> Option<(&'a str, Option<&'b ResourceFile>)> {
    let (within, dir, files) = skills
        .iter()
        .filter_map(|(dir, files)| Some((within_dir(rel, dir)?, dir, files)))
        .min_by_key(|(within, dir, _)| (within.len(), !rel.starts_with(**dir)))?;
    let listed = files
        .iter()
        .find(|file| file.path == within && rel.starts_with(*dir));
    Some((within, listed))
}

/// A repository at a commit, and the REST API that serves it.
#[derive(Clone, Copy)]
pub(crate) struct RepoCommit<'a> {
    pub api_url: &'a str,
    /// `owner/repo`.
    pub repo: &'a str,
    pub commit: &'a str,
}

impl<'a> RepoCommit<'a> {
    /// A commit of a repository on github.com.
    fn github(repo: &'a str, commit: &'a str) -> Self {
        Self {
            api_url: github::API_URL,
            repo,
            commit,
        }
    }
}

/// The directory fetched as a skill holds no SKILL.md.
#[derive(Debug, thiserror::Error)]
#[error("{dir} at {commit} holds no SKILL.md")]
pub(crate) struct NoSkillMd {
    dir: String,
    commit: String,
}

impl NoSkillMd {
    /// For the directory `rel` of `repo`; an empty `rel` is its root.
    pub(crate) fn new(repo: &str, rel: &str, commit: &str) -> Self {
        Self {
            dir: shown_dir(repo, rel),
            commit: commit.to_string(),
        }
    }
}

/// Whether the files of a skill in a directory are the ones wanted, by digests
/// from somewhere other than where the files came from.
pub(crate) type SkillCheck<'a> = &'a (dyn Fn(&Path) -> Result<()> + Sync);

/// Fetch the skill directory `rel` as [`fetch_repo_dir`] does, but with a
/// `check` ask mise-versions for the whole skill first, which takes one request
/// and none to raw.githubusercontent.com. Agents follow what a skill says, so
/// mise-versions is not taken at its word: what it sends is used only once
/// `check` accepts it, and anything else is fetched from GitHub. What GitHub
/// sends is not checked here.
pub(crate) async fn fetch_skill_dir(
    source: RepoCommit<'_>,
    rel: &str,
    dest: &Path,
    pr: &dyn SingleReport,
    check: Option<SkillCheck<'_>>,
) -> Result<()> {
    if let Some(check) = check {
        pr.set_message(format!("fetch {}", shown_dir(source.repo, rel)));
        // Boxed: callers' futures are deep enough already.
        match Box::pin(fetch_mirrored_skill(source, rel, dest, check)).await {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(err) => {
                debug!(
                    "not using {} from mise-versions, asking GitHub: {err:#}",
                    shown_dir(source.repo, rel)
                );
                // Nothing of it may mix with what GitHub sends.
                if dest.exists() {
                    file::remove_all(dest)?;
                }
                file::create_dir_all(dest)?;
            }
        }
    }
    fetch_repo_dir(source, rel, dest, pr).await
}

/// Write the skill mise-versions has for `rel` into `dest` and `check` it.
/// `false` when it has none.
async fn fetch_mirrored_skill(
    source: RepoCommit<'_>,
    rel: &str,
    dest: &Path,
    check: SkillCheck<'_>,
) -> Result<bool> {
    let RepoCommit {
        api_url,
        repo,
        commit,
    } = source;
    let Some(files) = github::mirrored_skill(api_url, repo, commit, rel).await? else {
        return Ok(false);
    };
    // A listing's walk leaves the other names out, so that both ways of
    // fetching a skill come to the same files.
    let files: Vec<_> = files
        .into_iter()
        .filter(|skill_file| skill_file.path.split('/').all(file::is_plain_file_name))
        .collect();
    // On Windows, writing `a:b` adds a hidden stream to the file `a`, which
    // `check` would not see.
    if files.iter().any(|skill_file| skill_file.path.contains(':')) {
        bail!("it names a file with a colon");
    }
    let paths: Vec<&str> = files
        .iter()
        .map(|skill_file| skill_file.path.as_str())
        .collect();
    let dirs = mirrored_skill_dirs(&paths)?;
    // A `url_replacements` rule can name a single file or directory, which is
    // then not mise-versions' to give.
    if let Some(path) = paths.iter().chain(&dirs).find(|path| {
        let path = match rel {
            "" => path.to_string(),
            _ => format!("{rel}/{path}"),
        };
        is_rerouted(source, &path)
    }) {
        bail!("url_replacements sends requests for {path} elsewhere");
    }
    for skill_file in &files {
        let path = dest.join(&skill_file.path);
        file::create_dir_all(path.parent().unwrap_or(dest))?;
        file::write(&path, &skill_file.content)?;
    }
    check(dest)?;
    Ok(true)
}

/// The directories that the files `paths` of a skill are in, each once. Fails
/// when files and directories come to more than [`MAX_REPO_DIR_ENTRIES`]: a few
/// long paths can name any number of directories.
fn mirrored_skill_dirs<'a>(paths: &[&'a str]) -> Result<Vec<&'a str>> {
    let mut dirs = BTreeSet::new();
    let ancestors = paths
        .iter()
        .flat_map(|path| path.match_indices('/').map(|(end, _)| &path[..end]));
    for dir in ancestors {
        dirs.insert(dir);
        if dirs.len() > MAX_REPO_DIR_ENTRIES {
            break;
        }
    }
    if paths.len() + dirs.len() > MAX_REPO_DIR_ENTRIES {
        bail!("it names more than {MAX_REPO_DIR_ENTRIES} files and directories");
    }
    Ok(dirs.into_iter().collect())
}

/// Fetch the skill directory `rel` of the source repository at `commit` into
/// `dest`; an empty `rel` is the repository's root. Entries that are not
/// plain files or directories (symlinks, submodules) are left out. A
/// directory whose listing holds no SKILL.md is refused before anything in it
/// is fetched, so naming a large one, such as a root, costs one listing.
///
/// The listing comes from mise-versions and the files from
/// raw.githubusercontent.com, neither of which spends the GitHub API's rate
/// limit. A private repository, which only the user's token can read, is
/// listed and fetched through the contents API instead.
///
/// The listings decide how deep the tree goes, so it is walked from a list
/// of directories still to fetch rather than by recursion, whose nested
/// futures would all be polled on one stack. They do not decide how long
/// the walk runs: it fails once they name more than
/// [`MAX_REPO_DIR_ENTRIES`] entries.
pub(crate) async fn fetch_repo_dir(
    source: RepoCommit<'_>,
    rel: &str,
    dest: &Path,
    pr: &dyn SingleReport,
) -> Result<()> {
    let RepoCommit {
        api_url,
        repo,
        commit,
    } = source;
    let mut dirs = vec![(rel.to_string(), dest.to_path_buf())];
    let mut listed = 0;
    let mut skill_dir = true;
    while let Some((rel, dest)) = dirs.pop() {
        let listing = list_repo_dir(api_url, repo, commit, &rel, &mut listed).await?;
        if skill_dir {
            if !listing
                .entries
                .iter()
                .any(|entry| entry.name == "SKILL.md" && entry.kind == "file")
            {
                return Err(NoSkillMd::new(repo, &rel, commit).into());
            }
            skill_dir = false;
        }
        fetch_repo_dir_entries(source, &rel, &dest, listing, pr, &mut dirs).await?;
    }
    Ok(())
}

/// The directory `rel` of `repo`, as a message names it.
fn shown_dir(repo: &str, rel: &str) -> String {
    if rel.is_empty() {
        format!("the root of {repo}")
    } else {
        format!("{rel} in {repo}")
    }
}

/// Most entries, files and directories together, the listings of one
/// [`fetch_repo_dir`] may name. The commit pins the files, not the listings:
/// a directory one of them invents is never looked up anywhere else, so
/// without a limit mise-versions could keep the walk going for as long as it
/// keeps answering. A genuine skill is a handful of files.
const MAX_REPO_DIR_ENTRIES: usize = 1024;

/// The most entries GitHub's contents API lists for one directory. It leaves
/// out the rest without saying so.
pub(crate) const CONTENTS_API_LIMIT: usize = 1000;

/// One directory of [`fetch_repo_dir`]. `listed` counts the entries of every
/// directory listed so far.
async fn list_repo_dir(
    api_url: &str,
    repo: &str,
    commit: &str,
    rel: &str,
    listed: &mut usize,
) -> Result<github::RepoDir> {
    let listing = github::list_repo_dir(api_url, repo, commit, rel).await?;
    if listing.entries.len() >= CONTENTS_API_LIMIT {
        bail!(
            "{} lists {} entries, as many as GitHub returns for a directory, so some may be missing",
            shown_dir(repo, rel),
            listing.entries.len()
        );
    }
    *listed += listing.entries.len();
    if *listed > MAX_REPO_DIR_ENTRIES {
        bail!("the listings of {repo} name more than {MAX_REPO_DIR_ENTRIES} files and directories");
    }
    Ok(listing)
}

/// The files `listing` names in one directory of [`fetch_repo_dir`] are
/// downloaded into `dest`, and its subdirectories added to `dirs`.
async fn fetch_repo_dir_entries(
    source: RepoCommit<'_>,
    rel: &str,
    dest: &Path,
    listing: github::RepoDir,
    pr: &dyn SingleReport,
    dirs: &mut Vec<(String, PathBuf)>,
) -> Result<()> {
    file::create_dir_all(dest)?;
    for entry in listing.entries {
        let name = entry.name;
        // the root of the repository is ``
        let path = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        match repo_entry_action(&name, &entry.kind) {
            RepoEntryAction::Recurse => dirs.push((path, dest.join(&name))),
            RepoEntryAction::Download => {
                let file_url = repo_file_url(source, &path, listing.private);
                pr.set_message(format!("fetch {path}"));
                HTTP.download_file_with_headers(
                    &file_url,
                    &dest.join(&name),
                    &github::get_headers(&file_url, source.api_url)?,
                    Some(pr),
                )
                .await?;
            }
            RepoEntryAction::Skip => {}
        }
    }
    Ok(())
}

/// Where the file `path` of `source` is downloaded from: the contents API for a private
/// repository, or for a file a `url_replacements` rule reroutes (the client sets the raw media
/// type on contents URLs), and raw.githubusercontent.com otherwise.
fn repo_file_url(source: RepoCommit<'_>, path: &str, private: bool) -> String {
    let RepoCommit {
        api_url,
        repo,
        commit,
    } = source;
    let path = url_path(path);
    let contents_url = format!("{api_url}/repos/{repo}/contents/{path}?ref={commit}");
    if private || crate::versions_host::github_api_url_is_replaced(&contents_url) {
        contents_url
    } else {
        format!("https://raw.githubusercontent.com/{repo}/{commit}/{path}")
    }
}

/// Whether a `url_replacements` rule reroutes a request [`fetch_repo_dir`] would make for the
/// file or directory `path` of `source`.
fn is_rerouted(source: RepoCommit<'_>, path: &str) -> bool {
    [true, false].iter().any(|private| {
        crate::versions_host::github_api_url_is_replaced(&repo_file_url(source, path, *private))
    })
}

/// The text of the config file `path` of a github.com repository at `commit`, fetched as
/// [`fetch_repo_dir`] fetches a skill's files, with no git. What the listing of its directory
/// does not call a file is refused. GitHub's own listing calls a symlink one too, and then
/// this is a file of the same repository and commit, or no valid config. One larger than
/// `max_bytes` fails with [`crate::http::BodyTooLarge`] without being read to its end.
pub(crate) async fn fetch_github_config(
    repo: &str,
    commit: &str,
    path: &str,
    max_bytes: u64,
) -> Result<String> {
    let source = RepoCommit::github(repo, commit);
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
    // As text, so that a listing over its own limit does not pass for a file over `max_bytes`.
    let listing = github::list_repo_dir(source.api_url, repo, commit, dir)
        .await
        .map_err(|err| err!("{err:#}"))?;
    let is_file = listing.entries.iter().any(|entry| {
        entry.name == name && repo_entry_action(name, &entry.kind) == RepoEntryAction::Download
    });
    if !is_file {
        if listing.entries.len() >= CONTENTS_API_LIMIT {
            bail!("{path} is not among the files that GitHub lists of {repo} at {commit}");
        }
        bail!("{path} is not a file of {repo} at {commit}");
    }
    let file_url = repo_file_url(source, path, listing.private);
    let headers = github::get_headers(&file_url, source.api_url)?;
    HTTP.get_text_request(&file_url)
        .without_host_auth()
        .headers(&headers)
        .max_bytes(max_bytes as usize)
        // The caller parses and counts whatever arrives, and HTML is no valid config.
        .allow_html()
        .send()
        .await
}

#[derive(Debug, PartialEq, Eq)]
enum RepoEntryAction {
    Recurse,
    Download,
    Skip,
}

/// What [`fetch_repo_dir`] does with a listed entry: recurse into a `dir`,
/// download a `file`, and leave out everything else. mise-versions reports a
/// symlink as `symlink` and a submodule as `submodule` (GitHub's own contents
/// API calls both `file`). An entry whose name could reach outside the
/// directory is left out too.
fn repo_entry_action(name: &str, kind: &str) -> RepoEntryAction {
    if !file::is_plain_file_name(name) {
        return RepoEntryAction::Skip;
    }
    match kind {
        "dir" => RepoEntryAction::Recurse,
        "file" => RepoEntryAction::Download,
        _ => RepoEntryAction::Skip,
    }
}

/// Why a skill a packslip declares is not in the install, for a person who
/// expected it to be. Two settings are off by default or commonly turned
/// off, and each keeps a declared skill off disk.
///
/// These are settings as they are now, not a record of the install: mise
/// keeps no history of why a skill did not arrive. So each reason states
/// what is true today and what to do about it, and never asserts what
/// happened at install time — the setting may have changed since.
fn why_missing(group: &[&Resource]) -> String {
    let settings = Settings::get();
    if !settings.skills.fetch {
        "skills.fetch is off; turn it on and reinstall the tool to fetch it".to_string()
    } else if !settings.packslip.exec
        && group
            .iter()
            .all(|r| matches!(r.source(), Some(ResourceSource::Exec)))
    {
        "it is generated by running the tool, and packslip.exec is off".to_string()
    } else if group
        .iter()
        .all(|r| matches!(r.source(), Some(ResourceSource::Archive)))
    {
        "the install does not hold it; reinstall the tool with `mise install --force`".to_string()
    } else {
        "the install does not hold it; run `mise install` to fetch it".to_string()
    }
}

/// Declared skills that mise is expected to fetch for this install, but which
/// are still absent after every applicable source has been tried. A disabled
/// skill fetch or an exec-only skill with packslip execution disabled is an
/// intentional opt-out, not an incomplete install.
pub(crate) fn required_missing_skills(
    statement: &Statement,
    install_path: &Path,
    tool: &str,
    version: &str,
    artifact: Option<&Artifact>,
) -> Vec<MissingSkill> {
    let settings = Settings::get();
    required_missing_skills_with_settings(
        statement,
        install_path,
        tool,
        version,
        artifact,
        settings.skills.fetch,
        settings.packslip.exec,
    )
}

/// Whether a missing declared skill has an applicable source that can be
/// fetched after the artifact has already been extracted. Archive skills can
/// only be restored by reinstalling the artifact itself.
pub(crate) fn can_repair_missing_skill(
    statement: &Statement,
    name: &str,
    artifact: Option<&Artifact>,
) -> bool {
    applicable(
        statement
            .predicate
            .resources
            .iter()
            .filter(|resource| resource.kind == "skill" && skill_name(resource) == Some(name)),
        artifact,
    )
    .iter()
    .any(|resource| match resource.source() {
        Some(ResourceSource::Archive) | None => false,
        Some(ResourceSource::Exec) => Settings::get().packslip.exec,
        _ => true,
    })
}

fn required_missing_skills_with_settings(
    statement: &Statement,
    install_path: &Path,
    tool: &str,
    version: &str,
    artifact: Option<&Artifact>,
    fetch_skills: bool,
    run_exec: bool,
) -> Vec<MissingSkill> {
    if !fetch_skills {
        return vec![];
    }
    let declared = skills_of(statement, install_path, tool, version, artifact);
    declared
        .missing
        .into_iter()
        .filter(|missing| {
            run_exec
                || !applicable(
                    statement.predicate.resources.iter().filter(|resource| {
                        resource.kind == "skill"
                            && skill_name(resource) == Some(missing.name.as_str())
                    }),
                    artifact,
                )
                .iter()
                .all(|resource| matches!(resource.source(), Some(ResourceSource::Exec)))
        })
        .collect()
}

/// Fail an install only when a declared skill that mise was allowed to fetch
/// remains absent, and not merely because its sources could not be reached.
/// Call this after all alternative sources have had a chance to provide each
/// skill.
///
/// The tool itself works without its skills, so an outage of the host that
/// serves them only warns. The skills stay marked incomplete, which is what
/// makes the next `mise install` fetch them. Returns whether every required
/// skill is there.
pub(crate) fn verify_required_skills(
    statement: &Statement,
    tv: &ToolVersion,
    artifact: Option<&Artifact>,
) -> Result<bool> {
    let missing = required_missing_skills(
        statement,
        &tv.install_path(),
        &tv.ba().to_string(),
        &tv.version,
        artifact,
    );
    if missing.is_empty() {
        return Ok(true);
    }
    let names = missing.iter().map(|skill| skill.name.as_str()).join(", ");
    let unavailable = noted_unavailable_skills(&tv.install_path());
    if missing.iter().all(|s| unavailable.contains(&s.name)) {
        warn!(
            "{}: installed without its declared skill(s) {names}, which could not be downloaded; run `mise install {}` to fetch them",
            tv.style(),
            tv.request
        );
        return Ok(false);
    }
    bail!(
        "{}: declared skill(s) {names} are not installed; run `mise install {}` to retry",
        tv.style(),
        tv.request
    );
}

pub(crate) fn skills_incomplete_path(install_path: &Path) -> PathBuf {
    install_path
        .join(RESOURCES_DIR)
        .join(SKILLS_INCOMPLETE_FILE)
}

pub(crate) fn mark_skills_incomplete(install_path: &Path) -> Result<()> {
    file::create_dir_all(install_path.join(RESOURCES_DIR))?;
    file::write(skills_incomplete_path(install_path), "")
}

/// Record which missing skills were only unavailable, one name per line in the
/// incomplete marker: the check that reads them runs after the tool's
/// postinstall hook. A marker that is already there stays, emptied when no
/// skill is unavailable, until the repair has finished.
fn note_unavailable_skills(
    install_path: &Path,
    skills: &std::collections::BTreeSet<String>,
) -> Result<()> {
    let path = skills_incomplete_path(install_path);
    if skills.is_empty() && !path.exists() {
        return Ok(());
    }
    file::create_dir_all(install_path.join(RESOURCES_DIR))?;
    file::write(path, skills.iter().join("\n"))
}

fn noted_unavailable_skills(install_path: &Path) -> std::collections::BTreeSet<String> {
    std::fs::read_to_string(skills_incomplete_path(install_path))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

pub(crate) fn clear_skills_incomplete(install_path: &Path) -> Result<()> {
    match std::fs::remove_file(skills_incomplete_path(install_path)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// The skills a statement declares that are present in the install, and
/// the ones it declares that are not there.
pub(crate) fn skills_of(
    statement: &Statement,
    install_path: &Path,
    tool: &str,
    version: &str,
    artifact: Option<&Artifact>,
) -> DeclaredSkills {
    // A vendor may offer one skill from several sources, as completions
    // are offered; the most verifiable one that is on disk is the skill.
    let rank = |r: &Resource| match r.source() {
        Some(ResourceSource::Archive) => 0,
        Some(ResourceSource::Asset) => 1,
        Some(ResourceSource::Repo) => 2,
        Some(ResourceSource::Exec) => 3,
        None => 4,
    };
    // Each name is its own skill, so platform scope is resolved per name:
    // a skill for one platform never hides the skills for every platform.
    let skills: Vec<&Resource> = statement
        .predicate
        .resources
        .iter()
        .filter(|r| r.kind == "skill")
        .collect();
    let mut names: Vec<&str> = Vec::new();
    for name in skills.iter().filter_map(|r| skill_name(r)) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    let mut chosen: Vec<(usize, Skill)> = Vec::new();
    let mut missing: Vec<MissingSkill> = Vec::new();
    for name in names {
        let mut group = applicable(
            skills
                .iter()
                .copied()
                .filter(|r| skill_name(r) == Some(name)),
            artifact,
        );
        // A skill scoped entirely to other platforms is not this install's
        // to hold: it is absent by design, not missing.
        if group.is_empty() {
            continue;
        }
        group.sort_by_key(|r| rank(r));
        match group
            .iter()
            .copied()
            .find_map(|r| resource_dir(install_path, r).map(|p| (r, p)))
        {
            Some((r, path)) => chosen.push((
                rank(r),
                Skill {
                    name: name.to_string(),
                    tool: tool.to_string(),
                    version: version.to_string(),
                    path,
                    local: false,
                    dirs: vec![],
                    excluded: vec![],
                },
            )),
            // Declared, and nothing on disk behind it. Silently dropping it
            // here is what makes a skill that failed to arrive look exactly
            // like a tool that never offered one.
            None => missing.push(MissingSkill {
                name: name.to_string(),
                tool: tool.to_string(),
                version: version.to_string(),
                why: why_missing(&group),
                from_config: false,
                dirs: vec![],
            }),
        }
    }
    chosen.sort_by_key(|(rank, _)| *rank);
    DeclaredSkills {
        found: chosen.into_iter().map(|(_, skill)| skill).collect(),
        missing,
        unread: vec![],
        unknown: vec![],
        unusable: vec![],
    }
}

pub(crate) fn skills_of_toolset(
    config: &Arc<Config>,
    ts: &Toolset,
    keep: impl Fn(&ToolVersion) -> bool,
) -> Result<DeclaredSkills> {
    let mut skills = DeclaredSkills::default();
    for (backend, tv) in ts.list_current_installed_versions(config) {
        // `skills = false` on the tool: its skills are not wanted here, so
        // they are neither linked nor reported missing. A `MISE_<TOOL>_VERSION`
        // request replaces the config entry along with its options, this one
        // included, so the skills come back while it is set.
        if !keep(&tv) || !tv.request.options().skills_enabled() {
            continue;
        }
        let install_path = tv.install_path();
        let statement = match statement(&install_path) {
            Ok(Some(statement)) => statement,
            Ok(None) => continue,
            Err(err) => {
                warn!("{}: {err}", tv.style());
                // every version of it: the link may still be to an earlier one
                let ba = tv.ba();
                let dir_name = ba.tool_dir_name();
                skills.unread.push(crate::dirs::INSTALLS.join(&dir_name));
                skills.unread.extend(
                    crate::skills::shared_roots()
                        .into_iter()
                        .map(|root| root.join(&dir_name)),
                );
                skills.unread.extend(
                    crate::install_layout::resolver::installs_of(ba)
                        .into_iter()
                        .map(|(_, dir)| dir),
                );
                skills.unread.push(install_path);
                continue;
            }
        };
        let artifact = selected_artifact(
            &statement,
            &install_path,
            tv.request.options().get_string("variant").as_deref(),
        );
        let declared = skills_of(
            &statement,
            &install_path,
            &backend.ba().short,
            &tv.version,
            artifact.as_ref(),
        );
        skills.found.extend(declared.found);
        skills.missing.extend(declared.missing);
    }
    Ok(skills)
}

/// Where a completion for one shell can come from, most verifiable first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CompletionSource {
    /// A script the vendor shipped, on disk.
    File(PathBuf),
    /// A CLI spec on disk to derive the script from.
    Spec {
        format: String,
        bin: String,
        path: PathBuf,
    },
    /// A command of the tool's that prints the script.
    Exec(Vec<String>, BTreeMap<String, String>),
    /// A command of the tool's that prints a CLI spec to derive from.
    SpecExec {
        format: String,
        bin: String,
        argv: Vec<String>,
        env: BTreeMap<String, String>,
    },
}

/// How narrowly an entry is scoped: naming the artifact beats any platform
/// field, then the one naming the most of `os`, `arch`, and `libc` wins.
fn specificity(r: &Resource) -> (bool, usize) {
    (
        r.artifact.is_some(),
        [&r.os, &r.arch, &r.libc]
            .into_iter()
            .filter(|f| f.is_some())
            .count(),
    )
}

/// The entries of one kind that apply to the selected artifact, keeping
/// only the most specific of them: a resource may carry `os`, `arch`, or
/// `libc` when layouts differ by platform, and the one naming the most of
/// those wins. With no artifact selected, only unscoped entries apply.
pub(crate) fn applicable<'a>(
    resources: impl Iterator<Item = &'a Resource>,
    artifact: Option<&Artifact>,
) -> Vec<&'a Resource> {
    let fits: Vec<&Resource> = resources
        .filter(|r| match artifact {
            Some(artifact) => resource_fits(r, artifact),
            None => specificity(r) == (false, 0),
        })
        .collect();
    let best = fits
        .iter()
        .map(|r| specificity(r))
        .max()
        .unwrap_or_default();
    fits.into_iter()
        .filter(|r| specificity(r) == best)
        .collect()
}

/// The resources to use with the selected artifact, as
/// `packslip::select_resources` chooses them: for each thing the entries
/// describe, those that fit the artifact and, of them, the most specific,
/// in document order. Computed here in one pass over the list, where the
/// crate rescans the whole list once per thing it describes: the vendor
/// decides how long the list is, and the prompt hook is one of the readers.
pub(crate) fn selected_resources<'a>(
    statement: &'a Statement,
    artifact: Option<&Artifact>,
) -> Vec<&'a Resource> {
    let resources = statement.predicate.resources.iter();
    let Some(artifact) = artifact else {
        return resources
            .filter(|r| {
                r.artifact.is_none() && r.os.is_none() && r.arch.is_none() && r.libc.is_none()
            })
            .collect();
    };
    let sole_bin = statement.sole_bin();
    let fits: Vec<_> = resources
        .filter(|r| resource_fits(r, artifact))
        .map(|r| (r, r.identities_for(sole_bin)))
        .collect();
    let mut best: BTreeMap<_, (bool, usize)> = BTreeMap::new();
    for (r, identities) in &fits {
        for identity in identities {
            let best = best.entry(identity).or_default();
            *best = specificity(r).max(*best);
        }
    }
    fits.iter()
        .filter(|(r, identities)| identities.iter().any(|i| best[i] == specificity(r)))
        .map(|(r, _)| *r)
        .collect()
}

/// Every way the statement offers a `shell` completion, in the order the
/// specification says a consumer takes them: the entries that apply to
/// the selected artifact, then shipped scripts, then a script derived
/// from a CLI spec, then anything that runs the tool.
/// Whether the statement offers this shell a completion at all, however the
/// install turned out. A declared file that never reached the install drops
/// out of [`completion_sources`], and the two cases want different answers:
/// one is the vendor declaring nothing, the other is a fetch that failed or
/// was skipped, and reporting the second as the first hides it.
pub(crate) fn declares_completion(statement: &Statement, shell: &str) -> bool {
    statement.predicate.resources.iter().any(|r| {
        r.kind == "cli-spec"
            || (r.kind == "completion"
                && (r.shell.as_deref() == Some(shell) || r.shells.iter().any(|s| s == shell)))
    })
}

pub(crate) fn completion_sources(
    statement: &Statement,
    install_path: &Path,
    shell: &str,
    artifact: Option<&Artifact>,
    tool: Option<&str>,
) -> Vec<CompletionSource> {
    // Select per identity before considering source order. A completion
    // for one executable must never hide or complete another executable.
    let selected = selected_resources(statement, artifact);
    let by_bin = resources_by_bin(statement, &selected);
    let described = completion_bin(statement, tool).and_then(|bin| by_bin.get(bin));
    completion_sources_among(
        described.map_or(&[], Vec::as_slice),
        install_path,
        shell,
        artifact,
    )
}

/// The statement's [`selected_resources`] under the executable each
/// describes: the one an entry names or, where it names none, the release's
/// only one. An entry that describes no executable is left out. Neither the
/// selection nor the grouping depends on the executable asked about, and the
/// vendor decides how long the lists of executables and resources are, so a
/// caller asking about every executable of a release, as the prompt hook
/// does, reads them here once rather than once for each.
pub(crate) fn resources_by_bin<'a>(
    statement: &'a Statement,
    selected: &[&'a Resource],
) -> BTreeMap<&'a str, Vec<&'a Resource>> {
    let sole_bin = statement.sole_bin();
    let mut by_bin: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for r in selected {
        if let Some(bin) = r.bin.as_deref().or(sole_bin) {
            by_bin.entry(bin).or_default().push(*r);
        }
    }
    by_bin
}

/// The executables of a release that have a completion for `shell`: the names
/// `artifact` puts on PATH, or every artifact's when none is selected. What is
/// selected, and which executable each entry describes, does not depend on
/// the executable, so both are worked out once for the release, and each name
/// is asked about once however many entries put it on PATH. The prompt hook
/// asks this for every installed release on every directory change.
pub(crate) fn completed_commands<'a>(
    statement: &'a Statement,
    install_path: &Path,
    shell: &str,
    artifact: Option<&Artifact>,
) -> BTreeSet<&'a str> {
    let selected = selected_resources(statement, artifact);
    let by_bin = resources_by_bin(statement, &selected);
    statement
        .predicate
        .artifacts
        .iter()
        .filter(|candidate| artifact.is_none_or(|selected| candidate.name == selected.name))
        .flat_map(|a| &a.bin)
        .map(|bin| bin.name.as_str())
        .collect::<BTreeSet<_>>()
        .into_iter()
        // The name is one of the statement's own, so the entries that
        // describe it are the ones listed under it.
        .filter(|name| {
            by_bin.get(name).is_some_and(|described| {
                !completion_sources_among(described, install_path, shell, artifact).is_empty()
            })
        })
        .collect()
}

/// [`completion_sources`] given the resources that describe the executable
/// asked about, as [`resources_by_bin`] lists them.
pub(crate) fn completion_sources_among(
    described: &[&Resource],
    install_path: &Path,
    shell: &str,
    artifact: Option<&Artifact>,
) -> Vec<CompletionSource> {
    let completion_entries = applicable(
        described.iter().copied().filter(|r| {
            r.kind == "completion"
                && (r.shell.as_deref() == Some(shell) || r.shells.iter().any(|s| s == shell))
        }),
        artifact,
    );
    let mut spec_entries: Vec<_> = described
        .iter()
        .copied()
        .filter(|r| r.kind == "cli-spec")
        .collect();
    // The specification ranks the static sources of a spec as it ranks a
    // shipped script's: the archive the release signed, then a signed asset,
    // then the source repository. Document order breaks ties within a rank.
    spec_entries.sort_by_key(|r| match r.source() {
        Some(ResourceSource::Archive) => 0,
        Some(ResourceSource::Asset) => 1,
        Some(ResourceSource::Repo) => 2,
        _ => 3,
    });
    let completions = || completion_entries.iter().copied();
    let for_shell =
        |r: &Resource| r.shell.as_deref() == Some(shell) || r.shells.iter().any(|s| s == shell);
    let mut sources = Vec::new();
    for rank in [
        ResourceSource::Archive,
        ResourceSource::Asset,
        ResourceSource::Repo,
    ] {
        for r in completions().filter(|r| r.source() == Some(rank) && for_shell(r)) {
            if let Some(path) = resource_path(install_path, r) {
                sources.push(CompletionSource::File(path));
            }
        }
    }
    let specs = || {
        spec_entries
            .iter()
            .copied()
            .filter_map(|r| Some((r, r.format.clone()?, r.bin.clone()?)))
    };
    for (r, format, bin) in specs().filter(|(r, ..)| r.source() != Some(ResourceSource::Exec)) {
        if let Some(path) = resource_path(install_path, r) {
            sources.push(CompletionSource::Spec { format, bin, path });
        }
    }
    let substitute = |argv: &[String]| -> Vec<String> {
        argv.iter().map(|a| a.replace("{shell}", shell)).collect()
    };
    for r in completions().filter(|r| r.source() == Some(ResourceSource::Exec) && for_shell(r)) {
        sources.push(CompletionSource::Exec(
            substitute(&r.exec),
            r.env
                .iter()
                .map(|(k, v)| (k.clone(), v.replace("{shell}", shell)))
                .collect(),
        ));
    }
    for (r, format, bin) in specs().filter(|(r, ..)| r.source() == Some(ResourceSource::Exec)) {
        sources.push(CompletionSource::SpecExec {
            format,
            bin,
            argv: substitute(&r.exec),
            env: r
                .env
                .iter()
                .map(|(k, v)| (k.clone(), v.replace("{shell}", shell)))
                .collect(),
        });
    }
    sources
}

fn names_tool(backend: &dyn Backend, name: &str) -> bool {
    backend.ba().short == name || backend.tool_name() == name || backend.id() == name
}

/// The active, installed tool called `name`, or the one providing an
/// executable called `name`.
async fn find_tool(
    config: &Arc<Config>,
    ts: &Toolset,
    name: &str,
) -> Result<(Arc<dyn Backend>, ToolVersion)> {
    if let Some(found) = ts.which(config, name).await {
        return Ok(found);
    }
    let by_name = ts
        .list_current_installed_versions(config)
        .into_iter()
        .find(|(b, _)| names_tool(b.as_ref(), name));
    match by_name {
        Some(found) => Ok(found),
        None => bail!("{name} is not an active, installed tool or one of their executables"),
    }
}

/// Bound both generated resources and completion scripts read from disk.
pub(crate) const MAX_RESOURCE_BYTES: usize = 4 * 1024 * 1024;

/// Run one of the tool's own executables and return what it printed.
async fn run_tool(
    config: &Arc<Config>,
    backend: &Arc<dyn Backend>,
    tv: &ToolVersion,
    argv: &[String],
    env: &BTreeMap<String, String>,
) -> Result<String> {
    let Some((program, args)) = argv.split_first() else {
        bail!("an exec entry with no command");
    };
    let Some(path) = backend.which(config, tv, program).await? else {
        bail!("{} has no executable called {program}", tv.style());
    };
    run_resource_command(
        &path,
        args,
        env,
        &tv.install_path(),
        std::time::Duration::from_secs(5),
    )
    .await
}

/// Run vendor resource generation outside the user's project, without
/// input, under a deadline. Empty output is a failed source, never a cache hit.
///
/// A command that ran to its end and exited non-zero or printed nothing fails with
/// [`NoScript`](crate::tool_completions::NoScript): running it again gives the same. One
/// that could not be started, or passed the deadline or the size limit, fails with an
/// ordinary error.
pub(crate) async fn run_resource_command(
    path: &Path,
    args: &[String],
    env: &BTreeMap<String, String>,
    install_path: &Path,
    timeout: std::time::Duration,
) -> Result<String> {
    use crate::tool_completions::NoScript;

    let work = tempfile::tempdir()?;
    let output = CmdLineRunner::new(path)
        .args(args)
        .envs(env)
        .prepend_path(vec![install_path.join(MISE_BINS_DIR)])?
        .current_dir(work.path())
        .with_timeout(timeout)
        .output_isolated(MAX_RESOURCE_BYTES)
        .await?;
    if !output.status.success() {
        return Err(NoScript(format!(
            "command exited with non-zero status: {}",
            output.status
        ))
        .into());
    }
    let output = String::from_utf8(output.stdout)?.trim_end().to_string();
    if output.trim().is_empty() {
        return Err(NoScript("resource command produced no output".to_string()).into());
    }
    Ok(output)
}

/// Derive a completion script from a CLI spec with the consumer's own
/// tooling. Only the `usage` format is known.
fn derive_from_spec(format: &str, bin: &str, spec: &Path, shell: &str) -> Result<String> {
    if format != "usage" {
        bail!("mise cannot derive completions from a {format} spec");
    }
    // Validate before returning a loader, so an invalid preferred spec still
    // falls through to another resource source.
    file::read_to_string(spec)?
        .parse::<usage::Spec>()
        .map_err(|err| err!("invalid usage specification: {err}"))?;
    let shell = usage_rs::complete::Shell::from_name(shell)
        .ok_or_else(|| err!("unsupported completion shell: {shell}"))?;
    let path = completions::encode_spec_path(spec);
    let script = usage_rs::script::script_for("mise", bin, shell);
    Ok(script.replace(
        " __complete_word__ ",
        &format!(" __usage_complete_word {path} "),
    ))
}

/// The `shell` completion script for `tool`, from the packslip of the
/// version that is active right now.
fn completion_bin<'a>(statement: &'a Statement, tool: Option<&'a str>) -> Option<&'a str> {
    tool.map(packslip::command_name)
        .filter(|name| {
            statement
                .predicate
                .artifacts
                .iter()
                .flat_map(|a| &a.bin)
                .any(|b| b.name == *name)
        })
        .or_else(|| statement.sole_bin())
}

/// Where what mise generates from an install is kept: in mise's cache, keyed
/// by the install's path, not in the install. The install is what
/// `verify_installs` hashes and what a restored build cache brings back, so a
/// completion script a shell evaluates must not live in it, and a read-only
/// install can still have its completions generated.
///
/// `identity` is what the install holds ([`install_identity`]): a path that
/// is reinstalled with other artifacts or relinked gets another directory,
/// so a script generated by the old binary is never read for the new one.
fn generated_dir(install_path: &Path, identity: &str) -> PathBuf {
    let key = mise_util::hash::hash_sha256_to_str(&format!(
        "{}\0{identity}",
        install_path.to_string_lossy()
    ));
    crate::dirs::CACHE
        .join("packslip-generated")
        .join(&key[..16])
}

/// The signed statement and the artifact selected from it, which decide the
/// binary an install holds.
fn install_identity(
    install_path: &Path,
    statement: &Statement,
    artifact: Option<&Artifact>,
) -> String {
    // The nonce of the install that made the files: a reinstall at the same
    // path has another, so nothing generated from the old one is read.
    let instance =
        std::fs::read_to_string(install_path.join(crate::backend::packslip::INSTANCE_FILE))
            .unwrap_or_default();
    let text = serde_json::to_string(&(statement, artifact, instance)).unwrap_or_default();
    mise_util::hash::hash_sha256_to_str(&text)
}

fn completion_cache_path(
    install_path: &Path,
    identity: &str,
    tool: &str,
    shell: &str,
) -> Result<PathBuf> {
    let bin = packslip::command_name(tool);
    if !file::is_plain_file_name(bin) || !file::is_plain_file_name(shell) {
        bail!("invalid completion cache identity");
    }
    Ok(generated_dir(install_path, identity)
        .join("completions")
        .join(bin)
        .join(format!("{shell}.completion")))
}

pub async fn completion_script(config: &Arc<Config>, tool: &str, shell: &str) -> Result<Script> {
    find_completion(config, tool, shell, Lookup::Script).await
}

/// Fails where [`completion_script`] is sure to, as far as that can be told without
/// running the tool.
pub async fn check_completion(config: &Arc<Config>, tool: &str, shell: &str) -> Result<()> {
    find_completion(config, tool, shell, Lookup::Check).await?;
    Ok(())
}

async fn find_completion(
    config: &Arc<Config>,
    tool: &str,
    shell: &str,
    lookup: Lookup,
) -> Result<Script> {
    if let Some(script) = crate::tool_completions::global_script(config, tool, shell) {
        return script;
    }
    let ts = config.get_toolset().await?;
    let (backend, tv) = match find_tool(config, ts, tool).await {
        Ok(found) => found,
        Err(_) if tool == "mise" => {
            crate::tool_completions::ensure_not_off(config, tool, shell)?;
            let shell = usage_rs::complete::Shell::from_name(shell)
                .ok_or_else(|| err!("unsupported completion shell: {shell}"))?;
            return Ok(usage_rs::script::script("mise", shell).into());
        }
        Err(err) => return Err(err),
    };
    // `tool` is a command (`rg`) or names the tool (`ripgrep`, its backend id). The
    // declarations are keyed by command, so the second is resolved to the command they
    // have for that tool.
    let named = packslip::command_name(tool);
    // A Windows interpreter script is a command even though mise cannot
    // spawn it directly. Preserve tool-name lookup for an undeclared script
    // named after the tool when another command supplies the completion.
    let alias = names_tool(backend.as_ref(), tool)
        && backend.which_spawnable(config, &tv, named).await?.is_none()
        && (backend.which(config, &tv, named).await?.is_none()
            || (!crate::tool_completions::has_declaration(config, &tv, named)
                && statement(&tv.install_path())?.is_none()));
    let resolved = if alias {
        crate::tool_completions::ensure_not_off(config, named, shell)?;
        crate::tool_completions::command_of(config, &backend, &tv, shell).await?
    } else {
        None
    };
    let command = resolved.as_deref().unwrap_or(named);
    // What `[completions]` declares for the command replaces what the release ships.
    if let Some(script) =
        crate::tool_completions::script(config, &backend, &tv, command, shell, lookup).await?
    {
        return Ok(script);
    }
    let install_path = tv.install_path();
    let Some(statement) = statement(&install_path)? else {
        if let Some(script) =
            crate::tool_completions::registry_script(config, &backend, &tv, command, shell, lookup)
                .await?
        {
            return Ok(script);
        }
        crate::tool_completions::ensure_registry_not_gated(
            config, &backend, &tv, command, shell, alias,
        )
        .await?;
        bail!(
            "mise does not know the {shell} completion of {}: it was not installed from a packslip, and neither [completions] nor the registry says how {command} prints one",
            tv.style()
        );
    };
    let artifact = selected_artifact(
        &statement,
        &install_path,
        tv.request.options().get_string("variant").as_deref(),
    );
    let sources = completion_sources(
        &statement,
        &install_path,
        shell,
        artifact.as_ref(),
        Some(command),
    );
    if sources.is_empty() {
        // What the registry says about the command is the default for what the release
        // does not describe.
        if let Some(script) =
            crate::tool_completions::registry_script(config, &backend, &tv, command, shell, lookup)
                .await?
        {
            return Ok(script);
        }
        crate::tool_completions::ensure_registry_not_gated(
            config, &backend, &tv, command, shell, alias,
        )
        .await?;
        if declares_completion(&statement, shell) {
            bail!(
                "the packslip of {} declares a {shell} completion, but none of the files it names are in the install: the resource fetch failed or was skipped",
                tv.style()
            );
        }
        bail!(
            "the packslip of {} declares no {shell} completion",
            tv.style()
        );
    }
    // A completion is asked for the moment a shell completes the command,
    // which is when the user was going to run it anyway, so an `exec`
    // source runs on demand with no setting; the specification's Running
    // an exec entry says so. Because it runs the tool, its result is
    // cached beside the install so the command runs once per version and
    // shell rather than at every tab.
    let bin = completion_bin(&statement, Some(command)).ok_or_else(|| {
        err!(
            "{} provides several executables; name the command to complete",
            tv.style()
        )
    })?;
    // The request may have named the tool, and this is the first place its command is
    // known: one the config turns off stays off.
    crate::tool_completions::ensure_not_off(config, bin, shell)?;
    let identity = install_identity(&install_path, &statement, artifact.as_ref());
    let cache = completion_cache_path(&install_path, &identity, bin, shell)?;
    // Nothing below happens until a source that runs the tool comes up. A
    // system or shared install is read-only, and a completion that is simply
    // a file in it has to stay readable there: taking the lock first would
    // ask to write to the install before reading anything from it.
    // `None` until the first source that runs the tool, and `Some(None)`
    // where the install cannot be written to and so cannot be locked.
    let mut generating: Option<Option<fslock::LockFile>> = None;
    let mut skipped = Vec::new();
    // Whether asking again could end differently: a source failed for a reason other
    // than its generator having run and printed no script.
    let mut may_pass = false;
    for source in sources {
        let ran_tool = matches!(
            source,
            CompletionSource::Exec(..) | CompletionSource::SpecExec { .. }
        );
        if ran_tool && lookup == Lookup::Check {
            // Nothing is run, so what can be told is whether there is a cached script
            // or an executable to print one. A source with neither is passed over, as it
            // would be once tried.
            if file::read_to_string(&cache).is_ok_and(|cached| !cached.trim().is_empty()) {
                return Ok(String::new().into());
            }
            let program = match &source {
                CompletionSource::Exec(argv, _) => argv.first(),
                CompletionSource::SpecExec { format, argv, .. } => {
                    // The command may well be there, but usage is the one format mise
                    // derives a script from.
                    if format != "usage" {
                        skipped.push(format!("mise derives no completion from a {format} spec"));
                        may_pass = true;
                        continue;
                    }
                    argv.first()
                }
                _ => None,
            };
            let reason = match program {
                // as run_tool says of it
                None => "an exec entry with no command".to_string(),
                Some(program) => match backend.which(config, &tv, program).await? {
                    // the file a run would pick, which on Windows may be one the OS
                    // cannot start
                    Some(path) if file::can_execute_directly(&path) => {
                        return Ok(String::new().into());
                    }
                    Some(path) => format!("{} cannot be started", file::display_path(&path)),
                    None => format!("{} has no executable called {program}", tv.style()),
                },
            };
            skipped.push(reason);
            may_pass = true;
            continue;
        }
        if ran_tool && generating.is_none() {
            generating = Some(lock_generation(&cache).await);
            // An empty entry is what an interrupted generation leaves behind,
            // not a completion; reading it back would hide every source below.
            if let Ok(cached) = file::read_to_string(&cache)
                && !cached.trim().is_empty()
            {
                return Ok(cached.into());
            }
        }
        let attempt = match source {
            CompletionSource::File(path) => file::read_to_string(&path),
            CompletionSource::Spec { format, bin, path } => {
                derive_from_spec(&format, &bin, &path, shell)
            }
            CompletionSource::Exec(argv, env) => run_tool(config, &backend, &tv, &argv, &env).await,
            CompletionSource::SpecExec {
                format,
                bin,
                argv,
                env,
            } => {
                // Any failure here is one more reason to try the next source,
                // not the end of the search. The spec is kept in the install:
                // a script derived from it names the file at completion time,
                // so it has to outlive this command.
                async {
                    if !file::is_plain_file_name(&bin) || !file::is_plain_file_name(&format) {
                        bail!("cli-spec entry names {bin:?} in format {format:?}");
                    }
                    let spec = run_tool(config, &backend, &tv, &argv, &env).await?;
                    // A spec generated for one shell, as `{shell}` in the
                    // command allows, is not the spec for another, and two
                    // shells generating at once must not read each other's
                    // half-written file. `shell` is a plain file name: the
                    // cache path above refuses anything else.
                    let dir = generated_dir(&install_path, &identity)
                        .join("specs")
                        .join(shell);
                    file::create_dir_all(&dir)?;
                    let path = dir.join(format!("{bin}.{format}"));
                    file::write_atomic(&path, &spec)?;
                    derive_from_spec(&format, &bin, &path, shell)
                }
                .await
            }
        };
        match attempt {
            Ok(script) if script.trim().is_empty() => {
                skipped.push("nothing was printed".to_string())
            }
            Ok(script) => {
                if ran_tool
                    && let Some(dir) = cache.parent()
                    && file::create_dir_all(dir).is_ok()
                {
                    let _ = file::write_atomic(&cache, &script);
                }
                return Ok(script.into());
            }
            Err(err) => {
                may_pass |= !crate::tool_completions::is_no_script(&err);
                skipped.push(err.to_string());
            }
        }
    }
    let message = format!(
        "no usable {shell} completion for {}: {}",
        tv.style(),
        skipped.join("; ")
    );
    if may_pass {
        bail!(message);
    }
    // Every source is a file with nothing in it or a generator that ran and gave none.
    Err(crate::tool_completions::NoScript(message).into())
}

/// Take turns generating, so that of the shells completing one command at
/// once the first runs the tool and the rest read what it cached. The lock
/// lives beside the cache, shared by every process that shares the install,
/// and is taken off the runtime's threads.
///
/// A read-only install cannot be locked and does not need to be: nothing
/// will be cached there either, so each shell generates its own script
/// rather than being refused a completion.
pub(crate) async fn lock_generation(cache: &Path) -> Option<fslock::LockFile> {
    let lock_path = cache.with_extension("lock");
    let taken = tokio::task::spawn_blocking(move || -> Result<fslock::LockFile> {
        if let Some(dir) = lock_path.parent() {
            file::create_dir_all(dir)?;
        }
        let mut lock = fslock::LockFile::open(&lock_path)?;
        lock.lock()?;
        Ok(lock)
    })
    .await;
    match taken {
        Ok(Ok(lock)) => Some(lock),
        Ok(Err(err)) => {
            debug!("generating a completion without a lock: {err}");
            None
        }
        Err(err) => {
            debug!("generating a completion without a lock: {err}");
            None
        }
    }
}

pub(crate) fn completion_ident(tool: &str) -> String {
    tool.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() {
                char::from(byte).to_string()
            } else {
                format!("_{byte:02x}")
            }
        })
        .collect()
}

/// A stub the shell loads by name, which asks mise for the real script at
/// completion time, so it follows whichever version of the tool is active.
/// It carries the marker usage's installer looks for, so re-installing
/// replaces it rather than refusing a foreign file.
///
/// In zsh and bash the vendor's script replaces the stub while it completes
/// and the stub is put back afterwards, so the next completion asks mise
/// again and a version switch in another directory is followed on the next
/// tab. fish reads the script in a child shell of its own, and PowerShell
/// puts this completer back after delegating, for the same reason: neither
/// keeps the registrations of a version that is no longer the active one.
pub fn stub(tool: &str, shell: usage_rs::complete::Shell) -> Result<String> {
    use usage_rs::complete::Shell;
    let note = format!("mise completes {tool} with whichever version of it is active");
    let by = format!(
        "@generated by usage's installer for `mise completion {} --tool {tool} --install`",
        shell.as_str()
    );
    let ident = completion_ident(tool);
    let loader = format!("__mise_load_{ident}");
    // Where activation registers this stub, it first saves the completion the command
    // had under this name ([`completions::saved_name`]). A stub installed as a file has
    // nothing saved, and the name is unset.
    let saved = completions::saved_name(tool);
    let no_script = crate::tool_completions::NO_SCRIPT_STATUS;
    let loader_env = crate::tool_completions::LOADER_ENV;
    // What the fish loader's child shell exits with for any other failure of mise's.
    let other_failure = no_script + 1;
    let helpers = completions::zsh_helpers_name(tool);
    let forget = completions::zsh_forget_helpers(tool);
    let shadowed = completions::zsh_shadowed_name(tool);
    let stub = match shell {
        Shell::Zsh => format!(
            r#"#compdef {tool}
# {note}.
# {by}
# The vendor's script takes over this function while it completes; the stub
# is put back afterwards, so the next completion asks mise again.
local __mise_stub="${{functions[_{tool}]}}"
local __mise_matches="${{compstate[nmatches]:-0}}"
# Loaded in a function of its own: a `return` in the vendor's script ends
# that function, not this one, so the stub is always put back below.
local __mise_status=0
{loader}() {{
  local __mise_script
  __mise_script="$({loader_env}=1 command mise completion zsh --tool '{tool}' 2>/dev/null)" || __mise_status=$?
  # A vendor's script may define a helper function only where none of that
  # name exists yet, as the ones clap generates do, and would then complete
  # with the helpers of another version, or of the completion the command
  # had before. So the shell's functions are first put back as they were
  # before the script read last.
  {forget}
  local -a __mise_before __mise_names
  local __mise_name __mise_line __mise_source
  if [[ -n $__mise_script ]]; then
    # The names this script defines are found in a subshell that keeps only
    # the functions zsh has not loaded yet. Functions of those names in this
    # shell are set aside, to be put back when this script is forgotten.
    # The script's own commands may fail there, where compdef is gone too,
    # and what it prints is dropped so it is not read as a name.
    # Each is listed with the file it came from, quoted to keep it on one line.
    __mise_names=(${{(f)"$({{
      for __mise_name in ${{(k)functions}}; do
        [[ ${{functions[$__mise_name]}} == 'builtin autoload -X'* ]] || unfunction -- $__mise_name
      done
      {{
        eval "$__mise_script" >/dev/null
      }} always {{
        for __mise_name in ${{(k)functions}}; do
          [[ ${{functions[$__mise_name]}} == 'builtin autoload -X'* ]] || print -r -- $__mise_name$'\t'${{(q)functions_source[$__mise_name]-}}
        done
      }}
    }} 2>/dev/null)"}}) || :
    typeset -gA {shadowed}
    for __mise_line in $__mise_names; do
      __mise_name=${{__mise_line%%$'\t'*}} __mise_source=${{(Q)__mise_line#*$'\t'}}
      [[ $__mise_name != '_{tool}' && $__mise_name != '{loader}' ]] && (( ${{+functions[$__mise_name]}} )) || continue
      # A function zsh loaded while the script ran, as _arguments, is the
      # shell's own where both come from the same file, and stays. For one
      # the shell has not loaded yet, a subshell loads it to see which.
      if [[ $__mise_source == */"$__mise_name" ]]; then
        if [[ ${{functions[$__mise_name]}} == 'builtin autoload -X'* ]]; then
          [[ $__mise_source != "$(autoload +X -- $__mise_name 2>/dev/null; print -r -- ${{functions_source[$__mise_name]-}})" ]] || continue
        else
          [[ $__mise_source != "${{functions_source[$__mise_name]-}}" ]] || continue
        fi
      fi
      {shadowed}[$__mise_name]=${{functions[$__mise_name]}}
      unfunction -- $__mise_name
    done
  fi
  # The functions the script defines are noted, to be removed with it.
  __mise_before=(${{(k)functions}})
  {{
    eval "$__mise_script"
  }} always {{
    typeset -ga {helpers}
    {helpers}=(${{${{(k)functions}}:|__mise_before}})
  }}
}}
{loader} "$@"
local __mise_fn="${{_comps[{tool}]:-_{tool}}}"
local __mise_ret=0
if [[ "${{compstate[nmatches]:-0}}" != "$__mise_matches" ]]; then
  # The script completed on its own, as one that checks funcstack does
  # when it finds itself inside _{tool}; calling it again would double
  # every candidate.
  :
elif [[ "$__mise_fn" != _{tool} || "${{functions[_{tool}]}}" != "$__mise_stub" ]]; then
  "$__mise_fn" "$@"
  __mise_ret=$?
elif [[ $__mise_status != 0 && -n ${{{saved}:-}} && -z ${{__mise_fallback_{ident}:-}} ]]; then
  # mise had no script to give. The stub took the place of a completion the
  # command already had, and that one handles this completion. A script mise
  # did give that completed in place with nothing to offer is the answer, and
  # is left as it is.
  # What it had may be this stub again, installed as a file. The call below
  # sees this variable and does not fall back a second time.
  local __mise_fallback_{ident}=1
  if [[ -n ${{{saved}_function:-}} ]]; then
    functions[_{tool}]="${{{saved}_function}}"
  else
    unfunction _{tool}
  fi
  compdef -- "${{{saved}}}" '{tool}'
  if (( ${{+functions[${{{saved}}}]}} )); then
    "${{{saved}}}" "$@"
    __mise_ret=$?
  fi
  # That status says mise has no script for this version of {tool} and will
  # not have one by asking again, so the completion it had stays until mise
  # next registers. Any other failure may pass, and the stub is put back
  # below to ask again at the next completion.
  if [[ $__mise_status == {no_script} ]]; then
    return $__mise_ret
  fi
fi
functions[_{tool}]="$__mise_stub"
compdef _{tool} '{tool}'
return $__mise_ret
"#
        ),
        Shell::Bash => {
            let func = format!("__mise_complete_{ident}");
            format!(
                r#"# {note}.
# {by}
# The vendor's script registers its own completer, which handles this
# completion; the stub is put back at the next prompt, so the next asks mise
# again.
# Hands a completion to the registration now in place for {tool}.
{func}_hand_over() {{
  # Since 4.1 bash retries a completion whose function returns 124, with the
  # registration then current, options and all.
  if ((BASH_VERSINFO[0] > 4 || (BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] >= 1))); then
    return 124
  fi
  # An older bash, such as the 3.2 of macOS, does not retry and would offer
  # nothing, so the registration is run from here: its function, or the
  # words compgen makes of its other options.
  local __mise_spec __mise_function=' -F ([^ ]+)' __mise_options='^complete(( -o [a-z]+)*)'
  __mise_spec=$(complete -p '{tool}' 2>/dev/null)
  # bash 4.0 has compopt, which gives the completion in progress the
  # registration's options. Before it nothing does, and they apply from the
  # next completion at this prompt on.
  if [[ $__mise_spec =~ $__mise_options ]] && type compopt >/dev/null 2>&1; then
    local __mise_option
    for __mise_option in ${{BASH_REMATCH[1]}}; do
      [[ $__mise_option == -o ]] || compopt -o "$__mise_option" 2>/dev/null
    done
  fi
  if [[ $__mise_spec =~ $__mise_function ]]; then
    "${{BASH_REMATCH[1]}}" "$@"
    return 0
  fi
  __mise_spec=${{__mise_spec#complete }}
  # compgen splits a word list with the shell's own IFS, so only its output
  # is read a line at a time.
  local __mise_word
  COMPREPLY=()
  while IFS= read -r __mise_word; do
    COMPREPLY[${{#COMPREPLY[@]}}]=$__mise_word
  done < <(eval "compgen ${{__mise_spec% *}} -- \"\$2\"" 2>/dev/null)
  return 0
}}
# Puts the stub back at the next prompt.
{func}_restub_later() {{
  {func}_restub() {{
    # Runs first at the prompt, so this is the last command's status,
    # which a prompt that shows it must get back unchanged.
    local __mise_status=$?
    complete -F {func} '{tool}'
    if declare -p PROMPT_COMMAND 2>/dev/null | grep -q '^declare -a'; then
      local __mise_i
      for __mise_i in "${{!PROMPT_COMMAND[@]}}"; do
        [[ ${{PROMPT_COMMAND[__mise_i]}} == "{func}_restub" ]] && unset 'PROMPT_COMMAND[__mise_i]'
      done
    else
      PROMPT_COMMAND=${{PROMPT_COMMAND//{func}_restub;/}}
    fi
    return $__mise_status
  }}
  if declare -p PROMPT_COMMAND 2>/dev/null | grep -q '^declare -a'; then
    PROMPT_COMMAND=("{func}_restub" "${{PROMPT_COMMAND[@]}}")
  else
    PROMPT_COMMAND="{func}_restub;${{PROMPT_COMMAND:-}}"
  fi
}}
{func}() {{
  local __mise_script __mise_status=0
  __mise_script=$({loader_env}=1 command mise completion bash --tool '{tool}' 2>/dev/null) || __mise_status=$?
  eval "$__mise_script"
  local __mise_spec
  __mise_spec=$(complete -p '{tool}' 2>/dev/null)
  if [[ -n $__mise_spec && $__mise_spec != *{func}* ]]; then
    # The vendor's registration is in place now, options and all, and this
    # completion is handed to it below. The stub comes back at the next
    # prompt, so later completions ask mise again and a version switch is
    # followed.
    {func}_restub_later
    {func}_hand_over "$@"
    return $?
  fi
  # mise had no script to give. Where the stub took the place of a completion
  # the command already had, that one is put back and handles this
  # completion. Not when what it had was this loader, from a stub installed
  # as a file: bash would retry into it without end.
  if [[ -n ${{{saved}:-}} && ${{{saved}}} != *{func}* ]]; then
    complete -r '{tool}' 2>/dev/null || :
    eval "${{{saved}}}"
    # That status says mise has no script for this version of {tool} and will
    # not have one by asking again, so the completion it had stays until mise
    # next registers. Any other failure may pass, and the stub comes back at
    # the next prompt to ask again.
    [[ $__mise_status == {no_script} ]] || {func}_restub_later
    {func}_hand_over "$@"
    return $?
  fi
  # With nothing to go back to, stay registered and offer nothing this time.
  complete -F {func} '{tool}'
  return 0
}}
complete -F {func} '{tool}'
"#
            )
        }
        Shell::Fish => format!(
            r#"# {note}.
# {by}
# The vendor's script is read in a child shell, once per completion, so its
# registrations and helper functions never outlive the version they came
# from and a version switch in another directory is followed at the next tab.
# It is piped straight into `source`: held in a variable first, a script of
# several hundred kilobytes takes seconds to read.
function {loader}
    set -l __mise_fish (status fish-path)
    set -l __mise_line (commandline --current-process --cut-at-cursor | string collect --allow-empty)
    # An empty completion path keeps the child from autoloading this stub.
    $__mise_fish --no-config -c '
        set fish_complete_path
        {loader_env}=1 command mise completion fish --tool $argv[1] 2>/dev/null | source
        set -l __mise_status $pipestatus[1]
        test $__mise_status -eq {no_script}; and exit {no_script}
        test $__mise_status -ne 0; and exit {other_failure}
        complete --do-complete "$argv[2]"
        exit 0
    ' -- '{tool}' $__mise_line
    set -l __mise_status $status
    # mise had no script to give. Where the stub took the place of completions
    # the command already had, those are put back and handle this completion.
    if test $__mise_status -ne 0; and set -q {saved}[1]; and not string match -q -- '*{loader}*' ${saved}
        complete -e -c '{tool}'
        for __mise_rule in ${saved}
            eval $__mise_rule
        end
        complete --do-complete "$__mise_line"
        # That status says mise has no script for this version of {tool} and
        # will not have one by asking again, so the completions it had stay
        # until mise next registers. Any other failure may pass, and the stub
        # is put back to ask again at the next completion.
        if test $__mise_status -ne {no_script}
            complete -e -c '{tool}'
            complete -c '{tool}' -f -a '({loader})'
        end
    end
end
complete -c '{tool}' -f -a '({loader})'
"#
        ),
        Shell::PowerShell => format!(
            r#"# {note}.
# {by}
# The vendor's script registers its own completer, which handles this
# completion; this one is put back afterwards, so the next completion asks
# mise again and a version switch in another directory is followed.
function global:{loader} {{
    param($wordToComplete, $commandAst, $cursorPosition)
    # A script that registers nothing for this command would otherwise reach
    # this completer again through TabExpansion2, without end.
    if ($global:{loader}_busy) {{ return }}
    $global:{loader}_busy = $true
    $__mise_stay = $true
    $__mise_handed = $false
    try {{
        $env:{loader_env} = '1'
        try {{
            $__mise_script = @(& mise completion powershell --tool '{tool}' 2>$null) -join "`n"
        }} finally {{
            $env:{loader_env} = $null
        }}
        $__mise_status = $LASTEXITCODE
        $__mise_saved = Get-Variable -Scope Global -Name '{saved}' -ValueOnly -ErrorAction Ignore
        if ($__mise_script) {{
            Invoke-Expression $__mise_script
        }} elseif ($null -ne $__mise_saved) {{
            # mise had no script to give. This completer took the place of one
            # the command already had, and that one handles this completion.
            Register-ArgumentCompleter -Native -CommandName '{tool}' -ScriptBlock $__mise_saved
            $__mise_handed = $true
            # That status says mise has no script for this version of {tool}
            # and will not have one by asking again, so the completer it had
            # stays until mise next registers. Any other failure may pass, and
            # this one is put back below to ask again.
            if ($__mise_status -eq {no_script}) {{ $__mise_stay = $false }}
        }}
        if ($__mise_script -or $__mise_handed) {{
            $__mise_cursor = $cursorPosition - $commandAst.Extent.StartOffset
            $__mise_line = $commandAst.Extent.Text.PadRight([Math]::Max($commandAst.Extent.Text.Length, $__mise_cursor))
            (TabExpansion2 -inputScript $__mise_line -cursorColumn $__mise_cursor).CompletionMatches
        }}
    }} finally {{
        if ($__mise_stay) {{
            Register-ArgumentCompleter -Native -CommandName '{tool}' -ScriptBlock $function:{loader}
        }}
        $global:{loader}_busy = $false
    }}
}}
Register-ArgumentCompleter -Native -CommandName '{tool}' -ScriptBlock $function:{loader}
"#
        ),
        _ => bail!(
            "{} loads completions eagerly, so mise cannot leave it a stub; redirect `mise completion {} --tool {tool}` yourself",
            shell.as_str(),
            shell.as_str()
        ),
    };
    Ok(stub)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A loader falls back for good only where asking again gives the same, so a
    /// generator that ran and gave no script is told apart from one that did not finish.
    #[cfg(unix)]
    #[tokio::test]
    async fn only_a_generator_that_finished_has_no_script() {
        let install = tempfile::tempdir().unwrap();
        let run = |script: &'static str, timeout: u64| {
            let install = install.path().to_path_buf();
            async move {
                run_resource_command(
                    Path::new("/bin/sh"),
                    &["-c".to_string(), script.to_string()],
                    &BTreeMap::new(),
                    &install,
                    std::time::Duration::from_millis(timeout),
                )
                .await
            }
        };
        assert_eq!(run("echo script", 5000).await.unwrap(), "script");
        let failed = run("exit 1", 5000).await.unwrap_err();
        assert!(crate::tool_completions::is_no_script(&failed), "{failed}");
        let silent = run("true", 5000).await.unwrap_err();
        assert!(crate::tool_completions::is_no_script(&silent), "{silent}");
        let slow = run("sleep 5", 200).await.unwrap_err();
        assert!(!crate::tool_completions::is_no_script(&slow), "{slow}");
    }

    #[tokio::test]
    async fn test_fetch_text_returns_the_body_of_a_reachable_url() {
        let _config = crate::config::Config::get().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/packslip.sigstore.json")
            .with_status(200)
            .with_body("{}")
            .create_async()
            .await;
        let url = format!("{}/packslip.sigstore.json", server.url());
        assert_eq!(fetch_text(&url).await.unwrap(), "{}");
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_fetch_text_refuses_a_document_larger_than_a_manifest() {
        let _config = crate::config::Config::get().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/packslip.sigstore.json")
            .with_status(200)
            .with_body(" ".repeat(MAX_MANIFEST_BYTES as usize + 1))
            .create_async()
            .await;
        let url = format!("{}/packslip.sigstore.json", server.url());
        let err = fetch_text(&url).await.unwrap_err();
        assert!(
            err.to_string().contains("is larger than 4.0 MiB"),
            "{err:#}"
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_fetch_text_surfaces_the_failure_of_a_url_with_no_github_fallback() {
        // Nothing but a github.com release download has an API asset endpoint to
        // retry at, so the original error is what the caller sees.
        let _config = crate::config::Config::get().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/packslip.sigstore.json")
            .with_status(404)
            .create_async()
            .await;
        let url = format!("{}/packslip.sigstore.json", server.url());
        let err = fetch_text(&url).await.unwrap_err();
        assert!(
            crate::http::error_code(&err) == Some(404),
            "expected a 404, got {err:#}"
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn an_asset_the_release_does_not_carry_is_missing_not_unavailable() {
        use crate::config::SettingsExt;
        use crate::config::settings::SettingsPartial;
        use confique::Layer;
        let _config = crate::config::Config::get().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        let _settings = crate::test::SettingsGuard::lock();
        let mut settings = SettingsPartial::empty();
        settings.http_retries = Some(0);
        settings.url_replacements = Some(indexmap::indexmap! {
            "https://github.com".to_string() => server.url(),
            "https://api.github.com".to_string() => format!("{}/api", server.url()),
        });
        Settings::reset(Some(settings));
        for repo in ["listed", "down", "late"] {
            server
                .mock(
                    "GET",
                    format!("/skill-owner/{repo}/releases/download/v1/guide.skill.tar.gz").as_str(),
                )
                .with_status(503)
                .expect_at_least(1)
                .create_async()
                .await;
        }
        server
            .mock("GET", "/api/repos/skill-owner/listed/releases/tags/v1")
            .with_body(
                r#"{"tag_name":"v1","draft":false,"prerelease":false,"created_at":"2026-01-01T00:00:00Z","assets":[{"name":"tool.tar.gz","browser_download_url":"https://github.com/skill-owner/listed/releases/download/v1/tool.tar.gz","url":"https://api.github.com/repos/skill-owner/listed/releases/assets/1"}]}"#,
            )
            .create_async()
            .await;
        server
            .mock("GET", "/api/repos/skill-owner/down/releases/tags/v1")
            .with_status(503)
            .create_async()
            .await;
        let dir = tempfile::tempdir().unwrap();
        let fetch = |repo: &str| {
            let url = format!(
                "https://github.com/skill-owner/{repo}/releases/download/v1/guide.skill.tar.gz"
            );
            let dest = dir.path().join(repo);
            async move {
                download_file(&url, &dest, None, None, None)
                    .await
                    .unwrap_err()
            }
        };
        // A release mise read before the file was uploaded is not the last word.
        let release = |assets: &str| {
            format!(
                r#"{{"tag_name":"v1","draft":false,"prerelease":false,"created_at":"2026-01-01T00:00:00Z","assets":[{assets}]}}"#
            )
        };
        let asset = |name: &str, id: u8| {
            format!(
                r#"{{"name":"{name}","browser_download_url":"https://github.com/skill-owner/late/releases/download/v1/{name}","url":"https://api.github.com/repos/skill-owner/late/releases/assets/{id}"}}"#
            )
        };
        let early = server
            .mock("GET", "/api/repos/skill-owner/late/releases/tags/v1")
            .with_body(release(&asset("tool.tar.gz", 1)))
            .create_async()
            .await;
        crate::github::get_release_with_versions_host("skill-owner/late", "v1", false)
            .await
            .unwrap();
        early.remove_async().await;
        server
            .mock("GET", "/api/repos/skill-owner/late/releases/tags/v1")
            .with_body(release(&asset("guide.skill.tar.gz", 2)))
            .create_async()
            .await;
        server
            .mock("GET", "/api/repos/skill-owner/late/releases/assets/2")
            .with_body("guide")
            .create_async()
            .await;
        let late = dir.path().join("late");
        download_file(
            "https://github.com/skill-owner/late/releases/download/v1/guide.skill.tar.gz",
            &late,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read_to_string(&late).unwrap(), "guide");

        let missing = fetch("listed").await;
        assert!(!crate::http::is_unavailable(&missing), "{missing:#}");
        assert!(
            missing.to_string().contains("has no file at"),
            "{missing:#}"
        );
        let down = fetch("down").await;
        assert!(crate::http::is_unavailable(&down), "{down:#}");
    }

    #[tokio::test]
    async fn test_fetch_repo_dir_does_not_nest_a_call_per_directory() {
        use crate::config::SettingsExt;
        use crate::config::settings::SettingsPartial;
        use confique::Layer;
        // Deeper than a call per directory gets on a test thread's stack.
        const DEPTH: usize = 64;
        let _config = crate::config::Config::get().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        let _settings = crate::test::SettingsGuard::lock();
        let mut settings = SettingsPartial::empty();
        settings.url_replacements = Some(indexmap::indexmap! {
            "https://api.github.com".to_string() => server.url(),
        });
        Settings::reset(Some(settings));
        server
            .mock("GET", "/repos/o/r/contents/skill?ref=c")
            .with_body(r#"[{"name":"SKILL.md","type":"file"},{"name":"a","type":"dir"}]"#)
            .create_async()
            .await;
        server
            .mock("GET", "/repos/o/r/contents/skill/SKILL.md?ref=c")
            .with_body("skill")
            .create_async()
            .await;
        let mut rel = "skill/a".to_string();
        for _ in 1..DEPTH {
            server
                .mock("GET", format!("/repos/o/r/contents/{rel}?ref=c").as_str())
                .with_body(r#"[{"name":"a","type":"dir"}]"#)
                .create_async()
                .await;
            rel.push_str("/a");
        }
        server
            .mock("GET", format!("/repos/o/r/contents/{rel}?ref=c").as_str())
            .with_body(r#"[{"name":"notes.md","type":"file"}]"#)
            .create_async()
            .await;
        server
            .mock(
                "GET",
                format!("/repos/o/r/contents/{rel}/notes.md?ref=c").as_str(),
            )
            .with_body("notes")
            .create_async()
            .await;
        let dir = tempfile::tempdir().unwrap();
        let pr = crate::ui::progress_report::QuietReport::new();
        fetch_repo_dir(
            RepoCommit::github("o/r", "c"),
            "skill",
            &dir.path().join("skill"),
            &pr,
        )
        .await
        .unwrap();
        let notes = dir.path().join(rel).join("notes.md");
        assert_eq!(file::read_to_string(notes).unwrap(), "notes");
    }

    #[tokio::test]
    async fn test_fetch_repo_dir_fetches_the_root() {
        use crate::config::SettingsExt;
        use crate::config::settings::SettingsPartial;
        use confique::Layer;
        let _config = crate::config::Config::get().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        let _settings = crate::test::SettingsGuard::lock();
        let mut settings = SettingsPartial::empty();
        settings.url_replacements = Some(indexmap::indexmap! {
            "https://api.github.com".to_string() => server.url(),
        });
        Settings::reset(Some(settings));
        for (path, body) in [
            (
                "/repos/o/r/contents/?ref=c",
                r#"[{"name":"SKILL.md","type":"file"},{"name":"refs","type":"dir"}]"#,
            ),
            ("/repos/o/r/contents/SKILL.md?ref=c", "skill"),
            (
                "/repos/o/r/contents/refs?ref=c",
                r#"[{"name":"notes.md","type":"file"}]"#,
            ),
            ("/repos/o/r/contents/refs/notes.md?ref=c", "notes"),
        ] {
            server
                .mock("GET", path)
                .with_body(body)
                .create_async()
                .await;
        }
        let dir = tempfile::tempdir().unwrap();
        let pr = crate::ui::progress_report::QuietReport::new();
        fetch_repo_dir(RepoCommit::github("o/r", "c"), "", dir.path(), &pr)
            .await
            .unwrap();
        let read = |rel: &str| file::read_to_string(dir.path().join(rel)).unwrap();
        assert_eq!(read("SKILL.md"), "skill");
        assert_eq!(read("refs/notes.md"), "notes");
    }

    #[tokio::test]
    async fn a_repository_skill_is_held_to_its_signed_files() {
        use crate::config::SettingsExt;
        use crate::config::settings::SettingsPartial;
        use confique::Layer;
        let _config = crate::config::Config::get().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        let _settings = crate::test::SettingsGuard::lock();
        let mut settings = SettingsPartial::empty();
        settings.http_retries = Some(0);
        settings.url_replacements = Some(indexmap::indexmap! {
            "https://api.github.com".to_string() => server.url(),
        });
        Settings::reset(Some(settings));
        for (path, body) in [
            (
                "/repos/o/r/contents/skills/s?ref=abc",
                r#"[{"name":"SKILL.md","type":"file"},{"name":"unlisted.md","type":"file"},{"name":"refs","type":"dir"}]"#,
            ),
            ("/repos/o/r/contents/skills/s/SKILL.md?ref=abc", "skill"),
            ("/repos/o/r/contents/skills/s/unlisted.md?ref=abc", "x"),
            (
                "/repos/o/r/contents/skills/s/refs?ref=abc",
                r#"[{"name":"notes.md","type":"file"}]"#,
            ),
            (
                "/repos/o/r/contents/skills/s/refs/notes.md?ref=abc",
                "notes",
            ),
        ] {
            server
                .mock("GET", path)
                .with_body(body)
                .expect_at_least(1)
                .create_async()
                .await;
        }
        let backend = crate::backend::packslip::PackslipBackend::from_arg(
            crate::args::BackendArg::from("packslip:github.com/o/r"),
        );
        let mut statement = statement_with(r#"[{"kind":"skill","name":"s","repo":"skills/s"}]"#);
        statement.predicate.source = Some(packslip::Source {
            repo: "https://github.com/o/r".into(),
            commit: Some("abc".into()),
            tag: None,
        });
        // The payload as signed, with the files `Statement` leaves out.
        let signed = |files: &[(&str, &str)]| {
            let mut payload = serde_json::to_value(&statement).unwrap();
            if !files.is_empty() {
                let files: Vec<_> = files
                    .iter()
                    .map(|(path, content)| ResourceFile::new(*path, content.as_bytes()))
                    .collect();
                payload["predicate"]["resources"][0]["files"] = serde_json::json!(files);
            }
            serde_json::to_vec(&payload).unwrap()
        };
        let install_at = async |root: &Path, signed: &[u8]| {
            let mut tv = crate::backend::static_helpers::test_tool_version(&backend, "1", &[]);
            tv.install_path = Some(root.to_path_buf());
            fetch_files(
                &tv,
                &statement,
                Some(signed),
                None,
                &crate::ui::progress_report::QuietReport::new(),
            )
            .await
        };
        let install = async |signed: &[u8]| {
            let root = tempfile::tempdir().unwrap();
            let fetched = install_at(root.path(), signed).await;
            let skill = root.path().join(RESOURCES_DIR).join("repo/skills/s");
            (root, skill, fetched)
        };

        let listed = signed(&[("SKILL.md", "skill"), ("refs/notes.md", "notes")]);
        let (_root, skill, fetched) = install(&listed).await;
        fetched.unwrap();
        assert!(skill.join("refs/notes.md").is_file());
        assert!(!skill.join("unlisted.md").exists());

        // A different file fails the install, and nothing of the skill stays.
        let changed = signed(&[("SKILL.md", "skill"), ("refs/notes.md", "other")]);
        let (_root, skill, fetched) = install(&changed).await;
        let err = format!("{:#}", fetched.unwrap_err());
        assert!(err.contains("does not match the packslip"), "{err}");
        assert!(err.contains("refs/notes.md: sha256 is"), "{err}");
        assert!(!skill.exists());

        // One the repository does not have leaves the skill missing, and the
        // list stays through a retry that comes to the same.
        let more = signed(&[("SKILL.md", "skill"), ("gone.md", "")]);
        let (root, skill, fetched) = install(&more).await;
        fetched.unwrap();
        assert!(!skill.exists());
        install_at(root.path(), &more).await.unwrap();
        assert_eq!(kept_payload(root.path()).unwrap(), Some(more));
        // A list that is at hand replaces the one kept from before.
        let other = signed(&[("SKILL.md", "skill"), ("missing.md", "")]);
        install_at(root.path(), &other).await.unwrap();
        assert_eq!(kept_payload(root.path()).unwrap(), Some(other));
        // Nor does a file that is there already pass for a checked one.
        file::create_dir_all(&skill).unwrap();
        file::write(skill.join("SKILL.md"), "not the skill").unwrap();
        // Once the skill is there, the list is no longer kept.
        install_at(root.path(), &listed).await.unwrap();
        assert_eq!(
            file::read_to_string(skill.join("SKILL.md")).unwrap(),
            "skill"
        );
        assert_eq!(kept_payload(root.path()).unwrap(), None);

        // A packslip without the list is taken as before.
        let (_root, skill, fetched) = install(&signed(&[])).await;
        fetched.unwrap();
        assert!(skill.join("unlisted.md").is_file());

        // An outage keeps the list for the install that fetches the skill
        // later, and that install is held to it.
        server.reset();
        let down = server
            .mock("GET", mockito::Matcher::Any)
            .with_status(503)
            .expect_at_least(1)
            .create_async()
            .await;
        let (root, _, fetched) = install(&changed).await;
        fetched.unwrap();
        assert_eq!(kept_payload(root.path()).unwrap(), Some(changed));
        down.assert_async().await;
    }

    #[test]
    fn the_innermost_listed_skill_decides_about_a_file() {
        let outer = [ResourceFile::new("SKILL.md", b"outer")];
        let inner = [ResourceFile::new("a.md", b"inner")];
        for skills in [
            [("skills/s", &outer[..]), ("skills/s/inner", &inner[..])],
            [("skills/s/inner", &inner[..]), ("skills/s", &outer[..])],
        ] {
            let found = |rel| {
                in_listed_skill(rel, &skills)
                    .map(|(within, file)| (within, file.map(|f| f.digest.sha256.as_str())))
            };
            let digest = inner[0].digest.sha256.as_str();
            assert_eq!(found("skills/s/inner/a.md"), Some(("a.md", Some(digest))));
            assert_eq!(found("skills/s/b.md"), Some(("b.md", None)));
            assert_eq!(found("skills/sibling.md"), None);
            // One directory on macOS and Windows, but not one the list names.
            assert_eq!(found("Skills/S/SKILL.md"), Some(("SKILL.md", None)));
            assert_eq!(found("skills/s/Inner/a.md"), Some(("a.md", None)));
        }
    }

    #[test]
    fn a_missing_inner_skill_fails_only_where_it_is_required() {
        let outer = [ResourceFile::new("SKILL.md", b"skill")];
        let inner = [
            ResourceFile::new("SKILL.md", b"skill"),
            ResourceFile::new("a.md", b"a"),
        ];
        let skills = [
            ("skills/s", &outer[..]),
            ("skills/s/inner", &inner[..]),
            ("skills/other", &outer[..]),
        ];
        let dir = tempfile::tempdir().unwrap();
        let check = |required| check_signed_skills(dir.path(), "skills/s", &skills, required);
        assert!(check(false).is_err());
        file::write(dir.path().join("SKILL.md"), "skill").unwrap();
        check(false).unwrap();
        assert!(check(true).is_err());

        // A file of it that was fetched by itself is not the skill, and stays.
        let a = dir.path().join("inner/a.md");
        file::create_dir_all(dir.path().join("inner")).unwrap();
        file::write(&a, "a").unwrap();
        check(false).unwrap();
        assert!(a.is_file());
        assert!(check(true).is_err());
        // Unless the outer skill lists what is missing.
        let both = [
            ResourceFile::new("SKILL.md", b"skill"),
            ResourceFile::new("inner/SKILL.md", b"skill"),
        ];
        let skills = [("skills/s", &both[..]), ("skills/s/inner", &inner[..])];
        assert!(check_signed_skills(dir.path(), "skills/s", &skills, false).is_err());

        let skill_md = dir.path().join("inner/SKILL.md");
        file::write(&skill_md, "skill").unwrap();
        check(false).unwrap();
        check(true).unwrap();
        file::write(&skill_md, "changed").unwrap();
        assert!(check(false).unwrap_err().is::<WrongSkillFile>());
        assert!(check(true).is_err());
        file::write(&skill_md, "skill").unwrap();
        file::remove_file(&a).unwrap();
        assert!(check(false).is_err());
    }

    #[test]
    fn the_innermost_list_decides_which_files_of_nested_skills_stay() {
        let list = |paths: &[&str]| -> Vec<_> {
            paths
                .iter()
                .map(|path| ResourceFile::new(*path, b"x"))
                .collect()
        };
        let all = [
            "SKILL.md",
            "extra/a.md",
            "inner/SKILL.md",
            "inner/draft.md",
            "inner/deep/SKILL.md",
            "inner/deep/y.md",
            "inner/deep/refs/z.md",
        ];
        let own = list(&["SKILL.md"]);
        let deep = list(&["SKILL.md", "y.md"]);
        // Whether or not a skill lists the files of the ones inside it.
        for outer in [own.clone(), list(&[&all[..1], &all[2..]].concat())] {
            let mut skills = [
                ("s", &outer[..]),
                ("s/inner", &own[..]),
                ("s/inner/deep", &deep[..]),
            ];
            for _ in 0..skills.len() {
                skills.rotate_left(1);
                let dir = tempfile::tempdir().unwrap();
                for path in all {
                    let path = dir.path().join(path);
                    file::create_dir_all(path.parent().unwrap()).unwrap();
                    file::write(path, "x").unwrap();
                }
                // As GitHub's listing shows a directory of symlinks, and a
                // bundle does not.
                file::create_dir_all(dir.path().join("links/more")).unwrap();
                // The second time, for an install that is there already.
                for required in [true, false] {
                    check_signed_skills(dir.path(), "s", &skills, required).unwrap();
                    let left: Vec<_> = walkdir::WalkDir::new(dir.path())
                        .min_depth(1)
                        .sort_by_file_name()
                        .into_iter()
                        .map(|entry| {
                            let entry = entry.unwrap();
                            let path = entry.path().strip_prefix(dir.path()).unwrap();
                            path.to_string_lossy().replace('\\', "/")
                        })
                        .collect();
                    assert_eq!(
                        left,
                        [
                            "SKILL.md",
                            "inner",
                            "inner/SKILL.md",
                            "inner/deep",
                            "inner/deep/SKILL.md",
                            "inner/deep/y.md",
                        ]
                    );
                }
            }
        }
        // A skill that lists nothing keeps its files, but not those a skill
        // inside it leaves out.
        let dir = tempfile::tempdir().unwrap();
        file::create_dir_all(dir.path().join("inner")).unwrap();
        file::create_dir_all(dir.path().join("empty")).unwrap();
        for path in ["a.md", "inner/SKILL.md", "inner/draft.md"] {
            file::write(dir.path().join(path), "x").unwrap();
        }
        let skills = [("s/inner", &own[..])];
        check_signed_skills(dir.path(), "s", &skills, false).unwrap();
        assert!(dir.path().join("a.md").is_file());
        assert!(dir.path().join("empty").is_dir());
        assert!(dir.path().join("inner/SKILL.md").is_file());
        assert!(!dir.path().join("inner/draft.md").exists());
    }

    #[tokio::test]
    async fn other_sources_do_not_get_around_a_skills_signed_files() {
        use crate::config::SettingsExt;
        use crate::config::settings::SettingsPartial;
        use confique::Layer;
        let _config = crate::config::Config::get().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        let _settings = crate::test::SettingsGuard::lock();
        let mut settings = SettingsPartial::empty();
        settings.http_retries = Some(0);
        settings.url_replacements = Some(indexmap::indexmap! {
            "https://api.github.com".to_string() => server.url(),
            "https://raw.githubusercontent.com".to_string() => format!("{}/raw", server.url()),
        });
        Settings::reset(Some(settings));
        let listing = r#"[{"name":"SKILL.md","type":"file"},{"name":"a.md","type":"file"}]"#;
        for (path, body) in [
            (
                "/repos/o/r/contents/skills?ref=abc",
                r#"[{"name":"SKILL.md","type":"file"},{"name":"s","type":"dir"}]"#,
            ),
            ("/repos/o/r/contents/skills/SKILL.md?ref=abc", "outer"),
            ("/repos/o/r/contents/skills/s?ref=abc", listing),
            ("/repos/o/r/contents/skills/s/SKILL.md?ref=abc", "skill"),
            ("/repos/o/r/contents/skills/s/a.md?ref=abc", "a"),
            (
                "/repos/o/r/contents/skills/d?ref=abc",
                r#"[{"name":"SKILL.md","type":"file"},{"name":"refs","type":"dir"}]"#,
            ),
            ("/repos/o/r/contents/skills/d/SKILL.md?ref=abc", "skill"),
            (
                "/repos/o/r/contents/skills/d/refs?ref=abc",
                r#"[{"name":"b.md","type":"file"}]"#,
            ),
            ("/repos/o/r/contents/skills/d/refs/b.md?ref=abc", "b"),
            ("/raw/o/r/abc/skills/s/a.md", "a"),
            ("/raw/o/r/abc/skills/s/extra.md", "extra"),
            ("/raw/o/r/abc/skills/sibling.md", "sibling"),
        ] {
            server
                .mock("GET", path)
                .with_body(body)
                .create_async()
                .await;
        }
        server
            .mock("GET", "/repos/o/r/contents/skills/down?ref=abc")
            .with_status(503)
            .create_async()
            .await;
        let backend = crate::backend::packslip::PackslipBackend::from_arg(
            crate::args::BackendArg::from("packslip:github.com/o/r"),
        );
        // Installs `resources`, the first skill of which lists `files`.
        let install = async |resources: &str, files: &[(&str, &str)]| {
            let mut statement = statement_with(resources);
            statement.predicate.source = Some(packslip::Source {
                repo: "https://github.com/o/r".into(),
                commit: Some("abc".into()),
                tag: None,
            });
            let index = statement
                .predicate
                .resources
                .iter()
                .position(|r| r.kind == "skill")
                .unwrap();
            let mut payload = serde_json::to_value(&statement).unwrap();
            let files: Vec<_> = files
                .iter()
                .map(|(path, content)| ResourceFile::new(*path, content.as_bytes()))
                .collect();
            payload["predicate"]["resources"][index]["files"] = serde_json::json!(files);
            let payload = serde_json::to_vec(&payload).unwrap();
            let root = tempfile::tempdir().unwrap();
            let mut tv = crate::backend::static_helpers::test_tool_version(&backend, "1", &[]);
            tv.install_path = Some(root.path().to_path_buf());
            let fetched = fetch_files(
                &tv,
                &statement,
                Some(&payload),
                None,
                &crate::ui::progress_report::QuietReport::new(),
            )
            .await;
            let present = fetched_resources_present(&tv, &statement, None);
            (root, payload, fetched, present)
        };
        let files = [("SKILL.md", "skill"), ("a.md", "a")];

        // A resource of its own does not add a file to the skill's directory.
        let (root, _, fetched, present) = install(
            r#"[
            {"kind":"skill","name":"s","repo":"skills/s"},
            {"kind":"doc","repo":"skills/s/a.md"},
            {"kind":"doc","repo":"skills/s/extra.md"},
            {"kind":"doc","repo":"Skills/S/extra.md"},
            {"kind":"doc","repo":"skills/sibling.md"}
        ]"#,
            &files,
        )
        .await;
        fetched.unwrap();
        let repo = root.path().join(RESOURCES_DIR).join("repo/skills");
        assert!(repo.join("s/a.md").is_file());
        assert!(!repo.join("s/extra.md").exists());
        // Checked by the file, since a case-insensitive filesystem has only the
        // one directory.
        let other_case = root.path().join(RESOURCES_DIR).join("repo/Skills/S");
        assert!(!other_case.join("extra.md").exists());
        assert!(repo.join("sibling.md").is_file());
        // Leaving that file out on purpose does not make the install a partial one.
        assert!(present);
        assert!(
            root.path()
                .join(RESOURCES_DIR)
                .join(LEFT_OUT_FILE)
                .is_file()
        );

        // One that arrives with the skill is not recorded, though it was looked
        // at first, and neither is one that an earlier try left out.
        let (root, payload, fetched, present) = install(
            r#"[
            {"kind":"doc","repo":"skills/s/SKILL.md"},
            {"kind":"skill","name":"s","repo":"skills/s"}
        ]"#,
            &files,
        )
        .await;
        fetched.unwrap();
        assert!(present);
        let record = root.path().join(RESOURCES_DIR).join(LEFT_OUT_FILE);
        assert!(!record.exists());
        std::fs::write(&record, r#"["skills/s/SKILL.md"]"#).unwrap();
        let mut tv = crate::backend::static_helpers::test_tool_version(&backend, "1", &[]);
        tv.install_path = Some(root.path().to_path_buf());
        let statement: Statement = serde_json::from_slice(&payload).unwrap();
        let pr = crate::ui::progress_report::QuietReport::new();
        fetch_files(&tv, &statement, None, None, &pr).await.unwrap();
        assert!(!record.exists());

        // A directory of the skill is not the file a resource names, whichever
        // of the two comes first.
        for resources in [
            r#"[
            {"kind":"doc","repo":"skills/d/refs"},
            {"kind":"skill","name":"d","repo":"skills/d"}
        ]"#,
            r#"[
            {"kind":"skill","name":"d","repo":"skills/d"},
            {"kind":"doc","repo":"skills/d/refs"}
        ]"#,
        ] {
            let files = [("SKILL.md", "skill"), ("refs/b.md", "b")];
            let (root, _, fetched, present) = install(resources, &files).await;
            fetched.unwrap();
            assert!(present);
            let resources = root.path().join(RESOURCES_DIR);
            assert!(resources.join("repo/skills/d/refs/b.md").is_file());
            assert_eq!(
                file::read_to_string(resources.join(LEFT_OUT_FILE)).unwrap(),
                r#"["skills/d/refs"]"#
            );
        }

        // Nor does it bring one with another digest, fetched before the skill.
        let (root, _, fetched, _) = install(
            r#"[
            {"kind":"doc","repo":"skills/s/a.md"},
            {"kind":"skill","name":"s","repo":"skills/s"}
        ]"#,
            &[("SKILL.md", "skill"), ("a.md", "changed")],
        )
        .await;
        let err = fetched.unwrap_err().to_string();
        assert!(err.contains("a.md: sha256 is"), "{err}");
        let repo = root.path().join(RESOURCES_DIR).join("repo/skills");
        assert!(!repo.join("s/a.md").exists());

        // Nor does a skill around it that lists no files, fetched after it.
        let (root, _, fetched, _) = install(
            r#"[
            {"kind":"skill","name":"s","repo":"skills/s"},
            {"kind":"skill","name":"outer","repo":"skills"}
        ]"#,
            &[("SKILL.md", "skill")],
        )
        .await;
        fetched.unwrap();
        let repo = root.path().join(RESOURCES_DIR).join("repo/skills");
        assert!(repo.join("SKILL.md").is_file());
        assert!(repo.join("s/SKILL.md").is_file());
        assert!(!repo.join("s/a.md").exists());

        // A fallback does not end the wait for the source before it, so the
        // list stays for the install that fetches it.
        let (root, payload, fetched, _) = install(
            r#"[
            {"kind":"skill","name":"s","repo":"skills/down"},
            {"kind":"skill","name":"s","repo":"skills/s"}
        ]"#,
            &files,
        )
        .await;
        fetched.unwrap();
        let repo = root.path().join(RESOURCES_DIR).join("repo/skills");
        assert!(repo.join("s/SKILL.md").is_file());
        assert_eq!(kept_payload(root.path()).unwrap(), Some(payload));

        // Another skill's retry goes through this one's files again, so the
        // list stays for it as well.
        let (root, payload, fetched, _) = install(
            r#"[
            {"kind":"skill","name":"s","repo":"skills/s"},
            {"kind":"skill","name":"unlisted","repo":"skills/down"}
        ]"#,
            &files,
        )
        .await;
        fetched.unwrap();
        let repo = root.path().join(RESOURCES_DIR).join("repo/skills");
        assert!(repo.join("s/SKILL.md").is_file());
        assert_eq!(kept_payload(root.path()).unwrap(), Some(payload));
    }

    #[tokio::test]
    async fn test_fetch_repo_dir_refuses_a_directory_without_skill_md() {
        use crate::config::SettingsExt;
        use crate::config::settings::SettingsPartial;
        use confique::Layer;
        let _config = crate::config::Config::get().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        let _settings = crate::test::SettingsGuard::lock();
        let mut settings = SettingsPartial::empty();
        settings.url_replacements = Some(indexmap::indexmap! {
            "https://api.github.com".to_string() => server.url(),
        });
        Settings::reset(Some(settings));
        server
            .mock("GET", "/repos/o/r/contents/?ref=c")
            .with_body(r#"[{"name":"README.md","type":"file"},{"name":"src","type":"dir"}]"#)
            .create_async()
            .await;
        // nothing in it is fetched
        let rest = server
            .mock(
                "GET",
                mockito::Matcher::Regex("^/repos/o/r/contents/[^?]".into()),
            )
            .expect(0)
            .create_async()
            .await;
        let dir = tempfile::tempdir().unwrap();
        let pr = crate::ui::progress_report::QuietReport::new();
        let err = fetch_repo_dir(
            RepoCommit::github("o/r", "c"),
            "",
            &dir.path().join("skill"),
            &pr,
        )
        .await
        .unwrap_err();
        assert_eq!(err.to_string(), "the root of o/r at c holds no SKILL.md");
        rest.assert_async().await;
    }

    #[tokio::test]
    async fn a_skill_from_mise_versions_is_used_only_once_checked() {
        use crate::config::SettingsExt;
        use crate::config::settings::SettingsPartial;
        use base64::prelude::*;
        use confique::Layer;
        const COMMIT: &str = "0fcd81954543cce79e4777fda01ad3d32872efcf";
        let _config = crate::config::Config::get().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        let _settings = crate::test::SettingsGuard::lock();
        let host = server.url();
        let replace = |more: &[&str]| {
            let mut settings = SettingsPartial::empty();
            settings.http_retries = Some(0);
            settings.use_versions_host = Some(true);
            settings.url_replacements = Some(
                ["https://mise-versions.jdx.dev"]
                    .iter()
                    .chain(more)
                    .map(|replaced| {
                        // keeps the query a rule's match ends at
                        let query = if replaced.ends_with('?') { "/?" } else { "" };
                        (replaced.to_string(), format!("{host}{query}"))
                    })
                    .collect(),
            );
            Settings::reset(Some(settings));
        };
        replace(&[]);
        let files: Vec<_> = [
            ("SKILL.md", "skill"),
            ("refs/deep/notes.md", "notes"),
            ("../outside.md", "x"),
            ("refs/../../outside.md", "x"),
            ("refs\\outside.md", "x"),
            ("", "x"),
        ]
        .iter()
        .map(|(path, text)| {
            serde_json::json!({"path": path, "content": BASE64_STANDARD.encode(text)})
        })
        .collect();
        let bundle = serde_json::json!({ "files": files }).to_string();
        // As many files as are allowed, but not with the directories they are in.
        let scattered: Vec<_> = (0..600)
            .map(|i| format!("d{i}/f"))
            .chain(["SKILL.md".to_string()])
            .map(|path| serde_json::json!({"path": path, "content": BASE64_STANDARD.encode("skill")}))
            .collect();
        let scattered = serde_json::json!({ "files": scattered }).to_string();
        let streams: Vec<_> = ["SKILL.md", "SKILL.md:hidden"]
            .iter()
            .map(|path| serde_json::json!({"path": path, "content": BASE64_STANDARD.encode("skill")}))
            .collect();
        let streams = serde_json::json!({ "files": streams }).to_string();
        // The right files, in more than mise-versions sends for any skill.
        let huge = format!("{bundle}{}", " ".repeat(8 * 1024 * 1024));
        let mut asked = vec![];
        for (dir, status, body) in [
            ("skills/huge", 200, huge.as_str()),
            ("skills/scattered", 200, scattered.as_str()),
            ("skills/streams", 200, streams.as_str()),
            ("skills/s", 200, bundle.as_str()),
            ("skills/refused", 404, "No skill bundle: too-large"),
            ("skills/down", 503, ""),
            (
                "skills/garbled",
                200,
                r#"{"files":[{"path":"SKILL.md","content":"!"}]}"#,
            ),
        ] {
            let route = format!("/api/github/repos/o/r/skill/{COMMIT}/{dir}");
            asked.push(
                server
                    .mock("GET", route.as_str())
                    .with_status(status)
                    .with_body(body)
                    .expect(if dir == "skills/s" { 4 } else { 1 })
                    .create_async()
                    .await,
            );
        }
        // Reading the skill from GitHub starts with this listing, which has
        // nothing to fetch.
        let listing = server
            .mock(
                "GET",
                mockito::Matcher::Regex("^/(api/github/)?repos/o/r/contents/".into()),
            )
            .with_body(r#"[{"name":"README.md","type":"file"}]"#)
            .expect(11)
            .create_async()
            .await;
        let root = tempfile::tempdir().unwrap();
        let dest = root.path().join("skill");
        let fetch = async |dir: &str, check: Option<SkillCheck<'_>>| {
            let _ = file::remove_all(&dest);
            file::create_dir_all(&dest).unwrap();
            let pr = crate::ui::progress_report::QuietReport::new();
            fetch_skill_dir(RepoCommit::github("o/r", COMMIT), dir, &dest, &pr, check).await
        };
        let from_github = |fetched: Result<()>| {
            let err = fetched.unwrap_err();
            assert!(err.is::<NoSkillMd>(), "{err:#}");
            // nothing mise-versions sent is left
            assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0);
        };

        let wanted = |dir: &Path| {
            assert_eq!(file::read_to_string(dir.join("SKILL.md"))?, "skill");
            Ok(())
        };
        fetch("skills/s", Some(&wanted)).await.unwrap();
        let notes = dest.join("refs/deep/notes.md");
        assert_eq!(file::read_to_string(notes).unwrap(), "notes");
        let written = walkdir::WalkDir::new(root.path())
            .into_iter()
            .filter(|entry| entry.as_ref().unwrap().file_type().is_file())
            .count();
        assert_eq!(written, 2);

        from_github(fetch("skills/s", Some(&|_: &Path| bail!("not the files"))).await);
        for dir in [
            "skills/refused",
            "skills/down",
            "skills/garbled",
            "skills/scattered",
            "skills/streams",
            "skills/huge",
        ] {
            from_github(fetch(dir, Some(&wanted)).await);
        }
        // With nothing to check the files against, mise-versions is not asked.
        from_github(fetch("skills/s", None).await);
        // Nor when the user sends requests for GitHub's files elsewhere.
        replace(&["https://raw.githubusercontent.com"]);
        from_github(fetch("skills/s", Some(&wanted)).await);
        // Even for one file, or one directory inside the skill.
        for path in [
            "contents/skills/s/refs/deep/notes.md",
            "contents/skills/s/refs?",
        ] {
            replace(&[&format!("https://api.github.com/repos/o/r/{path}")]);
            from_github(fetch("skills/s", Some(&wanted)).await);
        }
        listing.assert_async().await;
        for mock in asked {
            mock.assert_async().await;
        }
    }

    /// A skill around another lists a file that the inner one's list leaves out,
    /// which is no reason to refuse the outer one once that file is gone.
    #[tokio::test]
    async fn a_skill_from_mise_versions_may_hold_another() {
        use crate::config::SettingsExt;
        use crate::config::settings::SettingsPartial;
        use base64::prelude::*;
        use confique::Layer;
        const COMMIT: &str = "0fcd81954543cce79e4777fda01ad3d32872efcf";
        let _config = crate::config::Config::get().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        let _settings = crate::test::SettingsGuard::lock();
        let mut settings = SettingsPartial::empty();
        settings.http_retries = Some(0);
        settings.use_versions_host = Some(true);
        settings.url_replacements = Some(indexmap::indexmap! {
            "https://mise-versions.jdx.dev".to_string() => server.url(),
        });
        Settings::reset(Some(settings));
        let files = [
            ("SKILL.md", "outer"),
            ("inner/SKILL.md", "inner"),
            ("inner/draft.md", "draft"),
        ];
        let bundle: Vec<_> = files
            .iter()
            .map(|(path, text)| {
                serde_json::json!({"path": path, "content": BASE64_STANDARD.encode(text)})
            })
            .collect();
        let mirror = server
            .mock(
                "GET",
                format!("/api/github/repos/o/r/skill/{COMMIT}/skills/s").as_str(),
            )
            .with_body(serde_json::json!({ "files": bundle }).to_string())
            .create_async()
            .await;
        let mut statement = statement_with(
            r#"[
            {"kind":"skill","name":"s","repo":"skills/s"},
            {"kind":"skill","name":"inner","repo":"skills/s/inner"}
        ]"#,
        );
        statement.predicate.source = Some(packslip::Source {
            repo: "https://github.com/o/r".into(),
            commit: Some(COMMIT.into()),
            tag: None,
        });
        let mut payload = serde_json::to_value(&statement).unwrap();
        let listed = files.map(|(path, text)| ResourceFile::new(path, text.as_bytes()));
        payload["predicate"]["resources"][0]["files"] = serde_json::json!(listed);
        payload["predicate"]["resources"][1]["files"] =
            serde_json::json!([ResourceFile::new("SKILL.md", b"inner")]);
        let backend = crate::backend::packslip::PackslipBackend::from_arg(
            crate::args::BackendArg::from("packslip:github.com/o/r"),
        );
        let root = tempfile::tempdir().unwrap();
        let mut tv = crate::backend::static_helpers::test_tool_version(&backend, "1", &[]);
        tv.install_path = Some(root.path().to_path_buf());
        fetch_files(
            &tv,
            &statement,
            Some(&serde_json::to_vec(&payload).unwrap()),
            None,
            &crate::ui::progress_report::QuietReport::new(),
        )
        .await
        .unwrap();
        let skill = root.path().join(RESOURCES_DIR).join("repo/skills/s");
        assert!(skill.join("SKILL.md").is_file());
        assert!(skill.join("inner/SKILL.md").is_file());
        assert!(!skill.join("inner/draft.md").exists());
        mirror.assert_async().await;
    }

    #[tokio::test]
    async fn test_fetch_repo_dir_stops_when_the_listings_never_end() {
        use crate::config::SettingsExt;
        use crate::config::settings::SettingsPartial;
        use confique::Layer;
        let _config = crate::config::Config::get().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        let _settings = crate::test::SettingsGuard::lock();
        let mut settings = SettingsPartial::empty();
        settings.url_replacements = Some(indexmap::indexmap! {
            "https://api.github.com".to_string() => server.url(),
        });
        Settings::reset(Some(settings));
        // Every directory holds more directories and never a file, which is
        // the one thing the commit could contradict.
        const WIDTH: usize = 32;
        let body = (0..WIDTH)
            .map(|i| format!(r#"{{"name":"d{i}","type":"dir"}}"#))
            .join(",");
        server
            .mock("GET", "/repos/o/r/contents/skill?ref=c")
            .with_body(format!(r#"[{{"name":"SKILL.md","type":"file"}},{body}]"#))
            .create_async()
            .await;
        server
            .mock("GET", "/repos/o/r/contents/skill/SKILL.md?ref=c")
            .with_body("skill")
            .create_async()
            .await;
        // the skill's own listing names one entry more than the others
        let listings = server
            .mock(
                "GET",
                mockito::Matcher::Regex("^/repos/o/r/contents/skill/d".into()),
            )
            .with_body(format!("[{body}]"))
            .expect((MAX_REPO_DIR_ENTRIES - WIDTH - 1) / WIDTH + 1)
            .create_async()
            .await;
        let dir = tempfile::tempdir().unwrap();
        let pr = crate::ui::progress_report::QuietReport::new();
        let err = fetch_repo_dir(
            RepoCommit::github("o/r", "c"),
            "skill",
            &dir.path().join("skill"),
            &pr,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("files and directories"),
            "expected the entry limit, got {err:#}"
        );
        listings.assert_async().await;
    }

    #[test]
    fn test_sign_in_page_is_recognized_only_at_a_github_release_url() {
        const RELEASE: &str = "https://github.com/o/r/releases/download/v1/t.tar.gz";
        const PAGE: &[u8] = b"<!DOCTYPE html>\n<html lang=\"en\">";
        assert!(is_sign_in_page(RELEASE, PAGE));
        assert!(is_sign_in_page(RELEASE, b"  \n<html>"));
        // A signed manifest is JSON and an artifact is an archive; neither is
        // a page, so neither is mistaken for one.
        assert!(!is_sign_in_page(
            RELEASE,
            br#"{"payloadType":"application"}"#
        ));
        assert!(!is_sign_in_page(RELEASE, &[0x1f, 0x8b, 0x08, 0x00]));
        // Elsewhere there is no API endpoint to retry at, and a publisher is
        // free to serve whatever it signed.
        assert!(!is_sign_in_page(
            "https://tool.example.com/packslip.json",
            PAGE
        ));
    }

    #[tokio::test]
    async fn test_download_file_writes_a_reachable_url_to_disk() {
        let _config = crate::config::Config::get().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/tool.tar.gz")
            .with_status(200)
            .with_body("payload")
            .create_async()
            .await;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("tool.tar.gz");
        let url = format!("{}/tool.tar.gz", server.url());
        download_file(&url, &dest, None, None, None).await.unwrap();
        assert_eq!(file::read_to_string(&dest).unwrap(), "payload");
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_release_downloads_fall_back_after_one_browser_retry() {
        use crate::config::SettingsExt;
        use crate::config::settings::SettingsPartial;
        use confique::Layer;

        let _config = crate::config::Config::get().await.unwrap();
        let mut server = mockito::Server::new_async().await;
        let _settings = crate::test::SettingsGuard::lock();
        let mut settings = SettingsPartial::empty();
        settings.http_retries = Some(4);
        settings.url_replacements = Some(indexmap::indexmap! {
            "https://github.com".to_string() => format!("{}/browser", server.url()),
            "https://api.github.com".to_string() => format!("{}/api", server.url()),
        });
        Settings::reset(Some(settings));

        let repo = format!(
            "test/packslip-download-fallback-{}",
            server.socket_address().port()
        );
        let files = ["tool.tar.gz", "tool.bash", "packslip.sigstore.json"];
        let browser = |name: &str| format!("https://github.com/{repo}/releases/download/v1/{name}");
        let api = |id| format!("https://api.github.com/repos/{repo}/releases/assets/{id}");
        let metadata = serde_json::json!({
            "tag_name": "v1",
            "draft": false,
            "prerelease": false,
            "created_at": "2026-11-01T00:00:00Z",
            "assets": files.iter().enumerate().map(|(id, name)| serde_json::json!({
                "name": name,
                "browser_download_url": browser(name),
                "url": api(id),
            })).collect::<Vec<_>>(),
        });
        let release = server
            .mock(
                "GET",
                format!("/api/repos/{repo}/releases/tags/v1").as_str(),
            )
            .with_body(metadata.to_string())
            .expect(1)
            .create_async()
            .await;

        let dir = tempfile::tempdir().unwrap();
        for (id, name) in files.into_iter().enumerate() {
            let browser_download = server
                .mock(
                    "GET",
                    format!("/browser/{repo}/releases/download/v1/{name}").as_str(),
                )
                .with_status(504)
                .expect(2)
                .create_async()
                .await;
            let api_download = server
                .mock(
                    "GET",
                    format!("/api/repos/{repo}/releases/assets/{id}").as_str(),
                )
                .match_header("accept", "application/octet-stream")
                .with_body(name)
                .create_async()
                .await;
            let url = browser(name);
            let content = if name == "packslip.sigstore.json" {
                fetch_text(&url).await.unwrap()
            } else {
                let dest = dir.path().join(name);
                download_file(&url, &dest, None, None, None).await.unwrap();
                file::read_to_string(&dest).unwrap()
            };
            assert_eq!(content, name);
            browser_download.assert_async().await;
            api_download.assert_async().await;
        }
        release.assert_async().await;
    }

    fn statement_with(resources: &str) -> Statement {
        let skill_subject = if resources.contains(r#""asset":"t-skill.tar.gz""#) {
            format!(
                r#",{{"name":"t-skill.tar.gz","digest":{{"sha256":"{}"}}}}"#,
                "b".repeat(64)
            )
        } else {
            String::new()
        };
        let json = format!(
            r#"{{"_type":"https://in-toto.io/Statement/v1","subject":[{{"name":"t-linux-x64.tar.xz","digest":{{"sha256":"{a}"}}}}{skill_subject}],"predicateType":"https://packslip.dev/release/v1","predicate":{{"project":"github.com/o/r","version":"1.0.0","published_at":"2026-09-01T00:00:00Z","source":{{"repo":"https://github.com/o/r","commit":"{c}"}},"artifacts":[{{"name":"t-linux-x64.tar.xz","os":"linux","arch":"x86_64","libc":"gnu","size":5,"format":"tar.xz","bin":["t","u"]}}],"resources":{resources},"identity":{{"scheme":"sigstore-oidc","key_id":"https://github.com/o/r/.github/workflows/r.yml@refs/tags/v1","issuer":"https://token.actions.githubusercontent.com"}}}}}}"#,
            a = "a".repeat(64),
            c = "c".repeat(40),
        );
        let statement: Statement = serde_json::from_str(&json).unwrap();
        statement.validate().unwrap();
        statement
    }

    /// A statement whose second subject is accounted for by a skill asset.
    fn basic() -> Statement {
        statement_with(r#"[{"kind":"skill","name":"t","asset":"t-skill.tar.gz"}]"#)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resource_commands_have_an_environment_and_bounded_execution() {
        let install = tempfile::tempdir().unwrap();
        let env = [("COMPLETE".into(), "zsh".into())].into_iter().collect();
        let args = vec![
            "-c".into(),
            "printf '%s\\n%s' \"$COMPLETE\" \"$PWD\"; printf ignored >&2".into(),
        ];
        let output = run_resource_command(
            Path::new("/bin/sh"),
            &args,
            &env,
            install.path(),
            std::time::Duration::from_secs(2),
        )
        .await
        .unwrap();
        assert!(output.starts_with("zsh\n"));
        assert!(!output.contains("ignored"));
        assert_ne!(
            output.lines().nth(1).unwrap(),
            std::env::current_dir().unwrap().to_str().unwrap()
        );
        for script in ["exit 0", "exit 1", "exec sleep 10"] {
            assert!(
                run_resource_command(
                    Path::new("/bin/sh"),
                    &["-c".into(), script.into()],
                    &env,
                    install.path(),
                    std::time::Duration::from_millis(100)
                )
                .await
                .is_err()
            );
        }
    }

    #[test]
    fn fetching_and_completing_use_the_same_artifact_scope() {
        let s = statement_with(
            r#"[
            {"kind":"completion","bin":"t","shell":"zsh","archive":"generic/_t"},
            {"kind":"completion","bin":"t","shell":"zsh","archive":"specific/_t","artifact":"t-linux-x64.tar.xz"},
            {"kind":"skill","name":"t","asset":"t-skill.tar.gz"}
        ]"#,
        );
        let selected = selected_resources(&s, Some(&s.predicate.artifacts[0]));
        assert!(!selected.contains(&&s.predicate.resources[0]));
        assert!(selected.contains(&&s.predicate.resources[1]));
        let unknown = selected_resources(&s, None);
        assert!(unknown.contains(&&s.predicate.resources[0]));
        assert!(!unknown.contains(&&s.predicate.resources[1]));
    }

    #[test]
    fn selecting_agrees_with_the_specification() {
        let s = statement_with(
            r#"[
            {"kind":"completion","bin":"t","shells":["bash","zsh"],"exec":["t","completion","{shell}"]},
            {"kind":"completion","bin":"t","shell":"zsh","archive":"linux/_t","os":"linux"},
            {"kind":"completion","bin":"t","shell":"zsh","archive":"gnu/_t","os":"linux","libc":"gnu"},
            {"kind":"completion","bin":"t","shell":"zsh","repo":"gnu/_t","os":"linux","libc":"gnu"},
            {"kind":"completion","bin":"t","shell":"zsh","archive":"macos/_t","os":"macos"},
            {"kind":"completion","bin":"u","shell":"zsh","archive":"generic/_u"},
            {"kind":"completion","bin":"u","shell":"bash","archive":"named/u","artifact":"t-linux-x64.tar.xz"},
            {"kind":"completion","bin":"u","shell":"bash","archive":"scoped/u","os":"linux","arch":"x86_64","libc":"gnu"},
            {"kind":"cli-spec","format":"usage","bin":"t","archive":"t.kdl"},
            {"kind":"cli-spec","format":"usage","bin":"t","archive":"linux/t.kdl","os":"linux"},
            {"kind":"man","bin":"t","archive":"t.1"},
            {"kind":"man","bin":"u","archive":"t.1","arch":"x86_64"},
            {"kind":"license","archive":"LICENSE"},
            {"kind":"skill","name":"t","asset":"t-skill.tar.gz"}
        ]"#,
        );
        let artifact = &s.predicate.artifacts[0];
        let selected = selected_resources(&s, Some(artifact));
        assert_eq!(selected, packslip::select_resources(&s, artifact));
        assert!(selected.len() < s.predicate.resources.len());
    }

    #[test]
    fn selecting_takes_one_pass_over_a_long_resource_list() {
        // The vendor decides how long the list is, and the prompt hook reads
        // it on every directory change: selecting must not rescan the list
        // for each thing it describes.
        let entries: Vec<String> = (0..20_000)
            .map(|i| {
                format!(r#"{{"kind":"completion","bin":"t","shell":"s{i}","archive":"c/{i}"}}"#)
            })
            .collect();
        let s = statement_with(&format!("[{}]", entries.join(",")));
        let started = std::time::Instant::now();
        let selected = selected_resources(&s, Some(&s.predicate.artifacts[0]));
        assert_eq!(selected.len(), entries.len());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "selecting {} resources took {:?}",
            entries.len(),
            started.elapsed()
        );
    }

    #[test]
    fn an_entry_without_bin_is_not_matched_by_walking_the_executables_again() {
        // Which executable an entry with no `bin` describes is the same for
        // every entry, so an answer about one executable reads the list of
        // executables a fixed number of times, not once per such entry.
        // Walking the executables for each of these entries costs one answer
        // ICONS * BINS steps, seconds in a debug build; reading them once
        // costs milliseconds.
        const ICONS: usize = 10_000;
        const BINS: usize = 5_000;
        let mut entries: Vec<String> = (0..ICONS)
            .map(|i| format!(r#"{{"kind":"icon","archive":"icons/{i}.png"}}"#))
            .collect();
        entries.push(
            r#"{"kind":"completion","bin":"u","shells":["zsh"],"exec":["u","{shell}"]}"#.into(),
        );
        let mut s = statement_with(&format!("[{}]", entries.join(",")));
        let bins = (0..BINS).map(|i| packslip::model::Bin::new(format!("bin/b{i}")));
        s.predicate.artifacts[0].bin.extend(bins);
        s.validate().unwrap();
        let artifact = &s.predicate.artifacts[0];
        let root = Path::new("/unused");
        let started = std::time::Instant::now();
        let answer = completion_sources(&s, root, "zsh", Some(artifact), Some("u"));
        let elapsed = started.elapsed();
        assert_eq!(answer.len(), 1, "{answer:?}");
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "asking about one of {} executables took {elapsed:?}",
            artifact.bin.len(),
        );
    }

    #[test]
    fn resources_are_listed_under_the_executable_they_describe() {
        // With several executables an entry without `bin` describes none.
        let two = statement_with(
            r#"[{"kind":"icon","archive":"i.png"},{"kind":"completion","bin":"t","shells":["zsh"],"exec":["t","{shell}"]}]"#,
        );
        let selected = selected_resources(&two, Some(&two.predicate.artifacts[0]));
        let by_bin = resources_by_bin(&two, &selected);
        assert_eq!(by_bin.keys().copied().collect::<Vec<_>>(), ["t"]);
        assert_eq!(by_bin["t"].len(), 1);
        assert_eq!(by_bin["t"][0].kind, "completion");

        // With one, it describes that one.
        let mut one = two.clone();
        one.predicate.artifacts[0].bin.retain(|bin| bin.name == "t");
        let selected = selected_resources(&one, Some(&one.predicate.artifacts[0]));
        let by_bin = resources_by_bin(&one, &selected);
        assert_eq!(by_bin.keys().copied().collect::<Vec<_>>(), ["t"]);
        assert_eq!(by_bin["t"].len(), 2);
    }

    #[test]
    fn asking_about_every_executable_reads_the_lists_once() {
        // The vendor decides how many executables and resources a release
        // lists, and the prompt hook asks about each executable on every
        // directory change: no answer may cost a scan of either list.
        const LISTED: usize = 20_000;
        let mut entries: Vec<String> = (0..LISTED)
            .map(|i| format!(r#"{{"kind":"icon","archive":"icons/{i}.png"}}"#))
            .collect();
        entries.push(
            r#"{"kind":"completion","bin":"u","shells":["zsh"],"exec":["u","{shell}"]}"#.into(),
        );
        let mut s = statement_with(&format!("[{}]", entries.join(",")));
        let bins = (0..LISTED).map(|i| packslip::model::Bin::new(format!("bin/b{i}")));
        s.predicate.artifacts[0].bin.extend(bins);
        s.validate().unwrap();
        let artifact = &s.predicate.artifacts[0];
        let root = Path::new("/unused");
        let started = std::time::Instant::now();
        let completed = completed_commands(&s, root, "zsh", Some(artifact));
        assert_eq!(completed.into_iter().collect::<Vec<_>>(), ["u"]);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(30),
            "asking about {} executables took {:?}",
            artifact.bin.len(),
            started.elapsed()
        );
    }

    #[test]
    fn completion_exec_substitutes_environment_values() {
        let s = statement_with(
            r#"[{"kind":"completion","bin":"t","shells":["zsh"],"exec":["t"],"env":{"COMPLETE":"{shell}"}},{"kind":"skill","name":"t","asset":"t-skill.tar.gz"}]"#,
        );
        let sources = completion_sources(
            &s,
            Path::new("/unused"),
            "zsh",
            Some(&s.predicate.artifacts[0]),
            Some("t"),
        );
        assert_eq!(
            sources,
            vec![CompletionSource::Exec(
                vec!["t".into()],
                [("COMPLETE".into(), "zsh".into())].into_iter().collect()
            )]
        );
    }

    #[test]
    fn completion_identity_separates_commands_and_caches() {
        let root = tempfile::tempdir().unwrap();
        file::write(root.path().join("_t"), "t").unwrap();
        file::write(root.path().join("_u"), "u").unwrap();
        let s = statement_with(
            r#"[
            {"kind":"completion","bin":"t","shell":"zsh","archive":"_t","os":"linux"},
            {"kind":"completion","bin":"u","shell":"zsh","archive":"_u"},
            {"kind":"skill","name":"t","asset":"t-skill.tar.gz"}
        ]"#,
        );
        let artifact = &s.predicate.artifacts[0];
        assert_eq!(
            completion_sources(&s, root.path(), "zsh", Some(artifact), Some("u")),
            vec![CompletionSource::File(root.path().join("_u"))]
        );
        assert_ne!(
            completion_cache_path(root.path(), "id", "t", "zsh").unwrap(),
            completion_cache_path(root.path(), "id", "u", "zsh").unwrap()
        );
        assert_eq!(
            completion_cache_path(root.path(), "id", "t.exe", "zsh").unwrap(),
            completion_cache_path(root.path(), "id", "t", "zsh").unwrap()
        );
        assert!(completion_cache_path(root.path(), "id", "../t", "zsh").is_err());
        // Another binary at the same path gets another cache.
        assert_ne!(
            completion_cache_path(root.path(), "a", "t", "zsh").unwrap(),
            completion_cache_path(root.path(), "b", "t", "zsh").unwrap()
        );
        let (one, two) = (
            statement_with(r#"[{"kind":"completion","bin":"t","shell":"zsh","archive":"_one"}]"#),
            statement_with(r#"[{"kind":"completion","bin":"t","shell":"zsh","archive":"_two"}]"#),
        );
        assert_ne!(
            install_identity(root.path(), &one, None),
            install_identity(root.path(), &two, None)
        );
        let before = install_identity(root.path(), &one, None);
        assert_eq!(before, install_identity(root.path(), &one, None));
        // The same release installed again is another install.
        std::fs::write(
            root.path().join(crate::backend::packslip::INSTANCE_FILE),
            "other",
        )
        .unwrap();
        assert_ne!(before, install_identity(root.path(), &one, None));
        // Generated scripts are not in the install the lockfile checks.
        assert!(
            !completion_cache_path(root.path(), "id", "t", "zsh")
                .unwrap()
                .starts_with(root.path())
        );
    }

    #[test]
    fn statement_is_read_back_and_validated() {
        let dir = tempfile::tempdir().unwrap();
        assert!(statement(dir.path()).unwrap().is_none());
        let s = basic();
        file::write(
            dir.path().join(STATEMENT_FILE),
            serde_json::to_string(&s).unwrap(),
        )
        .unwrap();
        assert_eq!(statement(dir.path()).unwrap(), Some(s));
        file::write(dir.path().join(STATEMENT_FILE), "{}").unwrap();
        assert!(statement(dir.path()).is_err());
    }

    #[test]
    fn repo_entry_actions_follow_the_listed_type() {
        assert_eq!(repo_entry_action("refs", "dir"), RepoEntryAction::Recurse);
        assert_eq!(
            repo_entry_action("SKILL.md", "file"),
            RepoEntryAction::Download
        );
        assert_eq!(repo_entry_action("link", "symlink"), RepoEntryAction::Skip);
        assert_eq!(
            repo_entry_action("vendor", "submodule"),
            RepoEntryAction::Skip
        );
        assert_eq!(
            repo_entry_action("x", "something-new"),
            RepoEntryAction::Skip
        );
        // Names that could leave the directory, whatever their type.
        assert_eq!(repo_entry_action("..", "dir"), RepoEntryAction::Skip);
        assert_eq!(repo_entry_action("a/b", "file"), RepoEntryAction::Skip);
    }

    #[test]
    fn repo_file_requests_pin_the_commit() {
        let s = basic();
        assert_eq!(
            repo_file_request(&s, "docs/a?b#c.md").unwrap().unwrap().0,
            format!(
                "https://raw.githubusercontent.com/o/r/{}/docs/a%3Fb%23c.md",
                "c".repeat(40)
            ),
            "a name cannot rewrite the query or fragment"
        );
        assert_eq!(
            repo_file_request(&s, "completions/t.fish")
                .unwrap()
                .unwrap()
                .0,
            format!(
                "https://raw.githubusercontent.com/o/r/{}/completions/t.fish",
                "c".repeat(40)
            )
        );
        let mut gitlab = s.clone();
        gitlab.predicate.source.as_mut().unwrap().repo = "https://gitlab.com/g/p.git".into();
        assert_eq!(
            repo_file_request(&gitlab, "x").unwrap().unwrap().0,
            format!("https://gitlab.com/g/p/-/raw/{}/x", "c".repeat(40))
        );
        let mut other = s.clone();
        other.predicate.source.as_mut().unwrap().repo = "https://example.com/r".into();
        assert!(repo_file_request(&other, "x").unwrap().is_none());
        let mut no_commit = s;
        no_commit.predicate.source.as_mut().unwrap().commit = None;
        assert!(repo_file_request(&no_commit, "x").unwrap().is_none());
    }

    #[test]
    fn vendor_paths_never_leave_the_install() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let outside = root.join("outside");
        std::fs::write(&outside, "").unwrap();
        let mut s = statement_with(
            r#"[{"kind":"completion","bin":"t","shell":"zsh","asset":"t-skill.tar.gz"},
                {"kind":"man","bin":"t","repo":"man/t.1"}]"#,
        );
        // Tamper after validation, as a hostile file on disk could.
        s.predicate.resources[0].asset = Some("../outside".into());
        s.predicate.resources[1].repo = Some("/etc/passwd".into());
        for r in &s.predicate.resources {
            assert_eq!(resource_path(root, r), None, "{r:?}");
        }
        assert!(outside.exists());
    }

    #[test]
    fn man_pages_are_normalized_under_one_manpath_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (rel, contents) in [
            ("share/docs/t.1", "archive"),
            (&format!("{RESOURCES_DIR}/repo/docs/t.1"), "repo"),
            (&format!("{RESOURCES_DIR}/repo/docs/u.5.gz"), "compressed"),
            (&format!("{RESOURCES_DIR}/repo/docs/u.3pm.gz"), "subsection"),
            ("share/docs/v.1", "generic"),
            (&format!("{RESOURCES_DIR}/repo/docs/v.1"), "platform"),
            (
                &format!("{RESOURCES_DIR}/repo/docs/README"),
                "not a man page",
            ),
        ] {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
        let s = statement_with(
            r#"[
            {"kind":"man","bin":"t","archive":"share/docs/t.1"},
            {"kind":"man","bin":"t","repo":"docs/t.1"},
            {"kind":"man","bin":"u","repo":"docs/u.5.gz"},
            {"kind":"man","bin":"u","repo":"docs/u.3pm.gz"},
            {"kind":"man","bin":"u","repo":"docs/README"},
            {"kind":"man","bin":"u","archive":"share/docs/v.1"},
            {"kind":"man","bin":"u","os":"linux","arch":"x86_64","repo":"docs/v.1"},
            {"kind":"skill","name":"t","asset":"t-skill.tar.gz"}
        ]"#,
        );

        install_man_pages(root, &s, Some(&s.predicate.artifacts[0])).unwrap();

        let manpath = manpath(root).unwrap();
        assert_eq!(
            std::fs::read_to_string(manpath.join("man1/t.1")).unwrap(),
            "archive",
            "the shipped page wins over its repository fallback"
        );
        assert_eq!(
            std::fs::read_to_string(manpath.join("man5/u.5.gz")).unwrap(),
            "compressed"
        );
        assert_eq!(
            std::fs::read_to_string(manpath.join("man3/u.3pm.gz")).unwrap(),
            "subsection"
        );
        assert_eq!(
            std::fs::read_to_string(manpath.join("man1/v.1")).unwrap(),
            "platform",
            "resource selection keeps the most specific matching page"
        );
        assert!(!manpath.join("manREADME/README").exists());
    }

    #[test]
    fn man_sections_accept_the_names_man_uses() {
        assert_eq!(man_section("tool.1"), Some('1'));
        assert_eq!(man_section("tool.3pm.gz"), Some('3'));
        assert_eq!(man_section("tool.5.xz"), Some('5'));
        assert_eq!(man_section("README"), None);
        assert_eq!(man_section("tool.bad-section"), None);
    }

    #[test]
    fn static_specs_follow_source_priority_then_document_order() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for rel in [
            "first.kdl",
            "second.kdl",
            &format!("{RESOURCES_DIR}/repo/t.kdl"),
            &format!("{RESOURCES_DIR}/assets/t-skill.tar.gz"),
        ] {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "name t").unwrap();
        }
        let s = statement_with(
            r#"[
            {"kind":"cli-spec","bin":"t","format":"usage","repo":"t.kdl"},
            {"kind":"cli-spec","bin":"t","format":"usage","asset":"t-skill.tar.gz"},
            {"kind":"cli-spec","bin":"t","format":"usage","archive":"first.kdl"},
            {"kind":"cli-spec","bin":"t","format":"usage","archive":"second.kdl"}
        ]"#,
        );
        let paths: Vec<_> =
            completion_sources(&s, root, "fish", Some(&s.predicate.artifacts[0]), Some("t"))
                .into_iter()
                .map(|source| match source {
                    CompletionSource::Spec { path, .. } => path,
                    other => panic!("unexpected source {other:?}"),
                })
                .collect();
        assert_eq!(
            paths,
            [
                "first.kdl",
                "second.kdl",
                &format!("{RESOURCES_DIR}/assets/t-skill.tar.gz"),
                &format!("{RESOURCES_DIR}/repo/t.kdl"),
            ]
            .map(|rel| root.join(rel)),
            "the release's own archive first, the source repository last"
        );
    }

    #[test]
    fn a_declared_completion_is_not_an_absent_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let s = statement_with(
            r#"[
            {"kind":"completion","bin":"t","shell":"zsh","archive":"_t"},
            {"kind":"skill","name":"t","asset":"t-skill.tar.gz"}
        ]"#,
        );
        let host = s.predicate.artifacts[0].clone();
        assert!(
            completion_sources(&s, root, "zsh", Some(&host), Some("t")).is_empty(),
            "the file it names was never fetched into the install"
        );
        assert!(
            declares_completion(&s, "zsh"),
            "so the failure is the fetch's, and must not be reported as the \
             vendor declaring nothing"
        );
        assert!(!declares_completion(&s, "fish"));
        let none = statement_with(r#"[{"kind":"skill","name":"t","asset":"t-skill.tar.gz"}]"#);
        assert!(!declares_completion(&none, "zsh"));
    }

    #[test]
    fn an_unfinished_skill_directory_does_not_hide_the_source_below_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let s = statement_with(
            r#"[
            {"kind":"skill","name":"t","archive":"empty"},
            {"kind":"skill","name":"t","repo":"skills/t"},
            {"kind":"skill","name":"other","asset":"t-skill.tar.gz"}
        ]"#,
        );
        // What an interrupted unpack leaves: the directory, and no SKILL.md.
        std::fs::create_dir_all(root.join("empty")).unwrap();
        let fallback = root.join(RESOURCES_DIR).join("repo/skills/t");
        std::fs::create_dir_all(&fallback).unwrap();
        let declared = skills_of(&s, root, "tool", "1", Some(&s.predicate.artifacts[0]));
        assert!(
            declared.found.is_empty(),
            "neither directory holds a skill yet"
        );
        assert_eq!(
            declared
                .missing
                .iter()
                .map(|m| m.name.as_str())
                .collect::<Vec<_>>(),
            ["t", "other"],
            "a declared skill with nothing on disk is reported, not dropped"
        );
        std::fs::write(fallback.join("SKILL.md"), "# t").unwrap();
        let skills = skills_of(&s, root, "tool", "1", Some(&s.predicate.artifacts[0])).found;
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].path, fallback);
    }

    #[test]
    fn completion_sources_follow_the_spec_order() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("share")).unwrap();
        std::fs::write(root.join("share/_t"), "#compdef t").unwrap();
        std::fs::create_dir_all(root.join(RESOURCES_DIR).join("repo/completions")).unwrap();
        std::fs::write(root.join(RESOURCES_DIR).join("repo/completions/t.zsh"), "").unwrap();
        std::fs::write(root.join("t.kdl"), "").unwrap();
        let s = statement_with(
            r#"[
            {"kind":"completion","bin":"t","shells":["zsh"],"exec":["t","completion","{shell}"]},
            {"kind":"completion","bin":"t","shells":["bash","zsh"],"exec":["t","completions","{shell}"]},
            {"kind":"completion","bin":"t","shell":"zsh","repo":"completions/t.zsh"},
            {"kind":"completion","bin":"t","shell":"zsh","asset":"t-skill.tar.gz"},
            {"kind":"cli-spec","format":"usage","bin":"t","exec":["t","usage"]},
            {"kind":"cli-spec","format":"usage","bin":"t","archive":"t.kdl"},
            {"kind":"completion","bin":"t","shell":"fish","archive":"share/t.fish"},
            {"kind":"completion","bin":"t","shell":"zsh","archive":"share/_t"}
        ]"#,
        );
        let host = s.predicate.artifacts[0].clone();
        let sources = completion_sources(&s, root, "zsh", Some(&host), Some("t"));
        assert_eq!(
            sources,
            vec![
                CompletionSource::File(root.join("share/_t")),
                CompletionSource::File(root.join(RESOURCES_DIR).join("repo/completions/t.zsh")),
                CompletionSource::Spec {
                    format: "usage".into(),
                    bin: "t".into(),
                    path: root.join("t.kdl"),
                },
                CompletionSource::Exec(
                    vec!["t".into(), "completion".into(), "zsh".into()],
                    BTreeMap::new()
                ),
                CompletionSource::Exec(
                    vec!["t".into(), "completions".into(), "zsh".into()],
                    BTreeMap::new()
                ),
                CompletionSource::SpecExec {
                    format: "usage".into(),
                    bin: "t".into(),
                    argv: vec!["t".into(), "usage".into()],
                    env: BTreeMap::new(),
                },
            ],
            "shipped files first, an unfetched asset skipped, then the spec, then anything that runs the tool"
        );
        let fish = completion_sources(&s, root, "fish", Some(&host), Some("t"));
        assert!(
            matches!(fish.first(), Some(CompletionSource::Spec { .. })),
            "the fish file is not in the archive, so the spec comes first: {fish:?}"
        );
        assert!(
            completion_sources(&s, root, "nu", Some(&host), Some("t"))
                .iter()
                .all(|c| !matches!(c, CompletionSource::File(_) | CompletionSource::Exec(..)))
        );
    }

    #[test]
    fn the_spec_for_the_completed_executable_wins() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("a.kdl"), "").unwrap();
        std::fs::write(root.join("b.kdl"), "").unwrap();
        let s = statement_with(
            r#"[
            {"kind":"cli-spec","format":"usage","bin":"t","archive":"a.kdl"},
            {"kind":"cli-spec","format":"usage","bin":"u","archive":"b.kdl"},
            {"kind":"skill","name":"t","asset":"t-skill.tar.gz"}
        ]"#,
        );
        let host = s.predicate.artifacts[0].clone();
        let bins = |tool: Option<&str>| -> Vec<String> {
            completion_sources(&s, root, "zsh", Some(&host), tool)
                .into_iter()
                .filter_map(|c| match c {
                    CompletionSource::Spec { bin, .. } => Some(bin),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(bins(Some("u")), vec!["u"]);
        assert_eq!(
            bins(Some("u.exe")),
            vec!["u"],
            "the name as a Windows stub embeds it"
        );
        assert!(bins(None).is_empty());
        assert_eq!(
            bins(Some("github.com/o/r")),
            Vec::<String>::new(),
            "an ambiguous tool id must not complete an arbitrary executable"
        );
    }

    #[test]
    fn a_shipped_skill_never_shadows_a_scoped_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // The unscoped source is the one on disk, so it would win a race the
        // fetch loop's "a higher source already has it" skip could start.
        let shipped = root.join("share/skills/t");
        std::fs::create_dir_all(&shipped).unwrap();
        std::fs::write(shipped.join("SKILL.md"), "# shipped").unwrap();
        let s = statement_with(
            r#"[
            {"kind":"skill","name":"t","archive":"top/share/skills/t"},
            {"kind":"skill","name":"t","os":"linux","asset":"t-skill.tar.gz"}
        ]"#,
        );
        let linux = s.predicate.artifacts[0].clone();
        // Fetching and reading agree because both narrow to the most specific
        // entry per skill name first: the unscoped entry is not a "higher
        // source" for the scoped one, it is a different platform's answer to
        // the same question and is gone before either looks.
        let selected: Vec<_> = selected_resources(&s, Some(&linux))
            .into_iter()
            .map(|r| r.asset.as_deref().or(r.archive.as_deref()))
            .collect();
        assert_eq!(selected, [Some("t-skill.tar.gz")]);
        let declared = skills_of(&s, root, "tool", "1", Some(&linux));
        assert!(
            declared.found.is_empty(),
            "the scoped skill is the skill, and it is not on disk yet"
        );
        assert_eq!(
            declared
                .missing
                .iter()
                .map(|m| m.name.as_str())
                .collect::<Vec<_>>(),
            ["t"],
        );
        // With nothing scoped fitting, the shipped one applies as it always did.
        let mut windows = linux.clone();
        windows.os = Some("windows".into());
        windows.libc = None;
        assert_eq!(
            skills_of(&s, root, "tool", "1", Some(&windows))
                .found
                .iter()
                .map(|s| s.path.clone())
                .collect::<Vec<_>>(),
            [shipped]
        );
    }

    #[test]
    fn specs_rank_by_specificity_within_one_identity() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for f in ["any.kdl", "linux.kdl", "any.json"] {
            std::fs::write(root.join(f), "").unwrap();
        }
        let s = statement_with(
            r#"[
            {"kind":"cli-spec","format":"usage","bin":"t","archive":"any.kdl"},
            {"kind":"cli-spec","format":"usage","bin":"t","os":"linux","archive":"linux.kdl"},
            {"kind":"cli-spec","format":"clap","bin":"t","archive":"any.json"},
            {"kind":"skill","name":"t","asset":"t-skill.tar.gz"}
        ]"#,
        );
        let spec = |format: &str, path: &str| CompletionSource::Spec {
            format: format.into(),
            bin: "t".into(),
            path: root.join(path),
        };
        let linux = s.predicate.artifacts[0].clone();
        assert_eq!(
            completion_sources(&s, root, "zsh", Some(&linux), Some("t")),
            vec![spec("usage", "linux.kdl"), spec("clap", "any.json")],
            "a scoped spec wins for its own format, and never hides another format"
        );
        let mut windows = linux.clone();
        windows.os = Some("windows".into());
        windows.libc = None;
        assert_eq!(
            completion_sources(&s, root, "zsh", Some(&windows), Some("t")),
            vec![spec("usage", "any.kdl"), spec("clap", "any.json")],
            "nothing scoped fits, so the unscoped spec applies"
        );
    }

    #[test]
    fn scoped_resources_follow_the_selected_artifact() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for f in ["_t.linux", "_t.any", "_t.mac"] {
            std::fs::write(root.join(f), "").unwrap();
        }
        let s = statement_with(
            r#"[
            {"kind":"completion","bin":"t","shell":"zsh","archive":"_t.any"},
            {"kind":"completion","bin":"t","shell":"zsh","os":"linux","archive":"_t.linux"},
            {"kind":"completion","bin":"t","shell":"zsh","os":"darwin","archive":"_t.mac"},
            {"kind":"skill","name":"t","asset":"t-skill.tar.gz"}
        ]"#,
        );
        let linux = s.predicate.artifacts[0].clone();
        assert_eq!(
            completion_sources(&s, root, "zsh", Some(&linux), Some("t")),
            vec![CompletionSource::File(root.join("_t.linux"))],
            "the most specific applicable entry wins"
        );
        let mut mac = linux.clone();
        mac.os = Some("darwin".into());
        mac.libc = None;
        assert_eq!(
            completion_sources(&s, root, "zsh", Some(&mac), Some("t")),
            vec![CompletionSource::File(root.join("_t.mac"))]
        );
        let mut windows = mac.clone();
        windows.os = Some("windows".into());
        assert_eq!(
            completion_sources(&s, root, "zsh", Some(&windows), Some("t")),
            vec![CompletionSource::File(root.join("_t.any"))],
            "nothing scoped fits, so the unscoped entry applies"
        );
        assert_eq!(
            completion_sources(&s, root, "zsh", None, Some("t")),
            vec![CompletionSource::File(root.join("_t.any"))],
            "with no artifact selected only unscoped entries apply"
        );
    }

    #[test]
    fn installed_artifact_marker_controls_resource_scope() {
        let dir = tempfile::tempdir().unwrap();
        let mut statement = basic();
        let mut musl = statement.predicate.artifacts[0].clone();
        musl.name = "t-linux-x64-musl.tar.xz".into();
        musl.libc = Some("musl".into());
        statement.predicate.artifacts.push(musl.clone());
        std::fs::write(
            dir.path()
                .join(crate::backend::packslip::SELECTED_ARTIFACT_FILE),
            &musl.name,
        )
        .unwrap();

        assert_eq!(
            selected_artifact(&statement, dir.path(), None)
                .unwrap()
                .name,
            musl.name
        );
    }

    #[test]
    fn skills_are_found_where_the_install_holds_them() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for rel in [
            "share/skills/t",
            "share/skills/here",
            "share/skills/elsewhere",
            &format!("{RESOURCES_DIR}/skills/packed"),
            &format!("{RESOURCES_DIR}/repo/skills/fromrepo"),
        ] {
            std::fs::create_dir_all(root.join(rel)).unwrap();
            std::fs::write(root.join(rel).join("SKILL.md"), "# skill").unwrap();
        }
        let s = statement_with(
            r#"[
            {"kind":"skill","name":"t","archive":"top/share/skills/t"},
            {"kind":"skill","name":"packed","asset":"t-skill.tar.gz"},
            {"kind":"skill","name":"fromrepo","repo":"skills/fromrepo"},
            {"kind":"skill","name":"t","repo":"skills/fromrepo"},
            {"kind":"skill","name":"generated","exec":["t","skill"]},
            {"kind":"skill","name":"missing","archive":"nowhere"},
            {"kind":"skill","name":"here","os":"linux","archive":"top/share/skills/here"},
            {"kind":"skill","name":"elsewhere","os":"windows","archive":"top/share/skills/elsewhere"}
        ]"#,
        );
        // A name that would leave the directory, as a tampered file could carry.
        let mut s = s;
        let mut escape = s.predicate.resources[0].clone();
        escape.name = Some("../escape".into());
        s.predicate.resources.push(escape);
        let host = s.predicate.artifacts[0].clone();
        let declared = skills_of(&s, root, "tool", "1", Some(&host));
        assert_eq!(
            declared
                .missing
                .iter()
                .map(|m| m.name.as_str())
                .collect::<Vec<_>>(),
            ["generated", "missing"],
            "a skill declared for this platform with nothing behind it is reported; another platform's skill is not missing, it does not apply here"
        );
        let skills = declared.found;
        assert_eq!(
            skills.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["t", "here", "packed", "fromrepo"],
            "an exec skill not yet generated, a missing directory, and another platform's skill are absent; a fallback source for t is not a second t; a scoped skill hides none of the unscoped ones"
        );
        assert_eq!(
            skills[0].path,
            root.join("share/skills/t"),
            "a stripped top dir"
        );
        assert_eq!(skills[0].tool, "tool");
        assert_eq!(github_repo(&s).as_deref(), Some("o/r"));
    }

    #[test]
    fn a_failed_unpack_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("skill.tar.gz");
        std::fs::write(&archive, b"not an archive").unwrap();
        let target = dir.path().join("skills/t");
        let pr = crate::ui::progress_report::QuietReport::new();
        assert!(unpack_skill(&archive, &target, &pr).is_err());
        assert!(!target.exists());
        assert!(
            !dir.path().join("skills/.t.partial").exists(),
            "the staging directory is cleaned up"
        );
        assert!(
            !dir.path().join("skills").exists()
                || std::fs::read_dir(dir.path().join("skills"))
                    .unwrap()
                    .next()
                    .is_none()
        );
    }

    #[test]
    fn a_failed_skill_traversal_never_publishes_a_partial_skill() {
        let dir = tempfile::tempdir().unwrap();
        let staging = staging_dir(&dir.path().join("skills/probe")).unwrap();
        file::write(staging.join("SKILL.md"), "# partial").unwrap();
        let target = dir.path().join("skills/probe");

        assert!(into_place(&staging, &target, Err(err!("listing traversal failed"))).is_err());
        assert!(
            !target.exists(),
            "a failed traversal must not publish SKILL.md"
        );
        assert!(
            !staging.exists(),
            "the failed staging directory is cleaned up"
        );
    }

    #[test]
    fn required_skills_keep_successful_fallbacks_and_report_only_the_missing_ones() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("shipped/good")).unwrap();
        std::fs::write(root.join("shipped/good/SKILL.md"), "# good").unwrap();
        // This represents the fallback after a repository traversal failed:
        // the successful exec source is the installed skill and must satisfy
        // the declaration without preserving a partial repository directory.
        let fallback = root.join(RESOURCES_DIR).join("skills/fallback");
        std::fs::create_dir_all(&fallback).unwrap();
        std::fs::write(fallback.join("SKILL.md"), "# fallback").unwrap();
        let s = statement_with(
            r#"[
            {"kind":"skill","name":"good","archive":"shipped/good"},
            {"kind":"skill","name":"fallback","repo":"skills/fallback"},
            {"kind":"skill","name":"fallback","exec":["t","skill","fallback"]},
            {"kind":"skill","name":"missing","repo":"skills/missing"}
        ]"#,
        );
        let missing = required_missing_skills_with_settings(
            &s,
            root,
            "tool",
            "1",
            Some(&s.predicate.artifacts[0]),
            true,
            true,
        );
        assert_eq!(
            missing
                .iter()
                .map(|skill| skill.name.as_str())
                .collect::<Vec<_>>(),
            ["missing"],
            "a later allowed source repairs one declared skill without hiding another that is still missing"
        );
        assert!(root.join("shipped/good/SKILL.md").is_file());
        assert!(fallback.join("SKILL.md").is_file());
    }

    #[test]
    fn intentionally_disabled_skill_sources_do_not_make_an_install_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        let s = statement_with(
            r#"[
            {"kind":"skill","name":"downloaded","repo":"skills/downloaded"},
            {"kind":"skill","name":"generated","exec":["t","skill"]}
        ]"#,
        );
        let artifact = Some(&s.predicate.artifacts[0]);
        assert!(
            required_missing_skills_with_settings(
                &s,
                dir.path(),
                "tool",
                "1",
                artifact,
                false,
                true
            )
            .is_empty()
        );
        assert_eq!(
            required_missing_skills_with_settings(
                &s,
                dir.path(),
                "tool",
                "1",
                artifact,
                true,
                false
            )
            .iter()
            .map(|skill| skill.name.as_str())
            .collect::<Vec<_>>(),
            ["downloaded"],
            "an exec-only skill remains intentionally absent while other allowed sources stay required"
        );
    }

    #[test]
    fn an_install_missing_a_fetched_file_or_skill_is_incomplete() {
        let backend = crate::backend::packslip::PackslipBackend::from_arg(
            crate::args::BackendArg::from("packslip:github.com/jdx/packslip"),
        );
        let mut tv = crate::backend::static_helpers::test_tool_version(&backend, "1", &[]);
        let root = tempfile::tempdir().unwrap();
        tv.install_path = Some(root.path().to_path_buf());
        let s = statement_with(
            r#"[
            {"kind":"man","bin":"t","repo":"docs/t.1"},
            {"kind":"skill","name":"s","repo":"skills/s"}
        ]"#,
        );
        let artifact = Some(&s.predicate.artifacts[0]);
        assert!(!fetched_resources_present(&tv, &s, artifact));
        std::fs::create_dir_all(root.path().join(RESOURCES_DIR).join("repo/docs")).unwrap();
        std::fs::write(root.path().join(RESOURCES_DIR).join("repo/docs/t.1"), "").unwrap();
        // The skill directory is there, but it holds no SKILL.md.
        let skill = root.path().join(RESOURCES_DIR).join("repo/skills/s");
        std::fs::create_dir_all(&skill).unwrap();
        assert!(!fetched_resources_present(&tv, &s, artifact));
        std::fs::write(skill.join("SKILL.md"), "# s").unwrap();
        assert!(fetched_resources_present(&tv, &s, artifact));

        // A file in the skill's directory that could not be fetched is missing
        // like any other: only a signed list leaves one out on purpose.
        let s = statement_with(
            r#"[
            {"kind":"doc","repo":"skills/s/extra.md"},
            {"kind":"skill","name":"s","repo":"skills/s"}
        ]"#,
        );
        assert!(!fetched_resources_present(&tv, &s, artifact));
        let left_out = root.path().join(RESOURCES_DIR).join(LEFT_OUT_FILE);
        std::fs::write(&left_out, r#"["skills/s/other.md"]"#).unwrap();
        assert!(!fetched_resources_present(&tv, &s, artifact));
        std::fs::write(&left_out, r#"["skills/s/extra.md"]"#).unwrap();
        assert!(fetched_resources_present(&tv, &s, artifact));
    }

    #[test]
    fn a_failed_source_does_not_matter_when_a_later_one_supplied_the_skill() {
        let backend = crate::backend::packslip::PackslipBackend::from_arg(
            crate::args::BackendArg::from("packslip:github.com/jdx/packslip"),
        );
        let mut tv = crate::backend::static_helpers::test_tool_version(&backend, "1", &[]);
        let root = tempfile::tempdir().unwrap();
        tv.install_path = Some(root.path().to_path_buf());
        let s = statement_with(
            r#"[
            {"kind":"skill","name":"s","repo":"skills/s"},
            {"kind":"skill","name":"s","archive":"skills/s"}
        ]"#,
        );
        let artifact = Some(&s.predicate.artifacts[0]);
        // The repository source never arrived; the archive holds the skill.
        std::fs::create_dir_all(root.path().join("skills/s")).unwrap();
        std::fs::write(root.path().join("skills/s/SKILL.md"), "#").unwrap();
        assert!(fetched_resources_present(&tv, &s, artifact));
    }

    #[test]
    fn a_skill_a_lower_source_supplied_is_not_from_its_first_source() {
        let backend = crate::backend::packslip::PackslipBackend::from_arg(
            crate::args::BackendArg::from("packslip:github.com/jdx/packslip"),
        );
        let first = |statement: &Statement, setup: &dyn Fn(&Path)| {
            let mut tv = crate::backend::static_helpers::test_tool_version(&backend, "1", &[]);
            let root = tempfile::tempdir().unwrap();
            tv.install_path = Some(root.path().to_path_buf());
            setup(root.path());
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let artifact = Some(&statement.predicate.artifacts[0]);
            rt.block_on(fetch_files_inner(
                &tv,
                statement,
                None,
                artifact,
                &crate::ui::progress_report::QuietReport::new(),
                false,
            ))
            .unwrap()
            .from_first_sources
        };
        let put = |root: &Path, dir: &str| {
            let dir = root.join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("SKILL.md"), "#").unwrap();
        };
        // A missing skill would otherwise trigger a real GitHub request.
        // Without a pinned commit only the files staged by the test can win.
        let offline = |resources| {
            let mut statement = statement_with(resources);
            statement.predicate.source.as_mut().unwrap().commit = None;
            statement
        };
        let s = offline(
            r#"[
            {"kind":"skill","name":"s","archive":"skills/s"},
            {"kind":"skill","name":"s","repo":"skills/s"}
        ]"#,
        );
        // The first source supplied it.
        assert!(first(&s, &|root| put(root, "skills/s")));
        // A lower source supplied it after the first was missing.
        assert!(!first(&s, &|root| put(
            root,
            &format!("{RESOURCES_DIR}/repo/skills/s")
        )));
        // Two fetched sources share one directory: the first having failed,
        // the second's skill is not the first's.
        let two = offline(
            r#"[
            {"kind":"skill","name":"s","repo":"skills/a"},
            {"kind":"skill","name":"s","repo":"skills/b"}
        ]"#,
        );
        assert!(first(&two, &|root| put(
            root,
            &format!("{RESOURCES_DIR}/repo/skills/a")
        )));
        assert!(!first(&two, &|root| put(
            root,
            &format!("{RESOURCES_DIR}/repo/skills/b")
        )));
    }

    #[test]
    fn a_skill_is_only_unavailable_when_no_source_said_no() {
        let root = tempfile::tempdir().unwrap();
        let s = statement_with(
            r#"[
            {"kind":"skill","name":"down","archive":"skills/down"},
            {"kind":"skill","name":"down","repo":"skills/down"},
            {"kind":"skill","name":"down","exec":["t","skill"]},
            {"kind":"skill","name":"wrong","repo":"skills/wrong"},
            {"kind":"skill","name":"wrong","repo":"skills/other"},
            {"kind":"skill","name":"arrived","repo":"skills/arrived"},
            {"kind":"skill","name":"arrived","repo":"skills/fallback"}
        ]"#,
        );
        let fallback = root.path().join(RESOURCES_DIR).join("repo/skills/fallback");
        std::fs::create_dir_all(&fallback).unwrap();
        std::fs::write(fallback.join("SKILL.md"), "#").unwrap();
        let resources: Vec<&Resource> = s.predicate.resources.iter().collect();
        let attempts = |unavailable: &[usize], refused: &[usize]| {
            let attempt = |unavailable| move |&index| SkillAttempt { index, unavailable };
            unavailable
                .iter()
                .map(attempt(true))
                .chain(refused.iter().map(attempt(false)))
                .collect::<Vec<_>>()
        };
        let failed = attempts(&[1, 3, 5], &[0, 2, 4]);
        let names = |run_exec| unavailable_skills(&resources, &failed, run_exec, root.path());
        // The archive is not a download, and a command that was not allowed to
        // run did not fail.
        assert_eq!(names(false).into_iter().collect_vec(), ["down"]);
        assert!(names(true).is_empty(), "the command ran and failed");
    }

    #[test]
    fn unavailable_skills_are_noted_in_the_incomplete_marker() {
        let dir = tempfile::tempdir().unwrap();
        let none = Default::default();
        note_unavailable_skills(dir.path(), &none).unwrap();
        assert!(!skills_incomplete_path(dir.path()).exists());

        let skills = ["a".to_string(), "b".to_string()].into();
        note_unavailable_skills(dir.path(), &skills).unwrap();
        assert_eq!(noted_unavailable_skills(dir.path()), skills);

        // The marker outlives the fetch that supplied them, so an interrupted
        // repair is still picked up.
        note_unavailable_skills(dir.path(), &none).unwrap();
        assert!(skills_incomplete_path(dir.path()).is_file());
        assert_eq!(noted_unavailable_skills(dir.path()), none);
    }

    #[test]
    fn a_fallback_that_cannot_be_marked_is_an_error() {
        let root = tempfile::tempdir().unwrap();
        assert!(mark_fallback(root.path(), true).is_ok());
        assert!(!root.path().join(FALLBACK_FILE).exists());
        mark_fallback(root.path(), false).unwrap();
        assert!(root.path().join(FALLBACK_FILE).is_file());
        assert!(mark_fallback(&root.path().join("missing"), false).is_err());
    }

    #[test]
    fn a_skill_only_the_tool_generated_is_found() {
        let root = tempfile::tempdir().unwrap();
        let s = statement_with(
            r#"[
            {"kind":"skill","name":"g","exec":["t","skill"]},
            {"kind":"skill","name":"h","exec":["t","skill"]},
            {"kind":"skill","name":"h","repo":"skills/h"}
        ]"#,
        );
        let artifact = Some(&s.predicate.artifacts[0]);
        assert!(!has_exec_generated_skill(root.path(), &s, artifact));
        let res = root.path().join(RESOURCES_DIR);
        for dir in ["skills/h", "repo/skills/h"] {
            std::fs::create_dir_all(res.join(dir)).unwrap();
            std::fs::write(res.join(dir).join("SKILL.md"), "#").unwrap();
        }
        // `h` has a fetched source as well as exec.
        assert!(!has_exec_generated_skill(root.path(), &s, artifact));
        std::fs::create_dir_all(res.join("skills/g")).unwrap();
        std::fs::write(res.join("skills/g/SKILL.md"), "#").unwrap();
        assert!(has_exec_generated_skill(root.path(), &s, artifact));
    }

    #[test]
    fn archive_only_skills_require_an_artifact_reinstall() {
        let s = statement_with(
            r#"[
            {"kind":"skill","name":"archive","archive":"skills/archive"},
            {"kind":"skill","name":"fallback","archive":"skills/fallback"},
            {"kind":"skill","name":"fallback","repo":"skills/fallback"}
        ]"#,
        );
        let artifact = Some(&s.predicate.artifacts[0]);
        assert!(!can_repair_missing_skill(&s, "archive", artifact));
        assert!(can_repair_missing_skill(&s, "fallback", artifact));
    }

    #[test]
    fn skills_incomplete_marker_is_separate_from_finished_skill_directories() {
        let dir = tempfile::tempdir().unwrap();
        let skill = dir.path().join(RESOURCES_DIR).join("skills/good");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "# good").unwrap();

        mark_skills_incomplete(dir.path()).unwrap();
        assert!(skills_incomplete_path(dir.path()).is_file());
        assert!(skill.join("SKILL.md").is_file());

        clear_skills_incomplete(dir.path()).unwrap();
        assert!(!skills_incomplete_path(dir.path()).exists());
        assert!(skill.join("SKILL.md").is_file());
    }

    #[test]
    fn stubs_carry_the_installer_marker_and_defer_to_mise() {
        use usage_rs::complete::Shell;
        for shell in [Shell::Zsh, Shell::Bash, Shell::Fish, Shell::PowerShell] {
            let stub = stub("rg", shell).unwrap();
            assert!(stub.contains("@generated by usage"), "{stub}");
            assert!(
                stub.contains(&format!("mise completion {} --tool", shell.as_str())),
                "{stub}"
            );
            assert!(stub.contains("'rg'"), "the stub names the tool: {stub}");
            assert!(
                stub.contains(crate::tool_completions::LOADER_ENV),
                "a file is loaded by its path: {stub}"
            );
        }
        let zsh = stub("rg", Shell::Zsh).unwrap();
        assert!(zsh.starts_with("#compdef rg\n"), "{zsh}");
        assert!(
            zsh.contains("__mise_load_rg() {"),
            "the vendor's script runs in a function of its own: {zsh}"
        );
        let pwsh = stub("rg", Shell::PowerShell).unwrap();
        assert!(pwsh.contains("if ($__mise_script)"), "{pwsh}");
        assert!(
            pwsh.contains("if ($global:__mise_load_rg_busy) { return }"),
            "a script registering nothing must not recurse: {pwsh}"
        );
        assert!(
            pwsh.matches("Register-ArgumentCompleter -Native -CommandName 'rg'")
                .count()
                == 3,
            "registered once, put back after delegating, and the previous completer restored when mise has no script: {pwsh}"
        );
        // Every shell hands a completion mise has no script for back to what the
        // command had, under the name activation saved it by.
        let saved = completions::saved_name("rg");
        for shell in [Shell::Zsh, Shell::Bash, Shell::Fish, Shell::PowerShell] {
            let stub = stub("rg", shell).unwrap();
            assert!(stub.contains(&saved), "{stub}");
        }
        let fish = stub("rg", Shell::Fish).unwrap();
        assert!(
            fish.contains("complete -c 'rg' -f -a '(__mise_load_rg)'"),
            "asked for at completion time, not sourced at load: {fish}"
        );
        assert!(
            fish.contains("set fish_complete_path"),
            "the child cannot autoload this stub: {fish}"
        );
        assert!(
            zsh.contains("compstate[nmatches]"),
            "a script that completes on its own is not called again: {zsh}"
        );
        assert!(
            zsh.contains("compdef _rg 'rg'"),
            "put back after completing: {zsh}"
        );
        let bash = stub("cargo-nextest", Shell::Bash).unwrap();
        assert!(
            bash.contains("complete -F __mise_complete_cargo_2dnextest 'cargo-nextest'"),
            "{bash}"
        );
        assert!(
            bash.contains("return 124"),
            "non-function registrations: {bash}"
        );
        assert!(
            bash.contains("BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] >= 1"),
            "bash before 4.1 does not retry on 124: {bash}"
        );
        assert!(
            fish.contains("--tool $argv[1] 2>/dev/null | source"),
            "a large script is not held in a variable: {fish}"
        );
        assert!(
            zsh.contains("unfunction -- ${__mise_helpers_rg[@]:-}"),
            "the helpers of the version read last go first: {zsh}"
        );
        assert!(
            bash.contains("__mise_complete_cargo_2dnextest_restub"),
            "the stub comes back at the next prompt: {bash}"
        );
        assert!(stub("rg", Shell::Nu).is_err());
    }
}
