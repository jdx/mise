# `monorepo` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`

configuration for monorepo task discovery.

- `monorepo.config_roots` (`string[]`): Explicit list of config root paths for monorepo task discovery. Supports single-level glob patterns (*). When set, skips filesystem walking for better performance.
- `monorepo.path_aliases` (`table`): Short names for configured monorepo task roots. Keys are single path segments; values are paths in config_roots.
- `monorepo.path_aliases.<key>` (`string`): Config root this alias names, as listed in config_roots.
- `monorepo.lockfile` (`boolean`): Use a single lockfile at the monorepo root for descendant config roots. true opts in now, false keeps lockfiles next to subproject configs, and unset keeps the current behavior until the scheduled default flip.
- `monorepo.affected_ignore` (`string[]`): Paths, relative to the monorepo root, whose changes select no project for `mise run --affected`, such as README.md or .github/renovate.json. Uses the same glob syntax as task sources; a path that also matches task_config.global_inputs still selects every project.
- `monorepo.task_defaults` (`table`): Task defaults applied by task name across inferred and explicit workspace projects.
- `monorepo.task_defaults.<key>` (`table`): defaults for the task of this name in every workspace project.
- `monorepo.task_defaults.<key>.alias` (`string | string[]`): alias for this task.
- `monorepo.task_defaults.<key>.confirm` (`string | table`): prompt to answer before this task's own command runs, after its dependencies. Same keys as `tasks.<name>.confirm`, in [`tasks`](https://mise.jdx.dev/configuration/reference/tasks.md).
- `monorepo.task_defaults.<key>.depends` (`string | (string | string[] | table)[] | table`): tasks that must finish before this task runs. Same keys as `tasks.<name>.depends`, in [`tasks`](https://mise.jdx.dev/configuration/reference/tasks.md).
- `monorepo.task_defaults.<key>.daemons` (`boolean | string | table | (string | table)[]`, experimental): project daemons that must be running and ready before this task runs.
- `monorepo.task_defaults.<key>.daemons.name` (`string`): name of a daemon declared in [daemons].
- `monorepo.task_defaults.<key>.daemons.stop` (`"after"`): stop the daemon after the last overlapping run, if started for automatic cleanup.
- `monorepo.task_defaults.<key>.depends_post` (`string | (string | string[] | table)[] | table`): tasks to run after this task finishes. Same keys as `tasks.<name>.depends`, in [`tasks`](https://mise.jdx.dev/configuration/reference/tasks.md).
- `monorepo.task_defaults.<key>.wait_for` (`string | (string | string[] | table)[] | table`): tasks to wait for if they are already scheduled, without adding them to the run. Same keys as `tasks.<name>.depends`, in [`tasks`](https://mise.jdx.dev/configuration/reference/tasks.md).
- `monorepo.task_defaults.<key>.description` (`string`): description of task.
- `monorepo.task_defaults.<key>.tags` (`string | string[]`)
- `monorepo.task_defaults.<key>.dir` (`string`): directory to run script in, default is the project's base directory. Default: `"{{ config_root }}"`.
- `monorepo.task_defaults.<key>.env` (`table`): environment variables. Same keys as `env`, in [`env`](https://mise.jdx.dev/configuration/reference/env.md).
- `monorepo.task_defaults.<key>.vars` (`table`): variables to set. Same keys as `vars`, in [`vars`](https://mise.jdx.dev/configuration/reference/vars.md).
- `monorepo.task_defaults.<key>.tools` (`table`): tools to install/activate before running this task. Same keys as `tasks.<name>.tools`, in [`tasks`](https://mise.jdx.dev/configuration/reference/tasks.md).
- `monorepo.task_defaults.<key>.packages` (`table`, experimental): native packages needed by this task, keyed by name or `provider:name` with provider-specific version requirements.
- `monorepo.task_defaults.<key>.packages.<key>` (`string`)
- `monorepo.task_defaults.<key>.enable_tools` (`string[]`): run the task with only these of the project's tools, on its `PATH` and in its cache key; the task's own `tools` are always included.
- `monorepo.task_defaults.<key>.matrix` (`table`, experimental): run the task once per combination of these tool versions, e.g. `{ node = ["20", "22"] }`.
- `monorepo.task_defaults.<key>.matrix.<key>` (`string[]`)
- `monorepo.task_defaults.<key>.hide` (`boolean`): do not display this task. Default: `false`.
- `monorepo.task_defaults.<key>.outputs` (`string[] | string | table`): files or directories this task creates; compared with `sources` to skip the task when it is up to date.
- `monorepo.task_defaults.<key>.outputs.auto` (`boolean`): automatically touch an internal tracked file instead of specifying outputs; `false` is the same as leaving `outputs` unset.
- `monorepo.task_defaults.<key>.cache` (`table`, experimental): local artifact cache for declared task outputs. Same keys as `tasks.<name>.cache`, in [`tasks`](https://mise.jdx.dev/configuration/reference/tasks.md).
- `monorepo.task_defaults.<key>.rust_cache` (`boolean | table`, deprecated): deprecated no-op; use mbx for Rust action caching instead: https://mr-boxington.jdx.dev/getting-started.
- `monorepo.task_defaults.<key>.rust_cache.enabled` (`boolean`, deprecated): deprecated no-op. Default: `true`.
- `monorepo.task_defaults.<key>.rust_cache.verify` (`boolean`, deprecated): deprecated no-op. Default: `false`.
- `monorepo.task_defaults.<key>.output` (`string`): output style for this task (prefix, interleave, keep-order, replacing, summary, timed, quiet, silent). Independent of the quiet/silent verbosity fields. Choices: `"prefix"`, `"interleave"`, `"keep-order"`, `"replacing"`, `"summary"`, `"timed"`, `"quiet"`, `"silent"`.
- `monorepo.task_defaults.<key>.quiet` (`boolean`): do not display mise information for this task. Default: `false`.
- `monorepo.task_defaults.<key>.silent` (`boolean | string`): suppress all output for this task. Choices: `"stdout"`, `"stderr"`. Default: `false`.
- `monorepo.task_defaults.<key>.interactive` (`boolean`): mark task as interactive, acquiring exclusive terminal access while allowing other non-interactive tasks to run in parallel. Default: `false`.
- `monorepo.task_defaults.<key>.raw` (`boolean`): directly connect task to stdin/stdout/stderr. Default: `false`.
- `monorepo.task_defaults.<key>.raw_args` (`boolean`): skip mise's argument parsing for this task — all arguments (including --help/-h) are forwarded verbatim to the underlying command. Use for tasks that proxy a tool with its own argument parser. Default: `false`.
- `monorepo.task_defaults.<key>.run` (`string | table | (string | table)[]`): script to run. Same keys as `tasks.<name>.run`, in [`tasks`](https://mise.jdx.dev/configuration/reference/tasks.md).
- `monorepo.task_defaults.<key>.run_windows` (`string | table | (string | table)[]`): script to run. Same keys as `tasks.<name>.run`, in [`tasks`](https://mise.jdx.dev/configuration/reference/tasks.md).
- `monorepo.task_defaults.<key>.file` (`string`): Execute an external script.
- `monorepo.task_defaults.<key>.sources` (`string[] | string`): files this task reads; mise skips the task when none changed since its outputs were written.
- `monorepo.task_defaults.<key>.shard` (`string[] | string`, experimental): files `mise run --shard` splits between shards; each shard's task gets its share in `MISE_SHARD_FILES`.
- `monorepo.task_defaults.<key>.watch` (`table`): options used by `mise watch` for this task.
- `monorepo.task_defaults.<key>.watch.no_vcs_ignore` (`boolean`): do not load VCS ignore files such as `.gitignore` when watching this task. Default: `false`.
- `monorepo.task_defaults.<key>.shell` (`string`): specify a shell command to run the script with, or "mise" for the built-in shell.
- `monorepo.task_defaults.<key>.usage` (`string`): Specify usage (https://usage.jdx.dev/) specs for the task.
- `monorepo.task_defaults.<key>.timeout` (`string`): timeout for this task.
- `monorepo.task_defaults.<key>.retry` (`integer`, experimental): how many times to run the task's commands again after they fail; a task that fails and then passes is reported as flaky.
- `monorepo.task_defaults.<key>.lock` (`boolean | string | table | (string | table)[]`): resources this task holds while its commands run, so runs that need the same one wait their turn.
- `monorepo.task_defaults.<key>.lock.name` (`string`): a lock name shared by every task on this machine that names it.
- `monorepo.task_defaults.<key>.lock.count` (`integer`): how many of the lock's slots the task holds while it runs; `task.lock_pools` sets how many slots the lock has, one unless it says more, and a count above that is lowered to it.
- `monorepo.task_defaults.<key>.lock.if_pool` (`boolean`): take the lock only on a machine whose `task.lock_pools` declares this name, so a project can join a pool where one exists without serializing runs where none does; the default is to take it everywhere.
- `monorepo.task_defaults.<key>.skip_if` (`string`): shell command checked before the task runs; if it exits 0, the task is skipped and counts as successful.
- `monorepo.task_defaults.<key>.mise_env` (`string`): environments whose config files give this task its env, vars and tools, as `mise -E` would.
- `monorepo.task_defaults.<key>.deny_all` (`boolean`): block reads, writes, network, and env vars. Default: `false`.
- `monorepo.task_defaults.<key>.deny_read` (`boolean`): block filesystem reads. Default: `false`.
- `monorepo.task_defaults.<key>.deny_write` (`boolean`): block all filesystem writes. Default: `false`.
- `monorepo.task_defaults.<key>.deny_net` (`boolean`): block all network access. Default: `false`.
- `monorepo.task_defaults.<key>.deny_env` (`boolean`): block env var inheritance. Default: `false`.
- `monorepo.task_defaults.<key>.deny_unix` (`boolean`): block connections to Unix sockets outside the sandbox; Linux 7.1 or later. Default: `false`.
- `monorepo.task_defaults.<key>.allow_read` (`string[]`): allow reads from specific paths.
- `monorepo.task_defaults.<key>.allow_write` (`string[]`): allow writes to specific paths.
- `monorepo.task_defaults.<key>.allow_net` (`string[]`): allow network to specific hosts; not supported yet, so Linux and macOS reject it.
- `monorepo.task_defaults.<key>.allow_unix` (`string[]`): allow connections to the Unix sockets at specific paths (implies deny_unix); Linux 7.1 or later.
- `monorepo.task_defaults.<key>.allow_env` (`string[]`): allow specific env vars through.
- `monorepo.task_defaults.<key>.pass_through_env` (`string[]`, experimental): ambient env vars preserved under environment denial without affecting the task cache key.
- `monorepo.task_defaults.<key>.create` (`boolean`): create this task in every config root that does not declare it; needs run, run_windows, file, depends or depends_post. Default: `false`.
- `monorepo.projects` (`table`): Explicit additions, removals, and overrides applied to provider-inferred workspace projects.
- `monorepo.projects.<key>` (`table`): Changes to the workspace project with this ID, or a new project when the ID is new.
- `monorepo.projects.<key>.remove` (`boolean`): Remove this project and every dependency edge connected to it. Default: `false`.
- `monorepo.projects.<key>.root` (`string`): Add the project at this workspace-relative root or replace its inferred root.
- `monorepo.projects.<key>.metadata` (`table`): Replace provider-inferred project metadata.
- `monorepo.projects.<key>.metadata.<key>` (`string`)
- `monorepo.projects.<key>.depends` (`string[]`): Replace the complete provider-inferred dependency set.
- `monorepo.projects.<key>.depends_add` (`string[]`): Add dependency edges after an optional depends replacement.
- `monorepo.projects.<key>.depends_remove` (`string[]`): Remove dependency edges after an optional depends replacement.

## Examples

### `monorepo`

```toml
monorepo_root = true

[monorepo]
config_roots = ["projects/frontend", "projects/backend"]

[monorepo.path_aliases]
web = "projects/frontend"
api = "projects/backend"
```

### `monorepo.config_roots`

```toml
monorepo_root = true

[monorepo]
config_roots = ["projects/frontend", "projects/backend", "packages/*"]
```

### `monorepo.path_aliases`

```toml
monorepo_root = true

# An alias points to one of the config roots
[monorepo]
config_roots = ["projects/frontend", "projects/backend"]

[monorepo.path_aliases]
web = "projects/frontend"
api = "projects/backend"
```

### `monorepo.affected_ignore`

```toml
monorepo_root = true

[monorepo]
affected_ignore = ["README.md", "LICENSE", ".github/renovate.json"]
```

### `monorepo.task_defaults`

```toml
monorepo_root = true

[monorepo]
config_roots = ["stacks/*"]

# every stack's compose task runs this, and create adds the task to
# the stacks that don't declare it
[monorepo.task_defaults.compose]
create = true
run = "docker compose"
raw = true
raw_args = true
```

### `monorepo.task_defaults.<key>`

```toml
[monorepo.task_defaults.build]
sources = ["src/**/*.ts"]
outputs = ["dist/**"]
```

### `monorepo.task_defaults.<key>.alias`

```toml
[monorepo.task_defaults.build]
alias = "b"
run = "cargo build"

[monorepo.task_defaults.test]
alias = ["t", "check"]
run = "cargo test"
```

### `monorepo.task_defaults.<key>.confirm`

```toml
[monorepo.task_defaults.deploy]
confirm = "Deploy to production?"
run = "./deploy.sh"

[monorepo.task_defaults.reset-db]
confirm = { message = "This deletes all data. Continue?", default = "no" }
run = "dropdb app && createdb app"
```

### `monorepo.task_defaults.<key>.depends`

```toml
[monorepo.task_defaults.cargo-test]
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

### `monorepo.task_defaults.<key>.daemons`

```toml
[settings]
experimental = true

[daemons]
postgres = "18"

[monorepo.task_defaults.dev]
daemons = "postgres"
run = "npm run dev"
```

### `monorepo.task_defaults.<key>.daemons.name`

```toml
[settings]
experimental = true

[daemons.api]
run = "exec npm run dev"

[monorepo.task_defaults.e2e]
daemons = { name = "api", stop = "after" }
run = "playwright test"
```

### `monorepo.task_defaults.<key>.daemons.stop`

```toml
[settings]
experimental = true

[daemons.api]
run = "exec npm run dev"

[monorepo.task_defaults.e2e]
daemons = { name = "api", stop = "after" }
run = "playwright test"
```

### `monorepo.task_defaults.<key>.depends_post`

```toml
[monorepo.task_defaults.cargo-build]
run = "cargo build"
depends_post = ["notify"]

[tasks.notify]
run = "echo build finished"

# `mise run build` also runs notify afterwards
[tasks.build]
extends = "cargo-build"
```

### `monorepo.task_defaults.<key>.wait_for`

```toml
[monorepo.task_defaults.cargo-build]
run = "cargo build"
wait_for = ["lint"]

[tasks.lint]
run = "cargo clippy"

# lint is not required, but if it is part of the run, build waits for it
[tasks.build]
extends = "cargo-build"
```

### `monorepo.task_defaults.<key>.description`

```toml
[monorepo.task_defaults.build]
description = "Compile the project"
run = "cargo build"
```

### `monorepo.task_defaults.<key>.tags`

```toml
[monorepo.task_defaults.clippy]
tags = "lint"
run = "cargo clippy"

[monorepo.task_defaults.e2e]
tags = ["test", "slow"]
run = "./e2e/run"
```

### `monorepo.task_defaults.<key>.dir`

```toml
[monorepo.task_defaults.build-web]
dir = "web"
run = "npm run build"

[monorepo.task_defaults.test-api]
dir = "{{ config_root }}/services/api"
run = "go test ./..."
```

### `monorepo.task_defaults.<key>.env`

```toml
[monorepo.task_defaults.test]
run = "cargo test"

[monorepo.task_defaults.test.env]
RUST_BACKTRACE = "1"
DATABASE_URL = "postgres://localhost/test"
```

### `monorepo.task_defaults.<key>.vars`

```toml
[monorepo.task_defaults.deploy]
run = "./deploy.sh {{ vars.environment }}"

[monorepo.task_defaults.deploy.vars]
environment = "staging"
```

### `monorepo.task_defaults.<key>.tools`

```toml
# Tools only this task needs; they are installed the first time it runs
[monorepo.task_defaults.docs]
description = "Build the docs"
run = "mdbook build"

[monorepo.task_defaults.docs.tools]
mdbook = "latest"
node = "22"
```

### `monorepo.task_defaults.<key>.packages`

```toml
[monorepo.task_defaults.build]
run = "make"

[monorepo.task_defaults.build.packages]
zlib = "*"
```

### `monorepo.task_defaults.<key>.packages.<key>`

```toml
[monorepo.task_defaults.ci.packages]
"conda:zlib" = ">=1.2"
```

### `monorepo.task_defaults.<key>.matrix`

```toml
# Runs `npm test` once with each Node version (experimental)
[monorepo.task_defaults.test]
run = "npm test"
matrix = { node = ["20", "22", "24"] }
```

### `monorepo.task_defaults.<key>.matrix.<key>`

```toml
[monorepo.task_defaults.test]
run = "npm test"

[monorepo.task_defaults.test.matrix]
node = ["20", "22", "24"]
```

### `monorepo.task_defaults.<key>.hide`

```toml
# Left out of `mise tasks`, still runnable
[monorepo.task_defaults.internal-setup]
hide = true
run = "./scripts/setup.sh"
```

### `monorepo.task_defaults.<key>.outputs`

```toml
[monorepo.task_defaults.build]
sources = ["src/**/*.ts", "package.json"]
outputs = ["dist/**/*"]
run = "npm run build"
```

### `monorepo.task_defaults.<key>.cache`

```toml
[monorepo.task_defaults.build]
run = "npm run build"
sources = ["src/**/*", "package.json"]
outputs = ["dist/**/*"]

[monorepo.task_defaults.build.cache]
enabled = true
env = ["NODE_ENV"]
```

### `monorepo.task_defaults.<key>.output`

```toml
[monorepo.task_defaults.build]
output = "prefix"
run = "cargo build"

[monorepo.task_defaults.watch]
output = "interleave"
run = "npm run watch"
```

### `monorepo.task_defaults.<key>.quiet`

```toml
# Do not print the `[task] $ command` line
[monorepo.task_defaults.version]
quiet = true
run = "cargo pkgid"
```

### `monorepo.task_defaults.<key>.silent`

```toml
# Print nothing at all, or just hide one stream
[monorepo.task_defaults.version]
silent = true
run = "cargo pkgid"

[monorepo.task_defaults.probe]
silent = "stderr"
run = "./probe.sh"
```

### `monorepo.task_defaults.<key>.interactive`

```toml
[monorepo.task_defaults.login]
interactive = true
run = "aws sso login"
```

### `monorepo.task_defaults.<key>.run`

```toml
# One command
[monorepo.task_defaults.build]
run = "cargo build"

# Several, run one after another
[monorepo.task_defaults.ci]
run = [
  "cargo fmt --check",
  "cargo clippy",
  "cargo test",
]

# Other tasks, and commands, mixed
[monorepo.task_defaults.release]
run = [
  { task = "ci" },
  "cargo publish",
]

# Start with a multi-line script
[monorepo.task_defaults.setup]
run = """
#!/usr/bin/env bash
set -euo pipefail
npm ci
npm run build
"""
```

### `monorepo.task_defaults.<key>.run_windows`

```toml
[monorepo.task_defaults.clean]
run = "rm -rf dist"
run_windows = "rmdir /s /q dist"
```

### `monorepo.task_defaults.<key>.file`

```toml
# Run a script instead of an inline command
[monorepo.task_defaults.deploy]
file = "scripts/deploy.sh"
```

### `monorepo.task_defaults.<key>.sources`

```toml
# Skip the task when no source is newer than the outputs
[monorepo.task_defaults.build]
sources = ["src/**/*.rs", "Cargo.toml", "Cargo.lock"]
outputs = ["target/release/app"]
run = "cargo build --release"
```

### `monorepo.task_defaults.<key>.watch`

```toml
[monorepo.task_defaults.dev]
sources = ["src/**/*"]
run = "npm run dev"

[monorepo.task_defaults.dev.watch]
no_vcs_ignore = true
```

### `monorepo.task_defaults.<key>.shell`

```toml
[monorepo.task_defaults.build]
shell = "bash -c"
run = "set -euo pipefail; make all"

[monorepo.task_defaults.convert]
shell = "python -c"
run = "print('hello from python')"
```

### `monorepo.task_defaults.<key>.usage`

```toml
[monorepo.task_defaults.greet]
usage = '''
arg "<name>" help="Who to greet"
flag "-l --loud" help="Shout"
'''
run = 'echo "Hello, ${usage_name}"'
```

### `monorepo.task_defaults.<key>.timeout`

```toml
[monorepo.task_defaults.integration]
timeout = "10m"
run = "cargo test --test integration"
```

### `monorepo.task_defaults.<key>.lock.name`

```toml
[monorepo.task_defaults.build]
run = "cargo build"
lock = [{ name = "cpu", count = 2 }]
```

### `monorepo.task_defaults.<key>.skip_if`

```toml
# Do nothing when the output already exists
[monorepo.task_defaults.generate]
skip_if = "test -f generated/schema.json"
run = "./scripts/generate-schema.sh"
```

### `monorepo.task_defaults.<key>.mise_env`

```toml
[monorepo.task_defaults.test]
# Loads mise.test.toml for this task
mise_env = "test"
run = "rspec"
```

### `monorepo.task_defaults.<key>.deny_net`

```toml
[monorepo.task_defaults.build]
run = "npm run build"
deny_net = true
allow_write = ["./dist"]
```

### `monorepo.task_defaults.<key>.pass_through_env`

```toml
[monorepo.task_defaults.test]
run = "cargo test"
pass_through_env = ["HOME", "CARGO_HOME"]
```
