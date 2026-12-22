# `daemon_templates` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`, experimental

Daemon declarations that a daemon takes with `extends`, such as a container shared by several projects. The daemon that extends one belongs to the project that declares the daemon.

- `daemon_templates.<key>` (`table`): Any keys of a daemon declaration, to be completed or overridden by the daemons that extend it. A template cannot extend another one.

## Examples

### `daemon_templates`

```toml
[daemon_templates.redis]
image = "redis:7"
port = { auto = true, base = 6379 }
container_port = 6379

[daemons.redis]
extends = "redis"
```
