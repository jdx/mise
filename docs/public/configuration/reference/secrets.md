# `secrets` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`, experimental

Sources for mise secrets: values resolved only when mise starts a task or `mise x` command that was granted them. Project config only.

- `secrets.fnox` (`table`): Use fnox (fnox.toml discovered from this config's directory). https://mise.jdx.dev/environments/secrets/fnox.html.
- `secrets.fnox.profile` (`string`): fnox profile (fnox -P); defaults to FNOX_PROFILE, then "default".

## Examples

### `secrets`

```toml
[secrets.fnox]
profile = "production"
```

### `secrets.fnox`

```toml
[secrets.fnox]
profile = "production"
```
