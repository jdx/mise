# `tasks` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`

task runner tasks.

- `tasks.<name>` (`string | (string | table)[] | table`): a task: a script, a list of scripts and task references, or a table.
- `tasks.<name>.alias` (`string | string[]`): alias for this task.
- `tasks.<name>.confirm` (`string | table`): prompt to answer before this task's own command runs, after its dependencies.
- `tasks.<name>.confirm.message` (`string`): confirmation message before running this task.
- `tasks.<name>.confirm.default` (`string`): default value for confirmation (yes/no/true/false). Choices: `"yes"`, `"no"`, `"y"`, `"n"`, `"true"`, `"false"`.
- `tasks.<name>.confirm.yes` (`string`): custom label for the affirmative answer.
- `tasks.<name>.confirm.no` (`string`): custom label for the negative answer.
- `tasks.<name>.depends` (`string | (string | string[] | table)[] | table`): tasks that must finish before this task runs.
- `tasks.<name>.depends.task` (`string`): task name, alias, or pattern; needed unless `tag` is set.
- `tasks.<name>.depends.tag` (`string | string[] | array`): select the tasks that have this tag, or any of these tags; with `task`, only the tasks it matches that have one.
- `tasks.<name>.depends.args` (`string[]`): arguments to pass to the task.
- `tasks.<name>.depends.env` (`table`): environment variables to set for this dependency only.
- `tasks.<name>.depends.env.<NAME>` (`string`): value of this environment variable.
- `tasks.<name>.depends.optional` (`boolean`): do not fail when the task name or pattern has no matches.
- `tasks.<name>.daemons` (`boolean | string | table | (string | table)[]`, experimental): project daemons that must be running and ready before this task runs.
- `tasks.<name>.daemons.name` (`string`): name of a daemon declared in [daemons].
- `tasks.<name>.daemons.stop` (`"after"`): stop the daemon after the last overlapping run, if started for automatic cleanup.
- `tasks.<name>.depends_post` (`string | (string | string[] | table)[] | table`): tasks to run after this task finishes. Same keys as `tasks.<name>.depends`.
- `tasks.<name>.wait_for` (`string | (string | string[] | table)[] | table`): tasks to wait for if they are already scheduled, without adding them to the run. Same keys as `tasks.<name>.depends`.
- `tasks.<name>.description` (`string`): description of task.
- `tasks.<name>.tags` (`string | string[]`)
- `tasks.<name>.dir` (`string`): directory to run script in, default is the project's base directory. Default: `"{{ config_root }}"`.
- `tasks.<name>.env` (`table`): environment variables. Same keys as `env`, in [`env`](https://mise.jdx.dev/configuration/reference/env.md).
- `tasks.<name>.vars` (`table`): variables to set. Same keys as `vars`, in [`vars`](https://mise.jdx.dev/configuration/reference/vars.md).
- `tasks.<name>.tools` (`table`): tools to install/activate before running this task.
- `tasks.<name>.tools.<tool>` (`string | table`): a version of the tool, or a table with its version and options. Same keys as `tools.<tool>`, in [`tools`](https://mise.jdx.dev/configuration/reference/tools.md).
- `tasks.<name>.tools.<github:…>` (`string | table`): a tool installed with the github backend. Same keys as `tools.<github:…>`, in [`tools`](https://mise.jdx.dev/configuration/reference/tools.md).
- `tasks.<name>.tools.<gitlab:…>` (`string | table`): a tool installed with the gitlab backend. Same keys as `tools.<gitlab:…>`, in [`tools`](https://mise.jdx.dev/configuration/reference/tools.md).
- `tasks.<name>.tools.<forgejo:…>` (`string | table`): a tool installed with the forgejo backend. Same keys as `tools.<forgejo:…>`, in [`tools`](https://mise.jdx.dev/configuration/reference/tools.md).
- `tasks.<name>.tools.<http:…>` (`string | table`): a tool installed with the http backend. Same keys as `tools.<http:…>`, in [`tools`](https://mise.jdx.dev/configuration/reference/tools.md).
- `tasks.<name>.tools.<s3:…>` (`string | table`): a tool installed with the s3 backend. Same keys as `tools.<s3:…>`, in [`tools`](https://mise.jdx.dev/configuration/reference/tools.md).
- `tasks.<name>.tools.<aqua:…>` (`string | table`): a tool installed with the aqua backend. Same keys as `tools.<aqua:…>`, in [`tools`](https://mise.jdx.dev/configuration/reference/tools.md).
- `tasks.<name>.tools.<cargo:…>` (`string | table`): a tool installed with the cargo backend. Same keys as `tools.<cargo:…>`, in [`tools`](https://mise.jdx.dev/configuration/reference/tools.md).
- `tasks.<name>.tools.<nix:…>` (`string | table`, experimental): a tool installed from the Nix binary cache.
- `tasks.<name>.tools.<nix:…>.build` (`boolean | string`): build the tool on this machine if the Nix binary cache doesn't have it (default false).
- `tasks.<name>.tools.<npm:…>` (`string | table`): a tool installed with the npm backend. Same keys as `tools.<npm:…>`, in [`tools`](https://mise.jdx.dev/configuration/reference/tools.md).
- `tasks.<name>.tools.<pypi:…>` (`string | table`): a tool installed with the pypi backend. Same keys as `tools.<pypi:…>`, in [`tools`](https://mise.jdx.dev/configuration/reference/tools.md).
- `tasks.<name>.tools.<pipx:…>` (`string | table`): a tool installed with the pypi backend. Same keys as `tools.<pypi:…>`, in [`tools`](https://mise.jdx.dev/configuration/reference/tools.md).
- `tasks.<name>.tools.<gem:…>` (`string | table`): a tool installed with the gem backend.
- `tasks.<name>.tools.<gem:…>.source` (`string`): gem registry http(s) url used to resolve and install this gem.
- `tasks.<name>.tools.<go:…>` (`string | table`): a tool installed with the go backend.
- `tasks.<name>.tools.<go:…>.tags` (`string | string[]`): build tags passed to go install -tags.
- `tasks.<name>.tools.<conda:…>` (`string | table`): a tool installed with the conda backend.
- `tasks.<name>.tools.<conda:…>.channel` (`string`): conda channel to resolve the package from (default conda-forge).
- `tasks.<name>.tools.<spm:…>` (`string | table`): a tool installed with the spm backend. Same keys as `tools.<spm:…>`, in [`tools`](https://mise.jdx.dev/configuration/reference/tools.md).
- `tasks.<name>.tools.<packslip:…>` (`string | table`): a tool installed with the packslip backend. Same keys as `tools.<packslip:…>`, in [`tools`](https://mise.jdx.dev/configuration/reference/tools.md).
- `tasks.<name>.tools.<spinel:…>` (`string | table`, experimental): a tool installed with the spinel backend. Same keys as `tools.<spinel:…>`, in [`tools`](https://mise.jdx.dev/configuration/reference/tools.md).
- `tasks.<name>.tools.python` (`string | table`): the core python tool.
- `tasks.<name>.tools.python.patch_sysconfig` (`boolean | string | integer`): patch sysconfig paths of precompiled python after install (default true, unix only). Choices: `0`, `1`.
- `tasks.<name>.tools.python.virtualenv` (`string`, deprecated): virtualenv path to activate; use env._.python.venv instead.
- `tasks.<name>.tools.java` (`string | table`): the core java tool.
- `tasks.<name>.tools.java.release_type` (`string`): jdk metadata channel: ga (default) or ea for early access builds. Choices: `"ga"`, `"ea"`.
- `tasks.<name>.tools.rust` (`string | table`): the core rust tool. Same keys as `tools.rust`, in [`tools`](https://mise.jdx.dev/configuration/reference/tools.md).
- `tasks.<name>.tools.dotnet` (`string | table`): the core dotnet tool.
- `tasks.<name>.tools.dotnet.runtime` (`string`): install a shared runtime instead of the sdk; the version is the runtime version. Choices: `"dotnet"`, `"aspnetcore"`, `"windowsdesktop"`.
- `tasks.<name>.tools.dotnet-core` (`string | table`): the core dotnet tool.
- `tasks.<name>.tools.dotnet-core.runtime` (`string`): install a shared runtime instead of the sdk; the version is the runtime version. Choices: `"dotnet"`, `"aspnetcore"`, `"windowsdesktop"`.
- `tasks.<name>.packages` (`table`, experimental): native packages needed by this task, keyed by name or `provider:name` with provider-specific version requirements.
- `tasks.<name>.packages.<key>` (`string`)
- `tasks.<name>.enable_tools` (`string[]`): run the task with only these of the project's tools, on its `PATH` and in its cache key; the task's own `tools` are always included.
- `tasks.<name>.matrix` (`table`, experimental): run the task once per combination of these tool versions, e.g. `{ node = ["20", "22"] }`.
- `tasks.<name>.matrix.<key>` (`string[]`)
- `tasks.<name>.hide` (`boolean`): do not display this task. Default: `false`.
- `tasks.<name>.outputs` (`string[] | string | table`): files or directories this task creates; compared with `sources` to skip the task when it is up to date.
- `tasks.<name>.outputs.auto` (`boolean`): automatically touch an internal tracked file instead of specifying outputs; `false` is the same as leaving `outputs` unset.
- `tasks.<name>.cache` (`table`, experimental): local artifact cache for declared task outputs.
- `tasks.<name>.cache.enabled` (`boolean`): store and restore task outputs from the local mise cache. Default: `false`.
- `tasks.<name>.cache.audit` (`boolean`): report project files read or written outside declared cache sources and outputs. Needs Linux and strace: elsewhere mise warns and runs the task without auditing. A task that is raw or interactive, or that receives secrets, is not audited either. Default: `false`.
- `tasks.<name>.cache.sandbox` (`boolean`): run the task in a sandbox that allows reading its sources and writing its outputs, and blocks the network and undeclared environment variables (enforced on Linux). Default: `false`.
- `tasks.<name>.cache.env` (`string[]`): ambient environment variable names whose values affect the cache key.
- `tasks.<name>.cache.command_inputs` (`string[]`): commands whose stdout and stderr affect the cache key.
- `tasks.<name>.rust_cache` (`boolean | table`, deprecated): deprecated no-op; use mbx for Rust action caching instead: https://mr-boxington.jdx.dev/getting-started.
- `tasks.<name>.rust_cache.enabled` (`boolean`, deprecated): deprecated no-op. Default: `true`.
- `tasks.<name>.rust_cache.verify` (`boolean`, deprecated): deprecated no-op. Default: `false`.
- `tasks.<name>.output` (`string`): output style for this task (prefix, interleave, keep-order, replacing, summary, timed, quiet, silent). Independent of the quiet/silent verbosity fields. Choices: `"prefix"`, `"interleave"`, `"keep-order"`, `"replacing"`, `"summary"`, `"timed"`, `"quiet"`, `"silent"`.
- `tasks.<name>.quiet` (`boolean`): do not display mise information for this task. Default: `false`.
- `tasks.<name>.silent` (`boolean | string`): suppress all output for this task. Choices: `"stdout"`, `"stderr"`. Default: `false`.
- `tasks.<name>.interactive` (`boolean`): mark task as interactive, acquiring exclusive terminal access while allowing other non-interactive tasks to run in parallel. Default: `false`.
- `tasks.<name>.raw` (`boolean`): directly connect task to stdin/stdout/stderr. Default: `false`.
- `tasks.<name>.raw_args` (`boolean`): skip mise's argument parsing for this task — all arguments (including --help/-h) are forwarded verbatim to the underlying command. Use for tasks that proxy a tool with its own argument parser. Default: `false`.
- `tasks.<name>.run` (`string | table | (string | table)[]`): script to run.
- `tasks.<name>.run.task` (`string`): single task name to run.
- `tasks.<name>.run.args` (`string[]`): arguments to pass to the task.
- `tasks.<name>.run.env` (`table`): environment variables to set for the task.
- `tasks.<name>.run.env.<NAME>` (`string`): value of this environment variable.
- `tasks.<name>.run.tasks` (`string[]`): parallel task group to run.
- `tasks.<name>.run.parallel` (`string[]`): scripts to run in parallel, each in the task's own environment.
- `tasks.<name>.run_windows` (`string | table | (string | table)[]`): script to run. Same keys as `tasks.<name>.run`.
- `tasks.<name>.file` (`string`): Execute an external script.
- `tasks.<name>.sources` (`string[] | string`): files this task reads; mise skips the task when none changed since its outputs were written.
- `tasks.<name>.shard` (`string[] | string`, experimental): files `mise run --shard` splits between shards; each shard's task gets its share in `MISE_SHARD_FILES`.
- `tasks.<name>.watch` (`table`): options used by `mise watch` for this task.
- `tasks.<name>.watch.no_vcs_ignore` (`boolean`): do not load VCS ignore files such as `.gitignore` when watching this task. Default: `false`.
- `tasks.<name>.shell` (`string`): specify a shell command to run the script with, or "mise" for the built-in shell.
- `tasks.<name>.usage` (`string`): Specify usage (https://usage.jdx.dev/) specs for the task.
- `tasks.<name>.timeout` (`string`): timeout for this task.
- `tasks.<name>.retry` (`integer`, experimental): how many times to run the task's commands again after they fail; a task that fails and then passes is reported as flaky.
- `tasks.<name>.lock` (`boolean | string | table | (string | table)[]`): resources this task holds while its commands run, so runs that need the same one wait their turn.
- `tasks.<name>.lock.name` (`string`): a lock name shared by every task on this machine that names it.
- `tasks.<name>.lock.count` (`integer`): how many of the lock's slots the task holds while it runs; `task.lock_pools` sets how many slots the lock has, one unless it says more, and a count above that is lowered to it.
- `tasks.<name>.lock.if_pool` (`boolean`): take the lock only on a machine whose `task.lock_pools` declares this name, so a project can join a pool where one exists without serializing runs where none does; the default is to take it everywhere.
- `tasks.<name>.skip_if` (`string`): shell command checked before the task runs; if it exits 0, the task is skipped and counts as successful.
- `tasks.<name>.mise_env` (`string`): environments whose config files give this task its env, vars and tools, as `mise -E` would.
- `tasks.<name>.deny_all` (`boolean`): block reads, writes, network, and env vars. Default: `false`.
- `tasks.<name>.deny_read` (`boolean`): block filesystem reads. Default: `false`.
- `tasks.<name>.deny_write` (`boolean`): block all filesystem writes. Default: `false`.
- `tasks.<name>.deny_net` (`boolean`): block all network access. Default: `false`.
- `tasks.<name>.deny_env` (`boolean`): block env var inheritance. Default: `false`.
- `tasks.<name>.deny_unix` (`boolean`): block connections to Unix sockets outside the sandbox; Linux 7.1 or later. Default: `false`.
- `tasks.<name>.allow_read` (`string[]`): allow reads from specific paths.
- `tasks.<name>.allow_write` (`string[]`): allow writes to specific paths.
- `tasks.<name>.allow_net` (`string[]`): allow network to specific hosts; not supported yet, so Linux and macOS reject it.
- `tasks.<name>.allow_unix` (`string[]`): allow connections to the Unix sockets at specific paths (implies deny_unix); Linux 7.1 or later.
- `tasks.<name>.allow_env` (`string[]`): allow specific env vars through.
- `tasks.<name>.pass_through_env` (`string[]`, experimental): ambient env vars preserved under environment denial without affecting the task cache key.
- `tasks.<name>.secrets` (`string | string[]`, experimental): Secret keys this task receives when it starts, e.g. ["DEPLOY_KEY"]. Dependencies do not inherit them. See `mise secrets ls`.
- `tasks.<name>.extends` (`string`): name of the task template to extend.

## Examples

### `tasks`

```toml
[tasks.build]
description = "Compile the project"
run = "cargo build"

[tasks.test]
description = "Run the tests"
depends = ["build"]
run = "cargo test"

[tasks.lint]
run = ["cargo fmt --check", "cargo clippy"]
```

### `tasks.<name>`

```toml
# a task is a command...
[tasks.fmt]
run = "cargo fmt"

# ...or a table with options
[tasks.build]
description = "Compile the project"
depends = ["fmt"]
sources = ["src/**/*.rs", "Cargo.toml"]
outputs = ["target/debug/app"]
run = "cargo build"
```

### `tasks.<name>.alias`

```toml
[tasks.build]
alias = "b"
run = "cargo build"

[tasks.test]
alias = ["t", "check"]
run = "cargo test"
```

### `tasks.<name>.confirm`

```toml
[tasks.deploy]
confirm = "Deploy to production?"
run = "./deploy.sh"

[tasks.reset-db]
confirm = { message = "This deletes all data. Continue?", default = "no" }
run = "dropdb app && createdb app"
```

### `tasks.<name>.depends`

```toml
[tasks.build]
run = "cargo build"

[tasks.lint]
run = "cargo clippy"

# `mise run test` runs build and lint (in parallel) first
[tasks.test]
depends = ["build", "lint"]
run = "cargo test"

# arguments and environment can be passed to a dependency
[tasks.release]
depends = [{ task = "build", args = ["--release"], env = { CARGO_INCREMENTAL = "0" } }]
run = "cargo publish"
```

### `tasks.<name>.depends.task`

```toml
[tasks.release]
depends = [{ task = "build", args = ["--release"] }]
run = "cargo publish"
```

### `tasks.<name>.depends.args`

```toml
[tasks.release]
depends = [{ task = "build", args = ["--release"] }]
run = "cargo publish"
```

### `tasks.<name>.depends.env`

```toml
[tasks.release]
depends = [{ task = "build", env = { CARGO_INCREMENTAL = "0" } }]
run = "cargo publish"
```

### `tasks.<name>.depends.env.<NAME>`

```toml
[tasks.release]
depends = [{ task = "build", env = { CARGO_INCREMENTAL = "0" } }]
run = "cargo publish"
```

### `tasks.<name>.depends.optional`

```toml
# Run lint first if the project defines it; no error if it does not
[tasks.test]
depends = [{ task = "lint", optional = true }]
run = "cargo test"
```

### `tasks.<name>.daemons`

```toml
[settings]
experimental = true

[daemons]
postgres = "18"

[tasks.dev]
daemons = "postgres"
run = "npm run dev"
```

### `tasks.<name>.daemons.name`

```toml
[settings]
experimental = true

[daemons.api]
run = "exec npm run dev"

[tasks.e2e]
daemons = { name = "api", stop = "after" }
run = "playwright test"
```

### `tasks.<name>.daemons.stop`

```toml
[settings]
experimental = true

[daemons.api]
run = "exec npm run dev"

[tasks.e2e]
daemons = { name = "api", stop = "after" }
run = "playwright test"
```

### `tasks.<name>.depends_post`

```toml
# `mise run build` also runs notify afterwards
[tasks.build]
run = "cargo build"
depends_post = ["notify"]

[tasks.notify]
run = "echo build finished"
```

### `tasks.<name>.wait_for`

```toml
# lint is not required, but if it is part of the run, build waits for it
[tasks.build]
run = "cargo build"
wait_for = ["lint"]

[tasks.lint]
run = "cargo clippy"
```

### `tasks.<name>.description`

```toml
[tasks.build]
description = "Compile the project"
run = "cargo build"
```

### `tasks.<name>.tags`

```toml
[tasks.clippy]
tags = "lint"
run = "cargo clippy"

[tasks.e2e]
tags = ["test", "slow"]
run = "./e2e/run"
```

### `tasks.<name>.dir`

```toml
[tasks.build-web]
dir = "web"
run = "npm run build"

[tasks.test-api]
dir = "{{ config_root }}/services/api"
run = "go test ./..."
```

### `tasks.<name>.env`

```toml
[tasks.test]
run = "cargo test"

[tasks.test.env]
RUST_BACKTRACE = "1"
DATABASE_URL = "postgres://localhost/test"
```

### `tasks.<name>.vars`

```toml
[tasks.deploy]
run = "./deploy.sh {{ vars.environment }}"

[tasks.deploy.vars]
environment = "staging"
```

### `tasks.<name>.tools`

```toml
# Tools only this task needs; they are installed the first time it runs
[tasks.docs]
description = "Build the docs"
run = "mdbook build"

[tasks.docs.tools]
mdbook = "latest"
node = "22"
```

### `tasks.<name>.tools.<tool>`

```toml
[tasks.docs]
run = "mdbook build"

[tasks.docs.tools]
mdbook = "latest"
```

### `tasks.<name>.tools.<github:…>`

```toml
[tasks.build.tools]
"github:cli/cli" = "2"            # a release of any GitHub repository

[tasks.build.tools."github:BurntSushi/ripgrep"]
version = "14"
asset_pattern = "ripgrep-*-x86_64-unknown-linux-musl.tar.gz"
bin = "rg"
```

### `tasks.<name>.tools.<gitlab:…>`

```toml
[tasks.build.tools."gitlab:gitlab-org/cli"]
version = "1"
asset_pattern = "glab_*_linux_amd64.tar.gz"
```

### `tasks.<name>.tools.<forgejo:…>`

```toml
[tasks.build.tools."forgejo:forgejo/runner"]
version = "latest"
api_url = "https://code.forgejo.org/api/v1"
bin = "forgejo-runner"
```

### `tasks.<name>.tools.<http:…>`

```toml
[tasks.build.tools."http:my-cli"]
version = "1.2.3"
url = "https://example.com/my-cli-{{ version }}-linux-amd64.tar.gz"
checksum = "sha256:3b7a5e1f0c7d4a8e9f2b6c1d0e5a4f8b7c3d2e1a0f9b8c7d6e5f4a3b2c1d0e9f"
bin_path = "bin"
```

### `tasks.<name>.tools.<s3:…>`

```toml
[tasks.build.tools."s3:my-tool"]
version = "1.0.0"
url = "s3://my-bucket/tools/my-tool-v{{ version }}.tar.gz"
region = "us-east-1"
```

### `tasks.<name>.tools.<aqua:…>`

```toml
[tasks.build.tools]
"aqua:BurntSushi/ripgrep" = "latest"

[tasks.build.tools."aqua:cli/cli"]
version = "2"
symlink_bins = true
```

### `tasks.<name>.tools.<cargo:…>`

```toml
[tasks.build.tools]
"cargo:ripgrep" = "latest"

[tasks.build.tools."cargo:cargo-edit"]
version = "latest"
features = ["vendored-libgit2"]
locked = true
```

### `tasks.<name>.tools.<nix:…>`

```toml
[tasks.build.tools]
"nix:ripgrep" = "latest"

[tasks.build.tools."nix:pulumi-bin"]
version = "latest"
build = true
```

### `tasks.<name>.tools.<nix:…>.build`

```toml
[tasks.build.tools."nix:pulumi-bin"]
version = "latest"
build = true
```

### `tasks.<name>.tools.<npm:…>`

```toml
[tasks.build.tools]
"npm:prettier" = "3"

[tasks.build.tools."npm:typescript"]
version = "5"
```

### `tasks.<name>.tools.<pypi:…>`

```toml
[tasks.build.tools]
"pipx:black" = "latest"

[tasks.build.tools."pipx:httpie"]
version = "latest"
extras = ["socks"]
```

### `tasks.<name>.tools.<pipx:…>`

```toml
[tasks.build.tools]
"pipx:black" = "latest"

[tasks.build.tools."pipx:httpie"]
version = "latest"
extras = ["socks"]
```

### `tasks.<name>.tools.<gem:…>`

```toml
[tasks.build.tools]
"gem:rubocop" = "latest"

[tasks.build.tools."gem:rails"]
version = "7"
```

### `tasks.<name>.tools.<go:…>`

```toml
[tasks.build.tools]
"go:golang.org/x/tools/gopls" = "latest"

[tasks.build.tools."go:github.com/golangci/golangci-lint/cmd/golangci-lint"]
version = "latest"
tags = ["osusergo"]
```

### `tasks.<name>.tools.<conda:…>`

```toml
[tasks.build.tools."conda:ffmpeg"]
version = "latest"
channel = "conda-forge"
```

### `tasks.<name>.tools.<spm:…>`

```toml
[tasks.build.tools]
"spm:nicklockwood/SwiftFormat" = "latest"

[tasks.build.tools."spm:patricklorran/ios-settings"]
version = "latest"
provider = "gitlab"
```

### `tasks.<name>.tools.<packslip:…>`

```toml
[tasks.build.tools]
"packslip:github.com/jdx/hk" = "latest"

[tasks.build.tools."packslip:github.com/example/tool"]
version = "latest"
variant = "fips"
```

### `tasks.<name>.tools.<spinel:…>`

```toml
[settings]
experimental = true

[tasks.build.tools."spinel:tobi/try"]
version = "1.10.1"
entrypoint = "try.rb"
bin = "try"
tag_prefix = "v"
```

### `tasks.<name>.tools.python`

```toml
[tasks.build.tools.python]
version = "3.13"
patch_sysconfig = true
```

### `tasks.<name>.tools.java`

```toml
[tasks.build.tools.java]
version = "temurin-21"
release_type = "ga"
```

### `tasks.<name>.tools.rust`

```toml
[tasks.build.tools.rust]
version = "stable"
profile = "minimal"
components = ["clippy", "rustfmt"]
targets = ["wasm32-unknown-unknown"]
```

### `tasks.<name>.tools.dotnet`

```toml
[tasks.build.tools.dotnet]
version = "9"
runtime = "aspnetcore"
```

### `tasks.<name>.tools.dotnet-core`

```toml
[tasks.build.tools.dotnet-core]
version = "9"
runtime = "aspnetcore"
```

### `tasks.<name>.packages`

```toml
[tasks.build]
run = "make"

[tasks.build.packages]
zlib = "*"
```

### `tasks.<name>.packages.<key>`

```toml
[tasks.build.packages]
"conda:zlib" = ">=1.2"
```

### `tasks.<name>.matrix`

```toml
# Runs `npm test` once with each Node version (experimental)
[tasks.test]
run = "npm test"
matrix = { node = ["20", "22", "24"] }
```

### `tasks.<name>.matrix.<key>`

```toml
[tasks.test]
run = "npm test"

[tasks.test.matrix]
node = ["20", "22", "24"]
```

### `tasks.<name>.hide`

```toml
# Left out of `mise tasks`, still runnable
[tasks.internal-setup]
hide = true
run = "./scripts/setup.sh"
```

### `tasks.<name>.outputs`

```toml
[tasks.build]
sources = ["src/**/*.ts", "package.json"]
outputs = ["dist/**/*"]
run = "npm run build"
```

### `tasks.<name>.cache`

```toml
[tasks.build]
run = "npm run build"
sources = ["src/**/*", "package.json"]
outputs = ["dist/**/*"]

[tasks.build.cache]
enabled = true
env = ["NODE_ENV"]
```

### `tasks.<name>.output`

```toml
[tasks.build]
output = "prefix"
run = "cargo build"

[tasks.watch]
output = "interleave"
run = "npm run watch"
```

### `tasks.<name>.quiet`

```toml
# Do not print the `[task] $ command` line
[tasks.version]
quiet = true
run = "cargo pkgid"
```

### `tasks.<name>.silent`

```toml
# Print nothing at all, or just hide one stream
[tasks.version]
silent = true
run = "cargo pkgid"

[tasks.probe]
silent = "stderr"
run = "./probe.sh"
```

### `tasks.<name>.interactive`

```toml
[tasks.login]
interactive = true
run = "aws sso login"
```

### `tasks.<name>.run`

```toml
# One command
[tasks.build]
run = "cargo build"

# Several, run one after another
[tasks.ci]
run = [
  "cargo fmt --check",
  "cargo clippy",
  "cargo test",
]

# Other tasks, and commands, mixed
[tasks.release]
run = [
  { task = "ci" },
  "cargo publish",
]

# Start with a multi-line script
[tasks.setup]
run = """
#!/usr/bin/env bash
set -euo pipefail
npm ci
npm run build
"""
```

### `tasks.<name>.run.task`

```toml
[tasks.release]
run = [
  { task = "build", args = ["--release"] },
  "cargo publish",
]
```

### `tasks.<name>.run.args`

```toml
[tasks.ci]
run = [{ task = "lint", args = ["--fix"] }]
```

### `tasks.<name>.run.env`

```toml
[tasks.ci]
run = [{ task = "test", env = { CI = "1" } }]
```

### `tasks.<name>.run.env.<NAME>`

```toml
[tasks.ci]
run = [{ task = "test", env = { CI = "1" } }]
```

### `tasks.<name>.run.tasks`

```toml
# Run these tasks in parallel, then the next entry
[tasks.ci]
run = [{ tasks = ["lint", "test"] }, "echo done"]
```

### `tasks.<name>.run.parallel`

```toml
# Run these scripts in parallel, then the next entry
[tasks.check]
run = [{ parallel = ["cargo fmt --check", "cargo clippy"] }, "cargo test"]
```

### `tasks.<name>.run_windows`

```toml
[tasks.clean]
run = "rm -rf dist"
run_windows = "rmdir /s /q dist"
```

### `tasks.<name>.file`

```toml
# Run a script instead of an inline command
[tasks.deploy]
file = "scripts/deploy.sh"
```

### `tasks.<name>.sources`

```toml
# Skip the task when no source is newer than the outputs
[tasks.build]
sources = ["src/**/*.rs", "Cargo.toml", "Cargo.lock"]
outputs = ["target/release/app"]
run = "cargo build --release"
```

### `tasks.<name>.watch`

```toml
[tasks.dev]
sources = ["src/**/*"]
run = "npm run dev"

[tasks.dev.watch]
no_vcs_ignore = true
```

### `tasks.<name>.shell`

```toml
[tasks.build]
shell = "bash -c"
run = "set -euo pipefail; make all"

[tasks.convert]
shell = "python -c"
run = "print('hello from python')"
```

### `tasks.<name>.usage`

```toml
[tasks.greet]
usage = '''
arg "<name>" help="Who to greet"
flag "-l --loud" help="Shout"
'''
run = 'echo "Hello, ${usage_name}"'
```

### `tasks.<name>.timeout`

```toml
[tasks.integration]
timeout = "10m"
run = "cargo test --test integration"
```

### `tasks.<name>.lock.name`

```toml
[tasks.build]
run = "cargo build"
lock = [{ name = "cpu", count = 2 }]
```

### `tasks.<name>.skip_if`

```toml
# Do nothing when the output already exists
[tasks.generate]
skip_if = "test -f generated/schema.json"
run = "./scripts/generate-schema.sh"
```

### `tasks.<name>.mise_env`

```toml
[tasks.test]
# Loads mise.test.toml for this task
mise_env = "test"
run = "rspec"
```

### `tasks.<name>.deny_net`

```toml
[tasks.build]
run = "npm run build"
deny_net = true
allow_write = ["./dist"]
```

### `tasks.<name>.pass_through_env`

```toml
[tasks.test]
run = "cargo test"
pass_through_env = ["HOME", "CARGO_HOME"]
```

### `tasks.<name>.secrets`

```toml
[tasks.deploy]
secrets = ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"]
run = "./deploy.sh"
```

### `tasks.<name>.extends`

```toml
[task_templates.ci]
tools = { node = "22" }
env = { CI = "1" }

[tasks.test]
extends = "ci"
run = "npm test"
```
