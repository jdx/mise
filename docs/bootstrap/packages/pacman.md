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
`pacman -Sy` before installing, or `pacman -Syu` with
[full system upgrades](#full-upgrade).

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

### `apply --update` is a partial upgrade

`mise bootstrap packages apply --update` runs `pacman -Sy` and then installs the
missing packages. That is a
[partial upgrade](https://wiki.archlinux.org/title/System_maintenance#Partial_upgrades_are_unsupported),
which Arch does not support: a new package can need newer libraries than the
ones on the system. Turn on [full system upgrades](#full-upgrade) to avoid it.

## Full system upgrades {#full-upgrade}

```toml
[settings]
system_packages.pacman_full_upgrade = true
```

With
[`system_packages.pacman_full_upgrade`](/configuration/settings.html#system_packages.pacman_full_upgrade),
mise runs `pacman -Syu --noconfirm` everywhere it would otherwise run
`pacman -Sy`:

| Operation                     | Command                                                      |
| ----------------------------- | ------------------------------------------------------------ |
| `apply --update`              | `pacman -Syu --noconfirm`, then install the missing packages |
| `upgrade`                     | `pacman -Syu --noconfirm`                                    |
| `apply` with no databases yet | `pacman -Syu --noconfirm`, then install the missing packages |

It upgrades every repository package on the system, not only the configured
ones, and it runs at most once per mise run. Keep these in mind:

- In an attended run without `--yes`, mise asks before the system upgrade.
  Declining skips it, and the packages install without refreshing the databases
  (on a container with no databases yet, that install fails).
- `apply --update` runs it only when a package is missing. When everything is
  installed, mise runs nothing; use `upgrade` to upgrade the system.
- `upgrade` also upgrades the system only when at least one configured `pacman:`
  or `aur:` package is installed.
- `--noconfirm` takes pacman's default answer to every question. pacman stops
  when the upgrade needs a decision whose default is no, such as removing a
  conflicting package. Run `sudo pacman -Syu` yourself then.
- Packages in `IgnorePkg` are not upgraded.
- The upgrade is its own `sudo pacman` command. Where sudo allows only certain
  commands, a user permitted to run the AUR helper but not this one cannot
  upgrade; run the system upgrade yourself and leave the setting off.
- Bootstrapping from a repository can start a second mise process, which may run
  the upgrade again.
- [`aur:` packages](/bootstrap/packages/aur.html) get the same repository
  upgrade, but mise does not upgrade AUR packages you have not configured.

## Upgrade

Without [full system upgrades](#full-upgrade),
`mise bootstrap packages upgrade` refreshes the package databases and upgrades
only the configured packages. That is a
[partial upgrade](https://wiki.archlinux.org/title/System_maintenance#Partial_upgrades_are_unsupported),
which Arch does not support. Turn on the setting, or run `sudo pacman -Syu`
yourself to keep everything current, and use `upgrade` without it only where you
accept that risk.
Entries satisfied by a package that provides the name are skipped, so the
provider is not replaced.

## List available updates

[`mise bootstrap packages outdated`](/bootstrap/packages/#list-available-updates)
never refreshes pacman's databases: doing that without an upgrade is what leads
to partial upgrades. On its own it compares with the databases of your last
`pacman -Syu`, so it finds nothing after one. To see what has come out since,
install `pacman-contrib` and `fakeroot`. mise then asks `checkupdates`, which
syncs a private copy of the databases without root.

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
