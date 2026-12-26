---
description: "Install Deno with mise and select its version from mise.toml, .deno-version, or package.json."
---

# Deno

mise installs [Deno](https://deno.com/) release binaries and selects a version
per project.

## Quick start

Already have Deno in `mise.toml`? [Review the checkout](/learn/join.html),
run `mise install` and check `mise ls --current deno`. Save `mise use`
for adding or changing the request.

Install Deno for the current project and check the selected executable:

```sh
mise use deno@2
mise exec -- deno --version
```

`mise use` writes `deno = "2"` to `mise.toml`, which keeps the project on the
Deno 2 series. Use `mise use -g deno@2` for a personal default outside projects.

Update Deno with [`mise upgrade deno`](/cli/upgrade.html). `deno upgrade`
replaces the binary inside mise's install directory without changing the
version mise recorded.

## Project checks in your editor and CI {#project-checks}

For a Deno project with `*_test.ts` modules, use this `mise.toml` at the project root.

```toml
[tools]
deno = "2"

[tasks.test]
run = "deno test"
```

Run `mise run test` and check that the expected suite runs. In
[CI](/continuous-integration.html), install the same tools and project
dependencies before running that task. To check your [editor setup](/ide-integration.html#diagnose-an-editor-mismatch),
run `mise which deno` from the project root.

If the test needs permissions, grant only the required paths or hosts in the test command.

## Choosing a version

During normal project use, a [locked or installed match](/dev-tools/versions.html#how-requests-resolve)
can satisfy the request. On a fresh lookup,
`deno@2` selects the newest 2.x release, `deno@2.9.7` selects that release, and
`deno@latest` selects the newest release. List the available versions with
`mise ls-remote deno`. See [version requests](/dev-tools/versions.html) for the
full syntax.

## Version files

To read `.deno-version` and the `devEngines.runtime` field of
`package.json`,
enable version files for Deno:

```sh
mise settings add idiomatic_version_file_enable_tools deno
```

This changes your global config. Add `--local` to enable it in the project's
`mise.toml` instead, so teammates get the same behavior. See
[idiomatic version files](/dev-tools/versions.html#idiomatic-version-files).

For example, this `package.json` selects Deno 2.9.7:

```json [package.json]
{
  "devEngines": {
    "runtime": { "name": "deno", "version": "2.9.7" }
  }
}
```

mise reads `devEngines.runtime` when its `name` is `deno`. The field can be an
object or an array; mise reads the first entry of an array. The `engines`
compatibility field is not used to select a version.

## Global scripts and `DENO_INSTALL_ROOT`

mise sets `DENO_INSTALL_ROOT` to `<install>/.deno` and puts `<install>/.deno/bin`
on `PATH`, where `<install>` is the selected Deno version's install directory.
Scripts installed with `deno install -g` therefore belong to one Deno version
and are not on `PATH` after you switch versions. To share them across versions,
set the root and add its `bin` directory to `PATH`:

```toml [mise.toml]
[env]
DENO_INSTALL_ROOT = "{{env.HOME}}/.deno"
_.path = ["{{env.HOME}}/.deno/bin"]
```

A `DENO_INSTALL_ROOT` set in `[env]` takes precedence over the one mise sets.

## How mise installs Deno

mise lists Deno versions from its
[versions host](/configuration/settings.html#use_versions_host), or from
`deno.com/versions.json` when `use_versions_host` is off. It downloads the
release archive for your platform from `dl.deno.land` and runs `deno -V` to
check it. On Linux, mise installs the glibc builds that Deno publishes. The
archive is checked against the `.sha256sum` file published next to it, and
[`mise lock`](/cli/lock.html) records that checksum for each platform. The
install fails if that file cannot be fetched or holds no checksum; only a
release that never published one installs unchecked, with a warning.

An installed plugin named `deno` takes precedence over the built-in
installer. If mise behaves differently from this page, check
[`mise plugins ls`](/cli/plugins/ls.html) and see
[selecting another implementation](/core-tools.html#selecting-another-implementation).

## Tool options

Deno has no Deno-specific options. Generic options such as `install_env`,
`postinstall` and `os` work as described in
[tool options](/dev-tools/tool-options.html). `install_env` reaches the `deno -V`
check and `postinstall` commands, not the download. To download through a
proxy, set `https_proxy` in the environment that runs mise (see the
[FAQ](/faq.html#how-do-i-use-mise-with-http-proxies)).
