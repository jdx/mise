# `deps` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`, experimental

configure deps providers.

- `deps.disable` (`string[]`): Disable specific deps providers.
- `deps.upgrade_providers` (`string[]`): Providers `mise deps upgrade` runs when it names none, such as "npm" or "github-actions", instead of the detected ones.
- `deps.npm` (`table`): Prepare provider configuration.
- `deps.npm.auto` (`boolean`): Auto-run before `mise x` and `mise run`. Default: `false`.
- `deps.npm.run` (`string`): Command to run when stale.
- `deps.npm.skip_if` (`string`): Shell command that decides whether the provider is fresh: if it exits 0, `run` is
skipped; any other exit status runs it. Replaces the `sources` and `outputs` checks.
- `deps.npm.sources` (`string[]`): Files/patterns to check for changes.
- `deps.npm.outputs` (`string[]`): Files/directories that should be newer than sources.
- `deps.npm.env` (`table`): Environment variables to set.
- `deps.npm.env.<NAME>` (`string`): value of this environment variable.
- `deps.npm.dir` (`string`): Working directory for the command.
- `deps.npm.description` (`string`): Description shown in output.
- `deps.npm.depends` (`string[]`): Other deps providers that must complete before this one runs.
- `deps.npm.timeout` (`string`): Timeout for the run command (e.g., "30s", "5m", "1h").
- `deps.yarn` (`table`): Prepare provider configuration.
- `deps.yarn.upgrade` (`table`): Optional provider for mise deps upgrade, independent of installation.
- `deps.yarn.upgrade.files` (`string[]`): Existing project-relative text files.
- `deps.yarn.upgrade.run` (`string`): Shell command to run during an upgrade.
- `deps.yarn.upgrade.plan` (`string`): Read a JSON request on stdin and print an array of proposed changes.
- `deps.yarn.upgrade.apply` (`string`): Read the selected changes on stdin and update the files.
- `deps.yarn.upgrade.plugin` (`string`): Installed plugin name. No plugin is installed automatically.
- `deps.yarn.auto` (`boolean`): Auto-run before `mise x` and `mise run`. Default: `false`.
- `deps.yarn.run` (`string`): Command to run when stale.
- `deps.yarn.skip_if` (`string`): Shell command that decides whether the provider is fresh: if it exits 0, `run` is
skipped; any other exit status runs it. Replaces the `sources` and `outputs` checks.
- `deps.yarn.sources` (`string[]`): Files/patterns to check for changes.
- `deps.yarn.outputs` (`string[]`): Files/directories that should be newer than sources.
- `deps.yarn.env` (`table`): Environment variables to set.
- `deps.yarn.env.<NAME>` (`string`): value of this environment variable.
- `deps.yarn.dir` (`string`): Working directory for the command.
- `deps.yarn.description` (`string`): Description shown in output.
- `deps.yarn.depends` (`string[]`): Other deps providers that must complete before this one runs.
- `deps.yarn.timeout` (`string`): Timeout for the run command (e.g., "30s", "5m", "1h").
- `deps.pnpm` (`table`): Prepare provider configuration. Same keys as `deps.yarn`.
- `deps.bun` (`table`): Prepare provider configuration. Same keys as `deps.yarn`.
- `deps.aube` (`table`): Prepare provider configuration. Same keys as `deps.yarn`.
- `deps.deno` (`table`): Prepare provider configuration. Same keys as `deps.yarn`.
- `deps.go` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.pip` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.poetry` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.uv` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.bundler` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.composer` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.dart` (`table`): Prepare provider configuration. Same keys as `deps.yarn`.
- `deps.flutter` (`table`): Prepare provider configuration. Same keys as `deps.yarn`.
- `deps.git-submodule` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.cargo` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.nuget` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.maven` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.gradle` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.github-actions` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.docker` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.kubernetes` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.helm` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.nix` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.terraform` (`table`): Prepare provider configuration. Same keys as `deps.npm`.
- `deps.<key>` (`table`): Prepare provider configuration. Same keys as `deps.yarn`.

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

### `deps.cargo`

```toml
[deps.cargo]
run = "cargo fetch --locked"
sources = ["Cargo.toml", "Cargo.lock"]
```

### `deps.nuget`

```toml
# Optional installation hook, independent of the built-in upgrade command
[deps.nuget]
run = "dotnet restore"
sources = ["**/*.csproj", "Directory.Packages.props", "nuget.config"]
```

### `deps.maven`

```toml
# Optional installation hook, independent of the built-in upgrade command
[deps.maven]
run = "mvn --batch-mode dependency:go-offline"
sources = ["**/pom.xml"]
```

### `deps.gradle`

```toml
# Optional installation hook, independent of the built-in upgrade command
[deps.gradle]
run = "./gradlew dependencies"
sources = ["**/*.gradle", "**/*.gradle.kts", "gradle/libs.versions.toml"]
```

### `deps.github-actions`

```toml
# Optional installation hook, independent of the built-in upgrade command
[deps.github-actions]
run = "arbitre"
sources = [".github/workflows/*.yml"]
```

### `deps.docker`

```toml
# Optional installation hook, independent of the built-in upgrade command
[deps.docker]
run = "docker build -t local-app ."
sources = ["Dockerfile"]
```

### `deps.kubernetes`

```toml
# Optional installation hook, independent of the built-in upgrade command
[deps.kubernetes]
run = "kubectl apply -k k8s"
sources = ["k8s/**/*.yaml", "k8s/**/*.yml"]
```

### `deps.helm`

```toml
# Optional installation hook, independent of the built-in upgrade command
[deps.helm]
run = "helm dependency build chart"
sources = ["chart/Chart.lock"]
outputs = ["chart/charts/*.tgz"]
```

### `deps.nix`

```toml
# Optional installation hook, independent of the built-in upgrade command
[deps.nix]
run = "nix develop --command true"
sources = ["flake.nix", "flake.lock"]
```

### `deps.terraform`

```toml
# Optional installation hook, independent of the built-in upgrade command
[deps.terraform]
run = "terraform init -backend=false"
sources = ["*.tf", ".terraform.lock.hcl"]
```

### `deps.<key>`

```toml
# A provider of your own
[deps.protos]
sources = ["proto/**/*.proto"]
outputs = ["gen/**/*"]
run = "buf generate"
```
