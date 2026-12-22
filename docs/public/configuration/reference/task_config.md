# `task_config` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`

configuration for task execution and management.

- `task_config.cascade` (`boolean`): cascade task configuration to descendant config roots. Default: `false`.
- `task_config.dir` (`string`): default directory to run tasks in defined in this file.
- `task_config.project_tools_only` (`boolean`): give tasks only the tools that project config and the task declare, leaving out those declared only in global or system config. Default: `false`.
- `task_config.shell` (`string`): default shell to run tasks with in this config scope, or "mise" for the built-in shell.
- `task_config.cache` (`table`, experimental): default local artifact cache configuration for eligible tasks with sources and explicit outputs.
- `task_config.cache.enabled` (`boolean`): store and restore eligible task outputs from the local mise cache. Default: `false`.
- `task_config.cache.audit` (`boolean`): report project files read or written outside declared cache sources and outputs. Needs Linux and strace: elsewhere mise warns and runs the task without auditing. A task that is raw or interactive, or that receives secrets, is not audited either. Default: `false`.
- `task_config.cache.sandbox` (`boolean`): run eligible tasks in a sandbox that allows reading their sources and writing their outputs, and blocks the network and undeclared environment variables (enforced on Linux). Default: `false`.
- `task_config.cache.env` (`string[]`): ambient environment variable names whose values affect eligible task cache keys.
- `task_config.cache.command_inputs` (`string[]`): commands whose stdout and stderr affect eligible task cache keys.
- `task_config.rust_cache` (`boolean | table`, deprecated): deprecated no-op; use mbx for Rust action caching instead: https://mr-boxington.jdx.dev/getting-started.
- `task_config.rust_cache.enabled` (`boolean`, deprecated): deprecated no-op. Default: `true`.
- `task_config.rust_cache.verify` (`boolean`, deprecated): deprecated no-op. Default: `false`.
- `task_config.global_env` (`string[]`, experimental): ambient environment variable names added to every enabled task cache key in this config scope.
- `task_config.global_pass_through_env` (`string[]`, experimental): ambient environment variable names preserved under environment denial without affecting task cache keys.
- `task_config.global_inputs` (`string[]`, experimental): config-root-relative source patterns added to every task in this config scope; entries may reference input groups with `@group:<name>`.
- `task_config.input_groups` (`table`, experimental): reusable config-root-relative source groups referenced with `@group:<name>`.
- `task_config.input_groups.<key>` (`string[]`): source patterns in this group, relative to the config root; may reference other groups with `@group:<name>`.
- `task_config.includes` (`string[]`): files/directories to include searching for tasks. Can be local paths, git repository URLs using git:: prefix (e.g., git::https://github.com/org/repo.git//path?ref=branch), OCI artifacts using oci:: prefix (e.g., oci::ghcr.io/org/tasks:1.0.0), or zip archives using zip:: prefix (e.g., zip::https://example.com/tasks.zip).
- `task_config.excludes` (`string[]`): config-root-relative paths or glob patterns to exclude from file-task discovery.

## Examples

### `task_config`

```toml
[task_config]
dir = "{{ config_root }}/scripts"   # where tasks run, unless they say otherwise
shell = "bash -c"
includes = ["tasks", "scripts/tasks"]   # directories of file tasks
```

### `task_config.cascade`

```toml
# Tasks in subdirectories also see this directory's tasks
[task_config]
cascade = true
```

### `task_config.dir`

```toml
[task_config]
dir = "{{ config_root }}"
```

### `task_config.shell`

```toml
[task_config]
shell = "bash -c"
```

### `task_config.cache`

```toml
[task_config.cache]
enabled = true
audit = true
env = ["CI"]
```

### `task_config.includes`

```toml
[task_config]
includes = ["tasks", "scripts/tasks", "mise-tasks/*"]
```

### `task_config.excludes`

```toml
[task_config]
excludes = ["tasks/experimental"]
```
