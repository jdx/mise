---
description: "Choose which updates can merge automatically, add a fixup commit and retry a single update."
---

# Automate review and fixes

Choose which updates can merge automatically, add a fixup commit and retry a single update.

Update pull requests are experimental. Enable them with `experimental = true` under `[settings]`. Start with the [first update](/dev-tools/upgrade-prs.html#quick-start) before changing the workflow.

## Auto-merge {#auto-merge}

Setting `automerge = true` under `[upgrade_prs]` or on an individual group
enables GitHub auto-merge on the group's pull request so GitHub merges it once
required checks pass. mise chooses squash merge if the repository allows it,
otherwise a merge commit, otherwise rebase.

Prerequisites and safeguards:

- Turn on "Allow auto-merge" in repository settings, and make sure the
  publishing token is permitted to merge.
- GitHub refuses to enable auto-merge on a pull request that is already
  mergeable, so mise merges that pull request directly. If branch protection
  requires no status checks, that happens immediately; make your CI checks
  required so pull requests wait for them.
- A pull request with an update that its package manager's version rules call
  breaking, such as a new major version, waits for review. Set
  [`breaking`](/dev-tools/update-groups.html#breaking-updates) to keep those apart, so
  that the group's other updates still merge. To merge them too, set
  `automerge_breaking = true` next to `automerge = true`, under `[upgrade_prs]` or on a
  group. mise cannot tell which tool versions are breaking, nor which releases are that
  arrive with a lockfile refresh, so those do not wait.
- [Fixup commits](/dev-tools/update-automation.html#let-a-ci-job-fix-a-pull-request) count as commits besides
  mise's, so a run that keeps them turns auto-merge off until a new update
  replaces them.
- When you remove `automerge = true`, or a pull request gets a breaking update, the
  next run that takes its group turns auto-merge off. If someone turns it on after that,
  it stays on, also when a later run changes the update.

### On GitLab {#auto-merge-gitlab}

mise sets the merge request to merge once its pipeline succeeds. The project
decides how it merges, for example by squashing.

- Turn on **Settings > Merge requests > Merge checks > Pipelines must succeed**.
  Without it GitLab merges a merge request that has no pipeline yet at once,
  before anything was tested, so mise refuses to turn on auto-merge and warns.
  It also refuses while **Skipped pipelines are considered successful** is on.
- Merge requests need a pipeline: with only branch pipelines, that is the one the
  push starts.
- The token's user must be allowed to merge into the base branch.

A breaking update, fixups and `automerge = false` work as described above.

### On Forgejo and Gitea {#auto-merge-forgejo}

mise has the server merge the pull request once its checks succeed, with the same
choice of merge method as on GitHub.

- Under **Settings > Branches**, protect the base branch and turn on **Enable
  status check**. Without it the server merges at once, before anything was
  tested, so mise refuses to turn on auto-merge and warns.
- The token's user must be allowed to merge into the base branch.
- Forgejo keeps auto-merge on when someone with write access pushes to the pull
  request. The next mise run turns it off, but the checks may pass before that.

## Commit messages

Each pull request has one commit, whose first line is also the pull request
title. By default it uses a
[conventional commit](https://www.conventionalcommits.org) subject starting
with `chore(deps):`:

```text
chore(deps): upgrade node to 26.15.0
chore(deps): update serde to 1.0.200
chore(deps): update cargo dependencies
```

Set `commit_message` under `[upgrade_prs]` or on an individual group to change
it. It is a [Tera](/templates.html) template with three variables: `summary`
(what mise changed, starting in lowercase), `group` (the group name), and
`breaking` (`true` in a pull request that `breaking = "separate"` or `"grouped"` splits off):

```toml [mise.toml]
[upgrade_prs]
commit_message = "build(deps): {{ summary }}"

[upgrade_prs.groups.cargo]
cargo = ["*"]
bump = true
breaking = "separate"
commit_message = "{% if breaking %}feat(deps)!{% else %}chore(deps){% endif %}: {{ summary }}"
```

For no prefix at all, use <code v-pre>commit_message = "{{ summary | capitalize }}"</code>. The
template must render a single non-empty line; mise validates every selected
group's template before running any group.

## Let a CI job fix a pull request

Some updates need a follow-up commit that the update itself cannot make:
regenerated code, a relocked file in another tool, or a fix an automated job
writes after CI fails. Because mise leaves a branch alone once it holds a
commit mise did not make, a job pushing directly to the branch freezes the pull
request. Mark the job's commits as fixups instead, in either of two ways:

- End the commit message with a trailer naming the pull request's branch:

  ```text
  Relock generated files

  Mise-Upgrade-Fixup: mise/upgrade-cargo
  ```

- Or list the job's commit author email under `[upgrade_prs]`, as Renovate's
  `gitIgnoredAuthors` does:

  ```toml [mise.toml]
  [upgrade_prs]
  fixup_authors = ["123456+relock-bot[bot]@users.noreply.github.com"]
  ```

Fixups must sit on top of mise's commit, each with a single parent. Any other
commit still freezes the branch, except a
[clean merge of the base branch](/dev-tools/upgrade-prs.html#protecting-your-commits).
With fixups on the branch:

- A run whose update matches mise's commit (the same files with the same
  contents) leaves the branch, fixups included, as it is. A group's `verify`
  task still runs first and must pass.
- A run with an update to publish rebuilds the branch from the base without
  the fixups when the update is new or the base changed a file that mise's
  commit or a fixup changed. The job then pushes its fix again, as it does
  after Renovate rebases.
- A run with nothing to update leaves the branch as it is, even when the base
  changed one of those files. The pull request closes as stale only once merging
  it, fixups included, would change nothing on the base.
- The [rebase box](/dev-tools/update-automation.html#rebase-a-pull-request) replaces the fixups, just like any
  other commit.
- With `automerge = true`, fixups count as commits besides mise's, so their
  pull request is left for review: a run that keeps them turns auto-merge off,
  and the run that replaces them with a new update turns it on again. Until a
  run sees them, auto-merge an earlier run turned on stays on, so a fixup can
  still merge automatically once its checks pass.

Marking a commit as a fixup only lets mise replace it. The trailer and author
email are not checked against who pushed the commit; anyone who can push to the
branch could already push anything there. `fixup_authors` applies to
`[upgrade_prs]` groups; the trailer works for every `mise upgrade --pr` and
`mise deps upgrade --pr` branch.

## Rebase a pull request {#rebase-a-pull-request}

mise comments on each pull request `mise upgrade --pr` opens with a checkbox:

```md
- [ ] Tick to have mise redo this pull request from the latest `main`, replacing any commits pushed to its branch
```

Ticking the box edits the comment, which triggers the generated workflow within
seconds, even while the pull request has merge conflicts. The workflow runs
only when a non-bot user ticks the box in a comment by the pull request's
author (which only that author and people with write access can edit). The action
checks out the pull request's base branch, never the pull request itself, and
runs `mise upgrade --pr --pr-rebase <number>`.

The pull request must target the repository's default branch. Because the job
installs tools from the base branch's `mise.toml` while holding the publishing
token, the action rejects any other base branch, and any head branch that does
not start with `mise/upgrade` (or your configured `branch_prefix`). To rebase
locally, keep the flags the pull request was made with and add
`--pr-rebase <number>`, for example `mise upgrade --bump --pr --pr-rebase 123`.

Before planning anything, mise verifies that the pull request is open, on a
branch of this repository, opened by mise, with the box ticked in a comment by
its author, and that the checkout is at the latest commit of its base branch.
It then redoes only that pull request: with `[upgrade_prs]`, it plans the
owning group and publishes only that branch. Commits someone else pushed to the
branch are replaced, so save any you need on another branch before ticking the
box. When nothing is left to update, existing commits stay as they are.

mise unticks the box right before it pushes. If it cannot, or if someone changed
the box since the check, it pushes nothing: a box left ticked would let a later
run replace commits pushed since. An edit that lands in the moment between mise's
last look at the comment and its own edit is lost: if your tick is gone and
nothing was redone for it, tick again.

A run that publishes nothing, or fails after the check, unticks the box too. To
retry, tick it again. If it is still ticked, because mise could not untick it or
the run was interrupted, untick it first.

On Forgejo and Gitea, the [workflow in the setup](/dev-tools/upgrade-prs.html#forgejo-workflow)
does the same. On GitLab, ticking the box starts nothing by itself. See
[how to run the pipeline](/dev-tools/upgrade-prs.html#gitlab-rebase-box); mise
then makes the same checks.

On GitHub, a box that an older mise put in the pull request's description still
works, but without the check before the push: publishing rewrites the description, and with it
the box, after the push.

The box lives in a comment rather than the pull request description because
GitHub does not run `pull_request` workflows while a pull request has merge
conflicts and blocks `pull_request_target` in public repositories by default,
whereas `issue_comment` always runs from the default branch. Because the
comment must come from the account that opened the pull request, if you later
change the workflow's publishing token, delete the descriptions of existing open
pull requests, close them, and let the next run open new ones (and delete any
branches carrying non-mise commits after moving what you need).

## Schedule updates {#schedule}

`schedule` says on which days groups run. Run `mise upgrade --pr` every day, and
mise works out what is due:

```toml [mise.toml]
[upgrade_prs]
schedule = "tuesday"

[upgrade_prs.groups.internal]
cargo = ["acme-*"]
schedule = "daily"

[upgrade_prs.groups.cargo]
cargo = ["*"]
```

Here `internal` updates every day and `cargo` on Tuesdays. On the other days,
`cargo` takes only [security fixes](#security-only).

- A schedule is `"daily"`, a day such as `"monday"`, or a list such as
  `["monday", "thursday"]`. Without one, a group runs its updates every time.
- With an empty list, a group never runs its regular updates and takes only
  security fixes.
- Days are in UTC, whatever the time zone of the machine.
- A run on a scheduled day does the updates each time, and a day without a run is
  skipped until the next scheduled day.
- `--group` runs the groups it names on any day. `mise upgrade --pr --group '*'`
  runs all of them.
- [Rebases](#rebase-a-pull-request) and [conflicts](#merge-conflicts) do not wait
  for the schedule.

[`mise generate github-action --upgrade-pr`](/cli/generate/github-action.html)
writes a workflow that runs every day when `[upgrade_prs]` or one of its groups has
a `schedule`, and every Monday otherwise. Generate it again after adding the first
one. Starting that workflow by hand runs every group. On GitLab, Forgejo and Gitea,
change the schedule to every day, such as `0 6 * * *`.

Add `--dry-run` to see what a run would do today.

## Security fixes on the other days {#security-only}

On a day that its `schedule` leaves out, a group takes only packages for which
[OSV.dev](https://osv.dev) lists an advisory that a release fixes. This covers the
`cargo`, `npm`, `uv`, `bundler`, `go`, `composer`, `nuget` and `github-actions`
providers. On a scheduled day, the group's regular update brings the fixes. For
tools, run [`mise upgrade --vulnerable`](/cli/upgrade.html).

To do nothing on those days, turn this off for every group, or for one:

```toml [mise.toml]
[upgrade_prs]
schedule = "tuesday"
security = false
```

The fixes go in a pull request of their own, on another branch:

| Pull request                  | Branch                                  |
| ----------------------------- | --------------------------------------- |
| The group's regular updates   | `mise/upgrade-deps`                     |
| Its security fixes            | `mise/upgrade-deps--security`           |
| A breaking fix that was split | `mise/upgrade-deps--security--npm/vite` |
| Breaking fixes that share one | `mise/upgrade-deps--security--breaking` |

The branch is separate so that a fix can merge without the rest of the group,
and so that neither run replaces what the other one opened. New ones get the
label `security`, which you can use to notify someone or to sort the list.

- A fix that an open regular pull request of the group has already is not opened
  again, as long as that one has no merge conflicts. Checking this needs Git 2.40
  or newer; with an older one, mise warns and opens both. When the security pull request came first, the next regular run
  includes the fix as well, and drops it once either one merges.
- A security pull request closes once nothing the group takes has an advisory
  that a release fixes. A regular run never closes it, and neither does one from
  a checkout that differs from the base branch, or one that could not look up
  every public package.
- The group's settings apply: `exclude_packages`, `allowed_versions`, `bump`,
  `breaking`, `automerge`, `verify` and the release age, which
  [lets the fix through](/dev-tools/update-groups.html#security-fixes).
- With `cargo`, `npm`, `composer` and `nuget`, the run does not move a package with an
  advisory to a later release that has one of its own, also when `bump` raises its
  requirement. For an npm package that only other packages require, it can only warn. A
  crate moves to such a release if `Cargo.lock` has it already for another crate, as
  Cargo keeps only one compatible version.
- With `uv` and `bundler`, the run stays within the requirements, also with `bump`:
  their package managers raise one to the newest release, not to the one with the fix.
  A fix past a requirement comes with the group's regular run. Until then the
  security run warns about it.
- When a setting holds a fix back, the run warns and names the package, the fix
  and the reason:

  ```text
  vite (npm) has an advisory that 7.0.2 fixes, but it is held back: allowed_versions does not take that release
  ```

- If OSV.dev does not answer, the group fails instead of reporting that there is
  nothing to fix, and its open pull requests stay.

A package that another one brings in moves only as far as that one allows. When
that is not far enough, the run warns, and the fix waits for an update of the
package that needs it. In an npm workspace whose projects each have a lockfile,
this run fails; its regular updates still take the fixes.

## Merge conflicts {#merge-conflicts}

Update pull requests often change the same files, such as `mise.lock` or a
workflow, so merging one can leave another with merge conflicts, and auto-merge
then waits. After each push to the default branch, the generated workflow runs
`mise upgrade --pr --pr-conflicts`, which redoes the open update pull requests
that have conflicts and leaves the others as they are. It opens no pull request:
an update that belongs in a new one by now, such as one that has become a
breaking update, waits for the next scheduled run.
The action first asks GitHub whether any has conflicts, and installs nothing
when none does.

As in a scheduled run, a branch with commits mise did not make is left alone;
tick its [rebase box](#rebase-a-pull-request) to redo it anyway.

On GitLab, the [job in the setup](/dev-tools/upgrade-prs.html#gitlab-ci) does the
same, and on Forgejo and Gitea the [workflow](/dev-tools/upgrade-prs.html#forgejo-workflow).

A workflow generated by an older mise has no `push` trigger. Generate it again
with the same flags, or add the trigger:

```yaml
on:
  push:
    branches: [main]
```

Also replace its `concurrency` block with the one in the
[generated workflow](/dev-tools/upgrade-prs.html#generated-workflow), so that pushes, schedules and
rebases wait for each other instead of updating the same branch at once.

## Dependency dashboard {#dependency-dashboard}

mise can keep one issue in the repository that shows where every group stands:

```toml
[upgrade_prs]
dashboard = true
```

The next `mise upgrade --pr` opens an issue titled "Dependency dashboard", and
later runs edit it. It has a section for each group, whether you wrote the
groups or use the built-in ones:

```md
### tools

- Open: #12
- Waiting for the minimum release age: `node` `26.1.0`
- Waiting for a build for `macos-arm64`: `lychee` `0.25.0`

### cargo

- Closed, so not opened again until a newer version: #9. Reopen one to take its updates.

### npm

- The last run failed. [Its log](https://github.com/acme/app/actions/runs/1) says why.
```

- **Open** lists the group's open pull requests, read again on each run.
- **Waiting** lists newer releases that are too young for the group's
  `minimum_release_age`. A provider that refreshes its lockfile as a whole does
  not say which releases it held back, so only tools, actions, images, `bump`
  updates and custom providers with a `plan` command are listed. Releases for `uv`,
  `poetry` and `pip` are not listed, because looking at one that is too young could
  run its build code.
- **Waiting for a build** lists tools whose newer release has no build for a
  platform that `mise.lock` has. The group leaves those tools at their locked
  version and updates the others.
- **Not updated past its requirements** shows the group's
  [`bump_when`](/dev-tools/update-groups.html#bump-when) while it is false.
- **Closed** lists [pull requests someone closed](/dev-tools/upgrade-prs.html#closed-pull-requests)
  whose updates are still the newest ones.
- **Failed** links to the workflow run, or on GitLab to the job. The error itself
  stays in the log, since it can hold details that do not belong in an issue.

A run of some groups, such as one with `--group`, updates those groups and keeps
what the issue says about the others. A group whose run failed, or that has a
branch someone else pushed to, keeps what was listed before and adds what the
run found. `--pr-conflicts` and `--pr-rebase` runs only update which pull
requests are open, and so does a group on a day that its [schedule](#schedule)
leaves out. Dry runs and [single pull request runs](#single-pull-request)
leave the issue alone.

The publishing token needs `issues: write`. Run
[`mise generate github-action --upgrade-pr`](/cli/generate/github-action.html)
again after turning the dashboard on, with the flags you used before: it adds
that permission when the workflow publishes with its own token. A
[fine-grained token](/dev-tools/upgrade-prs.html#fine-grained-personal-access-token)
needs read and write access to Issues too. The token that
`jdx/mise-action/upgrade` creates for a GitHub App has no access to issues yet,
so the dashboard does not work with one. A run that cannot write the issue warns
and still publishes its pull requests.

mise finds the issue by a hidden marker, and only trusts one opened by a bot, or
by an owner, member or collaborator of the repository. You can rename it, but
runs overwrite its text. If you close it, the next run opens another: remove
`dashboard = true` first. If several are open, for example because you reopened
an old one, runs edit only the newest. Pull requests into another base branch get a dashboard
of their own.

On GitLab the token's `api` scope covers issues, and mise trusts a dashboard
opened by a member of the project with the Developer role or higher. On Forgejo
and Gitea the token needs `write:issue`, and the repository's owner and
collaborators count.

The workflow that mise generates runs one update at a time. If you also run
`mise upgrade --pr` elsewhere at the same time, for example on your computer,
the later write to the issue can drop what the other run found. The next run of
those groups adds it again.

## Single pull request and single-provider runs {#single-pull-request}

When you pass flags that say what to upgrade (such as `--bump`, `--deps`,
`--include-task-tools`, `--vulnerable`, `--exclude`, `--pr-verify`, `--pr-branch`, or tool names) in a
project without `[upgrade_prs.groups]`, `mise upgrade --pr` puts everything
into a single pull request on `mise/upgrade` instead of using built-in groups:

```sh
mise upgrade --bump --pr
mise upgrade --bump --deps --pr --pr-verify test
mise upgrade --bump --pr --pr-branch mise/upgrade-node node
```

Key flags in single-PR mode:

- `--bump` moves requests in `mise.toml` past their configured range (for tools
  only; it does not bump package manifests in `--deps`). Without `--bump`,
  tools move within their configured range and update only `mise.lock`, unless
  you name a version outside the request (such as `mise upgrade --pr node@22`).
- `--deps` also refreshes existing Bundler, Cargo, Go (`go.mod` and `go.sum`),
  npm/aube, and uv lockfiles in the current directory. Git must track the
  lockfiles, manifests (including workspace members and local Cargo, Node, and
  uv dependency manifests), root gemspecs, and project Bundler, Cargo, and uv
  config files (including Cargo config includes). Local Cargo patches outside
  tracked inputs, directory sources, and local registries are not supported in
  PR mode; unset `UV_CONFIG_FILE` so uv reads project config. A project that sets
  [`upgrade_providers`](/dev-tools/deps.html#upgrade-providers) runs those providers
  instead.
- `--include-task-tools` also upgrades the [tools that tasks declare](/dev-tools/#upgrade-task-tools).
  For update groups, set
  [`include_task_tools`](/dev-tools/update-groups.html#task-tools) on a group.
- `--pr-branch`, `--pr-base`, and `--pr-title` set the head branch (default
  `mise/upgrade`), target branch (default current branch), and pull request
  title.
- `--pr-verify <task>` runs the task with `mise run --force` after upgrading
  and opens no pull request if it fails, changes a loaded config file or any
  lockfile in the repository, or creates a config file between the current
  directory and the repository root. Other files the task writes are not
  committed.
- `--vulnerable` limits the pull request to tools with a known vulnerability.

Passing `--task <task>` to `mise generate github-action --upgrade-pr` generates
a single-PR workflow running `mise upgrade --bump --pr --pr-verify <task>` (add
`--deps` to include lockfile refreshes). The task's name cannot have whitespace
in it; one that does needs an alias. If you later replace a single-PR
workflow with the default grouped workflow, its pull request on `mise/upgrade`
stays open and nothing updates it anymore; keep any commits you need and close
it.

To open a pull request for a single dependency provider on its own branch
(`mise/deps-<provider>`), including `docker`, `github-actions`, or manifest
bumps, use [`mise deps upgrade --pr`](/dev-tools/deps.html#pull-requests):

```sh
mise deps upgrade github-actions --minimum-release-age 7d --pr
mise deps upgrade cargo --bump --package serde --pr
```

Return to [automated updates](/dev-tools/upgrade-prs.html).
