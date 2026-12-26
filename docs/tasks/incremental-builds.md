---
description: "Use source files and outputs to avoid rebuilding a project when its inputs have not changed."
---

# Skip unchanged work

Use source files and outputs to avoid rebuilding a project when its inputs have not changed.

## Skipping work

### `skip_if`

Type: `string`.

A shell command mise runs before the task. If it exits 0, mise skips the task,
prints `skip_if condition met, skipping`, and counts the task as successful;
any other exit status runs the task. Use it for work that depends on state no
file records, such as whether another tool is already set up:

```mise-toml
[tasks.setup]
skip_if = "examplectl workspace show"
run = "examplectl workspace init"
```

The command runs in the task's directory with the task's shell, environment,
and sandbox, after its [`depends`](/tasks/dependency-order.html#depends) and before
[`confirm`](/tasks/task-configuration.html#confirm). Its output is discarded and it gets no stdin, so it
cannot prompt. It does not receive the task's [`secrets`](/tasks/task-configuration.html#secrets), which mise
resolves only for a task that runs. A command that cannot start, times out (it
shares the task's [`timeout`](/tasks/task-configuration.html#timeout)), or is killed by a signal fails the
task. It supports Tera templates and the task's arguments, like `confirm`, and
works in file tasks as `#MISE skip_if="..."`. `mise run --force` runs the task
without checking, and `mise run --dry-run` prints the command without running
it.

A skipped task does not count as having done work, so a dependent task with
fresh [`sources`](/tasks/incremental-builds.html#sources) still skips. To make a task fail rather than skip
when something is missing, check for it in `run`, for example
`examplectl auth status || { echo "run examplectl login first" >&2; exit 1; }`.

### `sources`

Type: `string | string[]`.

Paths or glob patterns for the files the task reads. Used by freshness checks,
the [artifact cache](/tasks/caching.html), [`mise watch`](/cli/watch.html),
[`mise run --affected`](/tasks/workspace-graph.html#affected-tasks), and
[`task_source_files()`](/templates.html#task-source-files). See
[What makes a task stale](/tasks/caching.html#what-makes-a-task-stale) for
freshness rules, hash-based checks, and `--force`.

```mise-toml
[tasks.build]
run = "cargo build"
sources = ["Cargo.toml", "src/**/*.rs"]
outputs = ["target/debug/mycli"]
```

Entries accept globs (`src/**/*.rs`) and brace alternatives (`src/**/*.{js,ts}`).
When patterns match no files, mise prints a warning. Keep globs narrow so
freshness checks do not scan large directories.

Relative entries resolve from the task's [`dir`](/tasks/task-configuration.html#dir) (or config root when
unset) and may use `..` to reach files above it:

```mise-toml
[tasks.build]
dir = "packages/web"
run = "npm run build"
sources = ["src/**/*.ts", "../../node_modules/**"]
outputs = ["dist"]
```

`sources` and `outputs` can use the task's parsed [`usage`](/tasks/task-configuration.html#usage) arguments,
rendered before freshness or cache checks:

```mise-toml
[tasks.compile]
usage = 'arg "<target>"'
run = "compile {{ usage.target }} --output dist/{{ usage.target }}"
sources = ["src/{{ usage.target }}/**"]
outputs = ["dist/{{ usage.target }}"]
```

Entries can reference a named group with `@group:<name>`
([`task_config.input_groups`](/tasks/task-configuration.html#task_config.input_groups)), and
[`task_config.global_inputs`](/tasks/task-configuration.html#task_config.global_inputs) adds patterns to every
task under a config root.

#### Sources of upstream projects {#upstream-sources}

In a [workspace project graph](/tasks/workspace-graph.html), prefix a glob with
`^` (or exclude with `!^`) to apply it to every upstream project the task's
project depends on. See
[Upstream sources](/tasks/workspace-graph.html#upstream-sources).

`mise run --affected` matches changed files against `sources` using gitignore
rules: at the monorepo root, a bare name such as `go.mod` matches in any
subdirectory, whereas `./go.mod` (or `../../go.mod` from a project) matches only
that file.

#### Excluding sources

Entries in `sources` that start with `!` are excluded, following the convention
of gitignore, watchexec, and rsync. Exclusions affect the freshness check,
`task_source_files()`, and which files `mise watch` watches.

```mise-toml
[tasks.build]
sources = ["src/**/*.ts", "!src/**/*.test.ts", "!src/**/*.spec.ts", "tsconfig.json"]
run = "npm run build"
```

mise evaluates entries in order, and the last matching entry wins, so a later
entry can include a file that an earlier `!` excluded. For example,
`["src/**/*.ts", "!src/**/*.test.ts", "src/keep.test.ts"]` excludes every
`*.test.ts` file except `src/keep.test.ts`. To match a literal path that starts
with `!`, escape it as `\!` (`"\\!important.txt"` in a TOML basic string).

To keep freshness checks fast, mise does not walk into a directory when no source
can come from it. That covers a directory that fails a leading component of a
pattern (`packages/*/node_modules` for `packages/*/src/**/*`), and one that a `!`
entry ending in `/**` excludes (`!**/node_modules/**`) or that
[`!@gitignore`](/tasks/incremental-builds.html#excluding-files-git-ignores) drops. This is conservative: any
positive entry after the `!` entry, even an unrelated one, turns that skipping
off, and `task_source_files()` still walks excluded directories. An entry
without the trailing `/**`, such as `!**/node_modules`, excludes only the paths it
matches, so files below them can still be sources and mise still walks them.

#### Excluding files git ignores

The entry `!@gitignore` excludes the files git ignores from what the entries
before it matched, such as installed dependencies, build output, and editor
caches. Like a `!` pattern, it is evaluated in order, so a later entry can
include an ignored path again. That matters when one task's ignored output is
another task's input:

```mise-toml
[tasks.build]
sources = ["pkg/**", "!@gitignore", "pkg/dist/**"]
run = "npm run build"
```

Here a file under `pkg/` is a source unless git ignores it, and every file
under `pkg/dist/` is a source even though `.gitignore` lists `dist/`. A file git
tracks stays a source even when an ignore rule matches it. That includes a
deleted file for [`--affected`](/tasks/running-tasks.html#affected-tasks): a
task whose `sources` match it is still affected.

mise reads the repository's own rules: every `.gitignore` in the work tree and
`.git/info/exclude`. It leaves out your global excludes file
(`core.excludesFile`), so the same files count as sources on every machine.
Inside a submodule, that submodule's own rules and tracked files apply, as in
git. A task that runs in a git worktree or a cloned repository uses that
repository's rules, even when it sits in a folder an outer repository ignores.
Files inside `.git` are always excluded. Outside a git work tree, the entry
excludes nothing.

When no positive entry follows `!@gitignore`, mise does not walk into a
directory git ignores, the way `git ls-files` and ripgrep do not, so
`["**/*.png", "!@gitignore"]` stays fast next to a large ignored `node_modules`.
A directory that holds a file git tracks is not ignored and is still walked.
With a positive entry after `!@gitignore`, mise walks ignored directories again
and drops their files afterwards; add `!**/node_modules/**` to skip a large one.
`mise watch` ignores what git ignores already; see [`watch`](/tasks/incremental-builds.html#watch).

#### Dependency invalidation

When a dependency with `sources` runs or restores its outputs, every task that
depends on it runs too; see [Dependencies](/tasks/caching.html#dependencies).

### `outputs`

Type: `string | string[] | { auto: true }`. Default: `{ auto = true }`.

The files or directories the task creates, used by freshness checks and the
[artifact cache](/tasks/caching.html). Entries accept globs, brace alternatives
(`dist/{client,server}/**`), `!` exclusions evaluated in order, and `\!` to
escape a leading `!`:

```mise-toml
[tasks.build]
run = "npm run build"
sources = ["src/**"]
outputs = ["dist", "!dist/**/*.map", "!dist/.vite/**"]
```

Excluded files are ignored by freshness checks, omitted from artifact-cache
entries, and left untouched on disk when mise restores a cached artifact. See
[Outputs](/tasks/caching.html#outputs) for how `{ auto = true }`, explicit
paths, and `outputs = []` behave, and
[Requirements](/tasks/caching.html#requirements) for artifact-cache output
rules.

### `watch`

Type: `{ no_vcs_ignore: bool }`. Default: `{ no_vcs_ignore = false }`.

Options for running the task through [`mise watch`](/cli/watch.html). By
default, `mise watch` respects VCS ignore files such as `.gitignore`, even for
an ignored path listed in `sources`. Set `watch.no_vcs_ignore` for a task that
watches generated files that are deliberately kept out of version control:

```mise-toml
[tasks.generate]
run = "process generated/output.json"
sources = ["generated/output.json"]
watch = { no_vcs_ignore = true }
```

This is the same as passing `--no-vcs-ignore` to watchexec. watchexec applies
ignore options to the whole watch process, so when you watch several tasks
together and any of them sets this option, VCS ignores are off for all of them.
Keep `sources` narrow: watching large build, distribution, or dependency
directories without VCS ignores can add a lot of filesystem scanning.

### `cache` <Badge type="warning" text="experimental" />

Type: `{ enabled?: bool, audit?: bool, sandbox?: bool, env?: string[], command_inputs?: string[] }`.
Default: [`task_config.cache`](/tasks/task-configuration.html#task_config.cache) if set, otherwise
`{ enabled = false, audit = false, sandbox = false, env = [], command_inputs = [] }`.

Cache a successful run's outputs and logs, and restore them when the same
inputs come back. See [Task caching](/tasks/caching.html) for requirements,
setup, and debugging, and [Remote task cache](/tasks/remote-cache.html) to
share results between machines.

- `enabled`: store and restore this task's results.
- `env`: names of inherited environment variables whose values become part of
  the cache key.
- `command_inputs`: commands whose output becomes part of the cache key.
- `audit`: on Linux with `strace`, report project files the task read or wrote
  outside its declared sources and outputs.
- `sandbox`: on Linux, run the task in a
  [sandbox derived from its sources and outputs](/tasks/caching.html#cache-sandbox),
  so that reads and writes outside them fail.

```mise-toml
[tasks.build]
run = "npm run build"
sources = ["src/**", "package.json", "pnpm-lock.yaml"]
outputs = ["dist"]
cache = { enabled = true, env = ["NODE_ENV"], command_inputs = ["node --version"] }
```

Return to [task configuration](/tasks/task-configuration.html).
