---
description: "Use the same mise.toml in CI and development so both environments select the same tools."
---

# Continuous integration

Use the same `mise.toml` in CI and development so both environments select the
same tools. Run commands with `mise exec` or [`mise run`](/tasks/) to load those
tools and the project's [environment variables](/environments/). CI does not
need shell activation, though a job that runs in one shell
[can use it](#gitlab-activate).

Commit a [lockfile](/dev-tools/mise-lock.html) and install with
`mise install --locked`. Every job then installs the same versions, and mise
reads them from `mise.lock` instead of fetching each tool's list of available
versions, which a fresh runner would otherwise do on every run. Create it with
an entry for each runner platform:

```sh
mise lock --platform linux-x64,linux-arm64,macos-arm64
```

`--locked` fails when a tool has no lockfile entry, instead of looking it up.
For backends that record download URLs, the entry also needs a URL for the
current platform; see
[strict lockfile mode](/dev-tools/lock-ci.html#strict-lockfile-mode). Pin the mise
version separately if the pipeline also needs to control updates to mise
itself. If only one runner fails, [check its working directory and
platform](/dev-tools/lock-ci.html) before changing the lockfile.

For a deployment example, [build a small Docker image from a Go project](/mise-cookbook/team.html#docker).

## GitHub Actions {#github-actions}

[mise-action](https://github.com/jdx/mise-action) installs mise and the tools
declared in the checked-out repository. By default it also caches the tools,
adds the shims directory to `PATH`, and exports the project's environment
variables to later steps:

```yaml
name: test
on:
  pull_request:
  push:
    branches: [main]
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v7
      - uses: jdx/mise-action@v5
      - run: mise run test
```

::: warning
A restored tool cache is trusted as is: mise does not check installed files against
`mise.lock`. To cache downloads instead, which mise checks, see
[Cache downloads, not installs](#trusted-cache).
:::

The example assumes a `test` task in `mise.toml`, such as
`test = "npm ci && npm test"` under `[tasks]`. `mise exec -- npm test` works as
well.

When the repository has a `mise.lock`, the action runs `mise install --locked`
automatically. Use the `version` input to pin mise, and `working_directory` to
select a subproject. Keep tool versions in the repository config; the
`mise_toml` and `tool_versions` inputs are for workflows that supply their own
config. See the [action inputs](https://github.com/jdx/mise-action/blob/v5/action.yml)
for cache and token options.

The action gives mise the workflow's GitHub token while it installs tools, but
does not export it to later steps. If later steps install tools or hit GitHub
API rate limits, pass a token to them as shown in
[GitHub tokens](/dev-tools/github-tokens.html#ci-github-actions).

### Generate a workflow {#generate-a-workflow}

To start a workflow, [`mise generate github-action`](/cli/generate/github-action.html)
prints one that runs `mise run ci` on pull requests, tags, pushes to the
current branch and manual dispatch. Add `--write` to save it as
`.github/workflows/ci.yml`, and review the triggers and action versions before
committing it:

```sh
mise generate github-action --write --task=ci
```

### Update pull requests {#update-pull-requests}

[Automated update PRs](/dev-tools/upgrade-prs.html) let a scheduled
GitHub workflow update tools, lockfiles, project dependencies, actions
and Docker images. Preview the groups locally with
`MISE_EXPERIMENTAL=1 mise upgrade --pr --dry-run` (experimental).
Already using Renovate or Dependabot? [Compare one group](/dev-tools/update-migration.html#pilot)
before changing your workflow.

For the first run, [choose a publishing identity](/dev-tools/upgrade-prs.html#tokens-and-permissions)
that triggers your usual PR checks. The built-in `GITHUB_TOKEN` won't
trigger them.

### Cache downloads, not installs {#trusted-cache}

With a `mise.lock`, cache the download store instead of the tools. mise hashes
each stored file against the checksum in the lockfile before it uses it, so a
poisoned or stale cache can't change what is installed, and the action's own
tool cache is turned off:

```yaml
steps:
  - uses: actions/checkout@v7
  - uses: actions/cache@v6
    with:
      # Linux default; use the platform-specific path below on macOS/Windows.
      path: ~/.cache/mise/downloads-cas
      key: mise-downloads-${{ runner.os }}-${{ hashFiles('mise.lock') }}
  - uses: jdx/mise-action@v5
    with:
      cache: false
```

The path above is mise's default cache directory on Linux. On macOS, cache
`~/Library/Caches/mise/downloads-cas`. On Windows, use the runner's temp
directory context so GitHub Actions resolves the path before passing it to the
cache action: <code v-pre>${{ runner.temp }}\mise\downloads-cas</code>. If
`MISE_CACHE_DIR` is set, cache `downloads-cas` under that directory instead. See
[Directories](/directories.html) for details.

Installs run `mise install --locked`, which only reuses a download that has a
checksum to check it against. Tools are unpacked on every run, so this is slower
than restoring installs, and tools compiled from source still compile. The store
holds up to [`download_cache_max_size`](/configuration/settings.html#download_cache_max_size)
(2 GiB by default). See
[`download_cache`](/configuration/settings.html#download_cache) and
[Restored caches and installed tools](/dev-tools/verify-tools.html#restored-caches).

If you cache installs anyway, the experimental
[`verify_installs`](/dev-tools/verify-tools.html#verifying-installed-tools)
setting checks restored tools against digests `mise.lock` records and
reinstalls any whose files differ. It covers the `github`, `gitlab`,
`forgejo`, `aqua`, `http`, `s3` and `packslip` backends so far. An `aqua`
platform that installs from a `platforms.<target>.url` fallback is not
covered yet. An `http` tool with `shared_extraction = true`, or whose URL
file name does not say the archive format and has no `format` option, is
not covered. An `s3://` URL is recorded by downloading the artifact. A
packslip install also writes the verified statement and any resources the
packslip sources from outside the artifact. Of the core tools, `node` and
`go` record digests too, but `node` is never checked and `go` only with
`GOBIN` outside its install: `npm install --global` and `go install` write
packages there, and a reinstall would delete them. See
[node and go](/dev-tools/verify-tools.html#verifying-node-and-go).

## GitLab CI {#gitlab-ci}

Both examples assume an amd64 runner (change the cache prefix for arm64), a
Node.js project with a `build` script in `package.json`, and a committed
`mise.lock`. Without a lockfile, drop `mise.lock` from the cache key and
`--locked` from the install. GitLab accepts at most two paths in
`cache:key:files` by default. Add any OS packages your tools need to
`before_script`, or build a CI image that has them.

### Use a committed wrapper {#use-a-committed-wrapper}

This job runs the [committed wrapper](#bootstrapping) on a Debian image. The
localized wrapper keeps mise's directories under `.mise/`, which the job
caches:

```yaml
build-job:
  stage: build
  image: debian:13-slim
  cache:
    key:
      prefix: mise-debian13-amd64
      files: [mise.toml, mise.lock]
    paths:
      - .mise/installs/
      - .mise/cache/
  before_script:
    - apt-get update && apt-get install -y --no-install-recommends curl ca-certificates tar
  script:
    - ./bin/mise install --locked
    - ./bin/mise exec -- npm ci
    - ./bin/mise exec -- npm run build
```

To start a new cache when you regenerate the wrapper for a newer mise, change
the prefix, for example to `mise-debian13-amd64-2026.10.4`.

### Use the official image {#use-the-official-image}

The [official `-debian` image](/mise-cookbook/docker.html#official-images)
already contains mise, `curl`, `git` and CA certificates, so a job can use it
directly, without a wrapper or an `ENTRYPOINT` override. Set the mise data and
cache directories inside the project so GitLab can cache them:

```yaml
build-job:
  stage: build
  image: ghcr.io/jdx/mise:2026.10.4-debian
  variables:
    MISE_DATA_DIR: $CI_PROJECT_DIR/.mise
    MISE_CACHE_DIR: $CI_PROJECT_DIR/.mise/cache
  cache:
    key:
      prefix: mise-image-amd64
      files: [mise.toml, mise.lock]
    paths:
      - .mise/installs/
      - .mise/cache/
  script:
    - mise install --locked
    - mise exec -- npm ci
    - mise exec -- npm run build
```

Replace the image's version with the mise release you want to pin.

### Run tools without `mise exec` {#gitlab-activate}

To call tools by name in the rest of the job, activate mise after installing
them. With the official image, replace the `script` above with:

```yaml
build-job:
  # image, variables and cache as above
  before_script:
    - mise install --locked
    - eval "$(mise activate bash)"
  script:
    - npm ci
    - npm run build
```

With the committed wrapper, use `./bin/mise install --locked` and
`eval "$(./bin/mise activate bash)"`, after the `apt-get` line.

Activation puts the installed tools on `PATH` and loads the project's `[env]`
variables. Install first: a script has no prompt at which mise would
[refresh the environment](/dev-tools/shims.html#using-mise-in-rc-files) after a
later install. The job's shell must be bash, which both images include.

GitLab runs `before_script` and `script` in the same shell, but `after_script`
in a new one. Activate mise again there if it uses the tools.

## Other CI providers {#any-ci-provider}

On other providers, commit a wrapper script that downloads a pinned mise release
on first use, then call it for every mise command. The runner needs `bash`,
`curl`, CA certificates, `tar`, and either `sha256sum` or `shasum` to download,
verify and extract mise.

### Generate the wrapper {#bootstrapping}

Generate it locally with
[`mise generate install-script`](/cli/generate/install-script.html):

```sh
mise generate install-script --localize --write
```

This writes `bin/mise`. Commit it and add `.mise/` to `.gitignore`. The
localized wrapper keeps its mise binary, installed tools, cache and state under
`.mise/`, trusts the project's config files and ignores the user's global
config. Add `--windows` to also write `bin/mise.cmd` for Windows runners and
contributors; it requires `--write`.

This makes `./bin/mise` a setup of its own, so you can run the same command
locally to reproduce a job without your global tools or config getting in the
way. The `mise` in your shell does not switch to the wrapper's version or see
the tools it installed. To ask everyone who works on the project for a recent
enough mise, set [`min_version`](/configuration.html#minimum-mise-version)
instead.

The wrapper still uses system config in `/etc/mise`, tools installed
[system-wide](/directories.html#system-installs-and-shims), and mise variables from your environment.
Unset `MISE_GLOBAL_CONFIG_FILE` and `MISE_INSTALLS_DIR` before you run it, if you
set them: the first makes it load that global config, and the second makes it
share an installs directory with your own mise.

Run the wrapper for both installing and running, so that both use those
directories. This example assumes a Node.js project with a committed
`package-lock.json` and a `test` script:

```sh
set -eu
./bin/mise install
./bin/mise exec -- npm ci
./bin/mise exec -- npm test
```

Use `./bin/mise install --locked` when the repository has a lockfile. On
Windows runners, run `.\bin\mise.cmd` instead.

The wrapper pins the mise release that `mise self-update` would select when you
generate it (the newest stable release older than
[`self_update.minimum_release_age`](/configuration/settings.html#self_update.minimum_release_age),
24h by default), or the release passed with `--version`. Regenerate and commit
the wrapper to move to a newer release, or set `MISE_VERSION` when running it.
`MISE_INSTALL_PATH` overrides where it keeps the binary.

Without `--localize`, the wrapper uses the normal mise directories and global
config, and keeps its binary under the data directory's `bootstrap/`
subdirectory. On a machine that also has a newer mise, the pinned release then
[shares config and state with it](/configuration.html#no-exact-mise-version), so
prefer `--localize` for a wrapper people also run locally.

If jobs install tools from private GitHub repositories or hit API rate limits,
give mise a token; see [GitHub tokens](/dev-tools/github-tokens.html).

## Xcode Cloud {#xcode-cloud}

Use an Xcode Cloud
[post-clone script](https://developer.apple.com/documentation/xcode/writing-custom-build-scripts)
at `ci_scripts/ci_post_clone.sh` to install and run tools before the build.
Commit the [generated wrapper](#bootstrapping) at `bin/mise`. This example
assumes SwiftLint is declared in the repository's `mise.toml`:

```sh
#!/bin/sh
set -eu
cd "$CI_PRIMARY_REPOSITORY_PATH"
./bin/mise install
./bin/mise exec -- swiftlint lint
```

Make the script executable before committing it. Environment changes in this
script do not reach later build phases, so use `mise exec` in any other phase
that needs mise tools. For local Xcode builds, see
[Editors and IDEs](/ide-integration.html#xcode).

## Caching {#caching}

Cache installed tools to avoid downloading them on every job. Cache
`$MISE_DATA_DIR/installs` (by default `~/.local/share/mise/installs`) and
`$MISE_CACHE_DIR`; with a localized wrapper these are `.mise/installs` and
`.mise/cache`. Include the runner's OS and architecture, `mise.toml` and the
lockfile in the cache key, and use separate caches for jobs that use different
[config environments](/configuration/environments.html) or install options.

Still run `mise install` after restoring a cache: it installs anything missing,
and the job must also succeed with an empty cache. `mise install` counts a
cached version list as stale after the tool's
[`minimum_release_age`](/configuration/settings.html#minimum_release_age)
less an hour (23 hours by default, never less than 1 hour; see
[When mise refreshes version lists](/cache-behavior.html#version-list-refresh)),
so a restored cache does not save version lookups the way a lockfile does. See
[Directories](/directories.html) for where mise keeps installs and metadata.

## Trust and untrusted branches {#safe-mode}

When mise [detects a CI environment](/security.html#ci-and-yes), it trusts every config file without
prompting unless [paranoid mode](/paranoid.html) is on, so tasks, hooks and
`[env]` from the checked-out branch run normally. A job that reads branches you
did not write while holding secrets, such as a bot that resolves versions from
pull requests, should set `MISE_SAFE=1` so project config cannot run code or
inject environment variables:

```sh
MISE_SAFE=1 mise lock --bump --dry-run --json
```

Remove `--dry-run` when the bot should update `mise.lock`. Safe mode refuses
tasks, template `exec()` and plugin installation, ignores project environment
variables and settings, and skips hooks. Some backends need to run code and
cannot resolve versions in this mode. Operator-owned global config still
applies. See [Safe mode](/security.html#safe-mode) for the full list and the
backend restrictions.
