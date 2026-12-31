---
description: "Install Homebrew formulae into the standard Homebrew prefix, with or without Homebrew installed."
---

# Homebrew formulae (brew)

The `brew` manager installs [Homebrew](https://brew.sh) formulae into the
standard Homebrew prefix. mise downloads and installs them itself, so Homebrew
does not need to be installed, and an existing Homebrew installation sees and
manages what mise installs. For apps and fonts, use
[`brew-cask`](/bootstrap/packages/brew-cask.html).

```toml
[bootstrap.packages]
"brew:postgresql@17" = "latest"
"brew:ffmpeg" = "latest"
"brew:imagemagick" = "latest"
```

```sh
mise bootstrap packages apply --manager brew --dry-run
mise bootstrap packages apply --manager brew
```

The dry run lists each formula it would install, dependencies first, and any
sudo command needed to create the prefix. mise installs each formula's runtime
dependencies with it.

For a batch of formulae, the progress bar counts finished installs, including
dependencies. Individual downloads can run in parallel. In plain text logs,
each completed formula shows the count so far, for example `[3/12]`.

Homebrew can change what a formula depends on without releasing a new version.
For a core formula that is already installed, mise follows the dependencies its
install receipt records, as Homebrew does, so a newly added one is installed when
the formula itself is next upgraded.

## Supported platforms

| Platform               | Prefix                       |
| ---------------------- | ---------------------------- |
| macOS on Apple Silicon | `/opt/homebrew`              |
| Linux x86_64           | `/home/linuxbrew/.linuxbrew` |
| Linux arm64            | `/home/linuxbrew/.linuxbrew` |

The `brew` manager is unavailable on Intel Macs, where its entries are skipped.
[`brew-cask`](/bootstrap/packages/brew-cask.html#supported-platforms) does run
there. Linux arm64 bottles exist for most, but not all, of homebrew/core; mise
builds the rest [from source](#source-formulae).

## The prefix and PATH {#the-prefix}

If the prefix does not exist, mise creates it with Homebrew's standard layout,
using sudo to create the directory and give it to your user. It then installs
formulae as that user, so run mise as the user who should own the prefix. When
running as root or before using sudo, mise checks ownership, symlinks, and
permissions on the prefix and its parent directories; see
[Prefix ownership and security](#prefix-ownership-and-security).

Linked commands go into `<prefix>/bin`. These packages get no mise shims, and
mise does not change the current shell's `PATH`, so add the directory in your
shell startup file:

::: code-group

```sh [macOS]
export PATH="/opt/homebrew/bin:$PATH"
```

```sh [Linux]
export PATH="/home/linuxbrew/.linuxbrew/bin:$PATH"
```

:::

Templates can read the prefix as <code v-pre>{{ system_brew_prefix }}</code>, so
one config works on both platforms:

```toml
[env]
PKG_CONFIG_PATH = "{{ system_brew_prefix }}/opt/mysql-client/lib/pkgconfig"
```

## Formula names

Use the formula name as Homebrew spells it, such as `brew:jq` or
`brew:openssl@3`. `brew:homebrew/core/jq` names the same formula. Formulae from
other taps use their fully-qualified name; see
[Third-party taps](#third-party-taps).

An alias such as `postgres`, or the old name of a renamed formula, installs the
canonical formula. Status cannot track the alias, so mise warns and prints the
canonical name to use instead.

## Version pins {#choose-a-formula-version}

Homebrew publishes bottles only for a formula's current version, so mise cannot
install an older one. To stay on a major version, declare a versioned formula
such as `"brew:postgresql@17" = "latest"`; the `@17` is part of the formula
name. If you put a version in the value, such as `"brew:jq" = "1.7"`, status
reports a `version mismatch` while another version is installed, and `apply`
and `upgrade` skip the entry with a warning.

## Upgrade {#upgrades}

`mise bootstrap packages upgrade --manager brew` installs the current bottle of
each configured formula whose installed version differs from Homebrew's API,
then repoints the links to it, as `brew upgrade` does.

### Old versions

Like `brew upgrade`, mise removes the version it replaced once the new one is
installed and linked. This also happens when `apply` upgrades an outdated
dependency. Older versions of that formula that mise installed earlier go at
the same time, and `opt` links for a formula's aliases and old names move to
the new version.

mise keeps a keg that is pinned or linked, a keg with a non-empty `.keepme`
file, `HEAD` kegs, the keg the running `mise` belongs to, and older kegs that
Homebrew installed (other than the one just replaced). If any formula in the
run fails, mise removes nothing; the replaced versions go the next time mise
installs a newer version of their formula.

To keep old versions, set `HOMEBREW_NO_INSTALL_CLEANUP=1` in your environment,
or list formulae in `HOMEBREW_NO_CLEANUP_FORMULAE` separated by commas.

## Third-party taps

Declare a formula from another tap with the fully-qualified name you would pass
to Homebrew:

```toml
[bootstrap.packages]
"brew:railwaycat/emacsmacport/emacs-mac" = "latest"
```

mise reads the tap's published API metadata when it has some. Otherwise it
reads the tap's Ruby definitions directly and builds those formulae
[from source](#source-formulae). Casks from a tap without API metadata are read
from the tap's Ruby definitions the same way and then installed as usual. A
definition that uses a Homebrew feature mise does not implement fails with an
error that names the feature.

Reading a Ruby definition needs Ruby 3 or newer. mise looks for one on `PATH`,
then one it installed, then one in the Homebrew prefix, such as the keg-only
`ruby` formula. The definition runs in a sandbox that cannot start other
programs or read your home directory, so mise passes over a Ruby that cannot
run there, such as an rbenv shim or a Ruby installed under `~`.

A Ruby in the prefix is used only when it and the directories leading to it
belong to root or to you (to you as well, under `sudo mise`) and no other user
can write to them, so no other account can swap in a program for mise to run.
Group write access is accepted only for root's group and, on macOS, `admin`,
the group Homebrew's installer gives the prefix. If none of those work,
applying installs Ruby through mise. A `--dry-run` installs nothing, so it
warns about each formula it could not plan and plans the rest.

When a tap no longer has a formula and its `tap_migrations.json` names the tap
it moved to, mise installs it from that tap, as `brew` does. For example,
`brew:cirruslabs/cli/tart` installs `openai/tools/tart`. The dry run shows the
move (`moved from cirruslabs/cli/tart`), applying warns until the config names
the new tap, and `mise bootstrap status` lists the installed formula as
`brew:cirruslabs/cli/tart (openai/tools/tart)`.

Status looks a formula up by the name in the config, so one that the move also
renamed reads as missing until the config names the new formula, as with an
alias. A formula the old tap already installed at the same version is kept
rather than installed again, and status shows the tap it came from. `prune`
keeps it while the config names the old tap.

mise looks for the tap at `https://github.com/<owner>/homebrew-<tap>.git`. For a
tap in a repository with another name, add its URL under
`[bootstrap.brew.taps]`. Only GitHub taps are supported.

```toml
[bootstrap.brew.taps]
"acme/tools" = "https://github.com/acme/tools.git"

[bootstrap.packages]
"brew:acme/tools/widget" = "latest"
"brew-cask:acme/tools/widget-app" = "latest"
```

A tap in a private repository needs
[GitHub credentials](/dev-tools/github-tokens.html): mise reads the tap through
the GitHub API with the token it is configured with. It downloads a release
asset from a private repository the same way when the formula names its own
download strategy for it.

[`mise bootstrap packages brew tap`](/cli/bootstrap/packages/brew/tap.html) and
[`untap`](/cli/bootstrap/packages/brew/untap.html) edit
`[bootstrap.brew.taps]` in your global config by default. Pass `--local` to
write the project's `mise.toml`, or `--path` for another file. Neither command
touches a Homebrew installation.

```sh
mise bootstrap packages brew tap railwaycat/emacsmacport
mise bootstrap packages brew tap acme/tools https://github.com/acme/tools.git --local
mise bootstrap packages brew untap acme/tools
```

## Caveats

When mise installs or upgrades a formula, it prints the setup notes ("caveats")
published with it, such as a directory to add to `PATH`. This includes the
formulae installed as dependencies. They are printed once, after the install;
a later run that finds the formula already installed does not repeat them. To
read them again, see the formula's page on
[formulae.brew.sh](https://formulae.brew.sh/).

mise shows the caveat text in Homebrew's JSON metadata. It does not show the
notes `brew` generates itself, such as those about keg-only formulae or
services, or the caveats of a tap formula that mise reads from its Ruby source.

## Keg-only formulae

Keg-only formulae, such as `openssl@3`, are not linked into `<prefix>/bin` or
`<prefix>/lib`. Point compilers and build flags at `<prefix>/opt/<formula>`
instead. As with Homebrew, a formula that is keg-only only because macOS
already provides it, such as `curl`, is linked normally on Linux.

### Locate an installed formula

[`mise bootstrap packages where`](/cli/bootstrap/packages/where.html) prints a
formula's `<prefix>/opt/<formula>` directory, which works for keg-only formulae
too. Append `/bin` to use its commands:

```sh
if package_root="$(mise bootstrap packages where brew:unzip)"; then
  export PATH="$package_root/bin:$PATH"
fi
```

The lookup works for formulae installed by mise or by Homebrew, with no
declaration needed. The `opt` path follows later upgrades. A library-only
formula has a root but may have no `bin` directory.

Use the canonical formula name. `brew:owner/tap/unzip` and
`brew:homebrew/core/unzip` both look up the installed `unzip`, without checking
which tap it came from, and aliases are not resolved. `where` does not look up
casks or packages from other managers.

If the formula is not installed or its `opt` link is broken, `where` prints
nothing on stdout, explains the problem on stderr, and exits nonzero. Install
it with `mise bootstrap packages apply brew:unzip`. `where` reads only the
prefix and ignores mise config files, so it works even when a `mise.toml` is
untrusted or invalid.

## Use alongside Homebrew {#coexistence-with-a-real-homebrew}

mise installs bottles into the Cellar the way Homebrew does and writes
Homebrew-compatible receipts, so `brew list`, `brew upgrade`, and
`brew uninstall` work on formulae mise installed. In the other direction, mise
reads the prefix directly, so formulae Homebrew installed count as installed.

mise never overwrites files in the prefix that it did not create. A link
conflict fails with a list of the conflicting files. If a configured formula's
`opt` link or linked-keg record is missing, status reports `needs repair`, and
`apply` restores the link without reinstalling the formula.

## Import and prune {#importing-and-pruning}

[`mise bootstrap packages import --manager brew`](/cli/bootstrap/packages/import.html)
records installed formulae in `[bootstrap.packages]`, much like
[`brew bundle dump`](https://docs.brew.sh/Brew-Bundle-and-Brewfile). By default
it imports formulae installed on request; `--all` adds their dependencies:

```toml
[bootstrap.packages]
"brew:ffmpeg" = "latest"
"brew:postgresql@17" = "latest"
```

Formulae from other taps are written with their fully-qualified names, and mise
adds a `[bootstrap.brew.taps]` entry for each tap. It uses the URL already in
your config, or else `https://github.com/<owner>/homebrew-<tap>.git`.

[`mise bootstrap packages prune --manager brew`](/cli/bootstrap/packages/prune.html)
is the explicit cleanup, similar to `brew bundle cleanup`. It removes linked
formulae that are neither declared nor needed by a declared formula or cask,
in the current configuration or any trusted config file mise tracks, including
formulae Homebrew installed. For each, it removes the keg, its `opt` link, and
its links in the prefix. It fails while a tracked config
[cannot be read](/bootstrap/packages/#import-and-prune):

```sh
mise bootstrap packages prune --manager brew --dry-run
mise bootstrap packages prune --manager brew
```

Deleting a `brew:` entry does not uninstall the formula until you prune.

## Formulae without a bottle {#source-formulae}

mise builds a formula from source when no bottle exists for your platform. It
installs a Ruby through mise (or uses the one you configured) to evaluate the
formula, downloads the formula and its source archive pinned to the checksums
in Homebrew's API, installs the build dependencies as bottles, and then runs
the formula's install steps against the prefix. The result gets a
Homebrew-compatible receipt, as a bottle does.

Source builds need the Xcode Command Line Tools on macOS, or gcc and make on
Linux. Set [`command_line_tools = true`](/bootstrap/command-line-tools.html) in
`[bootstrap.macos]` to have `mise bootstrap` install them first.
mise implements the commonly used parts of Homebrew's formula language, such as
configure, CMake, and Meson builds, resources, patches, and wrapper scripts such
as `write_exec_script`. A formula that uses something else, such as a patch on a
resource or a VCS download, fails with a `formula uses ...` error instead of
building it incorrectly.

Some formulae ask a question while they build, such as a `y/N` confirmation.
When mise runs in a terminal, a formula that reads stdin gets that terminal, and
its build output is printed there in full, without redaction. Without a terminal, as in CI, the
formula reads no answer and usually cancels the build. `--yes` does not answer a
formula's questions.

### Formula options {#formula-options}

Some tap formulae declare build options, which Homebrew takes as
`brew install --with-*` and `--without-*`. List them in `options`, without the
leading dashes:

```toml
[bootstrap.packages]
"brew:acme/tools/widget" = { options = ["with-extras"] }
```

An entry with options is always built from source, because bottles are built
with a formula's default options. Options apply to the formula the entry names,
including when another formula installs it as a dependency. They do not pass
on to that formula's own dependencies. An option the formula does not declare is
an error.

The options are recorded in the keg's receipt. When an installed formula was
built with a different set, `status` reports `options mismatch` and `apply`
rebuilds it, keeping the installed keg if the build fails. `upgrade` builds new
versions with the same options. Removing `options` from an entry leaves the
installed keg as it is until the next upgrade, which installs the default build.

## How mise installs a formula {#how-pouring-works}

For each formula, dependencies first, mise downloads the bottle from ghcr.io
and checks its sha256 against Homebrew's API, unpacks it into the Cellar,
rewrites Homebrew's placeholder paths, re-signs changed binaries on macOS,
writes a Homebrew-compatible receipt, and links the keg into the prefix.
Keg-only formulae get only the `opt` link. mise never runs `brew`.

A bottle may contain symlinks within its keg and into the prefix, such as
`../../../opt/<dependency>/lib`. mise refuses to install a bottle with a
symlink that points outside the prefix, or whose target has a `..` after a name
(such as `dep/x/../..`), since where that lands can change when another formula
is installed or upgraded.

Like `brew install`, mise copies the `etc` and `var` files a bottle ships into
the prefix. A file you already have there is never overwritten: the bottle's
copy is written beside it as `<file>.default`, unless `<file>.default` is a
symlink, which mise leaves alone. mise does not copy files through a symlink
below `etc` or `var`, and does not install a symlink from there that points
outside the prefix or has a `..` after a name; it skips each with a warning.

mise then runs the formula's declarative `post_install_steps` from the Homebrew
API, which is how `ca-certificates` builds `etc/ca-certificates/cert.pem` and
`openssl@4` links its `cert.pem` to it. mise implements the generic step types
(`symlink`, `copy`, `move`, `remove`, `mkdir_p`, `touch`, `write`,
`set_permissions`, `terminate_process`, and `run`). It skips tool-specific step
types, such as `compile_gsettings_schemas`, with a warning; run
`brew postinstall <formula>` if you have Homebrew and the formula needs it. A
failing step warns rather than failing the install, as in Homebrew.

## Prefix ownership and security

As root, mise refuses to install into or change a prefix when the prefix, a
directory above it, or one of its standard directories belongs to another user,
since that user could redirect root's writes. A standard directory that is a
symlink, such as a Cellar on another disk, is checked along with the
directories it leads to. The one exception is the user who ran `sudo mise`.
When run as your own user, mise makes the same checks before using sudo to
create the prefix or change its owner, trusting you instead of the `sudo mise`
user, so it refuses a bad setup before creating anything.

For the same reason, mise refuses a prefix when any of those directories is
world-writable (`chmod o+w`) without a sticky bit. A sticky bit (such as on
`/tmp`) prevents another user from renaming or removing an existing entry, but
does not protect a name that does not exist yet, such as a `/tmp/brew` prefix
mise is about to create, which another user could create first as a symlink.

After creating the missing prefix and standard directories, and before changing
their owner or writing a file, mise checks them again and refuses any link or
directory that appeared in the meantime. If that second check refuses after
sudo created directories, the error lists the paths that did not exist before
so you can inspect and remove them.

Group-writable directories are allowed because Homebrew's standard layout gives
an admin group write access; mise trusts members of that group as much as the
owner. This check reads only the owner and mode bits: access control lists
(ACLs) that grant write access to other users or groups are not checked, so
remove any such entries yourself. mise changes nothing in a refused prefix,
including lock files it cleans up otherwise.

## Troubleshooting

| Symptom                                   | What to do                                                                                                                |
| ----------------------------------------- | ------------------------------------------------------------------------------------------------------------------------- |
| Link conflict                             | Find out which program owns each listed file before you move or delete it. Running `apply` again does not overwrite them. |
| `formula uses ...` or unsupported feature | mise cannot build this formula. Install it with Homebrew, or remove the entry.                                            |
| Installed, but the command is not found   | Check that `<prefix>/bin` is on `PATH`, and whether the formula is [keg-only](#keg-only-formulae).                        |
| `options mismatch` in status              | Run `mise bootstrap packages apply` to [rebuild with the configured options](#formula-options).                           |
| `needs repair` in status                  | Run `mise bootstrap packages apply` to restore the formula's links.                                                       |

mise does not implement `brew services`.
