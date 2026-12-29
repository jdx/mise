//! Installs from the artifacts of a GitHub Actions workflow's runs, for a `github:` tool with the
//! `workflow` option.
//!
//! Each successful run of the workflow on `branch` is a version. The run's artifacts stand in for
//! a release's assets: they are picked, checked and unpacked by the code that does so for
//! releases, apart from [`Unwrap`], which undoes the zip GitHub puts around most of them.

use super::{
    GitBackendOptions, ReleaseAsset, UnifiedGitBackend, selection_cutoff,
    template_string_for_target,
};
use crate::backend::VersionInfo;
use crate::backend::asset_matcher;
use crate::backend::platform_target::PlatformTarget;
use crate::config::Settings;
use crate::file::{self, ExtractionFormat};
use crate::github;
use crate::github::actions::{RUNS_PER_PAGE, WorkflowArtifact, WorkflowRun};
use crate::toolset::ToolVersion;
use jdx_err::{Result, WrapErr, bail};
use regex::Regex;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

/// How many runs a listing stops at, and the most whose artifact names it reads.
const LISTED_RUNS: usize = 20;
/// The most pages a listing reads while it has found fewer than [`LISTED_RUNS`].
const LISTED_PAGES: usize = 3;
/// The most pages read to find the run of a version that is not in the listing. Artifacts expire
/// after 90 days, so an older run rarely has any left.
const SEARCHED_PAGES: usize = 10;

/// The runs a tool installs from.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct WorkflowSource {
    api_url: String,
    repo: String,
    /// The file name or ID of the workflow.
    workflow: String,
    branch: Option<String>,
    /// `artifact_version_regex`, checked to compile.
    version_regex: Option<String>,
}

type Artifacts = Arc<Vec<WorkflowArtifact>>;
/// A source, a version, and the date its run may not be newer than.
type ArtifactsKey = (WorkflowSource, String, Option<jiff::Timestamp>);
type ArtifactsCell = Arc<tokio::sync::OnceCell<Artifacts>>;

/// The artifacts of each version looked up by this process: `mise lock` asks for the same ones
/// for every platform.
static ARTIFACTS: LazyLock<Mutex<HashMap<ArtifactsKey, ArtifactsCell>>> =
    LazyLock::new(Default::default);

impl UnifiedGitBackend {
    /// The workflow this tool installs from, or `None` for one that installs from releases.
    pub(super) fn workflow_source(
        &self,
        opts: &GitBackendOptions<'_>,
    ) -> Result<Option<WorkflowSource>> {
        let Some(workflow) = opts.workflow() else {
            return Ok(None);
        };
        if self.is_gitlab() || self.is_forgejo() {
            bail!("the `workflow` option is only supported by the github backend");
        }
        Settings::get()
            .ensure_experimental(mise_config::experimental::GITHUB_WORKFLOW_ARTIFACTS.what)?;
        if opts.slsa_signer().is_some() {
            bail!(
                "slsa_signer_identity cannot be used with `workflow`: mise reads SLSA provenance \
                 from release assets"
            );
        }
        // The path GitHub shows for a workflow works as well as its file name.
        let workflow = workflow.rsplit('/').next().unwrap_or_default().to_string();
        if workflow.is_empty() {
            bail!("`workflow` must be the file name of a workflow, such as \"build.yml\"");
        }
        let version_regex = opts.plain_str("artifact_version_regex");
        if let Some(pattern) = version_regex.as_deref() {
            compile_version_regex(pattern)?;
        }
        Ok(Some(WorkflowSource {
            api_url: opts.api_url(),
            repo: self.repo(),
            workflow,
            branch: opts.plain_str("branch").map(|branch| branch.into_owned()),
            version_regex: version_regex.map(|pattern| pattern.into_owned()),
        }))
    }

    /// The artifact to install on `target`, as the asset a release would give.
    pub(super) async fn resolve_workflow_artifact(
        &self,
        source: &WorkflowSource,
        tv: &ToolVersion,
        opts: &GitBackendOptions<'_>,
        target: &PlatformTarget,
        asset_pattern: Option<&str>,
    ) -> Result<ReleaseAsset> {
        let artifacts = source.artifacts(&tv.version, selection_cutoff(tv)).await?;
        let names: Vec<String> = artifacts.iter().map(|a| a.name.clone()).collect();
        let pattern = asset_pattern
            .map(str::to_string)
            .or_else(|| opts.asset_pattern_for_target(target));
        let artifact = if let Some(pattern) = pattern {
            let pattern = template_string_for_target(&pattern, tv, target);
            self.pick_by_pattern(artifacts.iter(), &pattern, |a| &a.name)
                .ok_or_else(|| {
                    jdx_err::err!(
                        "No matching artifact found for pattern: {pattern}\nAvailable artifacts: {}",
                        names.join(", ")
                    )
                })?
        } else {
            let name = asset_matcher::AssetMatcher::new()
                .for_tool_target(target, opts.libc()?)
                .with_no_app(opts.no_app_for_target(target))
                .with_preferred_name(self.preferred_asset_name())
                .with_matching(opts.matching().unwrap_or_default())
                .with_matching_regex(opts.matching_regex().unwrap_or_default())
                .pick_from(&names)?
                .name;
            artifacts
                .iter()
                .find(|a| a.name == name)
                .ok_or_else(|| jdx_err::err!("Auto-detected artifact not found: {name}"))?
        };
        if artifact.expired {
            bail!(expired_error(&artifact.name));
        }
        Ok(ReleaseAsset {
            name: artifact.name.clone(),
            url: source.download_url(artifact),
            // The URL is an API URL already: there is no other to fall back to.
            url_api: String::new(),
            digest: artifact.digest.clone().filter(|digest| !digest.is_empty()),
            release_tag: None,
        })
    }
}

impl WorkflowSource {
    /// The versions of the newest runs, newest first.
    pub(super) async fn list_versions(&self) -> Result<Vec<VersionInfo>> {
        let branch = self.branch().await?;
        let mut runs: Vec<WorkflowRun> = vec![];
        for page in 1..=LISTED_PAGES {
            let (found, more) = self.runs_page(&branch, page).await?;
            runs.extend(found);
            if !more || runs.len() >= LISTED_RUNS {
                break;
            }
        }
        // Runs that start meanwhile push others onto the next page a second time.
        let mut seen = HashSet::new();
        runs.retain(|run| seen.insert(run.id));
        if self.version_regex.is_some() {
            runs.truncate(LISTED_RUNS);
        }
        Ok(version_infos(self.with_versions(runs).await?))
    }

    async fn artifacts(&self, version: &str, cutoff: Option<jiff::Timestamp>) -> Result<Artifacts> {
        let cell = ARTIFACTS
            .lock()
            .unwrap()
            .entry((self.clone(), version.to_string(), cutoff))
            .or_default()
            .clone();
        let artifacts = cell
            .get_or_try_init(|| async {
                let run = self.find_run(version, cutoff).await?;
                let artifacts =
                    github::actions::list_run_artifacts(&self.api_url, &self.repo, run.id).await?;
                if artifacts.is_empty() {
                    bail!("workflow run {} has no artifacts", run.html_url);
                }
                // A re-run adds its artifacts to the same list, so the date that was checked is
                // only theirs if the run has not started again meanwhile.
                if cutoff.is_some() {
                    let now = github::actions::get_workflow_run(&self.api_url, &self.repo, run.id)
                        .await?;
                    if now.run_attempt != run.run_attempt {
                        bail!(
                            "workflow run {} was started again while its artifacts were listed: \
                             try again later",
                            run.html_url
                        );
                    }
                }
                jdx_err::Ok(Arc::new(artifacts))
            })
            .await?;
        Ok(artifacts.clone())
    }

    /// The newest run that is `version` and did not start after `cutoff`. The version was chosen
    /// by the date in the listing, which can be older than a run that has built it again since.
    async fn find_run(
        &self,
        version: &str,
        cutoff: Option<jiff::Timestamp>,
    ) -> Result<WorkflowRun> {
        let branch = self.branch().await?;
        // Every listed version has to be found. Reading the names of a run's artifacts takes a
        // request, so a version that comes from them is not searched for any further back.
        let pages = if self.version_regex.is_some() {
            LISTED_PAGES
        } else {
            SEARCHED_PAGES
        };
        let run_number = version
            .split_once('-')
            .and_then(|(number, _)| number.parse::<u64>().ok())
            .filter(|_| self.version_regex.is_none());
        let mut hidden = None;
        for page in 1..=pages {
            let (runs, more) = self.runs_page(&branch, page).await?;
            // Runs are listed newest first, so the rest are older still.
            let passed = run_number
                .zip(runs.last())
                .is_some_and(|(wanted, oldest)| oldest.run_number < wanted);
            for runs in runs.chunks(LISTED_RUNS) {
                let found = self.with_versions(runs.to_vec()).await?;
                for (run, _) in found.into_iter().filter(|(_, found)| found == version) {
                    if !cutoff.is_some_and(|before| started_after(&run, before)) {
                        return Ok(run);
                    }
                    hidden.get_or_insert(run);
                }
            }
            if !more || passed {
                break;
            }
        }
        if let Some((run, before)) = hidden.zip(cutoff) {
            bail!(
                "version {version} was built again at {}, after {before}, the newest date \
                 minimum_release_age allows: {}",
                run.started_at(),
                run.html_url
            );
        }
        bail!(
            "no recent successful run of workflow {} on branch {branch} of {} has version {version}. \
             GitHub deletes artifacts after 90 days or less, so an old version cannot be installed: \
             see `mise ls-remote` for the current ones.",
            self.workflow,
            self.repo,
        )
    }

    async fn branch(&self) -> Result<String> {
        match &self.branch {
            Some(branch) => Ok(branch.clone()),
            None => github::actions::default_branch(&self.api_url, &self.repo).await,
        }
    }

    /// The runs of `branch` on one page, newest first, and whether another page may follow.
    async fn runs_page(&self, branch: &str, page: usize) -> Result<(Vec<WorkflowRun>, bool)> {
        let mut runs =
            github::actions::list_workflow_runs(&self.api_url, &self.repo, &self.workflow, page)
                .await
                .wrap_err_with(|| {
                    format!(
                        "failed to list the runs of workflow {} of {}",
                        self.workflow, self.repo
                    )
                })?;
        let more = runs.len() == RUNS_PER_PAGE;
        runs.retain(|run| run.builds_branch(branch));
        runs.sort_by_key(|run| std::cmp::Reverse(run.run_number));
        Ok((runs, more))
    }

    /// Each of `runs` with its version, without those that have none.
    async fn with_versions(&self, runs: Vec<WorkflowRun>) -> Result<Vec<(WorkflowRun, String)>> {
        let Some(pattern) = &self.version_regex else {
            return Ok(runs
                .into_iter()
                .map(|run| {
                    let version = run_version(&run);
                    (run, version)
                })
                .collect());
        };
        let regex = compile_version_regex(pattern)?;
        let jobs = runs
            .into_iter()
            .map(|run| (self.api_url.clone(), self.repo.clone(), run))
            .collect();
        let named = crate::parallel::parallel(jobs, |(api_url, repo, run)| async move {
            let names = github::actions::run_artifact_names(&api_url, &repo, &run).await?;
            Ok((run, names))
        })
        .await?;
        let mut versions = vec![];
        for (run, names) in named {
            if let Some(version) = version_from_names(&regex, &names)
                .wrap_err_with(|| format!("workflow run {}", run.html_url))?
            {
                versions.push((run, version));
            }
        }
        Ok(versions)
    }

    /// Where `artifact` is downloaded from. The path ends in `zip` for every artifact, so its
    /// name is added as a fragment, which is not sent to the server:
    /// [`get_filename_from_url`](crate::backend::static_helpers::get_filename_from_url) reads it
    /// back from the URL in `mise.lock`.
    fn download_url(&self, artifact: &WorkflowArtifact) -> String {
        format!(
            "{}/repos/{}/actions/artifacts/{}/zip#{}",
            self.api_url,
            self.repo,
            artifact.id,
            urlencoding::encode(&artifact.name)
        )
    }
}

/// The versions of `runs`, which are newest first, each listed once. A version that several runs
/// have built has the date of the first of them, because `minimum_release_age` allows it from
/// then on: [`WorkflowSource::find_run`] picks the newest of its runs that is old enough.
fn version_infos(runs: Vec<(WorkflowRun, String)>) -> Vec<VersionInfo> {
    let mut versions: Vec<VersionInfo> = vec![];
    let mut listed: HashMap<String, usize> = HashMap::new();
    for (run, version) in runs {
        let info = VersionInfo {
            version: version.clone(),
            created_at: Some(run.started_at().to_string()),
            release_url: Some(run.html_url),
            // Whatever the version looks like, it is what this tool was set up to follow.
            prerelease: Some(false),
            ..Default::default()
        };
        match listed.get(&version) {
            // A run with a lower number can have been started again later.
            Some(&index) if info.created_at < versions[index].created_at => versions[index] = info,
            Some(_) => {}
            None => {
                listed.insert(version, versions.len());
                versions.push(info);
            }
        }
    }
    versions
}

fn started_after(run: &WorkflowRun, before: jiff::Timestamp) -> bool {
    let build = VersionInfo {
        created_at: Some(run.started_at().to_string()),
        ..Default::default()
    };
    build.hidden_by_date(before)
}

fn compile_version_regex(pattern: &str) -> Result<Regex> {
    Regex::new(pattern)
        .map_err(|e| jdx_err::err!("invalid artifact_version_regex {pattern:?}: {e}"))
}

/// The version of a run no `artifact_version_regex` names: which run it is, and of what commit.
fn run_version(run: &WorkflowRun) -> String {
    let sha = run.head_sha.get(..7).unwrap_or(&run.head_sha);
    format!("{}-{sha}", run.run_number)
}

/// The one version `regex` finds in the artifact names of a run: its first group, or all it
/// matches. Two different ones mean it also matches artifacts it should not.
fn version_from_names(regex: &Regex, names: &[String]) -> Result<Option<String>> {
    let versions: BTreeSet<&str> = names
        .iter()
        .filter_map(|name| {
            let captures = regex.captures(name)?;
            captures.get(1).or_else(|| captures.get(0))
        })
        .map(|found| found.as_str())
        .filter(|version| !version.is_empty())
        .collect();
    if versions.len() > 1 {
        bail!(
            "artifact_version_regex {:?} finds more than one version in its artifact names: {}",
            regex.as_str(),
            versions.into_iter().collect::<Vec<_>>().join(", ")
        );
    }
    Ok(versions.into_iter().next().map(str::to_string))
}

/// Whether `url` downloads a workflow artifact, as [`WorkflowSource::download_url`] writes it.
pub(crate) fn is_artifact_url(url: &str) -> bool {
    artifact_name_in_url(url).is_some()
}

/// The encoded artifact name in a URL [`WorkflowSource::download_url`] wrote.
pub(crate) fn artifact_name_in_url(url: &str) -> Option<&str> {
    let (path, name) = url.split_once('#')?;
    let id = path
        .strip_suffix("/zip")?
        .rsplit_once("/actions/artifacts/")?
        .1;
    (!name.is_empty() && !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then_some(name)
}

fn expired_error(name: &str) -> String {
    format!(
        "workflow artifact {name} has expired and GitHub no longer serves it. Install a newer \
         version, and run `mise upgrade` or `mise lock` if mise.lock records this one."
    )
}

/// The HTTP status in the message of a failed request. The client turns GitHub's errors into text
/// with the response in it, and the URL there can hold any digits.
fn refused_status(message: &str) -> Option<u16> {
    xx::regex!(r"^HTTP status client error \((\d{3})\b")
        .captures(message)?
        .get(1)?
        .as_str()
        .parse()
        .ok()
}

/// Says why GitHub refused the download of a workflow artifact.
pub(super) fn explain_download_error(
    err: jdx_err::Report,
    name: &str,
    api_url: &str,
) -> jdx_err::Report {
    match refused_status(&err.to_string()) {
        Some(404 | 410) => err.wrap_err(expired_error(name)),
        Some(401 | 403) if github::resolve_token_for_api_url(api_url).is_none() => {
            err.wrap_err(format!(
                "GitHub serves workflow artifact {name} only with a token, even from a public \
                 repository. Set GITHUB_TOKEN, or see \
                 https://mise.jdx.dev/dev-tools/github-tokens.html"
            ))
        }
        _ => err,
    }
}

/// How a downloaded artifact is unpacked.
#[derive(Default, Clone, Copy)]
pub(super) struct Unwrap {
    /// The `format` option. It says what the installed file is, so a zip that is not of that
    /// format is not unpacked as one.
    pub(super) format: Option<ExtractionFormat>,
    /// Only archives can be installed, so a zip around any other file is unpacked itself.
    pub(super) archives_only: bool,
}

/// Formats that are zips themselves, and are installed as the file they are.
const ZIP_BASED: &[&str] = &[
    "aab", "apk", "appx", "ipa", "jar", "msix", "nupkg", "war", "whl", "xpi",
];

impl Unwrap {
    /// Undoes the zip that `actions/upload-artifact` puts around what it uploads, unless it is
    /// told not to with `archive: false`. The API does not say which was used, so the file does:
    ///
    /// - One that is not a zip, or is a zip-based format such as a `.jar`, was uploaded as it is.
    /// - A zip of one file is that file, except when the artifact is itself named as a zip and
    ///   the file is no archive: then it is an ordinary release zip of one executable.
    /// - Any other zip is unpacked as one, whatever the artifact is called.
    ///
    /// Returns `path` itself or a file it writes to `scratch`, from [`scratch_dir`].
    pub(super) fn artifact(&self, path: &Path, scratch: &Path) -> Result<PathBuf> {
        let Some(mut zip) = open_zip(path)? else {
            return Ok(path.to_path_buf());
        };
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let named_zip = ExtractionFormat::from_file_name(&name) == ExtractionFormat::Zip;
        let zip_based = Path::new(name.as_ref())
            .extension()
            .is_some_and(|ext| ZIP_BASED.contains(&ext.to_string_lossy().to_lowercase().as_str()));

        if let Some((index, inner)) = only_file(&mut zip)?
            && self.takes_out(&inner, named_zip)
            && (!zip_based || inner == name)
        {
            return take_out(path, &mut zip, index, &scratch.join(inner));
        }
        if zip_based || self.format.is_some_and(|f| f != ExtractionFormat::Zip) {
            return Ok(path.to_path_buf());
        }
        let programs = lost_programs(&mut zip)?;
        if named_zip && programs.is_empty() {
            return Ok(path.to_path_buf());
        }
        // The name decides how a file is unpacked. Adding to the artifact's own name could make it
        // too long.
        let renamed = scratch.join("artifact.zip");
        if programs.is_empty() {
            file::hard_link_or_copy(path, &renamed)?;
        } else {
            copy_with_programs(path, &mut zip, &programs, &renamed)?;
        }
        Ok(renamed)
    }

    /// Whether the only file of a zip is installed in place of the zip.
    fn takes_out(&self, inner: &str, named_zip: bool) -> bool {
        let format = ExtractionFormat::from_file_name(inner);
        // `format = "zip"` is about this zip, unless the file is one too.
        if self.format == Some(ExtractionFormat::Zip) && format != ExtractionFormat::Zip {
            return false;
        }
        if self.archives_only {
            return format.is_archive();
        }
        !named_zip || format != ExtractionFormat::Raw
    }
}

type Zip = zip::ZipArchive<File>;

/// The one file in the zip at `path`, taken out of it to `scratch`. This is what a build attests before it is
/// uploaded, also when the zip is what gets unpacked.
pub(super) fn file_inside(path: &Path, scratch: &Path) -> Result<Option<PathBuf>> {
    let Some(mut zip) = open_zip(path)? else {
        return Ok(None);
    };
    let Some((index, name)) = only_file(&mut zip)? else {
        return Ok(None);
    };
    take_out(path, &mut zip, index, &scratch.join(name)).map(Some)
}

/// Where to unpack the download at `path`: on the same filesystem, under a name that no artifact
/// has. It is deleted when dropped.
pub(super) fn scratch_dir(path: &Path) -> Result<tempfile::TempDir> {
    let parent = path.parent().unwrap_or(Path::new("."));
    tempfile::tempdir_in(parent).wrap_err_with(|| {
        format!(
            "failed to create a directory in {}",
            file::display_path(parent)
        )
    })
}

/// `None` for a file that is not a zip.
fn open_zip(path: &Path) -> Result<Option<Zip>> {
    if read_magic(File::open(path)?)? != b"PK\x03\x04" {
        return Ok(None);
    }
    zip::ZipArchive::new(File::open(path)?)
        .map(Some)
        .wrap_err_with(|| format!("failed to read {}", file::display_path(path)))
}

/// The index and name of the file in `zip`, if there is only one and its name is usable.
fn only_file(zip: &mut Zip) -> Result<Option<(usize, String)>> {
    let mut only = None;
    for index in 0..zip.len() {
        let entry = zip.by_index(index)?;
        if entry.is_dir() {
            continue;
        }
        if only.is_some() {
            return Ok(None);
        }
        only = Some((index, entry.name()?.into_owned()));
    }
    Ok(only.and_then(|(index, path)| {
        let name = path.rsplit(['/', '\\']).next()?;
        crate::backend::static_helpers::ensure_plain_asset_name(name).ok()?;
        Some((index, name.to_string()))
    }))
}

/// Writes the file at `index` of the zip at `source` to `dest`.
fn take_out(source: &Path, zip: &mut Zip, index: usize, dest: &Path) -> Result<PathBuf> {
    // Whoever uploads the artifact chooses what it unpacks to.
    let mut limit = file::ExtractLimit::for_inputs([source])?;
    let mut reader = limit.reader(zip.by_index(index)?);
    std::io::copy(&mut reader, &mut File::create(dest)?)?;
    Ok(dest.to_path_buf())
}

/// The entries of `zip` that are programs, when none of its files is executable.
/// `actions/upload-artifact` does not record permissions, so nothing it zips could be run.
fn lost_programs(zip: &mut Zip) -> Result<HashSet<usize>> {
    let mut programs = HashSet::new();
    for index in 0..zip.len() {
        let entry = zip.by_index(index)?;
        if !entry.is_file() {
            continue;
        }
        if entry.unix_mode().is_some_and(|mode| mode & 0o111 != 0) {
            return Ok(HashSet::new());
        }
        if is_program(&read_magic(entry)?) {
            programs.insert(index);
        }
    }
    Ok(programs)
}

/// Writes `zip`, the file at `source`, to `dest` with `programs` executable. This is done before
/// the zip is unpacked, because the options that name executables look for the bit.
fn copy_with_programs(
    source: &Path,
    zip: &mut Zip,
    programs: &HashSet<usize>,
    dest: &Path,
) -> Result<()> {
    let mut limit = file::ExtractLimit::for_inputs([source])?;
    let mut copy = zip::ZipWriter::new(File::create(dest)?);
    for index in 0..zip.len() {
        let entry = zip.by_index_raw(index)?;
        if !programs.contains(&index) {
            copy.raw_copy_file(entry)?;
            continue;
        }
        let modified = entry
            .last_modified()
            .filter(zip::DateTime::is_valid)
            .unwrap_or_default();
        if entry.system() == zip::System::Unix {
            copy.raw_copy_file_touch(entry, modified, Some(0o755))?;
            continue;
        }
        // A raw copy keeps the system, and permissions are only read from a Unix entry.
        let options = zip::write::SimpleFileOptions::default()
            .system(zip::System::Unix)
            .unix_permissions(0o755)
            .last_modified_time(modified)
            .large_file(entry.size() >= u64::from(u32::MAX));
        copy.start_file(entry.name()?, options)?;
        drop(entry);
        std::io::copy(&mut limit.reader(zip.by_index(index)?), &mut copy)?;
    }
    copy.finish()?;
    Ok(())
}

fn read_magic(file: impl Read) -> Result<Vec<u8>> {
    let mut magic = vec![];
    file.take(4).read_to_end(&mut magic)?;
    Ok(magic)
}

/// Whether a file that starts with `magic` is a script, an ELF file or a Mach-O file.
fn is_program(magic: &[u8]) -> bool {
    magic.starts_with(b"#!")
        || matches!(
            magic,
            b"\x7fELF"
                | [0xcf | 0xce, 0xfa, 0xed, 0xfe]
                | [0xfe, 0xed, 0xfa, 0xcf | 0xce]
                | [0xca, 0xfe, 0xba, 0xbe]
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::static_helpers::get_filename_from_url;
    use std::io::Write;

    fn zip_at(path: &Path, files: &[(&str, &[u8])]) {
        zip_from(zip::System::Unix, path, files);
    }

    fn zip_from(system: zip::System, path: &Path, files: &[(&str, &[u8])]) {
        let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
        let options = zip::write::SimpleFileOptions::default().system(system);
        for (name, body) in files {
            zip.start_file(*name, options).unwrap();
            zip.write_all(body).unwrap();
        }
        zip.finish().unwrap();
    }

    /// The name of the file installed for an artifact called `name` that is a zip of `files`.
    fn installed(name: &str, files: &[(&str, &[u8])]) -> String {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        zip_at(&path, files);
        let scratch = scratch_dir(&path).unwrap();
        let content = Unwrap::default().artifact(&path, scratch.path()).unwrap();
        assert!(content.is_file());
        content.file_name().unwrap().to_string_lossy().to_string()
    }

    #[test]
    fn an_artifact_can_have_a_long_name() {
        let name = "n".repeat(255);
        assert_eq!(installed(&name, &[("tool.tar.gz", b"x")]), "tool.tar.gz");
        let two: &[(&str, &[u8])] = &[("tool", b"#!"), ("README", b"x")];
        assert_eq!(installed(&name, two), "artifact.zip");
    }

    #[test]
    fn unpacking_leaves_the_other_downloads_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tool");
        zip_at(&path, &[("tool", b"x")]);
        let scratch = scratch_dir(&path).unwrap();
        let inside = file_inside(&path, scratch.path()).unwrap().unwrap();
        assert_eq!(std::fs::read(inside).unwrap(), b"x");
        drop(scratch);
        let left = std::fs::read_dir(dir.path()).unwrap();
        let left: Vec<_> = left.map(|entry| entry.unwrap().path()).collect();
        assert_eq!(left, [path]);
    }

    #[test]
    fn a_zip_around_one_file_is_undone() {
        let one = |name| installed("tool-linux", &[(name, b"x")]);
        assert_eq!(one("tool.tar.gz"), "tool.tar.gz");
        assert_eq!(one("dist/tool.tar.gz"), "tool.tar.gz");
        assert_eq!(one("tool"), "tool");
        // named after the file it holds
        assert_eq!(
            installed("tool.tar.gz", &[("tool.tar.gz", b"x")]),
            "tool.tar.gz"
        );
        assert_eq!(installed("tool.jar", &[("tool.jar", b"x")]), "tool.jar");
        assert_eq!(installed("tool.zip", &[("inner.zip", b"x")]), "inner.zip");
    }

    #[test]
    fn a_zip_of_the_tool_is_kept() {
        let two: &[(&str, &[u8])] = &[("tool", b"x"), ("README", b"x")];
        assert_eq!(installed("tool.zip", two), "tool.zip");
        assert_eq!(installed("tool.zip", &[("tool.exe", b"x")]), "tool.zip");
        assert_eq!(installed("tool-linux", two), "artifact.zip");
        assert_eq!(installed("tool.tar.gz", two), "artifact.zip");
        assert_eq!(installed("tool.jar", two), "tool.jar");
    }

    #[test]
    fn a_file_uploaded_without_a_zip_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tool");
        std::fs::write(&path, "PK").unwrap();
        let content = Unwrap::default().artifact(&path, dir.path()).unwrap();
        assert_eq!(content, path);
    }

    #[test]
    fn programs_of_a_zipped_artifact_are_made_executable() {
        for system in [zip::System::Unix, zip::System::Dos] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("tool.zip");
            zip_from(
                system,
                &path,
                &[
                    ("bin/tool", b"\x7fELF.."),
                    ("run", b"#!/bin/sh"),
                    ("README", b"text"),
                ],
            );
            let scratch = scratch_dir(&path).unwrap();
            let content = Unwrap::default().artifact(&path, scratch.path()).unwrap();
            assert_eq!(content.file_name().unwrap(), "artifact.zip");
            let mut zip = zip::ZipArchive::new(File::open(&content).unwrap()).unwrap();
            let mut executable = |name: &str| {
                let mut entry = zip.by_name(name).unwrap();
                let mut body = String::new();
                entry.read_to_string(&mut body).unwrap();
                (entry.unix_mode().unwrap() & 0o111 != 0, body)
            };
            assert_eq!(executable("bin/tool"), (true, "\x7fELF..".to_string()));
            assert_eq!(executable("run"), (true, "#!/bin/sh".to_string()));
            assert_eq!(executable("README"), (false, "text".to_string()));
        }
    }

    #[test]
    fn a_format_describes_the_installed_file() {
        let name = |format: &str, name: &str, files: &[(&str, &[u8])]| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(name);
            zip_at(&path, files);
            let format = ExtractionFormat::from_ext(format);
            let unwrap = Unwrap {
                format,
                ..Default::default()
            };
            let scratch = scratch_dir(&path).unwrap();
            let path = unwrap.artifact(&path, scratch.path()).unwrap();
            path.file_name().unwrap().to_string_lossy().to_string()
        };
        let two: &[(&str, &[u8])] = &[("tool", b"x"), ("README", b"x")];
        assert_eq!(
            name("zip", "linux", &[("tool.tar.gz", b"x")]),
            "artifact.zip"
        );
        assert_eq!(name("zip", "linux", two), "artifact.zip");
        assert_eq!(name("tar.gz", "linux", &[("tool.bin", b"x")]), "tool.bin");
        assert_eq!(name("raw", "bundle", two), "bundle");
    }

    #[test]
    fn a_loose_file_is_no_additional_archive() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("extras");
        let unwrap = Unwrap {
            archives_only: true,
            ..Default::default()
        };
        zip_at(&path, &[("tool", b"x")]);
        let scratch = scratch_dir(&path).unwrap();
        let content = unwrap.artifact(&path, scratch.path()).unwrap();
        assert_eq!(content.file_name().unwrap(), "artifact.zip");
        zip_at(&path, &[("extras.tar.gz", b"x")]);
        let content = unwrap.artifact(&path, scratch.path()).unwrap();
        assert_eq!(content.file_name().unwrap(), "extras.tar.gz");
    }

    #[test]
    fn options_removed_from_config_do_not_come_back_from_an_install() {
        use crate::backend::backend_type::BackendType;
        for key in super::super::WORKFLOW_OPTIONS {
            assert!(
                crate::backend::option_spec::is_install_time_option_key_for_type(
                    &BackendType::Github,
                    key
                ),
                "{key}"
            );
        }
    }

    #[test]
    fn a_locked_artifact_gets_the_login_of_api_url_back() {
        let logins = super::super::ConfiguredLogins {
            direct: None,
            api: Some(url::Url::parse("https://me:secret@ghe.example/api/v3").unwrap()),
        };
        let path = "ghe.example/api/v3/repos/o/r/actions/artifacts/1/zip#tool.zip";
        let expected = format!("https://me:secret@{path}");
        let locked = format!("https://{path}");
        assert_eq!(logins.locked_primary(&locked, "").url, expected);
        assert_eq!(logins.locked_additional(&locked, "").url, expected);
    }

    #[test]
    fn a_refused_download_is_told_by_its_status() {
        let error = |status| {
            format!("HTTP status client error ({status}) for url (https://h/404)\ngithub auth: no")
        };
        assert_eq!(refused_status(&error("401 Unauthorized")), Some(401));
        assert_eq!(refused_status(&error("410 Gone")), Some(410));
        assert_eq!(
            refused_status("connection reset for url (https://h/404)"),
            None
        );
    }

    #[test]
    fn a_version_is_read_from_artifact_names() {
        let names = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let regex = Regex::new(r"^tool-(\d[^-]*)-").unwrap();
        let version = |list: &[&str]| version_from_names(&regex, &names(list)).unwrap();
        assert_eq!(
            version(&["tool-1.2-linux", "tool-1.2-macos", "docs"]).as_deref(),
            Some("1.2")
        );
        assert_eq!(version(&["docs"]), None);
        let whole = Regex::new(r"\d+\.\d+").unwrap();
        assert_eq!(
            version_from_names(&whole, &names(&["tool-1.2-linux"]))
                .unwrap()
                .as_deref(),
            Some("1.2")
        );
        let err = version_from_names(&regex, &names(&["tool-1.2-linux", "tool-1.3-linux"]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("1.2, 1.3"), "{err}");
    }

    #[test]
    fn the_lockfile_url_names_the_artifact() {
        let source = WorkflowSource {
            api_url: "https://api.github.com".to_string(),
            repo: "owner/tool".to_string(),
            workflow: "build.yml".to_string(),
            branch: None,
            version_regex: None,
        };
        let url = source.download_url(&WorkflowArtifact {
            id: 12,
            name: "tool 1.2#x.tar.gz".to_string(),
            expired: false,
            expires_at: None,
            digest: None,
        });
        assert!(is_artifact_url(&url), "{url}");
        assert_eq!(get_filename_from_url(&url), "tool 1.2#x.tar.gz");
        // a fragment on any other URL is still ignored
        let other = "https://example.com/tool.zip#readme";
        assert!(!is_artifact_url(other));
        assert_eq!(get_filename_from_url(other), "tool.zip");
    }
}
