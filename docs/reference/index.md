---
description: "Connect CLI commands to their mise.toml equivalents, settings, effects and troubleshooting guides."
---

# Reference

| Look up                            | Reference                                                                                                                                 |
| ---------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------- |
| Syntax, flags and examples         | [CLI commands](/cli/)                                                                                                                     |
| File structure, types and defaults | [mise.toml keys](/configuration/reference.html) · [Task fields](/tasks/task-configuration.html)                                           |
| Preferences and overrides          | [Settings](/configuration/settings.html) · [MISE_* variables](/configuration/environment-variables.html)                                  |
| Tool names and sources             | [Registry](/registry.html) · [Backends](/dev-tools/backends/)                                                                             |
| Files on disk                      | [Config locations](/configuration.html#mise-toml) · [Directories](/directories.html) · [Lock format](/dev-tools/mise-lock-reference.html) |

## From command to config

Each example starts with a trusted project containing an empty `mise.toml`,
using default settings. The examples show equivalent values. Formatting
and table layout can differ. Select a key in a code example for its schema
details or [edit a complete project](/configuration/playground.html).

### Select a tool {#tools}

[`mise use node@24`](/cli/use.html) installs Node if needed and records
a request. [`mise install`](/cli/install.html) alone reads existing
requests. [`mise exec node@24 -- node -v`](/cli/exec.html) tries one
without saving it.

```toml
[tools]
node = "24"
```

Check `mise ls --current` for the selected version and source.
If the wrong file changed, check [write targets](/configuration.html#target-file-for-write-operations)
and [pinning](/configuration/settings.html#pin). An existing local
override can still win when the shared file changes.

### Set a project variable {#env}

[`mise set NODE_ENV=test`](/cli/set.html) records a value.
[`mise unset NODE_ENV`](/cli/unset.html) removes the entry.

```toml
[env]
NODE_ENV = "test"
```

Use `mise exec -- node -p process.env.NODE_ENV` with Node installed.
If your prompt still sees an old value, check [activation](/shell-setup.html).
To load a whole file, use [env directives](/environments/#env-file).

### Name a command {#tasks}

[`mise tasks add test -- npm test`](/cli/tasks/add.html) creates a task.
[`mise run test`](/cli/run.html) executes it. Use a project with an npm test
script and its dependencies installed.

```toml
[tasks.test]
run = "npm test"
```

Check the source with `mise tasks info test`. If another task wins, see
[task precedence](/tasks/task-discovery.html).

### Lock tool versions {#settings}

[`mise lock`](/cli/lock.html) writes a lockfile once. With the
[lockfile setting](/configuration/settings.html#lockfile), installs and
upgrades maintain it automatically.

```toml
[settings]
lockfile = true
```

Check the diff before committing. A [missing platform entry](/errors.html#not-in-lockfile)
can prevent a locked install on another machine.
