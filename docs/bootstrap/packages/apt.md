---
description: "Install and remove Debian, Ubuntu and Termux packages with apt-get from mise.toml, including version pins, and manage apt sources on Debian and Ubuntu."
---

# Debian and Ubuntu packages (apt)

The `apt` manager installs and removes packages on Debian, Ubuntu, and other
Debian-based distributions with `apt-get`. It checks installed state with `dpkg-query` and
uses [sudo](/bootstrap/packages/#sudo) when mise is not running as root. It also
works in [Termux](#termux) on Android, without sudo.

```toml
[bootstrap.packages]
"apt:libssl-dev" = "latest"
"apt:curl" = "8.5.0-2ubuntu10" # version pin
"apt:gcc:arm64" = "latest"     # architecture qualifier
"apt:telnet" = { state = "absent" }
```

```sh
mise bootstrap packages apply --manager apt --dry-run
mise bootstrap packages apply --manager apt
```

## Prerequisites

The manager is available on Linux and Android when `apt-get` is on `PATH`. On other
machines, its entries show as
[`skipped`](/bootstrap/packages/#choose-platforms).

mise sets `DEBIAN_FRONTEND=noninteractive`, so debconf questions take their
defaults. A maintainer script that reads from the terminal directly can still
prompt.

## Termux on Android {#termux}

In Termux, mise runs `apt-get` as your user: Termux's apt refuses to run as
root, so mise never puts `sudo` or
[`system_packages.elevate_with`](/configuration/settings.html#system_packages.elevate_with)
in front of it. Installing, upgrading, removing and pruning work as on Linux.

Termux has its own repositories, and some packages have other names there. In a
config shared with Linux machines, use `os` for those. Android is `android`, and
`linux` does not include it:

```toml
[bootstrap.packages]
"apt:ripgrep" = "latest"
"apt:libssl-dev" = { os = "linux" }
"apt:openssl" = { os = "android" }
```

mise skips [`[bootstrap.apt.sources]`](#sources) on Android, because the
packages in Debian and Ubuntu repositories do not run in Termux. A tool's
[system dependencies](/configuration/settings.html#system_deps) are not installed
with apt there either, because tools name them as Debian does.

## Package names

Use the package name as `apt-get install` takes it. Append `:<arch>` to select
an architecture, as in `gcc:arm64`. The machine's dpkg architectures and apt
sources must already provide that architecture; the declaration does not enable
multiarch. To install from another repository, declare it in
[`[bootstrap.apt.sources]`](#sources).

## Repositories and PPAs {#sources}

Declare extra repositories in `[bootstrap.apt.sources]`. mise adds them before
it installs or upgrades `apt:` packages, so a package can come from a vendor's
repository or a newer release can come from a PPA:

```toml
[bootstrap.apt.sources]
git-core = { ppa = "git-core/ppa" }
fish = { ppa = "fish-shell/release-4" }

[bootstrap.apt.sources.docker]
uris = "https://download.docker.com/linux/ubuntu"
components = "stable"
key = "https://download.docker.com/linux/ubuntu/gpg"
fingerprint = "9DC8 5822 9FC7 DD38 854A E2D8 8D81 803C 0EBF CD88"

[bootstrap.packages]
"apt:git" = "latest"
"apt:fish" = "latest"
"apt:docker-ce-cli" = "latest"
```

For each source, mise writes `/etc/apt/sources.list.d/mise-<name>.sources`
with the signing key embedded in its `Signed-By` field, so apt trusts the key
only for that repository and deleting the file removes both. Inline keys need
apt 2.4 or newer (Ubuntu 22.04, Debian 12). Names may contain letters, digits,
`_`, `-`, and `.`, and cannot start with `.`.

When it adds or changes a source, mise runs `apt-get update` once before
installing. In an interactive terminal, mise asks before it adds or changes any
source unless you pass `--yes`, as it does before installing packages. If apt could not fetch a source's lists,
mise warns and runs `apt-get update` again on the next apply.

When a tool's [system dependencies](/configuration/settings.html#system_deps)
are installed automatically, mise adds declared sources only when it will not
ask first. A prompted install uses the sources `mise bootstrap` already added.

### PPAs

A `ppa` entry takes the PPA as `owner/archive`, with or without the `ppa:`
prefix. mise derives the rest from the PPA, so the entry cannot also set `uris`,
`suites`, `components`, `architectures`, or `key`. mise reads the PPA's signing
key fingerprint from Launchpad and downloads that key from
`keyserver.ubuntu.com`. Add `fingerprint` (a single one) to pin the key and skip
the Launchpad lookup. Without one, mise downloads the key again whenever the
entry's source changes, such as when it points at another PPA.

PPAs are built for Ubuntu releases, so mise adds them only on Ubuntu and on
distributions that set `UBUNTU_CODENAME` in `/etc/os-release`, such as Linux
Mint. On other releases it skips them, so the same config also works on Debian.

### Other repositories

Any other repository needs `uris`, `key`, and `fingerprint`:

| Field           | Value                                                                                                                   |
| --------------- | ----------------------------------------------------------------------------------------------------------------------- |
| `uris`          | The repository URL, as the vendor's install instructions give it                                                        |
| `suites`        | Defaults to the release codename, such as `noble`; on Ubuntu derivatives such as Linux Mint, the Ubuntu base's codename |
| `components`    | Defaults to `main`, or to none when `suites` is a path ending in `/`                                                    |
| `architectures` | Optional, such as `amd64`, for a repository that publishes only some architectures                                      |
| `key`           | An http(s) URL of the signing key, ASCII-armored or binary                                                              |
| `fingerprint`   | The key's full fingerprint, or a list of them; spaces are ignored                                                       |

mise keeps only the keys whose fingerprints you declared from what it
downloads, and fails if one is missing. Once a matching key is in the source
file, mise leaves it alone and does not download it again. If the key changes or
no longer matches, the next apply replaces it.

To install a repository definition that mise should not generate, write it with
[`[bootstrap.files]`](/bootstrap/files.html#files-before-packages) instead.

### Packages installed from another source

A declared source also replaces a package that was already installed from
somewhere else. If an image ships Ubuntu's `git` and you declare the `git-core`
PPA, `mise bootstrap` installs the PPA's `git`, and status shows the old one as
`version mismatch` until it does. A version pin or an architecture-qualified
name opts a package out.

mise records in its state directory which packages it has seen installed from a
declared source, so each package moves once per source. The record belongs to
the user running mise, so running both `mise` and `sudo mise` can move a package
one more time. A later upload to the same source is left to
`mise bootstrap packages upgrade`, as for any `latest` package. A dry run on a
machine that does not have the source yet cannot show the move, because apt has
no package lists for the source until it is added.

### Remove a source

Deleting an entry leaves its file in place, so a source another config still
needs is never removed by accident. To remove one, keep its name and set
`state = "absent"`:

```toml
[bootstrap.apt.sources]
tailscale = { state = "absent" }

[bootstrap.packages]
"apt:tailscale" = { state = "absent" }
```

`apply` deletes `/etc/apt/sources.list.d/mise-<name>.sources`, which holds the
signing key as well, and the separate `/etc/apt/keyrings/mise-<name>.gpg`
keyring that early development builds wrote, if one is there. apt stops reading
the source as soon as its file is gone; mise then runs `apt-get update` to clear
the package lists apt kept for it. The entry's other fields may
stay; mise ignores them. A file at that path that mise did not write, one whose
first line is not the comment mise puts there, is left in place with a warning.
`--dry-run` lists the files it would delete, and in an interactive terminal mise
asks first unless you pass `--yes`, as it does for added sources. An absent source is removed even when the
config declares no `apt:` packages. A run for named packages, such as
`mise bootstrap packages apply apt:curl`, adds sources but removes none, and so
do `mise bootstrap packages upgrade`, `mise bootstrap packages use` and a tool's
[system dependencies](/configuration/settings.html#system_deps).

Removing a source does not remove the packages installed from it. Declare them
absent too, as above. mise removes sources before packages, so if it refuses to
remove one of those packages because something else depends on it, the package
stays installed without the source it updates from until you resolve that.

## Version pins

mise passes a pin to apt as `name=version`. Versions are specific to a
distribution release, so the `8.5.0-2ubuntu10` pin above is only an example.
Run `apt-cache policy curl` on the target to see the candidates, and pin one
that its sources offer. mise cannot install a version your apt sources no
longer carry.

## Package lists {#metadata-refresh}

mise runs `apt-get update` before installing when `/var/lib/apt/lists` (under
`$PREFIX` in Termux) holds no package lists (fresh containers), or when a simulated install
(`apt-get --simulate`, which needs no root) fails against the current lists,
for example because of a package or pinned version the lists do not contain. If
the simulation succeeds, mise installs without refreshing. To force a refresh
anyway:

```sh
mise bootstrap packages apply --update
```

## What mise runs

| Operation                       | Command                                                                                       |
| ------------------------------- | --------------------------------------------------------------------------------------------- |
| Check installed state (no sudo) | `dpkg-query -W <packages>`                                                                    |
| Install                         | `apt-get install -y -- <packages>`, after `apt-get update` when needed                        |
| `apply --update`                | `apt-get update` first                                                                        |
| Add or change a source          | `install -m 0644 /dev/stdin <file>`, then `apt-get update`                                    |
| Upgrade                         | `apt-get update`, then `apt-get install -y --only-upgrade -- <packages>`                      |
| Remove (`state = "absent"`)     | `apt-get -y -o APT::Get::AutomaticRemove=false -o APT::Get::Purge=false remove -- <packages>` |
| Remove a source                 | `rm -f -- <file>`, then `apt-get update`                                                      |

`upgrade` acts only on configured packages that are installed. apt still
installs any new dependencies the upgrades need.

## Prune undeclared packages {#prune}

[`mise bootstrap packages prune --manager apt`](/cli/bootstrap/packages/prune.html)
removes every package that is neither declared nor needed by a package that
stays, including packages you installed yourself. Always preview it first; on a
desktop install turned into a server, the list can run to hundreds of packages:

```sh
mise bootstrap packages prune --manager apt --dry-run
mise bootstrap packages prune --manager apt
```

apt decides what is needed, as in `apt autoremove` with only your declared
packages marked as manually installed. A package stays if any of these holds:

- the current config or a trusted config mise tracks declares it under `apt:`, by
  package name or a name it provides
- a package that stays depends on, recommends or suggests it, as far as apt's
  `autoremove` settings count those
- apt protects it: essential and `required` priority packages, and
  `APT::NeverAutoRemove` matches
- it is `apt`, `sudo`, `mise`, or a `linux-image-*` or `linux-headers-*` package

mise simulates this against a temporary copy of apt's state, so a preview changes
nothing and needs no root. Removal is one `apt-get remove` of the listed
packages, which keeps their configuration files. mise does not change which
packages apt considers manually installed.

mise does not know what else your system needs to boot or log in, such as a boot
loader, firmware or network tools. Declare those before you confirm.
`apt-mark showmanual` prints a starting list.

Each config is read on its own, so a `state = "absent"` entry in one project does
not remove a package that another declares. Prune fails if a tracked config cannot
be read, for example because it is untrusted or does not parse, and in safe mode.
With no terminal to ask on, it fails unless you pass `--yes` or the
[`yes`](/configuration/settings.html#yes) setting is on, as it is in CI.

## Remove packages

Set `state = "absent"` to remove a package:

```toml
[bootstrap.packages]
"apt:telnet" = { state = "absent" }
```

`status` and `plan` show an installed absent package as
`unexpectedly installed`, and `apply` removes it with `apt-get remove`. This
keeps the package's configuration files, as `prune` does; dpkg then lists the
package as `rc`, which mise counts as absent. To delete those files as well,
run `sudo apt-get purge <package>` yourself. mise also does not remove the
dependencies the package pulled in; `apt-get autoremove` does.

apt removes every package that depends on one it removes, and `-y` would let it
do so without asking. mise simulates the removal first (`apt-get --simulate`,
which needs no root). If apt would remove anything you did not declare absent,
mise removes nothing for apt and names those packages, so you can declare them
absent as well or remove them yourself. Essential packages are refused by apt
itself. `--dry-run` runs the same simulation and prints the `apt-get remove`
command.

Deleting an entry leaves the package installed.
