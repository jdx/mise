---
description: "Run builds, tests, and deployments with your project's tools and environment."
---

# Tasks

A task is a named command or script that runs with your project's tools and
environment variables. Use tasks for builds, tests, linters, development
servers, and other commands that teammates and CI should run the same way.

## Run your first task

Add tools, environment variables, and a task to `mise.toml` in a project directory:

```mise-toml [mise.toml]
[tools]
node = "24"

[env]
APP_ENV = "development"

[tasks.check-env]
description = "Print the active Node version and APP_ENV"
run = 'node -e "console.log(process.version, process.env.APP_ENV)"'
```

Run it with [`mise run`](/cli/run.html):

```sh
mise run check-env
```

```text
[check-env] $ node -e "console.log(process.version, process.env.APP_ENV)"
v24.x.x development
```

mise prints the command it runs, then the command's output. Shell activation is
not required: `mise run` loads the project's configuration, injects `[tools]`
and `[env]` into the task's environment, and unless
[`task.run_auto_install`](/configuration/settings.html#task.run_auto_install) is
off, installs missing tools before the task starts. Run `mise tasks ls` to list
tasks and `mise tasks info check-env` to see where a task is defined.

## Choose a task format

| Format                               | Use it when                                                                       | Where it lives                                                  |
| ------------------------------------ | --------------------------------------------------------------------------------- | --------------------------------------------------------------- |
| [TOML tasks](/tasks/toml-tasks.html) | The command fits on a line or two, or the task mostly runs other tasks.           | `[tasks.<name>]` in `mise.toml`                                 |
| [File tasks](/tasks/file-tasks.html) | The script is long enough to benefit from your editor's highlighting and linting. | An executable script in `mise-tasks/` or another task directory |

Both formats use the same runner and accept most of the same properties. Start
with TOML and move a script into a file when it grows. Either format can inherit shared
settings from a [task template](/tasks/templates.html).

## Write a task as a script

Save a script as `mise-tasks/check-env`:

```sh [mise-tasks/check-env]
#!/usr/bin/env bash
#MISE description="Print the active Node version and APP_ENV"
set -euo pipefail
printf 'node %s (APP_ENV=%s)\n' "$(node --version)" "$APP_ENV"
```

On Linux and macOS, make it executable with `chmod +x mise-tasks/check-env`, then
run `mise run check-env`. Define `check-env` either in this file or in the TOML
task above, not both. [File tasks](/tasks/file-tasks.html#windows) explains how
Windows decides which files are tasks.

## Group tasks with dependencies

A task with only `depends` runs other tasks. The prerequisites can run in
parallel; their order in `depends` does not set a sequence:

```mise-toml [mise.toml]
[tools]
node = "24"

[tasks.check]
description = "Run linting and tests"
depends = ["lint", "test"]

[tasks.lint]
run = "npx eslint ."

[tasks.test]
env = { NODE_ENV = "test" }
run = "node --test"
```

`mise run check` runs `lint` and `test` in parallel, each with Node 24 on `PATH`
and `test` with `NODE_ENV=test`. When one step must finish before the next
starts, use [run steps](/tasks/architecture.html#run-steps-in-order) instead.

## Build a task workflow

- [Running tasks](/tasks/running-tasks.html): select tasks by name or pattern,
  pass arguments, and control parallelism and output. Tasks also receive
  [variables that describe the task](/tasks/running-tasks.html#task-environment).
- [Task arguments](/tasks/task-arguments.html): give a task a command-line
  interface with validation, `--help`, and completions.
- [Dependencies and execution order](/tasks/architecture.html): choose between
  `depends`, `wait_for`, `depends_post`, and run steps.
- [Task discovery and precedence](/tasks/task-discovery.html): where mise finds
  tasks and which definition wins.
- [Task templates](/tasks/templates.html): share tools, environment variables,
  and arguments across tasks.
- [Built-in shell](/tasks/builtin-shell.html): run portable inline commands
  across Linux, macOS, and Windows with `shell = "mise"` (experimental).
- [Matrix runs](/tasks/matrix.html): run a task once per combination of tool
  versions, locally or as one CI job per cell (experimental).
- [Task caching](/tasks/caching.html): skip or restore work whose inputs have
  not changed.
- [Remote task cache](/tasks/remote-cache.html): share artifact cache entries
  between CI and developer machines (experimental).
- [Remote task execution](/tasks/remote-execution.html): run tasks on another
  machine over SSH with `mise run --on` and sync declared outputs back
  (experimental).
- [Monorepo tasks](/tasks/monorepo.html): run tasks across several project
  roots.
- [Workspace project graph](/tasks/workspace-graph.html): infer projects and
  dependencies from Cargo, uv, Go, Gradle, and Node.js workspaces for
  `--affected` and upstream tasks.
- [OpenTelemetry](/tasks/opentelemetry.html): export a trace of each run to
  see which tasks are slow or failing (experimental).
- [Task configuration reference](/tasks/task-configuration.html): every task
  property and `task.*` setting.
