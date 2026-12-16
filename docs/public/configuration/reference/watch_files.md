# `watch_files` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table[]`

files to watch for changes and run scripts when modified.

- `watch_files[].run` (`string`): script to run when file changes.
- `watch_files[].shell` (`string`): inline shell command used to run script when file changes.
- `watch_files[].patterns` (`string[]`): patterns to watch for.
- `watch_files[].task` (`string`): mise task to run when file changes.

## Examples

### `watch_files`

```toml
[[watch_files]]
patterns = ["package.json", "package-lock.json"]
run = "npm install"

[[watch_files]]
patterns = ["Cargo.lock"]
task = "build"
```
