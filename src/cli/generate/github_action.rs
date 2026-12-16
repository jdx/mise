use xx::file;

use crate::file::display_path;
use crate::git::Git;

/// Generate a GitHub Actions workflow that runs a mise task
///
/// The workflow runs the task named by --task on pull requests, tags, manual
/// dispatch, and pushes to the current branch. It prints YAML unless you pass
/// --write, which saves `.github/workflows/<NAME>.yml` in the repository root and
/// replaces an existing file. Define the task and review the triggers before
/// committing the workflow.
///
/// With --upgrade-pr, the workflow instead runs `mise upgrade --bump --pr` every
/// Monday and on manual dispatch, which keeps one pull request open with the
/// newest versions of the project's tools; --task then names a task that must
/// pass before the pull request is opened or updated. See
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
        help = "Save a weekly workflow that opens a tool upgrade pull request as .github/workflows/mise-upgrade.yml"
    )
)]
pub(super) struct GithubAction {
    /// The task to run when the workflow is triggered [default: ci]
    ///
    /// With --upgrade-pr, the task that verifies the upgrade, and no task by default.
    #[usage(long, short)]
    task: Option<String>,
    /// Write the workflow to `.github/workflows/<NAME>.yml` instead of printing it
    #[usage(long, short)]
    write: bool,
    /// Name of the workflow and its file [default: ci, or mise-upgrade with --upgrade-pr]
    #[usage(long)]
    name: Option<String>,
    /// Generate a scheduled workflow that opens a pull request upgrading the project's tools
    #[usage(long)]
    upgrade_pr: bool,
    /// Include Cargo, npm and uv lockfile updates in the upgrade pull request
    ///
    /// The npm provider updates the first existing lockfile. It checks
    /// aube-lock.yaml, pnpm-lock.yaml, bun.lock, yarn.lock,
    /// npm-shrinkwrap.json and package-lock.json, in that order.
    #[usage(long, requires = "upgrade_pr")]
    deps: bool,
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
            self.generate_upgrade_pr()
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
        Ok(())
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

    /// A workflow that runs `mise upgrade --bump --pr` once a week. Pull
    /// requests opened with the workflow's own `GITHUB_TOKEN` do not start other
    /// workflows, which the docs explain how to change. The command is a block
    /// scalar, so a task name YAML would read otherwise (`test: unit`) stays text.
    fn generate_upgrade_pr(&self) -> String {
        let name = self.name();
        // mise authenticates the push to github.com with its Git credential
        // helper. Avoid leaving a write credential in the checkout for resolvers.
        // Replace the step shell so only mise holds the token while resolvers
        // run. mise shields its own process environment on Linux.
        let (checkout, command) = if self.deps {
            (
                "\n        with:\n          persist-credentials: false",
                "exec mise upgrade --bump --deps",
            )
        } else {
            ("", "mise upgrade --bump")
        };
        let verify = self
            .task
            .as_ref()
            .map(|task| format!(" --pr-verify {}", shell_escape::unix::escape(task.into())))
            .unwrap_or_default();
        format!(
            r#"name: {name}

on:
  workflow_dispatch:
  schedule:
    - cron: "0 6 * * 1"

permissions: {{}}

concurrency:
  group: ${{{{ github.workflow }}}}
  cancel-in-progress: false

jobs:
  {name}:
    permissions:
      contents: write
      pull-requests: write
    runs-on: ubuntu-latest
    timeout-minutes: 30
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1{checkout}
      - uses: jdx/mise-action@138657d3802327733c2c415677eb495ff96a46ca # v5.6.0
      - run: |
          {command} --pr{verify}
        env:
          MISE_EXPERIMENTAL: 1
          GITHUB_TOKEN: ${{{{ secrets.GITHUB_TOKEN }}}}
"#
        )
    }
}
