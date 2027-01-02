---
description: "Keep tools, lockfiles and project dependencies current with pull requests that mise opens itself, in place of Renovate or Dependabot."
---

# Automated update pull requests <Badge type="warning" text="experimental" />

Let mise open pull requests on GitHub, Forgejo and Gitea, or merge requests on
GitLab, for the same tools and dependencies you update locally. Keep the policy in `mise.toml`,
check the planned branches on your machine and let CI run the updates on a
schedule.

- **Trying it for the first time?** [Preview the built-in groups](#quick-start)
  and see [an example pull request](#example-pull-request).
- **Replacing Renovate or Dependabot?** [Try one group first](/dev-tools/update-migration.html).
  Keep your existing coverage while you compare the results.
- **Already running updates?** [Adjust groups and release age](/dev-tools/update-groups.html)
  or [automate review and fixes](/dev-tools/update-automation.html).

On GitHub.com you can generate the workflow below. For GitHub Enterprise Server,
[run the command in your own workflow](#local-runs-github-enterprise-server-and-read-only-tokens).
On GitLab.com or a self-managed GitLab server, [add a CI job](#gitlab), and on
Codeberg or another Forgejo or Gitea server, [a workflow](#forgejo). This page says
"pull request" for merge requests too.

::: warning Experimental
Update pull requests are experimental. Enable them with `experimental = true`
under `[settings]`, or with `MISE_EXPERIMENTAL=1`. The configuration and the
generated workflow can change between releases.
:::

## Quick start

Check `mise --version` first. Previewing the built-in groups without
`[upgrade_prs]` requires mise 2026.12.18 or later. If an older release
asks for that table, [update mise](/installing-mise.html#updating) or
[try an explicit group](/dev-tools/update-migration.html#pilot).

Use a [dedicated checkout](#security) of a project you trust. From the
repository root, preview the groups before giving a workflow permission
to publish. In a POSIX shell, turn on the experimental feature for this
command only.

```sh
MISE_EXPERIMENTAL=1 mise upgrade --pr --dry-run
```

Look for a branch and the tools or packages assigned to each group.
Add `--json` to compare the plan in a script. A preview shows what mise
will check. A group with no eligible changes won't open a PR.

### Decide what to update

With the built-in groups, updates **can change your version requests**
and cross major versions. To keep a request such as `node = "24"`,
[start with a restricted group](/dev-tools/update-migration.html#pilot).
Otherwise, mise considers the following groups when their inputs exist.

| Pull request                  | What it updates                                                                                                                                         |
| ----------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `mise/upgrade-tools`          | Every tool in `mise.toml`, to its newest version, and the project's [`[skills]`](/agents.html), even with no tools                                      |
| `mise/upgrade-<manager>`      | Dependencies of `cargo`, `npm`, `bundler`, `poetry` and `uv`, including new major versions, when a manifest and lockfile exist in the project directory |
| `mise/upgrade-go`             | Dependencies in `go.mod` and `go.sum`, including [new major versions](/dev-tools/deps.html#go-major-versions)                                           |
| `mise/upgrade-composer`       | [PHP packages](/dev-tools/deps.html#composer) in `composer.lock` and `composer.json`, including new major versions                                      |
| `mise/upgrade-nuget`          | [NuGet packages](/dev-tools/deps.html#nuget) in project files and the files they share, including new major versions                                    |
| `mise/upgrade-maven`          | [Maven packages](/dev-tools/deps.html#maven), including new major versions                                                                              |
| `mise/upgrade-gradle`         | [Gradle packages](/dev-tools/deps.html#gradle) and the Gradle wrapper, including new major versions                                                     |
| `mise/upgrade-<name>`         | Each [`[deps.<name>.upgrade]`](/dev-tools/deps.html#upgrade) provider of the project                                                                    |
| `mise/upgrade-github-actions` | Actions in workflows, when you publish with [a token of your own](#tokens-and-permissions)                                                              |
| `mise/upgrade-docker`         | Images in Dockerfiles, Compose files and workflows, by digest or version tag                                                                            |
| `mise/upgrade-helm`           | [Charts a Helm chart depends on](/dev-tools/deps.html#helm), in `Chart.yaml` and `Chart.lock`                                                           |
| `mise/upgrade-git-submodule`  | [Submodules](/dev-tools/deps.html#git-submodules), to a newer tag or the newest commit of their branch                                                  |
| `mise/upgrade-nix`            | The inputs in [`flake.lock`](/dev-tools/deps.html#nix-flakes), on Linux and macOS                                                                       |
| `mise/upgrade-terraform`      | [Terraform and OpenTofu](/dev-tools/deps.html#terraform) providers and modules, including new major versions                                            |

Pinned [requirements files](/dev-tools/deps.html#requirements) are updated only by a
group that names `pip`.

With these built-in groups:

- A provider of your own that lists a lock file, such as `Cargo.lock` or `Chart.lock`, in its
  `files` updates it instead of the built-in group. `mise/upgrade-github-actions`
  is still there, because it updates workflows as well as `actions.lock`.
- Each breaking package update, such as a new major version, gets a pull
  request of its own so the remaining updates can merge without it.
- Releases must be at least 7 days old, or as old as your
  [`minimum_release_age`](/configuration/settings.html#minimum_release_age)
  setting says. Custom providers with a `run` command run without
  mise's release-age filter, since the command chooses its own versions, and so do Nix flake inputs, which
  follow the branch `flake.nix` names. Cargo before 1.97 cannot hold back
  releases either: it takes the newest release with a warning unless you set
  `minimum_release_age` explicitly, which it then reports as an error.
- Planning the `bundler` group runs the project's `Gemfile`, which is Ruby code,
  also in a preview.
- Tools that only tasks declare are left alone; [add a group with
  `include_task_tools`](/dev-tools/update-groups.html#task-tools) for them.
- Images in Kubernetes manifests are left alone; [add a `kubernetes`
  group](/dev-tools/deps.html#kubernetes) for them.
- An action or Docker image that names a tag moves to the new tag, and one that
  names a commit or digest moves to the new commit or digest. Nothing gets
  pinned that was not already pinned.

### Schedule the first run on GitHub.com {#schedule-the-first-run-on-github-com}

Decide which identity publishes the PRs. The built-in `GITHUB_TOKEN`
cannot update workflow files or trigger the usual PR checks. To have CI
test the updates, [configure a GitHub App](#github-app) or store a
[fine-grained token](#fine-grained-personal-access-token) in a repository
secret. If you named the secret `UPGRADE_TOKEN`, run this command.

```sh
MISE_EXPERIMENTAL=1 mise generate github-action --upgrade-pr --token-secret UPGRADE_TOKEN --write
```

This writes `.github/workflows/mise-upgrade.yml`. Review it and the
[permissions](#tokens-and-permissions) before committing. If you only need
the workflow's own token, omit `--token-secret UPGRADE_TOKEN` and allow
GitHub Actions to create pull requests in the repository settings.

Once the workflow is on the default branch, run it manually from Actions.
It also runs every Monday, or every day once `[upgrade_prs]` has a
[`schedule`](/dev-tools/update-automation.html#schedule). Compare the branch names and changed files
with the preview. Check that the expected CI jobs actually started and
[review the lockfile diff](/dev-tools/review-lock.html) before merging.

### Example pull request

A tools update on `mise/upgrade-tools` opens a pull request titled
`chore(deps): upgrade 2 tools (node, ruff)` with a description like:

```md
| Tool | From | To | Release notes |
| --- | --- | --- | --- |
| node | 24.10.0 | 24.11.0 | [24.11.0](https://github.com/nodejs/node/releases/tag/v24.11.0) |
| ruff | 0.14.0 | 0.14.2 | [0.14.2](https://github.com/astral-sh/ruff/releases/tag/0.14.2) |

### Files

- `mise.lock`

Opened by `mise upgrade --pr`. A later run replaces this branch and description.
```

When an upgrade resolves a known vulnerability or changes a package lockfile,
mise adds sections for fixed advisories and moved package versions, and
comments a [rebase checkbox](/dev-tools/update-automation.html#rebase-a-pull-request) on the pull request.

### Generated workflow

Here is the default workflow without a publishing secret. The
[quick start](#quick-start) adds a token to let CI run on the PRs.

```yaml [.github/workflows/mise-upgrade.yml]
name: mise-upgrade

on:
  workflow_dispatch:
  schedule:
    - cron: "0 6 * * 1"
  # Merging one upgrade pull request can leave others with conflicts, which a
  # push to the default branch redoes.
  push:
    branches: ['main']
  # Someone ticked the rebase box mise commented on an upgrade pull request.
  # A comment starts this even while the pull request has merge conflicts.
  issue_comment:
    types: [edited]

permissions: {}

concurrency:
  # Runs that update pull requests wait their turn, so no two change the same
  # branch at once. A comment edit that asks for no rebase doesn't join them.
  group: >-
    ${{ github.workflow }}-${{ (github.event_name != 'issue_comment' ||
    github.event.comment.user.id == github.event.issue.user.id &&
    contains(github.event.comment.body, '- [x] <!-- mise rebase -->') &&
    !contains(github.event.changes.body.from, '- [x] <!-- mise rebase -->')) && 'upgrade' ||
    github.run_id }}
  cancel-in-progress: false
  queue: max

jobs:
  mise-upgrade:
    # A comment edit runs only when its author's rebase box was ticked. mise
    # checks the box again.
    if: >-
      github.event_name != 'issue_comment' || (
        github.event.issue.pull_request &&
        github.event.comment.user.id == github.event.issue.user.id &&
        github.event.sender.type != 'Bot' &&
        github.event.changes.body &&
        contains(github.event.comment.body, '- [x] <!-- mise rebase -->') &&
        !contains(github.event.changes.body.from, '- [x] <!-- mise rebase -->'))
    permissions:
      contents: write
      pull-requests: write
    runs-on: ubuntu-latest
    timeout-minutes: 30
    steps:
      # Checks out the repository, installs mise and runs `mise upgrade --pr`.
      # Later releases of the action come with v5, without generating this again.
      - uses: jdx/mise-action/upgrade@v5
```

[`jdx/mise-action/upgrade`](https://github.com/jdx/mise-action#readme) does the
work, so fixes to it reach the workflow without generating it again. The action
does not run on GitHub Enterprise Server: there, run `mise upgrade --pr` in a
workflow of your own.

To update some groups more often than others, or to take security fixes every day,
[set a `schedule`](/dev-tools/update-automation.html#schedule) in `[upgrade_prs]` and
generate the workflow again: it then runs every day. Pass `--name` to pick a
different workflow filename.

### Rust compatibility

Before publishing a Cargo update, mise runs `cargo metadata --locked` for
the host platform with default features. It checks newly locked dependencies,
including transitive ones, against the root package's `rust-version` or the
workspace default for a virtual workspace. Without a declaration it uses the
Cargo release on the runner as an estimate of the Rust version.

For example, if your project supports Rust 1.94 and a new dependency declares
Rust 1.97, mise reports the dependency and skips that pull request. Constrain
the dependency or raise the project's Rust requirement and update CI.
Declare `rust-version` if the runner uses a newer compiler than your users.
This check cannot detect undeclared requirements or cover other targets
and feature combinations.

### If the first run surprises you

- **No PR appeared.** Compare the unfiltered JSON preview with the workflow
  log. An absent group points to [group configuration](/dev-tools/update-groups.html).
  A planned group can have no eligible changes, only a `Cargo.lock` change that
  moves no versions, a security fix that a requirement or the release age holds back, or a
  [previously closed PR](#closed-pull-requests) for the same versions.
- **The PR opened without checks.** Look at [which token published it](#tokens-and-permissions).
  Check the next update for the expected CI jobs before enabling automatic merging.
- **The PR changed a version range.** Check `bump` and `pin` in the
  [group settings](/dev-tools/update-groups.html#group-keys). The built-in
  groups can move past the current range. Preview a restricted group
  before the next scheduled run.

## Why mise

The same tool that resolves dependencies locally can update the lockfile's
download URLs, checksums and provenance across platforms. Keep the update
policy next to the tools in `mise.toml`. The workflow runs with credentials
you supply in your own repository.

## GitLab {#gitlab}

`mise upgrade --pr` and `mise deps upgrade --pr` open merge requests when the
`origin` remote is on GitLab. Groups, breaking updates, release notes, the
dashboard and the checks that protect your commits work as they do on GitHub.
[What differs](#forge-differences) is listed below.

### Token {#gitlab-token}

Create a [project access token](https://docs.gitlab.com/user/project/settings/project_access_tokens/),
or a personal access token of an account that only does this. GitLab.com offers
project access tokens on paid plans; self-managed servers have them on every
plan.

- **Scope:** `api`. It covers the merge requests, their comments, the dashboard
  issue and the push over HTTPS. No narrower scope can open a merge request.
- **Role:** Developer. For [auto-merge](/dev-tools/update-automation.html#auto-merge),
  a role that may merge into the default branch, which is Maintainer unless
  you changed the branch's protection.

Store it as a [masked and protected CI/CD variable](https://docs.gitlab.com/ci/variables/#add-a-cicd-variable-to-a-project)
named `MISE_GITLAB_TOKEN`. A protected variable reaches only protected branches,
so [protect the default branch](https://docs.gitlab.com/user/project/repository/branches/protected/)
if it is not. The job's own `CI_JOB_TOKEN` cannot open merge
requests.

### Scheduled pipeline {#gitlab-ci}

Add this job, and give it a stage if your pipeline needs one:

```yaml [.gitlab-ci.yml]
mise-upgrade:
  image: ghcr.io/jdx/mise:2026.12.22-debian
  # Runs that update merge requests wait for each other.
  resource_group: mise-upgrade
  interruptible: false
  timeout: 30 minutes
  rules:
    - if: $CI_COMMIT_BRANCH != $CI_DEFAULT_BRANCH
      when: never
    # Run pipeline, with the number of a merge request whose box is ticked.
    - if: $CI_PIPELINE_SOURCE == "web" && $MISE_REBASE
      variables:
        MISE_UPGRADE_ARGS: --pr-rebase $MISE_REBASE
    - if: $CI_PIPELINE_SOURCE == "schedule" || $CI_PIPELINE_SOURCE == "web"
      variables:
        MISE_UPGRADE_ARGS: --pr-base $CI_DEFAULT_BRANCH
    # Merging one merge request can leave others with conflicts.
    - if: $CI_PIPELINE_SOURCE == "push"
      variables:
        MISE_UPGRADE_ARGS: --pr-conflicts --pr-base $CI_DEFAULT_BRANCH
  variables:
    MISE_EXPERIMENTAL: "1"
  script:
    # The runner's checkout signs in as the job, which cannot push.
    - git remote set-url origin "$CI_PROJECT_URL.git"
    - mise upgrade --pr $MISE_UPGRADE_ARGS
```

Then:

1. Set the image to the mise release you want, 2026.12.22 or later. Add the OS
   packages your package managers need, or use an image of your own.
2. Keep your other jobs out of these pipelines, with `rules` that leave out
   `$CI_PIPELINE_SOURCE == "schedule"`, unless you want them to run.
3. Under **Build > Pipeline schedules**, add a schedule for the default branch,
   for example `0 6 * * 1` for every Monday, or `0 6 * * *` for every day if
   `[upgrade_prs]` has a [`schedule`](/dev-tools/update-automation.html#schedule).
4. To get [release notes](#release-notes), also set a masked variable
   `GITHUB_TOKEN` to a GitHub token without any permissions. They come from
   GitHub, which answers only requests with a token.

A CI checkout has no git identity, so mise commits as the token's user. Set
`GIT_AUTHOR_NAME`, `GIT_AUTHOR_EMAIL`, `GIT_COMMITTER_NAME` and
`GIT_COMMITTER_EMAIL` to use another.

### Rebase box {#gitlab-rebase-box}

mise comments the [rebase box](/dev-tools/update-automation.html#rebase-a-pull-request)
on merge requests too. GitLab starts no pipeline when a comment changes, so
tick the box and then go to **Build > Pipelines > New pipeline**, add the variable
`MISE_REBASE` with the merge request's number, and run it on the default branch.
On GitLab only the comment's author and people with the Maintainer role can tick
it.

To start the pipeline when the box is ticked, let a webhook do it:

1. Under **Settings > CI/CD > Pipeline trigger tokens**, add a token.
2. Under **Settings > Webhooks**, add a webhook for **Comments** with the URL
   `https://gitlab.com/api/v4/projects/<project ID>/ref/<default branch>/trigger/pipeline?token=<token>`,
   with your own server in place of `gitlab.com`.
3. Add a second job:

   ```yaml [.gitlab-ci.yml]
   mise-rebase:
     extends: mise-upgrade
     rules:
       - if: $CI_PIPELINE_SOURCE == "trigger" && $TRIGGER_PAYLOAD
     script:
       # Every comment in the project starts this, so look for a ticked box.
       - |
         number=$(mise exec jq -- jq -r '
           select(.object_attributes.noteable_type == "MergeRequest")
           | select(.object_attributes.note | test("- \\[[xX]\\] <!-- mise rebase -->"))
           | .merge_request.iid' "$TRIGGER_PAYLOAD")
         [ -n "$number" ] || exit 0
         git remote set-url origin "$CI_PROJECT_URL.git"
         mise upgrade --pr --pr-rebase "$number"
   ```

4. Keep your other jobs out of these pipelines too, with `rules` that leave out
   `$CI_PIPELINE_SOURCE == "trigger"`. Anyone who can comment starts one.

The payload decides only which merge request mise looks at. mise reads the
merge request again and does nothing unless it opened that merge request and the
box is ticked in its author's own comment.

### Which token goes where {#gitlab-hosts}

mise sends a GitLab token only to the server the token is for, and never follows
a redirect with it:

- `MISE_GITLAB_TOKEN`, `GITLAB_TOKEN` and `MISE_GITLAB_ENTERPRISE_TOKEN` name no
  server. They go to the one `GITLAB_HOST` names, for example
  `GITLAB_HOST=https://gitlab.example.com`. Without it, they go to the server that
  runs the GitLab CI job, and outside of GitLab CI to gitlab.com
  (`MISE_GITLAB_ENTERPRISE_TOKEN` never goes to gitlab.com).
- Tokens from [`gitlab_tokens.toml`](/dev-tools/github-tokens.html),
  the glab CLI, a [credential command](/dev-tools/github-tokens.html#credential-command)
  or git's credential helpers belong to a host already. For a server with a port of
  its own, use the name with the port, such as `"gitlab.example.com:8443"`, because
  another port can be another service. A credential command gets the same name, and
  one that ignores it answers for every server.
- A server with plain `http` gets none of them, unless it is on the same computer or
  `GITLAB_HOST` names it with `http://`. A CI job on such a server needs that too.

mise takes a self-managed server for GitLab when `GITLAB_HOST` names it, when it
runs the CI job, or when `gitlab_tokens.toml` or glab has a token for it. For any
other server set [`upgrade.pr_forge`](/configuration/settings.html#upgrade.pr_forge):

```toml [mise.toml]
[settings.upgrade]
pr_forge = "gitlab"
```

Git pushes with its own credentials for an HTTPS remote if it has any, and
otherwise with mise's token. With an SSH remote it uses your key, and the API is
read at `https://<host>` unless `GITLAB_HOST` or the CI job says otherwise. A
GitLab server under a path, such as `https://example.com/gitlab`, is not
supported.

GitLab runs lines that begin with a slash, such as `/merge`, as commands. mise
escapes that slash in everything it writes, since some of the text comes from
other projects.

## Forgejo and Gitea {#forgejo}

`mise upgrade --pr` and `mise deps upgrade --pr` open pull requests when the
`origin` remote is on codeberg.org or on another Forgejo or Gitea server.
[What differs](#forge-differences) from GitHub is listed below.

### Token {#forgejo-token}

Create an access token under **Settings > Applications**, best of an account that
only does this and is a collaborator of the repository with write access. Give it
these scopes:

- `write:repository` for the push over HTTPS, the pull requests and auto-merge
- `write:issue` for comments, the dashboard and the label of security fixes
- `read:user`, so that mise knows which comments are its own

Store it as an Actions secret named `MISE_FORGEJO_TOKEN`. The token a job has by
itself is not meant for this: what is opened with it may not start your
checks.

### Scheduled workflow {#forgejo-workflow}

`mise generate github-action` writes a workflow for GitHub only, so add this one.
On Gitea, put it in `.gitea/workflows/`. Its `concurrency` block needs Forgejo 14
or Gitea 1.26. On an older server two runs can overlap: neither overwrites the
other's branch, but one of them can fail. Gitea, like GitHub, can drop a waiting
run for a newer one. If a ticked rebase box does nothing, untick it and tick it
again.

```yaml [.forgejo/workflows/mise-upgrade.yml]
name: mise upgrade
on:
  schedule:
    - cron: "0 6 * * 1"
  workflow_dispatch:
  # Merging one pull request can leave others with conflicts.
  push:
    branches: [main]
  # A ticked rebase box.
  issue_comment:
    types: [edited]

# Runs wait for each other.
concurrency:
  group: mise-upgrade
  cancel-in-progress: false

jobs:
  upgrade:
    if: >-
      github.event_name != 'issue_comment' ||
      github.event.comment.user.id == github.event.issue.user.id &&
      contains(github.event.comment.body, '- [x] <!-- mise rebase -->')
    # A label of your runner, whose image needs git, curl and Node.js.
    runs-on: docker
    timeout-minutes: 30
    steps:
      - uses: https://data.forgejo.org/actions/checkout@v6
        with:
          ref: main
          persist-credentials: false
      - run: curl -fsSL https://mise.run | MISE_VERSION=v2026.12.22 sh
      - env:
          MISE_EXPERIMENTAL: "1"
          MISE_FORGEJO_TOKEN: ${{ secrets.MISE_FORGEJO_TOKEN }}
          # A GitHub token without any permissions, for release notes.
          MISE_GITHUB_TOKEN: ${{ secrets.MISE_GITHUB_TOKEN }}
          EVENT: ${{ github.event_name }}
          NUMBER: ${{ github.event.issue.number }}
        run: |
          # Runners put the job's token here, which GitHub must not get.
          unset GITHUB_TOKEN
          case "$EVENT" in
            issue_comment) set -- --pr-rebase "$NUMBER" ;;
            push) set -- --pr-conflicts --pr-base main ;;
            *) set -- --pr-base main ;;
          esac
          ~/.local/bin/mise upgrade --pr "$@"
```

Replace `main` if your default branch has another name, and set `MISE_VERSION` to
the release you want, 2026.12.22 or later.

The workflow looks at the comment only to decide whether to run. mise reads the
pull request again and does nothing unless it opened that pull request and the
box is ticked in its author's own comment.

A CI checkout has no git identity, so mise commits as the token's user. Set
`GIT_AUTHOR_NAME`, `GIT_AUTHOR_EMAIL`, `GIT_COMMITTER_NAME` and
`GIT_COMMITTER_EMAIL` to use another.

### Which token goes where {#forgejo-hosts}

mise sends a Forgejo or Gitea token only to the server the token is for, and never
follows a redirect with it:

- `MISE_FORGEJO_TOKEN`, `FORGEJO_TOKEN` and `MISE_FORGEJO_ENTERPRISE_TOKEN` name no
  server. They go to the one `FORGEJO_SERVER_URL` names, for example
  `FORGEJO_SERVER_URL=https://git.example.com`. Without it, they go to the server
  that runs the Actions job, and outside of one to codeberg.org
  (`MISE_FORGEJO_ENTERPRISE_TOKEN` never goes to codeberg.org).
- Tokens from [`forgejo_tokens.toml`](/dev-tools/github-tokens.html), the fj CLI, a
  [credential command](/dev-tools/github-tokens.html#credential-command) or git's
  credential helpers belong to a host already. For a server with a port of its own,
  use the name with the port, such as `"git.example.com:3000"`,
  [as with GitLab](#gitlab-hosts).
- A server with plain `http` gets none of them, unless it is on the same computer or
  `FORGEJO_SERVER_URL` names it with `http://`. In an Actions job, the server that runs
  the job counts as named, since runners set that variable themselves.
- In an Actions job, `GITHUB_TOKEN` holds the job's own token for the Forgejo or
  Gitea server. mise stops rather than send that to github.com for release notes.

mise takes a server for Forgejo or Gitea when `FORGEJO_SERVER_URL` names it, when
it runs the Actions job, or when `forgejo_tokens.toml` or fj has a token for it.
For any other server set [`upgrade.pr_forge`](/configuration/settings.html#upgrade.pr_forge)
to `forgejo`, which is for Gitea too.

SSH remotes and credentials git already has work [as with GitLab](#gitlab-hosts),
with `FORGEJO_SERVER_URL` in place of `GITLAB_HOST`. A server under a path, such as
`https://example.com/git`, is not supported.

## Differences between services {#forge-differences}

| Feature                               | GitHub                                                    | GitLab                                                                                    | Forgejo and Gitea                                                                                            |
| ------------------------------------- | --------------------------------------------------------- | ----------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------ |
| Open, update and close                | Yes                                                       | Yes, as merge requests                                                                    | Yes                                                                                                          |
| Groups and split-off breaking updates | Yes                                                       | Yes                                                                                       | Yes                                                                                                          |
| Commits                               | Pushed with git, unsigned, with mise's trailers           | The same                                                                                  | The same                                                                                                     |
| Protecting commits mise did not make  | Yes                                                       | Yes, by the same trailers and tree                                                        | Yes, by the same trailers and tree                                                                           |
| Closed pull requests stay closed      | Yes                                                       | Yes                                                                                       | Yes                                                                                                          |
| `automerge`                           | When required checks pass, or at once if there are none   | When the pipeline succeeds. Refused with a warning unless the project requires a pipeline | When the required checks pass. Refused with a warning unless the base branch is protected with status checks |
| Merge method                          | Squash, else merge commit, else rebase                    | What the project's merge request settings say                                             | Squash, else merge commit, else rebase                                                                       |
| Redoing conflicts (`--pr-conflicts`)  | Yes                                                       | Yes                                                                                       | Yes                                                                                                          |
| Rebase box                            | Starts the generated workflow                             | Needs a [pipeline you start or a webhook](#gitlab-rebase-box)                             | Starts the [workflow above](#forgejo-workflow)                                                               |
| Whose rebase box or dashboard counts  | The pull request's author; owners, members, collaborators | The merge request's author; members with the Developer role or higher                     | The pull request's author; the repository's owner and collaborators                                          |
| Release notes comment                 | From GitHub releases                                      | From GitHub releases, with a GitHub token                                                 | From GitHub releases, with a GitHub token                                                                    |
| Dependency dashboard                  | An issue                                                  | An issue                                                                                  | An issue                                                                                                     |
| Label for security fixes              | `security`                                                | `security`                                                                                | `security`                                                                                                   |
| Other labels, reviewers, assignees    | No                                                        | No                                                                                        | No                                                                                                           |
| Generated CI configuration            | `mise generate github-action --upgrade-pr`                | Copy the [job above](#gitlab-ci)                                                          | Copy the [workflow above](#forgejo-workflow)                                                                 |

## Split updates into groups {#split-updates-into-groups}

If you want to review updates on different schedules or isolate a provider, [define groups and release
age rules](/dev-tools/update-groups.html). Custom groups replace the built-in
groups. Preview the plan again after changing them. If many repositories use the
same groups, [share them in one file](/dev-tools/update-groups.html#extends).

Once you've reviewed an update, [configure automation](/dev-tools/update-automation.html)
to set commit messages, handle follow-up fixes or merge eligible updates.

## Tokens and permissions {#tokens-and-permissions}

GitHub does not start workflows for pushes or pull requests created with the
workflow's built-in `GITHUB_TOKEN`, and `GITHUB_TOKEN` cannot push changes to
`.github/workflows/`. To have CI run on update pull requests (or to update
GitHub Actions workflows), publish with a fine-grained personal access token or
a GitHub App. With the workflow's own token, the built-in groups leave GitHub
Actions out, and images in workflows too, with a warning, and a custom group
that updates them fails.

Grant the publishing token (the token passed to mise as `GITHUB_TOKEN`) these
permissions:

- `contents: write` to push update branches
- `pull-requests: write` to open, update, comment on, and close pull requests
- `issues: write` if you turn on the
  [dependency dashboard](/dev-tools/update-automation.html#dependency-dashboard)
- `workflows: write` if any group updates files under `.github/workflows/`
- `packages: read` if a Docker group checks release ages for `ghcr.io` images
  (mise reads package creation dates with the token it runs with; adding
  `packages: read` to the workflow job's `permissions` only applies when mise
  uses the workflow's own `GITHUB_TOKEN`)

### Fine-grained personal access token

1. Create a [fine-grained token](https://github.com/settings/personal-access-tokens/new?name=mise-upgrade&contents=write&pull_requests=write&workflows=write)
   for the repository, with read and write access to Contents, Pull requests,
   and Workflows.
2. Store it as a repository secret: `gh secret set UPGRADE_TOKEN`.
3. Generate the workflow with the secret's name:

   ```sh
   mise generate github-action --upgrade-pr --token-secret UPGRADE_TOKEN --write
   ```

The workflow then publishes with that secret, and its own token can only read.

### GitHub App

A GitHub App installation token expires after an hour, so it cannot be stored
as a static secret. The action creates one on each run. In the generated
workflow, change the job's `permissions` to `read` and give the action the app:

```yaml
- uses: jdx/mise-action/upgrade@v5
  with:
    app_client_id: ${{ vars.UPGRADE_APP_CLIENT_ID }}
    app_private_key: ${{ secrets.UPGRADE_APP_PRIVATE_KEY }}
    # Only if a group updates .github/workflows/. The app needs the permission.
    update_workflows: true
```

Keep any other inputs the generator wrote, such as `groups`.

### Local runs, GitHub Enterprise Server, and read-only tokens

When you run `mise upgrade --pr` locally, GitHub API calls use the token mise
finds the [usual way](/dev-tools/github-tokens.html), such as `GITHUB_TOKEN`.
Git pushes with its own credentials and falls back to that token on
`github.com`. The `origin` remote names the repository, and every push URL on
`origin` must point to that same repository. A GitHub Enterprise Server needs git
credentials of its own.

#### Name your GitHub Enterprise Server {#github-enterprise-server}

mise knows a GitHub Enterprise Server when it runs the GitHub Actions job, when
[`github.enterprise_hosts`](/dev-tools/github-tokens.html#enterprise-hosts) or
`github.oauth_api_url` names it, or when `github_tokens.toml` or the gh CLI has a
token for it. For any other, set
[`upgrade.pr_forge`](/configuration/settings.html#upgrade.pr_forge):

```toml [mise.toml]
[settings.upgrade]
pr_forge = "github"
```

mise versions before this setting refuse a config file that has it. While some of
your machines have one, set `MISE_UPGRADE_PR_FORGE=github` where you run
`mise upgrade --pr` instead.

::: warning Deprecated
Without any of these, mise takes a server it cannot identify for a GitHub
Enterprise Server and sends it your GitHub token, whatever it is. That is
deprecated: mise warns about it from 2027.6.0, and stops in 2028.6.0. `github.com`
and `*.ghe.com` need no setting.
:::

When updating project dependencies or running `[upgrade_prs]` or built-in
groups, mise removes GitHub token variables from the environment of package
managers and verification tasks (tool-only single-PR runs with `--pr-verify`
keep the environment's tokens). Child tools that still need read-only GitHub
access during planning or updating need a separate read-only credential:

- arbitre and `gh-actions-lock` ask GitHub about action releases, through `gh`'s
  login when it has one. In a workflow of your own, sign `gh` in with the
  workflow's read-only <code v-pre>${{ github.token }}</code> before running
  `mise upgrade --pr`. `jdx/mise-action/upgrade` does that when you publish with
  an app or a token of your own.
- For private package registries, supply a separate read-only credential that
  is not one of the stripped GitHub token variables.

## Pull request lifecycle {#pull-request-lifecycle}

Each group runs from the checkout as it was, restores the working tree
afterwards, and leaves replaced tool versions installed. The working tree must
have no uncommitted changes to tracked files and no untracked config files or
lockfiles.

### When an update cannot be looked up {#failed-lookups}

If mise cannot check some of a group's tools or GitHub Actions for updates, such
as an action whose pinned commit has no release tag, it leaves those as they are
and opens the pull request with the others. The run still fails and names what it
left out.

If the group's pull request is already open, mise leaves it alone until everything
can be checked again, since it may contain an update that is missing now. A group
that takes its updates from several places, such as tools and Cargo crates, opens
nothing in this case, as those may have to move together.

### Descriptions and links

Each pull request description lists the files changed and, where mise knows
them, the old and new versions:

- Tools show a table of old and new versions, links to release notes when the
  backend provides them, and any advisories [`mise audit`](/cli/audit.html)
  reports for the old version but not the new one.
- Packages in a lockfile list the advisories from [OSV.dev](https://osv.dev)
  that affect only the old version. NuGet packages from nuget.org and GitHub
  Actions with a version do too.
- Lockfile updates (`Cargo.lock`, `uv.lock`, `poetry.lock`, `Gemfile.lock`, `go.mod`, and
  JavaScript lockfiles) include a table of packages whose versions moved, so an
  update touching only a lockfile still shows what changed.
- GitHub Actions and Docker images are shown by version or tag (with the first
  characters of a digest), not raw commit SHAs. The same update across multiple
  files is collapsed into one row.
- New versions link to release pages on GitHub for actions, package pages on
  crates.io, npm, PyPI, RubyGems, or pkg.go.dev, and release notes for tools
  where the backend knows them. Packages from other registries or Git sources
  have no link.

### Release notes {#release-notes}

mise copies the release notes of the new versions into a comment on the pull
request, one folded section for each tool or package. When one version replaces
another, the section has the releases published between the two, newest first.
Later runs edit the same comment.

```md
### Release notes

▸ node 24.10.0 → 24.11.0 (nodejs/node)
▸ serde, serde_derive 1.0.219 → 1.0.228 (serde-rs/serde)
```

The notes come from GitHub releases in public repositories:

- Tools and actions whose release page is on GitHub, and packages in a lockfile
  whose registry (crates.io, npm, PyPI, RubyGems) names a GitHub repository. For
  Go, modules under `github.com`.
- A section is not always the whole history. It has at most 20 releases and
  leaves out prereleases, unless the new version is one. If mise cannot find the
  old version's release, or several versions change at once, it has only the
  releases of the new versions. A section says when the old version is not among
  the repository's latest 100 releases, because some in between may be missing
  then.
- npm packages from another registry are not looked up, so their names are not
  sent to the public one. mise reads the registry from `.npmrc`, `.yarnrc.yml`
  (or the file `YARN_RC_FILENAME` names) for a `yarn.lock`, `bunfig.toml` for a
  Bun lockfile, and the environment, including `[env]`. Go modules are
  looked up only if `GOPROXY` is Go's default and neither `GOPRIVATE` nor
  `GONOPROXY` matches them.
- Images, changelog files, and releases on GitLab or other servers are not read.
- mise looks up at most 50 updates for each pull request, the ones your project
  names first. Notes that do not fit in the comment are shortened and link to
  the rest.

The notes are in a comment because GitHub can use a pull request's description
as the message of a squash or merge commit, and never uses comments. Other
projects write them, so mise disables `@` mentions, issue references and images,
and sends links to GitHub through `redirect.github.com`, which adds no reference
to the issues they point to.

If mise cannot read some notes, for example because of a rate limit, the pull
request opens without them. Notes that an earlier run found for the same
versions stay in the comment, and the next run looks again. It does not while
the branch has [fixups](/dev-tools/update-automation.html#let-a-ci-job-fix-a-pull-request)
and nothing newer to update to, because mise then leaves the pull request as it
is.

For a pull request on GitHub Enterprise, notes from github.com are read with the
token mise has for github.com. `GITHUB_TOKEN` and the other general variables
count for both servers. To keep the Enterprise token off github.com, set it as
[`MISE_GITHUB_ENTERPRISE_TOKEN`](/dev-tools/github-tokens.html#github-enterprise)
instead.

To turn release notes off:

```toml [mise.toml]
[upgrade_prs]
release_notes = false
```

### Updating and closing stale pull requests

- A later run that finds an open pull request from the same branch to the same
  base force-pushes the branch and replaces the title and description instead
  of opening a duplicate. If someone else opened a pull request from that
  branch, mise keeps their title and description.
- When a run changes nothing and merging the pull request would change nothing
  on the base branch either, mise closes the pull request it opened and
  comments why. This happens when another pull request already made the same
  update. One that still has something to merge, including
  [fixups](/dev-tools/update-automation.html#let-a-ci-job-fix-a-pull-request),
  or that carries commits the base lacks stays open. If the base has since
  changed the same files, mise needs Git 2.40 or newer to tell.

### Closed pull requests stay closed {#closed-pull-requests}

Close a pull request you do not want, and no subsequent run opens another for
the same target versions. The next pull request arrives once a newer version of
something in the group is available, and includes everything the run updates.
Reopen the closed pull request if you decide to take its updates after all.

mise records the updates in a hidden HTML comment inside the pull request
description, so a closed pull request whose description was deleted does not
suppress future runs. Neither does one carrying commits that are neither mise's
nor [fixups](/dev-tools/update-automation.html#let-a-ci-job-fix-a-pull-request), or one with more than 4,000
updates (where the description has no room to record them).

### Protecting your commits

mise marks its own commit with `Mise-Upgrade-Branch` and `Mise-Upgrade-Tree`
trailers. If the branch tip is not that commit, for example because you pushed
a fix or amended the commit with different files, mise warns and leaves the
branch and pull request alone. An amend that changes only the commit message
keeps mise's tree, so the next run replaces it.

Merging the base branch into the pull request, as GitHub's **Update branch**
button does, does not freeze it: the next run replaces the merge along with
mise's commit. A merge that had conflicts, changes anything else or brings in
another branch still counts as your work, and so does any merge when Git is
older than 2.40.

Closing the pull request does not unfreeze the branch: keep any commits you
need elsewhere, then delete the branch (or tick its
[rebase box](/dev-tools/update-automation.html#rebase-a-pull-request)) to let mise update it again. The push
uses a lease on the tip mise inspected, so a commit pushed during a run is
never overwritten either.

## Security {#security}

Run `mise upgrade --pr` only in trusted projects and in a dedicated checkout:

- Package managers and `verify` tasks execute project and dependency code on
  the runner.
- mise strips GitHub token environment variables from package managers and from
  verification tasks when updating project dependencies or running groups
  (tool-only single-PR runs with `--pr-verify` keep the environment's tokens).
  For a repository on GitLab, Forgejo or Gitea, it strips those of that service
  too. GitLab's `CI_JOB_TOKEN` stays,
  as package registries in the same GitLab server need it; it cannot push unless
  the project allows that.
- When updating project dependencies, mise disables Git hooks while publishing.
- Check out with `persist-credentials: false` in GitHub Actions so resolvers
  and verification tasks cannot read a persisted checkout credential. The
  action in the generated workflow does; set it yourself in a workflow of your
  own.
- If a resolver modifies a tracked file outside the proposed commit, mise
  refuses to run verification on that checkout. If a task moves Git `HEAD`,
  mise stops and leaves the checkout for inspection.

## What it does not do

- It opens pull requests on GitHub (`github.com` or GitHub Enterprise Server)
  and on Forgejo or Gitea (`codeberg.org` or self-hosted), and merge requests on
  GitLab (`gitlab.com` or self-managed). Bitbucket and others are not supported.
- It sets no reviewers or assignees, and no label but `security` on
  [security fixes](/dev-tools/update-automation.html#security-only), and does not sign its commits.
- `mise generate github-action --upgrade-pr` writes a workflow for GitHub only.
- On GitLab, it does not start a pipeline when a rebase box is ticked by itself;
  [set that up](#gitlab-rebase-box). It cannot open merge requests with
  `CI_JOB_TOKEN`.
- The optional [dependency dashboard](/dev-tools/update-automation.html#dependency-dashboard)
  only reports. It has no checkboxes that start an update: run the workflow, or
  tick the rebase box on a pull request.
