# `tool_config` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`

policy for tools declared by this config root.

- `tool_config.locked` (`boolean`): require tools declared by this config root to resolve and install from their lockfiles. Default: `false`.

## Examples

### `tool_config`

```toml
[tool_config]
locked = true
```

### `tool_config.locked`

```toml
# Only install the versions pinned in mise.lock
[tool_config]
locked = true
```
