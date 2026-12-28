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
`mise deps upgrade github-actions` and `mise deps upgrade docker` do. A `docker`
group reads [Dockerfiles, Compose files and workflows](/dev-tools/deps.html#docker-images);
use `exclude_paths` to leave out files it should not change. Images in Kubernetes
manifests need a [`kubernetes`](/dev-tools/deps.html#kubernetes) group. The
`actions` group uses [arbitre](/dev-tools/deps.html#github-actions), and
relocks `.github/workflows/actions.lock` with `gh-actions-lock` when the
repository tracks one. mise installs the latest release of both when the project
has neither; `mise use arbitre gh-actions-lock` picks the versions.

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

| Key                   | Type     | Default                                         | What it does                                                                                                                            |
| --------------------- | -------- | ----------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------- |
| `minimum_release_age` | string   |                                                 | Minimum release age (such as `"7d"`) or cutoff date for every group that does not set its own                                           |
| `branch_prefix`       | string   | `"mise/upgrade-"`                               | Prefix for every group's branch name; the group name follows it                                                                         |
| `commit_message`      | string   | <code v-pre>"chore(deps): {{ summary }}"</code> | [Tera](/templates.html) template for each group's commit subject and PR title                                                           |
| `fixup_authors`       | string[] | `[]`                                            | Commit author emails treated as [fixups](/dev-tools/update-automation.html#let-a-ci-job-fix-a-pull-request), matched case-insensitively |
| `automerge`           | bool     | `false`                                         | Turn on [GitHub auto-merge](/dev-tools/update-automation.html#auto-merge) for every group that does not set its own `automerge`         |
| `automerge_breaking`  | bool     | `false`                                         | With `automerge`, also turn it on for breaking updates split off by `breaking = "separate"`, in every group that does not set its own   |
| `release_notes`       | bool     | `true`                                          | [Comment the release notes](/dev-tools/upgrade-prs.html#release-notes) of the new versions on each pull request                         |
| `dashboard`           | bool     | `false`                                         | Keep [one issue](/dev-tools/update-automation.html#dependency-dashboard) with the state of each group                                   |
| `groups`              | table    | `{}`                                            | Named groups under `[upgrade_prs.groups.<name>]`, matched in the order written                                                          |

### Group keys

Each `[upgrade_prs.groups.<name>]` table accepts these keys. A group name may
contain letters and digits with a single `.`, `_`, or `-` between them.

| Key                   | What it does                                                                                                                                                                                                                               |
| --------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `tools`               | Globs of tools the group upgrades, as named in `[tools]`                                                                                                                                                                                   |
| `exclude_tools`       | Globs of tools this group leaves to a later group                                                                                                                                                                                          |
| `<provider>`          | Globs of that provider's packages, such as `cargo = ["serde*"]`, `npm = ["*"]`, `go`, `bundler`, `uv`, `github-actions`, `docker`, `kubernetes`, `helm`, `git-submodule`, `nix`, `terraform`, or a custom `[deps.<name>.upgrade]` provider |
| `bump`                | Upgrade past configured ranges, as `mise upgrade --bump` does for tools and `mise deps upgrade --bump` does for `cargo`, `npm`, `docker`, `kubernetes`, `helm`, `github-actions`, `git-submodule`, `terraform`, and `plan` providers       |
| `pin`                 | Write the exact resolved version for each tool; implies `bump` for tools                                                                                                                                                                   |
| `breaking`            | `"together"` (default) or `"separate"` to open a dedicated pull request for each breaking package update                                                                                                                                   |
| `dir`                 | Run the group in this directory, relative to the project of the config declaring `[upgrade_prs]`; its tools are those that directory's config declares                                                                                     |
| `minimum_release_age` | Overrides `upgrade_prs.minimum_release_age` and, for tools, the `minimum_release_age` setting; a tool's own `minimum_release_age` option still wins                                                                                        |
| `age_exclude`         | Crates, npm packages, GitHub Actions repositories, Docker images, Helm charts, submodules, or Terraform providers and modules exempt from `minimum_release_age`                                                                            |
| `exclude_paths`       | Project-relative files or directories the `docker`, `kubernetes`, `helm`, and `terraform` providers skip                                                                                                                                   |
| `exclude_packages`    | Packages, actions, images, Helm charts, submodules, flake inputs, or Terraform providers and modules [left as they are](#hold-packages-back); they do not fall through to a later group                                                    |
| `allowed_versions`    | The versions the group may take of `cargo` or `npm` packages, such as `{ typescript = "<7" }`; see [Hold packages back](#hold-packages-back)                                                                                               |
| `source_urls`         | Globs of repository URLs that `cargo` packages must come from, such as `["https://github.com/jdx/*"]`, read via `cargo metadata`                                                                                                           |
| `verify`              | Task to run after upgrading (as `--pr-verify`, without GitHub token variables); the group opens no pull request if it fails                                                                                                                |
| `commit_message`      | Overrides `upgrade_prs.commit_message` for this group                                                                                                                                                                                      |
| `automerge`           | Overrides `upgrade_prs.automerge` for this group; split-off breaking updates wait for review unless `automerge_breaking` is set                                                                                                            |
| `automerge_breaking`  | Overrides `upgrade_prs.automerge_breaking` for this group; it has no effect without `automerge`                                                                                                                                            |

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
  `go.mod`, `bundler` matches gems in `Gemfile.lock`, `docker` and
  `kubernetes` match image names, `helm` matches chart names, `git-submodule` matches the names in `.gitmodules`, `nix` matches the inputs in `flake.nix`, `terraform` matches providers and modules, such as `hashicorp/*`, and `github-actions` and custom `plan` providers match packages with
  an available update.
- `uv` and custom providers with a `run` command update their files as a whole,
  so a group must take them with `["*"]` and cannot combine them with
  `bump = true`.
- Without `bump`, the first group taking all of a provider's packages refreshes
  the lockfile as `mise deps upgrade` does. A partial subset updates only those
  packages for `cargo`, `bundler`, `go`, `github-actions`, `docker`, `kubernetes`,
  `helm`, `git-submodule`, `nix`, `terraform`, and `plan` providers; `npm` refreshes its lockfile whole and requires `bump = true` for
  a subset.
- A `terraform` group without `bump` takes only the providers in lock files. Modules
  and other providers go to a later group with `bump = true`.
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

- For `cargo`, `npm`, `go`, `bundler`, and custom `plan` providers, each entry is
  a glob of package names.
- For `github-actions`, `docker`, `kubernetes`, `helm`, `git-submodule`, `nix`,
  and `terraform`, each entry is the exact name of an action, reusable workflow,
  image (`name` or `name:tag`), chart, submodule, flake input, provider, or module.
- `uv` and custom `run` providers update everything they lock, so a group that
  takes one of them cannot set it.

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
warning. Use `age_exclude` on a group to exempt specific crates, npm packages,
GitHub Actions repositories, Docker images, or Helm charts from the cooldown.

Some package managers have constraints on release-age filtering:

- `go` (`go get`) and custom `[deps.<name>.upgrade]` providers using `run`
  cannot hold back releases. Built-in groups set `minimum_release_age = "0s"`
  for them automatically; in custom groups, set `minimum_release_age = "0s"` on
  the group that takes them. In [single-PR mode](/dev-tools/update-automation.html#single-pull-request), passing
  `--minimum-release-age` with `--deps` stops the run when the project contains
  one of these providers (for Go, a `go.mod` and `go.sum`).
- `nix` cannot either, because a lock does not say when a revision reached its
  branch, and built-in groups set `"0s"` for it too. In a custom group, give
  flake inputs a group of their own with `minimum_release_age = "0s"`.
- `cargo` enforces a release age starting with Cargo 1.97. In built-in groups
  without an explicit `minimum_release_age`, older Cargo takes the newest
  release with a warning. With an explicit `minimum_release_age` (including in
  custom groups), older Cargo reports an error; set
  `minimum_release_age = "0s"` on Cargo groups instead.
- `bundler` requires a Bundler version that supports `bundle lock --cooldown`
  (rounded up to whole days).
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

Return to [automated updates](/dev-tools/upgrade-prs.html).
