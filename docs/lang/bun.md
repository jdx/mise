---
description: "Install Bun with mise and select its version from mise.toml, .bun-version, or package.json."
---

# Bun

mise installs [Bun](https://bun.sh/) release binaries, including `bunx`, and
selects a version per project.

## Quick start

Already have Bun in `mise.toml`? [Review the checkout](/learn/join.html),
run `mise install` and check `mise ls --current bun`. Save `mise use`
for adding or changing the request.

Install Bun for the current project and check the selected executable:

```sh
mise use bun@1
mise exec -- bun --version
```

`mise use` writes `bun = "1"` to `mise.toml`. Commit that file so teammates get
the same version request, and use `mise use -g bun@1` for a personal default
outside projects.

Update Bun with [`mise upgrade bun`](/cli/upgrade.html). `bun upgrade` replaces
the binary inside mise's install directory without changing the version mise
recorded.

## Project checks in your editor and CI {#project-checks}

For a Bun project with `*.test.ts` files, use this `mise.toml` at the project root.

```toml
[tools]
bun = "1"

[tasks.test]
run = "bun test"
```

Run `mise run test` and check that the expected suite runs. In
[CI](/continuous-integration.html), install the same tools and project
dependencies before running that task. To check your [editor setup](/ide-integration.html#diagnose-an-editor-mismatch),
run `mise which bun` from the project root.

Check that your editor runs Bun for tests. An npm script can still launch Node through a shebang.

## Choosing a version

During normal project use, a [locked or installed match](/dev-tools/versions.html#how-requests-resolve)
can satisfy the request. On a fresh lookup,
`bun@1` selects the newest 1.x release, `bun@1.3.14` selects that release, and
`bun@latest` selects the newest release. List the available versions with
`mise ls-remote bun`. See [version requests](/dev-tools/versions.html) for the
full syntax.

## Version files

To read `.bun-version` and the version declarations in `package.json`,
enable version files for Bun.

```sh
mise settings add idiomatic_version_file_enable_tools bun
```

This changes your global config. Add `--local` to enable it in the project's
`mise.toml` instead, so teammates get the same behavior. See
[idiomatic version files](/dev-tools/versions.html#idiomatic-version-files).

For example, this `package.json` selects Bun 1.3.14:

```json [package.json]
{
  "devEngines": {
    "runtime": { "name": "bun", "version": "1.3.14" }
  }
}
```

mise reads `devEngines.runtime` first, then `devEngines.packageManager`, then
the top-level `packageManager` field (for example,
`"packageManager": "bun@1.3.14"`). Each `devEngines` entry can be an object or
an array; mise reads the first entry of an array. The `engines` compatibility
field is not used to select a version.

When a `packageManager` declaration for the same version carries a
Corepack-style checksum, such as `bun@1.3.14+sha224.…`, mise installs Bun from
the npm registry and verifies the package against that checksum. See
[package-manager versions](/lang/node.html#package-manager-versions-in-package-json)
for the declaration formats.

## Global packages

mise sets no Bun environment variables. `bun add -g` installs packages under
Bun's own global directory (`~/.bun`, or `$BUN_INSTALL`) and their executables
in `~/.bun/bin`. mise does not add that `bin` directory to `PATH`. To install a CLI that every project can use, add it
as a tool with the [npm backend](/dev-tools/backends/npm.html), for example
`mise use -g npm:prettier`.

## How mise installs Bun

mise downloads the release archive for your platform from
[Bun's GitHub releases](https://github.com/oven-sh/bun/releases) and runs
`bun -v` to check it. On x64 CPUs without AVX2, mise picks Bun's `baseline`
build. On musl systems such as Alpine, or with the [`libc`](/configuration/settings.html#libc)
setting set to `musl`, it picks the `musl` build. Windows on arm64 gets the
native build from Bun 1.3.10 on, and the x64 baseline build for older versions.

The archive is checked against the checksum Bun publishes in `SHASUMS256.txt`,
and [`mise lock`](/cli/lock.html) records that checksum for each platform. The
install fails if that file cannot be fetched or does not list the archive; only
a release that never published one installs unchecked, with a warning.

An installed plugin named `bun` takes precedence over the built-in
installer. If mise behaves differently from this page, check
[`mise plugins ls`](/cli/plugins/ls.html) and see
[selecting another implementation](/core-tools.html#selecting-another-implementation).

## Tool options

Bun has no Bun-specific options. Generic options such as `install_env`,
`postinstall` and `os` work as described in
[tool options](/dev-tools/tool-options.html). `install_env` reaches the `bun -v`
check and `postinstall` commands, not the download. To download through a
proxy, set `https_proxy` in the environment that runs mise (see the
[FAQ](/faq.html#how-do-i-use-mise-with-http-proxies)).
