---
description: "Choose which updates belong in one pull request and how long to wait for new releases."
---

# Update groups and release age

Choose which updates belong in one pull request and how long to wait for new releases.

Update pull requests are experimental. Enable them with `experimental = true` under `[settings]`. Start with the [first update](/dev-tools/upgrade-prs.html#quick-start) before changing the workflow.

## Split updates into groups {#split-updates-into-groups}

When the built-in groups do not split updates the way you want, define groups
under `[upgrade_prs]` in `mise.toml`. Custom groups replace mise's built-in
groups, and each opens a pull request on `mise/upgrade-<group>`. A
`[upgrade_prs]` table without `[upgrade_prs.groups]`, such as setting only
`automerge = true` or `minimum_release_age = "14d"`, keeps the built-in groups
and applies those settings to them (custom `run` providers still get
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
`mise deps upgrade github-actions` and `mise deps upgrade docker` do. In workflows
that [`actions.lock` lists](/dev-tools/deps.html#github-actions), actions with a
tag stay on a tag. A `docker`
group reads [Dockerfiles, Compose files and workflows](/dev-tools/deps.html#docker-images);
use `exclude_paths` to leave out files it should not change. Images in Kubernetes
manifests need a [`kubernetes`](/dev-tools/deps.html#kubernetes) group. The
`actions` group uses [arbitre](/dev-tools/deps.html#github-actions), and
relocks `.github/workflows/actions.lock` with `gh-actions-lock` when the
repository tracks one. mise installs the latest release of both when the project
has neither; `mise use arbitre gh-actions-lock` picks the versions.

Run specific groups by glob, on any day, or preview what a run would do today:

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

### Share groups across repositories {#extends}

To keep one set of rules for many repositories, put them in a file of their own,
here `upgrade-prs.toml` in the repository `myorg/shared`:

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

[upgrade_prs.groups.docs]
dir = "docs"
npm = ["*"]
bump = true
breaking = "separate"
```

Then name it with `extends` in the `mise.toml` of each repository:

```toml [mise.toml]
[settings]
experimental = true

[upgrade_prs]
extends = "git::https://github.com/myorg/shared.git//upgrade-prs.toml"

# Changes one key of the shared group and keeps the rest.
[upgrade_prs.groups.tools]
exclude_tools = ["terraform"]

# A group of this repository, matched before the shared ones.
[upgrade_prs.groups.terraform]
tools = ["terraform"]
automerge = false

# Leaves out a shared group.
[upgrade_prs.groups.docs]
enabled = false
```

Check the result with `mise upgrade --pr --dry-run --json`. Each pull request
has the group's `settings` after everything is merged, and `shared` has the file
and the commit it was read at.

#### How the two files merge

- A top-level key in the repository replaces the shared one.
- Groups that only the repository has come first, in the order written. The
  shared groups follow in their own order. Matching goes by that order, so a
  repository's group takes its packages before a shared catch-all does.
- A group both files have stays in its shared place. Each key the repository
  sets replaces the shared one. Lists and `allowed_versions` are replaced, not
  added to.
- A key in a group beats a top-level key, in whichever file each is. The
  exception is a top-level `automerge = false` or `automerge_breaking = false`
  in the repository: it also applies to the shared groups, unless the repository
  sets the key in the group again.
- `enabled = false` leaves a group out, and `--group` with its name updates
  nothing. What it would take goes to a later group.
- A shared group can name things that only some repositories have. mise leaves
  out a shared group whose `dir` does not exist, and a provider the project has
  no files for (a manifest and a lockfile for a package manager). `cargo = ["*"]`
  in the shared file is then no error in a repository without Rust, and
  `--group cargo` updates nothing there. A `dir` or
  provider that the repository's own file sets still has to exist.
- A repository's group that takes nothing and has no shared group to change is an
  error, also with `enabled = false`. A shared group with a new name then does
  not run where a repository turned it off under the old one.
- A shared file without groups sets its keys for mise's built-in groups.

#### What a shared file can do

The file holds one `[upgrade_prs]` table. Any other key, such as `[tools]`,
`[env]`, `[hooks]` or `[tasks]`, is an error, and so is an `extends` of its own.
`verify` can only name a task, which the repository has to define itself. If it
names a task from your global config, or the path of a script such as
`./scripts/check.sh`, the group fails and opens no pull request. The
`commit_message` template cannot run commands or read the environment.

It does decide what merges without review, how long releases wait, and with
`fixup_authors` whose commits on a pull request mise may replace. Set a key in
the repository to keep that decision there. Whoever can
change the file can change that in every repository that extends it, so protect
its branch as you protect theirs.

#### Follow a branch or pin a commit

| `extends` ends in  | mise reads                                                       |
| ------------------ | ---------------------------------------------------------------- |
| `.toml`            | The newest commit of the default branch, on each run             |
| `.toml?ref=<name>` | The newest commit of that branch, or the tag, on each run        |
| `.toml?ref=<sha>`  | That commit. mise does not open pull requests to move it for you |

Follow a branch when the same people maintain both repositories: one change
then reaches all of them. Pin a full commit SHA when someone else maintains the
file. [Paranoid mode](/paranoid.html#remote-includes) (the `config` category)
accepts only a commit SHA. [Safe mode](/security.html#safe-mode) accepts only a
`git::https://github.com/…` URL with one.

Some changes to a shared file need a step in each repository that extends it, as
the same change to a repository's own `[upgrade_prs]` does:

- **A new `branch_prefix`**: generate the workflow again. It holds the prefix it
  was generated with, and ignores the rebase checkbox of pull requests on other
  branches.
- **`dashboard` turned on**: generate the workflow again, so that it may write
  issues, or give your own token that access.
- **A group that is removed, renamed or turned off**: close its open pull
  requests. mise no longer updates or closes them, and one with auto-merge on
  still merges when its checks pass. A repository that changes or turns off a
  removed or renamed group has to follow, and its runs fail until it does.
- **`automerge` turned off**: turn auto-merge off on the pull requests that
  already have it. mise does not, because someone may have turned it on by hand.

mise reads the file only for `mise upgrade --pr` and
`mise generate github-action --upgrade-pr`, and only in a
[trusted](/cli/trust.html) project. `mise deps upgrade --pr` takes
`release_notes` only from the repository's own file. mise keeps no copy. If the file cannot be read
or is not valid, or mise is offline, the command fails before it updates
anything. It does not fall back to an earlier version or to the built-in groups.

#### Private repositories

- A `git::https://github.com/…` file is read over GitHub's API with
  [the GitHub token mise uses](/dev-tools/github-tokens.html). In the generated
  workflow that is the token that opens the pull requests. For a private shared
  repository, give that token read access to its contents too. The workflow's
  own `GITHUB_TOKEN` reads only its own repository and public ones. Without a
  token that can read the file, the run fails and names the token it tried.
- mise clones any other `git::https://…` or `git::ssh://…` URL with git, which
  uses the credentials you have set up for that host. mise sends no token to it.
- `http://` URLs, `https://` URLs with a username or password, and `ssh://` URLs
  with a password are errors. An SSH username, as in `ssh://git@…`, is fine.

### Top-level `[upgrade_prs]` keys

| Key                   | Type               | Default                                         | What it does                                                                                                                                               |
| --------------------- | ------------------ | ----------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `extends`             | string             |                                                 | A [shared file](#extends) to take groups and settings from: a `git::` URL of a `.toml` file, with an optional `?ref=`                                      |
| `minimum_release_age` | string             |                                                 | Minimum release age (such as `"7d"`) or cutoff date for every group that does not set its own                                                              |
| `schedule`            | string or string[] | `"daily"`                                       | The days, in UTC, on which groups [run their regular updates](/dev-tools/update-automation.html#schedule), such as `"tuesday"` or `["monday", "thursday"]` |
| `security`            | bool               | `true`                                          | On the other days, take [only security fixes](/dev-tools/update-automation.html#security-only)                                                             |
| `branch_prefix`       | string             | `"mise/upgrade-"`                               | Prefix for every group's branch name; the group name follows it                                                                                            |
| `commit_message`      | string             | <code v-pre>"chore(deps): {{ summary }}"</code> | [Tera](/templates.html) template for each group's commit subject and PR title                                                                              |
| `fixup_authors`       | string[]           | `[]`                                            | Commit author emails treated as [fixups](/dev-tools/update-automation.html#let-a-ci-job-fix-a-pull-request), matched case-insensitively                    |
| `automerge`           | bool               | `false`                                         | Turn on [auto-merge](/dev-tools/update-automation.html#auto-merge) for every group that does not set its own `automerge`                                   |
| `automerge_breaking`  | bool               | `false`                                         | With `automerge`, also turn it on for pull requests with a breaking update, in every group that does not set its own                                       |
| `release_notes`       | bool               | `true`                                          | [Comment the release notes](/dev-tools/upgrade-prs.html#release-notes) of the new versions on each pull request                                            |
| `dashboard`           | bool               | `false`                                         | Keep [one issue](/dev-tools/update-automation.html#dependency-dashboard) with the state of each group                                                      |
| `groups`              | table              | `{}`                                            | Named groups under `[upgrade_prs.groups.<name>]`, matched in the order written                                                                             |

A key or value that the installed mise does not know, such as one from a newer
release, stops the commands that work on update pull requests, like
`mise upgrade --pr`. Every other command ignores it. mise releases up to
2026.12.22 refuse the whole `mise.toml` instead, so set
[`min_version`](/configuration.html#minimum-mise-version) if contributors may
still use one of those.

### Group keys

Each `[upgrade_prs.groups.<name>]` table accepts these keys. A group name may
contain letters and digits with a single `.`, `_`, or `-` between them.

| Key                   | What it does                                                                                                                                                                                                                                                                                                  |
| --------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `enabled`             | `false` leaves the group out, such as one from a [shared file](#extends); what it would take goes to a later group                                                                                                                                                                                            |
| `tools`               | Globs of tools the group upgrades, as named in `[tools]`                                                                                                                                                                                                                                                      |
| `exclude_tools`       | Globs of tools this group leaves to a later group                                                                                                                                                                                                                                                             |
| `include_task_tools`  | `true` also takes the [tools that tasks declare](#task-tools), by the same `tools` and `exclude_tools` globs                                                                                                                                                                                                  |
| `same_version`        | Require [one tool and one Cargo crate](#same-version) to resolve to the same version before opening a pull request                                                                                                                                                                                            |
| `<provider>`          | Globs of that provider's packages, such as `cargo = ["serde*"]`, `npm = ["*"]`, `go`, `bundler`, `poetry`, `uv`, `composer`, `nuget`, `maven`, `gradle`, `github-actions`, `docker`, `kubernetes`, `helm`, `git-submodule`, `nix`, `terraform`, `pip`, or a custom `[deps.<name>.upgrade]` provider           |
| `schedule`            | Overrides `upgrade_prs.schedule` for this group                                                                                                                                                                                                                                                               |
| `security`            | Overrides `upgrade_prs.security` for this group                                                                                                                                                                                                                                                               |
| `bump`                | Upgrade past configured ranges, as `mise upgrade --bump` does for tools and `mise deps upgrade --bump` does for `cargo`, `npm`, `composer`, `nuget`, `maven`, `gradle`, `go`, `bundler`, `poetry`, `uv`, `docker`, `kubernetes`, `helm`, `github-actions`, `git-submodule`, `terraform`, and `plan` providers |
| `bump_when`           | A condition that `bump` and `pin` [wait for](#bump-when), such as `'semver(rust_version, ">1.97")'`; while it is false, the group updates only within the configured ranges                                                                                                                                   |
| `pin`                 | Write the exact resolved version for each tool; implies `bump` for tools                                                                                                                                                                                                                                      |
| `breaking`            | `"together"` (default), `"separate"` to open a dedicated pull request for each breaking package update, or `"grouped"` to open one for all of them                                                                                                                                                            |
| `dir`                 | Run the group in this directory, relative to the project of the config declaring `[upgrade_prs]`; its tools are those that directory's config declares                                                                                                                                                        |
| `minimum_release_age` | Overrides `upgrade_prs.minimum_release_age` and, for tools, the `minimum_release_age` setting; a tool's own `minimum_release_age` option still wins                                                                                                                                                           |
| `age_exclude`         | Crates, npm, Composer, NuGet, Maven and Gradle packages, Go modules, GitHub Actions repositories, Docker images, Helm charts, submodules, or Terraform providers and modules exempt from `minimum_release_age`; an error in a group that takes only `uv`, `poetry`, `pip` and `bundler` packages              |
| `exclude_paths`       | Project-relative files or directories the `nuget`, `maven`, `gradle`, `docker`, `kubernetes`, `helm`, `terraform`, and `pip` providers skip                                                                                                                                                                   |
| `exclude_packages`    | Packages, actions, images, Helm charts, submodules, flake inputs, or Terraform providers and modules [left as they are](#hold-packages-back); they do not fall through to a later group                                                                                                                       |
| `allowed_versions`    | The versions the group may take of `cargo` or `npm` packages, such as `{ typescript = "<7" }`; see [Hold packages back](#hold-packages-back)                                                                                                                                                                  |
| `source_urls`         | Globs of repository URLs that `cargo` packages must come from, such as `["https://github.com/jdx/*"]`, read via `cargo metadata`                                                                                                                                                                              |
| `verify`              | Task to run after upgrading (as `--pr-verify`, without the GitHub and publishing token variables mise knows; `CI_JOB_TOKEN` and any others stay); the group opens no pull request if it fails                                                                                                                 |
| `commit_message`      | Overrides `upgrade_prs.commit_message` for this group                                                                                                                                                                                                                                                         |
| `automerge`           | Overrides `upgrade_prs.automerge` for this group; pull requests with a breaking update wait for review unless `automerge_breaking` is set                                                                                                                                                                     |
| `automerge_breaking`  | Overrides `upgrade_prs.automerge_breaking` for this group; it has no effect without `automerge`                                                                                                                                                                                                               |

### How groups match tools and packages

Groups are matched in the order they appear in `mise.toml`:

- A package belongs to the first group whose globs match it, so a catch-all
  group such as `cargo = ["*"]` takes only what earlier groups left. Running a
  subset with `--group` still respects earlier groups' claims, so
  `mise upgrade --pr --group cargo` does not pull in crates claimed by an
  earlier group.
- Packages that share a version, such as a Maven property, only move together. Put
  them in the same group, or each group opens a pull request for that version.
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
  own. Global config cannot declare groups. With [`extends`](#extends), the
  shared groups match after the ones that file adds.
- A tool stays at its locked version, with a warning, while its new release has
  no build for a platform that `mise.lock` has. The group updates its other
  tools, and the next run tries again.
- If a group fails, mise reports the error, runs the remaining groups, and
  exits non-zero at the end.

#### Tools that only tasks use {#task-tools}

A group leaves out the tools that tasks declare in their own
[`tools`](/tasks/task-configuration.html#tools) until you set
`include_task_tools`:

```toml [mise.toml]
[tasks.lint]
tools.shellcheck = "0.10"
run = "shellcheck scripts/*.sh"

[upgrade_prs.groups.tools]
tools = ["*"]
bump = true
include_task_tools = true
```

The group's `tools` and `exclude_tools` select them by name, as they do those in
`[tools]`. Each task's tool moves within its own request, and with `bump` or
`pin` mise writes the new version
[where the task declares it](/dev-tools/#upgrade-task-tools). A task file or
script outside the repository is left alone. `mise upgrade --pr --dry-run` marks
these tools with `(in tasks)`, and `--json` lists them in `task_tools`.

#### Keep a tool and a Cargo crate at the same version {#same-version}

The `wasm-bindgen` CLI must match the crate exactly. A paired group claims both
updates before ordinary groups, even when a catch-all comes first.

```toml [mise.toml]
[upgrade_prs.groups.wasm-bindgen]
cargo = ["wasm-bindgen"]
tools = ["github:wasm-bindgen/wasm-bindgen"]
include_task_tools = true
bump = true
same_version = true
```

Use one literal tool name and one literal Cargo package, and leave `breaking`
at `"together"`. Omit `include_task_tools` for a tool declared only in `[tools]`.
The pair reserves the tool for both updates within its range and bumps.
Each tool and crate can belong to only one such pair per directory.
By default each side updates independently. With `same_version`, mise compares
the resolved tool versions (ignoring a leading `v`) with `Cargo.lock` after updating.
If either is missing, has multiple distinct versions or differs from the other,
the group reports an error and opens no PR. A security-only run can update the companion tool when it fixes the crate.
Commit the paired tool's declaration and any lockfile used to resolve it.
Mise checks these inputs against the commit, so an ignored local lockfile
cannot supply a version that another checkout would miss.
If Cargo changes the paired crate’s version while updating another group,
mise also blocks that group’s PR.
The next run tries again. Mise does not search for an older matching pair.
A dry run only plans the updates.

#### Provider matching

Any group key other than the built-in keys above names a dependency provider
and lists globs of package names:

- `cargo` and `npm` match manifest requirements (`cargo` packages also include
  crates present only in `Cargo.lock`). `go` matches modules required by
  `go.mod`, `bundler` matches gems in `Gemfile.lock`, `composer` matches packages in `composer.lock`, `nuget` matches package ids, `maven` matches
  `groupId:artifactId`, such as `org.junit*`, `gradle` matches
  `group:name`, plugin ids, and `gradle` for the wrapper, `uv` and `poetry` match packages in
  their lockfile, by their names in lowercase with `-` for `_` and `.`, `docker` and
  `kubernetes` match image names, `helm` matches chart names, `git-submodule` matches the names in `.gitmodules`, `nix` matches the inputs in `flake.nix`, `terraform` matches providers and modules, such as `hashicorp/*`, `pip` matches the packages that requirements files pin, and `github-actions` and custom `plan` providers match packages with
  an available update.
- Custom providers with a `run` command update their files as a whole,
  so a group must take them with `["*"]` and cannot combine them with
  `bump = true`.
- Without `bump`, the first group taking all of a provider's packages refreshes
  the lockfile as `mise deps upgrade` does. A partial subset updates only those
  packages for `cargo`, `bundler`, `go`, `composer`, `nuget`, `maven`, `gradle`, `poetry`, `uv`, `github-actions`, `docker`, `kubernetes`,
  `helm`, `git-submodule`, `nix`, `terraform`, `pip`, and `plan` providers; `npm` refreshes its lockfile whole and requires `bump = true` for
  a subset.
- A `terraform` group without `bump` takes only the providers in lock files. Modules
  and other providers go to a later group with `bump = true`.
- A `cargo`, `npm`, `bundler`, `poetry` or `uv` group with `bump = true` raises requirements
  where a newer release needs it and also refreshes within existing requirements
  (`npm` refreshes the lockfile when the group takes every npm package, and the
  others refresh each package the group takes).
- A `go` group with `bump = true` moves modules to
  [new major versions](/dev-tools/deps.html#go-major-versions), which changes the
  imports of the project, and updates its other modules within their major version.
- A custom `plan` provider plans again after the group's tool upgrade when
  applying, commits what it applied then, and applies only the packages the
  group planned (respecting `breaking`).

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

#### Bump on a condition {#bump-when}

Some updates have to wait for something else in the project. A release can need
a newer Rust than the project supports, for example, without its metadata saying
so. `bump_when` holds back only the bump:

```toml [mise.toml]
[upgrade_prs.groups.cargo-rattler]
cargo = ["rattler", "rattler_*"]
bump = true
bump_when = 'semver(rust_version, ">1.97")'
```

While the project's `rust-version` is 1.97, this group stays within the
requirements in `Cargo.toml`. Once you raise it, the next run proposes the
releases past them. A dry run, the run's log and the
[dashboard](/dev-tools/update-automation.html#dependency-dashboard) show the
condition while it is false.

The condition is an [expr-lang](https://expr-lang.org/docs/language-definition)
expression that is true or false. Besides the language's own functions, it has:

- `rust_version`: the `rust-version` in the `Cargo.toml` of the group's
  directory, or the one it inherits from its workspace. It is `nil` without one.
- `semver(version, range)`: whether a version is in a range, written as
  [Cargo](https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html)
  writes one. Use it to compare versions: `rust_version > "1.97"` compares text,
  which puts 1.100 before 1.97.

Things to know:

- A condition that cannot be evaluated, for example because of a misspelled name
  or a missing `rust-version`, fails its group. The other groups still run.
- While the condition is false, the group is matched like one without `bump` and
  `pin`, so it can take tools that a later group would refresh.
- npm lockfiles are refreshed as a whole, so a group that takes only some `npm`
  packages leaves them as they are while the condition is false.
- A pull request that `breaking = "separate"` or `"grouped"` already opened stays open when the
  condition turns false. Close it if you do not want it.
- [Security fixes](/dev-tools/update-automation.html#security-only) on days without
  regular updates follow the condition too. mise warns about one that needs the bump.
- [Safe mode](/security.html#safe-mode) does not evaluate the expression, so the
  group fails there.

#### Breaking updates

With `breaking = "separate"`, each package update that its provider marks as
breaking (such as a new major Cargo or npm requirement, or a new major version of a Go
module) opens its own pull
request on `<branch_prefix><group>--<provider>/<package>`. Names that git does
not allow directly in a branch, such as `@types/node`, are sanitized with `-`
and a short hash (`npm/types-node-<hash>`). Tools are never split because
determining whether a tool version is breaking belongs to each tool's backend,
not a version-number rule.

With `breaking = "grouped"`, the breaking updates of a group share one pull request, on
`<branch_prefix><group>--breaking`. Use it for packages that have to move together, such as
a family of crates:

```toml [mise.toml]
[upgrade_prs.groups.sigstore]
cargo = ["sigstore-*"]
bump = true
breaking = "grouped"
automerge = true
```

Compatible sigstore updates merge once their checks pass, and new major versions arrive
together in another pull request that waits for review.

Bundler, Poetry and uv find releases that work together. A breaking update that only
works next to another breaking one therefore gets no pull request with
`"separate"`; a group with `breaking = "grouped"` or `"together"` takes both. mise warns about it, and
the package's own pull request has the newest release that fits without the other one,
if there is one.

Only an update that has to raise a requirement is split off. A release that the
requirement already allows arrives with the lockfile refresh of the group, even
when it is a new major version.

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

## Hold packages back {#hold-packages-back}

A group can leave packages out, or keep one below a version that the project is
not ready for, while everything else it takes keeps moving:

```toml [mise.toml]
[upgrade_prs.groups.cargo]
cargo = ["*"]
bump = true
# These crates move by hand.
exclude_packages = ["aws-config", "aws-sdk-*"]

[upgrade_prs.groups.npm]
npm = ["*"]
bump = true
breaking = "separate"
# TypeScript 5 and 6 releases still arrive, but not 7.
allowed_versions = { typescript = "<7" }
```

`exclude_packages` leaves a package's requirement in the manifest as it is, and
takes no other version of it into the lockfile. No later group in the same
directory takes the package either.

- For `cargo`, `npm`, `go`, `bundler`, `composer`, `nuget`, `maven`, `gradle`, `poetry`, `uv`, and custom `plan` providers, each
  entry is a glob of package names.
- For `github-actions`, `docker`, `kubernetes`, `helm`, `git-submodule`, `nix`,
  and `terraform`, each entry is the exact name of an action, reusable workflow,
  image (`name` or `name:tag`), chart, submodule, flake input, provider, or module.
- Custom `run` providers update everything they lock, so a group that takes one
  of them cannot set it.

`allowed_versions` maps a glob of package names to a range, written as
[Cargo](https://doc.rust-lang.org/cargo/reference/specifying-dependencies.html)
or [npm](https://docs.npmjs.com/cli/configuring-npm/package-json#dependencies)
writes one. The group takes the newest release that is within the range and that
the rest of the update allows: without `bump`, the manifest's requirement still
applies, so `^5` stays on 5 with a range of `<7`. With `bump`,
`breaking = "separate"` still gives a breaking release a pull request of its own. A
prerelease counts as the release it leads to, so `<7` does not take
`7.0.0-beta.1`, unless the range names a prerelease of that release itself, such
as `<7.0.0-beta.2`. Only `cargo` and `npm` have ranges mise can read, so every
provider the group takes must be one of the two. The ranges apply to that group
only.

Both also hold for packages the project does not name itself. A package manager
sometimes has to move one of those, because the new release of another package
needs it. mise checks the lockfile, and when an excluded package moved, or a
package took a version that is not allowed, the group fails, names the package,
and opens no pull request. Exclude the package that needs the move too, or lift
the limit. A version that is locked already is never taken back. An excluded
package that was not in the lockfile can still be added to it. A locked
version that nothing needs any more can leave the lockfile, even when it was the
only one, as after an update of another package that no longer depends on it.

mise cannot read what a custom `plan` provider locks. It leaves the excluded
packages out of the changes it asks the provider for, and cannot tell when the
provider moves one of them because of another change.

With `cargo`, both keys need Cargo 1.97 or newer.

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
warning. Use `age_exclude` on a group to exempt specific crates, npm packages, Go modules,
GitHub Actions repositories, Docker images, or Helm charts from the cooldown.

Some package managers have constraints on release-age filtering:

- Custom `[deps.<name>.upgrade]` providers using `run`
  cannot hold back releases. Built-in groups set `minimum_release_age = "0s"`
  for them automatically; in custom groups, set `minimum_release_age = "0s"` on
  the group that takes them. In [single-PR mode](/dev-tools/update-automation.html#single-pull-request), passing
  `--minimum-release-age` with `--deps` stops the run when the project contains
  one of these providers.
- `go` uses [the dates Go gives releases](/dev-tools/deps.html#go-modules),
  usually those of the tagged commits. A release that needs a younger version
  of another module waits as well.
- `nix` cannot either, because a lock does not say when a revision reached its
  branch, and built-in groups set `"0s"` for it too. In a custom group, give
  flake inputs a group of their own with `minimum_release_age = "0s"`.
- `cargo` enforces a release age starting with Cargo 1.97. In built-in groups
  without an explicit `minimum_release_age`, older Cargo takes the newest
  release with a warning. With an explicit `minimum_release_age` (including in
  custom groups), older Cargo reports an error; set
  `minimum_release_age = "0s"` on Cargo groups instead.
- `uv` also goes by the project's own `exclude-newer`, and the stricter of the two
  counts. Its `exclude-newer-package` still decides for the packages it names, also
  when that is less strict. `minimum_release_age = "0s"` leaves only the project's.
  [`uv.lock` records the project's settings](/dev-tools/deps.html#limit-release-age),
  not the group's age.
- `bundler` requires a Bundler version that supports `bundle lock --cooldown`
  (rounded up to whole days).
- `poetry` requires Poetry 2.4 or newer, and rounds up to whole days.
- `pip` requires pip 26.0 or newer, for files that pip or `pip-compile` updates.
- `composer` needs [Composer 2.11 or newer](/dev-tools/deps.html#composer), and
  fails with an older one. Set `minimum_release_age = "0s"` on its group to
  update without a release age.
- `nuget` checks when the package source published a release. If the source does
  not say, the update is deferred.
- `maven` checks when the repository received a release. If it does not say, the
  update is deferred.
- `gradle` checks when the repository received a release, or when a version of
  Gradle was built. If the repository does not say, the update is deferred.
- `docker` and `kubernetes` check when the registry received an image, which
  [not every registry says](/dev-tools/deps.html#image-registries). If a date
  cannot be verified, the update is deferred; `age_exclude` lets that image move.
- `helm` uses the date the chart's repository gives a release, and for an OCI
  registry [the date it received the chart](/dev-tools/deps.html#helm), if any.
- `git-submodule` goes by the dates in commits and annotated tags, which their
  authors set.
- `terraform` uses the dates from the Terraform and OpenTofu registries. Other
  registries give none, so their updates are deferred. Exempt them with
  `age_exclude`.

### Security fixes do not wait {#security-fixes}

When [OSV.dev](https://osv.dev) lists an advisory for a version the project
uses, the release that fixes it is taken at any age. Later releases still wait.
Only the age is waived: a fix that needs `bump = true`, or that
`exclude_packages` or `allowed_versions` leaves out, is still not taken.
This covers:

| Provider         | What is looked up                                                                                    | How a fix gets through                                                                                 |
| ---------------- | ---------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------ |
| `cargo`          | crates.io packages in `Cargo.lock`                                                                   | Only that release                                                                                      |
| `npm`            | Public packages in the JavaScript lockfile                                                           | Only that release                                                                                      |
| `uv`             | pypi.org packages in `uv.lock`                                                                       | A later `--exclude-newer-package` date for the package. Needs a uv version that has the option         |
| `bundler`        | rubygems.org gems in `Gemfile.lock`                                                                  | A second `bundle lock --update` for the gem, with a shorter cooldown                                   |
| `go`             | Modules in `go.mod` that `GOPRIVATE` and `GONOPROXY` do not cover. None with a `GOPROXY` of your own | Only that release, when what it requires is old enough                                                 |
| `composer`       | Releases on Packagist in `composer.lock`                                                             | Only that release, as an exception to Composer's cooldown                                              |
| `nuget`          | Packages from nuget.org with a version in the project's files                                        | Only that release                                                                                      |
| `github-actions` | Actions named by a version tag, or by a commit with a version comment                                | A second arbitre run for the action, which takes only the tag with the full version, such as `v46.0.1` |

uv and Bundler cannot name a single release, so mise checks the lockfile they
write. If they can only take the fix together with another release that is too
young, the fix waits and mise warns.

A fix can also be too young for the project's own `exclude-newer`. `uv sync --locked`
accepts it, but uv moves it back when it resolves again, such as for `uv add`, until
the fix is old enough. To prevent that, add the package to `exclude-newer-package`.

mise first gives uv all fixes together. If that does not work, it adds them one at
a time, in the order of the package names and starting with a package's newest fix,
and keeps each one that works with those before it. The others wait for the release
age, and mise warns. It tries each only once, so a fix that needs a later one, or one
that did not work, can wait too.

Bundler counts in whole days, so that can
happen when a gem has another release on the day of its fix.

Composer and NuGet packages can need others with a fix. If that brings in a release
that is too young, the fix waits. So does one for a NuGet package that shares its
version with others, unless they are all old enough at that version or it fixes them
too. A NuGet package that only `packages.lock.json` has is not looked up. When a fix
is not taken, mise warns.

An action on a moving tag such as `v4` gets fixes when the tag moves. mise treats
it as vulnerable only when every `v4` release is.

A fix that has an advisory of its own, one the locked version does not have,
waits too, unless a later release fixes both. If a lookup fails, mise warns, every
release waits, and other updates go on. Later runs do not move a fix back while it
is younger than the release age, unless it has an advisory that older releases may
not have. With the other providers, such as `maven` and `gradle`, every release waits.

mise sends OSV.dev the names and versions of the locked packages that come from
public registries, and no others. An npm package with a scope can be private, so
mise first asks the npm registry, without a token, whether anyone can see it. A
NuGet package counts as public when nuget.org has that version of it and none of the
project's other [sources](/dev-tools/deps.html#nuget-sources) has the package. If one of those cannot be asked,
the package is not looked up. For GitHub Actions mise downloads every advisory there
is and compares the versions itself, so it sends no names. If
[`url_replacements`](/configuration/settings.html#url_replacements) sends these
lookups to a mirror, its answers decide which releases skip the wait.

To take fixes every day and other updates less often,
[set a schedule](/dev-tools/update-automation.html#schedule).

Return to [automated updates](/dev-tools/upgrade-prs.html).
