---
description: "Look up the accepted forms, defaults and failure behavior of depends, depends_post and wait_for."
---

# Task dependency fields {#order-tasks}

Use this reference when writing a task definition. To decide which field
fits, [compare ordering options](/tasks/architecture.html#choose-a-dependency-type).

## Ordering

All three fields default to an empty list. Each accepts a single string or
a list of entries. A missing task is an error unless the entry sets
`optional = true`.

| Field                                                       | Example                      | Effect                                           |
| ----------------------------------------------------------- | ---------------------------- | ------------------------------------------------ |
| [`depends`](#depends)                                       | `depends = "build"`          | Require a successful build first.                |
| [`wait_for`](/tasks/dependency-order.html#wait-for)         | `wait_for = ["build"]`       | Wait only if the run already includes the build. |
| [`depends_post`](/tasks/dependency-order.html#depends-post) | `depends_post = ["cleanup"]` | Schedule cleanup after this task finishes.       |

For arguments, distinguish two dependencies (`depends = ["build", "test"]`)
from a single command with an argument (`depends = [["build", "--release"]]`).

### `depends`

Type: `string | (string | string[] | { task?: string, tag?: string | string[], args?: string[], env?: { [key]: string }, optional?: bool })[]`
(a table entry requires `task`, `tag`, or both).

Tasks that must succeed before this task runs. Each entry is a task name, an
alias, or a [pattern](/tasks/running-tasks.html#wildcards) such as `lint:*`,
optionally with arguments. Write it as one string (`"build --release"`), as an
array (`["build", "--release"]`), or as a table
(`{ task = "build", args = ["--release"] }`). In a monorepo, use `//path:task`
or `^task` names; see [Monorepo tasks](/tasks/monorepo.html) and
[Upstream task dependencies](/tasks/workspace-graph.html#upstream-task-dependencies).

```mise-toml
[tasks.build]
run = "cargo build"

[tasks.test]
depends = ["build", "lint:*"]
run = "cargo test"
```

Two entries share a single run only when the task name, arguments, and `env` all
match. To deduplicate across dependents, pass the same arguments to each
reference (for example
`depends = ['build {% if usage.release %}--release{% endif %}']`). See
[How mise schedules a run](/tasks/architecture.html#how-mise-schedules-a-run).

#### Passing environment variables to dependencies

Set variables for one dependency with a `VAR=value` prefix or an `env` table.
They apply only to that dependency, not to this task or its other
dependencies:

```mise-toml
[tasks.test]
depends = [
  "NODE_ENV=test setup",
  { task = "build", args = ["--release"], env = { RUSTFLAGS = "-C opt-level=3" } },
]
run = "npm test"
```

This task renders the templates in those values, and the dependency gets the
result as text: a value such as <code v-pre>"{{ cwd }}"</code> stays the
directory name even when the name looks like a template. The same holds for
the `env` of a `run` entry and for the env a task passes to the tasks its
`run` entries start. `$VAR` references in a `VAR=value` prefix or an entry's
`env` table are expanded once, in the task that receives them.

#### Passing parent task arguments to dependencies

Forward this task's arguments to a dependency with
<code v-pre>{{ usage.name }}</code> templates. Both tasks need a `usage` spec
for the arguments they accept:

```mise-toml
[tasks.build]
usage = 'arg "<app>"'
run = 'echo "building {{ usage.app }}"'

[tasks.deploy]
usage = 'arg "<app>"'
depends = [{ task = "build", args = ["{{ usage.app }}"] }]
run = 'echo "deploying {{ usage.app }}"'
```

`mise run deploy myapp` passes `myapp` to both `deploy` and its `build`
dependency. The string form works too
(<code v-pre>depends = ["build {{ usage.app }}"]</code>), and so do flags
(<code v-pre>args = ["--target", "{{ usage.target }}"]</code>). Each task in a
chain can forward its own resolved arguments to its dependencies.

#### Optional dependencies

Set `optional = true` on a table entry to run the matching tasks when they
exist, without failing when the name or pattern matches nothing. An invalid
pattern is still an error.

```toml
[tasks.test]
depends = [
  { task = "//...:test", optional = true },
  { task = "//...:test:*", optional = true },
]
```

#### Dependencies by tag

Use `tag` in a table entry to depend on every task in the loaded configs that
has a [tag](/tasks/task-configuration.html#tags), whatever its name. It does not load other monorepo
projects to look for tagged tasks. A remote task counts only when the tags are
in its `mise.toml` entry, not in the `#MISE` header of the file. A list selects
the tasks that have any of the tags.

```toml
[tasks.clippy]
tags = "lint"
run = "cargo clippy"

[tasks.shellcheck]
tags = "lint"
run = "shellcheck scripts/*.sh"

[tasks.ci]
depends = [{ tag = "lint" }, { tag = ["test", "slow"] }]
```

With a `task` as well, the entry keeps only the matching tasks that have the
tag, like `mise run --tag lint 'check:*'`. It fails when no task is selected,
unless `optional = true`. A task never depends on itself, so a task tagged
`lint` can sit in a `{ tag = "lint" }` entry of its own. `tag` also works in
[`depends_post`](/tasks/dependency-order.html#depends-post) and [`wait_for`](/tasks/dependency-order.html#wait-for).

### `depends_post`

Type: same as [`depends`](/tasks/dependency-order.html#depends).

Tasks that run after this task finishes, using the same entry forms (arguments,
environment variables, tags, and `optional`) as [`depends`](/tasks/dependency-order.html#depends):

```mise-toml
[tasks.test]
run = "npm test"
depends_post = ["stop-services"]
```

Post-dependencies run whether this task succeeds or fails, as long as it
started. If one of this task's `depends` fails first, they are skipped. Their
own `depends` also wait for this task, and if one of those fails, that
post-dependency is skipped unless `--continue-on-error` is set (see
[When a task fails](/tasks/running-tasks.html#when-a-task-fails)). A task
listed in both `depends` and `depends_post` runs twice, once before and once
after. See [`depends_post`](/tasks/architecture.html#depends-post).

### `wait_for`

Type: same as [`depends`](/tasks/dependency-order.html#depends).

Wait for the listed tasks to finish before running, without adding them to the
run. Entries accept the same forms (`args`, `env`, `tag`, `optional`) as
[`depends`](/tasks/dependency-order.html#depends). See [`wait_for`](/tasks/architecture.html#wait-for).

```mise-toml
[tasks.lint]
wait_for = ["render"] # render writes JS files; if it is running, wait for it
run = "eslint ."
```

Matching depends on what the entry specifies:

- `wait_for = ["setup"]` matches `setup` by name, whatever its arguments or
  environment (including a `setup` started by `depends = ["DEBUG=1 setup"]`).
- `wait_for = ["setup arg1"]` or `wait_for = ["DEBUG=1 setup"]` matches only a
  `setup` running with those exact arguments or environment variables.
- Use `optional = true` to allow a name or pattern that matches no configured
  task.

### `daemons` <Badge type="warning" text="experimental" />

Type: `bool | string | { name: string, stop?: "after" } | (string | { name: string, stop?: "after" })[]`.
Default: `false`.

[Project daemons](/daemons.html#tasks-that-require-daemons) that must be running
and ready before the task starts. Requires pitchfork 2.25.0 or later. Pass one
name (`"postgres"`), a list of names or `{ name, stop = "after" }` tables,
`true` for all daemons in the project's config, or `false` for none:

```mise-toml
[daemons]
postgres = "18"

[tasks.test]
daemons = "postgres"
run = "npm test"
```

See [Start daemons before a task](/daemons.html#tasks-that-require-daemons) and
[Stop a daemon after the run](/daemons.html#stop-after-the-run) for lifecycle
rules and `stop = "after"` examples.

Names must match `[daemons]` entries in the task's own project configuration
hierarchy (or a [shared daemon](/daemons/sharing.html#use-a-daemon-from-another-project));
in a monorepo, a dependency task in another project resolves its names there,
not in the calling project's config, and an unknown name fails the run.
`--skip-deps` and `task.skip_depends` skip daemon startup. `--dry-run` validates
names and the experimental setting without starting daemons. Safe mode blocks
task daemon startup. A subtask called through `run = [{ task = "..." }]` does
not start its own `daemons`; declare them on the task you invoke.

Return to [task configuration](/tasks/task-configuration.html).
