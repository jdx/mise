---
description: Run your project's package installers, such as npm install or uv sync, when their lockfiles change or their outputs go missing.
socialDescription: Install project packages when lockfiles change or outputs go missing.
---

# Project dependencies <Badge type="warning" text="experimental" />

`mise deps` installs a project's packages, such as `node_modules` or a Python
virtual environment, by running the package manager's install command when the
files it tracks change or its outputs go missing. Use `[tools]` to install the
package manager itself and `[deps]` to install the project's packages.

::: warning Experimental
`mise deps` is experimental. Enable it with `experimental = true` under
`[settings]`, as in the examples below, or with `MISE_EXPERIMENTAL=1`.
:::

If you're unsure which install step failed, [follow a missing Node package](/learn/first-failure.html)
from the first error to a passing test.

## Quick start

For an npm project with `package.json` and `package-lock.json`, add:

```toml [mise.toml]
[settings]
experimental = true

[tools]
node = "24"

[deps.npm]
auto = true
```

Install Node.js, check that mise sees the provider, install the packages, and
ask why the provider is now fresh:

```sh
mise install
mise deps install --list
mise deps install npm
mise deps install npm --explain
```

With `auto = true`, `mise exec` and `mise run` also run the provider first
whenever it is stale. A provider stays inactive until its input files exist, so
if the project has no lockfile yet, create one with the package manager first,
for example `mise exec --no-deps -- npm install`.

## Enable and disable providers {#configuration}

Configure only the providers your project uses; mise does not detect them on its
own. An empty table enables a built-in provider without making it automatic:

```toml
[deps.uv]
```

To turn off a provider, for example one inherited from another config file:

```toml
[deps]
disable = ["npm"]
```

This stops the provider from running; it does not remove installed packages.
Run `mise deps install --list` to see the effective providers and whether each
is active.

## Built-in providers

Each built-in provider supplies default sources, outputs, and an install
command:

| Provider        | Sources                                                                                                           | Tracked output                   | Default command                                                  |
| --------------- | ----------------------------------------------------------------------------------------------------------------- | -------------------------------- | ---------------------------------------------------------------- |
| `npm`           | `package.json`, `package-lock.json`                                                                               | `node_modules/`                  | `npm install`                                                    |
| `yarn`          | `package.json`, `yarn.lock`                                                                                       | `node_modules/`                  | `yarn install`                                                   |
| `pnpm`          | `package.json`, `pnpm-lock.yaml`, `pnpm-workspace.yaml`, workspace members' `package.json`                        | `node_modules/`                  | `pnpm install`                                                   |
| `bun`           | `package.json`, `bun.lock` or `bun.lockb`                                                                         | `node_modules/`                  | `bun install`                                                    |
| `deno`          | `deno.json`, `deno.jsonc`, `package.json`, `deno.lock`                                                            | Optional `node_modules/`         | `deno install`                                                   |
| `aube`          | `package.json`, `aube-lock.yaml`, `aube-workspace.yaml`, `pnpm-workspace.yaml`, workspace members' `package.json` | `node_modules/`                  | `aube install`                                                   |
| `go`            | `go.mod`, `go.sum`                                                                                                | Optional `vendor/`               | `go mod vendor` if `vendor/` exists, otherwise `go mod download` |
| `pip`           | `requirements.txt`                                                                                                | Optional `.venv/`                | `pip install -r requirements.txt`                                |
| `poetry`        | `pyproject.toml`, `poetry.lock`                                                                                   | Optional `.venv/`                | `poetry install`                                                 |
| `uv`            | `pyproject.toml`, `uv.lock`, workspace members' `pyproject.toml`                                                  | Optional `.venv/`                | `uv sync`                                                        |
| `bundler`       | `Gemfile`, `Gemfile.lock`                                                                                         | Optional `vendor/bundle/`        | `bundle install`                                                 |
| `composer`      | `composer.json`, `composer.lock`                                                                                  | `vendor/`                        | `composer install`                                               |
| `dart`          | `pubspec.yaml`, `pubspec.lock`                                                                                    | `.dart_tool/package_config.json` | `dart pub get`                                                   |
| `flutter`       | `pubspec.yaml`, `pubspec.lock`                                                                                    | `.dart_tool/package_config.json` | `flutter pub get`                                                |
| `git-submodule` | `.gitmodules`                                                                                                     | Declared submodule directories   | `git submodule update --init --recursive`                        |

A provider is active only when its required project input exists. Most need
their lockfile; the exceptions are `go` (`go.mod`), `pip` (`requirements.txt`),
`dart` and `flutter` (`pubspec.yaml`), and `git-submodule` (a non-empty
`.gitmodules`). Members of a pub workspace track the workspace's package
configuration file.

mise checks an optional output for deletion only after it has seen that output
following a successful run. This supports package managers that install outside
the project by default. The `pip` provider does not create or select a virtual
environment: set up [Python virtualenv activation](/lang/python.html#automatic-virtualenv-activation)
first if pip should install into `.venv`.

The `bundler` provider also tracks which `ruby` its environment resolves.
Gems, and vendored gems under `vendor/bundle/ruby/<ABI>/` in particular, belong
to one Ruby, so `bundler` is stale when the project switches Ruby, whether
through `mise.toml`, `.tool-versions`, `.ruby-version`, or
`MISE_RUBY_VERSION`, even if `Gemfile.lock` is unchanged.

The default commands are ordinary installs, not necessarily frozen-lockfile
installs. To require npm's clean install from the lockfile, override `run`:

```toml
[deps.npm]
run = "npm ci"
```

The freshness check still decides whether the command runs. Pass `--force` to
run it even when nothing it tracks has changed.

## Custom providers

Define a provider for any project-specific step that turns input files into
outputs. These examples assume `@graphql-codegen/cli` and `prisma` are already
project dependencies and that their scripts and configuration exist:

```toml
[deps.codegen]
sources = ["schema/*.graphql", "codegen.yml"]
outputs = ["src/generated/"]
run = "npm run codegen"
description = "Generate GraphQL types"

[deps.prisma]
sources = ["prisma/schema.prisma"]
outputs = ["node_modules/.prisma/"]
run = "npx prisma generate"
```

### Provider options

These options apply to custom and built-in providers:

| Option        | Type     | Description                                                                |
| ------------- | -------- | -------------------------------------------------------------------------- |
| `auto`        | bool     | Run before `mise exec` and `mise run` when stale (default: `false`).       |
| `sources`     | string[] | Files or glob patterns whose contents decide freshness.                    |
| `outputs`     | string[] | Files or directories that must exist for the provider to be fresh.         |
| `run`         | string   | Command to run when the provider is stale.                                 |
| `skip_if`     | string   | [Check command](#skip-if) that alone decides whether `run` is needed.      |
| `env`         | table    | Environment variables for the command.                                     |
| `dir`         | string   | Base directory for sources, outputs, and the command.                      |
| `description` | string   | Description shown in output.                                               |
| `depends`     | string[] | Providers that must finish successfully first.                             |
| `timeout`     | string   | Time limit for the command, such as `"30s"` or `"5m"` (default: no limit). |

On a built-in provider, setting `sources` or `outputs` replaces that provider's
defaults instead of adding to them. An empty array, such as `outputs = []`,
turns off that kind of path tracking, including any optional outputs the
built-in provider supplies.

Relative paths and glob patterns resolve from the provider's config root after
applying `dir`; absolute paths are used as written. For example, a pnpm
workspace that keeps installed packages under an application directory can
override the root-level defaults:

```toml
[deps.pnpm]
sources = ["pnpm-lock.yaml", "packages/app/package.json"]
outputs = ["packages/app/node_modules"]
```

### Templates and environment variables

String values in provider configuration accept [Tera templates](/templates.html)
such as <span v-pre>`{{ config_root }}`</span>,
<span v-pre>`{{ env.NAME }}`</span>, and <span v-pre>`{{ vars.name }}`</span>.
Shell-style variables such as `$NAME` and `${NAME:-default}` are expanded after
the templates, following the same
[`env_shell_expand`](/configuration/settings.html#env_shell_expand) setting as
`[env]` values.

```toml
[vars]
package = "api"

[deps.codegen]
sources = ["schemas/$SCHEMA_NAME.graphql"]
outputs = ["generated/${SCHEMA_NAME:-default}/"]
env = { OUTPUT_PACKAGE = "{{ vars.package }}" }
run = 'npm run codegen -- "$OUTPUT_PACKAGE"'
```

`$SCHEMA_NAME` comes from your environment, and `${SCHEMA_NAME:-default}` falls
back to `default` when it is unset. An undefined variable without a default is
left as written, with a warning; use `${NAME:-}` to default it to an empty
string.

In `run`, Tera expressions are rendered when the configuration loads, but `$VAR`
expressions are left for the provider's shell to expand when the command runs,
so `run` can use values from the provider's `env` table. Quote shell expansions
that should stay one argument. Provider IDs and environment variable names are
not templated. An invalid Tera template is reported as a configuration error
before any provider command starts.

## Order and parallelism

Providers without `depends` run in parallel, up to the
[`jobs`](/configuration/settings.html#jobs) setting. A provider with `depends`
waits until those providers succeed. If one fails, the providers that depend on
it are skipped. A dependency cycle is reported with a warning, and the providers
in it are skipped.

```toml
[deps.uv]
auto = true

[deps.ansible-galaxy]
auto = true
depends = ["uv"]
run = "ansible-galaxy install -r requirements.yml && touch .galaxy-installed"
sources = ["requirements.yml"]
outputs = [".galaxy-installed"]
```

This assumes the uv project declares `ansible-core` and that its virtual
environment is on `PATH`, for example through `_.python.venv`. The
`ansible-galaxy` provider starts after `uv` finishes. `depends` only orders
configured providers; it does not enable a provider or install a package
manager.

## Run providers automatically {#auto-install}

A provider with `auto = true` runs, when it is stale, before:

- [`mise run`](/cli/run.html) runs a task
- [`mise exec`](/cli/exec.html) runs a command

These automatic runs use the same sources and outputs as `mise deps`. They
handle tracked changes before your command starts; they do not upgrade packages
to newer upstream versions. To skip them for one invocation:

```sh
mise run --no-deps build
mise exec --no-deps -- npm test
```

To skip them for every invocation, set
[`deps.auto`](/configuration/settings.html#deps.auto) to `false`, or
`MISE_DEPS_AUTO=false` in an environment where you cannot change the command,
such as a CI job that calls `mise run` for you:

```sh
MISE_DEPS_AUTO=false mise run build
```

`mise deps` still runs providers when the setting is off.

### Staleness warnings

In an [activated shell](/shell-setup.html), mise warns when an `auto = true`
provider is stale, naming each provider and the reason:

```text
mise WARN  deps: npm (package-lock.json changed); run `mise deps`
```

mise checks when you enter the directory, and again at the next prompt after
one of those providers' `sources` changes, for example after a `git pull`.

To be reminded while a provider stays stale, set
[`status.deps_stale_reminder`](/configuration/settings.html#status.deps_stale_reminder)
to an interval. The warning then repeats at the first prompt after that much
time, until you run `mise deps`:

```toml
[settings]
status.deps_stale_reminder = "1h"
```

This warning never runs a [`skip_if`](#skip-if) command, so it leaves out
providers that have one.

To turn the warning off, set
[`status.show_deps_stale`](/configuration/settings.html#status.show_deps_stale)
to `false`:

```toml
[settings]
status.show_deps_stale = false
```

## How freshness is checked {#freshness-checking}

A provider is fresh when its required outputs exist and nothing it tracks has
changed since its last successful run: the contents of its `sources`, and its
effective command (the `run` string, shell, `env`, and `dir`). Otherwise it is
stale and mise runs it.

- A provider with sources is stale on its first run.
- An optional output must keep existing once mise has seen it.
- A virtual environment that mise creates, for example with
  `python.uv_venv_auto`, keeps each provider that tracks it stale until that
  provider runs.
- A custom provider with outputs but no sources is fresh while its outputs
  exist; editing its command alone does not rerun it.
- A provider with neither sources nor outputs runs every time.

mise does not check installed packages one by one, look for newer upstream
releases, or notice when an untracked external package cache is removed. List
the input files a command's result depends on in `sources`. It keeps this state
in `$MISE_STATE_DIR/deps/`, not in the project, and stores hashes, not the
command or environment values.

To see the decision, or what would run, use:

```sh
mise deps install npm --explain
mise deps install --dry-run
```

`--explain` exits 0 only when the provider is fresh. It exits non-zero when the
provider is stale or inactive (for example, its lockfile is missing), so it can
serve as a CI check. To run a provider whose files changed outside the tracked
state, pass `--force`.

### Ask a command with `skip_if` {#skip-if}

Set `skip_if` when the package manager can tell better than files whether
anything is missing, such as for packages installed outside the project:

```toml
[deps.bundler]
auto = true
skip_if = "bundle check --dry-run"
```

If the command exits 0, the provider is fresh; any other exit status makes it
stale, and mise runs it. The exit status alone decides: `sources`, `outputs`,
changes to the command or its runtime, and whether the provider has run before
are not considered. So a new worktree with everything installed skips the
install, and deleted packages are installed again.

The command runs with the same shell, directory, environment, and `timeout` as
`run`. Its output is discarded and it gets no stdin. A command that cannot
start or times out is an error, and so is a shell that is itself killed by a
signal. A signal that ends a process inside the command reaches mise as the
shell's exit status. `--force` runs the
provider without checking.

With `auto = true` the check runs before every `mise run` and `mise exec`, so
keep it fast. `--explain` and `--dry-run` run it too, so it should only look and
not change anything.

In a real run, a provider with `depends` runs its check after the providers it
depends on, so the check can rely on what they install. Previews run none of them:
`--dry-run` leaves the check until then if any of them would run, and `--explain`
checks against the files as they are now. Previews install no tools either, and
mise warns if some are missing, since the check may answer differently once they
are installed.

An interrupted check (Ctrl-C, or an exit status of 130) stops with an error
instead of running `run`.

## Monorepos

By default, `mise deps` runs only the providers defined in the current project's
config files, plus any in your global config. To run the providers of every
explicitly configured monorepo root, pass `--monorepo`:

```toml
monorepo_root = true

[monorepo]
config_roots = ["apps/*", "packages/*"]
```

```sh
mise deps --monorepo
```

This requires explicit
[`[monorepo].config_roots`](/tasks/monorepo.html#explicit-config-roots); mise
does not search arbitrary subdirectories for providers. Providers in the
monorepo root's config are included too, because that config is part of every
selected config root's hierarchy, as with `mise install --monorepo`.

Monorepo provider IDs include their config root, so the same provider can
appear in several projects. For example, two uv providers are named
`//apps/api:uv` and `//apps/worker:uv`. Use the qualified name with `--only`,
`--skip`, or the provider argument:

```sh
mise deps --monorepo --only //apps/api:uv
mise deps install //apps/worker:uv --monorepo
```

A `depends` entry without a `//` prefix resolves within the same config root, so
a provider in `apps/api` with `depends = ["uv"]` depends on `//apps/api:uv`.

When `mise run` runs a task from another config root, such as
`mise run //apps/api:build`, the `auto = true` providers of that config root run
first, along with those of the project you run it from (the monorepo root when
you run it there) and your global config.

For a single nested project, the `dir` option is simpler:

```toml
[deps.uv]
dir = "apps/api"
```

## Add and remove packages {#adding-and-removing-packages}

`mise deps add` and `mise deps remove` run a package manager's add and remove
commands, which update the project's manifest, such as `package.json`, and its
lockfile. Name each package as `ecosystem:package`:

```sh
mise deps add npm:react
mise deps add npm:@types/react@19
mise deps add -D npm:vitest        # dev dependency
mise deps remove npm:lodash
```

These commands support `npm`, `yarn`, `pnpm`, `bun`, `deno`, `aube`, `dart`, and
`flutter`. They install missing tools from `[tools]` first, and they do not need
a `[deps]` entry, but they use the provider's `dir` when one is configured. For
the other providers, run the package manager directly, for example
`mise exec -- uv add httpx`.

## Upgrade project dependencies {#upgrade}

Run `mise deps upgrade` in the directory that owns the lockfiles. It finds
each pair below, even without a `[deps]` entry, and runs the package manager
in the mise environment. Install Bundler, Cargo, Go, Poetry and uv first if you use them. Each manager uses its own update and release age policy. Go can also update the manifest.
To have these updates arrive as pull requests on a schedule, see
[update pull requests](/dev-tools/upgrade-prs.html).

| Provider  | Manifest         | Lockfile                                 | Update                 |
| --------- | ---------------- | ---------------------------------------- | ---------------------- |
| `bundler` | `Gemfile`        | `Gemfile.lock`                           | `bundle lock --update` |
| `cargo`   | `Cargo.toml`     | `Cargo.lock`                             | `cargo update`         |
| `npm`     | `package.json`   | First matching JavaScript lockfile below | Embedded aube          |
| `poetry`  | `pyproject.toml` | `poetry.lock`                            | `poetry update --lock` |
| `uv`      | `pyproject.toml` | `uv.lock`                                | `uv lock --upgrade`    |

The `npm` provider uses the copy of aube bundled with mise. It updates the
first existing lockfile in this order and leaves any others alone.

1. `aube-lock.yaml`
2. `pnpm-lock.yaml`
3. `bun.lock` (text format only)
4. `yarn.lock` (Classic or Berry)
5. `npm-shrinkwrap.json`
6. `package-lock.json`

A shared workspace lockfile includes dependencies of the root and its members.
With `shared-workspace-lockfile=false`, run the command in each project that
owns a lockfile. The update disables lifecycle scripts and pnpmfile hooks and leaves
`package.json` and `node_modules` alone. Aube writes npm lockfile version 3
and pnpm lockfile version 9, so older files can change format. Check that
your clients support the new format before committing it. For example, npm 6
cannot install from an npm v3 lockfile.

```sh
mise deps upgrade --dry-run  # preview matching updates
mise deps upgrade npm        # update only the JavaScript lockfile
mise deps upgrade uv         # update only uv.lock
mise deps upgrade            # update all detected lockfiles
```

### Choose the default providers {#upgrade-providers}

Some providers, such as `github-actions`, `docker` and `terraform`, run only when
you name them. To have a plain `mise deps upgrade` run them, list every provider
it should use in the project's `mise.toml`:

```toml
[deps]
upgrade_providers = ["npm", "uv", "github-actions", "docker"]
```

```sh
mise deps upgrade --dry-run         # preview all four
mise deps upgrade --bump            # also raise requirements and take new majors
mise deps upgrade --pr              # one pull request with all of them
mise deps upgrade docker            # only docker, whatever the list has
```

The list replaces detection: a provider that is not in it does not run, and
neither does a `[deps.<name>.upgrade]` one. `mise upgrade --deps` uses the
list too, without `--bump`. It upgrades the project's tools before it plans these
updates, so the tool upgrades stay if planning fails, with any change `--bump`
made to `mise.toml`. With `--dry-run` or `--pr`, install the tools a provider needs
first. When several config files of the project have a list, the one with the
[highest precedence](/configuration.html) is used whole. A list in the global
config has no effect.

Each provider works as it does when you name it, so one with no files to update in
the project can stop the run. mise plans them all before it changes a file. A package manager or custom `run`
command has no plan: if it fails, updates that ran before it stay. With `--bump`, a
provider that has nothing to bump, such as `nix`, `pip` or a custom `run` command,
updates as usual. `--minimum-release-age` stops the run if a listed provider cannot
enforce it, as `nix` and custom `run` commands cannot. `--package`, `--exclude-package`,
`--exclude-path`, `--allowed-version`, `--age-exclude` and `--json` need a provider on the
command line.

mise releases without this setting cannot read a config file that has it. Set
[`min_version`](/configuration.html#minimum-mise-version) if others use the project. To give providers
pull requests of their own, use [update groups](/dev-tools/update-groups.html).

### Every provider at once {#upgrade-all}

Without a name or a [list](#upgrade-providers), `mise deps upgrade` updates the
lockfiles in the table and runs your custom providers. Others, such as `docker`,
`github-actions` and `terraform`, run only when named. Use `--all` to run each one
that the project has something for, whatever `upgrade_providers` lists:

```sh
mise deps upgrade --all --bump --dry-run  # preview
mise deps upgrade --all --bump
mise deps upgrade --all --minimum-release-age 7d --pr
```

- `--bump` applies to the providers that take it. The others, such as `nix` and a
  custom `run` command, update as they do without it.
- `--exclude-path` applies to the providers that take it, too.
- With a minimum release age, from the flag or your settings, a provider that
  cannot enforce one is skipped with a warning.
- `kubernetes` and `pip` still have to be named, because a project can hold
  manifests and requirements files that it copied from another or keeps as
  examples. mise tells you when it finds files for them.
- mise plans every update before it writes any. If one cannot be planned, it names
  the provider and changes nothing. A package manager or custom command that fails
  later, while it updates its files, still leaves the earlier changes in place.
- With `--pr`, everything goes in one pull request, on the `mise/all-deps` branch.

`--package`, `--exclude-package`, `--allowed-version`, `--age-exclude` and `--json`
need a provider, so they do not work with `--all`.

### Go modules

Run `mise deps upgrade go` at the module root to update dependencies of
packages and tests. Go can change **both** `go.mod` and `go.sum`, including
the Go version and toolchain directives. Both files must already exist.
Mise runs with `GOWORK=off` and clears `GOFLAGS` to keep updates in one module.
If `go mod tidy` had nothing to change before the update, mise runs it again
afterwards, so a CI check for tidy files keeps passing.
For upgrades in pull requests, local `replace` directives must use relative paths
to modules whose `go.mod` files are committed in the same repository.

Select individual modules with `mise deps upgrade go --package github.com/google/uuid`.
This uses `go get github.com/google/uuid@upgrade` and allows Go to adjust
other modules as required. Repeat `--package` for multiple modules.

With a [minimum release age](#limit-release-age), `go get` does not choose the
versions, because it takes the newest release of any age. mise asks Go which
releases a module has and when they were made, and requires the newest one that
is old enough:

```sh
mise deps upgrade go --minimum-release-age 7d
```

```text
mise not old enough to take yet: golang.org/x/net v0.48.0 (2026-12-24T17:02:11Z)
```

- Go raises other modules to the versions a release requires. mise checks
  every version that is new in `go.mod`, but not those the project already had.
  When one is too young, the release that needs
  it goes to an older one, or stays as it is.
- A release can also ask for a newer Go, which `go` would download and run. mise
  keeps `go` at the release your project uses until it has checked that the newer
  one is old enough too. With `GOTOOLCHAIN=path`, which downloads nothing, `go` can
  run a newer release you have installed, and mise only checks the one that `go.mod`
  asks for in the end.
- A release without a date counts as too young. So does one whose date Go
  cannot look up. This includes the Go release that `go.mod` starts to ask for, so
  a proxy without `golang.org/toolchain` holds such updates back.
  `--age-exclude go` exempts Go.
- The dates are those `go list -m -json` shows. For most modules that is the date
  of the tagged commit, which its author sets, and not the date the release was
  published.
- `go` makes every request, so `GOPROXY`, `GOPRIVATE`, `GONOPROXY` and `GONOSUMDB`
  apply as usual, and downloads are checked against `go.sum` and the checksum
  database.
- mise does not pick a new version for a module with a `replace`. Another update
  can still raise the version that `go.mod` requires of it.
- mise warns about a module whose versions it cannot read, such as a private one
  without access, and updates the rest. `go get` leaves such a module as it is
  without a message. When `--package` names the module, mise fails instead.

`--age-exclude example.com/module` exempts a module.

#### New major versions {#go-major-versions}

A new major version of a Go module is another module, whose path ends in the
version: `example.com/x/v2`, or `gopkg.in/x.v3`. An ordinary update never goes to
one. `--bump` does, and changes `go.mod`, `go.sum` and the project's imports
together:

```sh
mise deps upgrade go --bump --dry-run
mise deps upgrade go --bump --package github.com/google/go-github/v60
```

```text
go.mod: github.com/google/go-github/v60 v60.0.0 -> github.com/google/go-github/v80 v80.0.0
```

- `--bump` takes only new major versions, the newest one that is old
  enough and needs nothing that is too young. Updates within a major version stay with `mise deps upgrade go`.
- mise looks for three major versions after the last one it found, so a project
  can skip one or two. A longer gap ends the search. When Go finds no such major
  version, mise does not ask again for as long as
  [`fetch_remote_versions_cache`](/configuration/settings.html#fetch_remote_versions_cache)
  says, 1 hour by default. `mise cache clear` has it ask again.
- Each of them counts as breaking. mise changes the paths, not the code that uses
  the module, so build and test the result. In pull requests,
  the [`verify`](/dev-tools/update-groups.html#group-keys) key of a group can do that.
- mise changes import declarations and `tool` lines, for the packages Go says are
  from that module. That includes tests and files for other platforms or build
  tags. Strings, comments and `//go:generate` lines stay as they are, and so do
  `vendor/`, `testdata/`, files and directories whose name starts with `.` or `_`,
  and other modules in the repository or its `go.work`. Run `go mod vendor`
  yourself if you commit `vendor/`.
- Files that `gofmt` had nothing to change in are formatted again.
- A release without a `go.mod` keeps its path and is marked `+incompatible`.
  `--bump` goes to a new major version of that kind as well. So does an ordinary
  update, as `go get -u` does. Only in an update group with `bump = true` does
  such a move always count as breaking, so that `breaking = "separate"` gives it a
  pull request of its own.
- Moving from v0 to v1 keeps the path, and is an ordinary update as it is to Go.

A module stays where it is, with a warning that says why, when a person has to
decide or change something else: a generated file imports it, a Go file that names
it cannot be read, an importing file is a link, `go.mod` replaces it, the project
already imports two of its major versions, or the new one no longer has a package
the project imports.

### Ruby gems

Run `mise deps upgrade bundler` to refresh `Gemfile.lock` without installing
gems or editing `Gemfile`. To update specific gems and their dependencies,
use `mise deps upgrade bundler --package rake --package rack`.

An explicit release cutoff requires Bundler with `bundle lock --cooldown`.
Mise rounds the wait up to whole days. Bundler decides which sources the
cooldown covers. The Gemfile and gemspecs are executable Ruby, so only run
upgrades in projects you trust.

For pull requests, commit the gemspecs for local path gems and their entries
in `Gemfile.lock` first. Use relative paths and the default gemspec glob.
Commit included Gemfiles and use literal relative paths with `eval_gemfile`.
Avoid symlinks in those paths. Unset `BUNDLE_APP_CONFIG` so Bundler uses the
project configuration.

### Python packages with uv {#uv}

`mise deps upgrade uv` refreshes `uv.lock` within the requirements in
`pyproject.toml`. To update only some packages, or all but some, name them:

```sh
mise deps upgrade uv --package django
mise deps upgrade uv --exclude-package 'pytest*'
mise deps upgrade uv --bump --dry-run     # raise requirements too
```

uv may run a package's build code to learn its dependencies when the package has
no wheel. Set `no-build = true` under `[tool.uv]` to prevent that.

### Python packages with Poetry {#poetry}

`mise deps upgrade poetry` refreshes `poetry.lock` within the requirements in
`pyproject.toml`, and installs nothing. To update only some packages, or all but
some, name them:

```sh
mise deps upgrade poetry --package django
mise deps upgrade poetry --exclude-package 'pytest*'
mise deps upgrade poetry --bump --dry-run     # raise requirements too
```

Poetry may run a package's build code to learn its dependencies when the package
has no wheel, and it installs and loads the plugins that
`tool.poetry.requires-plugins` names.

### Pinned Python requirements {#requirements}

`mise deps upgrade pip` moves the `==` pins in requirements files to newer
releases, including new major versions:

```sh
mise deps upgrade pip --dry-run
mise deps upgrade pip --package django
mise deps upgrade pip --exclude-package 'pytest*' --exclude-path docs
```

It reads the files whose name has `requirements` or `constraints` in it and ends in
`.txt` or `.pip`. A `-`, `_` or `.` has to separate that word from others, as in
`dev-requirements.txt` or `requirements-3.txt`. It also reads every `.txt` file in a directory called `requirements`, and the files
they include with `-r` and `-c`. Files that Git ignores are left out.

- **Files you write yourself:** pip looks for releases that fit together, with a
  copy in which each pin is a lower bound, and mise changes only the versions.
  Extras, markers, comments and line endings stay. A range such as `>=2,<3` stays
  too, and limits what the pins can move to. Nothing is installed.
- **Files that `pip-compile` or `uv pip compile` wrote:** mise runs the command
  that the file names again, from the directory where its inputs are, with an
  option to upgrade. Hashes are written anew. With
  `--package`, `pip-compile` keeps every other version, so also name a package
  that has to move along; uv moves it by itself. A command with an option that can
  run something else, such as `--pip-args`, is not run, and the file is left as
  it is.
- **Files with hashes that nobody generated,** and files that another program
  generated: mise leaves them as they are and says so.

pip, `pip-compile` or uv does every lookup, with its own configuration and the
options in the files, so private indexes and their credentials work as usual.
mise never asks an index itself. pip picks versions for the Python and the platform it runs on,
so a pin whose marker does not match them stays. In files that you write yourself, a package
that is pinned more than once, for different environments, stays in all of them. uv updates
such pins in a file that it wrote. mise leaves a file alone that `pip-compile`
wrote with another version of Python.

Editable installs, paths, Git repositories and URLs stay as they are, and what
they require limits the update only when another package needs them. pip may then
run their build code to read that, also for a preview. mise leaves a file, and those it
includes, alone when it cannot tell what such a package is called, because pip could
then take one of that name from an index. For a file that
`pip-compile` or uv wrote, they do so whenever its input names such a package, or
is a `pyproject.toml` with dynamic dependencies. All of them may also run the build
code of a package from an index that has no wheel. A line `--only-binary :all:` in the
file prevents that. For a file that a tool wrote, the option has to be in the input
or in the command that the file names.

A constraints file that you write yourself is left alone when no requirements file
includes it, because pip finds versions only for something to install. When one
generated file is made from another, such as `dev.in` with `-c requirements.txt`, mise
updates them in that order, and moves the versions they share in both.
In a group with `breaking = "separate"`, the ordinary pull request leaves a generated
file as it is when its update would also take a breaking release of a package that the
group does not list. When a listed package has a breaking update in the file too, the
separate pull request has both.

mise's built-in [update pull requests](/dev-tools/upgrade-prs.html) leave these
files alone, because they wait for releases to age and many systems have an older
pip. Add a group to update them:

```toml
[upgrade_prs.groups.python]
pip = ["*"]
breaking = "separate"
```

`--minimum-release-age` needs an index that says when a release was uploaded. For
files that you write yourself or that `pip-compile` wrote, it also needs pip 26.0
or newer.

### PHP packages {#composer}

`mise deps upgrade composer` updates `composer.lock` with the project's own
Composer, and with `--bump` also the requirements in `composer.json`. It needs
Composer 2.7 or newer, PHP, and both files in the current directory.

```sh
mise deps upgrade composer --dry-run
mise deps upgrade composer --package monolog/monolog
mise deps upgrade composer --bump --minimum-release-age 7d --pr
```

mise runs `composer update --no-install --no-scripts --no-plugins` on copies of
the files. Nothing is installed, no code of the project or its packages runs,
and a failed update changes nothing. Composer asks the repositories and uses
the logins that it would without mise, including `auth.json` in the project. In
a pull request run, it does not see the token variables of GitHub or of the service
the project is on.

- `--bump` raises exact versions and requirements with `^`, `~` or `*`, and keeps
  their form: `^1.2` becomes `^2.3`, `~1.2.0` becomes `~2.3.4`, and `1.2.*`
  becomes `2.3.*`. Others, such as `>=1.2` and `^1.0 || ^2.0`, stay as they are.
  Composer's own `bump-after-update` setting has no effect here. If other packages do not
  allow a new version, mise warns and keeps that requirement.
- `--package` and `--exclude-package` take names, and the latter also globs such
  as `symfony/*`. A package you name can only take others along with `--bump`,
  when its new version needs them.
- Because plugins do not run, the versions a plugin would choose are not used.
  mise applies one such rule itself: with `symfony/flex`, the packages of Symfony
  stay within `extra.symfony.require`.
- The PHP that runs Composer has to have the extensions the packages need, or
  `COMPOSER_IGNORE_PLATFORM_REQ` has to name them, such as `ext-*`.

A release cutoff needs Composer 2.11 or newer. mise sets its
[cooldown](https://getcomposer.org/doc/06-config.md) to the same age, so it
covers packages that other packages require too, and `--age-exclude` adds to the
packages it ignores. Composer lets branches and releases without a date
through, so mise checks each package that moved and leaves those as they are,
unless `--age-exclude` names them. A branch has only the date of its newest
commit, which does not say when it got there. On
Packagist the date is when it got the release. A repository without such dates
stops the update, unless `composer.json` sets `"require-published-time": false`
for it.

Composer 2.9 and newer refuse versions with a known advisory. If that leaves a
package none it can have, mise warns, keeps that package and updates the others.

A new major version of a package `composer.json` requires, or a new minor
version before 1.0, counts as breaking. So does any new version of one below 0.1.

### .NET packages {#nuget}

`mise deps upgrade nuget` updates the versions of NuGet packages in the project
and its subdirectories. Without `--bump` a package stays within its major
version, and before 1.0 within its minor version.

```sh
mise deps upgrade nuget --dry-run
mise deps upgrade nuget --package Serilog
mise deps upgrade nuget --bump --minimum-release-age 7d --pr
```

It reads:

- `PackageReference`, `PackageVersion`, `GlobalPackageReference` and
  `PackageDownload` in project files, `*.props` such as
  `Directory.Packages.props`, and `*.targets`
- SDKs with a version, in those files and in `msbuild-sdks` of `global.json`. The
  version of .NET itself is one of your [tools](/dev-tools/)
- .NET tools in `dotnet-tools.json`

mise edits only the version, and it does not evaluate MSBuild. It follows a
property such as `$(SerilogVersion)` when the repository defines it once. Packages
that share one version are one update, named after the first of them or the one you
asked for, and move to the newest version they all have. `[1.2.3]` is an exact
version too. Ranges, floating versions such as `1.*`, and versions made of several
properties stay as they are.

#### Package sources {#nuget-sources}

mise takes the sources from `nuget.config` files, like NuGet does, with
`packageSourceMapping` and logins (`ClearTextPassword`, `%VARIABLE%` or
`NuGetPackageSourceCredentials_<name>`). It asks nuget.org about a package only
when every other source for it said that it has none. If one of those cannot be
asked, mise warns and keeps the version, so another package with the same name on
nuget.org is never offered.

- Only the server of a source gets its login, over HTTPS unless it is on this
  computer.
- Sources need version 3 of the NuGet protocol. Encrypted passwords and packages
  in a local folder are not supported, and those packages stay as they are.
- mise updates no NuGet packages in a project that sets `RestoreSources`,
  `RestoreAdditionalProjectSources` or `RestoreConfigFile` in MSBuild.
- In a pull request run, a login cannot use the token variables of GitHub or of the service the project is on. Give the
  source a variable of its own.

#### packages.lock.json {#nuget-lock}

If an update changes what a `packages.lock.json` holds, mise runs
`dotnet restore --force-evaluate` in a copy of the project and takes the new lock
files from there. This needs the .NET SDK, evaluates the project's MSBuild files,
and downloads packages. Of the files Git ignores, the copy has
only `nuget.config`, the closest `global.json`, and the `Directory.Build.props`,
`Directory.Build.targets` and `Directory.Packages.props` that apply. `--dry-run`
skips this step, so it does not check the packages that others need.

mise updates no NuGet packages if `NuGetLockFilePath` puts a lock file in another
directory, or gives it a name other than `packages.lock.json` or
`packages.<project>.lock.json`. The same goes for one that is a link or that Git
ignores, unless `--exclude-path` leaves it out.

With a release cutoff, mise also checks the packages an update brings along. It
holds an update back if one of those is too new.

A new major version, or a new minor version before 1.0, counts as breaking.

### Maven {#maven}

`mise deps upgrade maven` updates the versions in the `pom.xml` files of the
project and in `.mvn/extensions.xml`. Without `--bump` a package stays within its
major version, and before 1.0 within its minor version. Maven itself does not run and need not be installed.

```sh
mise deps upgrade maven --dry-run
mise deps upgrade maven --package com.google.guava:guava
mise deps upgrade maven --bump --minimum-release-age 7d --pr
```

It covers dependencies, `dependencyManagement` with imported BOMs, plugins and
their dependencies, extensions, annotation processors and the parent, in
profiles too. Packages are named `groupId:artifactId`.

- A version in a property, such as `${jackson.version}`, is updated where the
  property is set, in the same file or a parent in the project. Packages that share
  it are one update, named after the first of them or the one you asked for, and
  move to the newest version they all have. A property that a profile sets again stays as it is.
- Ranges, `LATEST`, `RELEASE`, snapshots, and versions made of several properties
  stay as they are. So do the project's own modules.
- An update keeps the variant of a version: `33.0-jre` follows `32.0-jre`, and
  `33.0-android` does not.
- mise does not check that the packages an update brings along fit. Set `verify` in
  the [group](/dev-tools/update-groups.html) to a task that builds the project.

#### Repositories {#maven-repositories}

mise asks the `repositories` and `pluginRepositories` of the project and its
parents, and those of active profiles in `~/.m2/settings.xml` and in the settings
of the Maven installation on `PATH` or in `MAVEN_HOME`. `.mvn/maven.config` can
name other files with `--settings` and `--global-settings`. Properties it sets with
`-D` count over those in the project. `MAVEN_ARGS` works the same way. Mirrors and servers from
those settings apply. It asks Maven Central, or another public repository, about a package only
when every other repository said that it has none. If one of those cannot be
asked, mise warns and keeps the version, so another package with the same name on
Maven Central is never offered.

- Only the server of a repository gets its login, over HTTPS unless it is on this
  computer. A repository that a parent from elsewhere names gets one only if it is
  on the server of a repository of the project or the settings. A login is
  `username` and `password`, which can be `${env.NAME}`, or `httpHeaders`. Passwords
  that Maven encrypted are not supported.
- Packages in a repository that is a folder stay as they are.
- In a pull request run, a login cannot use the token variables of GitHub or of the service the project is on. Give the
  repository a variable of its own.

A new major version, or a new minor version before 1.0, counts as breaking.

### Gradle {#gradle}

`mise deps upgrade gradle` updates the versions in Gradle builds of the project.
Without `--bump` a package stays within its major version, and before 1.0 within its
minor version. mise reads the files and never runs a build script, so Gradle need not be installed.

```sh
mise deps upgrade gradle --dry-run
mise deps upgrade gradle --package com.google.guava:guava
mise deps upgrade gradle --package gradle
mise deps upgrade gradle --bump --minimum-release-age 7d --pr
```

It covers:

- Libraries and plugins in version catalogs, such as `gradle/libs.versions.toml`.
  Those that share a version are one update, named after the first of them or the
  one you asked for, and move to the newest version they all have.
- Versions written out in `*.gradle` and `*.gradle.kts` files, as in
  `implementation("com.google.guava:guava:33.0-jre")` and
  `id("com.diffplug.spotless") version "6.25.0"`. A variable, as in
  `"io.ktor:ktor-client-core:$ktor"`, is followed when one place in the project, such as
  `gradle.properties`, sets it.
- Gradle itself, as the package `gradle`, in
  `gradle/wrapper/gradle-wrapper.properties`, with its `distributionSha256Sum` if there
  is one. A wrapper that comes from a server other than Gradle's own stays as it is.
  `gradlew` and `gradle-wrapper.jar` stay too; `./gradlew wrapper` refreshes them.

Libraries are named `group:name`, and plugins by their id. Ranges, versions such as
`1.+`, strict versions with `!!`, snapshots, modules that `pluginManagement` names, as in
`useModule("com.example:plugin:1.0")`, and versions in the source code of plugins stay as
they are. mise does not check that the packages an update brings
along fit. Set `verify` in the [group](/dev-tools/update-groups.html) to a task that
builds the project.

#### Lock files and verification metadata {#gradle-lock}

If the project has a `gradle.lockfile` or `gradle/verification-metadata.xml`, mise
updates only the wrapper and says so. Those files have to change with the
dependencies, and only Gradle can do that, by running the build scripts. To update
such a project, write a [custom provider](#upgrade-another-ecosystem) that runs Gradle.

#### Repositories {#gradle-repositories}

mise reads `repositories` blocks in the project's scripts and in the init scripts
of `~/.gradle`, as one list for the whole build. It asks a public repository, such as Maven Central, Google's or the
plugin portal, about a package only when every other one said that it has none. If
one of those cannot be asked, or a script works out its address, mise warns and
keeps the version.

- The filters in `content` and `exclusiveContent` apply, for groups and modules.
- A login comes from `credentials`: from text, `System.getenv`, a Gradle property, or
  `PasswordCredentials` with the properties `<name>Username` and
  `<name>Password`. Properties can be in `~/.gradle/gradle.properties` or
  `ORG_GRADLE_PROJECT_<property>`. Only the server of a repository gets its login,
  over HTTPS unless it is on this computer.
- mise does not see the repositories that a settings plugin adds. If yours adds a
  private one, leave those packages out with `--exclude-package`.
- In a pull request run, a login cannot use the token variables of GitHub or of the service the project is on. Give the
  repository a variable of its own.

A new major version, or a new minor version before 1.0, counts as breaking.

### Raise version requirements

Use `--bump` with `cargo`, `npm`, `bundler`, `poetry` or `uv` to change the manifest and refresh the
lockfile together. Preview the changes first, especially major releases.

```sh
mise deps upgrade cargo --bump --dry-run --json
mise deps upgrade cargo --bump --package phf --package phf_codegen
mise deps upgrade npm --bump --package typescript --minimum-release-age 7d
mise deps upgrade uv --bump --exclude-package django
mise deps upgrade bundler --bump --package rails
```

mise checks workspace members and the root. A bare Cargo requirement stays
as written when it accepts the latest stable release. Otherwise mise uses the
compatible series, such as `2` or `0.5`. Exact npm pins stay exact. Simple
`^` and `~` ranges keep their operator and precision. Compound ranges, git,
path and workspace references stay untouched. mise skips packages with multiple
Cargo aliases in one manifest. npm workspace-wide bumps need a shared lockfile.
npm also checks simple overrides
and resolutions.

#### Gemfile and pyproject.toml {#bump-python-ruby}

For `bundler`, `poetry` and `uv`, mise raises a requirement only when a newer release is
past it, and keeps the number of components and everything around it:

| Before          | Newest release | After           |
| --------------- | -------------- | --------------- |
| `>=4.2,<5`      | 6.1.4          | `>=6.1,<7`      |
| `==23.0`        | 26.4           | `==26.4`        |
| `~=7.0`         | 9.2.0          | `~=9.2`         |
| `^4.2`          | 6.1.4          | `^6.1`          |
| `"~> 2.2"`      | 3.2.9          | `"~> 3.2"`      |
| `">= 5", "< 6"` | 6.1.0          | `">= 6", "< 7"` |
| `>=2.0`         | 3.1            | unchanged       |

In a project with both `poetry.lock` and `uv.lock`, mise raises nothing in
`pyproject.toml`: the other lockfile would no longer match it. A refresh without
`--bump` still works for both.

The package manager finds the newest releases itself, in a temporary copy of the
project, and picks ones that work together. Your indexes, gem sources and their
credentials apply as they do to the project, so mise never looks up a private
package elsewhere. It skips prereleases. Neither ecosystem defines which versions
are breaking, so mise calls an update breaking when the first number changes, or
the first one that is not zero.

- In `pyproject.toml`, `--bump` covers `project.dependencies`,
  `optional-dependencies`, `dependency-groups` and `tool.uv.dev-dependencies`,
  in workspace members too. It takes the newest release that supports every Python version
  in `requires-python`. A requirement without a lower limit, such as `<2.1`, moves to the newest
  one that is locked for any of them, when it still allows the older ones. It never raises packages from Git, a URL or a path, `===`,
  requirements that name a prerelease or local version, and a package with
  several requirements for different environments.
  A requirement with a marker can stay as it is when uv locks an older release
  for the environments that the marker leaves out.
- With Poetry, it covers `project.dependencies`, `optional-dependencies` and
  `dependency-groups`, as well as the `dependencies` of `tool.poetry` and its
  groups. The same requirements stay as they are as with uv, and so do those with
  `||`.
- In a `Gemfile`, it covers `gem` lines that give the name and requirement as
  plain strings on one line. It names the others, such as `gem "rails", VERSION`
  or those in a file loaded with `eval_gemfile`, and leaves them alone.
  A `Gemfile` is Ruby code, and Bundler runs it to find the releases, also with
  `--dry-run`.

For Go, `--bump` moves to [new major versions](#go-major-versions) and changes the
imports.

Without `--bump`, `mise deps upgrade cargo --package serde` limits the lockfile
refresh to that crate and required transitive changes.
A plain `mise upgrade --deps --bump` still bumps only tool requirements.

### Hold packages back

`--exclude-package` leaves packages as they are, and `--allowed-version` keeps
one within a range. Both work with and without `--bump`, and can be repeated:

```sh
mise deps upgrade cargo --exclude-package 'aws-*'
mise deps upgrade npm --bump --allowed-version 'typescript=<7'
```

`--exclude-package` takes globs for `cargo`, `npm`, `go`, `bundler`, `composer`,
`nuget`, `maven`, `gradle`, `poetry`, `uv` and custom `plan` providers. `--allowed-version` takes a Cargo or npm range, for those two
providers. If another package's update needs an excluded package to move, or a
version that is not allowed, mise reports it and keeps the previous lockfile.
The Maven and Gradle providers do not look at what an update brings along, and the NuGet one
does only when it refreshes a lock file. A
custom provider is not checked: mise only leaves the package out of what it asks for.
An excluded package can still leave the lockfile when nothing requires it any more.
With Cargo, both need version 1.97 or newer. The same limits for scheduled pull
requests are [group keys](/dev-tools/update-groups.html#hold-packages-back).

### Limit release age

To give new releases a week to settle, run `mise deps upgrade --minimum-release-age 7d`.
The same flag works with `mise upgrade --deps`, including in PR mode. Without
the flag, each package manager keeps its own defaults. For Cargo, npm and Go,
`--age-exclude NAME` exempts a package.

A release that fixes a known vulnerability in a locked version does not wait for
Cargo, npm, uv, Bundler, Go, Composer, NuGet and GitHub Actions. mise looks up what is locked on
[OSV.dev](https://osv.dev) and lets the release an advisory names through. If the
lookup fails, mise warns and every release waits. See
[security fixes do not wait](/dev-tools/update-groups.html#security-fixes) for how
each provider does it.

- uv receives an absolute `--exclude-newer` date, unless the project's own
  [`exclude-newer`](https://docs.astral.sh/uv/reference/settings/#exclude-newer)
  is stricter. Its `exclude-newer-package` still applies. `uv.lock` keeps
  recording the project's own settings and not mise's date, so `uv lock --check`
  and `uv sync --locked` accept it. uv keeps a locked release that is younger than
  the cutoff, unless it has an advisory.
- Embedded aube uses strict minimum release age in minutes, rounded up. Its own
  exclusions still apply. It may choose an older release than a locked one that is
  too young, except for a package with an advisory for another version.
- Poetry 2.4 or newer receives the age in days, rounded up, as
  `solver.min-release-age`. Its own exclusions still apply, and it takes a release
  when the index does not say when it was uploaded.
- With Cargo 1.97 or newer, mise resolves into a temporary lockfile. It checks new registry entries, including
  transitive dependencies, against crates.io and asks Cargo to resolve again
  with an eligible version when necessary. If that fails, a new external
  source is unverifiable or publication data is missing, mise keeps the
  previous Cargo.lock and reports the error. Existing pins can stay in place.
- For Go modules, mise [picks releases by their date](#go-modules) and checks the
  versions Go selects.

`cargo update` can switch a crate between versions that are already locked
without updating any package. If Cargo still accepts the old Cargo.lock, mise
keeps it, so such a run opens no pull request. Next to a real update, crates
from a registry or Git that did not move keep the versions they depended on,
or the ones those moved to within the same compatible range. This needs Cargo
1.97 or newer.

Run this at the workspace root. A member's old lockfile can still exist
even when the package manager would update the parent's lockfile. mise
checks the workspace before each update and refuses that case. For uv,
this requires `uv workspace dir`. An explicit upgrade overrides `UV_FROZEN`,
`UV_LOCKED`, `UV_PROJECT` and `UV_WORKING_DIR` for the uv commands.

The command skips missing pairs unless you name that manager. It runs the
commands in order and stops on the first failure. Earlier changes stay in
the working tree. The update does not run install providers or record install
state. Wait for the upgrade to finish before running `mise deps`, and check
that the provider directory and any uv environment overrides target the
same project.

To update project tools and packages together, use `mise upgrade --deps`.
Add `--bump` to also update tool requests in `mise.toml`. To put the changes
in [one pull request](/dev-tools/update-automation.html#single-pull-request)
after the project's test task passes:

```sh
mise upgrade --bump --deps --pr --pr-verify test
```

### Open a pull request for one provider {#pull-requests}

`mise deps upgrade --pr` opens a pull request for any provider, including the
ones you have to name or [list](#upgrade-providers), such as `composer`, `nuget`, `maven`, `gradle`, `docker`, `github-actions`, `git-submodule` and
`nix`, and `--bump`, which `mise upgrade --deps` does not run. Each provider gets
its own branch, `mise/deps-<provider>`, so separate updates can land separately:

```sh
mise deps upgrade github-actions --minimum-release-age 7d --pr
mise deps upgrade docker --minimum-release-age 7d --pr
mise deps upgrade cargo --bump --package serde --pr --pr-branch mise/deps-serde
mise deps upgrade --pr      # every detected lockfile, or upgrade_providers, on mise/deps
mise deps upgrade --all --pr  # every provider the project uses, on mise/all-deps
```

The commit holds only the files that update owns: the lockfile, the files a
custom provider declares, the manifests `--bump` raises, the workflows,
Dockerfiles, Compose files, Kubernetes manifests and `actions.lock` the CI providers edit, Helm's `Chart.yaml` and `Chart.lock`, `flake.lock`,
the Terraform files, or the submodules' commits. A change to any other tracked file stops the pull request,
and a new file the update does not own is left out. Because `git status` cannot
show changes to a file the index marks `assume-unchanged` or `skip-worktree`, the
command refuses to run while any file carries those flags. The tools mise runs
for the update do not see GitHub token variables, so the token that publishes the
pull request stays with mise, and a branch that already has an open pull request
against another base is left alone. For `--bump` and the providers you have to
name, the description lists each package or reference that moved; a plain
lockfile refresh lists the files.

As with `mise upgrade --pr`, the checkout is left as it was, a later run
force-pushes the branch and updates the open pull request or closes it once
everything its commit changed is already on the base branch, a branch with your
own commits on it is left alone until you delete it,
and `--pr-base`, `--pr-title` and `--pr-verify` work the same way. The command
needs a clean working tree and a GitHub token. For scheduled updates across
tools and multiple providers, configure
[`[upgrade_prs]`](/dev-tools/upgrade-prs.html#split-updates-into-groups) with
`mise upgrade --pr`.

### Docker images

Run `mise deps upgrade docker` to pin or refresh the digests of container
images on Docker Hub, GitHub Container Registry, and any other
[registry](#image-registries) that speaks the OCI distribution API, such as
`quay.io`, `registry.k8s.io` or one of your own. This explicit provider looks
for literal images in:

- Dockerfiles: `FROM` and `# syntax=` lines, except build stages
- Compose files (`compose.yaml`, `compose.*.yaml`, `docker-compose*.yaml`, and
  the same names with `.yml`): the `image` of each service that Compose pulls.
  It skips a service with `build` or `pull_policy: never`, also when it gets them
  from an alias, a merge key or `extends`, and other services in the same file
  that run its image. A service that extends one in another file is skipped too.
  mise reads the Compose files of a directory together, so a service that
  `compose.override.yaml` builds is also skipped in `compose.yaml`. To update
  it there, leave the file that builds it out with `--exclude-path`
- GitHub workflows: job containers and services

It skips values with variables, and `localhost/` images, which are Podman's name
for images on this machine.

```sh
mise deps upgrade docker --dry-run --json
mise deps upgrade docker --package alpine --bump --minimum-release-age 7d
mise deps upgrade docker --exclude-path tests --exclude-package postgres:16
```

By default, mise keeps the tag. `--bump` can also advance numeric tags with the
same number of components, such as `1.27` or `v1.27`, and date tags with the same
codename. A tag that starts with `v` moves only to others that do. Ubuntu LTS tags
stay on the LTS series. Repeat `--package` with an image name or `name:tag` to
limit the scan. An image without a tag uses `latest` to resolve its digest.

A tag with a suffix moves only to tags with exactly the same one:
`26.10.0-alpine` can become `26.12.0-alpine`, but not `26.12.0` or
`26.12.0-alpine3.24`. If mise sees a newer version that only has other suffixes,
it keeps the tag and says so. Pre-releases, such as `1.2.0-rc.1`, and other
versions that mise cannot compare keep their tag too, with a message.

An image the registry does not have, or does not show without a login, is kept
and marked as `deferred`, with a warning, while the others are updated. So is an
image on a registry that mise cannot reach, unless that is Docker Hub or GitHub
Container Registry: then the command fails.

#### Registries and release ages {#image-registries}

With a release cutoff, mise asks the registry when it received the image:

| Registry                                              | Date                                                                                                                         |
| ----------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------- |
| Docker Hub                                            | The tag's push time                                                                                                          |
| `ghcr.io`                                             | The package version's creation time, which can require a classic token with `read:packages` (`packages: read` in a workflow) |
| `quay.io`                                             | When the tag was moved to the image, for public repositories                                                                 |
| `registry.k8s.io`, `gcr.io`, `*.gcr.io`, `*.pkg.dev`  | The image's upload time                                                                                                      |
| Others, such as `mcr.microsoft.com`, `public.ecr.aws` | None: the OCI distribution API has no push date, and an image's own build date can be anything                               |

If mise cannot verify the date, the preview marks the update as `deferred`,
keeps the current reference and says that its release age could not be checked.
When the lookup itself failed, such as for a token without `read:packages`, a
warning says why. Use `--age-exclude` to exempt an image, or
`age_exclude` in an [`[upgrade_prs]` group](/dev-tools/update-groups.html).
On Docker Hub and Google's registries, `--bump` passes over a newer tag without
a date and takes the newest one that is old enough.

mise reads Docker Hub and `ghcr.io` tags without a login. For another registry,
or a `ghcr.io` package that is not public, it uses the login that `docker login` or `podman login` saved for that registry,
if there is one, and reads anonymously otherwise. It looks where
[`mise oci push`](/cli/oci/push.html) does, including credential helpers, and
sends the login only to that registry and the token service the registry names.
A login in a [netrc file](/configuration/settings.html#netrc) is not enough for
these registries.
Registries use HTTPS, except loopback addresses and those in
[`oci.insecure_registries`](/configuration/settings.html#oci.insecure_registries).
[`url_replacements`](/configuration/settings.html#url_replacements) apply only
to Docker Hub and `ghcr.io`. A saved login is not used for `ghcr.io` while
`url_replacements` is set.

### Kubernetes images {#kubernetes}

`mise deps upgrade kubernetes` updates images in Kubernetes manifests and
Kustomize files. It resolves images, tags and release ages as
[`docker`](#docker-images) does, and takes the same options:

```sh
mise deps upgrade kubernetes --dry-run --json
mise deps upgrade kubernetes --bump --minimum-release-age 7d --exclude-path vendor-manifests
```

It is a provider of its own because a project can hold manifests it copied from
another, such as an operator's release, and those should move with that release.
The `docker` provider and mise's
[built-in update pull requests](/dev-tools/upgrade-prs.html) leave manifests
alone. To get pull requests for them, add a group, which also says which
directories to skip:

```toml [mise.toml]
[upgrade_prs.groups.kubernetes]
kubernetes = ["*"]
bump = true
exclude_paths = ["deploy/cert-manager"]
```

It reads:

- Kubernetes objects: YAML documents with `apiVersion` and `kind`, in any
  `.yaml` or `.yml` file that Git does not ignore. It updates the `image` of
  `containers`, `initContainers` and `ephemeralContainers` at any depth, so
  custom resources with a pod template work too. It reads no other YAML
  document, no image field a custom resource defines itself, and no manifest
  inside a string
- Kustomize files (`kustomization.yaml`, `kustomization.yml`, `Kustomization`):
  entries of `images` with a `newTag`, which it moves together with their
  `digest`. An entry without a digest does not get one

Values with variables or templates stay as they are, and a file that is not YAML
until it is rendered, like most Helm chart templates, is skipped.

### Helm charts {#helm}

`mise deps upgrade helm` updates the charts that a Helm chart depends on: the
`dependencies` in `Chart.yaml`, and the versions and digest in `Chart.lock`.
Helm does not have to be installed, and no chart is downloaded.

```sh
mise deps upgrade helm --dry-run --json
mise deps upgrade helm --bump --minimum-release-age 7d --package postgresql
```

Without `--bump`, mise moves `Chart.lock` to the newest releases the
requirements in `Chart.yaml` allow. `--bump` also raises requirements, and keeps
their form: `^1.2.0` becomes `^2.0.0`, and `1.2.x` becomes `2.0.x`. A
requirement with more than one part, such as `>=1.0.0 <2.0.0` or `1.0.0 - 2.0.0`,
is not rewritten. A dependency whose requirement uses `!=` stays as it is.
mise does not add a `Chart.lock` to a chart without one. There, a range that would
also allow a release newer than the cutoff is `deferred`, since Helm would take it.

It reads charts from HTTP repositories (`https://`) and OCI registries
(`oci://`), with the same [logins](#image-registries) as for images on the
latter. It leaves these alone:

- dependencies with a `file://` repository, none, or a repository name from
  `helm repo add` (`@name`), which only your machine knows
- charts with the packages they depend on committed in `charts/`, and charts
  whose `Chart.lock` does not match `Chart.yaml`. mise prints a warning; run
  `helm dependency update` for these
- charts whose `Chart.lock` is ignored by Git, excluded or a symbolic link
- images in `values.yaml`, since which values are images is up to each chart

With a release cutoff, mise uses the `created` date in the index of an HTTP
repository, which whoever publishes the repository writes. An OCI registry gives
the date [it received the chart](#image-registries), and an update without a date
is `deferred`. `ghcr.io` can require a token for it.

A new major version of a chart, or a new minor version before 1.0, counts as
breaking.

### GitHub Actions

Use `mise deps upgrade github-actions` to update GitHub Actions, reusable
workflows and composite actions. This explicit provider uses
[arbitre](https://github.com/jdx/arbitre) to verify existing
pins, choose releases and write commit SHAs with version comments.
It honors the `update` policy in the project's `.github/arbitre.yaml`
(or `.github/arbitre.yml`), and reads the older `jactionlint.yaml` name
when no arbitre file exists. The policy file must not be a symlink, and
the upgrade stops if it changes before mise writes the new pins. If the repository
tracks `.github/workflows/actions.lock`, mise also runs GitHub's standalone
`gh-actions-lock` to refresh and verify it.

In a workflow that `actions.lock` lists, an action that names a tag, such as
`actions/checkout@v7.0.1`, gets the new tag instead of a commit, since the
lockfile holds the commit. Commit SHAs stay commit SHAs. Calls of reusable
workflows, which the lockfile does not cover, are pinned to a commit. This needs
arbitre 3.3.0 or newer; with an older one, mise pins every action to a commit.

mise installs both tools when neither the project nor `PATH` has them, also for
`--dry-run`, which needs them to see what would change. It takes the version the
project names, or else the latest release. That install runs no project hooks,
has no GitHub token and leaves the project's lockfile as it is. Add them to the project with
`mise use arbitre gh-actions-lock` to choose their versions.

```sh
mise deps upgrade github-actions --dry-run --json
mise deps upgrade github-actions --bump --package actions/checkout --minimum-release-age 7d
```

Run from the repository root with Git and GitHub access. By default mise
holds back changes between known major versions. Use `--bump` to include
them. Repeat `--package` or `--exclude-package` with exact action names
to narrow the update. `--age-exclude owner/repo` waives the cooldown
for that repository. arbitre takes release ages in whole days, so
mise rounds up. Unverified references stop the upgrade. A preview
runs the resolver in a temporary repository and leaves your files alone.

::: warning
arbitre is the new name of jactionlint. When only `jactionlint` is
installed, mise still runs it and prints a deprecation warning; run
`mise use arbitre` to switch.
:::

### Git submodules {#git-submodules}

Use `mise deps upgrade git-submodule` to move the submodules in `.gitmodules`
to newer commits. Run it at the root of the repository.

```sh
mise deps upgrade git-submodule --dry-run
mise deps upgrade git-submodule --package test/bats --bump
mise deps upgrade git-submodule --minimum-release-age 7d --pr
```

Where a submodule goes depends on where it is:

- With a `branch` in `.gitmodules`, it goes to that branch's newest commit.
  `branch = .` is the branch your repository has checked out.
- Without one, a submodule whose commit has a version tag, such as `v1.10.0`,
  goes to the newest tag written the same way: the same text before the number,
  and as many parts in it. Tags with anything after the number, such as
  `v2.0.0-rc1`, are left out. A tag whose first number changes, or the second
  when the first is `0`, counts as breaking and needs `--bump`.
- Any other submodule goes to the newest commit of the remote's default
  branch. To follow the branch from a commit that has a tag, set `branch`.

A submodule with `update = none` stays where it is, and so does one whose
`branch` names a tag, with a warning.

With a release age, mise takes the newest commit the branch had by then, or the
newest tag, going by the dates in the commits and annotated tags. Whoever makes
a commit sets its date, so this delays an update but does not prove its age.

A submodule never goes back along its branch. If the remote's branch was rewound
to an older commit, the submodule stays where it is, with a warning. If the branch
was rewritten, the submodule goes to its new commits.

`--package`, `--exclude-package` and `--age-exclude` take the submodule's name,
the one in `[submodule "test/bats"]`.

The new commits are staged for you to commit, like the ones
`git submodule update --remote` leaves in the working tree. A submodule that is
checked out moves to its new commit; the others are only recorded, and
[`mise deps`](#built-in-providers) or `git submodule update --init` checks them out.
mise asks each remote for branches, tags and commits, and does not run a
submodule's hooks or read its files. Submodules can only use `https` and `ssh`
addresses, unless you set git's own `GIT_ALLOW_PROTOCOL` variable.

A pull request does not need the submodules checked out. A `--pr-verify` task
that uses them does: pass `submodules: true` to `actions/checkout`, and mise
checks out the new commits before it runs the task. A private submodule also
needs a token that can read it.

With `--all` or [`upgrade_providers`](#upgrade-providers), submodules move before
the package managers run, so a lockfile that covers packages in one gets their new
versions. A single pull request cannot do that: `--pr` stops when a lockfile covers
packages in a submodule that moves. Update the submodule in a pull request of its
own first.

### Nix flakes {#nix-flakes}

Use `mise deps upgrade nix` to move the inputs in `flake.lock` to the newest
revision of what `flake.nix` declares, as `nix flake update` does. Run it in the
directory with `flake.nix` and `flake.lock`.

```sh
mise deps upgrade nix --dry-run
mise deps upgrade nix --package nixpkgs
mise deps upgrade nix --pr
```

You don't need Nix installed: mise resolves the inputs itself, like
[`mise nix update`](/cli/nix/update.html). It evaluates no outputs of the flake
and builds nothing. This works on Linux and macOS, in a project you trust. On
Windows, and in a mise built without the `nix` feature, the provider fails and
says so, and [`mise upgrade --pr`](/dev-tools/upgrade-prs.html) has no group for
it.

`--package` and `--exclude-package` take the names of the inputs in `flake.nix`.
An input's own inputs, such as `flake-utils/systems`, move with it. The lock
has to cover every input `flake.nix` declares, so an update of any input, also in
an [update group](/dev-tools/update-groups.html), adds the ones that have no lock
yet and removes the ones that are gone. `mise nix lock` does only that.

Two options are refused:

- `--bump`: an input stays on the branch or tag `flake.nix` names. To change
  that, edit `flake.nix` and run `mise nix lock`.
- `--minimum-release-age`, other than `0s`: a lock has the date a commit was made,
  not when it reached the branch, and a branch does not say what it pointed to a
  week ago. For `nixpkgs`, use a channel branch, such as `nixos-26.05` or
  `nixpkgs-unstable`, which moves only after the channel's tests pass.

If the `minimum_release_age` setting is set, pass `--minimum-release-age 0s`.

### Terraform and OpenTofu {#terraform}

Use `mise deps upgrade terraform` to update the providers and modules that
`*.tf` and `*.tofu` files take from a registry, and the versions in
`.terraform.lock.hcl`. It looks in every directory of the project.

```sh
mise deps upgrade terraform --dry-run
mise deps upgrade terraform --package hashicorp/aws
mise deps upgrade terraform --bump --minimum-release-age 7d --pr
```

Without `--bump`, each provider in a lock file moves to the newest version that
its constraints allow, and `*.tf` files stay as they are. With it, mise also
raises the constraints that are in the way, and keeps how they are written:

| Before          | Newest version | After           |
| --------------- | -------------- | --------------- |
| `~> 5.0`        | `6.2.3`        | `~> 6.2`        |
| `>= 5.0, < 6.0` | `6.2.3`        | `>= 5.0, < 7.0` |
| `5.1.0`         | `6.2.3`        | `6.2.3`         |
| `>= 4.0`        | `6.2.3`        | `>= 4.0`        |

`--bump` raises every constraint on a provider to one version. Each lock file then
gets the newest version its own constraints allow. Terraform has no lock for
modules, so a module changes only with `--bump`. Comments and formatting stay,
and so does `required_version`. Prereleases are left out.

mise edits the files itself. You need neither Terraform nor OpenTofu, and it
never runs `init`, `plan` or `apply` or reads your backend, state or credentials.

The new hashes in the lock file are for the platforms it already covers. A lock
that covers every platform of the old version covers every one of the new. The
OpenTofu registry has those hashes. For the Terraform registry, mise checks the
release's signature and downloads the provider for each of those platforms, which
can take a while for a large provider locked for many. If the lock covers only
some platforms and one of its hashes is of no package in the registry, mise stops
and leaves the lock file alone. If the new version has no package for one of the
platforms, mise says so and locks the others.

`--package`, `--exclude-package` and `--age-exclude` take the address without the
registry's host: `hashicorp/aws` for a provider, or
`terraform-aws-modules/vpc/aws` for a module. For a registry other than
`registry.terraform.io` and `registry.opentofu.org`, put its host in front.
Case makes no difference there, but the globs of an
[update group](/dev-tools/update-groups.html) have to be in lower case.
`--exclude-path` skips a directory or file. A `*.tf` file that is left out, or that
mise cannot read, can still have constraints, so `--bump` then keeps the ones in
the lock file it is for.

A lock file that Git ignores stays as it is. When `--bump` raises a constraint that
it is for, mise tells you to run `init -upgrade` in its directory.

Not updated:

- modules from Git or another address that is not a registry
- a version that is not a plain string, or is in a `*.tf.json` file
- packages in a registry that needs a login: mise does not use the tokens of
  `terraform login`. Leave those out with `--exclude-package`.

The lock file also has the constraints of modules that are elsewhere, such as in
another repository or in a directory that Git ignores, and mise stays inside those.
With `--bump`, such a module can refuse the new version: mise does not know its
constraints without a lock file, and cannot tell one from a constraint in your
files that reads the same. The new version of a module can also need other
providers, which mise does not look up.
Run `terraform init` in a [`verify`](/dev-tools/update-groups.html) task, or in the
checks of the pull request, to find out.

### Upgrade another ecosystem

A project can register its own upgrade command. For a Mix project whose
dependency declarations are self-contained in `mix.exs`, add this to the
project's `mise.toml` and run `mise deps upgrade hex` with Mix installed.

```toml
[deps.hex.upgrade]
files = ["mix.exs", "mix.lock"]
run = "mix deps.update --all"
```

Mise runs the command in the mise environment in a temporary directory
containing copies of the listed files. List existing UTF-8 files relative
to the project root, including any configuration the command reads.
Symlinks are rejected. Only changes to those files are copied back after
success. The shell variable `MISE_DEPS_ROOT` points to the real project
directory for locating scripts. Use trusted code. The temporary directory
doesn't prevent commands from accessing other files or the network.

The upgrade is separate from installation. It runs with `mise deps upgrade`
and `mise upgrade --deps` at this project root, including in PR mode, where
all listed files must be committed. `--dry-run` prints the command.
If a custom `yarn`, `pnpm`, `bun` or `aube` upgrade lists both `package.json`
and the detected lockfile, it takes precedence over automatic npm upgrades.
Use `mise deps upgrade npm` to select embedded aube explicitly. Other
providers must have disjoint file lists.

A shell refresh cannot select packages, bump individual requirements or
enforce a release cutoff. Mise rejects those options before running it.
Use the `disable` list under `[deps]` in project or global configuration to
skip a custom upgrade. Upgrade templates can use `vars`, `env` and `get_env`.
Mise filters GitHub credentials from the template environment and disables
`exec()` during discovery, including in dry runs.

### Plan individual upgrades

When an ecosystem supports package selection or release dates, replace
`run` with two commands. Both run in the mise environment and receive
a JSON request on standard input. Each starts with a fresh copy of the
listed files. The project supplies the two scripts in this example.

```toml
[deps.hex.upgrade]
files = ["mix.exs", "mix.lock"]
plan = 'python3 "$MISE_DEPS_ROOT/scripts/hex.py" plan'
apply = 'python3 "$MISE_DEPS_ROOT/scripts/hex.py" apply'
```

Run `mise deps upgrade hex --bump --package ecto --dry-run --json`
to see selected changes. The planner receives a request like this one.

```json
{
  "version": 1,
  "provider": "hex",
  "files": ["mix.exs", "mix.lock"],
  "bump": true,
  "packages": ["ecto"],
  "cutoff": null,
  "changes": []
}
```

The planner should respect the current requirements unless `bump` is true.
An empty `packages` list selects all packages. Print a JSON array to standard
output and send diagnostics to standard error. Each file and package pair
may appear once. Use strings for the current and proposed versions.

```json
[
  {
    "path": "mix.exs",
    "name": "ecto",
    "from": "~> 3.12",
    "to": "~> 3.13",
    "breaking": false,
    "published_at": "2025-05-01T00:00:00Z"
  }
]
```

Mise filters by exact package name and the inclusive `cutoff` timestamp.
When there is a cutoff, every selected proposal needs a `published_at`
timestamp. `breaking` defaults to false. The provider decides version
ordering and compatibility and must also enforce the cutoff on any
transitive updates it makes.

Without `--dry-run`, mise sends the same request to `apply` with only the
selected proposals in `changes`. Apply those changes and refresh the
lockfile. Exit nonzero on failure. Mise skips `apply` for an empty
selection. After `apply`, mise plans again: a change the planner proposes
again from the same file, package and current version, to any version, is one
`apply` did not make, and the update fails, so plan from the files as they
are. A combined `mise upgrade --deps` requests a refresh with
`bump` set to false, including in PR mode.

### Share a provider as a plugin

An installed vfox plugin can provide the same two operations. Configure
it by its local plugin name in the project. This example assumes you
installed a plugin named `mix-updates` that implements both hooks.

```toml
[deps.hex.upgrade]
files = ["mix.exs", "mix.lock"]
plugin = "mix-updates"
```

Run `mise deps upgrade hex --dry-run --json` to inspect the proposals,
then `mise deps upgrade hex --package ecto` to apply one. Mise never
installs a plugin just because an upgrade mentions it.

The plugin receives [the same request](#plan-individual-upgrades) as a Lua
table. Each hook runs in its own process in a fresh copy of the project
files. Return an array of changes from `hooks/deps_upgrade_plan.lua`.
An empty table means there is nothing to upgrade.

```lua
function PLUGIN:DepsUpgradePlan(ctx)
    -- Project-specific code reads files and checks the package registry.
    return require("mix").plan(ctx.files, ctx.bump, ctx.cutoff)
end
```

In `hooks/deps_upgrade_apply.lua`, write only the selected changes,
resolve the lockfile and return `true`. Raise an error or return
`false, message` to abort. The example assumes the plugin supplies
its own `mix` module.

```lua
function PLUGIN:DepsUpgradeApply(ctx)
    return require("mix").apply(ctx.changes, ctx.cutoff)
end
```

## Full-stack example {#example-full-stack-project}

This example assumes a repository with npm and uv projects at its root, both
lockfiles committed, Prisma installed as a project dependency, and an npm
`codegen` script:

```toml [mise.toml]
[settings]
experimental = true

[tools]
node = "24"
python = "3.14"
uv = "latest"

[deps.npm]
auto = true

[deps.uv]
auto = true

[deps.prisma]
auto = true
depends = ["npm"]
sources = ["prisma/schema.prisma", "package-lock.json"]
outputs = ["node_modules/.prisma/"]
run = "npx --no-install prisma generate"

[deps.frontend-codegen]
depends = ["npm"]
sources = ["schema.graphql", "codegen.ts", "package-lock.json"]
outputs = ["src/generated/"]
run = "npm run codegen"
```

`mise deps` runs stale `npm` and `uv` providers in parallel. `prisma` and
`frontend-codegen` wait for `npm` and can then run in parallel with each other.
`frontend-codegen` has no `auto = true`, so it runs only when you run
`mise deps`, not before every `mise exec` or task.

For every flag, see [`mise deps`](/cli/deps.html),
[`mise deps install`](/cli/deps/install.html),
[`mise deps add`](/cli/deps/add.html), and
[`mise deps remove`](/cli/deps/remove.html).
