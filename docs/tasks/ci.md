---
description: "Find tasks affected by a change and divide a run across parallel CI jobs."
---

# Select and split CI work

Start with a command that checks the whole project, such as
[the web app and API check](/tasks/web-api.html#ci). Once it passes, you can
limit work to changed files or split it across workers. Compare the selected
tasks with the full run before relying on the smaller set.

## Run the tasks a change affects {#affected-tasks}

`mise run --affected` runs only the matching tasks whose `sources` include a
file changed in Git:

```mise-toml [mise.toml]
[tasks."test:unit"]
sources = ["src/**"]
run = "cargo test"

[tasks."test:docs"]
sources = ["docs/**"]
run = "vale docs"
```

```sh
# After a commit that touches src/lib.rs, runs test:unit but not test:docs
mise run --affected 'test:*'

# Show why each task was or was not selected, without running anything
mise run --affected --affected-explain --dry-run 'test:*'
```

A task is also affected when a changed file is the config file that defines it
or the script its `file` names. A task without `sources` might read any file,
so mise runs it whenever anything changed. When nothing changed, `--affected`
runs nothing. Dependencies of a selected task still run, and the usual
[up-to-date check](/tasks/running-tasks.html#skip-tasks-that-are-up-to-date) still applies to every task;
add `--force` to run them regardless.

mise counts the same changes as in a monorepo: the commits between
`--affected-base` (default `HEAD~1`) and `--affected-head` (default `HEAD`),
plus uncommitted and untracked files when the head is checked out. The
`--affected-committed`, `--affected-uncommitted`, and `--affected-untracked`
flags narrow that, and `--affected-json` prints the selected tasks with their
reasons (`changed-source`, `task-config`, `task-file`, `no-sources`, or `argument-sources`
for sources that use <span v-pre>`{{ usage.* }}`</span>) and the `dependencies`
each one also runs. See
[Run affected tasks](/tasks/workspace-graph.html#affected-tasks) for how mise
picks the revisions in CI.

Under a monorepo root (`monorepo_root = true`), `--affected` selects
[projects](/tasks/workspace-graph.html#affected-tasks) instead, and runs the
matching tasks in every affected project.

### Symlinks and submodules in `sources` {#affected-symlinks-and-submodules}

Symlinks in the task directory and in the leading directories of a task's
`sources` are followed, as Git reports each file by its own path. A literal
source that is a symlink matches its target too, but a glob that matches a link
matches only the link's name; list the target, or the link literally, to catch
edits to the target.

A changed submodule counts as the files that changed in it, under its path, so
`sources` match inside submodules like any other directory. mise can only look
inside an initialized submodule: for one that is not checked out, Git reports
just its path, so add that path itself (such as `sub`) to `sources` to catch
the change. mise compares the commit the parent records for the submodule at
the merge base with the one at the head, and adds the submodule's working tree
only when it is checked out at that head; untracked files in such a submodule
count even when its recorded commit did not change.

Run from inside a submodule, `--affected` compares that submodule's own
history. A separate checkout nested in the project, such as an ignored clone,
counts its own changes.

## Split a task across CI jobs {#sharding}

<Badge type="warning" text="experimental" />

A test suite too slow for one CI job can be spread over several. List the
files to split in the task's [`shard`](/tasks/task-configuration.html#shard),
and pass each job its slice with `--shard K/N`:

```mise-toml [mise.toml]
[settings]
experimental = true

[tasks.test]
shard = ["tests/**/*_test.py"]
run = "pytest $MISE_SHARD_FILES"
```

```yaml
# .github/workflows/test.yml
jobs:
  test:
    strategy:
      matrix:
        shard: [1, 2, 3, 4]
    steps:
      - uses: actions/checkout@v4
      - uses: jdx/mise-action@v3
      - run: mise run --shard ${{ matrix.shard }}/4 test
```

```console
$ mise run --shard 2/4 test
[test] shard 2/4: 12 of 47 files
[test] $ pytest $MISE_SHARD_FILES
```

The task receives its slice in `MISE_SHARD_FILES`, one path per line, relative
to the task's directory, and the shard in `MISE_SHARD` (`2/4`). mise does not
look inside the files or run the tests itself: the task decides what to do with
its list. The shards together list every file exactly once. An unquoted
`$MISE_SHARD_FILES` splits on spaces too; if a path can hold one, split the list
on newlines instead:

```sh
printf '%s\n' "$MISE_SHARD_FILES" | tr '\n' '\0' | xargs -0 pytest
```

mise sorts the files by path and deals them out in turn, so the slices hold the
same number of files, give or take one, and every job computes the same slices
from the same checkout. They do not account for how long each file takes:
mise records how long a task ran, not each file in it, and the timings of one
job are not available to the others. A file added or removed moves other files
between shards.

- A shard with no files skips the task instead of running it with an empty
  list, which many test runners would take as "run everything". When the
  task's `shard` patterns match no files at all, the run fails instead, so a
  mistyped pattern does not make every job pass.
- Tasks that do not list `shard` files, such as the task's dependencies, run in
  full in every shard. When no task of the run lists any, mise warns.
- A shard run does not skip the task for
  [up-to-date sources](/tasks/running-tasks.html#skip-tasks-that-are-up-to-date), does not use the
  [artifact cache](/tasks/caching.html), and marks the task's sources as out of
  date, so the next run without `--shard` runs every file even if the shard
  wrote newer outputs: each shard runs different files.

`--shard` composes with [`--affected`](/tasks/ci.html#affected-tasks): `--affected` decides
whether the task runs at all, and `--shard` picks its slice of the full list.
`mise run --affected --shard 2/4 test` runs nothing when `test` is not affected,
and the second of four slices of all its files when it is.

Return to [running tasks](/tasks/running-tasks.html).
