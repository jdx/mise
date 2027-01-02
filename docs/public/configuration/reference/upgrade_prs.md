# `upgrade_prs` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`, experimental

groups that split `mise upgrade --pr` into one pull request each.

- `upgrade_prs.extends` (`string`): a shared file to take `[upgrade_prs]` from, which this table adds to and overrides: a `git::` URL of a TOML file that holds only `[upgrade_prs]`, such as "git::https://github.com/org/shared.git//upgrade-prs.toml", with `?ref=` for a branch, a tag or a commit other than the default branch. A group here comes before the shared ones, or changes the keys it sets in the shared group of its name.
- `upgrade_prs.minimum_release_age` (`string`): only upgrade to releases older than this duration (7d) or published before this date, in every group that does not set its own.
- `upgrade_prs.schedule` (`string | string[]`): the days, in UTC, on which `mise upgrade --pr` runs the regular updates of every group that does not set its own schedule: "daily", a day such as "monday", or a list of days. On the other days a group takes only security fixes. An empty list leaves only those. A group that --group names runs on any day. Choices: `"daily"`, `"monday"`, `"tuesday"`, `"wednesday"`, `"thursday"`, `"friday"`, `"saturday"`, `"sunday"`. Default: `"daily"`.
- `upgrade_prs.security` (`boolean`): on the days a group's schedule leaves out, open a pull request with only the updates that fix a known vulnerability; set to false to do nothing on those days. Default: `true`.
- `upgrade_prs.branch_prefix` (`string`): what each group's branch name starts with; the group's name follows it. Default: `"mise/upgrade-"`.
- `upgrade_prs.commit_message` (`string`): the first line of each group's commit message, which is also its pull request's title: a Tera template with `summary` (what mise changed, starting in lowercase, such as "update node to 26.15.0"), `group` (the group's name) and `breaking` (true in a breaking update's own pull request). Default: `"chore(deps): {{ summary }}"`.
- `upgrade_prs.fixup_authors` (`string[]`): author emails, such as a CI bot's, whose commits on top of mise's commit are fixups: mise keeps them while it has nothing new for the pull request and replaces them with its next update, instead of leaving the branch alone as it does for other commits. Matched without regard to case. A commit whose message ends with a `Mise-Upgrade-Fixup: <branch>` trailer is a fixup whoever made it.
- `upgrade_prs.automerge` (`boolean`): turn on auto-merge for the pull request of every group that does not set its own automerge. Default: `false`.
- `upgrade_prs.automerge_breaking` (`boolean`): also turn on auto-merge for pull requests with an update its provider calls breaking, in every group that has automerge and does not set its own automerge_breaking; without it those wait for review. Default: `false`.
- `upgrade_prs.release_notes` (`boolean`): comment the release notes of the new versions on each pull request, copied from the GitHub releases of the tools and packages it updates; set to false to leave them out. Default: `true`.
- `upgrade_prs.dashboard` (`boolean`): keep one issue in the repository that lists, for each group, its open pull requests, the releases waiting for minimum_release_age, the pull requests someone closed that are not opened again, and whether its last run failed; needs a token with write access to Issues. Default: `false`.
- `upgrade_prs.groups` (`table`): the groups, each opening its own pull request on the branch named after it.
- `upgrade_prs.groups.<key>` (`table`): one pull request: the tools and the dependency provider packages it takes, and how it upgrades them; any other key names a dependency provider (cargo, npm, bundler, go, poetry, uv, composer, nuget, maven, gradle, github-actions, docker, kubernetes, helm, git-submodule, nix, terraform, pip, or a `[deps.<name>.upgrade]` provider) and lists globs of the package names it takes.
- `upgrade_prs.groups.<key>.enabled` (`boolean`): false leaves the group out, such as one a shared file declares; what it would take goes to a later group.
- `upgrade_prs.groups.<key>.tools` (`string[]`): globs of the tools this group upgrades, as named in [tools]; a tool goes to the first group with bump or pin that matches it and to the first without, and the one with bump then only changes its requirement.
- `upgrade_prs.groups.<key>.exclude_tools` (`string[]`): globs of tools this group leaves to a later group.
- `upgrade_prs.groups.<key>.include_task_tools` (`boolean`): also take the tools that tasks declare in their own `tools`, by the same `tools` and `exclude_tools`, as `mise upgrade --include-task-tools` does. A task's tool is upgraded by itself, and with bump or pin its new version is written where the task declares it, except that a version from a template expression or a remote task file stays as it is, with a warning.
- `upgrade_prs.groups.<key>.same_version` (`boolean`): require one explicitly named Cargo crate and one tool to resolve to the same version before opening a pull request.
- `upgrade_prs.groups.<key>.schedule` (`string | string[]`): the days, in UTC, on which `mise upgrade --pr` runs this group's regular updates: "daily", a day such as "monday", or a list of days; overrides upgrade_prs.schedule. Choices: `"daily"`, `"monday"`, `"tuesday"`, `"wednesday"`, `"thursday"`, `"friday"`, `"saturday"`, `"sunday"`.
- `upgrade_prs.groups.<key>.security` (`boolean`): whether the group takes security fixes on the days its schedule leaves out; overrides upgrade_prs.security.
- `upgrade_prs.groups.<key>.bump` (`boolean`): upgrade past the configured ranges and write the new versions, as `mise upgrade --bump` and `mise deps upgrade --bump` do. Default: `false`.
- `upgrade_prs.groups.<key>.bump_when` (`string`): an expr-lang condition that bump and pin wait for, such as `semver(rust_version, ">1.97")`: while it is false, the group updates only within the configured ranges. It sees `rust_version`, the rust-version of the Cargo.toml in the group's directory, and `semver(version, range)` compares a version with a range as Cargo writes one.
- `upgrade_prs.groups.<key>.pin` (`boolean`): write the exact version each tool resolves to, as `mise upgrade --bump --pin` does; implies bump for tools. Default: `false`.
- `upgrade_prs.groups.<key>.breaking` (`"together" | "separate" | "grouped"`): "separate" opens a pull request of its own, on the <group `branch>--<provider>/<package>` branch, for each package update its provider calls breaking; "grouped" opens one for all of them, on the <group branch>--breaking branch; tools are never split. Default: `"together"`.
- `upgrade_prs.groups.<key>.dir` (`string`): the directory, relative to the project of the config that declares [upgrade_prs], whose config and dependencies this group upgrades; its tools are those that config declares.
- `upgrade_prs.groups.<key>.minimum_release_age` (`string`): only upgrade to releases older than this duration (7d) or published before this date; overrides upgrade_prs.minimum_release_age.
- `upgrade_prs.groups.<key>.age_exclude` (`string[]`): packages exempt from minimum_release_age: crates, npm, Composer, NuGet, Maven and Gradle packages, Go modules, GitHub Actions repositories, Docker images, Helm charts, git submodules, or Terraform providers and modules.
- `upgrade_prs.groups.<key>.exclude_paths` (`string[]`): project-relative files or directories the nuget, maven, gradle, docker, kubernetes, helm, terraform and pip providers skip.
- `upgrade_prs.groups.<key>.exclude_packages` (`string[]`): packages this group leaves as they are: globs of cargo, npm, go, bundler, composer, nuget, maven, gradle, poetry, uv, pip and `plan` provider packages, or the exact name of an action, reusable workflow, image, image:tag, chart, submodule, flake input, or Terraform provider or module; they do not go to a later group, and an excluded action is left alone by every group in the same directory. An update that would still move one, because another package needs a newer release of it, fails. Custom `run` providers update everything, so a group that takes one cannot set it.
- `upgrade_prs.groups.<key>.allowed_versions` (`table`): the versions this group may take of cargo or npm packages, by a glob of package names: a range as Cargo or npm writes one, such as typescript = "<7". Newer releases within the range still arrive. Only for groups that take no other provider.
- `upgrade_prs.groups.<key>.allowed_versions.<key>` (`string`)
- `upgrade_prs.groups.<key>.source_urls` (`string[]`): globs of the source repository URLs this group's packages come from, such as "https://github.com/jdx/*"; a package must match one as well as its provider's globs. Only cargo packages have one, read from each crate's `repository` with `cargo metadata`.
- `upgrade_prs.groups.<key>.verify` (`string`): a task to run after upgrading; the group opens no pull request if it fails.
- `upgrade_prs.groups.<key>.commit_message` (`string`): the first line of this group's commit message and its pull request's title; overrides upgrade_prs.commit_message.
- `upgrade_prs.groups.<key>.automerge` (`boolean`): turn on auto-merge for the group's pull request, so it merges once its required checks pass, by squash if the repository allows it, else a merge commit, else rebase, or on GitLab as the project is set up; a pull request with an update its provider calls breaking waits for review unless automerge_breaking is set; overrides upgrade_prs.automerge.
- `upgrade_prs.groups.<key>.automerge_breaking` (`boolean`): also turn on auto-merge for pull requests with an update its provider calls breaking, when the group has automerge; overrides upgrade_prs.automerge_breaking.
- `upgrade_prs.groups.<key>.<key>` (`string[]`)

## Examples

### `upgrade_prs`

```toml
[settings]
experimental = true

[upgrade_prs]
minimum_release_age = "7d"

[upgrade_prs.groups.tools]
tools = ["*"]

[upgrade_prs.groups.cargo]
cargo = ["*"]
bump = true
breaking = "separate"
```

### `upgrade_prs.extends`

```toml
[upgrade_prs]
extends = "git::https://github.com/myorg/shared.git//upgrade-prs.toml"

# change one key of a shared group
[upgrade_prs.groups.tools]
exclude_tools = ["terraform"]
```

### `upgrade_prs.groups`

```toml
# The aube tool and its crates in one pull request, every other crate in another
[upgrade_prs.groups.aube]
tools = ["aube"]
cargo = ["aube", "aube-*"]
bump = true

[upgrade_prs.groups.cargo]
cargo = ["*"]
bump = true
```

### `upgrade_prs.groups.<key>`

```toml
[upgrade_prs.groups.node-major]
tools = ["node"]
bump = true
verify = "test"
```
