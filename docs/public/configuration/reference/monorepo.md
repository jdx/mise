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
- `monorepo.task_defaults.<key>` (`table`): task template that can be extended by tasks. Same keys as `task_templates.<name>`, in [`task_templates`](https://mise.jdx.dev/configuration/reference/task_templates.md).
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
