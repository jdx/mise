# `task_templates` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`

task templates that can be extended by tasks via extends.

- `task_templates.<name>` (`table`): task template that can be extended by tasks.
- `task_templates.<name>.alias` (`string | string[]`): alias for this task.
- `task_templates.<name>.confirm` (`string | table`): prompt to answer before this task's own command runs, after its dependencies. Same keys as `tasks.<name>.confirm`, in [`tasks`](https://mise.jdx.dev/configuration/reference/tasks.md).
- `task_templates.<name>.depends` (`string | (string | string[] | table)[] | table`): tasks that must finish before this task runs. Same keys as `tasks.<name>.depends`, in [`tasks`](https://mise.jdx.dev/configuration/reference/tasks.md).
- `task_templates.<name>.daemons` (`boolean | string | table | (string | table)[]`, experimental): project daemons that must be running and ready before this task runs.
- `task_templates.<name>.daemons.name` (`string`): name of a daemon declared in [daemons].
- `task_templates.<name>.daemons.stop` (`"after"`): stop the daemon after the last overlapping run, if started for automatic cleanup.
- `task_templates.<name>.depends_post` (`string | (string | string[] | table)[] | table`): tasks to run after this task finishes. Same keys as `tasks.<name>.depends`, in [`tasks`](https://mise.jdx.dev/configuration/reference/tasks.md).
- `task_templates.<name>.wait_for` (`string | (string | string[] | table)[] | table`): tasks to wait for if they are already scheduled, without adding them to the run. Same keys as `tasks.<name>.depends`, in [`tasks`](https://mise.jdx.dev/configuration/reference/tasks.md).
- `task_templates.<name>.description` (`string`): description of task.
- `task_templates.<name>.tags` (`string | string[]`)
- `task_templates.<name>.dir` (`string`): directory to run script in, default is the project's base directory. Default: `"{{ config_root }}"`.
- `task_templates.<name>.env` (`table`): environment variables. Same keys as `env`, in [`env`](https://mise.jdx.dev/configuration/reference/env.md).
- `task_templates.<name>.vars` (`table`): variables to set. Same keys as `vars`, in [`vars`](https://mise.jdx.dev/configuration/reference/vars.md).
- `task_templates.<name>.tools` (`table`): tools to install/activate before running this task. Same keys as `tasks.<name>.tools`, in [`tasks`](https://mise.jdx.dev/configuration/reference/tasks.md).
- `task_templates.<name>.packages` (`table`, experimental): native packages needed by this task, keyed by name or `provider:name` with provider-specific version requirements.
- `task_templates.<name>.packages.<key>` (`string`)
- `task_templates.<name>.enable_tools` (`string[]`): run the task with only these of the project's tools, on its `PATH` and in its cache key; the task's own `tools` are always included.
- `task_templates.<name>.matrix` (`table`, experimental): run the task once per combination of these tool versions, e.g. `{ node = ["20", "22"] }`.
- `task_templates.<name>.matrix.<key>` (`string[]`)
- `task_templates.<name>.hide` (`boolean`): do not display this task. Default: `false`.
- `task_templates.<name>.outputs` (`string[] | string | table`): files or directories this task creates; compared with `sources` to skip the task when it is up to date.
- `task_templates.<name>.outputs.auto` (`boolean`): automatically touch an internal tracked file instead of specifying outputs; `false` is the same as leaving `outputs` unset.
- `task_templates.<name>.cache` (`table`, experimental): local artifact cache for declared task outputs. Same keys as `tasks.<name>.cache`, in [`tasks`](https://mise.jdx.dev/configuration/reference/tasks.md).
- `task_templates.<name>.rust_cache` (`boolean | table`, deprecated): deprecated no-op; use mbx for Rust action caching instead: https://mr-boxington.jdx.dev/getting-started.
- `task_templates.<name>.rust_cache.enabled` (`boolean`, deprecated): deprecated no-op. Default: `true`.
- `task_templates.<name>.rust_cache.verify` (`boolean`, deprecated): deprecated no-op. Default: `false`.
- `task_templates.<name>.output` (`string`): output style for this task (prefix, interleave, keep-order, replacing, summary, timed, quiet, silent). Independent of the quiet/silent verbosity fields. Choices: `"prefix"`, `"interleave"`, `"keep-order"`, `"replacing"`, `"summary"`, `"timed"`, `"quiet"`, `"silent"`.
- `task_templates.<name>.quiet` (`boolean`): do not display mise information for this task. Default: `false`.
- `task_templates.<name>.silent` (`boolean | string`): suppress all output for this task. Choices: `"stdout"`, `"stderr"`. Default: `false`.
- `task_templates.<name>.interactive` (`boolean`): mark task as interactive, acquiring exclusive terminal access while allowing other non-interactive tasks to run in parallel. Default: `false`.
- `task_templates.<name>.raw` (`boolean`): directly connect task to stdin/stdout/stderr. Default: `false`.
- `task_templates.<name>.raw_args` (`boolean`): skip mise's argument parsing for this task — all arguments (including --help/-h) are forwarded verbatim to the underlying command. Use for tasks that proxy a tool with its own argument parser. Default: `false`.
- `task_templates.<name>.run` (`string | table | (string | table)[]`): script to run. Same keys as `tasks.<name>.run`, in [`tasks`](https://mise.jdx.dev/configuration/reference/tasks.md).
- `task_templates.<name>.run_windows` (`string | table | (string | table)[]`): script to run. Same keys as `tasks.<name>.run`, in [`tasks`](https://mise.jdx.dev/configuration/reference/tasks.md).
- `task_templates.<name>.file` (`string`): Execute an external script.
- `task_templates.<name>.sources` (`string[] | string`): files this task reads; mise skips the task when none changed since its outputs were written.
- `task_templates.<name>.shard` (`string[] | string`, experimental): files `mise run --shard` splits between shards; each shard's task gets its share in `MISE_SHARD_FILES`.
- `task_templates.<name>.watch` (`table`): options used by `mise watch` for this task.
- `task_templates.<name>.watch.no_vcs_ignore` (`boolean`): do not load VCS ignore files such as `.gitignore` when watching this task. Default: `false`.
- `task_templates.<name>.shell` (`string`): specify a shell command to run the script with, or "mise" for the built-in shell.
- `task_templates.<name>.usage` (`string`): Specify usage (https://usage.jdx.dev/) specs for the task.
- `task_templates.<name>.timeout` (`string`): timeout for this task.
- `task_templates.<name>.retry` (`integer`, experimental): how many times to run the task's commands again after they fail; a task that fails and then passes is reported as flaky.
- `task_templates.<name>.lock` (`boolean | string | table | (string | table)[]`): resources this task holds while its commands run, so runs that need the same one wait their turn.
- `task_templates.<name>.lock.name` (`string`): a lock name shared by every task on this machine that names it.
- `task_templates.<name>.lock.count` (`integer`): how many of the lock's slots the task holds while it runs; `task.lock_pools` sets how many slots the lock has, one unless it says more, and a count above that is lowered to it.
- `task_templates.<name>.lock.if_pool` (`boolean`): take the lock only on a machine whose `task.lock_pools` declares this name, so a project can join a pool where one exists without serializing runs where none does; the default is to take it everywhere.
- `task_templates.<name>.skip_if` (`string`): shell command checked before the task runs; if it exits 0, the task is skipped and counts as successful.
- `task_templates.<name>.mise_env` (`string`): environments whose config files give this task its env, vars and tools, as `mise -E` would.
- `task_templates.<name>.deny_all` (`boolean`): block reads, writes, network, and env vars. Default: `false`.
- `task_templates.<name>.deny_read` (`boolean`): block filesystem reads. Default: `false`.
- `task_templates.<name>.deny_write` (`boolean`): block all filesystem writes. Default: `false`.
- `task_templates.<name>.deny_net` (`boolean`): block all network access. Default: `false`.
- `task_templates.<name>.deny_env` (`boolean`): block env var inheritance. Default: `false`.
- `task_templates.<name>.deny_unix` (`boolean`): block connections to Unix sockets outside the sandbox; Linux 7.1 or later. Default: `false`.
- `task_templates.<name>.allow_read` (`string[]`): allow reads from specific paths.
- `task_templates.<name>.allow_write` (`string[]`): allow writes to specific paths.
- `task_templates.<name>.allow_net` (`string[]`): allow network to specific hosts; not supported yet, so Linux and macOS reject it.
- `task_templates.<name>.allow_unix` (`string[]`): allow connections to the Unix sockets at specific paths (implies deny_unix); Linux 7.1 or later.
- `task_templates.<name>.allow_env` (`string[]`): allow specific env vars through.
- `task_templates.<name>.pass_through_env` (`string[]`, experimental): ambient env vars preserved under environment denial without affecting the task cache key.

## Examples

### `task_templates`

```toml
[task_templates.node-ci]
tools = { node = "22" }
env = { CI = "1" }
run = "npm ci && npm run {{ vars.script }}"

[tasks.lint]
extends = "node-ci"
vars = { script = "lint" }

[tasks.test]
extends = "node-ci"
vars = { script = "test" }
```

### `task_templates.<name>`

```toml
[task_templates.node-ci]
description = "Install dependencies, then run an npm script"
tools = { node = "22" }
run = "npm ci && npm run {{ vars.script }}"

[tasks.test]
extends = "node-ci"
vars = { script = "test" }
```

### `task_templates.<name>.alias`

```toml
[task_templates.build]
alias = "b"
run = "cargo build"

[task_templates.test]
alias = ["t", "check"]
run = "cargo test"
```

### `task_templates.<name>.confirm`

```toml
[task_templates.deploy]
confirm = "Deploy to production?"
run = "./deploy.sh"

[task_templates.reset-db]
confirm = { message = "This deletes all data. Continue?", default = "no" }
run = "dropdb app && createdb app"
```

### `task_templates.<name>.depends`

```toml
[task_templates.cargo-test]
depends = ["build", "lint"]
run = "cargo test"

[tasks.build]
run = "cargo build"

[tasks.lint]
run = "cargo clippy"

# `mise run test` runs build and lint (in parallel) first
[tasks.test]
extends = "cargo-test"
```

### `task_templates.<name>.daemons`

```toml
[settings]
experimental = true

[daemons]
postgres = "18"

[task_templates.dev]
daemons = "postgres"
run = "npm run dev"
```

### `task_templates.<name>.daemons.name`

```toml
[settings]
experimental = true

[daemons.api]
run = "exec npm run dev"

[task_templates.e2e]
daemons = { name = "api", stop = "after" }
run = "playwright test"
```

### `task_templates.<name>.daemons.stop`

```toml
[settings]
experimental = true

[daemons.api]
run = "exec npm run dev"

[task_templates.e2e]
daemons = { name = "api", stop = "after" }
run = "playwright test"
```

### `task_templates.<name>.depends_post`

```toml
[task_templates.cargo-build]
run = "cargo build"
depends_post = ["notify"]

[tasks.notify]
run = "echo build finished"

# `mise run build` also runs notify afterwards
[tasks.build]
extends = "cargo-build"
```

### `task_templates.<name>.wait_for`

```toml
[task_templates.cargo-build]
run = "cargo build"
wait_for = ["lint"]

[tasks.lint]
run = "cargo clippy"

# lint is not required, but if it is part of the run, build waits for it
[tasks.build]
extends = "cargo-build"
```

### `task_templates.<name>.description`

```toml
[task_templates.build]
description = "Compile the project"
run = "cargo build"
```

### `task_templates.<name>.tags`

```toml
[task_templates.clippy]
tags = "lint"
run = "cargo clippy"

[task_templates.e2e]
tags = ["test", "slow"]
run = "./e2e/run"
```

### `task_templates.<name>.dir`

```toml
[task_templates.build-web]
dir = "web"
run = "npm run build"

[task_templates.test-api]
dir = "{{ config_root }}/services/api"
run = "go test ./..."
```

### `task_templates.<name>.env`

```toml
[task_templates.test]
run = "cargo test"

[task_templates.test.env]
RUST_BACKTRACE = "1"
DATABASE_URL = "postgres://localhost/test"
```

### `task_templates.<name>.vars`

```toml
[task_templates.deploy]
run = "./deploy.sh {{ vars.environment }}"

[task_templates.deploy.vars]
environment = "staging"
```

### `task_templates.<name>.tools`

```toml
# Tools only this task needs; they are installed the first time it runs
[task_templates.docs]
description = "Build the docs"
run = "mdbook build"

[task_templates.docs.tools]
mdbook = "latest"
node = "22"
```

### `task_templates.<name>.packages`

```toml
[task_templates.build]
run = "make"

[task_templates.build.packages]
zlib = "*"
```

### `task_templates.<name>.packages.<key>`

```toml
[task_templates.ci.packages]
"conda:zlib" = ">=1.2"
```

### `task_templates.<name>.matrix`

```toml
# Runs `npm test` once with each Node version (experimental)
[task_templates.test]
run = "npm test"
matrix = { node = ["20", "22", "24"] }
```

### `task_templates.<name>.matrix.<key>`

```toml
[task_templates.test]
run = "npm test"

[task_templates.test.matrix]
node = ["20", "22", "24"]
```

### `task_templates.<name>.hide`

```toml
# Left out of `mise tasks`, still runnable
[task_templates.internal-setup]
hide = true
run = "./scripts/setup.sh"
```

### `task_templates.<name>.outputs`

```toml
[task_templates.build]
sources = ["src/**/*.ts", "package.json"]
outputs = ["dist/**/*"]
run = "npm run build"
```

### `task_templates.<name>.cache`

```toml
[task_templates.build]
run = "npm run build"
sources = ["src/**/*", "package.json"]
outputs = ["dist/**/*"]

[task_templates.build.cache]
enabled = true
env = ["NODE_ENV"]
```

### `task_templates.<name>.output`

```toml
[task_templates.build]
output = "prefix"
run = "cargo build"

[task_templates.watch]
output = "interleave"
run = "npm run watch"
```

### `task_templates.<name>.quiet`

```toml
# Do not print the `[task] $ command` line
[task_templates.version]
quiet = true
run = "cargo pkgid"
```

### `task_templates.<name>.silent`

```toml
# Print nothing at all, or just hide one stream
[task_templates.version]
silent = true
run = "cargo pkgid"

[task_templates.probe]
silent = "stderr"
run = "./probe.sh"
```

### `task_templates.<name>.interactive`

```toml
[task_templates.login]
interactive = true
run = "aws sso login"
```

### `task_templates.<name>.run`

```toml
# One command
[task_templates.build]
run = "cargo build"

# Several, run one after another
[task_templates.ci]
run = [
  "cargo fmt --check",
  "cargo clippy",
  "cargo test",
]

# Other tasks, and commands, mixed
[task_templates.release]
run = [
  { task = "ci" },
  "cargo publish",
]

# Start with a multi-line script
[task_templates.setup]
run = """
#!/usr/bin/env bash
set -euo pipefail
npm ci
npm run build
"""
```

### `task_templates.<name>.run_windows`

```toml
[task_templates.clean]
run = "rm -rf dist"
run_windows = "rmdir /s /q dist"
```

### `task_templates.<name>.file`

```toml
# Run a script instead of an inline command
[task_templates.deploy]
file = "scripts/deploy.sh"
```

### `task_templates.<name>.sources`

```toml
# Skip the task when no source is newer than the outputs
[task_templates.build]
sources = ["src/**/*.rs", "Cargo.toml", "Cargo.lock"]
outputs = ["target/release/app"]
run = "cargo build --release"
```

### `task_templates.<name>.watch`

```toml
[task_templates.dev]
sources = ["src/**/*"]
run = "npm run dev"

[task_templates.dev.watch]
no_vcs_ignore = true
```

### `task_templates.<name>.shell`

```toml
[task_templates.build]
shell = "bash -c"
run = "set -euo pipefail; make all"

[task_templates.convert]
shell = "python -c"
run = "print('hello from python')"
```

### `task_templates.<name>.usage`

```toml
[task_templates.greet]
usage = '''
arg "<name>" help="Who to greet"
flag "-l --loud" help="Shout"
'''
run = 'echo "Hello, ${usage_name}"'
```

### `task_templates.<name>.timeout`

```toml
[task_templates.integration]
timeout = "10m"
run = "cargo test --test integration"
```

### `task_templates.<name>.lock.name`

```toml
[task_templates.build]
run = "cargo build"
lock = [{ name = "cpu", count = 2 }]
```

### `task_templates.<name>.skip_if`

```toml
# Do nothing when the output already exists
[task_templates.generate]
skip_if = "test -f generated/schema.json"
run = "./scripts/generate-schema.sh"
```

### `task_templates.<name>.mise_env`

```toml
[task_templates.test]
# Loads mise.test.toml for this task
mise_env = "test"
run = "rspec"
```

### `task_templates.<name>.deny_net`

```toml
[task_templates.build]
run = "npm run build"
deny_net = true
allow_write = ["./dist"]
```

### `task_templates.<name>.pass_through_env`

```toml
[task_templates.test]
run = "cargo test"
pass_through_env = ["HOME", "CARGO_HOME"]
```
