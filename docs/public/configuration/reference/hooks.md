# `hooks` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`

hooks to run on events like cd, enter, leave.

- `hooks.enter` (`string | table | (string | table)[]`): hooks to run when an activated shell moves into the project.
- `hooks.enter.run` (`string`): inline hook command to run.
- `hooks.enter.run_windows` (`string`): inline hook command to run on Windows.
- `hooks.enter.shell` (`string`): inline shell command to use for run hooks, such as "bash -c"; or active shell name for current-shell hooks, such as "bash".
- `hooks.enter.script` (`string | string[]`): script or scripts to evaluate in the active shell for enter/leave/cd hooks; or deprecated alias for run when an enter/leave/cd hook has no shell.
- `hooks.enter.scripts` (`string[]`): scripts to evaluate in the active shell for enter/leave/cd hooks; or deprecated alias for run when an enter/leave/cd hook has no shell.
- `hooks.enter.task` (`string`): mise task to run.
- `hooks.leave` (`string | table | (string | table)[]`): hooks to run when an activated shell moves out of the project. Same keys as `hooks.enter`.
- `hooks.cd` (`string | table | (string | table)[]`): hooks to run when an activated shell changes to a directory inside the project. Same keys as `hooks.enter`.
- `hooks.preinstall` (`string | table | (string | table)[]`): hooks to run before mise installs tools.
- `hooks.preinstall.run` (`string`): inline hook command to run.
- `hooks.preinstall.run_windows` (`string`): inline hook command to run on Windows.
- `hooks.preinstall.shell` (`string`): inline shell command to use for run hooks, such as "bash -c"; or ignored for install/uninstall hooks that use script; use a run hook to select an inline shell; or ignored for install/uninstall hooks that use scripts; use a run hook to select an inline shell.
- `hooks.preinstall.script` (`string | string[]`, deprecated): deprecated alias for run in install/uninstall hooks; executes in a subprocess.
- `hooks.preinstall.scripts` (`string[]`, deprecated): deprecated alias for run in install/uninstall hooks; joins the scripts and executes them in a subprocess.
- `hooks.preinstall.task` (`string`): mise task to run.
- `hooks.postinstall` (`string | table | (string | table)[]`): hooks to run after mise installs tools. Same keys as `hooks.preinstall`.
- `hooks.preuninstall` (`string | table | (string | table)[]`): hooks to run before mise removes installed tool versions. Same keys as `hooks.preinstall`.
- `hooks.postuninstall` (`string | table | (string | table)[]`): hooks to run after mise removes installed tool versions. Same keys as `hooks.preinstall`.

## Examples

### `hooks`

```toml
[hooks]
enter = "echo 'welcome to {{ config_root }}'"
leave = "echo 'goodbye'"
postinstall = "npm install"

[[hooks.cd]]
run = "git fetch --quiet &"
```

### `hooks.enter`

```toml
[hooks]
enter = "echo 'entering the project'"

# or a list, with options
# [[hooks.enter]]
# shell = "bash"
# run = "echo 'entering the project'"
```

### `hooks.enter.script`

```toml
# Evaluated in the shell, so it can change the shell itself
[[hooks.enter]]
shell = "bash"
script = "source .venv/bin/activate"
```

### `hooks.enter.scripts`

```toml
[[hooks.enter]]
shell = "bash"
scripts = ["source .venv/bin/activate", "export APP_ENV=development"]
```

### `hooks.leave`

```toml
[hooks]
leave = "echo 'leaving the project'"
```

### `hooks.cd`

```toml
# Runs on every directory change inside the project
[hooks]
cd = "echo 'now in $PWD'"
```

### `hooks.preinstall`

```toml
[hooks]
preinstall = "echo 'about to install tools'"
```

### `hooks.postinstall`

```toml
[hooks]
postinstall = "npm install -g corepack"

# or run a task:
# [hooks.postinstall]
# task = "setup"
```

### `hooks.preuninstall`

```toml
[hooks]
preuninstall = "echo 'about to remove tools'"
```

### `hooks.postuninstall`

```toml
[hooks]
postuninstall = 'echo "removed: $MISE_UNINSTALLED_TOOLS"'

# or run a task:
# [hooks.postuninstall]
# task = "cleanup"
```
