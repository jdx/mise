//! Installs from the artifacts of a GitHub Actions workflow's runs, for a `github:` tool with the
//! `workflow` option.
//!
//! Each successful run of the workflow on `branch` is a version. The run's artifacts stand in for
//! a release's assets: they are picked, checked and unpacked by the code that does so for
//! releases, apart from [`unwrap_artifact`], which undoes the zip GitHub puts around most of them.

use super::{GitBackendOptions, ReleaseAsset, UnifiedGitBackend, template_string_for_target};
use crate::backend::VersionInfo;
use crate::backend::asset_matcher;
use crate::backend::platform_target::PlatformTarget;
use crate::config::Settings;
use crate::file::{self, ExtractionFormat};
use crate::github;
use crate::github::actions::{RUNS_PER_PAGE, WorkflowArtifact, WorkflowRun};
use crate::toolset::ToolVersion;
use eyre::{Result, WrapErr, bail};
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
type ArtifactsCell = Arc<tokio::sync::OnceCell<Artifacts>>;

/// The artifacts of each version looked up by this process: `mise lock` asks for the same ones
/// for every platform.
static ARTIFACTS: LazyLock<Mutex<HashMap<(WorkflowSource, String), ArtifactsCell>>> =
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
        let artifacts = source.artifacts(&tv.version).await?;
        let names: Vec<String> = artifacts.iter().map(|a| a.name.clone()).collect();
        let pattern = asset_pattern
            .map(str::to_string)
            .or_else(|| opts.asset_pattern_for_target(target));
        let artifact = if let Some(pattern) = pattern {
            let pattern = template_string_for_target(&pattern, tv, target);
            self.pick_by_pattern(artifacts.iter(), &pattern, |a| &a.name)
                .ok_or_else(|| {
                    eyre::eyre!(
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
                .ok_or_else(|| eyre::eyre!("Auto-detected artifact not found: {name}"))?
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
        let mut versions = HashSet::new();
        Ok(self
            .with_versions(runs)
            .await?
            .into_iter()
            .filter(|(_, version)| versions.insert(version.clone()))
            .map(|(run, version)| VersionInfo {
                version,
                created_at: Some(run.started_at().to_string()),
                release_url: Some(run.html_url),
                // Whatever the version looks like, it is what this tool was set up to follow.
                prerelease: Some(false),
                ..Default::default()
            })
            .collect())
    }

    async fn artifacts(&self, version: &str) -> Result<Artifacts> {
        let cell = ARTIFACTS
            .lock()
            .unwrap()
            .entry((self.clone(), version.to_string()))
            .or_default()
            .clone();
        let artifacts = cell
            .get_or_try_init(|| async {
                let run = self.find_run(version).await?;
                let artifacts =
                    github::actions::list_run_artifacts(&self.api_url, &self.repo, run.id).await?;
                if artifacts.is_empty() {
                    bail!("workflow run {} has no artifacts", run.html_url);
                }
                eyre::Ok(Arc::new(artifacts))
            })
            .await?;
        Ok(artifacts.clone())
    }

    async fn find_run(&self, version: &str) -> Result<WorkflowRun> {
        let branch = self.branch().await?;
        // Reading the names of a run's artifacts takes a request, so only one page of runs is
        // searched for a version that comes from them.
        let pages = if self.version_regex.is_some() {
            1
        } else {
            SEARCHED_PAGES
        };
        let run_number = version
            .split_once('-')
            .and_then(|(number, _)| number.parse::<u64>().ok())
            .filter(|_| self.version_regex.is_none());
        for page in 1..=pages {
            let (runs, more) = self.runs_page(&branch, page).await?;
            // Runs are listed newest first, so the rest are older still.
            let passed = run_number
                .zip(runs.last())
                .is_some_and(|(wanted, oldest)| oldest.run_number < wanted);
            for runs in runs.chunks(LISTED_RUNS) {
                let found = self.with_versions(runs.to_vec()).await?;
                if let Some((run, _)) = found.into_iter().find(|(_, found)| found == version) {
                    return Ok(run);
                }
            }
            if !more || passed {
                break;
            }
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

fn compile_version_regex(pattern: &str) -> Result<Regex> {
    Regex::new(pattern).map_err(|e| eyre::eyre!("invalid artifact_version_regex {pattern:?}: {e}"))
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
pub(super) fn explain_download_error(err: eyre::Report, name: &str, api_url: &str) -> eyre::Report {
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

/// What a downloaded artifact holds.
pub(super) struct ArtifactContent {
    /// The file to install.
    pub(super) path: PathBuf,
    /// Whether `path` was taken out of the zip GitHub put around it.
    pub(super) is_inner_file: bool,
    /// Whether `path` is a zip that lost its files' executable bits.
    restore_executables: bool,
}

/// Formats that are zips themselves, and are installed as the file they are.
const ZIP_BASED: &[&str] = &[
    "aab", "apk", "appx", "ipa", "jar", "msix", "nupkg", "war", "whl", "xpi",
];

/// Undoes the zip that `actions/upload-artifact` puts around what it uploads, unless it is told
/// not to with `archive: false`. The API does not say which was used, so the file does:
///
/// - One that is not a zip, or is a zip-based format such as a `.jar`, was uploaded as it is.
/// - A zip of one file is that file, except when the artifact is itself named as a zip and
///   the file is no archive: then it is an ordinary release zip of one executable.
/// - Any other zip is unpacked as one, whatever the artifact is called.
pub(super) fn unwrap_artifact(path: &Path) -> Result<ArtifactContent> {
    let as_is = || ArtifactContent {
        path: path.to_path_buf(),
        is_inner_file: false,
        restore_executables: false,
    };
    let mut magic = vec![];
    File::open(path)?.take(4).read_to_end(&mut magic)?;
    if magic != b"PK\x03\x04" {
        return Ok(as_is());
    }
    let mut zip = zip::ZipArchive::new(File::open(path)?)
        .wrap_err_with(|| format!("failed to read {}", file::display_path(path)))?;
    let mut files = vec![];
    let mut has_executable = false;
    for index in 0..zip.len() {
        let entry = zip.by_index(index)?;
        if !entry.is_dir() {
            has_executable |= entry.unix_mode().is_some_and(|mode| mode & 0o111 != 0);
            files.push((index, entry.name()?.into_owned()));
        }
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let named_zip = ExtractionFormat::from_file_name(&name) == ExtractionFormat::Zip;
    let zip_based = Path::new(name.as_ref())
        .extension()
        .is_some_and(|ext| ZIP_BASED.contains(&ext.to_string_lossy().to_lowercase().as_str()));
    let dir = path.with_file_name("unwrapped");

    if let [(index, inner)] = files.as_slice()
        && let Some(inner) = inner.rsplit(['/', '\\']).next()
        && crate::backend::static_helpers::ensure_plain_asset_name(inner).is_ok()
        && (!named_zip || ExtractionFormat::from_file_name(inner) != ExtractionFormat::Raw)
        && (!zip_based || inner == name)
    {
        file::create_dir_all(&dir)?;
        let path = dir.join(inner);
        std::io::copy(&mut zip.by_index(*index)?, &mut File::create(&path)?)?;
        return Ok(ArtifactContent {
            path,
            is_inner_file: true,
            restore_executables: false,
        });
    }
    if zip_based {
        return Ok(as_is());
    }
    let path = if named_zip {
        path.to_path_buf()
    } else {
        // The name decides how a file is unpacked.
        file::create_dir_all(&dir)?;
        let renamed = dir.join(format!("{name}.zip"));
        file::remove_all(&renamed)?;
        file::hard_link_or_copy(path, &renamed)?;
        renamed
    };
    Ok(ArtifactContent {
        path,
        is_inner_file: false,
        restore_executables: !has_executable,
    })
}

impl ArtifactContent {
    /// Makes the programs unpacked into `dir` executable again. `actions/upload-artifact` does not
    /// record permissions, so none of the files of a zipped artifact can be run.
    pub(super) fn restore_executables(&self, dir: &Path) -> Result<()> {
        if !self.restore_executables || cfg!(windows) {
            return Ok(());
        }
        for entry in walkdir::WalkDir::new(dir) {
            let entry = entry?;
            if entry.file_type().is_file() && is_program(entry.path())? {
                file::make_executable(entry.path())?;
            }
        }
        Ok(())
    }
}

/// Whether a file starts as a script, an ELF file or a Mach-O file does.
fn is_program(path: &Path) -> Result<bool> {
    let mut magic = vec![];
    File::open(path)?.take(4).read_to_end(&mut magic)?;
    Ok(magic.starts_with(b"#!")
        || matches!(
            magic.as_slice(),
            b"\x7fELF"
                | [0xcf | 0xce, 0xfa, 0xed, 0xfe]
                | [0xfe, 0xed, 0xfa, 0xcf | 0xce]
                | [0xca, 0xfe, 0xba, 0xbe]
        ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::static_helpers::get_filename_from_url;
    use std::io::Write;

    fn zip_at(path: &Path, files: &[(&str, &[u8])]) {
        let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
        for (name, body) in files {
            zip.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(body).unwrap();
        }
        zip.finish().unwrap();
    }

    /// The name of the file installed for an artifact called `name` that is a zip of `files`.
    fn installed(name: &str, files: &[(&str, &[u8])]) -> String {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        zip_at(&path, files);
        let content = unwrap_artifact(&path).unwrap();
        assert!(content.path.is_file());
        content
            .path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string()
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
        assert_eq!(installed("tool-linux", two), "tool-linux.zip");
        assert_eq!(installed("tool.tar.gz", two), "tool.tar.gz.zip");
        assert_eq!(installed("tool.jar", two), "tool.jar");
    }

    #[test]
    fn a_file_uploaded_without_a_zip_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tool");
        std::fs::write(&path, "PK").unwrap();
        assert_eq!(unwrap_artifact(&path).unwrap().path, path);
    }

    #[cfg(unix)]
    #[test]
    fn programs_of_a_zipped_artifact_are_made_executable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tool-linux");
        zip_at(&path, &[("tool", b"\x7fELF.."), ("README", b"text")]);
        let content = unwrap_artifact(&path).unwrap();
        let install = dir.path().join("install");
        file::create_dir_all(&install).unwrap();
        file::write(install.join("tool"), "\x7fELF..").unwrap();
        file::write(install.join("README"), "text").unwrap();
        content.restore_executables(&install).unwrap();
        assert!(file::is_executable(&install.join("tool")));
        assert!(!file::is_executable(&install.join("README")));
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
