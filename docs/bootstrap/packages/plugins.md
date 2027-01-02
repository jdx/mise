---
description: "Extend bootstrap packages with plugins for VS Code extensions, Helm plugins, and similar state."
---

# Package manager plugins

Package manager plugins add managers to
[`[bootstrap.packages]`](/bootstrap/packages/) for machine-wide state that
another program owns, such as VS Code extensions, Helm plugins, krew plugins,
and GitHub CLI extensions.

Declare each plugin's repository under `[bootstrap.plugins]` and its packages
under `[bootstrap.packages]`. Replace the `example/...` URLs with the
repositories of the plugins you use:

```toml
[bootstrap.plugins]
vscode = "https://github.com/example/mise-vscode-extensions"
krew = "https://github.com/example/mise-krew"

[bootstrap.packages]
"vscode:ms-python.python" = "latest"
"krew:ctx" = "latest"
```

Install the plugins, then their packages, with the matching phases of
[`mise bootstrap`](/bootstrap.html):

```sh
mise bootstrap --only plugins,packages,tools --dry-run
mise bootstrap --only plugins,packages,tools
```

## How bootstrap runs plugins

`mise bootstrap` installs plugins first, then built-in packages, then
`[tools]`, and applies plugin packages last. That way a plugin can rely on a
host command such as `code`, `helm`, `kubectl`, or `gh` that comes from your
global `[tools]`. Plugins see your `PATH`, mise's shims, and the global tools,
but not tools declared only in a project's `mise.toml`, so install the host
command globally. A plugin that needs a command it cannot find reports itself
unavailable.

To run the steps separately, install the plugins with
`mise bootstrap plugins apply`, then run `mise bootstrap packages apply` once
the host commands are installed:

```sh
mise bootstrap plugins status --missing
mise bootstrap plugins apply
mise bootstrap packages status
mise bootstrap packages apply
```

You can also install a plugin without declaring it:

```sh
mise plugins install package:vscode https://github.com/example/mise-vscode-extensions
```

## Change a plugin's source or version

Pin a plugin with `#<ref>` (a branch, a tag, or a full commit SHA) or, for a
plugin in a subdirectory, `git::<url>//<dir>?ref=<ref>`:

```toml
[bootstrap.plugins]
vscode = "https://github.com/example/mise-vscode-extensions#v1.2.0"
```

When an installed plugin's URL, subdirectory, or ref no longer matches its
entry, `mise bootstrap plugins status` shows `differs`, and `mise doctor` and
`mise install` warn. `mise bootstrap plugins apply` reinstalls the plugin from
the entry, discarding local changes to its checkout. If the new source can't be
installed, or is a different kind of plugin (package manager, bootstrap settings or service), the old plugin stays.

The comparison uses only the local checkout, so new commits on a pinned branch,
or on the default branch of an unpinned entry, don't count. Use
[`mise plugins update`](/cli/plugins/update.html) to pull those.

### Locked tags

When an entry pins a tag and the config has a `mise.lock`,
`mise bootstrap plugins apply` records the tag's commit there:

```toml [mise.lock]
[[bootstrap-plugins.vscode]]
url = "https://github.com/example/mise-vscode-extensions#v1.2.0"
commit = "0fcd81954543cce79e4777fda01ad3d32872efcf"
```

From then on `apply` installs that commit, even if the tag is moved or deleted
upstream, as long as the repository still serves the commit, and a checkout at any other commit shows `differs`. Changing the entry
locks the new tag. To lock the same tag again, remove its entry from
`mise.lock`, uninstall the plugin, and run `apply`.

As with [`[skills]`](/dev-tools/skills.html#locking-declared-skills),
an existing lockfile is updated, `lockfile = true` creates a project's, and
nothing is written under `--locked`. Branches and unpinned entries are not
locked. An entry with a [`version`](#versioned-plugins) is.

Recording a plugin raises the lockfile to `lockfile_version = 8`, which older
versions of mise refuse to read. A lockfile with an older format version is left
alone until [`mise lock --upgrade`](/cli/lock.html) moves it forward.

## Follow tagged releases {#versioned-plugins}

> [!WARNING]
> `version` is experimental. Set
> [`experimental = true`](/configuration/settings.html#experimental) to use it.

Give an entry a `version` to install from the repository's git tags and lock
the commit:

```toml
[settings]
experimental = true

[bootstrap.plugins]
krew = { url = "https://github.com/example/mise-krew", version = "1" }

[bootstrap.plugins.ps5-config]
url = "git::https://github.com/example/mise-plugins.git//ps5-config"
version = "0.3"
version_prefix = "ps5-config-v"
```

`version` is `latest`, a version such as `0.3.1`, or a prefix of one such as
`0.3`. It matches tags made of `version_prefix`, an optional `v` and
dot-separated numbers, so `0.3` selects `ps5-config-v0.3.2` over
`ps5-config-v0.3.0` and ignores `ps5-config-v0.4.0`. Set `version_prefix` when
one repository tags several plugins. Any other tag, such as a pre-release, is
selected only by writing its whole version. The `url` cannot also name a ref.

`mise bootstrap plugins apply` installs the newest matching tag and records the
tag and commit in [`mise.lock`](/dev-tools/mise-lock.html), when the project or
global config has a lockfile or the project sets `lockfile = true`. Later runs
install the locked commit, on this machine and others, even if a tag moves or
a newer one appears. Changing `url`, `version` or `version_prefix` resolves the
tags again.
An installed plugin whose tag already matches is kept and locked as it is. In
locked mode, `apply` refuses a plugin that has no lock entry.

`mise outdated` lists the installed plugins that are behind, as
`plugin:<name>`, and `mise upgrade` moves them and updates `mise.lock`. With
`--bump`, `mise upgrade` also raises `version` in the config, at the precision
it was written: `0.3` becomes `0.4`.
To check or move only named plugins, use the names from the list, for example
`mise outdated plugin:editor` or `mise upgrade --bump plugin:editor`.
You can name several plugins together. Run tool upgrades separately.
Runs that open a pull request (`mise upgrade --pr`) leave plugins alone, and a
`version` is not raised to a tag with fewer numbers than it has.

[`minimum_release_age`](/configuration/settings.html#minimum_release_age) does
not apply to plugin tags. `mise lock` does not add or remove plugin entries.

## What plugins change

A plugin installs into the host program's own state, such as VS Code's
extensions directory. It creates no mise installs or shims. Run mise as the
user whose state should change: installing an extension into one user's VS Code
does not configure it for other users on the machine.

Plugins never use sudo and are not affected by
[`system_packages.sudo`](/configuration/settings.html#system_packages.sudo).
[`system_packages.managers`](/configuration/settings.html#system_packages.managers)
matches plugin managers by name, as it does built-in ones.

Whether a plugin accepts version pins, and on which platforms it runs, is up to
the plugin. A pin on a plugin that does not support pins is reported and
skipped, as with built-in managers. Plugins do not support
`state = "absent"`.

## List available updates

[`mise bootstrap packages outdated`](/cli/bootstrap/packages/outdated.html)
lists a plugin's packages with their available versions when the plugin can
report them, and as `unknown` otherwise. The plugin decides where it looks; see
[`PackageOutdated`](/package-plugin-development.html#packageoutdated) to add
this to a plugin.

## Prune

[`mise bootstrap packages prune --manager <plugin>`](/cli/bootstrap/packages/prune.html)
uninstalls packages that no configuration declares, when the plugin supports
uninstall:

```sh
mise bootstrap packages prune --manager vscode --dry-run
```

mise removes only packages it saw change from missing to installed when it
installed them through the plugin. Packages that were already present, or that
you installed yourself, are never removed. Prune also keeps packages declared
by the current configuration or any trusted config file mise tracks, and fails
while a tracked config [cannot be read](/bootstrap/packages/#import-and-prune).
Deleting an entry alone does not uninstall anything.

To write a plugin, including uninstall support for prune, see the
[package manager plugin guide](/package-plugin-development.html).
