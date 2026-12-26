---
description: "Skip tasks whose inputs have not changed, and restore earlier results from mise's experimental artifact cache."
socialDescription: "Skip unchanged tasks, or restore earlier results from the experimental artifact cache."
---

# Task caching

mise can skip a task whose inputs have not changed in two ways. Freshness
checks compare file modification times and need only `sources` and `outputs`.
The artifact cache also brings back outputs you deleted and results from earlier
inputs, for example after you switch back to a branch you already built.

| Mechanism        | Compares                                       | When nothing changed                          | Status       |
| ---------------- | ---------------------------------------------- | --------------------------------------------- | ------------ |
| Freshness checks | Modification times of sources and outputs      | Skips the task and leaves its outputs alone   | Stable       |
| Artifact cache   | Source contents and the other cache-key inputs | Restores the outputs and replays the task log | Experimental |

To share artifact cache results between CI and developer machines, see
[Remote task cache](/tasks/remote-cache.html).

Try [a shared build](/tasks/web-api.html) to see how changing one source
reruns a build that two other tasks depend on.

## Skip up-to-date tasks

Give a task `sources` and `outputs`:

```mise-toml
[tasks.build]
run = "cargo build"
sources = ["Cargo.toml", "src/**/*.rs"]
outputs = ["target/debug/mycli"]
```

[`mise run build`](/cli/run.html) runs `cargo build` the first time. On later
runs it prints `[build] sources up-to-date, skipping` until the task becomes
[stale](#what-makes-a-task-stale). Use `mise run --force build` to run it
anyway; `--force` also reruns the task's dependencies.

[`sources`](/tasks/incremental-builds.html#sources) and
[`outputs`](/tasks/incremental-builds.html#outputs) accept globs, `!`
exclusions, and usage arguments; the task configuration reference describes the
pattern syntax. [`mise watch`](/cli/watch.html) uses the same `sources` to decide
which files to watch.

### What makes a task stale

A task with `sources` is up to date only when all of these hold:

- Every declared output exists.
- The newest source file is older than the newest output file.
- The list of source files, and the size and modification time of each, match
  what mise recorded after the task last succeeded. Deleting a source, adding
  one, or restoring an older copy therefore makes the task stale.
- No source has a modification time of zero (1970-01-01), which some archive
  tools set.
- No dependency that has its own `sources` ran or restored outputs in the same
  `mise run`, unless the task reads that dependency's outputs as sources (see
  [Dependencies](#dependencies)).

mise adds the config file that defines the task to its sources, and the script
its `file` names. Editing that config file, even to change a different task,
makes the task stale.

A config file that only provides an inherited `[env]` value is not added. In a
monorepo, changing `[env]` in the root `mise.toml` leaves a task defined in
`packages/api/mise.toml` fresh. If the task depends on such a value, add
`"../../mise.toml"` to its `sources`; any edit to that file then makes it stale.

A failed run records nothing, so the task stays stale until it succeeds.

### Outputs

- Explicit paths or globs, such as `outputs = ["dist"]`, are compared by the
  [freshness rules](#what-makes-a-task-stale).
- When a task has `sources` but no `outputs`, mise uses
  `outputs = { auto = true }`. It touches a marker file in its state directory
  after each successful run, so the task reruns when a source changes after
  that run.
- `outputs = []` declares that the task writes no files. Freshness checks then
  never skip it. With the [artifact cache](#enable-artifact-caching), mise
  caches its result and log instead.

### Dependencies

When a dependency that has `sources` runs or restores its outputs from the
artifact cache, for any reason including `--force`, every task that depends on
it also runs, even when its own sources are unchanged:

```mise-toml
[tasks."core:build"]
run = "tsc -p packages/core"
sources = ["packages/core/src/**/*.ts"]
outputs = ["packages/core/dist/**/*.js"]

[tasks."frontend:build"]
run = "tsc -p packages/frontend"
sources = ["packages/frontend/src/**/*.ts"]
outputs = ["packages/frontend/dist/**/*.js"]
depends = ["core:build"]
```

A change in `packages/core/src/` runs both tasks. With no changes, both are
skipped. A dependency without `sources` runs every time, so it does not
invalidate the tasks that depend on it.

The dependency does not have to run in the same `mise run`. mise records the
state each dependency with `sources` had when a task last completed, so running
`mise run core:build` on its own after a change still makes the next
`mise run frontend:build` run `frontend:build`. The first run after upgrading
from a mise version that did not record this runs such a task once.

#### Reading a dependency's outputs

With
[`task.source_freshness_hash_contents`](/configuration/settings.html#task.source_freshness_hash_contents),
a task can list a dependency's outputs in its own `sources`. When they cover
every file the dependency's `outputs` select, the task is judged by the contents
of those files instead: a dependency that runs and writes the same bytes, such
as after a comment-only edit, leaves the task up to date, and one that changes
them makes it stale. This holds whether the dependency ran in the same
`mise run` or an earlier one. mise records the outputs' contents when the task
starts, so outputs that another `mise run` changes while the task runs still
make it run next time.

```mise-toml
[settings.task]
source_freshness_hash_contents = true

[tasks.lib]
dir = "lib"
run = "zig build"
sources = ["src/**/*.zig", "build.zig"]
outputs = ["zig-out/lib/libfoo.a"]

[tasks.app]
dir = "app"
depends = ["lib"]
run = "pytest"
sources = ["src/**/*.py", "../lib/zig-out/lib/libfoo.a"]
outputs = { auto = true }
```

A dependency still makes the task run as described above when:

- the task's `sources` leave out any of the dependency's output files;
- the outputs include an empty directory, or something that is neither a file
  nor a directory, such as a FIFO, which a source hash cannot see;
- the output is a uv workspace `uv.lock` or root `pyproject.toml` that the task
  hashes only in part (see [uv workspaces](#uv-workspaces));
- the dependency has no `outputs`, `outputs = []`, or
  `outputs = { auto = true }`, whose marker file has no content to compare;
- the task uses the [artifact cache](#enable-artifact-caching), whose key still
  follows the dependency;
- `source_freshness_hash_contents` is off. Rewriting an output then gives it a
  new modification time, which makes the task stale anyway.

### Inputs shared by every task

[`task_config.global_inputs`](/tasks/task-configuration.html#task_config.global_inputs)
<Badge type="warning" text="experimental" /> adds source patterns to every task
in a config scope, such as lockfiles that should invalidate everything. A task
without its own `sources` then gets those inputs and automatic outputs, so mise
skips it while they are unchanged.

### Freshness settings

- [`task.source_freshness_hash_contents`](/configuration/settings.html#task.source_freshness_hash_contents)
  compares BLAKE3 hashes of the source contents with those recorded after the
  last successful run, and ignores modification times. A task is also stale when
  its outputs changed since that run. The first run after you enable it always
  runs the task. The artifact cache's check for
  [sources that change while a task runs](#sources-changed-during-a-run)
  compares contents too.
- [`task.source_freshness_equal_mtime_is_fresh`](/configuration/settings.html#task.source_freshness_equal_mtime_is_fresh)
  treats a source and output with the same modification time as up to date.
  Enable it on filesystems with coarse timestamps.

## Enable the artifact cache <Badge type="warning" text="experimental" /> {#enable-artifact-caching}

::: warning Experimental
The artifact cache requires `experimental = true`.
:::

Set `cache = { enabled = true }` on a task with `sources` and `outputs`. After a
successful run, mise stores the outputs and the task's log under a key computed
from the task's inputs. When the same inputs come back, mise restores them
instead of running the task.

```mise-toml
[settings]
experimental = true

[tasks.build]
run = "npm run build"
sources = ["package.json", "src/**"]
outputs = ["dist"]
cache = { enabled = true, env = ["NODE_ENV"] }
```

| Situation                                      | mise prints                                   | What happens                                              |
| ---------------------------------------------- | --------------------------------------------- | --------------------------------------------------------- |
| First run                                      | `[build] cache miss: no matching cache entry` | Runs `npm run build` and stores `dist` and the log        |
| Next run, nothing changed                      | `[build] sources up-to-date, skipping`        | Skips the task and replays the stored log                 |
| `dist` deleted                                 | `[build] restored outputs from cache 7ede…`   | Restores `dist` and replays the log without running       |
| `src` changed and built, then changed back     | `[build] restored outputs from cache 7ede…`   | Finds the entry for the earlier inputs and restores it    |
| `NODE_ENV=production`, a value not seen before | `[build] cache miss: no matching cache entry` | Runs the task and stores a second entry for the new value |

For checks such as lint or tests that write no files, set `outputs = []` to
cache only the result and the log. A rerun with unchanged inputs prints
`sources up-to-date, skipping` and replays the log. Restoring the result for
earlier inputs, for example after you revert a change, prints
`restored result from cache <key>`:

```mise-toml
[tasks.lint]
run = "eslint ."
sources = ["package.json", "src/**"]
outputs = []
cache = { enabled = true }
```

### Requirements

- [`experimental`](/configuration/settings.html#experimental) is `true`.
- The task has at least one entry in `sources`.
- The task has explicit `outputs` or `outputs = []`. Automatic outputs cannot be
  stored, and a list that holds only `!` exclusions selects nothing.
- Every output pattern, including the part after a `!` exclusion, is a relative
  path inside the task directory, and no output contains a source.

A task that sets `cache.enabled = true` without meeting these fails with an
error such as `task build cache requires at least one source`.

### When mise does not use the cache

- `mise run --task-cache off` or `MISE_TASK_CACHE=off` turns the artifact cache
  off for the run. Freshness checks still apply.
- `mise run --dry-run` does not read, write, or compute cache keys, unless you
  also ask for an [explanation](#inspect-and-diagnose-cached-results).
- `mise run --force` skips cache reads and runs the task, then stores the new
  result.
- A task that receives [`secrets`](/tasks/task-configuration.html#secrets) is
  never cached, because its log or outputs could contain them. mise warns, and
  freshness checks still apply.
- A `raw` or `interactive` task, or any task run with `--raw`, keeps the
  terminal, so mise has no log to capture and stores and restores nothing for
  it. mise still computes the key and skips the task while the key and the
  outputs are unchanged since its last run. Otherwise it warns and runs the
  task.
- A task runs instead of restoring when one of its dependencies has `sources`
  but no artifact cache and ran in the same `mise run`.

### Cache every eligible task in a project

Set `task_config.cache` to give every task in a config scope a default `cache`
value. Only tasks with at least one source and explicit outputs or
`outputs = []` receive it; other tasks stay uncached. A task's own `cache` value
replaces the default entirely.

```mise-toml
[settings]
experimental = true

[task_config.cache]
enabled = true
env = ["NODE_ENV"]
command_inputs = ["node --version"]

[tasks.build]
run = "npm run build"
sources = ["package.json", "src/**"]
outputs = ["dist"]

[tasks.deploy]
run = "./deploy.sh"
cache = { enabled = false }
```

In a monorepo, [`[monorepo.task_defaults]`](/tasks/workspace-graph.html#root-task-defaults)
can set `cache` for a task name in every project, and the Node.js workspace
provider reads `cache` from
[`turbo.json`](/tasks/workspace-graph.html#provider-task-suggestions).

## How a cached run works {#artifact-cache-flow}

```mermaid
---
config:
  htmlLabels: false
---
flowchart TB
    accTitle: How mise runs a task that has the artifact cache enabled
    accDescr: mise computes the cache key, skips the task when its outputs are up to date and the key is unchanged, restores a stored entry when one matches, and otherwise runs the task and stores a successful result.
    key["Compute cache key"]
    fresh{"Outputs up to date<br/>and key unchanged?"}
    skip["Skip the task<br/>Replay the log"]
    lookup{"Entry for this key<br/>in the cache?"}
    restore["Restore outputs<br/>Replay the log"]
    run["Run the task"]
    save["Store outputs<br/>and the log"]
    key --> fresh
    fresh -->|Yes| skip
    fresh -->|No| lookup
    lookup -->|Yes| restore
    lookup -->|No| run
    run -->|Success| save
```

mise computes the key first, so `cache.command_inputs` run even when the task is
then skipped. The skip requires both a
[freshness check](#what-makes-a-task-stale) and a key equal to the one stored by
the last run; for `outputs = []`, the key alone decides.
A lookup checks the local cache and then, when one is configured, the
[remote cache](/tasks/remote-cache.html). Failed runs are not stored.

When the task runs instead of restoring, mise prints the reason after
`cache miss:`:

- `no matching cache entry`
- `cache entry was corrupt`
- `cache entry exceeded its age limit`
- `forced execution`
- `cache reads are disabled`
- `dependency completed without a cache key`

### Sources changed during a run

A successful run is not stored when a source changed while the task ran, because
the key describes the content from before the run. mise warns
`input.txt changed while the task ran; not caching`, and tasks that depend on the
result get no cache hit from it. A file that newly matches `sources`, or a source
that was removed, counts as a change.

By default a source also counts as changed when only its timestamps moved, even
if its bytes are the same or were restored. With
[`task.source_freshness_hash_contents`](/configuration/settings.html#task.source_freshness_hash_contents),
mise then compares the file's contents with those in the key, so a code generator
that rewrites a source with identical bytes does not prevent caching. A source
that is changed and then restored during the run is accepted too.

## What goes into the cache key

- The paths and contents of the source files, plus the config file that defines
  the task. Paths are relative to the outermost config root, so checkouts at
  different locations share entries.
- The task definition: its name, `run` entries, arguments, shell, output
  patterns, directory, and whether it runs as a `depends_post` dependency.
- The values of the task's own `env` entries.
- The values, or absence, of the variables named in `cache.env` and
  `task_config.global_env`.
- The mise variables the task can see, from `[vars]` and the task's `vars`.
- The output of each `cache.command_inputs` command.
- The resolved tool versions, and a digest of each tool's options, such as
  `postinstall`, `install_env`, or backend options like `uvx_args`. Options that
  only choose the version (`minimum_release_age`, `prerelease`,
  `version_order`), and `os`, `depends`, `bump`, `skills`, `auto_update`,
  uninstall hooks, and credentials such as `headers`, are left out. So are
  options mise read back from an earlier install rather than from config. A task
  that sets [`enable_tools`](/tasks/task-configuration.html#enable-tools) is
  keyed on only the config's tools it names, plus its own `tools`, its matrix
  tools, and tools given with `mise run --tool`, which are kept even when the
  list is empty.
- The cache keys of cached dependencies.
- The operating system and architecture.
- For a task that runs in the [derived sandbox](#cache-sandbox), a marker and
  the paths its `allow_read` and `allow_write` add.

Other environment variables, whether inherited from your shell or set in
`[env]`, are part of the key only when you list them in `cache.env`. A source
outside the outermost config root, such as `../../shared/file`, is keyed by its
absolute path, so only checkouts at the same path share that entry.

### Inputs from other projects

A task's key reaches other projects only through the keys of its dependency
tasks. An edge in the [workspace graph](/tasks/workspace-graph.html) does not
add the files of the project it points to: it decides which projects
[`--affected`](/tasks/workspace-graph.html#affected-tasks) selects, and which
tasks an [upstream `^task` dependency](/tasks/workspace-graph.html#upstream-task-dependencies)
runs, but it puts nothing in the key by itself.

When a task reads files from another project, list them in its `sources`. This
matters most when that project is in another language and has no task the
dependent task could depend on. For example, a TypeScript client whose tests read
the route contract of a Rust API in `apps/api` lists that file in
`apps/client/mise.toml`:

```mise-toml
[tasks.test]
run = "pnpm vitest run"
sources = ["src/**", "package.json", "../api/routes.json"]
outputs = []
cache = { enabled = true }
```

With the edge from the client to the API declared, `--affected` selects the
client when `routes.json` changes, and the changed source makes the cached test
result stale. Without the source entry, mise would restore the earlier pass.

## External dependencies and lockfiles

Declare dependency manifests and lockfiles as sources so dependency updates
invalidate the cache. List them in a task's `sources`, share them through an
input group, or apply them to every task in a config scope with
`task_config.global_inputs`:

```mise-toml
[settings]
experimental = true

[task_config]
global_inputs = ["@group:node-dependencies"]

[task_config.input_groups]
node-dependencies = ["package.json", "pnpm-lock.yaml"]

[tasks.build]
run = "pnpm build"
sources = ["src/**"]
outputs = ["dist"]
cache = { enabled = true }
```

The lockfile describes the resolved dependency graph, so do not list installed
dependency directories such as `node_modules`. Resolved mise tools are already
part of the key.

### uv workspaces

With [`task.source_freshness_hash_contents`](/configuration/settings.html#task.source_freshness_hash_contents),
a task that runs in a uv workspace member and lists the workspace's `uv.lock` or
root `pyproject.toml` in `sources` is not made stale by changes that cannot reach
its environment:

- From `uv.lock`, only the member's own entry and the packages it locks, directly or
  through other members, count, together with the packages the root's dependency
  groups name or no member reaches, and everything outside the package list, such as
  `requires-python`. Adding a dependency to another member leaves the task fresh.
- From the root `pyproject.toml`, everything counts except `[tool.uv.workspace]`
  `members` and `exclude`.

```mise-toml
# packages/api/mise.toml
[tasks.test]
run = "uv run --frozen pytest"
sources = ["src/**", "tests/**", "pyproject.toml", "../../uv.lock", "^src/**"]
```

`uv.lock` does not change when the code of another member does, so
[`^src/**`](/tasks/workspace-graph.html#upstream-sources) adds the sources of the
members this one depends on. It requires `monorepo_root = true` in the root config.

List the root `pyproject.toml` only in tasks that read settings from it, such as a
Ruff task when `[tool.ruff]` is there, or this one when `[tool.pytest]` or
`[tool.pytest.ini_options]` is. In any other task, a change to an unrelated `[tool.*]`
table makes it run again for nothing.

A task that runs at the workspace root, or whose project the lockfile does not list or
the workspace's `members` and `exclude` do not currently select, hashes both files whole, as does a file that does not parse. Without
`source_freshness_hash_contents`, any change to either file makes the task stale. The
task cache key is unchanged: it still hashes both files whole.

### Command inputs

Use `cache.command_inputs` for external state that committed files do not
capture, such as a package registry selection or a compiler wrapper version:

```mise-toml
[tasks.build]
run = "pnpm build"
sources = ["package.json", "pnpm-lock.yaml", "src/**"]
outputs = ["dist"]
cache = { enabled = true, command_inputs = ["pnpm config get registry"] }
```

Each command runs before the cache lookup, with the task's shell (including a
`--shell` override on the command line), environment, tools, working directory,
and sandbox. Its command text, stdout, and stderr become part of the key; mise
hashes the output without printing or keeping it.

A command input must be non-empty and exit successfully. It inherits the task's
`timeout`, or 30 seconds when the task has none, and may print at most 16 MiB
across stdout and stderr. Keep command inputs fast, deterministic, and free of
side effects, because they run every time mise computes the key, including for
`raw` and `interactive` tasks. They do not run during a dry run unless you
request a cache-key explanation with `--task-cache-explain` or
`--task-cache-explain-json`.

### Environment variables and cache keys

`task_config.global_env` adds variable names to the `cache.env` of every
cache-enabled task in the config scope, including tasks that set their own
`cache`:

```mise-toml
[task_config]
global_env = ["CI", "NODE_ENV"]
```

Pass credentials and other values that must not affect the key with
[`pass_through_env`](/tasks/task-configuration.html#sandbox) on a
task, or `task_config.global_pass_through_env` for every task in the scope:

```mise-toml
[task_config]
global_pass_through_env = ["CI_JOB_TOKEN"]

[tasks.build]
pass_through_env = ["NPM_TOKEN"]
```

These lists matter when environment sandboxing is active through `allow_env`,
`deny_env`, `deny_all`, or the matching command-line options. Without a sandbox,
tasks inherit your whole environment anyway. In a sandbox, a cache-enabled task
still receives the variables named in `cache.env` and `task_config.global_env`;
a task without an enabled cache does not.

A pass-through variable can change what the task does without changing the key,
so do not use one for a value that affects the outputs. mise does not store
pass-through values, but a task can still write them into its log or outputs.

## Cache correctness and deterministic tasks

Enabling `cache` asserts that the same cache-key inputs always produce the same
log and outputs. Every value that can change the result must be in the key: a
source or input group, a resolved mise tool, `cache.env`,
`cache.command_inputs`, or a cached dependency. That includes configuration and
lockfiles, locale and feature flags, compiler wrappers, generated inputs, and
the state of external services the task reads. The operating system and
architecture are added automatically; nothing else about the machine is.

A cached task must not depend on undeclared files, the clock, randomness,
changing network responses, or ambient environment variables. When you cannot
capture such an input reliably, do not cache the task. A task that uses a
credential only to download content must key on a lockfile or digest of that
content, not on the credential.

Declared outputs must describe everything a hit needs to reproduce. mise does
not replay side effects outside them, such as database writes, deployments,
notifications, or changes elsewhere in the workspace. `outputs = []` is correct
only when the task changes no files that later work depends on.

When you are unsure, run with `--task-cache off` while you investigate, add the
missing inputs, and run with `--force` once before you trust new entries. On
Linux, an [audit](#find-undeclared-inputs-on-linux) can show many undeclared
reads and writes, and a [derived sandbox](#cache-sandbox) can refuse them, but
neither can prove that a task is deterministic.

### Refuse undeclared inputs on Linux {#cache-sandbox}

Set `cache.sandbox = true` to run the task in a [sandbox](/sandboxing.html)
that mise derives from the cache declaration. A read the key does not cover
then fails the task instead of ending up in a stored result:

```mise-toml
[tasks.compile]
run = "cc -o build/app src/main.c"
sources = ["src/**"]
outputs = ["build"]
cache = { enabled = true, sandbox = true }
```

| Access      | What the task gets                                                                                                                                                                              |
| ----------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Read        | Files that `sources` matches, the config files that define the task, the outputs of its cached dependencies, and the sandbox's [implicit paths](/sandboxing.html#implicit-access) except `/tmp` |
| List        | File names in the task directory and the directory that source patterns are matched from, but not the contents of files outside `sources`                                                       |
| Write       | The directories that hold its outputs, and a private temporary directory that mise passes as `TMPDIR` and removes afterwards                                                                    |
| Environment | The [essential variables](/sandboxing.html#environment-variables), the task's own `env` entries, and the variables in `cache.env`, `task_config.global_env` and `pass_through_env`              |
| Network     | None                                                                                                                                                                                            |

Everything else fails with an error such as `Permission denied`. A dependency
without an artifact cache has no key, so list the files the task reads from it
in `sources`. All of a task's `run` entries share one temporary directory.

mise creates each output directory before the task starts, including one that
`allow_write` already covers, and removes it again when the task leaves it
empty. The directory of an output pattern is the part
before its first wildcard. The directory of a plain path is its parent, or the
path itself when its parent holds sources. Landlock allows writes to a
directory, not to one file name, so outputs must not share a directory with
sources or with the config file. A symlink counts as the directory it leads
to. Such a task fails before it starts:

```text
task build: cache.sandbox cannot confine writes for output "*.o": ~/project also holds the task's sources. Put the outputs in a directory of their own, or list that directory in allow_write.
```

To allow more, list paths in the task's `allow_read` and `allow_write`, or pass
`--allow-read` and `--allow-write`. Those paths become part of the key; the
contents of the files do not, so add a file that changes the result to
`sources` instead. The key holds the directory a path leads to, not the way it
was written: `--allow-read=lib` is a different path from each directory you run
mise in, and `lib`, `./lib/`, a link to it and its absolute path are the same
one. A path that ends in `/` names a directory, so on a file it allows nothing.

Tools that mise did not install, such as a toolchain in `~/.cargo` or a `shell`
that lives in the project, need an `allow_read` entry. A task that runs `mise`
itself needs one for the `mise` binary and for everything that command reads.

The sandbox follows the task's declaration, so `--task-cache off` does not turn
it off. The commands in `cache.command_inputs` run with the same read access,
and without the output directories or the temporary directory. Entries made in
the sandbox have keys of their own, so a result stored without it is never
restored for a task that asks for it. A `[tasks.<name>]` block that sets
`cache` for a file task replaces the `cache` in the script's `#MISE` header,
except that a `sandbox` the header turned on stays on.

The sandbox narrows what a task can reach; it does not make the task
deterministic. The clock, randomness, `/dev`, the tools mise installed, and
system paths stay available. On macOS and Windows, mise warns and runs the task
without the sandbox.

## Per-run cache access

`mise run --task-cache <mode>`, or `MISE_TASK_CACHE`, controls the artifact
cache for one run:

| Mode                   | Reads cached results | Stores new results | Notes                                                         |
| ---------------------- | -------------------- | ------------------ | ------------------------------------------------------------- |
| `read-write` (default) | Yes                  | Yes                |                                                               |
| `read-only`            | Yes                  | No                 | For runs that must not publish entries, such as pull requests |
| `write-only`           | No                   | Yes                | Always runs the task; use it to warm a cache                  |
| `off`                  | No                   | No                 | Freshness checks still apply                                  |
| `local-only`           | Yes                  | Yes                | Uses only the local cache and ignores a configured remote     |

```sh
# Do not publish entries from an untrusted pull request
mise run --task-cache read-only test

# Rebuild and store fresh entries without reading existing ones
mise run --task-cache write-only build

# Investigate a task without the cache
mise run --task-cache off --force build
```

`--task-cache` affects only the artifact cache. The unrelated `--no-cache` flag
refetches remote task files.

## Inspect and diagnose cached results

### Explain a cache key

`mise run --task-cache-explain <task>` lists the inputs that produced the key.
Add `--dry-run` to see them without running, restoring, or storing anything:

```sh
mise run --dry-run --task-cache-explain build
```

```text
[build] cache key inputs:
[build]   cache format: 2
[build]   action version: 1
[build]   task definition: included
[build]   sources: 2 files
[build]     source: mise.toml
[build]     source: src/a.txt
[build]   output patterns: 1
[build]     pattern: dist
[build]   resolved outputs: 1
[build]     output: dist
[build]   dependencies: 0 artifact keys
[build]   environment NODE_ENV: unset
[build]   command inputs: 0
[build]   variable: channel
[build]   tools: 0 resolved versions
[build]   platform: linux-x86_64
```

Values that could be secret appear only as names or counts: environment
variables show whether they are set, mise variables show their names, and the
task definition, source contents, command output, dependency keys, and tool
versions show a count or `included`. Command inputs still run, because their
output is part of the key.

`mise run --dry-run --task-cache-explain-json <task>` prints the same
information as one compact JSON object per task on stdout, with the same
redaction. Each object includes the opaque `cache_key`, so tools can tell runs
of the same task apart without seeing its arguments or environment.

### Measure hits

`mise run --task-cache-stats <task>` prints a summary after the run:

```text
Task cache: 1/2 hits (50%), 11 B restored, 5.5ms saved
```

It counts artifact cache lookups, the bytes of outputs and logs restored, and
the run time recorded when each restored entry was created. A task skipped by
the freshness check does no lookup, so a run where every task was up to date
prints `Task cache: no lookups`.

### List and clear entries

[`mise cache task <task>`](/cli/cache/task.html) lists every local entry for a
task: its key, whether it is the current entry, its stored and restorable sizes,
the recorded run time, the last access time, and the output roots. Add `--json`
for an array that includes each entry's checksum.

[`mise cache clear --task <task>`](/cli/cache/clear.html) deletes that task's
local entries and its record of the current entry. It leaves the outputs in your
working directory, other tasks' entries, and copies on a remote server alone. It
skips entries whose owner it cannot verify; `mise cache clear` without `--task`
removes everything.

### Find undeclared inputs on Linux

Set `cache.audit = true` to have mise trace the task with `strace` and warn about
undeclared files:

```mise-toml
[tasks.build]
run = "npm run build"
sources = ["package.json", "src/**"]
outputs = ["dist"]
cache = { enabled = true, audit = true }
```

A restored task does not run, so force a run to audit it:

```sh
mise run --force build
```

mise reports reads beneath the workspace root that no `sources` entry matches,
and writes beneath the task directory that no `outputs` entry matches. Paths are
relative to the task directory, using `..` for reads above it, so you can copy a
reported read into `sources` as printed. Reads of directories and of files
outside those roots, such as system libraries, are not reported. The audit only
warns: it does not stop the task or keep a successful result out of the cache.

The audit needs Linux and `strace` on `PATH`. Elsewhere, or without `strace`,
mise warns and runs the task without auditing.

The console shows at most 20 paths per task. To get every path, set
[`task.cache.audit_report`](/configuration/settings.html#task.cache.audit_report)
to a file. mise writes one JSON object per line with `task`, `kind`, and `path`
fields. Each `mise` invocation replaces the file, and every audited task in that
invocation adds its lines:

```sh
MISE_TASK_CACHE_AUDIT_REPORT=audit.jsonl mise run --force build
```

## Storage, retention, and output replay

mise stores entries in `$MISE_CACHE_DIR/task-artifacts/v2`. Set
[`task.cache_dir`](/configuration/settings.html#task.cache_dir) or
`MISE_TASK_CACHE_DIR` to use another parent directory; mise keeps the entries in
its `v2` subdirectory. `mise cache clear` and cache pruning include the task
cache wherever it lives.

Each entry holds the declared outputs as an archive and the task's stdout and
stderr. mise applies [redactions](/environments/secrets/#redaction) to the log
before storing it, but it does not scan output files or catch a credential it
does not know about. Do not cache a task that prints or writes secrets.

Set [`task.cache_max_size`](/configuration/settings.html#task.cache_max_size) to
bound the total size of the cache, or
[`task.cache_max_age`](/configuration/settings.html#task.cache_max_age) to drop
entries not used within a period. mise enforces both after storing a new entry,
removing the least recently used entries first, and treats an entry older than
the age limit as a miss.
[`mise cache prune`](/cli/cache/prune.html) and the occasional automatic prune
remove whole entries by the same last use, with `task.cache_max_age` as the
limit, or [`cache_prune_age`](/configuration/settings.html#cache_prune_age) when
it is unset. A job that only restores and saves a cache can prune it this way
without storing an entry.

mise verifies each entry's checksum before restoring it, and concurrent `mise`
processes can share the cache safely. A corrupt, partial, or unreadable entry,
or one holding a path that the task's `outputs` do not select, counts as a miss,
so the task runs. Errors while reading or writing the cache never turn a
successful task into a failure.

mise replays a restored log with the [output style](/tasks/running-tasks.html#output)
of the current run, so the style, including `silent`, and per-stream silencing
apply to it as they do to live output.

When a task depends on cached tasks, their keys are part of its key, so it can
restore its own entry after its dependencies run, are skipped, or are restored.
