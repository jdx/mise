//! Workflow runs and the artifacts they upload, from GitHub's Actions API.

use super::{get_headers, next_page};
use crate::cache::CacheManagerBuilder;
use heck::ToKebabCase;
use jdx_err::Result;
use serde::{Deserialize, Serialize};

/// The most runs GitHub returns in one page.
pub const RUNS_PER_PAGE: usize = 100;

#[derive(Debug, Clone, Deserialize)]
pub struct WorkflowRun {
    pub id: u64,
    /// Counts up by one for each run of the workflow. A re-run keeps it.
    pub run_number: u64,
    #[serde(default)]
    pub run_attempt: u64,
    pub event: String,
    pub conclusion: Option<String>,
    pub head_branch: Option<String>,
    pub head_sha: String,
    pub html_url: String,
    pub created_at: String,
    /// When the latest attempt started, so later than `created_at` for a re-run.
    pub run_started_at: Option<String>,
    pub repository: RunRepository,
    /// The repository the commit is from. `None` when that fork is deleted.
    pub head_repository: Option<RunRepository>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RunRepository {
    pub id: u64,
}

impl WorkflowRun {
    /// Whether this is a successful run of the repository's own code on `branch`.
    ///
    /// A pull request from a fork can come from a branch of any name, so the event and the
    /// head repository are checked as well. The events accepted are the ones only someone with
    /// write access to the repository can cause.
    pub fn builds_branch(&self, branch: &str) -> bool {
        self.conclusion.as_deref() == Some("success")
            && matches!(
                self.event.as_str(),
                "push" | "schedule" | "workflow_dispatch"
            )
            && self.head_branch.as_deref() == Some(branch)
            && self
                .head_repository
                .as_ref()
                .is_some_and(|head| head.id == self.repository.id)
    }

    pub fn started_at(&self) -> &str {
        self.run_started_at.as_deref().unwrap_or(&self.created_at)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct WorkflowArtifact {
    pub id: u64,
    pub name: String,
    #[serde(default)]
    pub expired: bool,
    #[serde(default)]
    pub expires_at: Option<jiff::Timestamp>,
    /// `sha256:` of what the download serves. An older GitHub Enterprise Server has none.
    #[serde(default)]
    pub digest: Option<String>,
}

#[derive(Deserialize)]
struct WorkflowRuns {
    workflow_runs: Vec<WorkflowRun>,
}

#[derive(Deserialize)]
struct WorkflowArtifacts {
    artifacts: Vec<WorkflowArtifact>,
}

#[derive(Deserialize)]
struct RepositoryBranch {
    default_branch: String,
}

/// The artifacts a run had when they were listed, each with the time it expires.
#[derive(Serialize, Deserialize, Clone)]
struct ArtifactNames(Vec<(String, Option<jiff::Timestamp>)>);

impl ArtifactNames {
    fn new(artifacts: Vec<WorkflowArtifact>) -> Self {
        let available = artifacts.into_iter().filter(|a| !a.expired);
        Self(available.map(|a| (a.name, a.expires_at)).collect())
    }

    fn available_at(&self, now: jiff::Timestamp) -> Vec<String> {
        let available = self
            .0
            .iter()
            .filter(|(_, expires)| expires.is_none_or(|expires| now < expires));
        available.map(|(name, _)| name.clone()).collect()
    }
}

pub async fn default_branch(api_url: &str, repo: &str) -> Result<String> {
    let url = format!("{api_url}/repos/{repo}");
    let headers = get_headers(&url, api_url)?;
    let repository = crate::http::HTTP_FETCH
        .json_with_headers::<RepositoryBranch, _>(&url, &headers)
        .await?;
    Ok(repository.default_branch)
}

/// Page `page` (from 1) of the runs of `workflow`, a file name or ID, newest first.
///
/// The list is never filtered by GitHub: with `branch`, `event` or `status` the endpoint becomes
/// a search, which has returned old runs as the newest
/// (<https://github.com/oprypin/nightly.link/issues/94>).
pub async fn list_workflow_runs(
    api_url: &str,
    repo: &str,
    workflow: &str,
    page: usize,
) -> Result<Vec<WorkflowRun>> {
    let workflow = urlencoding::encode(workflow);
    let url = format!(
        "{api_url}/repos/{repo}/actions/workflows/{workflow}/runs?per_page={RUNS_PER_PAGE}&page={page}"
    );
    let headers = get_headers(&url, api_url)?;
    let runs = crate::http::HTTP_FETCH
        .json_with_headers::<WorkflowRuns, _>(&url, &headers)
        .await?;
    Ok(runs.workflow_runs)
}

pub async fn get_workflow_run(api_url: &str, repo: &str, run_id: u64) -> Result<WorkflowRun> {
    let url = format!("{api_url}/repos/{repo}/actions/runs/{run_id}");
    let headers = get_headers(&url, api_url)?;
    crate::http::HTTP_FETCH
        .json_with_headers::<WorkflowRun, _>(&url, &headers)
        .await
}

/// The artifacts of a run. Of several with one name, which a re-run leaves behind, only the
/// newest is returned.
pub async fn list_run_artifacts(
    api_url: &str,
    repo: &str,
    run_id: u64,
) -> Result<Vec<WorkflowArtifact>> {
    let mut url = format!("{api_url}/repos/{repo}/actions/runs/{run_id}/artifacts?per_page=100");
    let mut artifacts = vec![];
    loop {
        let headers = get_headers(&url, api_url)?;
        let (page, headers) = crate::http::HTTP_FETCH
            .json_headers_with_headers::<WorkflowArtifacts, _>(&url, &headers)
            .await?;
        artifacts.extend(page.artifacts);
        let Some(next) = next_page(&headers) else {
            break;
        };
        url = crate::http::resolve_pagination_url(&url, &next)?;
    }
    Ok(newest_of_each_name(artifacts))
}

fn newest_of_each_name(mut artifacts: Vec<WorkflowArtifact>) -> Vec<WorkflowArtifact> {
    artifacts.sort_by(|a, b| a.name.cmp(&b.name).then(b.id.cmp(&a.id)));
    artifacts.dedup_by(|a, b| a.name == b.name);
    artifacts
}

/// The names of a finished run's artifacts that have not expired. They only change with another
/// attempt, so each attempt's names are requested once and kept with their expiry.
pub async fn run_artifact_names(
    api_url: &str,
    repo: &str,
    run: &WorkflowRun,
) -> Result<Vec<String>> {
    let key = format!(
        "{}-artifacts-{}",
        repo.to_kebab_case(),
        crate::hash::hash_to_str(&(api_url, repo, run.id, run.run_attempt))
    );
    let cache = CacheManagerBuilder::new(super::cache_dir().join(format!("{key}.msgpack.z")))
        .build::<ArtifactNames>();
    let names = cache
        .get_or_try_init_async(async || {
            let artifacts = list_run_artifacts(api_url, repo, run.id).await?;
            Ok(ArtifactNames::new(artifacts))
        })
        .await?;
    Ok(names.available_at(jiff::Timestamp::now()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(event: &str, branch: &str, conclusion: &str, head_repository: u64) -> WorkflowRun {
        serde_json::from_value(serde_json::json!({
            "id": 1, "run_number": 7, "run_attempt": 1, "event": event,
            "conclusion": conclusion, "head_branch": branch, "head_sha": "abc",
            "html_url": "", "created_at": "2026-01-01T00:00:00Z",
            "run_started_at": null,
            "repository": {"id": 10}, "head_repository": {"id": head_repository},
        }))
        .unwrap()
    }

    #[test]
    fn only_the_repositorys_own_successful_runs_build_a_branch() {
        for event in ["push", "schedule", "workflow_dispatch"] {
            assert!(run(event, "main", "success", 10).builds_branch("main"));
        }
        assert!(!run("push", "main", "failure", 10).builds_branch("main"));
        assert!(!run("push", "topic", "success", 10).builds_branch("main"));
        assert!(!run("push", "main", "success", 11).builds_branch("main"));
        for event in ["pull_request", "pull_request_target", "workflow_run"] {
            assert!(!run(event, "main", "success", 10).builds_branch("main"));
        }
        let mut deleted_fork = run("push", "main", "success", 10);
        deleted_fork.head_repository = None;
        assert!(!deleted_fork.builds_branch("main"));
    }

    #[test]
    fn expired_artifacts_have_no_names() {
        let artifacts: Vec<WorkflowArtifact> = serde_json::from_value(serde_json::json!([
            {"id": 1, "name": "gone", "expired": true, "expires_at": "2026-01-01T00:00:00Z"},
            {"id": 2, "name": "short", "expired": false, "expires_at": "2026-02-01T00:00:00Z"},
            {"id": 3, "name": "long", "expired": false, "expires_at": "2026-04-01T00:00:00Z"},
            {"id": 4, "name": "unknown", "expired": false, "expires_at": null},
        ]))
        .unwrap();
        let names = ArtifactNames::new(artifacts);
        let at = |time: &str| names.available_at(time.parse().unwrap());
        assert_eq!(at("2026-01-15T00:00:00Z"), ["short", "long", "unknown"]);
        assert_eq!(at("2026-03-01T00:00:00Z"), ["long", "unknown"]);
    }

    #[test]
    fn a_rerun_replaces_the_artifact_of_the_same_name() {
        let artifact = |id, name: &str| WorkflowArtifact {
            id,
            name: name.to_string(),
            expired: false,
            expires_at: None,
            digest: None,
        };
        let newest = newest_of_each_name(vec![
            artifact(1, "tool"),
            artifact(2, "other"),
            artifact(3, "tool"),
        ]);
        let ids: Vec<_> = newest.iter().map(|a| a.id).collect();
        assert_eq!(ids, [2, 3]);
    }
}
