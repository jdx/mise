# `daemon_templates` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`, experimental

Named sets of daemon keys. A daemon inherits one with `extends` and sets only what differs.

- `daemon_templates.<key>` (`table`)

## Examples

### `daemon_templates`

```toml
[daemon_templates.dev-server]
run = "exec npm run dev"
ready_delay = 1

[daemons.web]
extends = "dev-server"
port = 3000
```
