---
description: "Install Homebrew casks, such as macOS apps and fonts, from mise.toml without installing Homebrew."
---

# Homebrew casks (brew-cask)

The `brew-cask` manager installs Homebrew casks, mostly macOS apps and fonts,
without Homebrew. mise reads each cask from Homebrew's API, downloads its
artifact, checks the sha256 when the cask provides one, and installs app
bundles into `/Applications`.

When several casks need installing, mise downloads and unpacks up to
[`jobs`](/configuration/settings.html#jobs) of them at once, then installs them
one at a time. The unpacked copies sit in mise's cache until their turn, so a
large batch needs disk space for all of them. Set `jobs = 1` to download and
unpack each cask only as it is installed.

```toml
[bootstrap.packages]
"brew-cask:firefox" = "latest"
"brew-cask:visual-studio-code" = "latest"
"brew-cask:font-jetbrains-mono" = { os = ["linux", "macos"] }
```

```sh
mise bootstrap packages apply --manager brew-cask --dry-run
mise bootstrap packages apply --manager brew-cask
```

For a vendor download that has no cask, or an app cask to install when the
Homebrew prefix belongs to another user, use
[`macos-app`](/bootstrap/packages/macos-app.html). For command-line formulae,
use [`brew`](/bootstrap/packages/brew.html).

## Supported platforms

`brew-cask` runs on macOS on Apple Silicon and Intel. mise records casks under
`/opt/homebrew/Caskroom` on both. On an Intel Mac, that is not the
`/usr/local/Caskroom` of an Intel Homebrew installation, so casks that Homebrew
installed there are not detected. Casks that depend on formulae need Apple
Silicon, because the `brew` manager installs only Apple Silicon bottles on
macOS.

### Casks that need another macOS or processor {#requirements}

A cask can name the macOS releases and the processors it runs on. mise checks
both before it downloads, installs or replaces the cask, against the version of the cask
that Homebrew publishes for your macOS release:

- **Not installed yet:** `apply` warns that the cask needs, for example, macOS 27
  or later, skips it, and installs the other packages. `status` shows it as
  `skipped` with the reason. Naming the cask on the command line, as in
  `mise bootstrap packages apply brew-cask:omniwm`, fails instead.
- **Installed, and only the new version needs more:** `upgrade` keeps the
  installed version, says why, and goes on with the other packages.
  `outdated` lists the cask as `held`, and `status` adds the reason to it.

With `--json`, the explanation is in the `reason` field. A cask that depends on
another cask that cannot be installed here is treated the same way.

Homebrew publishes an older version of some casks for older macOS releases, and
mise installs that one. It does not look for any other older version. If a cask
states a requirement in a form that mise does not understand, or mise cannot find
out your macOS version, it treats the requirement as not met.

### Linux font casks

On Linux, `brew-cask` installs only font casks that have no `preflight` or
`postflight` steps. Fonts go into `$XDG_DATA_HOME/fonts`, which defaults to
`~/.local/share/fonts`:

```toml
[bootstrap.packages]
"brew-cask:font-heavy-data-nerd-font" = "latest"
```

Other casks in `[bootstrap.packages]` show as `skipped` on Linux, so macOS and
Linux can share one package list. An explicit request such as
`mise bootstrap packages apply brew-cask:firefox` fails with an
unsupported-platform error. Add `os = "macos"` to app casks to make the intent
clear.

## Cask names

Use the cask token Homebrew uses, such as `brew-cask:firefox`.
`brew-cask:homebrew/cask/firefox` names the same cask. A versioned token such
as `temurin@17` includes the `@` as part of the name. Casks from other taps use
their fully-qualified name, such as `brew-cask:owner/tap/app`; see
[Third-party taps](/bootstrap/packages/brew.html#third-party-taps).

## Version pins

A cask exists only at its current version, so mise cannot install a pin. A
pinned entry shows as `version mismatch` while another version is installed,
and `apply` and `upgrade` skip it with a warning.

## Application directory {#overriding-the-application-directory}

App bundles go into `/Applications` by default, as with Homebrew. To install
them somewhere else, such as a `~/Applications` folder that needs no sudo, set
`MISE_BREW_CASK_OPT_APPDIR`. Export it in your shell startup file to use it on
every run:

```sh
export MISE_BREW_CASK_OPT_APPDIR="$HOME/Applications"
```

To use another directory for one cask, set `appdir` on its entry. It takes
precedence over the environment variable, so a cask that macOS requires in
`/Applications` can stay there:

```toml
[bootstrap.packages]
"brew-cask:1password" = { appdir = "/Applications" }
```

The directory must be an absolute path without `..`, and it cannot be `/`.
`appdir` also accepts a leading `~/`. An empty `MISE_BREW_CASK_OPT_APPDIR` means
`/Applications`. Casks that install into `/Applications` go to the chosen
directory instead, keeping any subdirectory the cask asks for. Casks that
install under `$HOMEBREW_PREFIX/Applications` stay there. This matches
`brew install --cask --appdir`.

`appdir` also applies to cask dependencies installed with that cask. It affects
installs and upgrades only: mise does not move an app that is already
installed. A first install into an `appdir` that already holds an app of the
same name fails unless you [adopt](#adopt-an-existing-app) that app.

## Adopt an existing app

When mise first installs a cask into the default directory and an app of the
same name is already there, mise replaces it and prints a warning. Replacing a
bundle can make macOS [drop the app's privacy permissions](#macos-privacy-security-tcc).
To keep the existing app instead, adopt it:

```toml
[bootstrap.packages]
"brew-cask:firefox" = { adopt = true }
```

To adopt by default, set `adopt` under `[bootstrap.brew]`. An entry can opt
out with `adopt = false`:

```toml
[bootstrap.brew]
adopt = true

[bootstrap.packages]
"brew-cask:textmate" = "latest"
"brew-cask:replace-me" = { adopt = false }
```

As with `brew install --cask --adopt`, mise downloads and verifies the cask,
then takes over the existing app only if its content is identical to the
download. If it differs, the install fails and the app is left untouched.
[Self-updating apps](#self-updating-apps) are the exception: they are adopted
as they are, because the app may have updated itself.

Adoption applies only to a cask that is not installed yet. It also applies when
you name casks on the command line, so you can move apps under mise one at a
time:

```sh
mise bootstrap packages apply brew-cask:firefox
```

## Self-updating apps

Casks marked `auto_updates: true` in Homebrew, such as `firefox` and
`visual-studio-code`, update themselves. mise installs the current version once
and leaves the app alone on `apply`.

`upgrade` replaces such an app only when the installed app reports an older
version than the cask and the app is not running. Otherwise it skips the app
and leaves it to its own updater. For pkg-only casks such as `tailscale-app`,
mise compares the installed package receipts instead. An app suite, such as
`fiji`, has no version to compare, so `upgrade` always skips a self-updating
one. The cask definition decides this; you cannot override it per entry.

Status shows these entries as `installed (auto-updates)`, and `--json` adds
`"auto_updates": true`. The version shown is the one mise installed; the app
may have updated itself since.

## macOS privacy permissions {#macos-privacy-security-tcc}

When mise replaces an app bundle, as an upgrade does, macOS may drop the
Privacy & Security permissions you granted that app, such as Accessibility,
Screen Recording, and Full Disk Access. You may need to grant them again in
System Settings. mise prints a warning when it replaces an existing app. To
bring an app you installed by hand under mise without replacing it,
[adopt it](#adopt-an-existing-app).

## Supported artifacts

| Cask artifact                     | macOS                                                             | Linux                  |
| --------------------------------- | ----------------------------------------------------------------- | ---------------------- |
| App bundles (`app`)               | Installed into the application directory                          | No                     |
| App suites (`suite`)              | Installed into the application directory as one folder            | No                     |
| Input methods (`input_method`)    | Installed into `~/Library/Input Methods`                          | No                     |
| Binaries and command wrappers     | Linked into `<prefix>/bin`                                        | No                     |
| Fonts (`font`)                    | Installed into `~/Library/Fonts`                                  | `$XDG_DATA_HOME/fonts` |
| Installer packages (`pkg`)        | Installed with `installer`, when the cask lists its `pkgutil` IDs | No                     |
| Script installers (`installer`)   | Run, except installers that read from stdin                       | No                     |
| Shell completions                 | Linked into the prefix                                            | No                     |
| Generic `artifact` entries        | Copied to the target the cask names                               | No                     |
| Manual pages (`manpage`)          | Not linked                                                        | Not linked             |
| Services and other artifact types | Not supported                                                     | Not supported          |

An input method always goes into `~/Library/Input Methods`, as with Homebrew,
whatever the [application directory](#overriding-the-application-directory) is set to. Casks
that install one system-wide, into `/Library/Input Methods`, are not supported.
After the first install, add the input method in System Settings → Keyboard →
Input Sources.

mise installs a cask's formula and cask dependencies first, and a declared
cask conflict fails before anything changes. It runs a cask's `preflight` and
`postflight` steps itself. Pkg installers and steps that need root go through
[mise's sudo handling](/bootstrap/packages/#sudo), so a run without a terminal
needs passwordless sudo or root, and fails instead of waiting for a password. A
cask that needs an artifact type or step mise does not implement fails with an
error; mise never falls back to running `brew`.

Some tap casks run a script from their own tap in an install step, and locate it
with `HOMEBREW_LIBRARY`. mise sets that variable for such a step and checks out
the tap at the cask's commit under its cache directory. Like other install steps,
the script runs as your user, without Homebrew's sandbox. A step that asks for
`sudo` does not get the checkout. If you run mise itself as root, the script runs
as root, as other install steps do.

## Caveats

After installing or upgrading a cask, mise prints the setup notes ("caveats")
in its Homebrew JSON metadata. A later run that finds the cask already
installed does not repeat them. Notes that `brew` generates itself, such as the
Rosetta 2 notice, and the caveats of a tap cask that mise reads from its Ruby
source are not shown.

## Casks installed by Homebrew

If Homebrew installed a cask, mise counts it as installed and leaves it alone:
`apply` does nothing and `upgrade` skips it. Use Homebrew to upgrade or remove
it. If Homebrew's records for the cask show no version or several, mise stops
with an error that tells you how to repair them in Homebrew.

`status --json` tells these casks apart from the ones mise manages. Each
installed cask has a `managed_by` field: `"homebrew"` for a cask mise leaves to
Homebrew, `"mise"` for one it installs and upgrades, or `"unknown"` when it
cannot tell. The field says nothing about [self-updating
apps](#self-updating-apps), which `auto_updates` reports separately.

## Casks mise installed

mise records these casks in its own receipt in the Caskroom and does not write
Homebrew's cask metadata by default, so they stay mise-owned. Use mise, not
Homebrew, to upgrade or prune them. Homebrew does not see them: `brew upgrade`
and `brew outdated` skip them, and `brew doctor` reports their Caskroom
directory as having no valid metadata.

### Let Homebrew upgrade them {#let-homebrew-upgrade-them}

If you keep Homebrew and want `brew upgrade` to handle every cask, set
`homebrew_metadata` under `[bootstrap.brew]`:

```toml
[bootstrap.brew]
homebrew_metadata = true
```

After mise installs a cask, it then writes the metadata file Homebrew looks for
(`.metadata/<version>/<timestamp>/Casks/<token>.json`, containing `{}` as for a
cask Homebrew loaded from its API) and an `INSTALL_RECEIPT.json` beside it, so
`brew info` shows the install time and that you installed the cask yourself
rather than as a dependency. Homebrew reads the cask definition from its
API and takes the installed version from the Caskroom folder name, so
`brew upgrade`, `brew outdated` and `brew doctor` treat the cask like one it
installed.

This hands the cask to Homebrew, as [casks installed by
Homebrew](#casks-installed-by-homebrew) describes: mise leaves it alone from then
on, and `apply`, `upgrade` and `prune` skip it. A cask mise installed earlier
gets the metadata on the next `apply`, or after `upgrade` updates it. Casks from
third-party taps stay with mise, because Homebrew's record names only the token
and would look it up in `homebrew/cask`.

The [application directory](#overriding-the-application-directory) carries over.
mise records where it put the app in `.metadata/config.json`, as
`brew install --cask --appdir` does, so `brew upgrade` keeps an app in
`~/Applications` there. Homebrew does not relocate a cask that spells out an
`/Applications/...` path, so if mise installed such a cask somewhere else, it
stays with mise. `apply` says so when it leaves an installed cask with mise.

The setting applies on Apple Silicon Macs only, where mise's Caskroom is
Homebrew's, and only when Homebrew is 6.0.22 or newer: older releases recover a
cask's uninstall steps from an unsigned endpoint when the receipt has none
([GHSA-rg9r-ppxp-87hm](https://github.com/Homebrew/brew/security/advisories/GHSA-rg9r-ppxp-87hm)),
so mise leaves the cask alone there.

A cask counts as installed while its app, font, binary, and completion files
are in place. Changes inside an installed app, such as a self-update, do not
make mise reinstall it. A broken or retargeted binary or completion link does,
on the next `apply`. So does an install that was interrupted.

## Upgrade

`mise bootstrap packages upgrade --manager brew-cask` installs the current
version of each configured cask whose installed version differs from
Homebrew's. Casks whose Homebrew version is `latest` are skipped,
[self-updating apps](#self-updating-apps) follow their own rules, and a version
that [cannot run on this Mac](#requirements) is not installed.

## Prune

[`mise bootstrap packages prune --manager brew-cask`](/cli/bootstrap/packages/prune.html)
removes only casks that mise installed and that are unchanged since. It keeps
every cask declared in the current configuration or any trusted config file
mise tracks, and fails while a tracked config
[cannot be read](/bootstrap/packages/#import-and-prune):

```sh
mise bootstrap packages prune --manager brew-cask --dry-run
```

Prune skips the following, and prints the reason for each: casks Homebrew
installed; adopted and self-updating apps; casks with pkg installers, script
installers, command wrappers, or generic artifacts; casks with install or
uninstall steps; casks whose files changed or are shared with another cask;
interrupted installs; and casks installed by a mise version that did not record
prune information, until an upgrade refreshes them. Casks cannot be imported.

While mise keeps an older version of a cask because the current one
[cannot run on this Mac](#requirements), prune skips every cask it would
otherwise remove: the older version may depend on one that the current version no
longer names. `--force` removes them anyway. Pruning `brew` formulae only warns.

To remove a cask that prune skipped only because mise cannot prove it is
unchanged, such as a self-updating app or a cask with install steps, pass
`--force`:

```sh
mise bootstrap packages prune --manager brew-cask --force
```

Prune names the casks `--force` would remove when it skips them. A forced prune
removes the app, binary, font, and completion files mise recorded installing,
except a link that now points elsewhere, and the cask's Caskroom directory.
It does not run the cask's uninstall steps, so anything they would have stopped
or removed, such as a background daemon, is left as it is. Anything a cask's own
install steps created, such as a privileged helper or a launch agent, also stays
in place. `--force` never removes a cask Homebrew installed,
a cask with no mise receipt, an interrupted install, or files shared with
another cask.

Deleting a `brew-cask:` entry leaves the cask installed. Run prune to remove
eligible casks.

Prune keeps casks installed from a `.pkg`, including with `--force`. Follow
the vendor's uninstall instructions to remove the installed software.

### Zap {#prune-zap}

By default, prune leaves a cask's preferences, caches, and other data in place.
On macOS, `--zap` also removes the files each pruned cask lists in its
[`zap` stanza](https://docs.brew.sh/Cask-Cookbook#stanza-zap). Preview every
path first:

```sh
mise bootstrap packages prune --manager brew-cask --zap --dry-run
```

It is narrower than `brew uninstall --zap`:

- It runs only `trash`, `delete`, and `rmdir`. Both `trash` and `delete` move
  files into a new folder in `~/.Trash`, so you can put them back; Homebrew
  removes `delete` paths permanently. A path that cannot be moved there, such as
  one on another volume, stays in place. `rmdir` removes only empty
  directories. Other directives, such as `script`, `pkgutil`, and `launchctl`,
  are listed and not run.
- It removes only paths inside your home directory, without `sudo`. It leaves
  directories that many apps share, such as `~/Library/Preferences`, along with
  `~/.ssh`, `~/.gnupg`, and `~/Library/Keychains`, and wildcards broad enough to
  match other apps' files.
- It keeps a path that overlaps the files of another installed cask, or that a
  cask staying installed also lists for removal in its `zap` stanza. It cannot
  read that stanza for casks Homebrew installed.
- It uses the stanza recorded when mise installed the cask. A cask installed by
  an older mise version is pruned without zapping.

`--zap` does not make more casks prunable. Combine it with `--force` for a cask
that needs it. To zap a cask Homebrew installed, run
`brew uninstall --cask --zap <token>` while Homebrew is still installed. macOS
may refuse to remove some app containers unless your terminal has Full Disk
Access; mise reports those and removes the rest.

## Troubleshooting

| Symptom                                                | What to do                                                                                                                 |
| ------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------- |
| `already exists and is not owned`                      | Remove the existing app and run `apply` again, set `adopt = true` if it is identical, or manage it outside mise.           |
| `cannot adopt ...: existing artifact is not identical` | The installed app is a different build. Remove it to install the cask's build, or drop the entry.                          |
| `needs macOS ... or later`                             | Update macOS to install this version. mise keeps an older version that is already installed.                               |
| `unsupported artifact type`                            | mise cannot install this cask. Install it with Homebrew, or remove the entry.                                              |
| An app lost its permissions after an upgrade           | Grant them again in System Settings under Privacy & Security.                                                              |
| `owned by ... mise will not change the ownership`      | The Homebrew prefix belongs to another user. Declare an app-only cask as `macos-app` with `cask`, or use that user's brew. |
