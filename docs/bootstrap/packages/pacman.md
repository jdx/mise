---
description: "Install and remove Arch Linux packages with pacman from mise.toml."
---

# Arch Linux packages (pacman)

The `pacman` manager installs and removes packages on Arch Linux, Manjaro,
EndeavourOS, and other Arch-based distributions. It uses
[sudo](/bootstrap/packages/#sudo) when mise is not running as root. For AUR
packages, use [`aur`](/bootstrap/packages/aur.html).

```toml
[bootstrap.packages]
"pacman:openssl" = "latest"
"pacman:base-devel" = "latest"
"pacman:libreoffice-fresh" = { state = "absent" }
```

```sh
mise bootstrap packages apply --manager pacman --dry-run
mise bootstrap packages apply --manager pacman
```

## Prerequisites

The manager is available on Linux when `pacman` is on `PATH`. On other machines,
its entries show as [`skipped`](/bootstrap/packages/#choose-platforms). If
`/var/lib/pacman/sync` has no package databases (fresh containers), mise runs
`pacman -Sy` before installing.

## Package names

Use the package name as `pacman -S` takes it, from any configured
repository. An installed package that provides the requested name counts as
installed.

## Version pins

Arch repositories carry only the current version of each package, so mise
cannot install a pin. A pinned entry shows as `version mismatch` while another
version is installed, and `apply` skips it with a warning.

## What mise runs

| Operation                       | Command                                                           |
| ------------------------------- | ----------------------------------------------------------------- |
| Check installed state (no sudo) | `pacman -Q` and `pacman -T`                                       |
| Install                         | `pacman -S --noconfirm --needed -- <packages>`                    |
| `apply --update`                | `pacman -Sy` first                                                |
| Upgrade                         | `pacman -Sy`, then `pacman -S --noconfirm --needed -- <packages>` |
| Remove                          | `pacman -R --noconfirm -- <packages>`                             |

## Upgrade

`mise bootstrap packages upgrade` refreshes the package databases and upgrades
only the configured packages. That is a
[partial upgrade](https://wiki.archlinux.org/title/System_maintenance#Partial_upgrades_are_unsupported),
which Arch does not support. On an Arch system, run `sudo pacman -Syu` yourself
to keep everything current, and use `upgrade` only where you accept that risk.
Entries satisfied by a package that provides the name are skipped, so the
provider is not replaced.

## Remove packages

An entry with `state = "absent"` is removed with `pacman -R --noconfirm`. This
works for packages from any configured repository. mise does not cascade the
removal or remove orphaned dependencies, so pacman refuses to remove a package
that another installed package still needs.

## Prune undeclared packages {#prune}

Deleting a `pacman:` entry leaves the package installed.
[`mise bootstrap packages prune --manager pacman`](/cli/bootstrap/packages/prune.html)
removes every package from a pacman repository that nothing keeps, including
packages you installed yourself. Always preview it first:

```sh
mise bootstrap packages prune --manager pacman --dry-run
mise bootstrap packages prune --manager pacman
```

A package stays if any of these holds:

- the current config or a trusted config mise tracks declares it under `pacman:`
  or `aur:`, by package name, a name it provides, or group
- it is listed in a
  [`system_packages.pacman_keep_files`](/configuration/settings.html#system_packages.pacman_keep_files)
  file
- it is `base`, `pacman`, `sudo`, `mise`, `yay`, `paru`, or an installed kernel
- it is a foreign (AUR or locally built) package; prune those with
  [`--manager aur`](/bootstrap/packages/aur.html#prune)
- a package that stays depends on it, or lists it as an optional dependency

Prune `aur` first: repository packages that only a foreign package needed become
removable once it is gone.

mise does not know what else your system needs to boot or log in, such as a boot
loader, firmware, microcode or network tools. Declare those, or list them in a
keep file, before you confirm. `pacman -Qqen` prints the repository packages you
installed explicitly, which is a starting list.

Each config is read on its own, so a `state = "absent"` entry in one project does
not remove a package that another declares. Prune fails if a tracked config cannot
be read, for example because it is untrusted or does not parse. It also fails in
safe mode, which ignores what project configs declare.

Unlike `brew`, prune does not go ahead just because there is no terminal to ask
on: it then fails unless you pass `--yes` or the
[`yes`](/configuration/settings.html#yes) setting is on, as it is in CI. It removes everything in one `pacman -R`, which saves modified
configuration files as `.pacsave`.

On a distribution with its own package list, keep that list:

```toml
[settings]
system_packages.pacman_keep_files = ["/usr/share/omarchy/install/omarchy-base.packages"]
```
