---
description: "Install and upgrade Alpine Linux packages with apk from mise.toml, including version pins and rootless elevation behavior."
---

# Alpine packages (apk)

The `apk` manager installs and upgrades packages on Alpine Linux and other
apk-based distributions (such as Wolfi) with `apk`. When mise runs as root, as
in most Alpine containers, it runs `apk` directly; otherwise it elevates with
`sudo` (falling back to `run0` or `doas`, see
[Root privileges and sudo](/bootstrap/packages/#sudo)).

```toml
[bootstrap.packages]
"apk:build-base" = "latest"
"apk:git" = "latest"
"apk:zlib-dev" = "1.3.1-r2" # version pin
```

```sh
mise bootstrap packages status
mise bootstrap packages apply --manager apk --dry-run
mise bootstrap packages apply --manager apk
```

## Prerequisites

The manager is available on Linux when `apk` is on `PATH`. On other machines,
its entries show as [`skipped`](/bootstrap/packages/#choose-platforms).

mise does not modify `/etc/apk/repositories` or enable the `community` or `edge`
repositories. Enable any extra repositories on the host first (or manage
`/etc/apk/repositories` separately through
[system files](/bootstrap/files.html)) before declaring packages from them.

On Alpine containers running as a non-root user without `sudo`, install `doas`
or configure
[`system_packages.elevate_with`](/configuration/settings.html#system_packages.elevate_with)
so mise can elevate `apk` commands.

## Package names

Use the exact case-sensitive package name as `apk add` takes it, such as
`build-base` or `zlib-dev`. Run `apk search <name>` to find a package. mise
checks installed state with `apk info -e -v`, which looks up exact package
names rather than virtual provides.

## Version pins

mise passes a pinned version to `apk` as `name=version` and checks the
installed version with exact string equality. An entry installed at a different
version reports `version mismatch` in `mise bootstrap packages status`, and
`apply` runs `apk add -- name=version` to install the pinned release.

The `1.3.1-r2` pin above is only an example. Run `apk policy zlib-dev` on the
target machine to list the versions its enabled repositories offer. A pin
cannot install a version that is no longer present in those repositories, and
mise does not add older Alpine repositories.

## What mise runs

| Operation                       | Command                                                |
| ------------------------------- | ------------------------------------------------------ |
| Check installed state (no sudo) | `apk info -e -v <packages>`                            |
| Install                         | `apk add -- <packages>`                                |
| `apply --update`                | `apk add --update-cache -- <packages>`                 |
| Upgrade                         | `apk upgrade --available --update-cache -- <packages>` |

`apk info -e -v` exits non-zero when any requested package is missing while
still printing the versions of installed packages. mise parses stdout for the
installed packages and fails only when stderr contains an error other than
`not found`.

Without `--update`, `apk add` uses the local repository index cache. In a fresh
Alpine container whose `/var/cache/apk` index has not been populated yet, pass
`--update` (or run `apk update` first).

## Upgrade

`mise bootstrap packages upgrade --manager apk` refreshes the repository index
and runs `apk upgrade --available --update-cache` on the configured `apk:`
packages that are already installed. Missing packages are skipped with a
warning; run `apply` to install them.

Pinned entries are passed as `name=version`, so `apk` keeps or moves them to
the pinned version if it is available in the enabled repositories.

## Remove, import, and prune {#remove-packages}

`apk` does not support declarative removal (`state = "absent"`), `import`, or
`prune`:

- Declaring `"apk:<name>" = { state = "absent" }` reports
  `unexpectedly installed` in `mise bootstrap packages status`, skips the entry
  with a warning during a whole-config `apply`, and fails when scoped with
  `--manager apk`.
- Deleting an entry from `mise.toml` leaves the package installed; run
  `apk del <package>` yourself.
- Neither `mise bootstrap packages import` nor `mise bootstrap packages prune`
  supports `apk`.

## OCI images

[`mise oci`](/dev-tools/mise-oci.html) also reads `apk:` entries from
`[bootstrap.packages]` when building images on top of an Alpine or Wolfi base
image. This requires a Linux host with `apk` on `PATH` and mise running as root;
OCI builds do not elevate through `sudo` or `doas`. Do not mix `apk:` and `apt:`
entries in the same OCI image configuration.
