---
description: "Install tools such as Node.js and Python, pick their versions per project, and upgrade or remove them."
---

# Dev tools

**Does the project already specify Node?** After you [review the checkout](/learn/join.html),
run `mise install` to install its tools. Use `mise install --locked` if the
team requires a [locked install](/dev-tools/lock-ci.html). Check
`mise ls --current node` for the selected version and its source file.

## Add a tool to a project {#add-a-tool-to-a-project}

To add Node, run `mise use node@24` in the project directory. This installs
a matching release if needed and records the request in your config.
Review the diff before committing. In a new project the file looks like this.

```toml [mise.toml]
[tools]
node = "24"
```

In either case, check the executable without changing your shell.

```sh
mise exec -- node --version
# v24.x.x
```

If `node --version` by itself prints a different version,
[check activation and PATH](/diagnose.html#activation). If both commands
agree but you expected a newer release, [trace the request](/dev-tools/versions.html#how-requests-resolve).

## Everyday commands {#choose-the-right-command}

| Goal                                   | Command                               |
| -------------------------------------- | ------------------------------------- |
| Add or change a project's tool version | `mise use node@24`                    |
| Set a personal default                 | `mise use --global node@24`           |
| Install the tools a project declares   | `mise install`                        |
| Also install the tools its tasks need  | `mise install --include-task-tools`   |
| Run a version once without saving it   | `mise exec node@24 -- node --version` |
| Show the tools this directory uses     | `mise ls --current`                   |
| List the versions you can install      | `mise ls-remote node`                 |
| Show which executable a command runs   | `mise which node`                     |
| Show tools with newer versions         | `mise outdated`                       |
| Upgrade within the configured request  | `mise upgrade node`                   |
| Upgrade and rewrite the request        | `mise upgrade --bump node`            |
| Remove a tool from the project         | `mise unuse node`                     |
| Delete an installed version            | `mise uninstall node@22`              |

[`mise use`](/cli/use.html) installs a version and writes the request to the
project's `mise.toml`. Add `--pin` to write the resolved version instead,
`--global` to write a personal default to `~/.config/mise/config.toml`, or
`--path` to choose the file; see
[which file mise writes to](/configuration.html#target-file-for-write-operations).
`mise use` cannot change the shell it runs in: activation applies the change
at the next prompt, and `mise exec` and tasks read it each time.

[`mise install`](/cli/install.html) installs tools without changing any config:

- `mise install node@24.11.1` installs that version.
- `mise install node@24` installs the newest 24.x release.
- `mise install node` installs the version the config selects.
- `mise install` installs every configured tool except tools marked
  [`lazy = true`](/dev-tools/shims.html#lazy-tools); add `--include-lazy` to
  install those too.
- `mise install --include-task-tools` also installs the tools that tasks in the
  current scope need, without running them, which warms CI, container, or
  offline caches. Add `--monorepo` to include every configured monorepo root.

[`mise exec`](/cli/exec.html) reads the same config files, so without
activation or shims you can prefix any command with `mise exec --`. An alias
such as `alias mx='mise exec --'` saves typing. [`mise run`](/tasks/) loads the
same tools and environment for tasks.

## How mise selects a tool {#how-tools-are-selected}

1. mise reads `mise.toml` and other config files from the current directory,
   its parents, and your global config. A file closer to the current directory
   overrides one further up; see [config file locations](/configuration.html#mise-toml).
2. The [registry](/registry.html) maps a short name such as `node` to a
   [backend](/dev-tools/backends/), which lists versions and installs the tool.
3. The backend resolves the [version request](/dev-tools/versions.html), such
   as `24` or `latest`. mise reuses an installed version that matches before it
   looks for a newer one, and a [lockfile](/dev-tools/mise-lock.html) can fix
   the result.
4. mise puts the selected tools on `PATH` for the command, task, or shell.
   `mise exec` and `mise run` install missing tools first.

Each version is installed once, under
`~/.local/share/mise/installs/<tool>/<version>`, and every project that selects
it uses that copy; see [Directories](/directories.html#local-share-mise-installs).

mise also reads `.tool-versions` files. Version files from other tools, such as
`.nvmrc` and `.python-version`, need
[idiomatic version files](/dev-tools/versions.html#idiomatic-version-files)
turned on. If you are coming from asdf, see
[Migrating from asdf](/dev-tools/comparison-to-asdf.html). Run
`mise config ls` to see which config files apply in a directory.

## Shells, editors, and scripts {#shells-editors-and-scripts}

- In an interactive shell, [activate mise](/shell-setup.html) so `PATH` and
  project environment variables update at each prompt.
- In editors and IDEs, use [shims](/dev-tools/shims.html) or an
  [editor integration](/ide-integration.html) where a program needs a stable
  executable path.
- In scripts and CI, run `mise exec -- <command>` or `mise run <task>`; see
  [Continuous integration](/continuous-integration.html).

[Shims](/dev-tools/shims.html#overview) compares the three approaches.

## Upgrade tools {#upgrade-tools}

[`mise outdated`](/cli/outdated.html) lists configured tools with a newer
release that matches their request. Add `--bump` to compare against the newest
release overall.

[`mise upgrade`](/cli/upgrade.html) installs the newest release within each
request. With `node = "24"` in `mise.toml`, `mise upgrade node` installs the
newest 24.x and leaves `mise.toml` alone. When the project uses a
[lockfile](/dev-tools/mise-lock.html), mise updates `mise.lock` to the new
version.

`--bump` upgrades to the newest release and rewrites the request with the same
precision: `node = "24"` becomes `node = "26"`, and `node = "24.11.1"` becomes
the newest exact version. When you name a request, as in
`mise upgrade --bump node@latest`, mise writes that request instead.

```sh
mise upgrade --dry-run      # show what would change
mise upgrade --interactive  # pick tools from a list
mise upgrade --bump --no-global # bump only tools in project config
mise upgrade --global       # upgrade only tools in global config
```

`--global` upgrades the global config's requests even inside a project that
sets its own version of a tool, and never changes project config or
lockfiles. `mise outdated --global` reports what it would install. Tools that
update themselves use these two commands; see
[Self-updating tools](/dev-tools/self-updating-tools.html).

After an upgrade, mise schedules the version it replaced for removal once
[`upgrade.prune_after`](/configuration/settings.html#upgrade.prune_after) has
passed, so running programs can keep using it. Pass `--prune` to remove it now,
or `--no-prune` to keep it; set
[`upgrade.auto_prune`](/configuration/settings.html#upgrade.auto_prune) to
`false` to keep replaced versions by default.

For scheduled updates on GitHub, GitLab or Forgejo, [preview automated pull requests](/dev-tools/upgrade-prs.html)
with `mise upgrade --pr --dry-run` (experimental). Already using Renovate
or Dependabot? [Compare one update group](/dev-tools/update-migration.html#pilot)
before switching.

### Tools that only tasks use {#upgrade-task-tools}

`mise outdated` and `mise upgrade` leave out the tools that tasks declare in their own
[`tools`](/tasks/task-configuration.html#tools). Add `--include-task-tools` to
check and upgrade them as well:

```sh
mise outdated --include-task-tools       # each task's tool on a row of its own
mise upgrade --include-task-tools        # within each task's request
mise upgrade --include-task-tools --bump # also write newer requests
```

A task's tool is separate from the same tool in `[tools]` and in other tasks:
each moves within its own request, and a version that something else still asks
for stays installed. `--bump` writes the new version where the task declares it,
in `mise.toml`, an included task file, a template the task
[extends](/tasks/templates.html), or the header of a script. mise leaves a
version that comes from a template expression or a remote task file as it is,
and says so.

The flag can't be combined with `--interactive`, `--vulnerable`, `--inactive`
or `--monorepo`, nor with a version on the command line, such as `jq@1.8`.

## Automatic tool updates {#automatic-tool-updates}

A tool in your global config (`~/.config/mise/config.toml`) can keep itself up
to date. Set `auto_update` on its entry:

```toml [~/.config/mise/config.toml]
[tools]
claude = { version = "latest", auto_update = true }
node = { version = "24", auto_update = "6h" }
```

When a shim or `mise exec` is about to run the tool and mise has not checked
for an update within the interval, it runs `mise upgrade` for that tool first,
showing the usual install progress, then runs the new version. Updates stay
within the request: `node = "24"` gets the newest 24.x, never 26. If the update
fails or you are offline, mise warns and runs the version you have.

In a shell with [`mise activate`](/shell-setup.html), tools run straight from
`PATH`, so nothing sits between you and the command. Instead, when the shell
prompt appears and a tool's check is due, mise starts the update in the
background and the prompt does not wait. Commands use the new version once the
update has finished and the shell has refreshed its environment, which happens
at a prompt. Its output is discarded; if it fails, `mise doctor` shows the
error.

`auto_update = true` checks every
[`tool_update.check_duration`](/configuration/settings.html#tool_update.check_duration).
A duration such as `"6h"` sets that tool's own interval. Intervals under one
hour are raised to one hour.

To have the tools update with the newest mise, set
[`tool_update.self_update_first`](/configuration/settings.html#tool_update.self_update_first)
along with [`self_update.auto`](/configuration/settings.html#self_update.auto).
Each automatic update pass then updates mise first, and skips the tools, with
the error in `mise doctor`, if that fails.

To update every tool in your global config without marking each one, set
[`tool_update.global_auto`](/configuration/settings.html#tool_update.global_auto)
to `true` or an interval. A tool's own `auto_update` still wins, so
`auto_update = false` opts it out:

```toml [~/.config/mise/config.toml]
[settings]
tool_update.global_auto = "12h"

[tools]
claude = "latest"
node = { version = "24", auto_update = "6h" }
python = { version = "3.13", auto_update = false }
```

::: tip A 24h delay can mean up to 48h
Updates respect [`minimum_release_age`](/security/release-age.html#minimum-release-age),
which defaults to `24h` for
[every backend](/security/release-age.html#which-backends-have-a-default). A release becomes
eligible 24 hours after publishing, and mise only notices it at the next check,
so an update lands 24 to 48 hours after a release if you launch the tool at
least once per check interval, and later if you don't. This holds only for a
backend that reports release dates. A release it cannot date is not held back,
and mise warns when it installs one.
:::

To wait longer, set `minimum_release_age` on the tool:

```toml [~/.config/mise/config.toml]
[tools]
node = { version = "24", auto_update = "6h", minimum_release_age = "3d" }
```

### When updates run and what they change {#automatic-update-rules}

- Only global config can turn this on. A project config cannot, and when a
  project sets its own version of the tool, runs in that project do not update
  it.
- A launch checks only the tool being run: `mise exec -- npm test` does not
  update `claude`. In an activated shell, a prompt checks every opted-in tool
  whose interval has elapsed. Tasks never update tools.
- Exact versions such as `node = "24.11.1"` are never updated. If a global
  lockfile (`mise lock --global`) pins the tool, the update moves the lock
  entry to the new version. A project's config and lockfile are never changed.
- Only installed tools are updated. A tool with no installed version, such as a
  [lazy tool](/dev-tools/shims.html#lazy-tools) nobody has run yet, is left
  alone until something installs it.
- No updates run offline, in CI, or with `locked = true`.
- The previous version is pruned on the same schedule as after `mise upgrade`.
- If the last update of a tool failed, `mise doctor` shows the error.

### Update on a schedule {#scheduled-tool-updates}

To check on a schedule instead of at launches and prompts, so tools stay
current even when you are not using a shell, declare the `tool-update` service
in your global config and run `mise bootstrap services apply`:

```toml [~/.config/mise/config.toml]
[bootstrap.services.mise-tool-update]
builtin = "tool-update"
```

The service checks once an hour and updates each tool when its interval is
due. While it runs, launches and prompts do not update tools themselves. See
[user services](/bootstrap/services.html#user-services).

## Reinstall a tool {#reinstall-tools}

`mise install --force` installs a version again, for example to repair files you
changed:

```sh
mise install --force node@24
```

The tool cannot run while its replacement is installed. If the download, its
checksum or the build fails, or you press Ctrl-C, mise puts the previous
installation back. It cannot do that for a Rust toolchain, a .NET SDK in the
shared root, a `nix:` tool or a plugin with its own uninstall script or hook,
because removing those changes more than the version's directory. With
[`verify_installs`](/dev-tools/verify-tools.html) on, it does not put back files
that differ from `mise.lock` either. A failed
[`postinstall`](/hooks.html#preinstall-postinstall-hook) command leaves the new
files, marked incomplete, for the next `mise install` to redo.

## Remove tools {#remove-tools}

| Command                  | Edits config        | Deletes installed versions                                    |
| ------------------------ | ------------------- | ------------------------------------------------------------- |
| `mise unuse node`        | Removes the request | Versions that no tracked config or tool stub still needs      |
| `mise uninstall node@22` | No                  | That version; `--all` deletes every version of the tool       |
| `mise prune`             | No                  | Every version that no tracked config or tool stub still needs |

[`mise unuse`](/cli/unuse.html) edits the first loaded config that declares the
tool, or the file you pick with `--path`, `--global`, or `--env`. A version
argument matches the request as written, so `node = "24"` is removed with
`mise unuse node@24`, not with the resolved version. Add `--no-prune` to keep
the installations.

[`mise uninstall`](/cli/uninstall.html) deletes installations and leaves config
alone, so a tool that is still configured installs again on the next
`mise install`.

[`mise prune`](/cli/prune.html) deletes versions that no config file mise has
used, and no tool stub that has run, still needs. mise records those files in
`~/.local/state/mise/tracked-configs` and `tracked-stubs`. It keeps versions
that a running process started from. When some of your processes are hidden from mise,
such as under `mise exec --deny-write` on Linux and macOS or `mise exec --deny-env` on
macOS, it deletes nothing. Run `mise ls --prunable` or
`mise prune --dry-run` to see what it would delete.

`mise prune` also deletes partial installations, which an install or uninstall that did not
finish leaves behind. On Windows, for example, `mise upgrade --prune` cannot delete the files
of a tool that is still running. Once the tool has exited, `mise prune` deletes the rest.
It only deletes directories that mise marked as unfinished.
With `mise prune node` it only looks at that tool, it leaves tools in
[`prune.exclude`](/configuration/settings.html#prune.exclude) alone, and it keeps partial
installations when [`always_keep_install`](/configuration/settings.html#always_keep_install)
is set.

When mise can't read a recorded config, because it is invalid, not trusted or not
accessible, it keeps the versions the config needed when mise last read it. It does the
same for tools that are missing from a config with an unknown top-level field, such as
`[tool]` for `[tools]`, or with a task file that fails to load. In such a config, that
includes versions that `mise upgrade` or `mise unuse` has replaced or removed. `mise prune`
lists what it keeps for such a config and why. To let those versions go, fix, trust or
delete the file, or add it to
[`ignored_config_paths`](/configuration/settings.html#ignored_config_paths). What a config
needs is remembered when a command installs tools in that project, and whenever mise checks
every recorded config, as `mise prune`, `mise upgrade` and `mise unuse` do.

A recorded file that is deleted stops protecting its versions straight away.
That includes a project on a drive that is not mounted.
mise forgets it a week later unless it comes back, or at once when you run
`mise prune`. mise also forgets a file that no mise command has loaded or run
for
[`prune.forget_unused_after`](/configuration/settings.html#prune.forget_unused_after)
(90 days by default). A project you come back to after that is recorded again
the next time you run mise in it; run `mise install` there to reinstall any
tools that were pruned meanwhile.

## Automatic installation {#auto-install-mechanisms}

When a configured tool is missing, mise can install it instead of failing.
Setting [`auto_install`](/configuration/settings.html#auto_install) to `false`
turns off the first four cases below, and
[`auto_install_disable_tools`](/configuration/settings.html#auto_install_disable_tools)
lists tools they skip. A lazy tool still installs on first use.

| When you run                                                              | mise installs                                                  | Controlled by                                                                                                     |
| ------------------------------------------------------------------------- | -------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------- |
| `mise exec`                                                               | Missing tools the config selects                               | [`exec_auto_install`](/configuration/settings.html#exec_auto_install)                                             |
| `mise run`                                                                | Missing tools the task needs                                   | [`task.run_auto_install`](/configuration/settings.html#task.run_auto_install)                                     |
| An unknown command in an activated shell, or a shim for a missing version | The configured tool that provides the command                  | [`not_found_auto_install`](/configuration/settings.html#not_found_auto_install)                                   |
| An unknown command that no config mentions                                | The one registry tool that provides it, added to global config | [`not_found_auto_install_registry`](/configuration/settings.html#not_found_auto_install_registry), off by default |
| A command of a [lazy tool](/dev-tools/shims.html#lazy-tools)              | That tool, on first use                                        | `lazy = true` on the tool                                                                                         |

With auto-install off, `mise exec` warns that the tool is missing and runs
whatever copy of the command is on `PATH`. The command-not-found handler finds
tools through the registry's command names, so it cannot install a tool
declared with a raw backend such as `cargo:some-crate` until a version of it
is installed; see
[troubleshooting](/troubleshooting.html#auto-install-on-command-not-found-does-not-trigger).

## Tool options {#tool-options}

Write a tool as a table instead of a version string to set options on it. Some
options work with every tool, such as `os`, `depends`, and `postinstall`;
others belong to the tool's backend:

```toml [mise.toml]
[tools]
# install ripgrep only on Linux and macOS
ripgrep = { version = "15", os = ["linux", "macos"] }
# run a command each time mise installs a Node.js version
node = { version = "24", postinstall = "corepack enable" }
```

[Tool options](/dev-tools/tool-options.html) lists the options every tool
accepts and covers the command-line form, templates, tool dependencies, and
what mise does with an option a backend does not read. Options that belong to
one backend are on each [backend page](/dev-tools/backends/).

## System installations {#system-installations}

`mise install --system` installs a tool into a shared directory,
`/usr/local/share/mise/installs` by default, so every user account on the
machine can use one copy. Run it as your normal user; on Unix, mise calls
`sudo` only to write into the protected directory. See
[System installs](/dev-tools/system-installs.html) for supported backends,
directories, and sudo settings.

## Caching {#caching-and-performance}

mise reuses a tool's list of remote versions for a while: up to the tool's
[`minimum_release_age`](/configuration/settings.html#minimum_release_age) when
installing, and for
[`fetch_remote_versions_cache`](/configuration/settings.html#fetch_remote_versions_cache)
when reporting what is newest. Run `mise cache clear <tool>` to refresh it. See
[Caches](/cache-behavior.html), and
[slow shell prompts](/troubleshooting.html#slow-shell-prompts) if activation
feels slow.

## Next steps {#next-steps}

- [Version requests and version files](/dev-tools/versions.html) covers request
  syntax, how a request resolves, and `.tool-versions`, `.nvmrc`, and similar
  files.
- [Registry](/registry.html) lists the short tool names mise knows, and
  [Backends](/dev-tools/backends/) explains how to install a tool that has no
  short name, such as `github:owner/repo`.
- [Core tools](/core-tools.html) links to the guides for Node.js, Python, Go,
  and the other languages mise installs itself.
- [Lockfile](/dev-tools/mise-lock.html) records resolved versions and checksums
  so everyone gets the same builds.
- [Update pull requests](/dev-tools/upgrade-prs.html) keep tools, lockfiles,
  and project dependencies current with scheduled pull requests.
- [Shims](/dev-tools/shims.html) covers editors and other programs that never
  see an activated shell, lazy tools, and command wrappers.
- [Git provider tokens](/dev-tools/github-tokens.html) covers GitHub rate
  limits and installs from private repositories.
- [Tool aliases](/dev-tools/aliases.html) point a tool name at another backend
  or give a version request a name.
- [Tool stubs](/dev-tools/tool-stubs.html) are committed executable files that
  each install and run one tool.
