---
description: "Keep tools, lockfiles and project dependencies current with pull requests that mise opens itself, in place of Renovate or Dependabot."
---

# Automated update pull requests <Badge type="warning" text="experimental" />

`mise upgrade --pr` upgrades a project's tools and dependencies and opens
GitHub pull requests with the result. Run on a schedule, it does the job of
Renovate or Dependabot for everything a `mise.toml` project depends on, with
the policy in `mise.toml` and the work done by a GitHub Actions workflow in
your own repository.

::: warning Experimental
Update pull requests are experimental. Enable them with `experimental = true`
under `[settings]`, or with `MISE_EXPERIMENTAL=1`. The configuration and the
generated workflow can change between releases.
:::

## Quick start

Generate the workflow, review it, and commit it:

```sh
mise settings experimental=true
mise generate github-action --upgrade-pr --write
```

This writes `.github/workflows/mise-upgrade.yml`, which runs `mise upgrade --pr`
every Monday and on manual dispatch. No other configuration is needed. It opens
one pull request for each of these that the project has:

| Pull request                  | What it updates                                                                                                    |
| ----------------------------- | ------------------------------------------------------------------------------------------------------------------ |
| `mise/upgrade-tools`          | Every tool in `mise.toml`, to its newest version, and the project's [`[skills]`](/agents.html), even with no tools |
| `mise/upgrade-cargo`, `-npm`  | Dependencies, including new major versions, when a manifest and lockfile exist in the project directory            |
| `mise/upgrade-go`             | Dependencies in `go.mod` and `go.sum`, within their major version                                                  |
| `mise/upgrade-bundler`, `-uv` | The lockfile, within the versions the manifest allows                                                              |
| `mise/upgrade-<name>`         | Each [`[deps.<name>.upgrade]`](/dev-tools/deps.html#upgrade) provider of the project                               |
| `mise/upgrade-github-actions` | Actions in workflows, when the project has [arbitre](/dev-tools/deps.html#github-actions): `mise use arbitre`      |
| `mise/upgrade-docker`         | Images in Dockerfiles and workflows, by digest or numeric tag                                                      |

With these built-in groups:

- Each breaking package update, such as a new major version, gets a pull
  request of its own so the remaining updates can merge without it.
- Releases must be at least 7 days old, or as old as your
  [`minimum_release_age`](/configuration/settings.html#minimum_release_age)
  setting says. `go get` and custom providers with a `run` command run without
  mise's release-age filter (`go get` takes the newest release, while a custom
  `run` command chooses its own versions). Cargo before 1.97 cannot hold back
  releases either: it takes the newest release with a warning unless you set
  `minimum_release_age` explicitly, which it then reports as an error.
- An action or Docker image that names a tag moves to the new tag, and one that
  names a commit or digest moves to the new commit or digest. Nothing gets
  pinned that was not already pinned.

Preview the pull requests a run opens without pushing anything:

```sh
mise upgrade --pr --dry-run
mise upgrade --pr --dry-run --json
```

In your repository settings, allow GitHub Actions to create pull requests
(Settings → Actions → General → Workflow permissions). To have CI run on the
opened pull requests, configure a [publishing token](#tokens-and-permissions).

### Example pull request

A tools update on `mise/upgrade-tools` opens a pull request titled
`chore(deps): upgrade 2 tools (node, ruff)` with a description like:

```md
| Tool | From    | To      | Release notes                                                   |
| ---- | ------- | ------- | --------------------------------------------------------------- |
| node | 24.10.0 | 24.11.0 | [24.11.0](https://github.com/nodejs/node/releases/tag/v24.11.0) |
| ruff | 0.14.0  | 0.14.2  | [0.14.2](https://github.com/astral-sh/ruff/releases/tag/0.14.2) |

### Files

- `mise.lock`

Opened by `mise upgrade --pr`. A later run replaces this branch and description.
```

When an upgrade resolves a known vulnerability or changes a package lockfile,
mise adds sections for fixed advisories and moved package versions, and
comments a [rebase checkbox](#rebase-a-pull-request) on the pull request.

### Generated workflow

`mise generate github-action --upgrade-pr --write` writes:

```yaml [.github/workflows/mise-upgrade.yml]
name: mise-upgrade

on:
  workflow_dispatch:
  schedule:
    - cron: "0 6 * * 1"
  # Someone ticked the rebase box mise commented on an upgrade pull request.
  # A comment starts this even while the pull request has merge conflicts.
  issue_comment:
    types: [edited]

permissions: {}

concurrency:
  # A comment edit that asks for no rebase gets a group of its own, so it
  # cannot replace a rebase that is waiting.
  group: >-
    ${{ github.workflow }}-${{ github.event_name != 'issue_comment' && 'schedule' ||
    github.event.comment.user.id == github.event.issue.user.id &&
    contains(github.event.comment.body, '- [x] <!-- mise rebase -->') &&
    !contains(github.event.changes.body.from, '- [x] <!-- mise rebase -->') && github.event.issue.number ||
    github.run_id }}
  cancel-in-progress: false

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
      # A rebase starts from the base branch of an upgrade pull request from
      # this repository, which the comment event does not name. Whoever opens a
      # pull request picks its base, whose mise.toml runs here with the
      # publishing token, so only the default branch is accepted.
      - id: rebase
        if: github.event_name == 'issue_comment'
        run: |
          set -o pipefail
          base=$(curl -fsSL -H "Authorization: Bearer $TOKEN" "$GITHUB_API_URL/repos/$GITHUB_REPOSITORY/pulls/$NUMBER" |
            jq -er 'select(.head.repo.full_name == env.GITHUB_REPOSITORY and (.head.ref | startswith(env.BRANCH)) and
              .base.ref == .base.repo.default_branch) | .base.ref') || {
            echo "::error::#$NUMBER is not an upgrade pull request from this repository to its default branch, so it was not rebased"
            exit 1
          }
          echo "base=$base" >>"$GITHUB_OUTPUT"
        env:
          TOKEN: ${{ github.token }}
          NUMBER: ${{ github.event.issue.number }}
          BRANCH: 'mise/upgrade-'
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
        with:
          ref: ${{ steps.rebase.outputs.base }}
          persist-credentials: false
      - uses: jdx/mise-action@138657d3802327733c2c415677eb495ff96a46ca # v5.6.0
      - run: |
          if [ -n "$REBASE" ]; then
            set -- --pr-rebase "$REBASE"
          fi
          exec mise upgrade --pr "$@"
        env:
          MISE_EXPERIMENTAL: 1
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
          REBASE: ${{ github.event.issue.number }}
```

Pass `--daily-group` (repeatable, or comma-separated) to run selected groups on
the other days of the week as well, and `--name` to pick a different workflow
filename:

```sh
mise generate github-action --upgrade-pr --daily-group 'aube,cargo-jdx' --token-secret UPGRADE_TOKEN --write
```

## Why mise

- Tool upgrades rewrite `mise.lock` the way `mise lock` does, with download
  URLs, checksums, and provenance for every platform the lockfile covers. An
  external bot that edits `mise.toml` or `mise.lock` from outside cannot.
- One run updates both tools and the
  [project dependencies](/dev-tools/deps.html#upgrade) mise knows: Cargo, npm,
  Go modules, Bundler, uv, GitHub Actions, Docker images, and any ecosystem you
  add with [`[deps.<name>.upgrade]`](/dev-tools/deps.html#upgrade).
- Grouping rules, release-age cooldowns, auto-merge, and verification tasks
  live in `mise.toml` next to the tools they describe.
- Everything runs in a GitHub Actions workflow in your repository with the
  token you supply. No hosted app reads your code or holds credentials for it.
- Built-in [release-age cooldowns](#release-age) hold back newly published
  releases for both tools and dependencies, with per-group and per-package
  exceptions.

## Tokens and permissions {#tokens-and-permissions}

GitHub does not start workflows for pushes or pull requests created with the
workflow's built-in `GITHUB_TOKEN`, and `GITHUB_TOKEN` cannot push changes to
`.github/workflows/`. To have CI run on update pull requests (or to update
GitHub Actions workflows), publish with a fine-grained personal access token or
a GitHub App.

Grant the publishing token (the token passed to mise as `GITHUB_TOKEN`) these
permissions:

- `contents: write` to push update branches
- `pull-requests: write` to open, update, comment on, and close pull requests
- `workflows: write` if any group updates files under `.github/workflows/`
- `packages: read` if a Docker group checks release ages for `ghcr.io` images
  (mise reads package creation dates with the token it runs with; adding
  `packages: read` to the workflow job's `permissions` only applies when mise
  uses the workflow's own `GITHUB_TOKEN`)

### Fine-grained personal access token

Store the token as a repository secret and pass its name with `--token-secret`:

```sh
mise generate github-action --upgrade-pr --token-secret UPGRADE_TOKEN --write
```

The generated workflow passes that secret to mise as `GITHUB_TOKEN` and checks
out with `persist-credentials: false`, so git pushes with the secret instead of
the workflow's own token.

### GitHub App

A GitHub App installation token expires after an hour, so it cannot be stored
as a static secret. Mint one on each run with
[`actions/create-github-app-token`](https://github.com/actions/create-github-app-token),
keep `persist-credentials: false` on `actions/checkout`, and pass the token to
`mise upgrade --pr`:

```yaml
- id: app
  uses: actions/create-github-app-token@v3
  with:
    client-id: ${{ vars.UPGRADE_APP_CLIENT_ID }}
    private-key: ${{ secrets.UPGRADE_APP_PRIVATE_KEY }}
    permission-contents: write
    permission-pull-requests: write
    # Add permission-workflows: write if any group updates .github/workflows/.
    # Add permission-packages: read if a Docker group checks ghcr.io release ages.
- run: |
    if [ -n "$REBASE" ]; then
      set -- --pr-rebase "$REBASE"
    fi
    exec mise upgrade --pr "$@"
  env:
    MISE_EXPERIMENTAL: 1
    GITHUB_TOKEN: ${{ steps.app.outputs.token }}
    REBASE: ${{ github.event.issue.number }}
```

### Local runs, GitHub Enterprise Server, and read-only tokens

When you run `mise upgrade --pr` locally, GitHub API calls use the token mise
finds the [usual way](/dev-tools/github-tokens.html), such as `GITHUB_TOKEN`.
Git pushes with its own credentials and falls back to that token on
`github.com`. The `origin` remote names the repository, and every push URL on
`origin` must point to that same repository. Any host other than `github.com`
is treated as GitHub Enterprise Server and needs git credentials of its own.

When updating project dependencies or running `[upgrade_prs]` or built-in
groups, mise removes GitHub token variables from the environment of package
managers and verification tasks (tool-only single-PR runs with `--pr-verify`
keep the environment's tokens). Child tools that still need read-only GitHub
access during planning or updating need a separate read-only credential:

- If your repository tracks `.github/workflows/actions.lock`, sign `gh` in with
  the workflow's read-only <code v-pre>${{ github.token }}</code> before running
  `mise upgrade --pr` so `gh-actions-lock` can read action metadata.
- For private package registries, supply a separate read-only credential that
  is not one of the stripped GitHub token variables.

## Split updates into groups {#split-updates-into-groups}

When the built-in groups do not split updates the way you want, define groups
under `[upgrade_prs]` in `mise.toml`. Custom groups replace mise's built-in
groups, and each opens a pull request on `mise/upgrade-<group>`. A
`[upgrade_prs]` table without `[upgrade_prs.groups]`, such as setting only
`automerge = true` or `minimum_release_age = "14d"`, keeps the built-in groups
and applies those settings to them (`go` and custom `run` providers still get
`minimum_release_age = "0s"`, since they cannot hold releases back).

```toml [mise.toml]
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
bump = true
breaking = "separate"

# Tools declared in benchmarks/mise.toml, pinned to exact versions.
[upgrade_prs.groups.benchmarks]
dir = "benchmarks"
tools = ["*"]
pin = true
```

Custom `github-actions` and `docker` groups pin actions to commit SHAs with
version comments and Docker images to digests, just as
`mise deps upgrade github-actions` and `mise deps upgrade docker` do. The
`actions` group uses [arbitre](/dev-tools/deps.html#github-actions), and
relocks `.github/workflows/actions.lock` with `gh-actions-lock` when the
repository tracks one. Add them to the project's tools so the workflow has
them: `mise use arbitre gh-actions-lock`.

Run specific groups by glob, or preview all groups:

```sh
mise upgrade --pr --group 'cargo*'
mise upgrade --pr --dry-run
mise upgrade --pr --dry-run --json
```

Once `mise.toml` defines `[upgrade_prs.groups]`, `mise upgrade --pr` refuses
flags that groups configure themselves (`--bump`, `--deps`, `--exclude`,
`--minimum-release-age`, `--pr-branch`, `--pr-title`, `--pr-verify`, or tool
names). If you previously generated a workflow with `--task` or an older mise
version, regenerate and commit it:

```sh
mise generate github-action --upgrade-pr --token-secret UPGRADE_TOKEN --write
```

### Top-level `[upgrade_prs]` keys

| Key                   | Type     | Default                                         | What it does                                                                                           |
| --------------------- | -------- | ----------------------------------------------- | ------------------------------------------------------------------------------------------------------ |
| `minimum_release_age` | string   |                                                 | Minimum release age (such as `"7d"`) or cutoff date for every group that does not set its own          |
| `branch_prefix`       | string   | `"mise/upgrade-"`                               | Prefix for every group's branch name; the group name follows it                                        |
| `commit_message`      | string   | <code v-pre>"chore(deps): {{ summary }}"</code> | [Tera](/templates.html) template for each group's commit subject and PR title                          |
| `fixup_authors`       | string[] | `[]`                                            | Commit author emails treated as [fixups](#let-a-ci-job-fix-a-pull-request), matched case-insensitively |
| `automerge`           | bool     | `false`                                         | Turn on [GitHub auto-merge](#auto-merge) for every group that does not set its own `automerge`         |
| `groups`              | table    | `{}`                                            | Named groups under `[upgrade_prs.groups.<name>]`, matched in the order written                         |

### Group keys

Each `[upgrade_prs.groups.<name>]` table accepts these keys. A group name may
contain letters and digits with a single `.`, `_`, or `-` between them.

| Key                   | What it does                                                                                                                                                                                                  |
| --------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `tools`               | Globs of tools the group upgrades, as named in `[tools]`                                                                                                                                                      |
| `exclude_tools`       | Globs of tools this group leaves to a later group                                                                                                                                                             |
| `<provider>`          | Globs of that provider's packages, such as `cargo = ["serde*"]`, `npm = ["*"]`, `go`, `bundler`, `uv`, `github-actions`, `docker`, or a custom `[deps.<name>.upgrade]` provider                               |
| `bump`                | Upgrade past configured ranges, as `mise upgrade --bump` does for tools and `mise deps upgrade --bump` does for `cargo`, `npm`, `docker`, `github-actions`, and `plan` providers                              |
| `pin`                 | Write the exact resolved version for each tool; implies `bump` for tools                                                                                                                                      |
| `breaking`            | `"together"` (default) or `"separate"` to open a dedicated pull request for each breaking package update                                                                                                      |
| `dir`                 | Run the group in this directory, relative to the project of the config declaring `[upgrade_prs]`; its tools are those that directory's config declares                                                        |
| `minimum_release_age` | Overrides `upgrade_prs.minimum_release_age` and, for tools, the `minimum_release_age` setting; a tool's own `minimum_release_age` option still wins                                                           |
| `age_exclude`         | Crates, GitHub Actions repositories, or Docker images exempt from `minimum_release_age`                                                                                                                       |
| `exclude_paths`       | Project-relative files or directories the `docker` provider skips                                                                                                                                             |
| `exclude_packages`    | GitHub Actions, reusable workflows, or Docker images (`name` or `name:tag`) left untouched; they do not fall through to a later group, and an excluded action is skipped by every group in the same directory |
| `source_urls`         | Globs of repository URLs that `cargo` packages must come from, such as `["https://github.com/jdx/*"]`, read via `cargo metadata`                                                                              |
| `verify`              | Task to run after upgrading (as `--pr-verify`, without GitHub token variables); the group opens no pull request if it fails                                                                                   |
| `commit_message`      | Overrides `upgrade_prs.commit_message` for this group                                                                                                                                                         |
| `automerge`           | Overrides `upgrade_prs.automerge` for this group; split-off breaking updates still wait for review                                                                                                            |

### How groups match tools and packages

Groups are matched in the order they appear in `mise.toml`:

- A package belongs to the first group whose globs match it, so a catch-all
  group such as `cargo = ["*"]` takes only what earlier groups left. Running a
  subset with `--group` still respects earlier groups' claims, so
  `mise upgrade --pr --group cargo` does not pull in crates claimed by an
  earlier group.
- Tools are matched twice: once among groups with `bump` or `pin`, and once
  among groups without. One tool can therefore belong to a group that refreshes
  it within its requirement (`mise.lock`) and another that raises the
  requirement itself (`mise.toml`), each opening its own pull request. The
  `bump` group then proposes only requirement changes and stays quiet while the
  requirement already allows the latest version. Without a non-bump group for
  that tool, the `bump` group does both. A group with `pin = true` writes the
  exact resolved version into the requirement, so it always takes newer
  versions. `exclude_tools` leaves tools for a later group.
- `[skills]` move with the first group that takes a tool, or the first group
  that lists `tools` when none matches a tool. When groups run across
  directories, each skill moves in one pull request only.
- The closest project config file with an `[upgrade_prs]` table is used,
  including for a group's `dir`, even when that subdirectory has a table of its
  own. Global config cannot declare groups.
- If a group fails, mise reports the error, runs the remaining groups, and
  exits non-zero at the end.

#### Provider matching

Any group key other than the built-in keys above names a dependency provider
and lists globs of package names:

- `cargo` and `npm` match manifest requirements (`cargo` packages also include
  crates present only in `Cargo.lock`). `go` matches modules required by
  `go.mod`, `bundler` matches gems in `Gemfile.lock`, `docker` matches image
  names, and `github-actions` and custom `plan` providers match packages with
  an available update.
- `uv` and custom providers with a `run` command update their files as a whole,
  so a group must take them with `["*"]` and cannot combine them with
  `bump = true`.
- Without `bump`, the first group taking all of a provider's packages refreshes
  the lockfile as `mise deps upgrade` does. A partial subset updates only those
  packages for `cargo`, `bundler`, `go`, `github-actions`, `docker`, and `plan`
  providers; `npm` refreshes its lockfile whole and requires `bump = true` for
  a subset.
- A `cargo` or `npm` group with `bump = true` raises requirements where a newer
  release needs it and also refreshes within existing requirements (`cargo`
  refreshes each crate the group takes; `npm` refreshes the lockfile when the
  group takes every npm package).
- A custom `plan` provider plans again after the group's tool upgrade when
  applying, commits what it applied then, and applies only the packages the
  group planned (respecting `breaking = "separate"`).

#### Matching Cargo packages by repository

With `source_urls`, a group takes only the `cargo` packages whose crate
declares a matching `repository` URL, in addition to its `cargo` globs. This
lets one group track every crate an organization publishes without listing them
individually:

```toml [mise.toml]
[upgrade_prs.groups.jdx]
cargo = ["*"]
source_urls = ["https://github.com/jdx/*"]
bump = true
minimum_release_age = "0s"
```

mise reads repository URLs with `cargo metadata --locked --all-features` (which
downloads any uncached crates). Matching ignores case, a `git+` prefix, a
`.git` suffix, and a trailing `/`. A crate locked from multiple repositories
matches only when every one matches. `source_urls` applies only to `cargo`.

#### Breaking updates

With `breaking = "separate"`, each package update that its provider marks as
breaking (such as a new major Cargo or npm requirement) opens its own pull
request on `<branch_prefix><group>--<provider>/<package>`. Names that git does
not allow directly in a branch, such as `@types/node`, are sanitized with `-`
and a short hash (`npm/types-node-<hash>`). Tools are never split because
determining whether a tool version is breaking belongs to each tool's backend,
not a version-number rule.

Each run also inspects open pull requests on the group's `--` branches that the
current plan no longer includes (because the update landed, stopped being
breaking, moved to another group, or `breaking` changed):

- A pull request carrying commits besides mise's own commit for that group and
  its fixups stays open.
- One whose update has landed closes.
- Before it lands, a split pull request closes only when another pull request
  of the same group published its breaking update (or every update it makes,
  for a split without breaking updates) in the same run, from and to the same
  versions. Fixups on top keep it open until their files match the base branch.
- An update held back by `minimum_release_age`, or moved to another group,
  stays open until it lands.

## Release age {#release-age}

Release-age cooldowns hold back newly published releases until they reach the
configured age (such as `"7d"`) or predate an absolute cutoff date:

1. A tool's own `minimum_release_age` option in `[tools]` always wins over a
   group's age.
2. `[upgrade_prs.groups.<name>].minimum_release_age` overrides the top-level
   value for that group.
3. `[upgrade_prs].minimum_release_age` applies to every group that does not set
   its own.
4. For built-in groups when `[upgrade_prs].minimum_release_age` is unset, mise
   uses the [`minimum_release_age`](/configuration/settings.html#minimum_release_age)
   setting, or `"7d"` when that is unset.

In [safe mode](/security.html#safe-mode), a project-configured
`minimum_release_age` shorter than the operator's setting is ignored with a
warning. Use `age_exclude` on a group to exempt specific crates, GitHub Actions
repositories, or Docker images from the cooldown.

Some package managers have constraints on release-age filtering:

- `go` (`go get`) and custom `[deps.<name>.upgrade]` providers using `run`
  cannot hold back releases. Built-in groups set `minimum_release_age = "0s"`
  for them automatically; in custom groups, set `minimum_release_age = "0s"` on
  the group that takes them. In [single-PR mode](#single-pull-request), passing
  `--minimum-release-age` with `--deps` stops the run when the project contains
  one of these providers (for Go, a `go.mod` and `go.sum`).
- `cargo` enforces a release age starting with Cargo 1.97. In built-in groups
  without an explicit `minimum_release_age`, older Cargo takes the newest
  release with a warning. With an explicit `minimum_release_age` (including in
  custom groups), older Cargo reports an error; set
  `minimum_release_age = "0s"` on Cargo groups instead.
- `bundler` requires a Bundler version that supports `bundle lock --cooldown`
  (rounded up to whole days).
- `docker` checks Docker Hub tag push times and GitHub Container Registry
  package creation times; if a date cannot be verified, the update is deferred.

### Security fixes do not wait {#security-fixes}

When [OSV.dev](https://osv.dev) lists an advisory for a version in `Cargo.lock`
or a JavaScript lockfile, the release that fixes it is taken at any age. Later
releases still wait. A fix that has an advisory of its own, one the locked
version does not have, waits too, unless a later release fixes both. If the
lookup fails, mise warns and every release waits.

mise sends OSV.dev the names and versions of the locked packages that come from
public registries, and no others. An npm package with a scope can be private, so
mise first asks the npm registry, without a token, whether anyone can see it.
If [`url_replacements`](/configuration/settings.html#url_replacements) sends
these lookups to a mirror, its answers decide which releases skip the wait.

## Pull request lifecycle {#pull-request-lifecycle}

Each group runs from the checkout as it was, restores the working tree
afterwards, and leaves replaced tool versions installed. The working tree must
have no uncommitted changes to tracked files and no untracked config files or
lockfiles.

### Descriptions and links

Each pull request description lists the files changed and, where mise knows
them, the old and new versions:

- Tools show a table of old and new versions, links to release notes when the
  backend provides them, and any advisories [`mise audit`](/cli/audit.html)
  reports for the old version but not the new one.
- Packages in a lockfile list the advisories from [OSV.dev](https://osv.dev)
  that affect only the old version.
- Lockfile updates (`Cargo.lock`, `uv.lock`, `Gemfile.lock`, `go.mod`, and
  JavaScript lockfiles) include a table of packages whose versions moved, so an
  update touching only a lockfile still shows what changed.
- GitHub Actions and Docker images are shown by version or tag (with the first
  characters of a digest), not raw commit SHAs. The same update across multiple
  files is collapsed into one row.
- New versions link to release pages on GitHub for actions, package pages on
  crates.io, npm, PyPI, RubyGems, or pkg.go.dev, and release notes for tools
  where the backend knows them. Packages from other registries or Git sources
  have no link.

### Updating and closing stale pull requests

- A later run that finds an open pull request from the same branch to the same
  base force-pushes the branch and replaces the title and description instead
  of opening a duplicate. If someone else opened a pull request from that
  branch, mise keeps their title and description.
- When a run changes nothing and every file mise's commit changed is already
  identical on the base branch, mise closes the pull request it opened and
  comments why. A narrower run (such as naming a single tool) or a pull request
  carrying commits the base lacks stays open. If
  [fixups](#let-a-ci-job-fix-a-pull-request) are on the branch, the files they
  changed must also match the base before the pull request closes.

### Closed pull requests stay closed {#closed-pull-requests}

Close a pull request you do not want, and no subsequent run opens another for
the same target versions. The next pull request arrives once a newer version of
something in the group is available, and includes everything the run updates.
Reopen the closed pull request if you decide to take its updates after all.

mise records the updates in a hidden HTML comment inside the pull request
description, so a closed pull request whose description was deleted does not
suppress future runs. Neither does one carrying commits that are neither mise's
nor [fixups](#let-a-ci-job-fix-a-pull-request), or one with more than 4,000
updates (where the description has no room to record them).

### Protecting your commits

mise marks its own commit with `Mise-Upgrade-Branch` and `Mise-Upgrade-Tree`
trailers. If the branch tip is not that commit, for example because you pushed
a fix or amended the commit with different files, mise warns and leaves the
branch and pull request alone. An amend that changes only the commit message
keeps mise's tree, so the next run replaces it.

Closing the pull request does not unfreeze the branch: keep any commits you
need elsewhere, then delete the branch (or tick its
[rebase box](#rebase-a-pull-request)) to let mise update it again. The push
uses a lease on the tip mise inspected, so a commit pushed during a run is
never overwritten either.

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
- A breaking update split off by `breaking = "separate"` never has auto-merge
  enabled.
- [Fixup commits](#let-a-ci-job-fix-a-pull-request) count as commits besides
  mise's, so a run that keeps them turns auto-merge off until a new update
  replaces them.
- Removing `automerge = true` or setting `automerge = false` does not turn
  auto-merge off on a pull request that already has it, because someone may
  have enabled it manually. Turn it off on the pull request to hold it for
  review.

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
`breaking` (`true` in a split-off breaking pull request):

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

Fixups must sit on top of mise's commit, each with a single parent. A merge
commit, or any commit that is not a fixup, still freezes the branch. With
fixups on the branch:

- A run whose update matches mise's commit (the same files with the same
  contents) leaves the branch, fixups included, as it is. A group's `verify`
  task still runs first and must pass.
- A run with an update to publish rebuilds the branch from the base without
  the fixups when the update is new or the base changed a file that mise's
  commit or a fixup changed. The job then pushes its fix again, as it does
  after Renovate rebases.
- A run with nothing to update leaves the branch as it is, even when the base
  changed one of those files. The pull request closes as stale only once every
  file mise's commit and the fixups changed matches the base.
- The [rebase box](#rebase-a-pull-request) replaces the fixups, just like any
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
author (which only that author and people with write access can edit). It
checks out the pull request's base branch, never the pull request itself, and
runs `mise upgrade --pr --pr-rebase <number>`.

The pull request must target the repository's default branch. Because the job
installs tools from the base branch's `mise.toml` while holding the publishing
token, the workflow rejects any other base branch. The default generated
workflow also checks that the head branch starts with `mise/upgrade-` (or your
configured `branch_prefix`), so a single-PR pull request on `mise/upgrade`
requires the `--task` workflow (which matches `mise/upgrade` exactly) or a
local rerun with the original flags. To rebase locally, keep those flags and add
`--pr-rebase <number>`, for example `mise upgrade --bump --pr --pr-rebase 123`.

Before planning anything, mise verifies that the pull request is open, on a
branch of this repository, opened by mise, with the box ticked in a comment by
its author, and that the checkout is at the latest commit of its base branch.
It then redoes only that pull request: with `[upgrade_prs]`, it plans the
owning group and publishes only that branch. Commits someone else pushed to the
branch are replaced, so save any you need on another branch before ticking the
box. When nothing is left to update, existing commits stay as they are.

Publishing unticks the box. A run that publishes nothing, or fails after the
check, unticks it too so ticking it again retries. A run interrupted before
finishing can leave the box ticked: untick it and tick it again.

The box lives in a comment rather than the pull request description because
GitHub does not run `pull_request` workflows while a pull request has merge
conflicts and blocks `pull_request_target` in public repositories by default,
whereas `issue_comment` always runs from the default branch. Because the
comment must come from the account that opened the pull request, if you later
change the workflow's publishing token, delete the descriptions of existing open
pull requests, close them, and let the next run open new ones (and delete any
branches carrying non-mise commits after moving what you need).

## Single pull request and single-provider runs {#single-pull-request}

When you pass flags that say what to upgrade (such as `--bump`, `--deps`,
`--vulnerable`, `--exclude`, `--pr-verify`, `--pr-branch`, or tool names) in a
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
  PR mode; unset `UV_CONFIG_FILE` so uv reads project config.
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
`--deps` to include lockfile refreshes). If you later replace a single-PR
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

## Security {#security}

Run `mise upgrade --pr` only in trusted projects and in a dedicated checkout:

- Package managers and `verify` tasks execute project and dependency code on
  the runner.
- mise strips GitHub token environment variables from package managers and from
  verification tasks when updating project dependencies or running groups
  (tool-only single-PR runs with `--pr-verify` keep the environment's tokens).
- When updating project dependencies, mise disables Git hooks while publishing.
- Check out with `persist-credentials: false` in GitHub Actions so resolvers
  and verification tasks cannot read a persisted checkout credential. The
  generated workflow sets this automatically except for tool-only `--task`
  workflows without `--deps` or `--token-secret`; add it yourself there,
  including when publishing with a GitHub App token.
- If a resolver modifies a tracked file outside the proposed commit, mise
  refuses to run verification on that checkout. If a task moves Git `HEAD`,
  mise stops and leaves the checkout for inspection.

## Coming from Renovate

To switch a repository from Renovate:

1. Generate the workflow with `mise generate github-action --upgrade-pr --token-secret UPGRADE_TOKEN --write` (or set up a [GitHub App token](#github-app)) and allow GitHub Actions to create pull requests in repository settings.
2. Translate any custom grouping, release-age, or auto-merge rules from `renovate.json` into `[upgrade_prs]` in `mise.toml` using the mapping below, then preview what mise opens with `mise upgrade --pr --dry-run`.
3. Merge the workflow and `mise.toml` changes, then trigger the workflow manually from the Actions tab to confirm it opens pull requests and starts CI.
4. Remove `renovate.json` and disable or uninstall the Renovate app once the mise workflow is running cleanly.

| Renovate                                 | mise                                                                                                                                   |
| ---------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------- |
| `packageRules` with `groupName`          | A group under `[upgrade_prs.groups]`                                                                                                   |
| `matchPackageNames`                      | Globs under the provider's key, such as `cargo = ["serde*"]`, or `tools = [...]`                                                       |
| `matchSourceUrls`                        | `source_urls`, globs of the repositories a group's cargo packages come from                                                            |
| `matchManagers`                          | The provider key: `cargo`, `npm`, `go`, `bundler`, `uv`, `github-actions`, `docker`, a custom provider, or `tools`                     |
| `minimumReleaseAge`                      | `minimum_release_age`, for all groups or per group; `age_exclude` exempts crates, actions, and images                                  |
| `vulnerabilityAlerts`                    | On by default for Cargo and npm: [a fix skips the release age](#security-fixes), on the workflow's schedule                            |
| `rangeStrategy: "bump"`                  | `bump = true`                                                                                                                          |
| `rangeStrategy: "pin"`                   | `pin = true` (tools)                                                                                                                   |
| Major updates in their own pull requests | `breaking = "separate"` for packages; a second group with `bump = true` for a tool                                                     |
| `ignoreDeps`                             | `exclude_tools` for tools, `exclude_packages` for actions and images                                                                   |
| `ignorePaths`                            | `exclude_paths` (Docker)                                                                                                               |
| `lockFileMaintenance`                    | A group without `bump` that takes a provider whole, such as `cargo = ["*"]`                                                            |
| `branchPrefix`                           | `branch_prefix` under `[upgrade_prs]` (default `"mise/upgrade-"`)                                                                      |
| `schedule`                               | The workflow's `cron`, and `--daily-group` for groups that run more often                                                              |
| `commitMessagePrefix`, `semanticCommits` | `commit_message`, such as <code v-pre>"chore(deps): {{ summary }}"</code> (the default)                                                |
| `postUpgradeTasks`                       | `verify`, a task that must pass before the pull request is opened; it checks the update and cannot add files                           |
| `automerge`                              | `automerge = true`, for all groups or per group, turns on GitHub auto-merge; a split-off breaking update is never merged automatically |
| The rebase checkbox                      | The [rebase box](#rebase-a-pull-request) mise comments on each pull request                                                            |
| Closing a pull request to ignore it      | Closing it: [no run opens another](#closed-pull-requests) until something in it has a newer version                                    |
| `gitIgnoredAuthors`                      | `fixup_authors`, or a `Mise-Upgrade-Fixup: <branch>` trailer; see [fixups](#let-a-ci-job-fix-a-pull-request)                           |
| Custom managers (`regexManagers`)        | A [`[deps.<name>.upgrade]`](/dev-tools/deps.html#upgrade) provider, named in a group like any other                                    |

## Coming from Dependabot

| Dependabot                      | mise                                                                                         |
| ------------------------------- | -------------------------------------------------------------------------------------------- |
| `package-ecosystem`             | The provider key of a group, such as `npm = ["*"]`                                           |
| `directory`                     | `dir`, the directory a group runs in                                                         |
| `schedule.interval`             | The workflow's `cron`                                                                        |
| `groups`                        | Groups under `[upgrade_prs.groups]`                                                          |
| `ignore`                        | `exclude_tools`, or `exclude_packages` for actions and images                                |
| `cooldown`                      | `minimum_release_age`                                                                        |
| `versioning-strategy: increase` | `bump = true`                                                                                |
| `commit-message.prefix`         | `commit_message`, such as <code v-pre>"chore(deps): {{ summary }}"</code>                    |
| Closing a pull request          | Closing it: [no run opens another](#closed-pull-requests) until a newer version is published |
| `[dependabot skip]` in a commit | A `Mise-Upgrade-Fixup: <branch>` trailer                                                     |

## What it does not do

- It opens pull requests on GitHub (`github.com` or GitHub Enterprise Server)
  only.
- There is no dependency dashboard; `mise upgrade --pr --dry-run --json` lists
  what each group would open.
