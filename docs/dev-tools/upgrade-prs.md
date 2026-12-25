---
description: "Keep tools, lockfiles and project dependencies current with pull requests that mise opens itself, in place of Renovate or Dependabot."
---

# Automated update pull requests <Badge type="warning" text="experimental" />

`mise upgrade --pr` upgrades a project's tools and dependencies and opens a
GitHub pull request with the result. Run on a schedule, it does the job of
Renovate or Dependabot for everything a `mise.toml` project depends on, with
the policy in `mise.toml` and the work done by a GitHub Actions workflow in
your own repository.

::: warning Experimental
Update pull requests are experimental. Enable them with `experimental = true`
under `[settings]`, or with `MISE_EXPERIMENTAL=1`. The configuration and the
generated workflow can change between releases.
:::

## Why mise

- **It relocks the way mise locks.** A tool upgrade rewrites `mise.lock` as
  `mise lock` would, with the URLs, checksums and provenance of every platform
  the lockfile covers. A bot that edits `mise.toml` or `mise.lock` from the
  outside cannot.
- **Tools and dependencies together.** The same run updates the
  [project dependencies](/dev-tools/deps.html#upgrade) mise knows: Cargo, npm,
  Go modules, Bundler, uv, GitHub Actions, Docker images, and any ecosystem a
  project adds with a [`[deps.<name>.upgrade]`](/dev-tools/deps.html#upgrade)
  command.
- **One policy file.** Which updates go together, how old a release must be,
  and which updates get pull requests of their own live in `mise.toml`, next to
  the tools they describe.
- **No hosted app.** The workflow runs in your repository with the token you
  give it. Nothing outside it reads your code or holds credentials for it.
- **Release age.** `minimum_release_age` under `[upgrade_prs]`, or on a group,
  keeps a release out until it is old enough, for tools and dependencies
  alike, with per-group and per-package exceptions. A tool's own
  `minimum_release_age` option still wins over a group's age. Without groups, the
  [`minimum_release_age`](/configuration/settings.html#minimum_release_age)
  setting covers tools, and dependency updates take the age from
  `--minimum-release-age` on the workflow's `mise upgrade` command. Some
  updaters cannot hold back a release: `go get`, and a custom
  `[deps.<name>.upgrade]` provider that uses `run`. A group that takes one of
  them needs `minimum_release_age = "0s"`, and its updates there have no age
  check. Without groups, `--minimum-release-age` with `--deps` stops the whole
  run when the project has one (for Go, a `go.mod` and `go.sum`); to keep an
  age for everything else, put it in a group of its own. Cargo holds back
  releases only from version 1.97.
- **Security fixes do not wait.** When [OSV.dev](https://osv.dev) lists an
  advisory for a version in `Cargo.lock` or a JavaScript lockfile, the release
  that fixes it is taken at any age. Later releases still wait. The description
  lists the advisories an update fixes. mise sends OSV.dev the names and versions
  of the locked packages that come from public registries, and no others. An npm
  package with a scope can be private, so mise first asks the npm registry,
  without a token, whether anyone can see it.

## Quick start

Generate the workflow, review it, and commit it:

```sh
mise settings experimental=true
mise generate github-action --upgrade-pr --write
```

This writes `.github/workflows/mise-upgrade.yml`, which runs `mise upgrade --pr`
every Monday. No other configuration is needed. It opens a pull request for each
of these the project has:

| Pull request                  | What it updates                                                                                                    |
| ----------------------------- | ------------------------------------------------------------------------------------------------------------------ |
| `mise/upgrade-tools`          | Every tool in `mise.toml`, to its newest version, and the project's [`[skills]`](/agents.html)                     |
| `mise/upgrade-cargo`, `-npm`  | The dependencies, new major versions included, with a manifest and a lockfile in the project's directory           |
| `mise/upgrade-go`             | The dependencies, in `go.mod` and `go.sum`, within their major version                                             |
| `mise/upgrade-bundler`, `-uv` | The lockfile, within the versions the manifest allows                                                              |
| `mise/upgrade-<name>`         | Each [`[deps.<name>.upgrade]`](/dev-tools/deps.html#upgrade) provider of the project                               |
| `mise/upgrade-github-actions` | The actions workflows use, when the project has [arbitre](/dev-tools/deps.html#github-actions): `mise use arbitre` |
| `mise/upgrade-docker`         | The images Dockerfiles and workflows use, by digest or a numeric tag                                               |

- A breaking package update, such as a new major version, gets a pull request of
  its own, so the others can merge without it.
- Releases have to be 7 days old, or as old as your
  [`minimum_release_age`](/configuration/settings.html#minimum_release_age)
  setting says. `go get` and a provider with a `run` command cannot hold a
  release back, so those two take the newest one. Cargo before 1.97 cannot
  either: it takes the newest one too, unless you set `minimum_release_age`,
  which it then reports as an error.
- An action or image that names a tag moves to the new tag, and one that names a
  commit or digest to the new commit or digest. Nothing gets pinned that was not.

`mise upgrade --pr --dry-run` lists the pull requests a run would open.
[Groups](#split-updates-into-groups) in `mise.toml` replace these. Later runs
update the same pull requests, close one once there is nothing left to update in
it, and leave one alone if someone pushes their own commits to it. Close one to
turn its versions down: the next one comes when something has a newer version. A
CI job can still [fix a pull request](#let-a-ci-job-fix-a-pull-request)
without stopping those updates.

The description lists the files changed and, where mise knows them, the old and
new versions. It also has a table of the packages whose versions moved in a
changed `Cargo.lock`, `uv.lock`, `Gemfile.lock`, `go.mod` or JavaScript
lockfile, so an update that touches only a lockfile still says what it updates.

- An action or image is shown by its version or tag, with the first characters of
  a digest, not by the commit the file names. The same update in several files is
  one row.
- New versions link to where you can read about them: the release on GitHub for an
  action, the package's page on crates.io, npm, PyPI, RubyGems or pkg.go.dev, and
  for a tool, its release notes where the backend knows them. A package from
  another registry or from Git has no link.

Pull requests made with the workflow's own token do not start CI. To have CI
run on them, store a fine-grained personal access token as a repository secret
and name it. A GitHub App's installation token expires after an hour, so it
cannot be stored this way: a workflow that publishes as an App has to create
one on each run, as
[`actions/create-github-app-token`](https://github.com/actions/create-github-app-token)
does.

```sh
mise generate github-action --upgrade-pr --token-secret UPGRADE_TOKEN --write
```

[Upgrade pull requests](/dev-tools/mise-lock.html#upgrade-pull-requests)
covers what the command commits, how it treats your commits, and the
permissions the workflow needs.

If you had an upgrade workflow before, replacing it with this one leaves its
pull request on the `mise/upgrade` branch open, and nothing updates it any more.
Keep the commits you need from it, then close it.

To run a task before a pull request is opened, pass `--task test`. The workflow
then keeps a single pull request, on the `mise/upgrade` branch, with every tool,
and with `--deps` the project's lockfiles too. With groups, each can name a task
of its own.

## Split updates into groups

When the pull requests above do not split the updates the way you want, describe
groups in `mise.toml`. They replace mise's own, and each opens a pull request on
`mise/upgrade-<group>`. A table without groups, such as `[upgrade_prs]` with
`automerge = true`, keeps mise's groups and sets that for all of them:

```toml
[settings]
experimental = true

[upgrade_prs]
minimum_release_age = "7d"
# Merge each pull request once the checks branch protection requires pass.
automerge = true

# Every tool, within the version each one asks for.
[upgrade_prs.groups.tools]
tools = ["*"]

# A new Node.js major, such as node = "24" becoming "26", on its own, which
# waits for review.
[upgrade_prs.groups.node-major]
tools = ["node"]
bump = true
automerge = false

# Every crate: new releases its requirement allows, and new requirements,
# each breaking one in a pull request of its own, which waits for review
# while the rest merge automatically. With the 7-day age above, this needs
# Cargo 1.97 or newer; with an older one, set minimum_release_age = "0s" here.
[upgrade_prs.groups.cargo]
cargo = ["*"]
bump = true
breaking = "separate"

[upgrade_prs.groups.actions]
github-actions = ["*"]
```

The actions group updates workflows with
[arbitre](/dev-tools/deps.html#github-actions), and relocks
`.github/workflows/actions.lock`, where the repository has one, with
`gh-actions-lock`. Add them to the project's tools so the workflow has them:
`mise use arbitre gh-actions-lock`.

The generated workflow runs `mise upgrade --pr` without `--bump` or `--deps`,
since each group says what it updates and how, and `--daily-group` runs some of
them every day. `mise upgrade --pr` refuses those flags once `mise.toml` has
groups, so a workflow with them, from `--task` or an older mise, fails until you
generate it again and commit the result. The generator refuses
`--task` with groups: give each group that needs the check `verify = "test"`
instead.

```sh
mise generate github-action --upgrade-pr --write
```

If the workflow used a token of its own, pass its secret again, or the new
workflow falls back to `GITHUB_TOKEN`:

```sh
mise generate github-action --upgrade-pr --token-secret UPGRADE_TOKEN --write
```

Preview the pull requests the groups would open with:

```sh
mise upgrade --pr --dry-run
```

[Pull request groups](/dev-tools/mise-lock.html#upgrade-pull-request-groups)
lists every key and how groups share tools and packages.

## Commit messages

Each pull request has one commit, whose message's first line is also the pull
request's title. It is a [conventional commit](https://www.conventionalcommits.org)
by default, `chore(deps):` and then what mise changed:

```text
chore(deps): upgrade node to 26.15.0
chore(deps): update serde to 1.0.200
chore(deps): update cargo dependencies
```

`commit_message` changes it, for every group or for one. It is a
[Tera](/templates.html) template with `summary` (what mise changed, starting in
lowercase), `group` (the group's name) and `breaking` (true in a breaking
update's own pull request):

```toml
[upgrade_prs]
commit_message = "build(deps): {{ summary }}"

[upgrade_prs.groups.cargo]
cargo = ["*"]
bump = true
breaking = "separate"
commit_message = "{% if breaking %}feat(deps)!{% else %}chore(deps){% endif %}: {{ summary }}"
```

For no prefix at all, use `commit_message = "{{ summary | capitalize }}"`. The
template has to render one line; mise checks every selected group's before
it runs any.

## Let a CI job fix a pull request

Some updates need a follow-up commit that the update itself cannot make:
regenerated code, a relocked file in another tool, or a fix an automated job
writes after CI fails. mise leaves a branch alone once it holds a commit mise
did not make, so a job that pushes to it would freeze the pull request.
Mark the job's commits as fixups instead, in either of two ways:

- End the commit message with a trailer naming the pull request's branch:

  ```text
  Relock generated files

  Mise-Upgrade-Fixup: mise/upgrade-cargo
  ```

- Or list the job's commit author under `[upgrade_prs]`, as Renovate's
  `gitIgnoredAuthors` does:

  ```toml
  [upgrade_prs]
  fixup_authors = ["123456+relock-bot[bot]@users.noreply.github.com"]
  ```

Fixups have to sit on top of mise's commit, each with a single parent. A
merge commit, or any commit that is not a fixup, still freezes the branch.
With fixups on the branch:

- A run whose update is the same as the one mise's commit makes (the same
  files with the same contents) leaves the branch, fixups included, as it is.
  A group's `verify` task still runs first, and has to pass.
- A run with an update to publish rebuilds the branch from the base without
  the fixups when the update is new or the base changed a file that mise's
  commit or a fixup changed. The job then has to push its fix again, as it
  would after Renovate rebases.
- A run with nothing to update leaves the branch as it is, even when the base
  changed one of those files. The pull request closes as stale only once every
  file mise's commit and the fixups changed is the same on the base.
- The [rebase box](#rebase-a-pull-request) replaces the fixups, as it does
  any other commit.
- With `automerge = true`, fixups count as commits besides mise's, so their
  pull request is left for review: a run that keeps them turns auto-merge off,
  and the run that replaces them with a new update turns it on again. Until a
  run sees them, auto-merge an earlier run turned on stays on, so a fixup can
  still be merged automatically once its checks pass.

Marking a commit as a fixup only lets mise replace it. The trailer and the
author email are not checked against who pushed the commit, so anyone who can
push to the branch can mark one, but they could already push anything there.
`fixup_authors` applies to the groups of `[upgrade_prs]`; the trailer works for
every `mise upgrade --pr` and `mise deps upgrade --pr` branch.

## Rebase a pull request

mise comments a box on each pull request it opens. Ticking it has the workflow
redo that pull request from the latest base branch, replacing any commits
pushed to its branch, also while it has merge conflicts. See
[Rebasing a pull request](/dev-tools/mise-lock.html#rebasing-upgrade-pull-requests).

## Coming from Renovate

| Renovate                                 | mise                                                                                                                                   |
| ---------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------- |
| `packageRules` with `groupName`          | A group under `[upgrade_prs.groups]`                                                                                                   |
| `matchPackageNames`                      | Globs under the provider's key, such as `cargo = ["serde*"]`, or `tools = [...]`                                                       |
| `matchSourceUrls`                        | `source_urls`, globs of the repositories a group's cargo packages come from                                                            |
| `matchManagers`                          | The provider key: `cargo`, `npm`, `go`, `bundler`, `uv`, `github-actions`, `docker`, a custom provider, or `tools`                     |
| `minimumReleaseAge`                      | `minimum_release_age`, for all groups or per group; `age_exclude` exempts crates, actions and images                                   |
| `rangeStrategy: "bump"`                  | `bump = true`                                                                                                                          |
| `rangeStrategy: "pin"`                   | `pin = true` (tools)                                                                                                                   |
| `vulnerabilityAlerts`                    | On by default for Cargo and npm: a release that fixes an advisory skips `minimum_release_age`, on the workflow's schedule              |
| Major updates in their own pull requests | `breaking = "separate"` for packages; a second group with `bump = true` for a tool                                                     |
| `ignoreDeps`                             | `exclude_tools` for tools, `exclude_packages` for actions and images                                                                   |
| `ignorePaths`                            | `exclude_paths` (Docker)                                                                                                               |
| `lockFileMaintenance`                    | A group without `bump` that takes a provider whole, such as `cargo = ["*"]`                                                            |
| `schedule`                               | The workflow's `cron`, and `--daily-group` for groups that run more often                                                              |
| `commitMessagePrefix`, `semanticCommits` | `commit_message`, such as `"chore(deps): {{ summary }}"` (the default)                                                                 |
| `postUpgradeTasks`                       | `verify`, a task that must pass before the pull request is opened; it checks the update and cannot add files                           |
| `automerge`                              | `automerge = true`, for all groups or per group, turns on GitHub auto-merge; a split-off breaking update is never merged automatically |
| The rebase checkbox                      | The rebase box mise comments on each pull request                                                                                      |
| Closing a pull request to ignore it      | Closing it: [no run opens another](/dev-tools/mise-lock.html) until something in it has a newer version                                |
| `gitIgnoredAuthors`                      | `fixup_authors`, or a `Mise-Upgrade-Fixup: <branch>` trailer; see [fixups](#let-a-ci-job-fix-a-pull-request)                           |
| Custom managers (`regexManagers`)        | A [`[deps.<name>.upgrade]`](/dev-tools/deps.html#upgrade) provider, named in a group like any other                                    |

## Coming from Dependabot

| Dependabot                      | mise                                                          |
| ------------------------------- | ------------------------------------------------------------- |
| `package-ecosystem`             | The provider key of a group, such as `npm = ["*"]`            |
| `directory`                     | `dir`, the directory a group runs in                          |
| `schedule.interval`             | The workflow's `cron`                                         |
| `groups`                        | Groups under `[upgrade_prs.groups]`                           |
| `ignore`                        | `exclude_tools`, or `exclude_packages` for actions and images |
| `cooldown`                      | `minimum_release_age`                                         |
| `versioning-strategy: increase` | `bump = true`                                                 |
| `commit-message.prefix`         | `commit_message`, such as `"chore(deps): {{ summary }}"`      |
| `[dependabot skip]` in a commit | A `Mise-Upgrade-Fixup: <branch>` trailer                      |

## What it does not do

- It opens pull requests on GitHub (github.com or GitHub Enterprise Server)
  only.
- `automerge = true` turns on GitHub's auto-merge, which merges
  the pull request once the checks your branch protection requires pass. The
  repository needs "Allow auto-merge" on, and the token needs to be allowed to
  merge. GitHub won't turn auto-merge on for a pull request that can already
  merge; mise merges that one itself. In a repository whose branch protection
  requires no checks, that is at once, so make the CI checks required for the
  pull request to wait for them.
- Removing `automerge = true`, or setting `automerge = false` for a group, does
  not turn auto-merge off for a pull request that already has it, because
  someone may have turned it on by hand. Turn it off on the pull request to hold
  that one for review.
- There is no dependency dashboard: `mise upgrade --pr --dry-run --json` lists
  what each group would open.
