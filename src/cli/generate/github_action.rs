use std::process::Command;

use jdx_err::bail;
use mise_config::upgrade_prs::DEFAULT_BRANCH_PREFIX;
use xx::file;

use crate::config::Config;
use crate::file::display_path;
use crate::git::Git;

use super::super::upgrade_groups;
use super::super::upgrade_pr::{DEFAULT_BRANCH, REBASE_MARKER};

/// The weekly schedule of an upgrade workflow, which runs every group.
const WEEKLY: &str = "0 6 * * 1";
/// Every day, of which Monday runs all groups and the others the
/// `--daily-group` ones.
const DAILY: &str = "0 6 * * *";
/// Every day after the one above, for `--daily-security`. It is another time so
/// that a run can tell the two apart.
const SECURITY: &str = "30 6 * * *";

/// GitHub's page for a new token, with the access upgrade pull requests need.
const TOKEN_URL: &str = "https://github.com/settings/personal-access-tokens/new?name=mise-upgrade&contents=write&pull_requests=write&workflows=write";

/// Generate a GitHub Actions workflow that runs a mise task
///
/// The workflow runs the task named by --task on pull requests, tags, manual
/// dispatch, and pushes to the current branch. It prints YAML unless you pass
/// --write, which saves `.github/workflows/<NAME>.yml` in the repository root and
/// replaces an existing file. Define the task and review the triggers before
/// committing the workflow.
///
/// With --upgrade-pr, the workflow instead runs `mise upgrade --pr` every Monday
/// and on manual dispatch, through jdx/mise-action/upgrade. That opens pull requests for the project's tools, each
/// package manager's dependencies, GitHub Actions and Docker images, or for the
/// `[upgrade_prs]` groups when mise.toml has some, and --daily-group runs some
/// groups on the other days too. --daily-security adds a daily run that only
/// updates packages with a known vulnerability. With --task, for a mise.toml without groups,
/// it keeps one pull request open with the newest versions of the tools
/// instead, and of the dependencies with --deps, which the task must pass
/// before it is opened or updated.
/// It also runs when someone ticks the rebase box mise comments on one of the
/// pull requests, and redoes that pull request from the latest base branch. See
/// https://mise.jdx.dev/dev-tools/upgrade-prs.html
#[derive(Debug, usage_rs::Args)]
#[usage(
    verbatim_doc_comment,
    example(
        "mise generate github-action",
        help = "Print a workflow that runs the ci task"
    ),
    example(
        "mise generate github-action --write",
        help = "Save it as .github/workflows/ci.yml"
    ),
    example(
        "mise generate github-action --task lint --name lint --write",
        help = "Save a workflow that runs the lint task as .github/workflows/lint.yml"
    ),
    example(
        "mise generate github-action --upgrade-pr --write",
        help = "Save a weekly workflow that opens upgrade pull requests as .github/workflows/mise-upgrade.yml"
    )
)]
pub(super) struct GithubAction {
    /// The task to run when the workflow is triggered [default: ci]
    ///
    /// With --upgrade-pr, the task that verifies the upgrade, which then goes into one pull request, and no task by default.
    #[usage(long, short)]
    task: Option<String>,
    /// Write the workflow to `.github/workflows/<NAME>.yml` instead of printing it
    #[usage(long, short)]
    write: bool,
    /// Name of the workflow and its file [default: ci, or mise-upgrade with --upgrade-pr]
    #[usage(long)]
    name: Option<String>,
    /// Generate a scheduled workflow that opens pull requests upgrading the project's tools and dependencies
    #[usage(long)]
    upgrade_pr: bool,
    /// With --task, include project dependency updates in the upgrade pull request
    ///
    /// Without --task, the pull requests cover them already.
    /// The npm provider updates the first existing lockfile. It checks
    /// aube-lock.yaml, pnpm-lock.yaml, bun.lock, yarn.lock,
    /// npm-shrinkwrap.json and package-lock.json, in that order.
    #[usage(long, requires = "upgrade_pr")]
    deps: bool,
    /// The repository secret holding the token mise opens pull requests with [default: GITHUB_TOKEN]
    ///
    /// GitHub starts no workflows for pull requests opened with the
    /// workflow's own GITHUB_TOKEN, so CI does not run on them, and that token
    /// cannot change workflow files, so GitHub Actions are not updated. A
    /// GitHub App token or a fine-grained personal access token with contents,
    /// pull requests and workflows write access does both.
    #[usage(long, requires = "upgrade_pr", value_name = "SECRET")]
    token_secret: Option<String>,
    /// Also run the `[upgrade_prs]` groups whose names match this glob, or a comma-separated list of them, on the other days of the week (repeatable)
    #[usage(long, requires = "upgrade_pr", value_name = "GLOB")]
    daily_group: Vec<String>,
    /// Also run every day for packages with a known vulnerability only, which get pull requests of their own
    ///
    /// That run is `mise upgrade --pr --pr-security`.
    #[usage(long, requires = "upgrade_pr")]
    daily_security: bool,
}

impl GithubAction {
    fn name(&self) -> &str {
        match &self.name {
            Some(name) => name,
            None if self.upgrade_pr => "mise-upgrade",
            None => "ci",
        }
    }

    pub(super) async fn run(self) -> jdx_err::Result<()> {
        let mut dashboard = false;
        let output = if self.upgrade_pr {
            let config = Config::get().await?;
            let declared = upgrade_groups::declared(&config).await?;
            let prefix = declared.as_ref().map(|d| d.branch_prefix());
            let has_groups = declared.as_ref().is_some_and(|d| d.has_groups());
            // --task asks for one pull request, and only groups are listed.
            dashboard = self.task.is_none() && declared.as_ref().is_some_and(|d| d.dashboard());
            self.generate_upgrade_pr(prefix, has_groups, dashboard)?
        } else {
            self.generate()?
        };
        if self.write {
            let path = Git::get_root()?
                .join(".github/workflows")
                .join(format!("{}.yml", self.name()));
            file::write(&path, &output)?;
            miseprintln!("Wrote to {}", display_path(&path));
        } else {
            miseprintln!("{output}");
        }
        if self.upgrade_pr {
            self.explain_token(dashboard);
        }
        Ok(())
    }

    /// The secret with a token of the user's own, not the workflow's, which can
    /// be named too.
    fn own_secret(&self) -> Option<&str> {
        let secret = self.token_secret.as_deref();
        secret.filter(|secret| !secret.eq_ignore_ascii_case("GITHUB_TOKEN"))
    }

    /// Says what the workflow's token has to be able to do, while the reader
    /// is setting it up rather than once the first run falls short.
    fn explain_token(&self, dashboard: bool) {
        let (access, url) = match dashboard {
            true => (
                "read and write access to Contents, Issues, Pull requests and Workflows",
                format!("{TOKEN_URL}&issues=write"),
            ),
            false => (
                "read and write access to Contents, Pull requests and Workflows",
                TOKEN_URL.to_string(),
            ),
        };
        if let Some(secret) = self.own_secret() {
            info!("the {secret} secret needs a token with {access} for this repository");
            return;
        }
        warn!(
            "the workflow uses its own GITHUB_TOKEN, so CI does not run on the pull requests it opens, and it cannot update GitHub Actions. The repository also has to allow it: Settings > Actions > General > Allow GitHub Actions to create and approve pull requests"
        );
        info!(
            "for pull requests with CI, use a token of your own:\n  1. Create a fine-grained one with {access}: {url}\n  2. Save it as a repository secret: gh secret set UPGRADE_TOKEN\n  3. Run this again with --token-secret UPGRADE_TOKEN"
        );
    }

    fn generate(&self) -> jdx_err::Result<String> {
        let branch = Git::new(Git::get_root()?).current_branch()?;
        let name = self.name();
        let task = self.task.as_deref().unwrap_or("ci");
        Ok(format!(
            r#"name: {name}

on:
  workflow_dispatch:
  pull_request:
  push:
    tags: ["*"]
    branches: ["{branch}"]

concurrency:
  group: ${{{{ github.workflow }}}}-${{{{ github.ref }}}}
  cancel-in-progress: true

jobs:
  {name}:
    runs-on: ubuntu-latest
    timeout-minutes: 10
    steps:
      - uses: actions/checkout@v7
      - uses: jdx/mise-action@v5
      - run: mise run {task}
"#
        ))
    }

    /// A workflow that runs `mise upgrade --pr` once a week, and for a pull
    /// request whose rebase box someone ticked. Pull requests opened with the
    /// workflow's own `GITHUB_TOKEN` do not start other workflows, so
    /// --token-secret names another. The shared action does the work, so that a
    /// fix to it needs no new workflow. `prefix` is the branch prefix
    /// `[upgrade_prs]` sets, when mise.toml has that table, and `has_groups`
    /// whether the table has groups. `dashboard` says whether the runs keep a
    /// dependency dashboard, which is an issue.
    fn generate_upgrade_pr(
        &self,
        prefix: Option<&str>,
        has_groups: bool,
        dashboard: bool,
    ) -> jdx_err::Result<String> {
        let name = self.name();
        if has_groups && (self.deps || self.task.is_some()) {
            bail!(
                "mise.toml has [upgrade_prs], whose groups say which dependencies they update and set their own verify task; drop --deps and --task"
            );
        }
        // A task checks one pull request with everything. Without one, mise
        // makes groups of its own where the project has none.
        let prefix = match &self.task {
            Some(_) => None,
            None => Some(prefix.unwrap_or(DEFAULT_BRANCH_PREFIX)),
        };
        if prefix.is_none() && !self.daily_group.is_empty() {
            bail!("--daily-group runs groups, and --task asks for one pull request; drop one");
        }
        if prefix.is_none() && self.daily_security {
            bail!("--daily-security runs groups, and --task asks for one pull request; drop one");
        }
        // Another token publishes, so the workflow's own only reads. mise keeps
        // the publishing one from the tools it runs, and the action gives them
        // this one.
        let access = if self.own_secret().is_some() {
            "read"
        } else {
            "write"
        };
        let issues = match dashboard && self.own_secret().is_none() {
            true => "\n      # For the dependency dashboard.\n      issues: write",
            false => "",
        };
        let secret = self.token_secret.as_deref().unwrap_or("GITHUB_TOKEN");
        let mut chars = secret.chars();
        if !chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            bail!(
                "--token-secret {secret:?}: a secret name has only letters, digits and _, and does not start with a digit"
            );
        }
        let mut inputs = vec![];
        if let Some(secret) = self.own_secret() {
            inputs.push(("token", format!("${{{{ secrets.{secret} }}}}")));
        }
        if let Some(task) = &self.task {
            // The action splits its arguments on whitespace.
            if task.contains(char::is_whitespace) || task.contains("${{") {
                bail!(
                    "--task {task:?}: a task name with whitespace cannot go in the workflow; give the task an alias without it"
                );
            }
            let deps = if self.deps { " --deps" } else { "" };
            inputs.push(("args", quote(&format!("--bump{deps} --pr-verify {task}"))));
        }
        // GitHub would evaluate an expression here, which a shared
        // `[upgrade_prs]` file could bring in.
        if let Some(prefix) = prefix
            && (prefix.contains("${{") || !upgrade_groups::valid_branch(&format!("{prefix}group")))
        {
            bail!(
                "upgrade_prs.branch_prefix {prefix:?} does not start a branch name mise can put in a workflow"
            );
        }
        if let Some(prefix) = prefix.filter(|prefix| !prefix.starts_with(DEFAULT_BRANCH)) {
            inputs.push(("branch_prefix", quote(prefix)));
        }
        let ticked = format!("- [x] {REBASE_MARKER}");
        let branch = quote(&escape_filter(&default_branch()));
        let cron = if self.daily_group.is_empty() {
            WEEKLY
        } else {
            // The action takes a comma-separated list, and runs every group on
            // Mondays.
            let mut globs = vec![];
            for list in &self.daily_group {
                let split = crate::cli::upgrade_groups::split_globs(list);
                if split.is_empty() || split.iter().any(|glob| glob.contains(['\n', '\r'])) {
                    bail!("--daily-group {list:?} names no group");
                }
                if let Some(glob) = split.iter().find(|glob| glob.contains(',')) {
                    bail!(
                        "--daily-group {glob:?}: a glob with a comma cannot go in the workflow; name each group instead"
                    );
                }
                globs.extend(split);
            }
            let globs = globs.join(",");
            let input = match self.daily_security {
                // The action would take only these groups on the run for advisories.
                true => {
                    if globs.contains("}}") || globs.contains("${{") {
                        bail!(
                            "--daily-group {globs:?}: a glob with `}}}}` or `${{{{` cannot go in the workflow with --daily-security"
                        );
                    }
                    format!(
                        "${{{{ github.event.schedule != {} && {} || '' }}}}",
                        quote(SECURITY),
                        quote(&globs)
                    )
                }
                false => globs,
            };
            inputs.push(("daily_groups", quote(&input)));
            DAILY
        };
        let security = match self.daily_security {
            true => {
                inputs.push((
                    "args",
                    format!(
                        "${{{{ github.event.schedule == {} && '--pr-security' || '' }}}}",
                        quote(SECURITY)
                    ),
                ));
                format!(
                    "\n    # Only packages with a known vulnerability.\n    - cron: \"{SECURITY}\""
                )
            }
            false => String::new(),
        };
        let with = match inputs.is_empty() {
            true => String::new(),
            false => std::iter::once("\n        with:".to_string())
                .chain(
                    inputs
                        .iter()
                        .map(|(key, value)| format!("\n          {key}: {value}")),
                )
                .collect(),
        };
        Ok(format!(
            r#"name: {name}

on:
  workflow_dispatch:
  schedule:
    - cron: "{cron}"{security}
  # Merging one upgrade pull request can leave others with conflicts, which a
  # push to the default branch redoes.
  push:
    branches: [{branch}]
  # Someone ticked the rebase box mise commented on an upgrade pull request.
  # A comment starts this even while the pull request has merge conflicts.
  issue_comment:
    types: [edited]

permissions: {{}}

concurrency:
  # Runs that update pull requests wait their turn, so no two change the same
  # branch at once. A comment edit that asks for no rebase doesn't join them.
  group: >-
    ${{{{ github.workflow }}}}-${{{{ (github.event_name != 'issue_comment' ||
    github.event.comment.user.id == github.event.issue.user.id &&
    contains(github.event.comment.body, '{ticked}') &&
    !contains(github.event.changes.body.from, '{ticked}')) && 'upgrade' ||
    github.run_id }}}}
  cancel-in-progress: false
  queue: max

jobs:
  {name}:
    # A comment edit runs only when its author's rebase box was ticked. mise
    # checks the box again.
    if: >-
      github.event_name != 'issue_comment' || (
        github.event.issue.pull_request &&
        github.event.comment.user.id == github.event.issue.user.id &&
        github.event.sender.type != 'Bot' &&
        github.event.changes.body &&
        contains(github.event.comment.body, '{ticked}') &&
        !contains(github.event.changes.body.from, '{ticked}'))
    permissions:
      contents: {access}{issues}
      pull-requests: {access}
    runs-on: ubuntu-latest
    timeout-minutes: 30
    steps:
      # Checks out the repository, installs mise and runs `mise upgrade --pr`.
      # Later releases of the action come with v5, without generating this again.
      - uses: jdx/mise-action/upgrade@v5{with}
"#
        ))
    }
}

/// The remote's default branch as the clone recorded it, or else `main`.
fn default_branch() -> String {
    Command::new("git")
        .args(["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .and_then(|name| {
            name.trim()
                .strip_prefix("refs/remotes/origin/")
                .map(str::to_string)
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| {
            warn!(
                "the clone does not record origin's default branch, so the workflow runs on pushes to main. If that is not the default branch, run `git remote set-head origin --auto` and generate it again"
            );
            "main".to_string()
        })
}

/// `branch` as a workflow's branch filter that matches only it.
fn escape_filter(branch: &str) -> String {
    let mut filter = String::new();
    for c in branch.chars() {
        if matches!(c, '*' | '?' | '+' | '[' | ']' | '!') {
            filter.push('\\');
        }
        filter.push(c);
    }
    filter
}

/// `text` as a YAML string in single quotes.
fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}
