---
description: "Compare the same commands at a repository root and inside a package, then see which tests a shared library change selects."
---

# Which packages will run?

In [Hello](/learn/monorepo.html), the site inherits Node from the root.
Now give a web app and an API a shared library. Start in a new directory
with Git and mise installed. The tasks print their package names so you
can see the selection without installing application dependencies.

```text
.
├── mise.toml
├── package.json
├── api/      mise.toml, package.json
├── web/      mise.toml, package.json
└── shared/   mise.toml, package.json, label.txt
```

## Describe the workspace

Create the three directories. Save these files at the root. The first
lists the directories with task definitions. The second tells mise
which packages belong to the npm workspace.

```toml [mise.toml]
monorepo_root = true

[monorepo]
config_roots = ["web", "api", "shared"]

[tools]
node = "24"

[tasks.check]
depends = ["//web:test", "//api:test", "//shared:test"]
```

```json [package.json]
{ "private": true, "workspaces": ["web", "api", "shared"] }
```

Declare the package dependencies. Both apps use `shared`.

```json [web/package.json]
{ "name": "web", "dependencies": { "shared": "*" } }
```

```json [api/package.json]
{ "name": "api", "dependencies": { "shared": "*" } }
```

```json [shared/package.json]
{ "name": "shared" }
```

Give each package the same task name and a distinct result.

```toml [web/mise.toml]
[tasks]
test = "echo web"
```

```toml [api/mise.toml]
[tasks]
test = "echo api"
```

```toml [shared/mise.toml]
[tasks]
test = "echo shared"
```

```text [shared/label.txt]
before
```

Review the files and make a baseline commit in this new directory.
You'll need a Git author identity. Install the workspace tools, then
run the root check. Look for all three package names in any order.

```sh
git init -b main
git add mise.toml package.json api web shared
git commit -m "Set up three workspace packages"
mise trust ./mise.toml
mise install --monorepo
mise run check
```

## Change directories

Run each command from the root, then from `web/`.

| Command                  | At the root                                       | In `web/`            |
| ------------------------ | ------------------------------------------------- | -------------------- |
| `mise config`            | Root `mise.toml`                                  | Also `web/mise.toml` |
| `mise ls --current node` | Root request `24`                                 | Same root request    |
| `mise tasks --all`       | `//:check` and three package tests                | Same four names      |
| `mise run //web:test`    | Prints `web`                                      | Prints `web`         |
| `mise tasks graph`       | `node:api` and `node:web` depend on `node:shared` | Same edges           |

`mise config` explains the current directory. The
[monorepo roots](/tasks/monorepo.html#tools) let mise find tasks and
install tools beyond that directory. The [project graph](/tasks/workspace-graph.html)
comes from package manifests. You can inspect it without running npm.

## Predict the CI selection

Return to the root. Change `before` to `after` in `shared/label.txt`
and leave the edit uncommitted. Which tests should run?

```sh
mise run --affected --affected-uncommitted --affected-explain --dry-run test
mise run --affected --affected-uncommitted test
```

Expect `//shared:test` because a tracked file changed and both
`//api:test` and `//web:test` because those projects depend on `shared`.
The flag limits this exercise to edits since the baseline. If the list is
empty, check `git diff`. If a consumer is missing, check
`mise tasks graph --explain` for the dependency edge.

Undo the text edit by hand and change only the message in `web/mise.toml`.
Repeat the dry run. This time only `//web:test` should appear.
For committed changes in CI, [compare the base and head revisions](/tasks/workspace-graph.html#affected-tasks).
