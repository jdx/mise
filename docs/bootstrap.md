---
description: "Declare machine setup in mise configuration and apply it: packages, files, services, repositories, dotfiles, and tools."
socialDescription: "Declare machine setup in mise config and apply it with one command."
---

# Bootstrap

`mise bootstrap` sets up a machine from your mise configuration: host packages,
system files, services, Git repositories, dotfiles, shell activation, tools, and
your `bootstrap` task. Use it when a machine needs more than the tools in
`[tools]`.

mise never applies `[bootstrap]` on its own. It runs only when you run
`mise bootstrap` or one part's `apply` subcommand, such as
`mise bootstrap packages apply`. Parts that declare state skip whatever already
matches, so you can run it again after each configuration change.

## Quick start

Put this in your global config, `~/.config/mise/config.toml`, to make it this
machine's setup:

```toml
[bootstrap.mise_shell_activate]
zsh = true

[tools]
node = "24"

[tasks.bootstrap]
run = "node --version"
```

For Bash, use `bash = true` instead. For fish, use `fish = "auto"`, which
activates mise at the prompt and uses shims in scripts; see
[shell activation](/bootstrap/shell.html). Preview the run, apply it, then check
the result:

```sh
mise bootstrap --dry-run
mise bootstrap
mise bootstrap status
```

The dry run lists what each part would change and prints the `bootstrap` task
instead of running it:

```text
mise bootstrap: shell activation
edit ~/.zprofile (block:activate)
edit ~/.zshrc (block:activate)
mise bootstrap: tools
mise node@24.x.x  ⇢ would install
mise bootstrap: running `bootstrap` task
[bootstrap] $ node --version
```

The real run writes the activation blocks, installs Node.js, and runs the task.
Add `--yes` to apply without confirmation prompts, and open a new shell after
mise edits your shell startup files.

The same configuration also works in a project `mise.toml`, but a project file
needs [`mise trust`](/cli/trust.html) before mise reads it. The global config
does not. Tasks from an untrusted project can also stop the `bootstrap` task
from running; see [The bootstrap task](#the-bootstrap-task).

## What you can declare {#what-goes-where}

Each section has its own page, and most have their own `status` and `apply`
subcommands.

| Config                                                                                                                 | Use for                                                                                                                                                                                                                        |
| ---------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| [`[bootstrap.packages]`](/bootstrap/packages/)                                                                         | Host packages from apt, dnf, pacman, Homebrew, WinGet, and other package managers                                                                                                                                              |
| [`[bootstrap.apt.sources]`](/bootstrap/packages/apt.html#sources)                                                      | apt repositories and PPAs that `apt:` packages install from                                                                                                                                                                    |
| [`[bootstrap.plugins]`](/bootstrap/packages/plugins.html)                                                              | Package manager plugins that add more package sources                                                                                                                                                                          |
| [`[bootstrap.users]`, `[bootstrap.groups]`](/bootstrap/accounts.html)                                                  | Local users and groups                                                                                                                                                                                                         |
| [`[bootstrap.files]`, `[bootstrap.directories]`](/bootstrap/files.html)                                                | System files and directories, with their content, owner, and permissions                                                                                                                                                       |
| [`[bootstrap.ssh]`](/bootstrap/ssh.html)                                                                               | Authorized SSH keys for each user, SSH keys held in hardware, and client Host entries in `~/.ssh/config`                                                                                                                       |
| [`[bootstrap.secrets]`](/bootstrap/secrets.html)                                                                       | Secret values that `[bootstrap.files]` and `[dotfiles]` templates read from the environment                                                                                                                                    |
| [`[bootstrap.services]`](/bootstrap/services.html)                                                                     | User services on Linux, macOS, and Windows, and existing Linux and Windows system services                                                                                                                                     |
| [`[bootstrap.linux.firewall]`](/bootstrap/firewall.html)                                                               | Linux host firewall policy and rules                                                                                                                                                                                           |
| [`[bootstrap.macos.firewall]`](/bootstrap/firewall.html#macos)                                                         | macOS Application Firewall settings and per-application rules                                                                                                                                                                  |
| [`[bootstrap.windows.firewall]`](/bootstrap/firewall.html#windows)                                                     | Rules in the Windows firewall                                                                                                                                                                                                  |
| [`[bootstrap.windows.environment]`](/bootstrap/windows-environment.html)                                               | Environment variables and `Path` entries for every account of a Windows machine                                                                                                                                                |
| [`[bootstrap.compose]`](/bootstrap/compose.html)                                                                       | Docker Compose projects                                                                                                                                                                                                        |
| [`[bootstrap.repos]`](/bootstrap/repos.html)                                                                           | Git repositories, cloned before dotfiles are applied                                                                                                                                                                           |
| [`[dotfiles]`](/dotfiles.html), except entries with [`requires_tools = true`](/dotfiles/lifecycle.html#requires-tools) | Dotfiles: tracking files in place, creating files from sources, and editing blocks or lines                                                                                                                                    |
| [`[dotfile_groups]`, `[bootstrap] dotfile_groups`](/dotfiles/groups.html)                                              | Directory trees of dotfiles, and which of them a machine applies                                                                                                                                                               |
| [`[bootstrap.mise_shell_activate]`](/bootstrap/shell.html)                                                             | mise activation in shell startup files                                                                                                                                                                                         |
| [`[bootstrap.user]`](/bootstrap/shell.html#set-your-login-shell)                                                       | Your login shell                                                                                                                                                                                                               |
| [`[bootstrap.settings.host]`](/bootstrap/host.html)                                                                    | The machine's hostname and timezone                                                                                                                                                                                            |
| [`[bootstrap.settings.git]`](/bootstrap/git-config.html)                                                               | Keys in your global Git configuration, such as `user.email` and `safe.directory`                                                                                                                                               |
| [`[bootstrap.settings.macos]`](/bootstrap/macos-defaults.html)                                                         | macOS user preferences for the Dock, Finder, keyboard, trackpad, login items, and any `defaults write` domain, and Spotlight indexing; [power settings, machine-wide preferences, and host checks](/bootstrap/macos-host.html) |
| [`[bootstrap.settings]`](/bootstrap/settings-plugins.html)                                                             | Settings that bootstrap settings plugins apply, such as a Linux desktop's appearance                                                                                                                                           |
| [`[bootstrap.macos.launchd.agents]`](/bootstrap/launchd.html)                                                          | macOS LaunchAgents, written and loaded with `launchctl`                                                                                                                                                                        |
| [`[bootstrap.macos.launchd.daemons]`](/bootstrap/launchd.html#launchdaemons)                                           | macOS LaunchDaemons, which run at boot without a login, written and loaded with `launchctl`                                                                                                                                    |
| [`[bootstrap.linux.systemd.units]`](/bootstrap/systemd.html)                                                           | systemd user units, managed with `systemctl --user`                                                                                                                                                                            |
| [`[bootstrap.repeat]`](/bootstrap/repeat.html)                                                                         | Entries declared once and applied once per item, such as one LaunchDaemon and directory per CI runner, with the count from a host's `vars`                                                                                     |
| [`[tools]`](/dev-tools/)                                                                                               | Tools that mise installs and manages                                                                                                                                                                                           |
| [`[bootstrap.tools]`](/bootstrap/account-tools.html)                                                                   | Tools that mise installs as another account, such as a CI runner's service account                                                                                                                                             |
| [`[bootstrap.hooks]`](#hooks)                                                                                          | Commands that run at named points in the run                                                                                                                                                                                   |
| [`[tasks.bootstrap]`](#the-bootstrap-task)                                                                             | Setup that the sections above do not cover                                                                                                                                                                                     |
| [`[bootstrap.remote]`](/bootstrap/remote.html)                                                                         | SSH hosts for `mise bootstrap remote`                                                                                                                                                                                          |

## Start from a repository {#starting-from-a-repository}

To set up a machine from configuration you keep in Git, pass the repository to
`mise bootstrap`. Use `--from` for a setup project that stays apart from your
own configuration, such as a team's workstation repository, and `--adopt` for a
repository that becomes this machine's own configuration:

```sh
# a bootstrap project: a mise.toml and the files it uses
mise bootstrap --from https://github.com/you/workstation.git
# global mise config, cloned as a Git checkout into ~/.config/mise
mise bootstrap --adopt you/mise-config
# a setup repository from `mise dot origin set`: tracked files go to their paths
mise bootstrap --adopt you/setup
```

[Bootstrap from a repository](/bootstrap/from-repository.html) explains where
each kind goes, how `--adopt` tells them apart, refs, and `--update`.
[Set up a machine](/bootstrap/setup.html) walks through adopting a setup
repository.

## Run order {#how-it-runs}

Before it changes anything, mise resolves the
[`[bootstrap.secrets]`](/bootstrap/secrets.html) inputs used by
`[bootstrap.files]` templates and by `[dotfiles]` entries with
`mode = "template"`, and renders those templates. A missing value stops the run
before the first change. Dotfiles that
[wait for your tools](/dotfiles/lifecycle.html#requires-tools) are the exception:
mise renders them in step 21, and a value missing there stops the run with the
earlier steps already applied.

`mise bootstrap` then runs these steps in order. The part name in the second
column works with `--only` and `--skip`, and a part's hooks run only when the
part runs. The older names in parentheses still work but print a deprecation
warning. They are scheduled for removal in mise 2027.10.4.

| Step | Part (`--only`, `--skip`)          | Applies                                                                                                                                                                                          | Hooks                           |
| ---- | ---------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------- |
| 1    | `settings`                         | [`[bootstrap.settings.host]`](/bootstrap/host.html): the hostname and timezone                                                                                                                   |                                 |
| 2    | `accounts`                         | [`[bootstrap.users]` and `[bootstrap.groups]`](/bootstrap/accounts.html)                                                                                                                         |                                 |
| 3    | `plugins`                          | [`[bootstrap.plugins]`](/bootstrap/packages/plugins.html)                                                                                                                                        |                                 |
| 4    | `files`                            | Files and directories with [`phase = "pre-packages"`](/bootstrap/files.html)                                                                                                                     |                                 |
| 5    | `packages`                         | [`[bootstrap.apt.sources]`](/bootstrap/packages/apt.html#sources), then [`[bootstrap.packages]`](/bootstrap/packages/) from built-in package managers                                            | `pre-packages`, `post-packages` |
| 6    | `files`                            | The remaining [`[bootstrap.files]` and `[bootstrap.directories]`](/bootstrap/files.html)                                                                                                         |                                 |
| 7    | `ssh`                              | [`[bootstrap.ssh]`](/bootstrap/ssh.html) authorized keys, `~/.ssh/config` Host entries, and hardware keys                                                                                        |                                 |
| 8    | `windows-environment`              | [`[bootstrap.windows.environment]`](/bootstrap/windows-environment.html)                                                                                                                         |                                 |
| 9    | `services`                         | [`[bootstrap.services]`](/bootstrap/services.html), except user services with `requires_tools = true`                                                                                            |                                 |
| 10   | `firewall`                         | [`[bootstrap.linux.firewall]`](/bootstrap/firewall.html), [`[bootstrap.macos.firewall]`](/bootstrap/firewall.html#macos), and [`[bootstrap.windows.firewall]`](/bootstrap/firewall.html#windows) |                                 |
| 11   | `compose`                          | [`[bootstrap.compose]`](/bootstrap/compose.html)                                                                                                                                                 |                                 |
| 12   | `repos`                            | [`[bootstrap.repos]`](/bootstrap/repos.html)                                                                                                                                                     | `pre-repos`, `post-repos`       |
| 13   | `dotfiles`                         | [`[dotfiles]`](/dotfiles.html)                                                                                                                                                                   | `pre-dotfiles`, `post-dotfiles` |
| 14   | `mise-shell-activate` (`shell`)    | [`[bootstrap.mise_shell_activate]`](/bootstrap/shell.html)                                                                                                                                       |                                 |
| 15   | `macos-defaults` (`defaults`)      | [`[bootstrap.settings.macos]`](/bootstrap/macos-defaults.html)                                                                                                                                   | `pre-defaults`, `post-defaults` |
| 16   | `macos-launchd-agents` (`launchd`) | [`[bootstrap.macos.launchd.agents]`](/bootstrap/launchd.html)                                                                                                                                    |                                 |
| 17   | `macos-launchd-daemons`            | [`[bootstrap.macos.launchd.daemons]`](/bootstrap/launchd.html#launchdaemons)                                                                                                                     |                                 |
| 18   | `linux-systemd-units` (`systemd`)  | [`[bootstrap.linux.systemd.units]`](/bootstrap/systemd.html)                                                                                                                                     |                                 |
| 19   | `user`                             | [`[bootstrap.user]`](/bootstrap/shell.html#set-your-login-shell)                                                                                                                                 | `pre-user`, `post-user`         |
| 20   | `tools`                            | `[tools]`, as `mise install` would, then [`[bootstrap.tools]`](/bootstrap/account-tools.html) for other accounts                                                                                 | `pre-tools`, `post-tools`       |
| 21   | `dotfiles`                         | `[dotfiles]` entries with `requires_tools = true`                                                                                                                                                |                                 |
| 22   | `packages`                         | Packages from [package manager plugins](/bootstrap/packages/plugins.html)                                                                                                                        |                                 |
| 23   | `settings`                         | [`[bootstrap.settings]`](/bootstrap/settings-plugins.html) through [bootstrap settings plugins](/bootstrap/settings-plugins.html), and [`[bootstrap.settings.git]`](/bootstrap/git-config.html)  |                                 |
| 24   | `services`                         | User services with `requires_tools = true`                                                                                                                                                       |                                 |
| 25   | `task`                             | The [`bootstrap` task](#the-bootstrap-task), if one exists                                                                                                                                       |                                 |
| 26   | `final-hook`                       |                                                                                                                                                                                                  | `final`                         |

In step 5, the `pre-packages` hook runs before mise adds apt sources.

The `post-packages` hook runs right after step 5, unless a package in
`[bootstrap.packages]` comes from a package manager plugin. Then it runs after
step 22 instead, once those packages are installed. Steps 21 and 24 run even
with `--skip tools`.

### Reruns and failures

The declarative parts compare the configuration with the machine and change only
what differs. Hooks and the `bootstrap` task run every time, so make them safe
to repeat. A run is a sequence, not a transaction: if a later step fails,
earlier changes stay. Fix the reported failure and run `mise bootstrap` again.

### History checkpoints

Once at least one file is [tracked](/dotfiles/history.html), or history already
exists, every run that changes something records checkpoints of your tracked
files before and after it, so [`mise dot undo`](/cli/dotfiles/undo.html) can
reverse what the run wrote to them. That covers `mise bootstrap`, each
`mise bootstrap <part> apply`, and other commands that change files or bootstrap
config in place, such as `mise dot add`, `mise dot edit`,
`mise bootstrap packages use`, and `mise bootstrap unapply`. A bootstrap with
nothing tracked does not start a history, dry runs record nothing, and
[`history.enabled = false`](/configuration/settings.html#history.enabled) turns
recording off.

## Choose what runs

`--only` runs only the parts you name, and `--skip` runs everything except them.
Both take the part names from the [run order](#how-it-runs), repeated or
comma-separated, and you cannot combine them:

```sh
mise bootstrap --only dotfiles,tools --dry-run
mise bootstrap --only dotfiles,tools
mise bootstrap --skip tools,task
```

Select every part your change depends on. `--only services` does not install the
packages or unit files that supply those services, and a new account used as a
file owner needs both `accounts` and `files`.

These flags change what the selected parts do:

| Flag               | Effect                                                                                                                                                        |
| ------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `--update`         | Fast-forward a [global config checkout](/bootstrap/from-repository.html), refresh package metadata, and update [declared repositories](/bootstrap/repos.html) |
| `--upgrade`        | Also upgrade installed packages and tools, within package pins and tool version ranges, as `mise bootstrap packages upgrade` and `mise upgrade` do            |
| `--self-update`    | Run `mise self-update` first, then run the bootstrap with the new version; if the update fails, nothing is applied                                            |
| `--force-dotfiles` | Replace existing files that conflict with whole-file `[dotfiles]` entries, keeping [backups](/dotfiles/managed.html#backups)                                  |
| `--prune-dotfiles` | Remove files that dotfile groups and directory copies deployed and no active entry deploys now, like `mise dot apply --prune`                                 |
| `--skip-dirty`     | Skip `[bootstrap.repos]` checkouts with local changes instead of failing                                                                                      |
| `--prompt-secrets` | Prompt for [secret inputs](/bootstrap/secrets.html) missing from the environment                                                                              |
| `--prompt-vars`    | Ask for [`[vars]` with a `prompt`](/configuration/vars.html#prompt) that have no saved answer                                                                 |
| `--save-env`       | Save the environments of `-E` or `MISE_ENV` to `miserc.local.toml`, so later runs select them without `-E`                                                    |
| `-y`, `--yes`      | Apply without confirmation prompts                                                                                                                            |

How `--update` refreshes package metadata depends on the package manager, and
some managers have nothing to refresh; see
[Apply packages](/bootstrap/packages/#apply-or-record-packages). `--upgrade`
does not update mise itself, repositories, or container images, and does not
restart services. `--self-update` is skipped by `--dry-run`.

## Leave out an inherited entry {#skip}

Set `skip = true` to drop one entry that a lower config declares, for example on
a machine that shares `~/.config/mise/config.toml` with others but should not get
everything in it. In `~/.config/mise/config.local.toml`:

```toml
[bootstrap.packages]
"apt:docker.io" = { skip = true }

[bootstrap.files."/etc/nginx/nginx.conf"]
skip = true

[bootstrap.services.nginx]
skip = true
```

mise then does nothing with what the entry names: it does not install, create,
change, start, stop, or delete it, and status and plan output leave it out. This
differs from `state = "absent"`, which removes it. Anything mise set up earlier
stays as it is, and `mise bootstrap packages prune` still keeps a skipped
package. Naming a skipped package, as in
`mise bootstrap packages apply apt:docker.io`, still installs it.

`skip` works in these tables, and needs none of the entry's other keys:

- `[bootstrap.packages]`
- `[bootstrap.files]` and `[bootstrap.directories]`
- `[bootstrap.repos]`
- `[bootstrap.services]`
- `[bootstrap.compose]`
- `[bootstrap.linux.systemd.units]`
- `[bootstrap.macos.launchd.agents]` and `[bootstrap.macos.launchd.daemons]`

A reference to a skipped entry is ignored instead of failing the apply: a file or
directory does not `notify` a skipped service, and a Compose project does not
wait for a skipped entry in its `depends_on`. Skipping something does not skip
what needs it, so skip those entries too.

A skipped systemd unit or LaunchAgent keeps its name: a user-scope
`[bootstrap.services]` entry with the same name is still rejected, so it cannot
overwrite what is installed.

For packages, use the same key as the inherited entry. A prefixed key such as
`"apt:jq"` also skips an unprefixed `jq` entry that would install through `apt`.
A skip keeps the `names` of the entry it replaces from a lower config. If you
replace the only declaration of a package in place, leave its `names` on the
skip, so that prune still knows which package to keep.
On files, directories, and packages, a skip with `os` (and, for packages, `env`)
applies only where the selector matches. Naming a package on the command line,
as in `mise bootstrap packages apply apt:jq`, still installs it.

## Preview and inspect {#previewing-changes}

`mise bootstrap --dry-run` previews the selected parts. It lists the changes each
part would make, and it prints hook commands and the `bootstrap` task instead of
running them. It does not render `[dotfiles]` templates, but it does render
`[bootstrap.files]` content templates (`template = true`) to compare them with
the files on disk, so an `exec()` call in one of them runs during the dry run,
as it does for `mise bootstrap plan` and `mise bootstrap status`. See
[Templates that run commands](#templates-that-run-commands).

A dry run is not a way to look at a config without running its code. It loads
the config like every other mise command, and that runs the `exec()` calls in
`[vars]` and `[env]`, `_.source` scripts, and env plugins. The preview needs
their values, for example to list the version that
<code v-pre>node = "{{ vars.node_version }}"</code> installs. Keep those commands
free of side effects, and read a config you don't trust before you
[trust](/security.html#configuration-trust) it.

### Plan declarative resources

`mise bootstrap plan` lists the changes to declarative resources in dependency
order: accounts, packages (including packages from plugins), system files and
directories, system and user services, firewall policy and rules, Compose
projects, and Git repositories (`create` to clone, `update` to pull). Commands
in `[bootstrap.hooks]` are listed with the action `run` and a `hook_phase`,
since a command cannot be diffed; they run on every bootstrap, so they do not
count as changes. The [`on_change` commands](/bootstrap/files.html#run-a-command-after-a-change)
of files and directories are listed with the action `run` only while they are
due, and do count. The plan does not cover dotfiles, shell activation, macOS
defaults, LaunchAgents and LaunchDaemons, systemd user units, the login shell,
tools, or the `bootstrap` task. Use `mise bootstrap --dry-run` for those.

```sh
mise bootstrap plan
mise bootstrap plan --json
mise bootstrap plan --detailed-exitcode
mise bootstrap plan --unprivileged   # never ask for sudo; root-only state is unknown
```

With `--detailed-exitcode`, the exit code reports what the plan found:

| Exit code | Meaning                                     |
| --------- | ------------------------------------------- |
| 0         | Nothing would change                        |
| 2         | The plan has changes                        |
| 1         | Planning failed, or a resource is `unknown` |

A resource is `unknown` when mise cannot reach its declared state on its own,
for example a package whose manager is unavailable on this platform or cannot
install the requested version, or a repository with local changes, which
bootstrap refuses to touch (`--skip-dirty` leaves it unchanged and moves on).
mise reports it instead of skipping it, so you can resolve it by hand.

### Check state {#inspecting-state}

```sh
mise bootstrap status
mise bootstrap status --missing   # exit 1 if anything differs from the config
mise bootstrap status --json
mise bootstrap status --last-applied   # only the record of the last apply
```

`status` lists every configured part, the tools in `[tools]`, and the system
dependencies that installed tools need. `--missing` still lists everything and
only changes the exit code, which suits CI. Each part also has its own `status`
subcommand, such as `mise bootstrap packages status`, and
[`mise dot status`](/cli/dotfiles/status.html) covers dotfiles and their
history. The exception is `[bootstrap.settings]` plugin sections, which only
[`mise bootstrap settings status`](/bootstrap/settings-plugins.html) checks.

### Check machine health

A machine can match its configuration and still need updates. Declare checks
in `mise.toml` and run them with `mise bootstrap health`. Applying bootstrap,
previewing changes and running `mise bootstrap status` never run these checks.

```toml
[bootstrap.health]
os_updates = true

[bootstrap.health.postgres]
run = "pg_isready -t 5"
```

`os_updates` reads the local update list on macOS or simulates an APT upgrade
on Linux. It counts held-back upgrades too. It warns when updates are
available or the list cannot be read,
including on unsupported systems. Keep the list current separately. The check
doesn't refresh it or install anything.

Each named check runs a program from trusted config with the caller's working
directory and environment. Quote arguments with spaces. mise splits the words
without starting a shell, closes standard input and discards both output
streams. A more local config replaces a check of the same name. Independent
bootstrap roots must agree on checks with the same name. Set
`os_updates = false` to turn off an inherited update check.

Exit 0 means `ok`, 1 means `warn`, and any other exit or a program that cannot
start means `fail`. A check that takes longer than 15 seconds or writes more
than 4 MiB across both output streams gets a warning.
Use short, read-only commands.

`mise bootstrap health --json` writes an array of results with `name`, `state`
and `text`. Read it even on a nonzero exit. Both output formats exit 2 for
any failure, 1 for warnings alone and 0 otherwise. With no checks the array
is empty.

### Last applied {#last-applied}

Every `mise bootstrap` that applies changes and finishes without an error,
including one started by [`mise bootstrap remote`](/bootstrap/remote.html),
writes a small record of the run. `mise bootstrap status` ends with it, and
`--last-applied` shows only the record:

```sh
mise bootstrap status --last-applied
mise bootstrap status --last-applied --json
```

<!-- cli: skip -->

```text
2h ago (2026-11-28T21:03:00Z) by me@laptop with mise 2026.11.5, env mac-ci, commit bfb7b1f: 3 changed, 41 unchanged
```

The record holds the mise version, the time, the user who applied it, the
selected config environments, a hash of the config files as they are at the
end of the run (including any the dotfiles step wrote), the parts
named by `--only` or `--skip`, and resource counts per kind (changed,
unchanged, and unknown) from the plan taken right before the run. A remote run
adds the source's Git commit, whether a local checkout was dirty, and the
`user@host` that started it.

Taking that plan renders templates, so a run has no resource counts when it
skips `files`, when a config file calls `exec()`, or when a `[bootstrap.files]`
entry is a template: a command a template runs must not run a second time. The
record never holds secrets or file contents. A dry run, a failed run, or a run
where a confirmation was declined writes nothing.

mise writes it to a root-owned file when it can do so without a password
prompt, that is when it runs as root or `sudo -n` works (for example right
after the run used sudo):

| Platform | Location                                    |
| -------- | ------------------------------------------- |
| macOS    | `/var/db/mise/bootstrap/last-applied.json`  |
| Linux    | `/var/lib/mise/bootstrap/last-applied.json` |

Otherwise it goes to `$MISE_STATE_DIR/bootstrap/last-applied.json`, normally
`~/.local/state/mise/bootstrap/last-applied.json`. Readers show whichever is
newer.

Writing the record prints nothing, also when sudo refuses the write and the
record goes to the per-user file. `MISE_DEBUG=1` shows the command mise ran
with `sudo -n` and what sudo answered.

### Follow-up items

If a run leaves something for you to do, such as starting a new login session
after a login shell change or handling a part mise had to skip on this machine,
`mise bootstrap` ends with a `bootstrap: follow-up` list. A dry run prints
`bootstrap: follow-up if applied` instead. mise prints the list even when a
later step fails. Sections named for another OS, such as
`[bootstrap.linux.systemd.units]` on macOS, are ignored and not listed.

## Hooks

Hooks run commands at named points in a run. Set a phase to a command string,
an array of commands, or a table with `run`:

```toml
[bootstrap.hooks]
post-defaults = "killall Dock || true"

[bootstrap.hooks.post-tools]
run = [
  "mise exec -- node --version",
  "mise exec -- python --version",
]

[bootstrap.hooks.final]
run = "mise exec -- gh auth status"
```

On Windows, `run_windows` replaces `run`. A table with only `run_windows` does
nothing on other platforms:

```toml
[bootstrap.hooks.post-tools]
run = "mise exec -- node --version"
run_windows = "mise exec -- node.exe --version"
```

A table can also set `description`. `mise bootstrap` prints it in place of the
command, which is useful when the command is a long script:

```toml
[bootstrap.hooks.final]
description = "Remove the root copy of pam_reattach if Homebrew removed the module"
run = '''
copy=/usr/local/lib/pam/pam_reattach.so
if [ ! -e /opt/homebrew/lib/pam/pam_reattach.so ] && [ -e "$copy" ]; then
  sudo rm -f "$copy"
fi
'''
```

Without a `description`, mise prints `$` and the first line of the command, cut
to the width of the terminal, as it does for [tasks](/tasks/). With a `run`
array, the description is printed once, before the first command. `--verbose`
prints each full command, and so does `--dry-run`, which shows what a real run
would execute. When a config file and a file it
[includes](/configuration.html#include) both have a hook for the same phase,
mise runs the included file's commands first, then the file's own, and prints
them without the descriptions.

The phases are `pre-packages`, `post-packages`, `pre-repos`, `post-repos`,
`pre-dotfiles`, `post-dotfiles`, `pre-defaults`, `post-defaults`, `pre-user`,
`post-user`, `pre-tools`, `post-tools`, and `final`. The
[run order](#how-it-runs) shows where each one runs. Hooks from every config
file are combined, global config first, so a global config can set up the
machine while a project adds its own commands.

Hooks run during `mise bootstrap`. The `pre-dotfiles` and `post-dotfiles` hooks
also run around [`mise dot apply`](/cli/dotfiles/apply.html). Other part
subcommands, such as `mise bootstrap repos apply`, do not run hooks, and
`--no-hooks`, `MISE_NO_HOOKS=1`, and [safe mode](/security.html#safe-mode) skip
them all.

Each command runs with the shell from
[`unix_default_inline_shell_args`](/configuration/settings.html#unix_default_inline_shell_args)
(or
[`windows_default_inline_shell_args`](/configuration/settings.html#windows_default_inline_shell_args)),
as inline tasks do. A failing hook stops the run, and a dry run prints each
command instead of running it. A dry run does not call `exec()` in a hook
command, so it prints a hook that calls it as written, along with the render
error. A hook that reads a var computed with `exec()` shows the var's value,
because [loading the config computes it](#previewing-changes). The exception is
a var that the `[dotfiles]` step would add or change by writing mise config: a
dry run does not compute it, and prints the hook as written.

Hooks run in mise's own environment, not a task environment, so a command that
needs tools from `[tools]` should go through `mise exec --`, as above, or move
to the [`bootstrap` task](#the-bootstrap-task). For the same reason, `[env]`
values are not set in a hook. A `mise` that a hook starts does use the
environments selected with `-E` or `MISE_ENV`, and `MISE_ENV` in the hook lists
the active ones.

Hook commands are [Tera templates](/templates.html) rendered with the declaring
config's context, such as <code v-pre>{{ config_root }}</code>,
<code v-pre>{{ xdg_config_home }}</code>, and <code v-pre>{{ vars.name }}</code>.

These hooks run on the machine being bootstrapped, so in a
[remote run](/bootstrap/remote.html) they run on each host. For commands that
run on your own machine before and after a remote run, or around each host, see
[`[bootstrap.remote.hooks]`](/bootstrap/remote-fleet.html#controller-hooks).

### Run a hook as root {#run-as-root}

Hooks run as the user running mise. Set `run_as = "root"` on a hook that needs
root:

```toml
[bootstrap.hooks.post-packages]
run = "systemctl daemon-reload"
run_as = "root"
```

mise then elevates the command the way it does for its own steps, with `sudo`,
`run0`, or `doas`, and follows the
[`system_packages.sudo`](/configuration/settings.html#system_packages.sudo) and
[`system_packages.elevate_with`](/configuration/settings.html#system_packages.elevate_with)
settings. When mise already runs as root, as in a container or in
[pull mode](/bootstrap/pull.html), the command runs directly, so the machine does
not need `sudo`. That is the difference from writing `sudo` in the command.

The whole command runs as root, with the environment that `sudo` gives it.
[`on_change`](/bootstrap/files.html#run-a-command-after-a-change) takes the same
key. On Windows the key does nothing.

mise versions without `run_as = "root"` warn and leave the hook out, and the rest
of the bootstrap goes on. Versions from before `run_as` warn and run the command
without root. Set [`min_version`](/configuration.html#minimum-mise-version) so
that they stop instead.

### Run a hook as the bootstrap user {#run-as}

When [pull mode](/bootstrap/pull.html#user) acts for an account, hooks run as
root, from a checkout that the account cannot read. Set `run_as` on a hook that
belongs to the account, such as a script that writes to its home:

```toml
[bootstrap.hooks.post-tools]
run = "./scripts/setup-account.sh"
run_as = "bootstrap-user"
```

Root then runs the hook the way it runs the account's other parts: as the
account, in [the account's copy of the checkout](/bootstrap/pull.html#how-per-user-parts-run),
with `HOME` and `USER` from its account entry. The command can read other files
in the repository, <code v-pre>{{ config_root }}</code> is that copy, and
`mise exec --` finds the tools that the account's `[tools]` step installed. To
run a task as the account, start it from the hook, as in
`run = "mise run setup-account"`.

Declare the hook in the repository. That is the configuration the account gets a
copy of, so mise refuses a `run_as` hook from root's global configuration or
from `/etc/mise`.

When the account runs `mise bootstrap` itself, or
[`mise bootstrap remote`](/bootstrap/remote.html) logs in as it, hooks already
run as the account and `run_as` changes nothing. When root runs the bootstrap
and acts for no account, as in pull mode without `--user` or with
`sudo mise bootstrap`, a run that includes such a hook fails before it applies
anything. If an earlier step of the run adds the hook to the configuration, the
run fails when it reaches the hook. A dry run prints the account after the
command.

mise versions without `run_as` warn about an unknown key and run the hook as
root, so set [`min_version`](/configuration.html#minimum-mise-version) in a
configuration that uses it.

## The bootstrap task

After the other parts, `mise bootstrap` runs the task named `bootstrap` if one
exists, such as a `[tasks.bootstrap]` table. It runs like any other
[task](/tasks/), with the tools from `[tools]` available.

Use the declarative sections when mise can check and apply the state. Use the
task for setup they do not cover, such as checking authentication or seeding
local data:

```toml
[tasks.bootstrap]
run = [
  "install -d -m 700 ~/.ssh",
  "gh auth status",
]
```

The task runs on every `mise bootstrap`, so guard steps that should happen only
once. On machines that share a [setup repository](/bootstrap/setup.html),
adoption runs it once the files are restored. A shared change that
`mise dot pull` or the watcher restores does not run it; run `mise bootstrap` to
apply the change and run the task. `--skip task` leaves it out.

A project file with only `[tasks]` loads without trust, and its tasks can
replace yours by name. mise therefore runs the `bootstrap` task only when it and
every task it reaches (its `depends`, and tasks its `run` entries name) come
from the global config or a trusted project. Other project tasks do not matter.

A task file is judged by where mise found it: a project file that is a symlink
into `~/.config/mise/tasks` is a task of that project, not a global one. If the
task or a dependency is untrusted, the run stops at this step with an error that
names the untrusted file. Trust the project, run `mise bootstrap` from another
directory, or pass `--skip task`.

## Templates

Not every value under `[bootstrap]` is a [Tera template](/templates.html). These
are rendered:

| Where                                                                        | What is rendered                                                      |
| ---------------------------------------------------------------------------- | --------------------------------------------------------------------- |
| [`[bootstrap.linux.systemd.units]`](/bootstrap/systemd.html)                 | Every string value in a unit                                          |
| [`[bootstrap.macos.launchd.agents]`](/bootstrap/launchd.html)                | Every string value in an agent                                        |
| [`[bootstrap.macos.launchd.daemons]`](/bootstrap/launchd.html#launchdaemons) | Every string value in a daemon                                        |
| [`[bootstrap.compose]`](/bootstrap/compose.html)                             | Text and list values in a Compose project, not fields such as `state` |
| [`[bootstrap.hooks]`](#hooks)                                                | The hook command                                                      |
| [`[bootstrap.settings.host]`](/bootstrap/host.html)                          | The hostname and timezone                                             |
| [`[bootstrap.windows.environment]`](/bootstrap/windows-environment.html)     | Text values of variables, and directories                             |
| [`[bootstrap.files]`](/bootstrap/files.html)                                 | File content, only with `template = true`                             |
| [`[dotfiles]`](/dotfiles.html)                                               | File content, only with `mode = "template"` or `template = "tera"`    |
| [`[bootstrap.repeat]`](/bootstrap/repeat.html)                               | Every key and string, with `repeat.item`; file content as above       |

Everything else, including section keys, package specs, repository paths, and
macOS defaults, is used exactly as written.

Rendering uses the template context of the config file that declared the entry,
so <code v-pre>{{ config_root }}</code> does not depend on where you run
`mise bootstrap`. In units, agents, Compose projects, and hooks it is the
config's root: the project directory, or `MISE_GLOBAL_CONFIG_ROOT` (default
`$HOME`) for the global config. In `[bootstrap.files]` content templates it is
the directory that contains the declaring file; see
[render content as a template](/bootstrap/files.html#render-content-as-a-template).

A managed file's content template also gets <code v-pre>{{ target }}</code>.
Every bootstrap template gets <code v-pre>{{ bootstrap.host }}</code>, the
machine being set up, with the inventory values and `vars` of a
[remote host](/bootstrap/remote.html#per-host-values). `[bootstrap.files]` templates and
`[dotfiles]` entries with `mode = "template"` can call
<code v-pre>{{ secret(name="...") }}</code>; block, line, and merge edits with
`template = "tera"` cannot.

Values without template syntax skip the renderer, so a literal `%h`, `%i`, or
`$HOME` in a unit, agent, or Compose project reaches the generated file
unchanged. Any `~` expansion a section documents still happens afterwards.

### Templates that run commands

<code v-pre>{{ exec(...) }}</code> works in `[bootstrap.hooks]` and in file
content templates, but not in unit, agent, or Compose values. Unit, agent, and
Compose values render the same way for `status`, `plan`, `--dry-run`, and
`apply`, so mise leaves `exec()` out of them to keep those commands from running
anything. File content templates do not have that protection: mise renders them
to compare their output with the file on disk, and their `exec()` calls run
then. `[vars]` and `[env]` are rendered when the config loads:

| Template                     | Read-only commands that render it                                                         |
| ---------------------------- | ----------------------------------------------------------------------------------------- |
| `[vars]` and `[env]`         | Every command that loads the config, a dry run included                                   |
| `[bootstrap.files]` content  | `mise bootstrap status`, `mise bootstrap plan`, and `mise bootstrap --dry-run`            |
| `[dotfiles]` content         | `mise bootstrap status` and `mise dot status`, but not a dry run                          |
| `[bootstrap.hooks]` commands | A dry run, with `exec()` disabled; a hook that calls it is printed unrendered with a note |

## Next steps

- [Set up a machine](/bootstrap/setup.html) walks through tracking dotfiles,
  declaring tools and packages, and bringing a second machine to the same
  state.
- [Machine modules](/bootstrap/modules.html) groups optional setup into config
  environments that each machine selects, and removes a module's resources with
  `mise bootstrap unapply`.
- [Remote hosts](/bootstrap/remote.html) applies the same configuration to
  other machines over SSH.
- To change a dotfile that mise deploys, see
  [Adopt files and capture edits](/dotfiles/managed.html#capturing-changes). To
  add packages from the command line, see
  [`mise bootstrap packages use`](/cli/bootstrap/packages/use.html).
