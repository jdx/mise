---
description: "Lock resolved tool versions and artifact checksums for reproducible installations."
---

# Lockfile (mise.lock)

`mise.lock` records the exact versions that the requests in `mise.toml` resolved
to, with download URLs and checksums where the backend provides them. Commit it
next to `mise.toml` so every machine and CI job installs the same tools.

## Quick start {#overview}

In a project with tools in `mise.toml`:

```sh
mise lock             # resolve the configured tools and write mise.lock
mise install --locked # install exactly what mise.lock records
```

`mise lock` writes the lockfile without installing anything. Commit `mise.toml`,
`mise.lock`, and the `.mise/locks/` directory if mise created one for
[dependency graphs](#dependency-graphs). After pulling, teammates and CI run
`mise install --locked`.

To move a tool to the newest version its request allows:

```sh
mise lock --bump node
mise install --locked
```

Review the lockfile diff and run the project's checks before committing.
`mise.lock` covers tools, not your application's dependencies, so keep
`package-lock.json`, `uv.lock` and similar files as well.

A locked install is not an offline install. Private downloads, artifacts that
are not cached yet, and verification checks can still need the network and
[a token](/dev-tools/github-tokens.html). The file format is described in the
[mise.lock reference](/dev-tools/mise-lock-reference.html).

## Creating lockfiles {#enabling-lockfiles}

Run [`mise lock`](/cli/lock.html) to create a project lockfile. To have mise
create and update one whenever it installs or upgrades tools, set
[`lockfile`](/configuration/settings.html#lockfile) in the project's
`mise.toml`:

```toml [mise.toml]
[settings]
lockfile = true
```

Set it in your global config instead (`mise settings lockfile=true`) to
make that your default for every project.

The setting has three states:

- `true` in a config file: mise creates lockfiles and keeps them up to date.
- Unset: mise keeps existing lockfiles up to date but does not create new ones.
  `MISE_LOCKFILE=1` behaves the same way; only `lockfile = true` in a config
  file turns on automatic creation.
- `false`: lockfiles are off for that project. Combining it with
  `locked = true` is an error.

`mise lock` locks the tools of the current config root, including tools that
tasks declare in `tools`, in inherited task templates and in included task
files. It reads those definitions without running tasks, hooks or installers,
so task tools can be locked before a task first runs. Global tools are locked
only by `mise lock --global`; see [global lockfiles](#global-lockfiles).

Tools listed only in `.tool-versions` are not locked. Move them to `mise.toml`
first; [Migrating from asdf](/dev-tools/comparison-to-asdf.html) shows how to
convert the file.

The [`lockfile_mode`](/configuration/settings.html#lockfile_mode) setting
chooses how automatic updates rewrite the file; see
[complete lockfile generation](/dev-tools/mise-lock-reference.html#complete-lockfile-generation).

## Which lockfile a tool uses

Each config file writes to the lockfile beside it:

| Tool declared in                                                      | Lockfile                                                            | Commit it                                    |
| --------------------------------------------------------------------- | ------------------------------------------------------------------- | -------------------------------------------- |
| `mise.toml`                                                           | `mise.lock`                                                         | Yes                                          |
| `mise.<env>.toml`, such as `mise.test.toml`                           | `mise.<env>.lock`                                                   | Yes                                          |
| `mise.local.toml`                                                     | `mise.local.lock`                                                   | No; ignore it along with `mise.local.toml`   |
| `mise.<env>.local.toml`                                               | `mise.<env>.local.lock`                                             | No                                           |
| `~/.config/mise/config.toml` or `/etc/mise/config.toml`               | `mise.lock` in the same directory, created by `mise lock --global`  | Only if you keep that config in a repository |
| A monorepo subproject's `mise.toml` with `[monorepo] lockfile = true` | The lockfile of the same name at the monorepo root                  | Yes                                          |
| An idiomatic version file such as `.nvmrc`                            | The lockfile of the nearest `mise.toml` whose directory contains it | Yes                                          |
| `.tool-versions`                                                      | None                                                                |                                              |

To keep an idiomatic version file as the only pin, set
[`lockfile_idiomatic_version_files`](/configuration/settings.html#lockfile_idiomatic_version_files)
to `false`.

The rule follows the config file's location: `.config/mise.toml` uses
`.config/mise.lock`, and the files in a `conf.d/` directory share one lockfile
in its parent directory.

### Environments {#environment-specific-lockfiles}

With `MISE_ENV=test`, `mise lock` writes `mise.lock` for the tools in
`mise.toml` and `mise.test.lock` for the tools in `mise.test.toml`. An
environment lockfile holds only the tools that its own config declares, so CI
jobs that do not set `MISE_ENV` depend only on `mise.lock`. Bumping a tool in
`mise.dev.lock` does not invalidate their caches. See
[config environments](/configuration/environments.html).

### Local lockfiles

Tools in `mise.local.toml` go to `mise.local.lock`:

```sh
mise use --path mise.local.toml node@24   # locked in mise.local.lock
mise use --path mise.toml node@22         # locked in mise.lock
```

`mise lock --local` refreshes `mise.local.lock` instead of `mise.lock`:

```sh
mise lock --local              # update mise.local.lock
mise lock --local node python  # update only these tools in mise.local.lock
```

If you ignore `mise.local.lock` in Git, also ignore its sidecar directory,
`.mise/locks/mise.local/`.

### Global lockfiles

A plain `mise lock` only locks the project's config root. `mise lock --global`
locks the tools in your global config and the system config:

```sh
mise lock --global   # writes ~/.config/mise/mise.lock (and /etc/mise/mise.lock)
```

If `~/.config/mise/config.toml` is a symlink into a dotfiles repository, such as
`~/dotfiles/mise.toml`, `mise lock` run inside the repository reports that there
is nothing to lock, because mise treats the file as global config. Run
`mise lock --global` from inside the repository to write `~/dotfiles/mise.lock`.
From other directories mise reads and writes `~/.config/mise/mise.lock`, so also
symlink that path to `~/dotfiles/mise.lock`. Sidecars follow the symlink target.

mise updates the target of a symlinked lockfile and keeps the link. A link that
leaves the lockfile's directory is only followed for global and system config,
and for [trusted](/security.html#configuration-trust) project config outside
[safe mode](/security.html#safe-mode). Otherwise the write fails, so a checkout
cannot choose which of your files `mise lock` replaces.

### Monorepos

In a [monorepo](/tasks/monorepo.html) (`monorepo_root = true`), set
`[monorepo] lockfile = true` to keep every subproject's tools in lockfiles at
the root: tools from `packages/api/mise.toml` go to the root `mise.lock`, and
environment and local variants go to root files such as `mise.ci.lock` and
`mise.local.lock`.

```toml [mise.toml]
monorepo_root = true

[monorepo]
config_roots = ["packages/api", "packages/web"]
lockfile = true
```

The next lock-aware command moves existing subproject lockfiles into the root
lockfile. Root entries win on conflicts, entries found only in a subproject are
kept, and the migrated subproject lockfiles and their sidecars are removed.

A checkout can leave some config roots out, for example with
`git sparse-checkout`. mise cannot see what those projects request, so it
removes nothing from the root lockfiles while a directory listed in
`config_roots` is missing, or while a Git sparse checkout leaves out config or
task files of the monorepo root, of a project that `config_roots` matches, or of
a directory between the two, including those in `task_config.includes`. The
same holds for any project
lockfile whose tool stub a sparse checkout leaves out. A version that the same
request moves off, as with `mise upgrade`, is still replaced. Other versions
that nothing checked out requests stay until `mise lock` runs in a full
checkout.

While the setting is unset, mise keeps a lockfile next to each subproject's
config. From mise 2026.12.0, monorepos that leave it unset and have `mise*.lock`
files get a warning, and from 2027.6.0 the unset default is root lockfiles.
Older mise versions do not understand root lockfiles for subproject tools, so a
team that needs to support them can keep the old layout:

```toml [mise.toml]
[monorepo]
lockfile = false
```

## Updating locked versions {#workflow}

| Goal                                                                 | Command                  |
| -------------------------------------------------------------------- | ------------------------ |
| Change the request in `mise.toml` and install it                     | `mise use node@26`       |
| Install the newest version the request allows and update `mise.lock` | `mise upgrade node`      |
| Move `mise.lock` to the newest allowed version without installing    | `mise lock --bump node`  |
| Lock an exact version without changing a prefix request              | `mise lock node@24.11.0` |
| Install the versions `mise.lock` records                             | `mise install --locked`  |
| Check that `mise.lock` is up to date, without changing it            | `mise lock --check`      |

### Previewing changes

`mise lock --dry-run` resolves everything a real `mise lock` would and prints
what it would write to each platform entry, without touching `mise.lock`:

```sh
# mise.lock has jq 1.7.1 for linux-x64 without a checksum; yq was just added
mise lock --dry-run --platform linux-x64,macos-arm64
```

```text
→ Dry run - would update:
  ~ jq@1.7.1 for linux-x64 (checksum filled)
  + jq@1.7.1 for macos-arm64 (new platform)
  + yq@4.44.1 for linux-x64 (new entry)
  + yq@4.44.1 for macos-arm64 (new entry)
→ 4 of 4 platform entries would change
```

An entry can also show `version change from <old version>`, other fields that
would be filled or changed (`url changed`), or `unchanged`. A dry run fails
when the real run would, for example when a version cannot be resolved.

### Bumping locked versions

`mise lock --bump` re-resolves version requests such as `latest`, `lts` or a
prefix like `"24"` and writes the newest matching versions to the lockfile. It
does not install anything or change `mise.toml`. Exact pins resolve to
themselves and stay as they are; use [`mise upgrade --bump`](/cli/upgrade.html)
to rewrite pins in `mise.toml`.

A tool whose version does not change keeps its locked URL and checksum, even
when the publisher has since rebuilt that version, as python-build-standalone
does for Python. To take the newer build, remove the tool's entry from
`mise.lock` and run `mise lock`.

```sh
# mise.toml has node = "24", locked at 24.10.0, and 24.11.0 is out
mise lock --bump             # mise.lock now has 24.11.0; mise.toml still says "24"
mise lock --bump node        # bump only node
mise lock --bump --dry-run   # show what would change without writing
```

For automated updates, run it on a schedule and open a pull request when the
lockfile changes. `--json` prints one object per tool whose locked version
changed, with `name`, `backend`, `lockfile`, `old_versions` and
`new_versions`, and suppresses the other output. Checksum and URL refreshes for
unchanged versions are not reported, and a tool removed from the config has an
empty `new_versions`. See [`mise lock`](/cli/lock.html) for details.

```sh
mise lock --bump --dry-run --json
```

```json
[
  {
    "name": "node",
    "backend": "core:node",
    "lockfile": "~/src/myproj/mise.lock",
    "old_versions": ["24.10.0"],
    "new_versions": ["24.11.0"]
  }
]
```

If the job runs on branches you do not control, such as a bot that bumps
`mise.lock` on pull requests, set `MISE_SAFE=1` so the project's config cannot
run code. [Safe mode](/security.html#safe-mode) refuses tasks, template
`exec()` and plugin installs, and skips hooks and `_.source` scripts, while
version resolution over HTTP keeps working:

```sh
MISE_SAFE=1 mise lock --bump --json
```

### Upgrade pull requests <Badge type="warning" text="experimental" /> {#upgrade-pull-requests}

`mise upgrade --pr` upgrades the project's tools and opens a GitHub pull request
with the result, so a repository can keep `mise.toml` and `mise.lock` current
without Renovate or Dependabot ([overview and migration](/dev-tools/upgrade-prs.html)). Every backend mise can lock is relocked the way
`mise lock` would, which tools that edit `mise.lock` from outside cannot do.

```sh
mise upgrade --bump --pr
```

The command runs the upgrade, commits what changed in the config files and
lockfiles to the `mise/upgrade` branch, force-pushes it to the `origin`
remote, and opens a pull request against the current branch. The description
has a table of each tool's old and new version, with a link to the release notes
when the backend knows where they are, and lists the advisories
[`mise audit`](/cli/audit.html) reports for an old version but not for the new
one. The checkout is left as it was, whether or not a pull request was opened:
the upgrade lives on the branch, and the versions upgraded from stay installed.

- **One pull request for everything.** Every tool goes into the same pull
  request, because the tools share `mise.toml` and `mise.lock`: a pull request
  per tool would conflict with the others as soon as one merged. To keep a tool
  apart, name it and give it its own branch:
  `mise upgrade --bump --pr --pr-branch mise/upgrade-node node`, or split the
  pull request into [groups](#upgrade-pull-request-groups) in `mise.toml`.
- **Later runs update it.** A run that finds an open pull request from the same
  branch to the same base force-pushes the branch and replaces the title and
  description instead of opening another. A pull request someone else opened
  from the branch keeps its title and description.
- **Stale ones close.** When a run changes nothing and every file mise's
  commit on the branch changed is already the same on the base branch, mise
  closes the pull request it opened and comments why. A narrower run, such as one
  that names a single tool, leaves a pull request with other updates open, and
  so does one whose pull request also carries commits the base does not have.
  With [fixups](/dev-tools/upgrade-prs.html#let-a-ci-job-fix-a-pull-request) on
  the branch, the files they changed have to be on the base too.
- **Closed ones stay closed.** Close a pull request you do not want, and no run
  opens another for the same versions. The next one comes when a newer version of
  something is out, and has everything the run updates. Reopen the closed pull
  request to have its updates after all. mise names the updates in a hidden line
  of the description, so a pull request whose description was deleted does not
  count. Neither does one with commits that are not mise's or
  [fixups](/dev-tools/upgrade-prs.html#let-a-ci-job-fix-a-pull-request), or with
  so many updates (over 4,000) that its description has no room to name them.
- **Your commits stay.** mise marks its commit with `Mise-Upgrade-Branch` and
  `Mise-Upgrade-Tree` trailers. If the branch tip is not that commit, for
  example a fix you pushed or an amended commit with changed files, mise warns
  and leaves the branch and its pull request alone. An amend that changes only
  the message keeps mise's files, so the next run replaces it. Closing the pull request is not enough:
  keep what you need from the branch, then delete it to let mise update it
  again. The push itself is leased on the tip mise checked, so a commit pushed
  during the run is not overwritten either. Commits marked as
  [fixups](/dev-tools/upgrade-prs.html#let-a-ci-job-fix-a-pull-request), with a
  `Mise-Upgrade-Fixup: <branch>` trailer or by an author `fixup_authors` lists,
  do not freeze the branch: mise keeps them while it has nothing new and
  replaces them with its next update.
- **Which versions.** Only tools from the project's config are upgraded, as with
  `--no-global`. If the upgrade changes a config file outside the repository,
  such as a parent directory's, no pull request is opened; name the tools to
  upgrade instead. Without `--bump`, they move within their configured range,
  which changes only `mise.lock`; with it, the requests in `mise.toml` move
  too. A version named on the command line, as in `mise upgrade --pr node@22`,
  can change `mise.toml` either way: without `--bump`, its request is
  rewritten when the version falls outside it.
  [`minimum_release_age`](#minimum-release-age), `--exclude` and
  `bump = false` apply as they do for any `mise upgrade`, and `--vulnerable`
  limits the pull request to tools with a known vulnerability.
- **Verification.** `--pr-verify <task>` runs the task after the upgrade, as
  with `mise run --force` so outputs from before the upgrade do not count, and
  opens no pull request if it fails, if it changes a config file mise loaded
  (one outside the repository included), if it creates a config file in the
  directories from the current one up to the repository root (conf.d
  fragments and ignored ones included), or if it changes a lockfile in the
  repository, so the pull request is what passed. Other files it writes are not
  committed, and the checkout is put back afterwards.
- **Authentication.** The API calls use the GitHub token mise finds the
  [usual way](/dev-tools/github-tokens.html), such as `GITHUB_TOKEN`. git
  pushes with its own credentials, and to github.com falls back to the same
  token. The `origin` remote names the repository, and every URL it
  pushes to must be that repository; a host other than github.com is taken for a GitHub Enterprise Server,
  whose push needs git credentials of its own.

`--pr-base` sets the branch the pull request targets (the current branch by
default) and `--pr-title` its title. The command needs a working tree with no
uncommitted changes to tracked files, and refuses untracked config files and
lockfiles, which it would otherwise commit whole.

To include [project dependencies](/dev-tools/deps.html#upgrade), add
`--deps`. Go modules include both `go.mod` and `go.sum`. After the tool upgrade, mise refreshes existing Bundler, Cargo, npm and uv
lockfiles in the current directory. The npm provider uses embedded aube for
npm, pnpm, Bun, Yarn and aube lockfiles. Git must track the
lockfiles, root and workspace member manifests, local Cargo, Node and uv
dependency manifests, root gemspecs, and project Bundler, Cargo and uv config files. Cargo config
includes must also be tracked. Remove local Cargo patches and source
overrides outside these tracked inputs before updating. PR mode does not
support Cargo directory sources or local registries. Unset `UV_CONFIG_FILE`
so uv uses the project configuration.
The pull request can contain just a package lockfile if all tools are current. To give
Docker images, GitHub Actions or requirement bumps a pull request of their own, name
the provider, as in `mise deps upgrade github-actions --pr` or
`mise deps upgrade cargo --bump --pr`; see
[pull requests for one provider](/dev-tools/deps.html#pull-requests). An explicit
`--minimum-release-age` also applies to [project updates](./deps.md#upgrade).
`--bump` applies only to tools.

When updating package lockfiles in PR mode, mise removes GitHub token
variables from the package manager and verification task environments.
Use a separate read credential for private dependencies. Run this only in
trusted projects. Package managers can execute dependency code, and the
processes still share a runner with mise and any configured Git credentials.
Use a dedicated checkout. The publisher disables Git hooks. If a resolver
changes a tracked file outside the proposed commit, mise refuses to run
verification on that checkout. If a task moves Git HEAD, mise stops and leaves
the changed checkout for you to inspect.

To run it every week, generate a workflow. Add `--deps` to the generator
command to include project dependencies too. This also disables credential
persistence in `actions/checkout`. On github.com, mise authenticates the
push with its Git credential helper. On GitHub Enterprise Server, configure
Git authentication separately.

```sh
mise generate github-action --upgrade-pr --task test --write
```

This writes `.github/workflows/mise-upgrade.yml`:

```yaml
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
            jq -er 'select(.head.repo.full_name == env.GITHUB_REPOSITORY and .head.ref == env.BRANCH and
              .base.ref == .base.repo.default_branch) | .base.ref') || {
            echo "::error::#$NUMBER is not an upgrade pull request from this repository to its default branch, so it was not rebased"
            exit 1
          }
          echo "base=$base" >>"$GITHUB_OUTPUT"
        env:
          TOKEN: ${{ github.token }}
          NUMBER: ${{ github.event.issue.number }}
          BRANCH: 'mise/upgrade'
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
        with:
          ref: ${{ steps.rebase.outputs.base }}
      - uses: jdx/mise-action@138657d3802327733c2c415677eb495ff96a46ca # v5.6.0
      - run: |
          if [ -n "$REBASE" ]; then
            set -- --pr-rebase "$REBASE"
          fi
          exec mise upgrade --bump --pr --pr-verify test "$@"
        env:
          MISE_EXPERIMENTAL: 1
          GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
          REBASE: ${{ github.event.issue.number }}
```

The repository must allow GitHub Actions to create pull requests (Settings →
Actions → General → Workflow permissions). GitHub does not start workflows for
pushes and pull requests made with the workflow's own `GITHUB_TOKEN`, so CI
does not run on the pull request until someone pushes to it or closes and
reopens it. That token cannot change workflow files either, so a run without
groups leaves GitHub Actions and the images in workflows out, with a warning, and
a group that updates them fails. For both, store a GitHub App token or a
[fine-grained personal access token](https://github.com/settings/personal-access-tokens/new?name=mise-upgrade&contents=write&pull_requests=write&workflows=write)
with write access to contents, pull requests and workflows as a repository
secret, and name it with `--token-secret`:

```sh
mise generate github-action --upgrade-pr --token-secret UPGRADE_TOKEN --write
```

The workflow then passes that secret to mise as `GITHUB_TOKEN`, and checks out
with `persist-credentials: false`, so the push uses the secret rather than the
workflow's own token. Without `--task`, the workflow's own token can only read:
it logs `gh` in, which is where arbitre and `gh-actions-lock` find a token, as
mise keeps the secret from the tools it runs.

#### Rebasing a pull request {#rebasing-upgrade-pull-requests}

mise comments on each pull request `mise upgrade --pr` opens with a box:

```md
- [ ] Tick to have mise redo this pull request from the latest `main`, replacing any commits pushed to its branch
```

Ticking it edits the comment, which starts the generated workflow within
seconds, also while the pull request has merge conflicts. The workflow runs
only for a box someone ticked (not a bot), in a comment by whoever opened the
pull request, which only they and people with write access can edit. It checks
out the pull request's base branch, not the pull request, and runs
`mise upgrade --pr --pr-rebase <number>` with the pull request's number.

The pull request has to target the repository's default branch. The run installs
the tools of the base branch's `mise.toml` in a job that holds the publishing
token, and whoever opens a pull request picks its base, so the workflow fails
for any other base.

Before it plans anything, mise checks that the pull request is open, on a
branch of this repository, opened by mise, with the box ticked in a comment by
whoever opened it, and that the checkout is at the latest commit of its base,
which the redone pull request starts from. It then redoes that pull request and no other: with
`[upgrade_prs]`, it plans the group the branch belongs to, but publishes only
that branch. Commits someone else pushed to the branch, which a run otherwise
leaves alone, are replaced, so keep any you need on another branch before
ticking the box. When nothing is left to update, they stay as they are.

Publishing unticks the box. A run that publishes nothing, or fails after the
check, unticks it too, so ticking it again retries. A run stopped before it
finished can leave the box ticked: untick it, then tick it again.

The box is in a comment rather than the description because GitHub starts no
`pull_request` workflow while a pull request has merge conflicts, and blocks
`pull_request_target` in public repositories by default. An `issue_comment`
workflow always comes from the default branch.

Older versions of mise put the box in the description. To move to the comment,
generate the workflow again; the next run that publishes a pull request
comments the box on it. Until then, ticking the box in a description starts
nothing. The comment has to come from the account that opened the pull request,
so after changing the workflow's token, delete the descriptions of the open pull
requests, close them and let the next run open new ones. mise leaves a branch
with commits it did not make alone, so move those elsewhere and delete the
branch too.

#### Pull request groups <Badge type="warning" text="experimental" /> {#upgrade-pull-request-groups}

On its own, without `--bump`, `--deps`, tool names or another flag that says
what to upgrade, `mise upgrade --pr` opens one pull request per group instead of
one for everything. A project without groups gets
[mise's own](/dev-tools/upgrade-prs.html#quick-start). Groups under
`[upgrade_prs]` in `mise.toml` replace them. Each names the tools and
the [dependency provider](/dev-tools/deps.html#upgrade) packages it takes, and how
to upgrade them:

```toml
[upgrade_prs]
minimum_release_age = "7d"

# The aube tool and its crates move together, in one pull request.
[upgrade_prs.groups.aube]
tools = ["aube"]
cargo = ["aube", "aube-*"]
bump = true
minimum_release_age = "0s"

# Every other tool, within its configured range.
[upgrade_prs.groups.tools]
tools = ["*"]

# A new major Node.js, such as node = "24" becoming "26", in a pull request of
# its own; the tools group above keeps updating it within "24" meanwhile.
[upgrade_prs.groups.node-major]
tools = ["node"]
bump = true

# Every crate no group above took. A breaking update gets its own pull request.
[upgrade_prs.groups.cargo]
cargo = ["*"]
bump = true
breaking = "separate"

[upgrade_prs.groups.actions]
github-actions = ["*"]

# The tools that benchmarks/mise.toml declares.
[upgrade_prs.groups.benchmarks]
dir = "benchmarks"
tools = ["*"]
pin = true
```

`mise upgrade --pr` then runs every group, `--group` (repeatable) runs only the
groups whose names match a glob, and `--dry-run --json` lists the pull request
each group would open, with its branch, tools and packages, without changing
anything:

```sh
mise upgrade --pr --group 'cargo*'
mise upgrade --pr --dry-run --json
```

- **First match wins.** Groups are matched in the order they are written, and a
  package belongs to the first group whose globs match it, as does a tool
  among the groups of its kind (see the next point), so a
  catch-all group such as `cargo = ["*"]` gets only what the groups before it
  left. `exclude_tools` leaves tools to a later group. `--group` picks which
  groups run, but every group still claims its packages, so `--group cargo`
  does not take the `aube` crates.
- **A tool in two groups.** Tools are matched twice: once for the groups with
  `bump` or `pin`, and once for those without. A tool can so belong to a group
  that updates it within its requirement and to one that raises the
  requirement itself, each with its own pull request. The group with `bump`
  then proposes only a new requirement, and has nothing to update while the
  requirement already names the latest version; without a group that takes
  the tool without `bump`, it does both. A group that pins writes the exact
  newest version into the requirement, so it always takes the newer version
  too.
- **One branch each.** A group's pull request is on `mise/upgrade-<group>`
  (`branch_prefix` changes the `mise/upgrade-` part), and each group runs from
  the checkout as it was, so the rules above apply to each: later runs update
  the pull request, a group with nothing left to update closes its stale one,
  and a branch with someone else's commits is left alone until someone ticks
  its [rebase box](#rebasing-upgrade-pull-requests). A group name is
  letters and digits with a single `.`, `_` or `-` between them.
- **Providers.** Any key other than the ones below names a provider and lists
  globs of package names. `cargo` and `npm` match the requirements in the
  manifests, `go` the modules `go.mod` requires, `bundler` the gems in
  `Gemfile.lock`, `docker` the image names, and `github-actions` and a
  [`[deps.<name>.upgrade]`](/dev-tools/deps.html#upgrade) provider with a
  `plan` command the packages with an update. A `plan` provider plans again
  when its update is applied, after the group's tool upgrade, and its commit
  names what it applied then. It applies only the packages the group planned,
  and with `breaking = "separate"`, only the changes still on the right side of
  that line: one that turned breaking, or stopped being, waits for a later run. `uv` and a provider with a `run`
  command update their files as a whole, so a group takes them with `["*"]`.
  Without `bump`, the first group to take all of a provider's packages
  refreshes the lockfile as `mise deps upgrade` does. A group that takes only
  some of them updates just those with `cargo`, `bundler`, `go`,
  `github-actions`, `docker` and a provider with a `plan` command; `npm`
  refreshes its lockfile as a whole, so it needs `bump` for that. A `cargo`
  or `npm` group with `bump` raises the requirements of the packages it takes
  where a new release needs it, and also refreshes them within their
  requirements, so a release the requirement already allows still arrives:
  `cargo` refreshes each crate the group takes, and `npm` refreshes its
  lockfile when the group takes every npm package. `cargo` packages are the
  crates the manifests require and the ones only `Cargo.lock` holds. For a
  provider with a `plan` command, a group with `bump` takes the packages that
  command updates with a bump, leaving the rest to a later group. A group with
  `bump` cannot take a provider that updates its files as a whole.
- **Breaking updates.** With `breaking = "separate"`, each package update its
  provider calls breaking, such as a new major Cargo or npm requirement, gets a
  pull request of its own on `mise/upgrade-<group>--<provider>/<package>`.
  A name a branch cannot hold as it is, such as `@types/node`, is written
  with `-` and a short hash of the name: `npm/types-node-<hash>`.
  Tools are never split: which tool version breaks anything is the backend's
  business, not a version-number rule. Each run of the group also checks the
  pull requests on its `--` branches that its plan no longer has: the update
  landed, stopped being breaking, went to another group, or the group no longer
  separates them. Either way, a pull request that holds anything besides
  mise's commit for the group and its fixups stays open. One whose update landed closes. Before
  that, one closes only when another of the group's pull requests published its
  breaking update (or, for a split with none, every update it makes) in the
  same run, from and to the same versions; its files need not match the base.
  [Fixups](/dev-tools/upgrade-prs.html#let-a-ci-job-fix-a-pull-request) on top
  of mise's commit keep it open until their files are on the base, since the
  other pull request does not carry them. An
  update the release age holds back, or that went to another group, stays open
  until it lands, even next to a smaller update of the same package. A branch
  whose commit mise made for another group is left alone, and a group takes
  over mise's commit from a run without groups.
- **Packages by repository.** With `source_urls`, a group takes only the cargo
  packages whose crate names a matching `repository`, in addition to its
  `cargo` globs, so one group can follow every crate a project or organization
  publishes without listing them:

  ```toml
  [upgrade_prs.groups.jdx]
  cargo = ["*"]
  source_urls = ["https://github.com/jdx/*"]
  ```

  mise reads the repositories with `cargo metadata --locked --all-features`,
  which downloads the crates it has not seen. A `git+` prefix, a `.git` suffix
  and a trailing `/` are ignored, and case does not matter. A crate locked
  from more than one repository goes to the group only when each of them
  matches, and the group always names the crates it updates, so crates it did
  not match, such as git dependencies, stay as they are. Other providers do
  not have this key.

- **Failures.** A group that fails is reported, the others still run, and the
  command exits non-zero at the end.
- **Commit messages.** The first line of each commit message, which is also
  the pull request's title, is `chore(deps): <summary>`, such as
  `chore(deps): update serde to 1.0.200`. `upgrade_prs.commit_message`, or a
  group's own, changes it: a [Tera](/templates.html) template with `summary`
  (what mise changed, starting in lowercase), `group` (the group's name) and
  `breaking` (true in a breaking update's own pull request). See
  [Commit messages](/dev-tools/upgrade-prs.html#commit-messages).

Each group takes these keys:

| Key                      | What it does                                                                                                                                                                                                                                                 |
| ------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `tools`, `exclude_tools` | Globs of the tools the group upgrades, as named in `[tools]`                                                                                                                                                                                                 |
| `<provider>`             | Globs of that provider's packages, such as `cargo = ["serde*"]`                                                                                                                                                                                              |
| `bump`                   | Upgrade past the configured ranges, as `--bump` does for tools and `mise deps upgrade --bump` for cargo, npm, docker and github-actions                                                                                                                      |
| `pin`                    | Write the exact version each tool resolves to; implies `bump` for tools                                                                                                                                                                                      |
| `breaking`               | `"together"` (the default) or `"separate"`                                                                                                                                                                                                                   |
| `dir`                    | Run the group in this directory, relative to the project of the config with `[upgrade_prs]`; its tools are those that directory's config declares                                                                                                            |
| `minimum_release_age`    | Overrides `upgrade_prs.minimum_release_age` and, for tools, the `minimum_release_age` setting; a tool's own `minimum_release_age` option still wins. In safe mode, a value shorter than the operator's is ignored, with a warning                            |
| `age_exclude`            | Crates, actions or images exempt from the release age                                                                                                                                                                                                        |
| `exclude_paths`          | Files or directories the docker provider skips                                                                                                                                                                                                               |
| `exclude_packages`       | Actions, reusable workflows or images (`name` or `name:tag`) the group leaves as they are, such as one pinned to a commit no release tag names; no group in the directory updates an excluded action                                                         |
| `source_urls`            | Globs of the repositories the group's cargo packages come from, such as `["https://github.com/jdx/*"]`, read with `cargo metadata`                                                                                                                           |
| `verify`                 | A task to run before opening the pull request, as `--pr-verify`, without the GitHub token                                                                                                                                                                    |
| `commit_message`         | Overrides `upgrade_prs.commit_message`, the template of the commit message's first line and the pull request's title                                                                                                                                         |
| `automerge`              | Turn on GitHub auto-merge for the group's pull request, so it merges once its required checks pass: by squash if the repository allows it, else a merge commit, else rebase. A split-off breaking update waits for review. Overrides `upgrade_prs.automerge` |

A group's `verify` task is the project's choice, not the operator's, so it runs
without the GitHub token variables. It still runs in the checkout, with the Git
credentials the checkout has. Run groups only for trusted projects, in a
dedicated checkout that holds no write credential: in GitHub Actions, check out
with `persist-credentials: false`, and mise authenticates its own push to
github.com.

The groups set what to upgrade, so `mise upgrade --pr` refuses `--bump`,
`--deps`, tool names and the other flags a group sets while the config has
groups. `[skills]` move with the first group that takes a tool, or the first
that lists `tools` when none does. The closest project config
file with an `[upgrade_prs]` table is the one used, including for a group's
`dir`, even when that directory has a table of its own; global config cannot
declare groups.

`mise generate github-action --upgrade-pr` writes a workflow that runs
`mise upgrade --pr` every Monday, with no `--bump`, `--deps` or `--task`, since
the groups set those. `--daily-group` (repeatable)
runs the groups it matches on the other days too, for groups that should not
wait a week:

```sh
mise generate github-action --upgrade-pr --daily-group 'cargo-aube' --token-secret UPGRADE_TOKEN --write
```

### Pinning a locked version

To lock a specific version while `mise.toml` keeps a prefix or `latest`:

```sh
# mise.toml has node = "latest" or node = "24"
mise upgrade node@24.11.0   # installs 24.11.0 and updates mise.lock
mise lock node@24.11.0      # updates mise.lock without installing
```

If the version falls outside the configured request, mise also rewrites the
request at the same precision. With `node = "22"`, `mise upgrade node@24.11.0`
changes `mise.toml` to `node = "24"` and locks `24.11.0`.

### Command behavior {#command-behavior-with-lockfiles}

These commands update an existing lockfile. Whether they create a new one
depends on the [`lockfile` setting](#enabling-lockfiles).

| Command                     | Installs | Updates `mise.toml`                        | Updates `mise.lock`                       |
| --------------------------- | -------- | ------------------------------------------ | ----------------------------------------- |
| `mise use node@24`          | Yes      | Yes (sets `node = "24"`)                   | Yes                                       |
| `mise install`              | Yes      | No                                         | Yes                                       |
| `mise install node`         | Yes      | No                                         | Yes (node's configured version)           |
| `mise install node@24.11.0` | Yes      | No                                         | No (a one-off install outside the config) |
| `mise upgrade`              | Yes      | No                                         | Yes                                       |
| `mise upgrade node`         | Yes      | No                                         | Yes (newest version within the request)   |
| `mise upgrade node@24.11.0` | Yes      | Only if the version is outside the request | Yes                                       |
| `mise upgrade --bump`       | Yes      | Yes (raises the request to match)          | Yes                                       |
| `mise lock`                 | No       | No                                         | Yes (all configured tools)                |
| `mise lock --bump`          | No       | No                                         | Yes (newest versions within the requests) |
| `mise lock node@24.11.0`    | No       | Only if the version is outside the request | Yes                                       |

The same file pins [declared skills](/dev-tools/packslip-resources.html#locking-declared-skills):
`mise install` without a tool argument records them, and so do `mise lock` and
`mise lock --bump` without one. `mise upgrade` without a tool argument, and
`mise skills upgrade`, move them.

It also records the commit of each
[`[bootstrap.plugins]` entry that pins a tag](/bootstrap/packages/plugins.html#locked-tags)
or has a [`version`](/bootstrap/packages/plugins.html#versioned-plugins), which
`mise bootstrap plugins apply` writes. `mise upgrade` without a tool argument
moves the ones with a `version`.

### Switching to a new registry backend {#registry-backend-changes}

The registry sometimes moves a tool to a different backend, for example from
`github:jdx/communique` to `packslip:github.com/jdx/communique`. A tool
configured by its short name keeps the backend recorded in `mise.lock`, even
when `mise lock --bump` or `mise upgrade` picks a newer version, so a registry
update never changes where a locked tool installs from. `mise install` and
`mise lock` warn when this happens:

```text
mise WARN  communique is locked to github:jdx/communique, but the registry now installs it from packslip:github.com/jdx/communique. Run `mise backends switch communique` to switch.
```

This applies once the project is [trusted](/security.html#configuration-trust).
Until then mise ignores a lock entry whose backend is not the one the registry
selects, including one the registry still lists as a fallback, and warns that
the entry needs trust.

[`mise backends switch`](/cli/backends/switch.html) moves the lock entries to the
registry's backend at the same versions, records the new backend's checksums and
URLs, and reinstalls installed versions from it:

```sh
mise backends switch communique   # switch one tool
mise backends switch --dry-run    # list every locked tool with a newer backend
```

If the registry's backend is `aqua:` and its recipe cannot install the version on
the current platform, the tool stays on its locked backend: mise does not suggest
switching it, `mise backends switch` skips it, and naming it is an error.
`mise doctor` does not suggest moving installed versions in that case either.

## Strict lockfile mode {#strict-lockfile-mode}

`mise install --locked` fails instead of resolving a version when the lockfile
has no matching entry, which catches an incomplete lockfile in CI:

```sh
mise install --locked
MISE_LOCKED=1 mise install   # the same, set through the environment
```

For backends that record download URLs, the entry also needs a URL for the
current platform. For the backends that record no URL, the locked version is
enough; [backend support](#backend-support) lists both groups. npm and PyPI
tools in a format version 2 or newer lockfile also need their
[dependency graph](#dependency-graphs).

Each of those URLs also needs a checksum, or mise fails before downloading,
naming the tool, platform and URL. `mise lock` records the missing checksums,
downloading and hashing an artifact when its release publishes none. When the
release declares a checksum file, such as one an `aqua:` recipe names, and that
file cannot be downloaded or does not list the artifact, what `mise lock` does
depends on whether it verified a signature or attestation for the artifact. If
it did, it records the checksum of the artifact it verified, in either mode. If
it did not, generate mode fails for that platform instead of hashing the
download, as `mise install` would refuse it, and merge mode carries on without
adding a checksum. A hand-written entry, or one from
[`lockfile_mode = "merge"`](/configuration/settings.html#lockfile_mode), can
lack one; merge mode does not require it. Set
[`locked_require_checksum`](/configuration/settings.html#locked_require_checksum)
to `false` to install such entries anyway:

```sh
MISE_LOCKED_REQUIRE_CHECKSUM=0 mise install --locked
```

To make locked mode your personal default, set
[`locked = true`](/configuration/settings.html#locked) in your global config.
Locked mode reads the lockfile, so it fails when `lockfile = false`.

### Locking selected scopes

By default, `--locked`, `MISE_LOCKED=1` and `locked = true` apply to tools from
project, user-global and system config. Use
[`locked_scopes`](/configuration/settings.html#locked_scopes) to exclude config
scopes that intentionally contain rolling or distribution-managed tools:

```toml [~/.config/mise/config.toml]
[settings]
locked = true
locked_scopes = ["project"]
```

Valid scopes are `project`, `global` and `system`. Tools given on the command
line or in environment variables stay locked, because they do not belong to a
config scope. [Declared
skills](/dev-tools/packslip-resources.html#declared-skills) follow the scope
of the config that declares them. Excluding a scope relaxes locked mode for
that scope; mise still uses an existing lockfile there. If global tools should
be locked and are missing from the lockfile, run `mise lock --global`.
`locked_scopes` is global-only, so a project cannot weaken your locked-mode
policy.

### Locking one configuration root

To require lock entries only for the tools of one config root, set
`tool_config.locked` instead:

```toml [mise.toml]
[tool_config]
locked = true

[tools]
node = "24"
```

The policy covers the tools declared by every config in that root, such as
`mise.toml` and `mise.local.toml`, each checked against its own lockfile. It
covers the [declared
skills](/dev-tools/packslip-resources.html#declared-skills) of those configs
too. Tools inherited from the global config or a parent config root keep their
own policy. The policy applies even when `locked_scopes` excludes its scope.

As in locked mode, installing or running tools does not update that root's
lockfiles: run `mise lock` to record new versions or platforms and prune
entries of removed tools, or `mise upgrade` to move to newer versions. A
lockfile shared by several config roots, such as a monorepo lockfile, is left
alone only when every root that writes it sets `tool_config.locked`; otherwise
installs still update it, but do not record new versions that a locked root
pins.

### Preparing platform entries

For backends that record URLs, add entries for every platform that installs the
tools:

```sh
mise lock                                    # refresh the platforms already in the file
mise lock --platform linux-x64,macos-arm64   # add or refresh specific platforms
```

Without `--platform`, `mise lock` uses
[`lockfile_platforms`](/configuration/settings.html#lockfile_platforms) plus the
current platform when that setting is set. Otherwise it refreshes the platforms
already in the lockfile, or writes the common platforms for a new lockfile.
[Locked tool stubs](/dev-tools/tool-stubs.html#locked-tool-stub) follow the
same rules, using their project's `mise.lock`.

A `lockfile_platforms` list in a project config removes unlisted platforms when
the lockfile is regenerated. One set only in your global or system config does
not: it adds its platforms to the ones the project lockfile already has.

## Lockfiles in CI and Docker {#ci-cd}

Commit `mise.lock` for CI jobs and Docker builds. Besides installing the same
versions everywhere, it saves each run from looking up versions. Without a
lockfile, a request such as `node = "24"` or `latest` needs the tool's list of
available versions, fetched from the
[versions host](/configuration/settings.html#use_versions_host) or the tool's
upstream source. A fresh runner or Docker layer has no cached lists, so every
tool costs at least one request before anything downloads. A restored cache
helps only briefly: `mise install` fetches a list again once it is older than
[`fetch_remote_versions_cache`](/configuration/settings.html#fetch_remote_versions_cache)
(1 hour by default). When a tool has a matching lockfile entry, mise takes the
version from it and skips the lookup.

Lock every platform that runs the tools, from CI runners to developer machines
and Docker images:

```sh
mise lock --platform linux-x64,linux-arm64,macos-arm64
```

Commit `mise.lock`, and `.mise/locks/` if mise created it for
[dependency graphs](#dependency-graphs). Then install with:

```sh
mise install --locked
```

`jdx/mise-action` adds `--locked` itself when the repository has a `mise.lock`.
In a Dockerfile, copy `mise.lock` with `mise.toml` before `mise install`, and
`.mise/locks/` too if the lockfile records dependency graphs; see
[Docker](/mise-cookbook/docker.html#installing-project-tools).

See [Continuous integration](/continuous-integration.html) for complete
workflows.

### Checking the lockfile {#checking-the-lockfile}

`mise lock --check` fails when `mise.lock` is behind `mise.toml`, so a pull
request that changes one without the other fails in CI instead of at install
time. It reads only the lockfile: it runs in [offline](/configuration/settings.html#offline)
mode and writes nothing. For every configured tool, including the tools tasks
declare and the [tool stubs](/dev-tools/tool-stubs.html) the lockfile lists, on
each platform `mise lock` would lock, it reports what `mise install --locked`
would reject:

- a request with no matching locked version, such as `node = "26"` while
  `mise.lock` still holds 24.11.0 (an update bot that bumps only `mise.toml`)
- a platform entry without a download URL, with a malformed checksum, without
  the extra artifacts a GitHub tool's `additional_asset_patterns` download, or
  without a checksum when
  [`locked_require_checksum`](/configuration/settings.html#locked_require_checksum)
  applies
- a [dependency graph](#dependency-graphs) that a locked install needs and
  the lockfile does not record, or a sidecar that is missing, was edited, or
  does not describe the locked package

```sh
mise lock --check
```

```text
✗ ~/src/app/mise.lock has 2 problems
  yq@4.44.1 for linux-x64: none
  yq@4.44.1 for macos-arm64: checksum only
mise ERROR ~/src/app/mise.lock would fail a locked install:
  - jq@1.6 is not in the lockfile
  - No lockfile checksum found for yq@4.44.1 on platform linux-x64 (https://github.com/mikefarah/yq/releases/download/v4.44.1/yq_linux_amd64) (--locked mode)
hint: run `mise lock` to update the lockfile
```

Each platform entry also shows the [provenance](#provenance-and-security) type
recorded when the lockfile was generated (`minisign`, `cosign`, `slsa` or
`github-attestations`), `checksum only`, or `none`. That is what `mise lock`
verified, not what every install repeats: when an entry records both a checksum
and provenance, a locked install may check only the checksum unless
[`locked_verify_provenance`](/configuration/settings.html#locked_verify_provenance)
is set. This is informational; the check does not fail on it.

The platforms are chosen as in
[Preparing platform entries](#preparing-platform-entries); pass `--platform` to
choose others. Each platform is checked against the entry a locked install
there would use, so a tool that locks one entry per Linux distro, such as
`core:swift`, is checked per distro, and a tool with a per-platform
`asset_pattern` is checked against the entry locked for that platform even when
the current platform has none. The Python that a `pipx` tool selects is checked
with it.

A platform the tool has no build for passes when `mise lock` listed it in the
entry's [`unsupported_platforms`](/dev-tools/mise-lock-reference.html#tool-entry-fields)
and you did not name it with `--platform` or `lockfile_platforms`. A named one
fails with `has no build for platform`; set the tool's `os` option to the
platforms it supports to skip the others. A platform missing from an entry for
any other reason, such as a failed download during `mise lock`, fails the
check.

Like a locked install, the check enforces only the scopes in
[`locked_scopes`](/configuration/settings.html#locked_scopes) and the tools under
`tool_config.locked`, and never the global override config. `--json` prints one
object per platform entry with its `provenance` and `problems`, and still exits
non-zero when there are any problems.

Remote [task includes](/tasks/task-discovery.html#remote-git-includes)
(`git::`, `oci::` and `zip::`) are read from their cached copy, so the check
covers the tools their tasks declare. One that was never fetched is skipped
with a warning, because fetching it is a network request, and so are all of
them with [`task.remote_no_cache`](/configuration/settings.html#task.remote_no_cache).
On a fresh checkout such as CI, run `mise tasks ls --all` first to cache them. In a
[monorepo](/tasks/monorepo.html) with `[monorepo] lockfile = true`, `--all` also fetches the includes of sibling
projects, which the check reads too.
A remote config [include](/configuration.html#include) is read from its
cached copy too, and the check fails when it was never fetched. Naming a tool that
is not configured fails, as it does for `mise lock`.

## Backend support

What a lock entry records depends on the backend. Inspect the generated entry
for the tool and platform you care about.

| Backend                                                                                            | What `mise.lock` records                                                                                    |
| -------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------- |
| aqua, github, gitlab, forgejo, http, s3, packslip                                                  | A URL per platform and a checksum where the release provides one or mise can compute it                     |
| packslip                                                                                           | URL and checksum per platform, and the signer the project committed to; policy is checked at installation   |
| conda                                                                                              | URL and checksum per platform, and the package's dependencies                                               |
| Core tools that download archives: Bun, Deno, Elixir, Erlang, Go, Java, Node.js, Python, Ruby, Zig | A URL per platform and a checksum where one is available                                                    |
| core:swift                                                                                         | URL and checksum per platform and Linux distro; locked mode does not require the URL                        |
| npm (embedded aube) and pypi (uv)                                                                  | The version, plus a [dependency graph](#dependency-graphs) in format version 2 and later                    |
| cargo, dotnet, gem, go, spinel, core:dotnet, core:rust                                             | The top-level version only; the language's installer resolves dependencies and build inputs                 |
| vfox tool plugins                                                                                  | The URL the plugin's hooks return, which locked mode requires, and its checksum, which every install checks |
| asdf and vfox backend plugins                                                                      | The version only; the plugin performs the installation                                                      |
| spm                                                                                                | The version, and the bundle's URL and checksum when installed from an artifact bundle                       |

Locked mode does not require a URL for `asdf`, `cargo`, `dotnet`, `gem`, `go`,
`npm`, `pypi` (`pipx`), `spinel`, `spm`, `core:dotnet`, `core:rust`,
`core:swift` and vfox backend plugins. Most of them do not record one; `spm`
(for an artifact bundle install) and `core:swift` record a URL and checksum,
and a recorded checksum is still verified. The exemption covers artifact URLs
only; npm and PyPI dependency graphs have their own checks.

A `provenance` field is not proof that mise verified the bytes; see
[provenance and verification](#provenance-and-security).

### Checksums from mise-versions {#checksums}

For a public GitHub repository, `mise lock` reads release metadata from
[mise-versions](/configuration/settings.html#use_versions_host), including each
asset's checksum, and records it without downloading the asset. Such a checksum
is marked:

```toml [mise.lock]
[tools.ripgrep."platforms.linux-x64"]
checksum = "sha256:…"
checksum_source = "mise-versions"
url = "https://github.com/BurntSushi/ripgrep/releases/download/15.1.0/ripgrep-15.1.0-x86_64-unknown-linux-musl.tar.gz"
```

mise compares a marked checksum with the file after a real download, as it does
any checksum, but never uses it to reuse a kept download. Otherwise
mise-versions could pick which file from the [download cache](#restored-caches)
gets installed. A checksum that `mise lock` checked against a download, for a
lock-time provenance check, is not marked. Older mise versions ignore the field.

## Dependency graphs

Format version 2 and later lock the transitive dependencies of npm and PyPI
tools, not only their top-level version. mise stores each graph in the package
manager's own format, `aube-lock.yaml` for npm tools installed with embedded aube
and `uv.lock` for PyPI tools when uv 0.12.10 or newer is installed, in a sidecar
directory (`.mise/locks/` by default). `mise.lock` records the directory and a
digest of the graph. Commit the sidecar directory with `mise.lock`;
`mise lock --sidecars` lists it.

`mise lock --bump npm:prettier` refreshes a tool's dependency graph even when its
top-level version does not change, and `mise install --locked` replays the
recorded graph without resolving dependencies again. Projects that lock
different graphs for the same package version get separate installations.
Lifecycle scripts can still produce different output on each machine. See
[native dependency sidecars](/dev-tools/mise-lock-reference.html#native-dependency-sidecars)
for the layout and for editing sidecars, and the [npm](/dev-tools/backends/npm.html)
and [PyPI](/dev-tools/backends/pypi.html) backend pages for installer limits.

## Restored caches and installed tools {#restored-caches}

::: warning
`mise.lock` verifies what mise downloads, not what is already on disk. A
restored CI cache or a shared extraction store is trusted as is, unless
[`verify_installs`](#verifying-installed-tools) checks the tools it covers.
:::

The checksum covers the downloaded artifact, and installs are mutable on
purpose: tools update themselves and `postinstall` hooks change files. For tools
compiled from source, such as Ruby, the lockfile doesn't vouch for the compiled
output, and a tool that downloads its own source may record no checksum for it
at all.

Downloads are different. mise keeps them in a cache and reuses one only when
the server confirms it is unchanged, or when it hashes to a pinned checksum and
was downloaded from the same URL. A lockfile checksum never hands back a file
another URL served, and a [checksum from mise-versions](#checksums) never hands
back a kept file at all. A
pinned checksum is always checked after the download; without one, a cache that
someone can write to is trusted. With `--locked`, only pinned downloads are
reused, so a restored download cache is safe to trust. See
[`download_cache`](/configuration/settings.html#download_cache) and
[caching downloads in CI](/continuous-integration.html#trusted-cache).

So treat a cache of installed files as trusted build input:

- Don't restore caches written by untrusted refs or triggers.
- Record a manifest of the cache outside it, in trusted CI metadata, and check
  the restored files against it. A manifest stored in the cache can be replaced
  along with it. That proves the cache is unchanged since CI saved it, not that
  it matches the lockfile.
- To check an install against the lockfile, run `mise install --locked` with an
  empty data directory. Every artifact is then downloaded and checked against
  the checksum the lockfile records, for the backends that record one.

### Verifying installed tools <Badge type="warning" text="experimental" /> {#verifying-installed-tools}

For tools whose install only unpacks a release artifact, mise can record what
the install should contain and check installed tools against it. Turn on
[`verify_installs`](/configuration/settings.html#verify_installs) in the
project, so that `mise lock` records it and CI checks it:

```toml
[settings]
experimental = true
verify_installs = true
```

`mise lock` and `mise install` then record a `tree` digest next to each
platform's `checksum`: a hash of every file, directory, executable bit and
symlink the install unpacks, taken before any `postinstall` hook runs.
`mise lock` records it for every platform, so the Linux entry is recorded on a
Mac too.

Windows entries get a digest of their own, written `windows-v1-sha256:`, that
an install on Windows and `mise lock` on Linux or macOS compute the same way.
Windows has no executable bits, and an install there copies the files other
platforms link (the `.mise-bins` entries `filter_bins` makes), so the Windows
digest leaves executable bits out and counts a symlink as the file it points
to. A Windows machine that may not make symlinks writes that copy in
place of a symlink a tar archive holds, so its install matches too. mise on
Windows records only Windows entries: it can't make the executable bits and symlinks a Linux or macOS install has. `mise lock` picks
a Windows install's programs (for `bin`, `rename_exe` and `filter_bins`) by
the default
[`windows_executable_extensions`](/configuration/settings.html#windows_executable_extensions),
on every host, so a Windows machine's own setting does not change what
`mise lock` records there. An install on a Windows machine that changes that
setting neither records nor checks digests, and reports its tools as not
verified. When unpacking for
Windows gives files an install there would lay out differently, `mise lock`
records no digest for that entry, and the tool is not verified on Windows:

- a symlink to a directory, to nothing, or out of the install;
- two paths that differ only in case, or a layout that finds a file only by
  ignoring case (a `Bin` directory, or `filter_bins` naming `TOOL.exe` for
  `tool.exe`), which Windows would find and another host does not;
- a name Windows doesn't allow, such as one with a `:`, a trailing dot, or a
  device name like `NUL` or `CON.txt`.

For a public artifact, `mise lock` first asks
[mise-versions](/configuration/settings.html#use_versions_host) for the list of
what the artifact holds: each entry's path, mode, link target and sha256. mise
applies its own install steps (stripping a top directory, `bin`, `rename_exe`,
`filter_bins` and the others) to that list, so the digest comes out as an install
on that platform would, without downloading the artifact. Such a digest is
marked `tree_source = "mise-versions"` until an install confirms it. When
mise-versions has no list yet, it lists the artifact for the next request, and
`mise lock` downloads and unpacks the artifact itself as before. It does the
same for a Windows entry whose layout depends on what a file holds: on
Windows, `bin` and `rename_exe` count a file without an executable extension
as a program when it starts with a shebang, and a list has no contents.

mise asks only about an artifact with a sha256 checksum, an `https` URL on
`github.com`, on `gitlab.com`, on `codeberg.org` or `code.forgejo.org`, or on
a host the [aqua registry](https://github.com/aquaproj/aqua-registry)
downloads from, and no login or headers of its own (such as the http backend's
`headers` option). An `http` artifact is never listed, because an install
names it after the URL it is redirected to, which a list cannot say; `mise lock`
downloads it. A packslip artifact is listed when the URL the statement signed
is one of those hosts, unless `versions_host_exclude` is set. An `s3://` URL
is not. A GitLab or Forgejo release can link to another host; that
URL is listed only when its own host is one of those. A self-hosted GitLab or
Forgejo is not. Neither is a Forgejo asset that has only an `/attachments/`
API URL, such as a default Codeberg release's, which `mise lock` downloads. The GitHub token a release download sends does not count, so
the URL of a private repository's asset is sent too, as its name is for
mise-versions' GitHub mirror; mise-versions cannot download it. It never asks
about a repository in
[`versions_host_exclude`](/configuration/settings.html#versions_host_exclude),
or with [`use_versions_host`](/configuration/settings.html#use_versions_host)
off.

```toml [mise.lock]
[tools."github:BurntSushi/ripgrep"."platforms.linux-x64"]
checksum = "sha256:4cf9f2741e6c465ffdb7c26f38056a59e2a2544b51f7cc128ef28337eeae4d8e"
url = "https://github.com/BurntSushi/ripgrep/releases/download/14.1.1/ripgrep-14.1.1-x86_64-unknown-linux-musl.tar.gz"
tree = "v1-sha256:a5146671af4f3bf736d28174a8282fec0b798a61e36f0fae3c2d69e134eb4717"
```

<!-- cli: skip -->

`mise install` hashes each tool that is already installed and compares it with
the digest for its platform. A tool whose files differ, including one with a
file added next to its executables, is reinstalled from its checksum-verified
download, with a warning:

```text
mise WARN  github:BurntSushi/ripgrep@14.1.1: the installed files differ from mise.lock (tree v1-sha256:b886… for linux-x64, found v1-sha256:3f1a…); reinstalling
```

At the end, `mise install` says how many installed tools match and names each
one it could not check. `mise install --verify` checks once without the setting,
and `mise lock --verify` records the digests once without it.

To check without changing anything, run `mise doctor` with the setting on.
Its `install_trees` section lists each installed version in the current
toolset with what it found, and
it fails, without reinstalling anything or writing `mise.lock`, when a tool's
files differ. Use it in CI to stop a build instead of repairing the tools:

```sh
MISE_EXPERIMENTAL=1 MISE_VERIFY_INSTALLS=1 mise doctor
```

<!-- cli: skip -->

```text
install_trees:
  github:BurntSushi/ripgrep@14.1.1  differs from mise.lock
  github:sharkdp/fd@10.2.0          verified
  npm:prettier@3.4.2                not verified: its backend is not covered

1 problem found:

1. github:BurntSushi/ripgrep@14.1.1: the installed files differ from mise.lock (tree v1-sha256:b886… for linux-x64, found v1-sha256:3f1a…); run `mise install --verify` with `MISE_EXPERIMENTAL` set to 1 to reinstall it
```

`mise doctor --json` reports the same as `install_trees`, one object per tool
with `tool`, `version`, `status` (`verified`, `not_verified` or `differs`), and
a `reason`, or the `platform` and the `recorded` and `actual` digests. When a
reinstall would delete files you put in the install, such as commands
`go install` wrote there, `kept` names them and the problem says to move them
out or run `mise install --force` for that tool instead. A tool
whose files differ from a digest from mise-versions that no install has
confirmed, or cannot be read to check one, is not verified, and a warning, not
a problem, as for `mise install`.
With `verify_installs` set but not `experimental = true`, `mise doctor`
reports that as a problem instead of skipping the check.

`mise doctor` reports; it does not stop anything from running. Before it
checks the files, it loads the configuration and its environment like any
mise command, and where mise is activated (`MISE_SHELL` is set) it runs
`$SHELL --version`. Run it in a job where restored tools are not yet on
`PATH`, used by the configuration, or named by `SHELL`, and treat a failure
as a reason to discard the cache, not just to repair it.

When a fresh install unpacks something other than a digest marked
`tree_source = "mise-versions"`, the install is right: its artifacts passed
their checksums. mise warns that the digest from mise-versions was wrong and
records its own, or with `--locked` says to run `mise install --force`
without `--locked` to record it: a plain `mise install` keeps the install
that is already there, and `mise lock` keeps a digest while the artifact is
unchanged. When it matches, an install without `--locked` removes the mark;
a locked install changes nothing in `mise.lock`. A digest mise computed
itself also replaces a different one from mise-versions, taken with the same
tool options, when two lockfiles are merged.

A tool already installed whose files match a marked digest is kept, but
reported as not verified: only mise-versions vouches for that digest. One
whose files differ from a marked digest is kept too, with a warning: the list
may be what is wrong, and a reinstall removes the old files before it fetches
the new ones. `mise install --force` (without `--locked`) reinstalls it from
its checked artifacts and removes the mark.

The digest covers the files as the install unpacked them. The files mise writes
about the install at the top of its directory (`.mise-install.toml`,
`.mise.published-at`, `.mise.checksum` and `.mise-additional-assets.toml`) are
left out; any other file counts, whatever its name.

What an artifact unpacks to also depends on the tool's options, such as
`bin_path`, `filter_bins` or `rename_exe`. For a tool that sets options, the
digest ends in `;options=` and a fingerprint of them. After you change the
options, the tool is reported as not verified until `mise lock` records the
digest again.

Some tools are not covered and are reported as not verified:

- Backends other than `github`, `gitlab`, `forgejo`, `aqua`, `http`, `s3`,
  `packslip`, and the core tools `node` and `go`, which have
  [rules of their own](#verifying-node-and-go). An `aqua` platform that installs from a
  `platforms.<target>.url` fallback is not covered yet, and an `aqua` DMG or
  PKG needs a macOS `mise lock` run to get its digest: other hosts have no
  native tool to unpack it and record only the checksum. An `http` tool with
  `shared_extraction = true`, or whose URL file name does not say the
  archive format and has no `format` option, is not covered. An `s3://`
  URL is recorded by downloading the artifact; mise-versions does not list
  it. A packslip install also writes the verified statement and any
  resources the packslip sources from outside the artifact; those files
  are part of the digest. package-manager backends such as `npm` and
  `pipx` and source builds can't be checked this way.
- A `node` built from source (`install = "source"` in `mise.lock`), since a
  build leaves different files on each machine.
- Tools with a `postinstall` hook, since the hook changes the files.
- Linux and macOS entries, when you run `mise lock` on Windows.
- Entries locked with the deprecated
  [`lockfile_mode = "merge"`](/configuration/settings.html#lockfile_mode), which
  records a digest only for the platform you install on.

#### node and go {#verifying-node-and-go}

`node` and `go` record a digest for each platform whose prebuilt archive
mise installs: the archive's top directory, plus the `bin/npm` wrapper of
[`node.npm_shim`](/configuration/settings.html#node.npm_shim) for node on
platforms other than Windows, where mise adds no wrapper.
`node.npm_shim = false` is part of the options fingerprint. `mise lock` asks
mise-versions for lists of archives from the default download hosts only;
with [`node.mirror_url`](/configuration/settings.html#node.mirror_url) or
[`go.download_mirror`](/configuration/settings.html#go.download_mirror) set to
another URL, it downloads and unpacks the archives itself, and their URLs are
not sent. No digest is recorded while
[`node.corepack`](/configuration/settings.html#node.corepack) or a default
packages file adds files to the install.

Both are package managers whose packages live in the install, so they are
checked only when nothing else writes there:

- `node` is never checked, only recorded: the install is npm's global prefix,
  so `npm install --global` writes packages into it, and the reinstall that
  follows a mismatch would delete them. It is reported as not verified.
- `go` is checked only while `go install` writes elsewhere. By default mise
  sets `GOBIN` to the install's `bin`, unless `GOBIN` is already set to
  another directory. Set
  [`go.set_gobin = false`](/configuration/settings.html#go.set_gobin), or
  `GOBIN` outside the install, to check it. It is not checked while a
  `GOBIN`, `GOPATH`, `GOMODCACHE` or `GOCACHE` from the environment, `[env]`
  or `go env -w` leads into the install, through a version link such as
  `installs/go/1.23` too, or with the deprecated `go.set_gopath`, which puts
  `GOPATH` there.

What `go install` put in the install before you turned this on stays there:
commands in its `bin`, a module cache, or a `GOPATH` directory. mise lists
what the Go archive brought when it unpacks it, and anything else in the
install, wherever it is, is kept: when the installed files differ from
`mise.lock`, mise does not reinstall go, which would delete them.
`mise install`, and `mise install --dry-run`, fail and name them. Move them
out, or run `mise install --force go` to replace the install. A go that an
earlier mise installed has no such list, so a mismatch in it always needs
`--force`. A reinstall removes the old go before the new one is fetched,
so a failed download leaves no go until a later install succeeds, and a
`go install` writing into the install at that moment loses what it wrote.

```toml
[settings]
experimental = true
verify_installs = true
go.set_gobin = false
```

A digest is only as trustworthy as the `mise.lock` it comes from: take the
lockfile from the commit being built, not from the cache.

Tools are checked when `mise install` reaches them, not when mise starts. A
[`preinstall` hook](/hooks.html#preinstall-postinstall-hook) runs before the
check, with the installed tools on its `PATH`, and other commands such as
`mise exec` or a shim do not check at all. In CI, run `mise install` before
anything uses the restored tools.

A mise version without this feature drops the digests when it rewrites
`mise.lock`, and a tool without a digest is reported as not verified rather
than failing the install. Have everyone who updates the lockfile use a mise
that records them, and run `mise lock` again if a commit removed them.

## Provenance and verification {#provenance-and-security}

For supported backends, `mise lock` records provenance such as SLSA, Cosign,
Minisign or GitHub artifact attestations. mise verifies new provenance against
each target platform's artifact before it records it. For an aqua package that
declares GitHub artifact attestations and also Cosign, Minisign or SLSA, a
release without an attestation has to pass the other check, as it does at
install, before `mise lock` records it.

Recorded provenance belongs to the recorded checksum. If the artifact for a
locked version has changed and mise cannot establish the same provenance for
the new bytes, `mise lock` fails and the entry stays as it is. After checking
that the release is authentic, remove the entry from `mise.lock` to lock the new
artifact.

When an entry has both a checksum and provenance, `mise install` can skip
repeating the provenance check. That makes the lockfile a trust input: review
changes to it, and take it only from a trusted project source. Checksums are
still verified on every download.

The lockfile of a project whose config is not
[trusted](/security.html#what-needs-trust) is not such an input, and neither is
a checksum recorded without its URL. Their checksums are still compared with
every download, but the provenance check runs as it would without a lockfile.

To repeat provenance checks on every install, set
[`locked_verify_provenance`](/configuration/settings.html#locked_verify_provenance),
which [paranoid mode](/paranoid.html) also turns on:

```sh
MISE_LOCKED_VERIFY_PROVENANCE=1 mise install
```

This runs the supported checks again for the artifacts being installed. It does
not create provenance for releases that never published it, an installed tool
may not be downloaded again, and it is separate from packslip signer and
signed-list policy.

## Minimum release age

A version recorded in `mise.lock` installs even when it is newer than
[`minimum_release_age`](/security.html#minimum-release-age); the cutoff applies
only when mise selects a new version. npm and PyPI tools also apply it when they
resolve transitive dependencies that the lockfile does not record.

`mise lock --minimum-release-age <date or duration>` sets the cutoff for one
run, for example `90d` or `2026-06-01`. It filters only requests that are not
exact, such as `node = "24"` or `latest`, and keeps existing lockfile entries
that still match their request, so it does not downgrade them.

## Troubleshooting

### Checksum mismatch {#regenerating-checksums}

A checksum mismatch means the downloaded bytes differ from the recorded
artifact. Check the tool, platform, URL and backend options in the error and in
the lockfile. A vendor may have replaced an asset, a mirror may serve different
content, or the entry may describe another build.

After confirming that the upstream change is intentional, refresh only that
tool's entry and review the diff:

```sh
mise lock node
git diff -- mise.lock
```

Do not delete checksums or uninstall every tool to get past the error. If the
new artifact is unexpected, keep the existing lockfile and investigate the
release before accepting the new bytes.

### `mise lock` finds no tools

`No tools configured to lock` means the current config root declares no tools
that a lockfile can hold. When the global config declares tools, the message
says so; lock those with `mise lock --global`. Tools in `.tool-versions` are not
locked. See [which lockfile a tool uses](#which-lockfile-a-tool-uses).

### Lockfile conflicts

When branches change the same tools:

1. Resolve `mise.toml` first so it has the requests you want.
2. In `mise.lock`, keep either side of each conflicting entry, then run
   `mise lock` to rewrite the entries for the merged requests. Commit any
   sidecar changes it makes.
3. Run `mise install --locked` and the project's checks, then commit.
