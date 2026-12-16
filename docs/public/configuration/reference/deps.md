# `deps` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`, experimental

configure deps providers.

- `deps.disable` (`string[]`): Disable specific deps providers.
- `deps.npm` (`table`): Prepare provider configuration.
- `deps.npm.upgrade` (`table`): Optional provider for mise deps upgrade, independent of installation.
- `deps.npm.upgrade.files` (`string[]`): Existing project-relative files to copy in and update on success.
- `deps.npm.upgrade.run` (`string`): Shell command to refresh the dependencies. Runs only during an upgrade.
- `deps.npm.auto` (`boolean`): Auto-run before `mise x` and `mise run`. Default: `false`.
- `deps.npm.run` (`string`): Command to run when stale.
- `deps.npm.sources` (`string[]`): Files/patterns to check for changes.
- `deps.npm.outputs` (`string[]`): Files/directories that should be newer than sources.
- `deps.npm.env` (`table`): Environment variables to set.
- `deps.npm.env.<NAME>` (`string`): value of this environment variable.
- `deps.npm.dir` (`string`): Working directory for the command.
- `deps.npm.description` (`string`): Description shown in output.
- `deps.npm.depends` (`string[]`): Other deps providers that must complete before this one runs.
- `deps.npm.timeout` (`string`): Timeout for the run command (e.g., "30s", "5m", "1h").
- `deps.yarn` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.pnpm` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.bun` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.aube` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.deno` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.go` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.pip` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.poetry` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.uv` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.bundler` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.composer` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.dart` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.flutter` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.git-submodule` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.<key>` (`table`): Prepare provider configuration. Same keys as `deps.npm`.

## Examples

### `deps`

```toml
[settings]
experimental = true

[tools]
node = "24"

[deps.npm]
auto = true

[deps.uv]
auto = true
```

### `deps.disable`

```toml
[deps]
disable = ["npm"]
```

### `deps.npm`

```toml
# Run `npm install` automatically when package-lock.json changes
[deps.npm]
auto = true
```

### `deps.npm.auto`

```toml
[deps.npm]
auto = true
```

### `deps.yarn`

```toml
# Run this provider before `mise exec` and `mise run` when it is stale
[deps.yarn]
auto = true
```

### `deps.pnpm`

```toml
# Run this provider before `mise exec` and `mise run` when it is stale
[deps.pnpm]
auto = true
```

### `deps.bun`

```toml
# Run this provider before `mise exec` and `mise run` when it is stale
[deps.bun]
auto = true
```

### `deps.aube`

```toml
# Run this provider before `mise exec` and `mise run` when it is stale
[deps.aube]
auto = true
```

### `deps.deno`

```toml
# Run this provider before `mise exec` and `mise run` when it is stale
[deps.deno]
auto = true
```

### `deps.go`

```toml
# Run this provider before `mise exec` and `mise run` when it is stale
[deps.go]
auto = true
```

### `deps.pip`

```toml
# Run this provider before `mise exec` and `mise run` when it is stale
[deps.pip]
auto = true
```

### `deps.poetry`

```toml
# Run this provider before `mise exec` and `mise run` when it is stale
[deps.poetry]
auto = true
```

### `deps.uv`

```toml
# Run this provider before `mise exec` and `mise run` when it is stale
[deps.uv]
auto = true
```

### `deps.bundler`

```toml
# Run this provider before `mise exec` and `mise run` when it is stale
[deps.bundler]
auto = true
```

### `deps.composer`

```toml
# Run this provider before `mise exec` and `mise run` when it is stale
[deps.composer]
auto = true
```

### `deps.dart`

```toml
# Run this provider before `mise exec` and `mise run` when it is stale
[deps.dart]
auto = true
```

### `deps.flutter`

```toml
# Run this provider before `mise exec` and `mise run` when it is stale
[deps.flutter]
auto = true
```

### `deps.git-submodule`

```toml
# Run this provider before `mise exec` and `mise run` when it is stale
[deps.git-submodule]
auto = true
```

### `deps.<key>`

```toml
# A provider of your own
[deps.protos]
sources = ["proto/**/*.proto"]
outputs = ["gen/**/*"]
run = "buf generate"
```
