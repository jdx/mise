---
description: "Install and upgrade Windows packages with WinGet from mise.toml, including version pins."
---

# WinGet packages (winget)

The `winget` manager installs and upgrades Windows packages with the Windows
Package Manager, `winget`.

```toml
[bootstrap.packages]
"winget:BurntSushi.ripgrep.MSVC" = "latest"
"winget:Microsoft.PowerToys" = "0.101.0"
"winget:Git.Git" = { scope = "machine" }
```

```sh
mise bootstrap packages apply --manager winget --dry-run
mise bootstrap packages apply --manager winget
```

## Prerequisites

The manager is available on Windows when `winget.exe` is on `PATH`. On other
machines, `winget:` entries show as
[`skipped`](/bootstrap/packages/#choose-platforms), so one config can hold
packages for several platforms.

Installs and upgrades run silently with interaction disabled, and mise accepts
the package and source agreements that WinGet presents. An installer may still
ask for elevation through a UAC prompt. mise does not bypass UAC or elevate
WinGet itself, and it reports WinGet failures unchanged.

[`mise bootstrap remote`](/bootstrap/remote.html) needs a POSIX shell on the
target and cannot drive a native Windows host, so run `mise bootstrap` on the
Windows machine itself. For Scoop apps, use the
[`scoop`](/bootstrap/packages/scoop.html) manager. For Chocolatey packages, use the
[`choco`](/bootstrap/packages/choco.html) manager.

## Package names

Use the package ID that `winget search` shows, not its display name. mise
passes the ID with `--id` and `--exact`, so it never accepts a fuzzy match.
WinGet IDs are case-insensitive; spell each ID the same way everywhere to avoid
[conflicting declarations](/bootstrap/packages/#semantics).

## Version pins

mise passes a pin to WinGet as `--version` for both `apply` and `upgrade`. It
must match WinGet's version string exactly. Run
`winget show --id Microsoft.PowerToys --versions` to list the available
versions. A `"latest"` entry is satisfied by any installed version; use
`upgrade` to move it to the newest.

## Scope

Some packages can be installed for the current user or for the whole machine.
Without `scope`, WinGet chooses, and mise accepts the package from either one.
Set `scope` to `"user"` or `"machine"` to decide it:

```toml
[bootstrap.packages]
"winget:Microsoft.PowerShell" = { scope = "machine" }
```

mise then also passes the scope to `winget list`, so a package installed only in
the other scope counts as missing. mise does not remove that other copy. WinGet
refuses a scope that the package has no installer for. Most machine-wide
installers need administrator rights, and some versions of WinGet also need them
for `winget list --scope machine`. When WinGet refuses that query, mise compares
the packages installed in any scope with those installed for the user instead, so
`status` works without administrator rights.

## Installer type

A package can offer several types of installer, such as an MSI and an MSIX. Set
`installer_type` to use a particular one:

```toml
[bootstrap.packages]
"winget:Microsoft.PowerShell" = { installer_type = "wix" }
```

`winget show --id Microsoft.PowerShell --installer-type wix` shows whether the
package has one. The types are `appx`, `burn`, `exe`, `font`, `inno`, `msi`,
`msix`, `msstore`, `nullsoft`, `portable`, `wix`, and `zip`. The type only
decides what mise installs: a package that is already installed from another type
of installer stays as it is.

## Installer arguments

`override` is handed to the package's own installer. The Visual Studio Build
Tools, for example, install no compiler unless the installer is told which
workloads to add:

```toml
[bootstrap.packages."winget:Microsoft.VisualStudio.2022.BuildTools"]
override = "--quiet --wait --norestart --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
```

It replaces every argument WinGet would pass, including the ones that keep the
installer silent, so include those yourself. An installer that opens a window
waits for someone to answer it.

mise cannot tell which arguments a package was installed with. Changing
`override` affects the next install or upgrade, not a package that is already
installed. Do not put a password or license key in it: the arguments are printed
by `--dry-run` and visible to other programs while the installer runs.

## What mise runs

| Operation             | Command                                                             |
| --------------------- | ------------------------------------------------------------------- |
| Check installed state | `winget list --id <id> --exact [--scope <scope>]`                   |
| Install               | `winget install --id <id> --exact [--version <pin>] --silent ...`   |
| `apply --update`      | `winget source update` first                                        |
| Upgrade               | `winget source update`, then `winget upgrade --id <id> --exact ...` |

mise runs WinGet once per package. Installs and upgrades also get `--scope`,
`--installer-type`, and `--override` for the options that the entry sets. An
entry with a value that WinGet does not accept, such as a misspelled scope, is
skipped with a warning. If you name that package on the command line, the command
fails instead.

## Packages installed on every run

mise asks `winget list` whether a package is installed. Some installers do not
register with Windows, so WinGet never lists their package, and every
`mise bootstrap packages apply` installs it again. NASM (`NASM.NASM`) is one of
them. Others register under a version that differs from WinGet's, which has the
same effect on a pinned entry. mise warns after the install when it sees either.

Scoop and Chocolatey keep their own records of what they installed. If one of
them has the package, use it instead:

```toml
[bootstrap.packages]
"scoop:nasm" = "latest"
```

For a pinned entry, pin the version that `winget list` shows if WinGet offers
it, or use `"latest"`. If you set `scope`, the installer may have ignored it:
run `winget list --id <id> --exact` to see whether the package is installed in
the other one.

## Remove packages

mise does not support `state = "absent"`, `import`, or `prune` for WinGet
packages. Deleting an entry leaves the package installed; run
`winget uninstall` yourself.
