---
description: "Map an existing update policy to mise and compare the planned groups before switching schedulers."
---

# Migrate from Renovate or Dependabot

Map an existing update policy to mise and compare the planned groups before switching schedulers.

Update pull requests are experimental. Enable them with `experimental = true` under `[settings]`. Start with the [first update](/dev-tools/upgrade-prs.html#quick-start) before changing the workflow.

## Coming from Renovate

To switch a repository from Renovate:

1. Generate the workflow with `mise generate github-action --upgrade-pr --token-secret UPGRADE_TOKEN --write` (or set up a [GitHub App token](/dev-tools/upgrade-prs.html#github-app)) and allow GitHub Actions to create pull requests in repository settings.
2. Translate any custom grouping, release-age, or auto-merge rules from `renovate.json` into `[upgrade_prs]` in `mise.toml` using the mapping below, then preview what mise opens with `mise upgrade --pr --dry-run`.
3. Merge the workflow and `mise.toml` changes, then trigger the workflow manually from the Actions tab to confirm it opens pull requests and starts CI.
4. Remove `renovate.json` and disable or uninstall the Renovate app once the mise workflow is running cleanly.

| Renovate                                 | mise                                                                                                                                          |
| ---------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------- |
| `packageRules` with `groupName`          | A group under `[upgrade_prs.groups]`                                                                                                          |
| `matchPackageNames`                      | Globs under the provider's key, such as `cargo = ["serde*"]`, or `tools = [...]`                                                              |
| `matchSourceUrls`                        | `source_urls`, globs of the repositories a group's cargo packages come from                                                                   |
| `matchManagers`                          | The provider key: `cargo`, `npm`, `go`, `bundler`, `uv`, `github-actions`, `docker`, a custom provider, or `tools`                            |
| `minimumReleaseAge`                      | `minimum_release_age`, for all groups or per group; `age_exclude` exempts crates, actions, and images                                         |
| `vulnerabilityAlerts`                    | On by default for Cargo and npm: [a fix skips the release age](/dev-tools/update-groups.html#security-fixes), on the workflow's schedule      |
| `rangeStrategy: "bump"`                  | `bump = true`                                                                                                                                 |
| `rangeStrategy: "pin"`                   | `pin = true` (tools)                                                                                                                          |
| Major updates in their own pull requests | `breaking = "separate"` for packages; a second group with `bump = true` for a tool                                                            |
| `ignoreDeps`                             | `exclude_tools` for tools, `exclude_packages` for actions and images                                                                          |
| `ignorePaths`                            | `exclude_paths` (Docker)                                                                                                                      |
| `lockFileMaintenance`                    | A group without `bump` that takes a provider whole, such as `cargo = ["*"]`                                                                   |
| `branchPrefix`                           | `branch_prefix` under `[upgrade_prs]` (default `"mise/upgrade-"`)                                                                             |
| `schedule`                               | The workflow's `cron`, and `--daily-group` for groups that run more often                                                                     |
| `commitMessagePrefix`, `semanticCommits` | `commit_message`, such as <code v-pre>"chore(deps): {{ summary }}"</code> (the default)                                                       |
| `postUpgradeTasks`                       | `verify`, a task that must pass before the pull request is opened; it checks the update and cannot add files                                  |
| `automerge`                              | `automerge = true`, for all groups or per group, turns on GitHub auto-merge; a split-off breaking update is never merged automatically        |
| The rebase checkbox                      | The [rebase box](/dev-tools/update-automation.html#rebase-a-pull-request) mise comments on each pull request                                  |
| Closing a pull request to ignore it      | Closing it: [no run opens another](/dev-tools/upgrade-prs.html#closed-pull-requests) until something in it has a newer version                |
| `gitIgnoredAuthors`                      | `fixup_authors`, or a `Mise-Upgrade-Fixup: <branch>` trailer; see [fixups](/dev-tools/update-automation.html#let-a-ci-job-fix-a-pull-request) |
| Custom managers (`regexManagers`)        | A [`[deps.<name>.upgrade]`](/dev-tools/deps.html#upgrade) provider, named in a group like any other                                           |

## Coming from Dependabot

| Dependabot                      | mise                                                                                                                    |
| ------------------------------- | ----------------------------------------------------------------------------------------------------------------------- |
| `package-ecosystem`             | The provider key of a group, such as `npm = ["*"]`                                                                      |
| `directory`                     | `dir`, the directory a group runs in                                                                                    |
| `schedule.interval`             | The workflow's `cron`                                                                                                   |
| `groups`                        | Groups under `[upgrade_prs.groups]`                                                                                     |
| `ignore`                        | `exclude_tools`, or `exclude_packages` for actions and images                                                           |
| `cooldown`                      | `minimum_release_age`                                                                                                   |
| `versioning-strategy: increase` | `bump = true`                                                                                                           |
| `commit-message.prefix`         | `commit_message`, such as <code v-pre>"chore(deps): {{ summary }}"</code>                                               |
| Closing a pull request          | Closing it: [no run opens another](/dev-tools/upgrade-prs.html#closed-pull-requests) until a newer version is published |
| `[dependabot skip]` in a commit | A `Mise-Upgrade-Fixup: <branch>` trailer                                                                                |

Return to [automated updates](/dev-tools/upgrade-prs.html).
