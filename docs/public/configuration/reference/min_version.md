# `min_version` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `string | table`

minimum version of mise required to use this config.

- `min_version.hard` (`string`): error if current mise is lower than this version.
- `min_version.soft` (`string`): warn if current mise is lower than this version.

## Examples

### `min_version`

```toml
# Refuse to run on a mise older than 2024.11.0
min_version = "2024.11.0"
```

### `min_version.hard`

```toml
[min_version]
hard = "2024.11.0"   # mise refuses to run with an older version
```

### `min_version.soft`

```toml
[min_version]
soft = "2025.1.0"    # mise warns, then carries on
```
