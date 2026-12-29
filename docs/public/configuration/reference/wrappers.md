# `wrappers` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`

commands that intercept a binary name before delegating to the active toolset.

- `wrappers.<command>` (`string | table`): command to run.
- `wrappers.<command>.command` (`string`): command to run.
- `wrappers.<command>.args` (`string[]`): arguments inserted before the intercepted command's arguments.
- `wrappers.<command>.env` (`table`): environment variables set for the wrapper.
- `wrappers.<command>.env.<NAME>` (`string`): value of this environment variable.
- `wrappers.<command>.daemons` (`boolean | string | string[] | table`, experimental): project daemons that must be running and ready before the wrapper runs its command.
- `wrappers.<command>.daemons.<name>` (`boolean | string`): whether a call of the wrapper requires this daemon.

## Examples

### `wrappers`

```toml
# `cargo` in this project runs through the wrapper, with these extras
[wrappers.cargo]
command = "cargo"
args = ["--locked"]
env = { CARGO_TERM_COLOR = "always" }
```

### `wrappers.<command>`

```toml
[wrappers.cargo]
command = "cargo"
args = ["--locked"]
env = { CARGO_TERM_COLOR = "always" }
```

### `wrappers.<command>.daemons`

```toml
# `mycli chat` starts ollama first; other calls do not
[wrappers.mycli]
command = "mycli"
daemons = { ollama = "{{ argv[0] == 'chat' }}" }
```
