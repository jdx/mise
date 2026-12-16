---
description: "Run a task once per combination of tool versions, locally and as one CI job per combination."
socialDescription: "Test against several versions of Node, Python, or any tool mise manages, from one task."
---

# Matrix runs <Badge type="warning" text="experimental" />

A matrix runs a task once for each combination of tool versions, the way tox
and nox test a Python package against several interpreters, but for any tool
mise manages. Each combination is a _cell_.

Matrix runs are experimental. Turn them on with `experimental = true` under
`[settings]`, or with `MISE_EXPERIMENTAL=1`.

```mise-toml
[settings]
experimental = true

[tasks.test]
run = "npm test"
matrix = { node = ["20", "22", "24"] }
```

`mise run test` runs `npm test` three times, once with each Node version. The
output prefix names the cell:

<!-- cli: skip -->

```text
[test node@20] $ npm test
[test node@22] $ npm test
[test node@24] $ npm test
```

With several tools, the task runs once for every combination. This task runs
four times:

```mise-toml
[tasks.test]
run = "pnpm test"
matrix = { node = ["20", "22"], pnpm = ["9", "10"] }
```

Cells run in the order the versions are written, with the first tool varying
slowest. mise does not sort the versions.

## How a cell runs

- **Tools**: a cell runs with the task's usual tools, with the cell's versions
  in place of those tools, as if the task's [`tools`](/tasks/task-configuration.html#tools)
  listed them. A tool the task's `tools` already declares as a table keeps its
  options. `mise run` installs each cell's missing versions before it starts, as
  it does for any task's `tools`.
- **Versions** are requests, as in `[tools]`: `"22"`, `"lts"`, and `"latest"`
  each resolve as the tool's backend resolves them.
- **Parallelism**: cells are separate tasks, so they run in parallel up to the
  [`--jobs`](/cli/run.html) limit.
- **Dependencies** run once, before any cell, with their own tools. A
  dependency that has a `matrix` of its own runs as each of its cells, and the
  task that depends on it waits for all of them. So does a task with a `matrix`
  that a [`run`](/tasks/task-configuration.html#run) entry starts.
- **Environment**: each cell sets `MISE_TASK_MATRIX` to its label, such as
  `node@20` or `node@20 pnpm@9`. Cells share the task's working
  directory, so a task that writes the same files from every cell should name
  them per cell, or run with `--jobs 1`.
- **Failures**: by default, the first failing cell stops the run, as any failing
  task does. With `--continue-on-error`, every cell runs and the summary lists
  each one that failed with its label. The
  [`--report-file`](/cli/run.html) report gives each cell an
  entry with a `matrix` object, such as `"matrix": { "node": "20" }`.

## Choose cells on the command line

[`mise run --matrix`](/cli/run.html) sets the versions of
one tool for the tasks you name. Repeat it for more tools, and put it before the
task name:

```bash
# rerun one cell
mise run --matrix node=22 test

# replace the versions the task lists
mise run --matrix node=22,24 test

# run a task that has no matrix against two versions
mise run --matrix node=20,22 lint
```

The flag replaces the versions the task's `matrix` lists for the same tool, and
adds a tool the task does not list. It applies to the tasks you name, not to
their dependencies.

## Caching

The [artifact cache](/tasks/caching.html) key includes the resolved tool
versions and the task's own environment, which holds `MISE_TASK_MATRIX`, so
each cell has its own key and its own entry. A second `mise run test` restores
each cell from its entry, and a new release that a request such as `lts` now
resolves to is a cache miss. Cells are told apart by the versions as written:
`22` and `lts` get separate entries even while they resolve to the same
release.

The other tools in the task's toolset are part of the key too, as they are for
any task; [`enable_tools`](/tasks/task-configuration.html#enable-tools) leaves
out the ones the task does not use. The matrix tools are the task's own tools,
so they are always included. A tool that the `enable_tools` or `disable_tools` settings leave out
cannot be a matrix tool: mise stops with an error rather than run every cell
without it.

## One CI job per cell

`mise run --matrix-json` prints the cells without running anything, as the
JSON GitHub Actions takes for `strategy.matrix`:

```bash
mise run --matrix-json test
```

```json
{ "include": [{ "node": "20" }, { "node": "22" }, { "node": "24" }] }
```

Use it to start one job per cell, each of which runs its own cell:

```yaml
jobs:
  cells:
    runs-on: ubuntu-latest
    outputs:
      matrix: ${{ steps.cells.outputs.matrix }}
    steps:
      - uses: actions/checkout@v5
      - uses: jdx/mise-action@v3
      - id: cells
        run: echo "matrix=$(mise run --matrix-json test)" >> "$GITHUB_OUTPUT"
  test:
    needs: cells
    runs-on: ubuntu-latest
    strategy:
      fail-fast: false
      matrix: ${{ fromJSON(needs.cells.outputs.matrix) }}
    steps:
      - uses: actions/checkout@v5
      - uses: jdx/mise-action@v3
      - run: mise run --matrix node=${{ matrix.node }} test
```

A tool name that is not a plain word is read with brackets, such as
<code v-pre>${{ matrix['npm:typescript'] }}</code>. `--matrix` flags change the printed cells too.
The tasks you name must share one matrix.
