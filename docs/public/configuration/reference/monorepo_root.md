# `monorepo_root` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `boolean`

marks this config as a monorepo root for task path syntax.

## Examples

### `monorepo_root`

```toml
monorepo_root = true

[monorepo]
config_roots = ["projects/*"]
```
