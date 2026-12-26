---
description: "Order tasks with depends, wait_for, depends_post and run steps, and debug how mise schedules them."
---

# Dependencies and execution order

Should `mise run test` also start `build`? Use `depends = ["build"]`
if tests need a successful build. Use `wait_for = ["build"]` if tests
can run alone but must wait when both tasks are scheduled. Run
`mise tasks deps test` to see which prerequisites `test` brings into
the run.

## Choose a dependency type

| Mechanism                                 | Adds the task to the run | When it runs                                                          | In `mise tasks deps`        |
| ----------------------------------------- | ------------------------ | --------------------------------------------------------------------- | --------------------------- |
| [`depends`](#depends)                     | Yes                      | Before this task; this task does not start if it fails                | Yes                         |
| [`wait_for`](#wait-for)                   | No                       | Before this task, only when the other task is already in the run      | Only when both are selected |
| [`depends_post`](#depends-post)           | Yes                      | After this task, even if this task fails                              | As `<name> (post)`          |
| [Run steps](#run-steps-in-order) in `run` | Yes, as a step           | In `run` order; a `{ tasks = [...] }` step runs its tasks in parallel | No                          |

`depends`, `wait_for`, and `depends_post` accept task names, aliases, and
patterns, and each entry can pass arguments and environment variables to the
task it names. See
[`depends`](/tasks/dependency-order.html#depends) in the task configuration
reference for the full syntax.

See [how a web app and API share one build](/tasks/web-api.html) for a working example.

### `depends`

Prerequisites that must succeed before this task runs:

```mise-toml [mise.toml]
[tasks.test]
depends = ["lint", "build"]
run = "npm test"
```

`lint` and `build` run in parallel; their order in the list does not matter.

In a [monorepo](/tasks/monorepo.html#task-path-syntax), depend on another
project's task by its path, such as `depends = ["//api:build"]`.

### `depends_post` {#depends-post}

Tasks that run after this task finishes, whether it succeeded or failed:

```mise-toml [mise.toml]
[tasks.deploy]
depends = ["build", "test"]
depends_post = ["cleanup", "notify"]
run = "kubectl apply -f deployment.yaml"
```

`cleanup`, `notify`, and their own dependencies run after `deploy` finishes,
even if it failed. See [`depends_post`](/tasks/dependency-order.html#depends-post)
for what happens when `deploy`'s own dependencies fail.

### `wait_for` {#wait-for}

Tasks that must finish first, but only when something else already put them in
the run. `wait_for` does not add them:

```mise-toml [mise.toml]
[tasks.integration-test]
wait_for = ["start-services"]
run = "npm run test:integration"
```

`mise run integration-test` runs only `integration-test`.
`mise run start-services ::: integration-test` runs `start-services` first. A
name that matches no task is still an error unless the entry sets
`optional = true`; see [`wait_for`](/tasks/dependency-order.html#wait-for).

### Run steps in order {#run-steps-in-order}

A `run` array can call other tasks as steps. Each step finishes before the next
one starts, and a `{ tasks = [...] }` step runs its tasks in parallel:

```mise-toml [mise.toml]
[tasks.example1]
run = "echo example1"

[tasks.example2]
run = "echo example2"

[tasks.example3]
run = "echo example3"

[tasks.one_by_one]
run = [
  { task = "example1" },                # finishes before the next step starts
  { tasks = ["example2", "example3"] }, # these two run in parallel
]
```

A `{ parallel = ["...", "..."] }` step runs scripts in parallel the same way,
without a task for each; see [`run`](/tasks/task-configuration.html#run).

Use run steps when the order matters. `depends = ["example1", "example2",
"example3"]` would also run all three first, but in parallel, with no order
among them.

Run steps belong to this task, not to the graph, so
`mise tasks deps one_by_one` shows `one_by_one` with no dependencies. The tasks
in each step still run with their own `depends`. A step can pass arguments and
environment variables, such as `{ task = "build", args = ["--release"] }`; see
[`run`](/tasks/task-configuration.html#run).

## How mise schedules a run

When you run `mise run deploy`, mise loads tasks from every active config, finds
`deploy` by name or alias (or expands a [wildcard pattern](/tasks/running-tasks.html#wildcards)),
adds its dependencies to a graph, rejects cycles, and then starts each task once
its prerequisites have succeeded. In this graph, arrows point from prerequisite
to dependent:

```mermaid
graph TD
    A[lint] --> D[test]
    B[format] --> D[test]
    C[build] --> D[test]
    D[test] --> E[package]
    F[docs] --> E[package]
    E[package] --> G[deploy]
```

`lint`, `format`, `build`, and `docs` start together. `test` starts when `lint`,
`format`, and `build` have succeeded, and `package` starts when `test` and
`docs` have. The scheduling rules are:

- A task starts only after all of its prerequisites succeed.
- Tasks with no path between them run in parallel, up to `--jobs` (the
  [`jobs`](/configuration/settings.html#jobs) setting).
- A task that several others depend on runs once, as long as they request it
  with the same arguments and `env`. `build` and `build --release` are separate
  runs.
- A graph with a cycle is rejected before any task runs.
- A failed task stops the run, so its dependents do not start, unless you pass
  `--continue-on-error`. See
  [When a task fails](/tasks/running-tasks.html#when-a-task-fails).

mise matches task names exactly, by alias, by wildcard pattern, or without an
extension, so `mise run build` finds the file task `build.sh`. It does not match
partial names: `mise run bui` fails with `no task bui found` even when `build`
exists.

[Task discovery and precedence](/tasks/task-discovery.html) explains where mise
finds tasks and [which definition wins](/tasks/task-discovery.html#which-definition-wins)
when two configs define the same name.

## Run a task from a script

A script can call `mise run` itself, for example to run a task only when a file
is missing:

```bash [mise-tasks/start]
#!/usr/bin/env bash
#MISE depends=["setup"]
if [ ! -f .env ]; then
  mise run generate-env
fi
npm start
```

The nested `mise run` is a separate run. It does not join the current graph and
does not appear in `mise tasks deps`. To choose behavior from a flag such as
`--with-lint`, define the flag with a [usage spec](/tasks/task-arguments.html)
instead of reading `$1`.

## Inspect and debug

### See the graph

```sh
mise tasks deps deploy             # tree of deploy's dependencies
mise tasks deps --dot > deps.dot   # every task, in Graphviz format
mise run --dry-run deploy          # each command, in execution order, without running it
```

[`mise tasks deps`](/cli/tasks/deps.html) shows `depends`, `depends_post`, and
`wait_for` edges, but not run steps. A `wait_for` edge appears only when both
tasks are selected. A post-dependency appears as `<name> (post)`, including
in the tree for a single task.

### Plan a run {#plan-a-run}

[`mise tasks plan`](/cli/tasks/plan.html) takes a task and its arguments the way
`mise run` does and shows every task call that run would make, without running
any of them. It is experimental, so it needs `experimental = true`. Unlike
`mise tasks deps`, it knows the arguments: templates such as <span v-pre>`{{usage.name}}`</span> in
`depends`, `sources` and `outputs` are rendered, and the tasks a `run` entry
starts are part of the plan.

```mise-toml [mise.toml]
[tasks.package]
usage = 'arg "<name>"'
depends = ["compile {{usage.name}}"]
run = [{ task = "checksum" }, "tar -cf {{usage.name}}.tar build"]
sources = ["build/{{usage.name}}.o"]
outputs = ["{{usage.name}}.tar"]

[tasks.compile]
usage = 'arg "<name>"'
run = "cc -c src/{{usage.name}}.c -o build/{{usage.name}}.o"
sources = ["src/{{usage.name}}.c"]
outputs = ["build/{{usage.name}}.o"]

[tasks.checksum]
run = "sha256sum build/* > build/SHA256SUMS"
outputs = ["build/SHA256SUMS"]
```

```sh
$ mise tasks plan package app
package app
  dir: ~/src/myproj
  depends: compile app
  run: checksum
  sources: build/app.o
  outputs: app.tar
compile app
  dir: ~/src/myproj
  sources: src/app.c
    src/app.c
  outputs: build/app.o
checksum
  dir: ~/src/myproj
  outputs: build/SHA256SUMS
```

The files under `sources` are the ones the patterns match now; `build/app.o`
does not exist yet, so `package` lists none. `outputs` lists every pattern,
whether or not anything matches it yet.

`mise tasks plan --json` prints the same plan for another program to read, for
example a launcher that copies the declared files to another machine before
running the task there:

| Field          | Contents                                                                           |
| -------------- | ---------------------------------------------------------------------------------- |
| `version`      | `1`. It goes up when a field changes meaning or is removed, not when one is added. |
| `config_files` | Every config file mise loaded, and those that define the planned tasks.            |
| `roots`        | The `id` of each task named on the command line.                                   |
| `tasks`        | One entry per call: a task with different arguments or `env` is a separate entry.  |
| `edges`        | `from` declares `to`. `kind` is `depends`, `depends_post`, `wait_for` or `run`.    |

An edge of kind `run` also has `step`, the position of the entry in the task's
`run`. Each entry of `tasks` has:

| Field           | Contents                                                                                         |
| --------------- | ------------------------------------------------------------------------------------------------ |
| `id`            | The position of the call in `tasks`, which `roots` and `edges` refer to.                         |
| `name`, `args`  | The task and the arguments this call gives it.                                                   |
| `env`           | The env a `depends` or `run` entry sets for the call, not the task's whole environment.          |
| `phase`         | `post` for a task that runs as a `depends_post` and for its dependencies, otherwise `normal`.    |
| `skipped`       | `true` when the `task.skip` setting names the task: it does not run, what it depends on does.    |
| `config_source` | The file that defines the task.                                                                  |
| `dir`           | The directory the task runs in. `sources` and `outputs` are relative to it.                      |
| `sources`       | `patterns`, rendered, and `files`: what they match now, relative to `dir` where inside it.       |
| `outputs`       | `patterns`, rendered, and `kind`: `files`, `auto` (`outputs = { auto = true }`) or `none`.       |
| `unresolved`    | Declarations mise cannot work out before the task runs, each with `field`, `value` and `reason`. |

What an `unresolved` declaration would add is missing from the plan, so check
that the list is empty before relying on the plan being complete. A declaration
is unresolved when it uses a <span v-pre>`{{usage.*}}`</span> value the call does not set, or when
it is a templated `run` entry in a task whose `env` mise has to evaluate when
the task runs: a template, a `$VAR`, a file or a script. The same goes for the
task's `vars`. Plain `KEY = "text"` values are applied, as are those of the task
whose `run` started it. A `run` entry whose template calls `exec()` is
unresolved too, and so is a templated entry of a task that several tasks start
with different `env`.

No task runs and no tool is installed. Config files load as they do for every
mise command, so `[env]` and the templates in them are evaluated. The plan does
not check which tasks are up to date: a task the run would skip is listed, with
the tasks its `run` starts, like any other. Reading a task's arguments runs
nothing either: an `exec()` in one of its scripts fails, and a `choices run=`
command is not asked whether a value is allowed. Loading a task is the
exception, as for any mise command: when its `depends`, `sources` or `outputs`
are templates, mise evaluates the task's `vars` and `env` to render them, and
an `exec()` there runs.

### Why a task ran or was skipped

A task with `sources` and `outputs` is skipped while its outputs are up to date.
See [Skip tasks that are up to date](/tasks/running-tasks.html#skip-tasks-that-are-up-to-date)
and [Task caching](/tasks/caching.html). `mise run --force` runs it anyway, and
`mise run --verbose` prints debug logs, including each command mise starts.

### `circular dependency detected`

```text
mise ERROR circular dependency detected: test -> build -> test
```

The path after the colon is the cycle. Remove one of the edges, or move the
shared work into a separate task that both depend on. `wait_for` also orders
two tasks when both are in the run, so it does not break a cycle.

### `task not found`

```text
mise ERROR task not found: lint
```

A `depends`, `depends_post`, or `wait_for` entry names a task that does not
exist. Define the task, fix the name, or mark the entry
`{ task = "lint", optional = true }`. A name you type on the command line that
matches nothing fails with `no task <name> found` and lists the available
tasks.

### Tasks run one at a time

Run `mise tasks deps <task>` to find a chain where you expected siblings. Check
the `--jobs` value and `MISE_JOBS`, and whether a task sets
[`raw`](/tasks/task-configuration.html#raw) or
[`interactive`](/tasks/task-configuration.html#interactive), which take
exclusive access to the terminal. `mise run --raw` and the global
[`raw`](/configuration/settings.html#raw) setting also run one command at a time.
