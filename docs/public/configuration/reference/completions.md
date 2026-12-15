# `completions` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`, experimental

shell completions for commands that active tools provide, keyed by the command; registered while the tool is active, in shells mise is activated in

- `completions.<key>` (`string | boolean | false | table`)
- `completions.<key>.run` (`string`): command that prints the completion script, starting with one of the tool's own executables; mise runs it without a shell when the command is completed, and {shell} stands for bash, zsh, fish or powershell
- `completions.<key>.shells` (`string[]`): the shells the command prints a script for; every shell mise completes in when omitted

## Examples

### `completions`

```toml
# each key is a command, and the value prints its completion script
[completions]
kubectl = "kubectl completion {shell}"
scw = { run = "scw autocomplete script shell={shell}", shells = ["bash", "zsh", "fish"] }
# turn off the completions a parent config or a packslip release provides
hk = false
```

### `completions.<key>`

```toml
[completions]
kubectl = "kubectl completion {shell}"
```
