# `completions` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`, experimental

shell completions keyed by command, registered for active tools or absolute script paths in global config.

- `completions.<key>` (`string | false | table`)
- `completions.<key>.run` (`string`): command that prints the completion script, starting with one of the tool's own executables; mise runs it without a shell when the command is completed, and {shell} stands for bash, zsh, fish or powershell.
- `completions.<key>.shells` (`string[]`): the shells the command prints a script for; every shell mise completes in when omitted; or shells to load the script in, all four when omitted.
- `completions.<key>.env` (`table`): environment variables set only for the command that prints the script, in which {shell} stands for the shell as in `run`; they replace a variable of the same name in the environment mise runs it in, apart from PATH, which mise sets.
- `completions.<key>.env.<NAME>` (`string`)
- `completions.<key>.sources` (`string[]`): files the script depends on besides the executable, as paths or glob patterns relative to the config root: mise runs the command again when one is changed, added or removed (entries starting with `!` are excluded; use `\!` to escape a literal `!` prefix).
- `completions.<key>.file` (`string`): script relative to the resolved executable's directory inside the tool installation, or an absolute path in global config for a trusted script independent of tools. {shell} stands for bash, zsh, fish or powershell.
- `completions.<key>.files` (`table`): scripts by shell, each relative to the resolved executable's directory inside the tool installation or, in global config, an absolute path to a trusted script independent of tools.
- `completions.<key>.files.<key>` (`string`)

## Examples

### `completions`

```toml
# Upgrade all readers before sharing file or files entries.
# Remove those entries before rolling back to a run-only client.
# each key names the command to complete
[completions]
kubectl = "kubectl completion {shell}"
scw = { run = "scw autocomplete script shell={shell}", shells = ["bash", "zsh", "fish"] }
hyperfine = { file = "autocomplete/hyperfine.{shell}", shells = ["bash", "fish"] }
# turn off the completions a parent config or a packslip release provides
hk = false
```

### `completions.<key>`

```toml
[completions]
kubectl = "kubectl completion {shell}"
```

### `completions.<key>.file`

```toml
[completions]
hyperfine = { file = "autocomplete/hyperfine.{shell}", shells = ["bash", "fish"] }
```

### `completions.<key>.files`

```toml
[completions.hyperfine.files]
fish = "autocomplete/hyperfine.fish"
zsh = "autocomplete/_hyperfine"
```

### `completions.<key>.files.<key>`

```toml
[completions.hyperfine.files]
powershell = "autocomplete/_hyperfine.ps1"
```
