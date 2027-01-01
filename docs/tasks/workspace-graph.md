---
description: "Infer projects and dependencies from Cargo, uv, Go, Gradle, and Node.js workspaces to run affected and upstream tasks in a monorepo."
socialDescription: "Infer monorepo projects from Cargo, uv, Go, Gradle, and Node.js workspaces to run affected tasks."
---

# Workspace project graph

mise can read Cargo, uv, Go, Gradle, and Node.js workspace manifests to learn which
projects a [monorepo](/tasks/monorepo.html) contains and how they depend on
each other. Use the graph to run tasks only in the projects a change affects, to
run a task in upstream projects first, and to import Node.js package scripts as
tasks.

The graph is separate from config roots. Config roots tell mise where task
configuration lives; the graph comes from ecosystem manifests, and a project
does not need its own `mise.toml` to appear in it.

[Change one package and predict the affected tests](/tasks/workspace-example.html)
in a small Node workspace. You can follow the exercise without installing
any npm dependencies.

## Set up the graph

Mark the repository root as a monorepo root and set `[monorepo].config_roots`:

```toml
# mise.toml at the repository root
monorepo_root = true

[monorepo]
config_roots = ["apps/*", "packages/*"]
```

Without [`config_roots`](/tasks/monorepo.html#explicit-config-roots), mise
falls back to its deprecated filesystem walk and prints a warning. Packages
appear in the graph whether or not they have a mise config. A glob such as
`packages/*` skips packages without one silently, but an explicit path to a
package without one prints a warning each time mise loads tasks.

Inspect the projects mise found:

```sh
mise tasks graph            # each project's ID, root, dependencies, and metadata
mise tasks graph --explain  # which provider and file contributed each project, edge, and task
mise tasks graph --json     # the same information as JSON
```

`--explain` also shows the provider and manifest behind each task field a
provider suggests, such as inputs or outputs. Values from
[`[monorepo.projects]`](#project-overrides) overrides are labeled
`configuration`. The JSON output has the same information in each project's
`provenance`, `dependency_provenance`, and `tasks` fields. Task suggestions
carry field-level provenance, so other tools can tell, for example, a
`turbo.json` output declaration from a root task default.

## Providers

| Provider | Detected from                                                     | Project ID                     | Dependency edges from                                                                                           |
| -------- | ----------------------------------------------------------------- | ------------------------------ | --------------------------------------------------------------------------------------------------------------- |
| Cargo    | A `[workspace]` table in the root `Cargo.toml`                    | `cargo:<package.name>`         | `path` dependencies, including `workspace = true` declarations                                                  |
| uv       | A `[tool.uv.workspace]` table in the root `pyproject.toml`        | `uv:<normalized project.name>` | `[tool.uv.sources]` entries with `workspace = true` or a `path`                                                 |
| Go       | `use` directives in the root `go.work`                            | `go:<module path>`             | `require` directives that name another module listed in `go.work`                                               |
| Gradle   | `include` directives in the root `settings.gradle(.kts)`          | `gradle:<project path>`        | `project(":x")` references in `dependencies {}` blocks                                                          |
| Node.js  | `pnpm-workspace.yaml`, or `workspaces` in the root `package.json` | `node:<package name>`          | `dependencies`, `devDependencies`, `optionalDependencies`, and `peerDependencies` that name a workspace package |

Project IDs come from ecosystem metadata, not from directories, so moving a
project does not change its ID. Every provider parses manifests directly:
`cargo`, `uv`, Python, `go`, Gradle, and the Node.js package managers do not need to be
installed to build the graph. Running an imported Node.js script does need its
package manager.

A dependency that resolves back to the same project does not create an edge. If
the inferred edges form a cycle, [`mise tasks graph`](/cli/tasks/graph.html)
reports it, and you can break it with a project override.

### Cargo workspaces

mise expands the workspace's `members` patterns, honors `exclude`, and includes
the root package when the workspace manifest also contains `[package]`. Path
dependencies inside the workspace root are included as implicit members, as
Cargo does. A path outside the workspace stays an external dependency and is not
added to the graph. Each package must have a `[package].name`.
`mise tasks graph` reports the package root and the root `Cargo.toml` as the
workspace-definition source.

Edges come from dependencies with a local `path` in the normal, development,
build, and target-specific dependency tables. Renamed dependencies resolve by
their path, and declarations with `workspace = true` take their path from the
root `[workspace.dependencies]` table. Version-only and registry dependencies
are ignored, as are path dependencies outside the workspace or beneath an
excluded path.

### uv workspaces

mise expands the `members` globs and honors `exclude`. The root project is
included when the root `pyproject.toml` has a `[project]` table; a virtual
workspace root without one is not a project. Each project must define
`[project].name`, and mise normalizes equivalent spellings such as
`my_package`, `my.package`, and `my-package` to one ID, `uv:my-package`.

Local directory sources under the monorepo root are also projects, even when
they are excluded from the uv workspace, so path dependencies keep their edges.

mise reads dependencies from `[project].dependencies`, optional dependency
groups, `[dependency-groups]`, and uv's legacy `dev-dependencies`. It adds an
edge only when the matching `[tool.uv.sources]` entry selects a workspace member
with `workspace = true` or points to a project directory in the repository with
`path`. Source declarations in the root apply to workspace members unless a
member overrides that dependency's source. When a source is an array with
environment markers, any local alternative adds the edge, because the graph does
not depend on the platform. Registry, Git, URL, wheel, source archive, and
external workspace sources add neither projects nor edges.

### Go workspaces

mise reads both single `use` directives and `use` blocks. Each listed directory
must contain a `go.mod` with a `module` directive. Modules outside the monorepo
root are ignored, because project roots in the graph are always relative to the
repository.

A module depends on another workspace module when its `go.mod` has a `require`
for that module's path, whether as a single `require` line or inside a
`require ( ... )` block. An `// indirect` requirement still adds the edge, and
no `replace` is needed. Requirements of modules outside `go.work` add no edges.

In workspace mode a module can import another workspace module without a
`require`, so `go.mod` cannot show every edge. Add those with an override:

```toml
[monorepo.projects."go:example.com/acme/api"]
depends_add = ["go:example.com/acme/lib"]
```

### Gradle workspaces

mise reads literal `include` directives from `settings.gradle` or
`settings.gradle.kts` at the monorepo root, in Groovy or Kotlin syntax. It never
runs Gradle or the wrapper. The project ID is Gradle's own project path, so
`:app` becomes `gradle::app`, `:services:person-service` becomes
`gradle::services:person-service`, and the root project is `gradle::`. The root
project, and a parent such as `:services` that `include(":services:api")`
implies, are included only when they have a build script of their own. A
`project(":x").projectDir = file("...")` remap sets the project root; otherwise
the root is the directory the path names. Roots that are absolute or contain `..`
are skipped, because project roots are always relative to the repository.

Edges come from literal `project(":lib")`, `project(path: ":lib")`, and
`project(path = ":lib")` references inside a top-level `dependencies {}` block of
a project's build script. Dependencies added from `subprojects {}`,
`allprojects {}`, `project(":x") {}`, or convention plugins are not seen; add
them with [project overrides](#project-overrides). `includeBuild`, version
catalogs, and type-safe project accessors are not read. A change to the settings
script affects every project.

Gradle settings are executable scripts, so mise does not guess. If `include`
takes anything but a string literal (a variable, interpolation, concatenation,
or a loop over the file system), if an `include` is conditional or inside a
block, if a `projectDir` is anything but a
`file("...")` literal, or if both settings scripts exist, mise reports an error.
Declare the projects under `[monorepo.projects]` to take over from the provider:

```toml
[monorepo.projects."gradle::app"]
root = "app"

[monorepo.projects."gradle::lib"]
root = "lib"
```

### Node.js workspaces

mise finds npm, pnpm, Yarn, and Bun workspace packages from:

- `pnpm-workspace.yaml`
- the `workspaces` array in the root `package.json`
- the single-pattern string form of `workspaces`
- the Yarn Classic object form, `workspaces.packages`

When both files exist, `pnpm-workspace.yaml` defines membership. A root
`package.json` that has a `name` is also a project for every package manager, so
its `scripts` can be run like any other package's.
Positive and negative patterns, recursive `**` globs, and brace patterns such as
`packages/{web,api}` are supported. Discovery skips `.git` and `node_modules`
but does not read `.gitignore` or `.ignore` files.

Each package must have a `name` in its `package.json`. `mise tasks graph` also
reports the package root, the workspace-definition file, and the detected
package manager.

A dependency creates an edge when its name exactly matches another workspace
package. Version strings are opaque: `workspace:*`, `catalog:`, `*`, a version
range, or any other form creates the same edge, and mise does not resolve or
compare them. All four dependency kinds count, including development
dependencies. Use `depends`, `depends_add`, or `depends_remove` in a project
override when the build relationship should differ from the manifests.

#### Without a workspace {#node-without-workspace}

When [`task.auto_infer`](#node-package-scripts) includes `node` and neither
`pnpm-workspace.yaml` nor `workspaces` declares a workspace, the projects are the
root `package.json` and the `package.json` of each directory in
[`[monorepo].config_roots`](/tasks/monorepo.html#explicit-config-roots). You do
not need to add `workspaces` to run their scripts.

A `package.json` is skipped if it has no usable `name`, cannot be read, or uses
a name an earlier directory already uses. mise warns about each one, except a
`package.json` with neither a `name` nor `scripts`. Each package's `packageManager` field and lockfile pick
its package manager, before the root's. A root project owns the files outside
every other project, so a change to one of them selects the root, not every
project, under [`--affected`](#affected-tasks). That includes a root lockfile:
without a workspace it locks only the root package.

## Run affected tasks {#affected-tasks}

[`mise run --affected <task>`](/cli/run.html) runs a task only in the projects
that changed, and in the projects that depend on them. A change is a commit
between two Git revisions, or an edit in your working tree:

```sh
# Run build in projects changed by HEAD or by uncommitted edits
mise run --affected build

# Only what you have not committed yet
mise run --affected --affected-uncommitted --affected-untracked build

# Show why each project was selected, without running anything
mise run --affected --affected-explain --dry-run build

# Print the selection as JSON without running tasks
mise run --affected --affected-json build

# Compare explicit revisions
mise run --affected --affected-base origin/main --affected-head HEAD test
```

A bare task name such as `build` means `//...:build`, the task of that name in
every project. mise combines three sources of change:

- committed changes, on the head side of `<base>...<head>` since the merge
  base;
- uncommitted changes, the staged and unstaged edits to tracked files compared
  with `HEAD`;
- untracked files, the new files that your `.gitignore` does not exclude.

The working tree only counts when the head revision is the commit you have
checked out. With a different `--affected-head`, mise compares just the
committed range. In CI the working tree is normally clean, so the result is the
same as the committed range.

Name the sources you want to narrow the selection. Naming any of them leaves
out the rest, and they combine:

| Flag                     | Environment variable        | Counts                     |
| ------------------------ | --------------------------- | -------------------------- |
| `--affected-committed`   | `MISE_AFFECTED_COMMITTED`   | the committed range        |
| `--affected-uncommitted` | `MISE_AFFECTED_UNCOMMITTED` | staged and unstaged edits  |
| `--affected-untracked`   | `MISE_AFFECTED_UNTRACKED`   | untracked, unignored files |

Use `--affected-committed` for a reproducible run that ignores whatever is in
your working tree. `--affected-uncommitted` and `--affected-untracked` fail when
the head revision is not the current checkout.

How mise maps each changed file to affected projects:

| Changed file                                                                                                                            | Projects selected                                                                                                                                                                                                                                                                                                                                                                      |
| --------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| File inside a project                                                                                                                   | The deepest project root containing the file.                                                                                                                                                                                                                                                                                                                                          |
| File matching [`monorepo.affected_ignore`](#affected-ignore)                                                                            | None, unless the file also matches `task_config.global_inputs`.                                                                                                                                                                                                                                                                                                                        |
| File included via [`include`](/configuration.html#include)                                                                              | Every project whose config includes it, plus projects nested below that config's directory (so a shared `toolsets/go.toml` selects only the projects that include it). A file outside every project still selects every project when no project includes it, when a config outside every project (such as the root `mise.toml`) includes it, or when mise could not read every config. |
| Root workspace manifest belonging to no project                                                                                         | Only the projects of the matching provider ([details](#affected-root-manifests)).                                                                                                                                                                                                                                                                                                      |
| `pnpm-lock.yaml`, `uv.lock`, or `Cargo.lock`                                                                                            | Only the projects whose lockfile entries changed ([details](#affected-lockfiles)).                                                                                                                                                                                                                                                                                                     |
| Any other file outside every project, or a file matching [`task_config.global_inputs`](/tasks/caching.html#inputs-shared-by-every-task) | Every project.                                                                                                                                                                                                                                                                                                                                                                         |

For every selected project, mise also selects every project that depends on it,
directly or through other projects. It then runs the matching tasks in those
projects. Their dependencies run as usual, so a selected task can still run a
prerequisite in an unchanged project.

### Lockfile attribution {#affected-lockfiles}

For `pnpm-lock.yaml`, `uv.lock`, and `Cargo.lock`, mise compares the lockfile at
the merge base with the target revision (or your working tree when it counts)
and selects only the projects affected by changed entries:

| Lockfile         | Attribution rule                                                                                                                                                                                                                                                                                                                                                       |
| ---------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `Cargo.lock`     | Each Cargo workspace member that depends, directly or transitively, on a package whose entry was added, removed, or changed.                                                                                                                                                                                                                                           |
| `uv.lock`        | Each uv workspace member that depends, directly or transitively, on a package whose entry was added, removed, or changed. A virtual uv workspace root without `[project]` installs its `[dependency-groups]` into the shared environment, so changes to those packages select every uv project; declare a group in the members that use it to scope selection to them. |
| `pnpm-lock.yaml` | Each Node.js workspace package whose lockfile entries changed. pnpm 11 and later can write `pnpm-lock.yaml` as two YAML documents, the first locking pnpm itself and config dependencies; a change to that first document selects every Node.js project.                                                                                                               |

If a change cannot be attributed to specific projects, mise falls back to
selecting every project of that ecosystem. This happens when the lockfile does
not parse, is newly added or deleted, adds or removes a workspace member,
changes fields outside the package list, or changes a package no workspace
member depends on. Other lockfiles count as ordinary files.

### Tasks that depend on or read another project {#affected-task-edges}

A matching task is also selected, whatever its project, when:

- a task it depends on through `depends`, directly or transitively, is
  affected. A test with `depends = ["//lib:build"]` runs after a change in
  `lib`;
- a changed file matches its `sources`, such as `../api/openapi.json`. Only
  files Git reports as changed can match, so list the generating task in
  `depends` to follow a generated or ignored file. Files that match
  `affected_ignore`, and lockfiles and root workspace manifests that mise
  attributes to projects, do not count. A `sources` entry that uses the task's
  arguments is not matched.

mise does not fetch a remote task only to read its script headers. For a
matched remote task, `sources` count only from its TOML definition, and header
`depends` are read only when the TOML definition has `depends` too. A remote
task reached as a dependency is fetched, so its headers count. So do
those of a matched task that `--tag` makes mise fetch to read its header tags.

If mise cannot resolve a task's dependencies, it warns and does not select the
task through them.

This selects the task and the tasks that depend on it. It adds no edge to the
project graph, so the other tasks in its project stay unselected.

A config root without a manifest or a
[`[monorepo.projects]`](#project-overrides) entry is not a project. Its tasks
are selected as above, when a change selects every project, and, for a config
root below the monorepo root, when a file in it changes.

Outside a monorepo root, `--affected` has no projects to select, so it selects
tasks by their `sources` instead. See
[Run the tasks a change affects](/tasks/ci.html#affected-tasks).

`--affected-explain` prints each selected project with the reasons it was
selected (`changed path`, `workspace-global path`, `lockfile change`,
`workspace manifest`, `included config`, or `depends on affected project`), then each matched task and its project:

```text
Affected projects (HEAD~1...HEAD):
  node:@acme/ui (packages/ui)
    changed path: packages/ui/index.js
  node:@acme/web (apps/web)
    depends on affected project: node:@acme/ui
Affected tasks:
  node:@acme/web#build
    affected project: node:@acme/web
  node:@acme/ui#build
    affected project: node:@acme/ui
```

`--affected-json` prints the same selection as an object with the `base` and
`head` revisions, the affected `projects` with their roots and reasons, and the
matched `tasks` with their project IDs.

A task that is selected outside an affected project has an empty `projects`
list and lists its `reasons` (`changed-source`, `affected-dependency`,
`changed-path`, or `global-path`). Its `dependencies` are `null` when mise cannot
resolve them. `--affected-explain` prints the same under
the task.

Each task also lists its `dependencies`: every task that running it also runs,
through `depends` and `depends_post`, transitively, with the projects that own
each one. A dependency can belong to a project that is not affected. A CI
planner can use this to restore the caches a task needs, or to skip a job for a
selected task that another selected task already runs. With `--skip-deps` the
list is empty, since nothing else runs.

```json
{
  "name": "//crates/app:build",
  "projects": ["cargo:app"],
  "dependencies": [
    { "name": "//crates/other:prepare", "projects": ["cargo:other"] }
  ]
}
```

mise picks the revisions in this order:

1. `--affected-base` and `--affected-head`.
2. `MISE_AFFECTED_BASE` and `MISE_AFFECTED_HEAD`.
3. CI metadata. In GitHub Actions, the base is `origin/$GITHUB_BASE_REF`, which
   is set for pull requests, and the head is `$GITHUB_SHA`. In GitLab CI, the
   base is `$CI_MERGE_REQUEST_DIFF_BASE_SHA` or
   `origin/$CI_MERGE_REQUEST_TARGET_BRANCH_NAME`, and the head is
   `$CI_COMMIT_SHA`.
4. `HEAD~1` and `HEAD`.

Both revisions must exist in the clone, so fetch enough history in CI, for
example with `fetch-depth: 0` in `actions/checkout`.

### Narrow the work inside a task {#affected-env}

mise picks which tasks run. A tool such as Vitest can narrow the work further
inside each one. Under `--affected`, every task in the run, dependencies
included, gets these variables:

| Variable             | Value                           |
| -------------------- | ------------------------------- |
| `MISE_AFFECTED`      | `1`                             |
| `MISE_AFFECTED_BASE` | The base revision mise resolved |
| `MISE_AFFECTED_HEAD` | The head revision mise resolved |

```mise-toml
[tasks.test]
outputs = [] # never skip the task as up to date
cache = { enabled = false }
run = '''
if [ "${MISE_AFFECTED:-}" = 1 ]; then
  exec vitest run --changed="$MISE_AFFECTED_BASE"
fi
exec vitest run
'''
```

```sh
mise run --affected --affected-base origin/main '//packages/...:test'
```

The revisions are the names mise was given or picked, such as `origin/main` or
`HEAD~1`, not commit hashes. They are set whichever
[sources of change](#affected-tasks) count, and the tool applies its own rules
to choose what to run.

A `mise run` that one of these tasks starts inherits the variables, and if it
passes `--affected` it compares the same base and head by default.

::: warning
mise cannot tell that a script narrowed its work: a successful narrowed run
counts as a full one, so [`sources`](/tasks/caching.html) or the artifact cache
can skip a later full run. Keep `outputs = []` and `cache = { enabled = false }`
on a task that narrows its work. Leaving `sources` out is not enough, because
[`task_config.global_inputs`](/tasks/task-configuration.html#task_config.global_inputs)
adds them to every task. Listing these variables in `cache.env` is not enough
either: it keys on a name such as `origin/main`, which stays the same when the
commit it points to changes.
:::

### Files that select no project {#affected-ignore}

A file outside every project, such as `README.md` or `LICENSE`, selects every
project. List the files that should not in `affected_ignore`, relative to the
monorepo root:

```toml
[monorepo]
affected_ignore = ["README.md", "LICENSE", ".github/renovate.json", "**/docs/**/*.md"]
```

Entries use the same glob syntax as task
[`sources`](/tasks/caching.html), so `*.md` matches a Markdown file in any
directory and a `!` prefix excludes a path. The setting applies to every
changed file, whether or not a project owns it, so `**/docs/**/*.md` also keeps
edits to a project's own docs from selecting that project. `--affected-explain`
and `--affected-json` do not list an ignored file.

A file that matches both `affected_ignore` and `task_config.global_inputs` is
not ignored: declaring it a global input is the more specific statement. With
`affected_ignore = ["*.md"]` and `global_inputs = ["CHANGELOG.md"]`, a change to
`CHANGELOG.md` selects every project and a change to `README.md` selects none.

### Root workspace manifests {#affected-root-manifests}

When no project is rooted at the monorepo root, the files that define a
workspace belong to no project. Rather than select every project, mise selects
the projects of the provider that reads the file, provided that provider has
projects in this monorepo:

| Changed file                                                 | Selects          |
| ------------------------------------------------------------ | ---------------- |
| `Cargo.toml`                                                 | Cargo projects   |
| `pyproject.toml`                                             | uv projects      |
| `go.work`, `go.work.sum`                                     | Go projects      |
| `package.json`, `pnpm-workspace.yaml`, `aube-workspace.yaml` | Node.js projects |

When the provider has no projects, such as an unrelated `Cargo.toml` in a
monorepo with only Node.js projects, the file is an ordinary unowned file and
selects every project.

`--affected-explain` shows the reason as `workspace manifest` (`workspace-manifest`
in `--affected-json`). Projects that depend on a selected project are selected
as usual. A root manifest that matches `task_config.global_inputs` still selects
every project.

If a project is rooted at the monorepo root, for example a root `package.json`
with a `name`, that project owns the file and mise selects it and its dependents
only, as for any other project's file.

## Node.js package scripts {#node-package-scripts}

mise can import the `scripts` of every Node.js workspace package as tasks, so
packages do not need their own `mise.toml`. A repository
[without a workspace](#node-without-workspace) works too. Turn it on in the monorepo root
config:

```toml
[settings]
task.auto_infer = ["node"]
```

An imported task is named after the project ID, `#`, and the script name. Its
monorepo path also works, so path patterns select it too:

```sh
mise run 'node:@acme/web#build'
mise run //apps/web:build
mise //...:test
```

The task runs `<package manager> run <script>` in the package directory and
passes task arguments through. npm gets a `--` after the script name, which it
needs to pass flags to the script. mise picks the package manager from
`pnpm-workspace.yaml`, then the root `packageManager` field, then the lockfile
(`bun.lock` or `bun.lockb`, `pnpm-lock.yaml`, `yarn.lock`, `package-lock.json`
or `npm-shrinkwrap.json`), and falls back to npm. The package manager must be on
`PATH`, for example through `[tools]`. [`mise tasks info`](/cli/tasks/info.html)
shows the package's `package.json` as the task's source.

What mise imports is text, not configuration, so it is never rendered as a
[template](/templates.html). A script's body is shown as the task's description
exactly as written. A script is skipped with a warning when its name, its
package's path, or the `turbo.json` patterns and dependencies that apply to it
contain template syntax (<span v-pre>`{{`, `{%` or `{#`</span>), because mise
renders a task's command, aliases, sources, outputs and dependencies.

An explicit mise task at the package's monorepo path replaces the imported
script. Both names then run the explicit task.

## Root task defaults

Use `[monorepo.task_defaults.<name>]` in the root `mise.toml` to give every
project's task of that name the same defaults:

```toml
[monorepo.task_defaults.build]
sources = ["src/**", "package.json"]
outputs = ["dist/**"]
cache = { enabled = true }

[monorepo.task_defaults.test]
env = { NODE_ENV = "test" }
```

The defaults apply to imported tasks such as `node:@acme/web#build` and to
explicit mise tasks such as `//apps/web:build`, in every project of the graph,
every config root, and every project added by an override. They fill only
fields that the task leaves unset.

A default can also hold how the command runs. Here every stack's `compose` task
gets the terminal, so `logs -f` and `exec -it` work, and flags such as `--help`
reach `docker compose`:

```toml
[monorepo.task_defaults.compose]
run = "docker compose"
raw = true
raw_args = true
```

A project whose task should not use the terminal sets `raw = false`.

### Add a task to every config root {#create-task-in-every-config-root}

A default only changes tasks that exist, so each project still has to declare an
empty `[tasks.compose]` to use the one above. With `create = true`, mise adds the
task to every directory in
[`[monorepo].config_roots`](/tasks/monorepo.html#explicit-config-roots) that does
not declare it:

```toml
monorepo_root = true

[monorepo]
config_roots = ["stacks/*/", "stacks/media/*/"]

[monorepo.task_defaults.compose]
create = true
run = "docker compose"
raw = true
raw_args = true
```

```sh
mise //stacks/media/video:compose up -d
cd stacks/media/video && mise run compose logs -f
```

The task is the same as the one an empty `[tasks.compose]` in that config root
would give: it has the config root's name, runs in its directory, and uses its
`[env]` and tools. `^compose` dependencies and wildcards such as `//...:compose`
find it.

- **A config root needs no `mise.toml`.** The task then uses the configs of the
  directories above it. A directory that a glob matches gets no task if it has no
  mise config or tasks of its own and is hidden or only contains other config
  roots, such as `stacks/media` here. To add the task there too, list the
  directory by its path.
- **A config root that has the task keeps its own**, whether it is a TOML task, a
  script, or an alias of another task. That is also how one config root opts out:
  it declares `[tasks.compose]` with its own `run`. Or leave the directory out of
  `config_roots`.
- **An imported package script of the same name is replaced**, as it is by any
  explicit task.
- **The monorepo root gets the task** only if `config_roots` contains `"."`.
- **The default needs something to run**: `run`, `run_windows`, `file`, `depends`,
  or `depends_post`. Without one, mise prints a warning and creates nothing.

Projects that only a workspace provider or `[monorepo.projects]` adds are not
config roots, so they get no created task.

### Task definition precedence

mise resolves a task definition in two stages. First, an explicit project task
replaces an imported task with the same project and task name, and the imported
task's project-ID name becomes an alias for it.

Then mise fills unset fields in this order, from highest to lowest precedence:

1. The task's own fields, from project configuration or from the provider.
2. A [task template](/tasks/templates.html) named by `extends`, for an explicit
   task that uses one.
3. The matching `[monorepo.task_defaults.<name>]` entry.

Map fields such as `env`, `vars`, and `tools` merge across these layers, and the
higher layer wins for each entry. Collection fields such as `depends`,
`sources`, and `outputs` take the whole value from the highest layer that
defines them. These follow the
[task template merge rules](/tasks/templates.html#merge-semantics), with one
exception: a root task default supplies `usage` only to a task that has none,
while a template named by `extends` adds its usage spec ahead of the task's.

For example, an imported script keeps its own command when the root default
also defines `run`, but it inherits cache inputs and environment entries the
provider did not set. If a project later defines that task explicitly, the
explicit command replaces the script, and a named template fills its missing
fields before the root default does.

## Provider task suggestions

A provider can add task configuration when the ecosystem metadata states it
unambiguously:

- input patterns relative to the project, which become task `sources`;
- output patterns relative to the project, including an explicit declaration
  that a task writes no files;
- whether the [artifact cache](/tasks/caching.html#enable-artifact-caching) is
  enabled;
- task dependencies within the project and `^task` dependencies.

Suggestions are part of the imported task, so they have the same precedence as
the provider's command. A matching explicit task replaces them; otherwise task
templates and root task defaults fill only the fields the provider left unset.
Providers leave a field unset when their metadata is not authoritative, and mise
never guesses outputs or cacheability from a command string.

The Node.js provider reads `inputs`, `outputs`, `cache`, and `dependsOn` from
the `tasks` in the root `turbo.json`. A `<package>#<task>` entry takes precedence
over a plain `<task>` entry. Patterns that mise cannot reproduce exactly, such
as those containing `$TURBO_ROOT$`, are left unset so a task template or root
task default can supply them.

## Upstream task dependencies

Prefix a dependency with `^` to run that task in upstream projects first. A root
task default usually applies this across the workspace:

```toml
[monorepo.task_defaults.build]
depends = ["^build"]
```

Running `node:@acme/web#build` now runs `build` in every project that
`@acme/web` depends on before it builds `@acme/web`. mise follows the whole
project graph, including through projects that have no `build` task, and skips
projects that lack the task. For a config root that is not in the project graph,
`^build` does nothing.

`^` works only in `depends`. mise rejects it in `depends_post` and `wait_for`,
which do not describe prerequisite work. Upstream dependencies work with
imported and explicit tasks and use the same scheduler as other `depends`
entries, with cycle detection, deduplication, parallel execution, and
propagation of [cache keys](/tasks/caching.html#what-goes-into-the-cache-key).

## Upstream sources

A lockfile records a workspace member by its path, not its contents, so listing
`uv.lock`, `bun.lock`, `Cargo.lock` or another lockfile in `sources` does not
make a task stale when the code of a member it uses changes. `--affected`
selects the task, and the up-to-date check then skips it. Prefix a glob in
`sources` with `^` to apply it to every upstream project:

```toml
[tasks.test]
run = "uv run --frozen pytest"
sources = ["src/**", "tests/**", "pyproject.toml", "../../uv.lock", "^src/**"]
```

If the project depends on `packages/store`, which depends on `packages/model`,
`^src/**` stands for `../model/src/**` and `../store/src/**`. A change in either
now runs the test. `mise tasks info <task>` shows the expanded list.

You choose which files of an upstream project count, so its tests or README need
not make its dependents stale. Upstream projects with another layout need
another entry, such as `^lib/**` or `^pyproject.toml`. An entry that matches
nothing in a project adds nothing for it.

`!^` excludes files from every upstream project, and as with other
[exclusions](/tasks/incremental-builds.html#excluding-sources) it applies to the
entries before it:

```toml
sources = ["src/**", "^src/**", "!^src/**/*_test.go"]
```

A task's project is the one whose config defines it, not the one its `dir` points
to. Define the task in the project's own `mise.toml`: in the root config, a task with
`dir = "packages/api"` does not get the upstream projects of `packages/api`.

A task whose project has no upstream projects drops its `^` entries, so a task
template or root task default can use them for every project. If nothing is left
in `sources`, the task runs every time. When a project joins or leaves the upstream
projects, the task runs if a `^` entry selects a file in it, and is skipped otherwise.

`^` works in the `sources` of tasks, task templates and root task defaults. It
does not work in `task_config.global_inputs` or `task_config.input_groups`. It
requires `monorepo_root = true`.

## Project overrides

Use `[monorepo.projects]` in the root `mise.toml` to correct or extend what the
providers inferred. Quote project IDs, because they contain `:`:

```toml
[monorepo.projects."node:@acme/web"]
root = "apps/web"
depends_add = ["custom:docs"]
depends_remove = ["node:@acme/legacy"]

[monorepo.projects."custom:docs"]
root = "docs"
metadata = { kind = "documentation" }
```

| Field            | Effect                                                                                             |
| ---------------- | -------------------------------------------------------------------------------------------------- |
| `remove`         | `true` removes the project and every edge connected to it; it cannot be combined with other fields |
| `root`           | Replaces the inferred root, or adds a project when the ID is new                                   |
| `metadata`       | Replaces the inferred metadata                                                                     |
| `depends`        | Replaces the whole inferred dependency set                                                         |
| `depends_add`    | Adds edges, after any `depends` replacement                                                        |
| `depends_remove` | Removes edges, after any `depends` replacement                                                     |

A new project needs a namespaced ID, such as `custom:docs`, and a `root`. The
same dependency cannot be both added and removed. The final graph must reference
only existing project IDs and must not contain cycles; diagnostics name the
projects involved and the override fields that can repair the graph.

If a provider cannot read its workspace metadata, [`mise tasks graph`](/cli/tasks/graph.html)
and `mise run --affected` fail with the provider's error. Declaring a project in
that provider's namespace, such as `go:example.com/acme/api`, takes over from the
provider: its discovery error is then ignored, and the projects you declare
become the provider's whole contribution.
