use eyre::bail;
use mise_config::upgrade_prs::DEFAULT_BRANCH_PREFIX;
use xx::file;

use crate::config::Config;
use crate::file::display_path;
use crate::git::Git;

use super::super::upgrade_groups;
use super::super::upgrade_pr::{DEFAULT_BRANCH, REBASE_MARKER};

/// The weekly schedule of an upgrade workflow, which runs every group.
const WEEKLY: &str = "0 6 * * 1";
/// The other days', which run the `--daily-group` groups.
const DAILY: &str = "0 6 * * 0,2-6";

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
/// and on manual dispatch. That opens pull requests for the project's tools, each
/// package manager's dependencies, GitHub Actions and Docker images, or for the
/// `[upgrade_prs]` groups when mise.toml has some, and --daily-group runs some
/// groups on the other days too. With --task, for a mise.toml without groups,
/// it keeps one pull request open with the newest versions of the tools
/// instead, and of the dependencies with --deps, which the task must pass
/// before it is opened or updated.
/// It also runs when someone ticks the rebase box mise comments on one of the
/// pull requests, and redoes that pull request from the latest base branch. See
/// https://mise.jdx.dev/dev-tools/mise-lock.html#upgrade-pull-requests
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
}

impl GithubAction {
    fn name(&self) -> &str {
        match &self.name {
            Some(name) => name,
            None if self.upgrade_pr => "mise-upgrade",
            None => "ci",
        }
    }

    pub(super) async fn run(self) -> eyre::Result<()> {
        let output = if self.upgrade_pr {
            let config = Config::get().await?;
            let declared = upgrade_groups::declared(&config);
            let prefix = declared.as_ref().map(|d| d.branch_prefix());
            let has_groups = declared.as_ref().is_some_and(|d| d.has_groups());
            self.generate_upgrade_pr(prefix, has_groups)?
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
            self.explain_token();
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
    fn explain_token(&self) {
        let access = "read and write access to Contents, Pull requests and Workflows";
        if let Some(secret) = self.own_secret() {
            info!("the {secret} secret needs a token with {access} for this repository");
            return;
        }
        warn!(
            "the workflow uses its own GITHUB_TOKEN, so CI does not run on the pull requests it opens, and it cannot update GitHub Actions. The repository also has to allow it: Settings > Actions > General > Allow GitHub Actions to create and approve pull requests"
        );
        info!(
            "for pull requests with CI, use a token of your own:\n  1. Create a fine-grained one with {access}: {TOKEN_URL}\n  2. Save it as a repository secret: gh secret set UPGRADE_TOKEN\n  3. Run this again with --token-secret UPGRADE_TOKEN"
        );
    }

    fn generate(&self) -> eyre::Result<String> {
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
    /// --token-secret names another. The command is a block scalar, so a task
    /// name YAML would read otherwise (`test: unit`) stays text. `prefix` is
    /// the branch prefix `[upgrade_prs]` sets, when mise.toml has that table,
    /// and `has_groups` whether the table has groups.
    fn generate_upgrade_pr(&self, prefix: Option<&str>, has_groups: bool) -> eyre::Result<String> {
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
        let command = match prefix {
            Some(_) => "mise upgrade",
            None if self.deps => "mise upgrade --bump --deps",
            None => "mise upgrade --bump",
        };
        let verify = self
            .task
            .as_ref()
            .map(|task| format!(" --pr-verify {}", shell_escape::unix::escape(task.into())))
            .unwrap_or_default();
        // mise authenticates the push to github.com with its Git credential
        // helper and the token below. A credential the checkout keeps would
        // be used for the push instead, and resolvers could read it.
        let checkout = if self.deps || prefix.is_some() || self.token_secret.is_some() {
            "\n          persist-credentials: false"
        } else {
            ""
        };
        // Another token publishes, so the job's own only reads. mise keeps the
        // publishing one from the tools it runs, and arbitre and gh-actions-lock
        // ask gh for one: without any, GitHub answers 60 requests an hour.
        let own_token = self.own_secret().is_some() && prefix.is_some();
        let access = if own_token { "read" } else { "write" };
        let read_token = if own_token {
            r#"
      # The tools mise runs do not see the token that publishes. The ones that
      # ask GitHub about releases find this read-only one.
      - run: gh auth login --hostname "${GITHUB_SERVER_URL#https://}" --with-token --insecure-storage <<<"$READ_TOKEN"
        env:
          READ_TOKEN: ${{ github.token }}"#
        } else {
            ""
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
        // The pull request's branch decides whether mise opened it: the one
        // branch of a run without groups, or a group's.
        let (branch_check, branch) = match prefix {
            Some(prefix) => ("(.head.ref | startswith(env.BRANCH))", prefix),
            None => (".head.ref == env.BRANCH", DEFAULT_BRANCH),
        };
        let branch = branch.replace('\'', "''");
        let ticked = format!("- [x] {REBASE_MARKER}");
        let (daily_cron, daily_env, daily_args) = if self.daily_group.is_empty() {
            (String::new(), String::new(), String::new())
        } else {
            // One `--group` per glob, which any mise with upgrade groups
            // reads, and no line break inside the workflow's script.
            let mut globs = vec![];
            for list in &self.daily_group {
                let split = crate::cli::upgrade_groups::split_globs(list);
                if split.is_empty() || split.iter().any(|glob| glob.contains(['\n', '\r'])) {
                    bail!("--daily-group {list:?} names no group");
                }
                globs.extend(split);
            }
            let groups = globs
                .into_iter()
                .map(|glob| format!("--group {}", shell_escape::unix::escape(glob.into())))
                .collect::<Vec<_>>()
                .join(" ");
            (
                format!("\n    - cron: \"{DAILY}\""),
                "\n          SCHEDULE: ${{ github.event.schedule }}".to_string(),
                format!(
                    "\n          elif [ \"$SCHEDULE\" = \"{DAILY}\" ]; then\n            set -- {groups}"
                ),
            )
        };
        Ok(format!(
            r#"name: {name}

on:
  workflow_dispatch:
  schedule:
    - cron: "{WEEKLY}"{daily_cron}
  # Someone ticked the rebase box mise commented on an upgrade pull request.
  # A comment starts this even while the pull request has merge conflicts.
  issue_comment:
    types: [edited]

permissions: {{}}

concurrency:
  # A comment edit that asks for no rebase gets a group of its own, so it
  # cannot replace a rebase that is waiting.
  group: >-
    ${{{{ github.workflow }}}}-${{{{ github.event_name != 'issue_comment' && 'schedule' ||
    github.event.comment.user.id == github.event.issue.user.id &&
    contains(github.event.comment.body, '{ticked}') &&
    !contains(github.event.changes.body.from, '{ticked}') && github.event.issue.number ||
    github.run_id }}}}
  cancel-in-progress: false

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
      contents: {access}
      pull-requests: {access}
    runs-on: ubuntu-latest
    timeout-minutes: 30
    steps:
      # A rebase starts from the base branch of an upgrade pull request from
      # this repository, which the comment event does not name. Whoever opens a
      # pull request picks its base, whose mise.toml runs here with the
      # publishing token, so only the default branch is accepted.
      - id: rebase
        if: github.event_name == 'issue_comment'
        run: |
          set -o pipefail
          base=$(curl -fsSL -H "Authorization: Bearer $TOKEN" "$GITHUB_API_URL/repos/$GITHUB_REPOSITORY/pulls/$NUMBER" |
            jq -er 'select(.head.repo.full_name == env.GITHUB_REPOSITORY and {branch_check} and
              .base.ref == .base.repo.default_branch) | .base.ref') || {{
            echo "::error::#$NUMBER is not an upgrade pull request from this repository to its default branch, so it was not rebased"
            exit 1
          }}
          echo "base=$base" >>"$GITHUB_OUTPUT"
        env:
          TOKEN: ${{{{ github.token }}}}
          NUMBER: ${{{{ github.event.issue.number }}}}
          BRANCH: '{branch}'
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
        with:
          ref: ${{{{ steps.rebase.outputs.base }}}}{checkout}
      - uses: jdx/mise-action@138657d3802327733c2c415677eb495ff96a46ca # v5.6.0{read_token}
      - run: |
          if [ -n "$REBASE" ]; then
            set -- --pr-rebase "$REBASE"{daily_args}
          fi
          exec {command} --pr{verify} "$@"
        env:
          MISE_EXPERIMENTAL: 1
          GITHUB_TOKEN: ${{{{ secrets.{secret} }}}}
          REBASE: ${{{{ github.event.issue.number }}}}{daily_env}
"#
        ))
    }
}
