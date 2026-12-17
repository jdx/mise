# `packages` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`, experimental

native packages for this project, keyed by name or `provider:name` with provider-specific version requirements.

- `packages.<key>` (`string`)

## Examples

### `packages`

```toml
[settings]
experimental = true

[packages]
zlib = "*"
"conda:openssl" = ">=3"
```

### `packages.<key>`

```toml
[packages]
"conda:openssl" = ">=3"
```
