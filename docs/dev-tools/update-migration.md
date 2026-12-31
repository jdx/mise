---
description: "Map Renovate or Dependabot rules to mise and compare the planned groups before switching schedulers."
---

# Migrate from Renovate or Dependabot

Start with one update that you understand. Keep your current scheduler in
place while you compare local previews. Turn off overlapping rules before
letting mise publish.

Update PRs are experimental and publishing requires GitHub, GitLab, Forgejo
or Gitea. The
[generated workflow](/dev-tools/upgrade-prs.html#generated-workflow)
runs on GitHub.com. GitHub Enterprise Server needs its own workflow. On GitLab,
use [its pipeline](/dev-tools/upgrade-prs.html#gitlab-ci), and on Forgejo or Gitea
[their workflow](/dev-tools/upgrade-prs.html#forgejo-workflow), wherever the steps
below name the generated one.

## Decide what to hand over

| What you rely on today                        | What to check before switching                                                                                                                                                                                         |
| --------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Runtime pins, package manifests and lockfiles | Compare the [supported groups](/dev-tools/upgrade-prs.html#decide-what-to-update) with the files and directories your bot updates.                                                                                     |
| Shared presets                                | Translate the preset once into a [shared file](#shared-presets) that every repository extends.                                                                                                                         |
| Custom extraction rules                       | Translate the resulting policy by hand. A [custom provider](/dev-tools/deps.html#upgrade) needs its own implementation.                                                                                                |
| A dashboard                                   | Turn on the [dependency dashboard](/dev-tools/update-automation.html#dependency-dashboard). It reports, but has no checkboxes that start updates.                                                                      |
| PRs on other services, such as Bitbucket      | Keep a service for these. The JSON preview reports groups locally. See the setup for [GitLab](/dev-tools/upgrade-prs.html#gitlab) and [Forgejo or Gitea](/dev-tools/upgrade-prs.html#forgejo).                         |
| Security alerts                               | Keep the alerts you rely on. [Release-age exceptions](/dev-tools/update-groups.html#security-fixes) for fixes apply when the workflow runs, which can be [every day](/dev-tools/update-automation.html#security-only). |
| Automatic merging                             | Start with manual review. Check [required checks and merge behavior](/dev-tools/update-automation.html#auto-merge) before enabling it.                                                                                 |

## Try one group without publishing {#pilot}

Suppose your Renovate policy groups Node updates under `runtime`, waits
seven days and leaves major upgrades for manual review. The project has
`node = "24"` under `[tools]`, a committed `mise.lock` and no `[skills]`.
In a trusted, dedicated checkout, merge the following into `mise.toml`.
Reuse an existing `[settings]` table if you have one.

```toml
[settings]
experimental = true

[upgrade_prs.groups.runtime]
tools = ["node"]
minimum_release_age = "7d"
bump = false
automerge = false
```

**Custom groups replace all built-in groups.** In this project, the
pilot keeps the Node request at `24` and can update the locked release
within that line. Keep your current bot responsible for npm packages,
actions, images and any other updates until you explicitly move them.

```sh
mise upgrade --pr --dry-run --group runtime
```

```text
mise/upgrade-runtime (group runtime, in .)
  tool node
```

This confirms the branch, group, directory and tool. It doesn't promise
that a new release is eligible.

**Check for a `skills` line below `tool node`.** If your project declares
[agent skills](/dev-tools/skills.html#declared-skills), the first group
that selects a tool also handles skill updates. Here that group is
`runtime`. Even with `bump = false`, its PR can update remote skills.
If you want to try Node alone, choose a project without declared skills.

Run `mise upgrade --pr --dry-run --json`
without the filter to see **every** group that a scheduled run will use.
If the list is shorter than you expected, check the working directory,
provider names and [matching rules](/dev-tools/update-groups.html#how-groups-match-tools-and-packages).

## Switch one update at a time

1. List the files changed by the last few Renovate or Dependabot PRs.
   Assign each file to one updater. Include shared lockfiles in that list.
2. Exclude the pilot's updates from the old scheduler. Follow
   [the first-run instructions](/dev-tools/upgrade-prs.html#schedule-the-first-run-on-github-com)
   to review the workflow and publishing identity before enabling it.
3. Run the workflow manually. On the first eligible update, check that
   `mise/upgrade-runtime` changes only the agreed files, stays on Node 24
   and starts the required CI jobs. [Read the lockfile diff](/dev-tools/review-lock.html).
4. Move another group only after its preview matches your plan. Retire
   the old configuration when every update has an owner.

To roll back, disable the mise workflow, check for pending branches and
restore the previous scheduler's rules. Keep a copy of those rules until
you have seen a successful scheduled run.

## Coming from Renovate

Use the table to translate individual rules. mise reads the policy from
`mise.toml`. It doesn't import `renovate.json`.

| Renovate                                        | mise                                                                                                                                                                                                                                                                                                                   |
| ----------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `extends` with a shared preset                  | [`extends`](#shared-presets) under `[upgrade_prs]`                                                                                                                                                                                                                                                                     |
| `enabled: false` in `packageRules`              | `enabled = false` in a group leaves that group out                                                                                                                                                                                                                                                                     |
| `packageRules` with `groupName`                 | A group under `[upgrade_prs.groups]`                                                                                                                                                                                                                                                                                   |
| `matchPackageNames`                             | Globs under the provider's key, such as `cargo = ["serde*"]`, or `tools = [...]`                                                                                                                                                                                                                                       |
| `matchSourceUrls`                               | `source_urls`, globs of the repositories a group's cargo packages come from                                                                                                                                                                                                                                            |
| `matchManagers`                                 | The provider key: `cargo`, `npm`, `go`, `bundler`, `poetry`, `uv`, `composer`, `nuget`, `maven`, `gradle`, `github-actions`, `docker`, `kubernetes`, `helm`, `git-submodule` (Renovate's `git-submodules`), `nix`, `terraform`, `pip` (Renovate's `pip_requirements` and `pip-compile`), a custom provider, or `tools` |
| `minimumReleaseAge`                             | `minimum_release_age`, for all groups or per group; `age_exclude` exempts crates, npm, Composer, NuGet, Maven and Gradle packages, Go modules, actions, images, Helm charts, submodules, and Terraform providers and modules                                                                                           |
| `vulnerabilityAlerts`                           | On by default for Cargo, npm, uv, Bundler, Go, Composer, NuGet and GitHub Actions: [a fix skips the release age](/dev-tools/update-groups.html#security-fixes), or [on days without other updates](/dev-tools/update-automation.html#security-only)                                                                    |
| `rangeStrategy: "bump"`                         | `bump = true`                                                                                                                                                                                                                                                                                                          |
| `gomodUpdateImportPaths` in `postUpdateOptions` | `bump = true` on a `go` group, which always [changes the imports](/dev-tools/deps.html#go-major-versions) with a new major version                                                                                                                                                                                     |
| `gomodTidy` in `postUpdateOptions`              | Always, when `go mod tidy` had nothing to change before the update                                                                                                                                                                                                                                                     |
| `rangeStrategy: "pin"`                          | `pin = true` (tools)                                                                                                                                                                                                                                                                                                   |
| Major updates in their own pull requests        | `breaking = "separate"` for packages; a second group with `bump = true` for a tool                                                                                                                                                                                                                                     |
| `ignoreDeps`                                    | `exclude_tools` for tools, `exclude_packages` for packages, actions, images, Helm charts, submodules, flake inputs, and Terraform providers and modules; see [hold packages back](/dev-tools/update-groups.html#hold-packages-back)                                                                                    |
| `allowedVersions`                               | `allowed_versions = { typescript = "<7" }` on a group, for `cargo` and `npm`                                                                                                                                                                                                                                           |
| `ignorePaths`                                   | `exclude_paths` (images, Helm charts, Terraform and requirements files)                                                                                                                                                                                                                                                |
| `lockFileMaintenance`                           | A group without `bump` that takes a provider whole, such as `cargo = ["*"]` or `nix = ["*"]`                                                                                                                                                                                                                           |
| `branchPrefix`                                  | `branch_prefix` under `[upgrade_prs]` (default `"mise/upgrade-"`)                                                                                                                                                                                                                                                      |
| `schedule`                                      | [`schedule`](/dev-tools/update-automation.html#schedule), the days for all groups or per group                                                                                                                                                                                                                         |
| `commitMessagePrefix`, `semanticCommits`        | `commit_message`, such as <code v-pre>"chore(deps): {{ summary }}"</code> (the default)                                                                                                                                                                                                                                |
| `postUpgradeTasks`                              | `verify`, a task that must pass before the pull request is opened; it checks the update and cannot add files                                                                                                                                                                                                           |
| `automerge`                                     | `automerge = true`, for all groups or per group, turns on auto-merge; `automerge_breaking = true` includes split-off breaking updates                                                                                                                                                                                  |
| `fetchChangeLogs`                               | `release_notes`, on by default: a [comment](/dev-tools/upgrade-prs.html#release-notes) with the notes from GitHub releases                                                                                                                                                                                             |
| `dependencyDashboard`                           | `dashboard = true` keeps [one issue](/dev-tools/update-automation.html#dependency-dashboard) with the state of each group                                                                                                                                                                                              |
| The rebase checkbox                             | The [rebase box](/dev-tools/update-automation.html#rebase-a-pull-request) mise comments on each pull request                                                                                                                                                                                                           |
| `rebaseWhen: "conflicted"`                      | The generated workflow [redoes pull requests with merge conflicts](/dev-tools/update-automation.html#merge-conflicts) after each push                                                                                                                                                                                  |
| Closing a pull request to ignore it             | Closing it: [no run opens another](/dev-tools/upgrade-prs.html#closed-pull-requests) until something in it has a newer version                                                                                                                                                                                         |
| `gitIgnoredAuthors`                             | `fixup_authors`, or a `Mise-Upgrade-Fixup: <branch>` trailer; see [fixups](/dev-tools/update-automation.html#let-a-ci-job-fix-a-pull-request)                                                                                                                                                                          |
| Custom managers (`regexManagers`)               | A [`[deps.<name>.upgrade]`](/dev-tools/deps.html#upgrade) provider, named in a group like any other                                                                                                                                                                                                                    |

### Shared presets {#shared-presets}

Repositories that share a preset such as
`"extends": ["github>myorg/renovate-config"]` can share their mise groups the
same way. Translate the preset into one file, for example `upgrade-prs.toml` in
the same repository:

```toml [upgrade-prs.toml]
[upgrade_prs]
minimum_release_age = "7d"
automerge = true

[upgrade_prs.groups.tools]
tools = ["*"]
bump = true

[upgrade_prs.groups.cargo]
cargo = ["*"]
bump = true
breaking = "separate"

[upgrade_prs.groups.actions]
github-actions = ["*"]
bump = true
breaking = "separate"
```

Then each repository needs this:

```toml [mise.toml]
[settings]
experimental = true

[upgrade_prs]
extends = "git::https://github.com/myorg/renovate-config.git//upgrade-prs.toml"
```

| Renovate preset                       | mise shared file                                                                                                        |
| ------------------------------------- | ----------------------------------------------------------------------------------------------------------------------- |
| `github>myorg/repo`                   | `git::https://github.com/myorg/repo.git//upgrade-prs.toml`; the file name is always written out                         |
| `github>myorg/repo#v1`                | The same with `?ref=v1`, or a full commit SHA                                                                           |
| Rules for managers a repository lacks | Ignored there too: mise leaves out shared groups that have nothing to update                                            |
| `packageRules` in the repository      | Groups in the repository, which match before the shared ones; the first match wins, where in Renovate the last one does |
| `matchRepositories` in the preset     | None. A repository changes the shared group in its own `mise.toml`                                                      |
| `schedule` in the preset              | `schedule` in the shared file, with a workflow in each repository that runs every day                                   |
| Presets that extend other presets     | None. A repository extends one file, which cannot extend another                                                        |

[How the two files merge](/dev-tools/update-groups.html#extends) has the exact
rules, and what a private shared repository needs. Preview the merged groups
with `mise upgrade --pr --dry-run --json` before you turn Renovate off.

## Coming from Dependabot

Start with a single `package-ecosystem` and `directory`. Compare its
schedule with the generated workflow, then [preview the corresponding
group](#pilot) before removing that entry from `dependabot.yml`.

| Dependabot                      | mise                                                                                                                                                                                                 |
| ------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `package-ecosystem`             | The provider key of a group, such as `npm = ["*"]`                                                                                                                                                   |
| `directory`                     | `dir`, the directory a group runs in                                                                                                                                                                 |
| `schedule.interval`             | [`schedule`](/dev-tools/update-automation.html#schedule)                                                                                                                                             |
| `groups`                        | Groups under `[upgrade_prs.groups]`                                                                                                                                                                  |
| `ignore`                        | `exclude_tools` for tools, `exclude_packages` for packages, actions, images, submodules, and flake inputs; for its `versions`, `allowed_versions` names the ones to take instead (`cargo` and `npm`) |
| `cooldown`                      | `minimum_release_age`                                                                                                                                                                                |
| `versioning-strategy: increase` | `bump = true`                                                                                                                                                                                        |
| `commit-message.prefix`         | `commit_message`, such as <code v-pre>"chore(deps): {{ summary }}"</code>                                                                                                                            |
| Closing a pull request          | Closing it: [no run opens another](/dev-tools/upgrade-prs.html#closed-pull-requests) until a newer version is published                                                                              |
| `[dependabot skip]` in a commit | A `Mise-Upgrade-Fixup: <branch>` trailer                                                                                                                                                             |

Return to [automated updates](/dev-tools/upgrade-prs.html).
