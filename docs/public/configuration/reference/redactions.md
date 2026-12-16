# `redactions` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `string[]`

env or vars keys to redact from logs.

## Examples

### `redactions`

```toml
# Their values show as [redacted] in task output and in mise's own logs.
# Raw and interactive task output is not redacted.
redactions = ["API_TOKEN", "*_SECRET"]
```
