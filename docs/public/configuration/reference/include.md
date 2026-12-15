# `include` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `string | string[]`

config files merged into this one, ranking just below it: a local path (relative to this file), `git::<url>//<path>.toml?ref=<ref>` `oci::<registry>/<repo>[:tag|@sha256:<digest>]` (the artifact holds a mise.toml) or zip::<http(s) url> (a zip archive with a mise.toml at its root). Paranoid mode requires a commit sha or digest for remote includes (so it rejects zip::) and rejects local ones; otherwise a branch or tag is refreshed after fetch_remote_versions_cache.

## Examples

### `include`

```toml
include = ["mise.shared.toml", "config/ci.toml"]
```
