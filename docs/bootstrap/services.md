---
description: "Run your own programs and mise's built-in services in the background, or start and enable existing Linux units and Windows services."
socialDescription: "Run background services for your user, or manage existing Linux units and Windows services."
---

# Services

Use `[bootstrap.services]` to keep a program running in the background as your
user on Linux, macOS, and Windows, or to start, stop, and enable the Linux
systemd units and Windows services that are already installed. Several
bootstrap sections can run something in the background; pick the one that fits:

| You want to                                                           | Use                                                                          |
| --------------------------------------------------------------------- | ---------------------------------------------------------------------------- |
| Run one program in the background on Linux, macOS, and Windows        | A [user service](#user-services) (`scope = "user"`)                          |
| Save dotfile edits or update tools in the background                  | A [built-in service](#built-in-services)                                     |
| Start, stop, or enable a systemd unit or an installed Windows service | A [system service](#system-services)                                         |
| Start, stop, or enable a systemd user unit that a package provides    | An [existing user unit](#existing-user-units)                                |
| Use systemd features such as timers, dependencies, or hardening       | [`[bootstrap.linux.systemd.units]`](/bootstrap/systemd.html)                 |
| Use launchd features such as calendar schedules or queue directories  | [`[bootstrap.macos.launchd.agents]`](/bootstrap/launchd.html)                |
| Run a program at boot on macOS, as root or a service account          | [`[bootstrap.macos.launchd.daemons]`](/bootstrap/launchd.html#launchdaemons) |
| Run services of another device or program, such as a console or a NAS | A [service of a plugin](#plugin-services)                                    |
| Run containers                                                        | [`[bootstrap.compose]`](/bootstrap/compose.html)                             |
| Run a project's database or development server while you work on it   | [`[daemons]`](/daemons.html)                                                 |

## User services

A user service runs a program as you, starts it when you log in, and restarts
it after a failure. mise writes the service definition your platform's service
manager expects, without root.

### Run your own program

Set `scope = "user"` and the command to run, then start it with
[`mise bootstrap services apply`](/cli/bootstrap/services/apply.html) and check
it with [`mise bootstrap services status`](/cli/bootstrap/services/status.html).
This example assumes `my-agent` is installed at that path:

```toml
[bootstrap.services.my-agent]
scope = "user"
command = "~/.local/bin/my-agent --serve"
```

```sh
mise bootstrap services apply
mise bootstrap services status
```

mise creates a definition for your platform and starts the service:

| Platform | Definition                                                                               | Manager            |
| -------- | ---------------------------------------------------------------------------------------- | ------------------ |
| Linux    | `~/.config/systemd/user/dev.mise.<name>.service`                                         | `systemctl --user` |
| macOS    | `~/Library/LaunchAgents/dev.mise.<name>.plist`                                           | `launchctl`        |
| Windows  | Scheduled Task `mise\<name>`, with its definition under `$MISE_STATE_DIR/user-services/` | `schtasks`         |

mise runs `command` directly, not through a shell, so pipes, redirection, and
globs do not work there; put such a command in a script or run `sh -c '...'`.
A leading `~/` in the program path is expanded.

On Linux, the command becomes the unit's `ExecStart=` line, so systemd expands
`$VAR`, `${VAR}`, and specifiers such as `%h`; write `$$` or `%%` for a literal
`$` or `%`. launchd on macOS receives the words unchanged, so a command meant
for both platforms should not rely on `$VAR` or `%` specifiers; write the
values out, or set the variables the program reads in `environment`.
Windows has no such specifiers either. Limit a command that needs them to Linux
with [`os = ["linux"]`](#os).

The service does not get your shell's mise activation, so tools from `[tools]`
are not on its `PATH`. Use absolute paths, or run the tool through
[`mise exec`](/cli/exec.html), and add `requires_tools = true` so that the full
`mise bootstrap` installs your tools before it starts the service.

[Set up a development stack](/daemons/development-stack.html#keep-the-supervisor-available-at-login)
shows a complete example: a user service that keeps the Pitchfork supervisor
running from login.

### Restart a server after an upgrade {#restart-after-upgrade}

A running process keeps its old version after `mise up` upgrades its tool, and
a tool's `postinstall` runs
[too early to restart it](/hooks.html#preinstall-postinstall-hook). To keep
`mise up` as the only command you run, run the server as a
[pitchfork](https://pitchfork.jdx.dev/) daemon that watches the tool's `latest`
directory. For a tool declared in your
[global config](/configuration.html#global-config) as `"github:acme/my-server" = "latest"`:

<!-- schema: skip -->

```toml [~/.config/pitchfork/config.toml]
[daemons.my-server]
run = "my-server serve"
mise = true
boot_start = true
watch = ["~/.local/share/mise/installs/github-acme-my-server/latest"]
```

Start it once with `pitchfork start my-server`; `boot_start` takes care of later
boots.

`mise up` points `latest` at the new version after it installs, and pitchfork
restarts the daemon when it does. This needs pitchfork 2.39 or later, with its
supervisor running, for example as the user service above.

The watched path is `latest` inside the tool's directory under `installs/`. That
directory's name comes from the tool name but does not always match it, so list
`~/.local/share/mise/installs/` to find yours. If you have moved the
[installs directory](/directories.html#local-share-mise-installs), use that path
instead. Do not build the path from
[`mise where`](/cli/where.html), which can print a directory elsewhere with the
[identity install layout](/dev-tools/install-layout.html). To
run a command each time the new process is ready, use pitchfork's
[`on_ready` hook](https://pitchfork.jdx.dev/guides/lifecycle-hooks#on_ready).

### Existing user units {#existing-user-units}

Some packages install systemd user units, such as `gnome-keyring-daemon` from
`gnome-keyring`. To start and enable one without writing a definition of your
own, set `scope = "user"` and leave out `command` and `builtin`:

```toml
[bootstrap.packages]
"pacman:gnome-keyring" = "latest"

[bootstrap.services.gnome-keyring-daemon]
scope = "user"
state = "running"
enabled = true
```

mise runs `systemctl --user` against the unit that already exists, which
needs no root, and writes no `dev.mise.*` unit. A name without a unit suffix
gets `.service`; sockets and timers such as `gnome-keyring-daemon.socket` work
too. `state`, `enabled`, and `masked` behave as they do for
[system services](#system-service-options). `command`, `builtin`,
`description`, `restart`, `environment`, `working_directory`,
`requires_tools`, and `state = "absent"` configure a definition, so they are
rejected here; add a `command` to define the service instead.

This is Linux-only. mise does not guess when the unit is missing or the user
manager is unavailable, such as in a container without a login session: status
and plans report the service as `unknown`, and apply fails.
[Pull mode](/bootstrap/pull.html#user-units) skips the unit instead when its
account has no running user manager. `mise bootstrap`
applies packages before services, so one configuration can install the package
and start its unit. Managed files cannot [`notify`](/bootstrap/files.html#restart-a-service-after-a-change)
a user unit.

### Built-in services

A built-in service runs mise itself. Name it with `builtin`, which also implies
`scope = "user"`:

```toml
[bootstrap.services.mise-history]
builtin = "history-watch"
```

| `builtin`         | What it does                                                                       | Guide                                                        |
| ----------------- | ---------------------------------------------------------------------------------- | ------------------------------------------------------------ |
| `"history-watch"` | Runs `mise dot watch`, which saves edits to your tracked files as you make them    | [Automatic saves](/dotfiles/history.html#automatic-saves)    |
| `"tool-update"`   | Checks tools that set `auto_update` once an hour and updates the ones that are due | [Automatic tool updates](/dev-tools/#automatic-tool-updates) |

Both run at low priority, restart after a failure, and need no `command`.
Declare them in your global config, `~/.config/mise/config.toml`, because they
act on your whole account rather than one project. A built-in service starts in
the services step of `mise bootstrap`, before tools are installed, because it
needs only mise.

### Install mise at a permanent path {#durable-executable}

Built-in services run mise, so the service definition records the absolute
path of a mise binary that must stay in place after setup. mise uses the
binary that is running, unless it lives in a temporary or remote staging
directory; then it uses a permanent `mise` on `PATH`. If it finds none, status
reports `unknown: no durable mise executable; install mise on this host first`
and mise leaves the service unwritten. Install mise on the host and apply
again; for [remote bootstrap](/bootstrap/remote.html), pass `--install-mise`.

### User service options

| Key                 | Values                                                                                                                        | Default                                       |
| ------------------- | ----------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------- |
| `scope`             | `"user"` or `"system"`                                                                                                        | `"user"` with `builtin`, otherwise `"system"` |
| `os`                | Platforms the service is for, such as `["linux", "macos/arm64"]`; see [Choose platforms](#os)                                 | every platform                                |
| `command`           | Command line to run                                                                                                           | Required unless `builtin` is set              |
| `builtin`           | `"history-watch"` or `"tool-update"`                                                                                          |                                               |
| `description`       | Text the service manager shows                                                                                                |                                               |
| `restart`           | `"on-failure"`, `"always"`, or `"never"`                                                                                      | `"on-failure"`                                |
| `environment`       | Table of environment variables, such as `{ LOG_LEVEL = "info" }`                                                              |                                               |
| `working_directory` | Directory to run in; `~` is expanded                                                                                          |                                               |
| `state`             | `"running"`, `"stopped"` (installed but not running), or `"absent"`                                                           | `"running"`                                   |
| `enabled`           | `true` starts the service at login                                                                                            | `true`                                        |
| `requires_tools`    | `true` starts the service after `mise bootstrap` installs `[tools]` and plugin packages                                       | `false`                                       |
| `requires_paths`    | Absolute paths needed before starting a systemd service. See [Wait for registration](/bootstrap/services.html#requires-paths) | `[]`                                          |
| `restart_when`      | A check that must pass before mise restarts the running service; see [Restart only when it is safe](#restart-when)            |                                               |

`command`, `builtin`, `description`, `restart`, `environment`,
`working_directory`, `requires_tools`, and `state = "absent"` apply only to user
services. An error that names one of them usually means the entry is missing
`scope = "user"`. User services cannot set `masked` or `on_change`, and
[`notify`](/bootstrap/files.html#restart-a-service-after-a-change) from
managed files reaches system services only.

Names may contain only letters, numbers, `.`, `_`, and `-`. A name cannot also
appear in `[bootstrap.linux.systemd.units]` or
`[bootstrap.macos.launchd.agents]`, because both would manage the same
definition. That includes a systemd timer: applying a service removes a timer
of the same name, so [give the timer its own name](/bootstrap/systemd.html#how-configs-combine).
A user service with `state = "absent"` may share its name with a timer that
replaces it, or with a unit that is absent too, unless it sets `restart_when`:
the other entry would remove the service without waiting for that check.
A service whose [`os`](#os) leaves out Linux may share its name with a systemd
unit, and one that leaves out macOS with a LaunchAgent.

### Platform differences

On Linux, user services run in your systemd user manager, which starts when you
log in and stops when your last session ends. To keep them running on a server
without a login session, set
[`linger = true`](/bootstrap/accounts.html#linger) on your account in
`[bootstrap.users]`, or run `sudo loginctl enable-linger $USER` once. `restart`
maps to systemd's `Restart=`, with five seconds between attempts.

On macOS, `restart` maps to launchd's `KeepAlive`, and `"on-failure"` uses
`{ SuccessfulExit = false }`. `enabled` controls `RunAtLoad`. launchd also
treats `KeepAlive` as a request to start when loaded, so mise omits `RunAtLoad`
for a stopped service and omits `KeepAlive` when `enabled = false`. A running
service with `enabled = false` starts once on apply, then stays stopped after
it exits until you start it again or enable it.

On Windows, `"always"` and `"on-failure"` both retry a failed run up to three
times, one minute apart. With `enabled = true`, the task also starts at logon.
A successful exit leaves it stopped, so a program that should keep running must
loop on its own. Task Scheduler cannot set environment variables, so a service
that sets `environment` runs through mise, which applies the variables and then
starts `command` directly, without `cmd.exe`. Values and the command are passed
as written, including characters such as `%`, `&`, and `|`. Variable names must
not be empty or contain `=`, and no name or value may contain a NUL character.
This needs mise installed at a [permanent path](#durable-executable); without
one, status reports the service as `unknown`. Without `environment`, the
command runs directly.

Task Scheduler starts a console program in a console of its own. mise hides
that console for built-in services and for services that run through mise for
`environment`, and the console programs they start inherit it instead of
opening windows of their own. A classic Console Host window is hidden. On
Windows 11 24H2, Windows Server 2025, and later, a Windows Terminal console is
replaced with a windowless one: a terminal window can appear at startup until
mise replaces it, and Windows Terminal keeps the disconnected tab if its
profile keeps closed tabs open. On older Windows versions, a Windows Terminal
window can stay visible. A watcher you start from an interactive shell shares
that shell's console, and mise leaves it alone.

### Remove a user service {#remove-and-disable}

`state = "absent"` removes the installed unit, agent, or task, and keeps it
removed while the entry says so. Deleting the declaration instead leaves the
service installed; remove it once with
[`mise bootstrap services remove`](/cli/bootstrap/services/remove.html):

```sh
mise bootstrap services remove my-agent
```

The command works whether or not the service is still declared. If it is, the
next `mise bootstrap` installs it again.
[`mise bootstrap unapply`](/bootstrap/modules.html#remove-a-module-s-resources)
also removes the user services that a machine module declared.

### Troubleshooting user services

If the platform's service manager is unavailable, for example in a container
without a systemd user manager, mise reports user services as `unknown` and
skips them with a warning, which `mise bootstrap` repeats in its follow-up
summary. It writes nothing.

Built-in services have start limits so that a crash loop stops: on Linux,
systemd allows three starts within five minutes and then stops retrying; on
macOS, launchd waits at least five minutes between launches. These limits apply
to both built-in services, not to services you define with `command`. Run
`mise doctor` and read the service's logs, fix the cause, then run
`mise bootstrap services apply` or `mise bootstrap` again, which resets the
limit and starts the service. On Linux you can also restart it directly:

```sh
systemctl --user reset-failed dev.mise.mise-history.service
systemctl --user start dev.mise.mise-history.service
```

Replace `mise-history` with your service's name. If the history watcher runs
but does not save your files, see
[Checking watcher health](/dotfiles/history.html#health).

## System services

System services start, stop, enable, and mask systemd units that a package or a
[managed file](/bootstrap/files.html) provides, and
[Windows services](#windows-services) that are already installed. macOS has
[LaunchDaemons](/bootstrap/launchd.html#launchdaemons) instead. On Linux they
need root: mise uses `sudo` only when a change is needed, and
[`system_packages.sudo = false`](/configuration/settings.html#system_packages.sudo)
forbids it. `mise bootstrap` applies packages and files first and reloads
systemd after file changes, so one configuration can install a unit and start
it:

```toml
[bootstrap.packages]
"apt:docker.io" = "latest"

[bootstrap.services.docker]
state = "running"
enabled = true
```

A name without a unit suffix gets `.service`. Full unit names such as
`postgresql@16-main.service`, sockets, and timers work too. When the unit comes
from a package or file in the same config, preview with the full
`mise bootstrap --dry-run`; `mise bootstrap services apply` on its own does not
install the package or write the file first.

### System service options

| Key              | Values                                                                                                                            | Default               |
| ---------------- | --------------------------------------------------------------------------------------------------------------------------------- | --------------------- |
| `state`          | `"running"`, `"stopped"`, or `"unchanged"`                                                                                        | `"running"`           |
| `enabled`        | `true` starts the unit at boot                                                                                                    | `true`                |
| `masked`         | `true` prevents the unit from starting at all                                                                                     | `false`               |
| `os`             | Platforms the service is for, such as `["linux"]`; see [Choose platforms](#os)                                                    | every platform        |
| `on_change`      | `"reload_or_restart"`, `"reload"`, `"restart"`, or `"none"`                                                                       | `"reload_or_restart"` |
| `requires_paths` | Absolute paths needed before starting a systemd service. See [Wait for registration](/bootstrap/services.html#requires-paths)     | `[]`                  |
| `restart_when`   | A check that must pass before mise reloads, restarts, or stops the active unit; see [Restart only when it is safe](#restart-when) |                       |

### Reload a service when its files change

A managed file or directory can `notify` a system service when mise changes
it; [Restart a service after a change](/bootstrap/files.html#restart-a-service-after-a-change)
covers the file side and which commands run notifications. The service's
`on_change` value chooses what happens to a running unit:

| `on_change`           | Command                       |
| --------------------- | ----------------------------- |
| `"reload_or_restart"` | `systemctl reload-or-restart` |
| `"reload"`            | `systemctl reload`            |
| `"restart"`           | `systemctl restart`           |
| `"none"`              | None                          |

```toml
[bootstrap.services.docker]
on_change = "restart"
```

Before it changes any system service, mise runs one `systemctl daemon-reload`.
A unit that does not exist yet is accepted only when the same run writes its
unit file (or its `name@.service` template) into a systemd unit directory such
as `/etc/systemd/system` through `[bootstrap.files]`, and that file entry lists
the service in `notify`.

### Enable a service without starting it {#enable-without-starting}

`state = "unchanged"` sets only whether the unit starts at boot, and never
starts or stops it. Use it for a unit that should take over later, such as a
login manager that would replace the console you are provisioning from:

```toml
[bootstrap.services.greetd]
state = "unchanged"
enabled = true
```

mise runs `systemctl enable greetd.service` if the unit is not enabled yet, and
nothing once it is, whether or not greetd is running. A managed file that
`notify`s the service does not reload or restart it. The same works for an
[existing user unit](#existing-user-units), such as one that belongs to a
graphical session that has not started yet. `"unchanged"` cannot be combined
with `masked = true`, because masking stops the unit, and it is not available
for user services that mise defines with `command` or `builtin`.

### Stop and disable a service

Deleting a declaration leaves the unit in whatever state it is in. To stop it
and keep it from starting again, keep a declaration. A masked unit must also be
stopped and disabled:

```toml
[bootstrap.services.old-worker]
state = "stopped"
enabled = false
masked = true
```

mise does not guess when a unit is missing, systemd is unavailable, or a unit
cannot be enabled, such as a static unit. Status and plans report the service
as `unknown`, and apply fails instead of running a command that might not be
safe.

### A unit that skips itself {#skipped-by-condition}

Some units decline to start on a host they don't apply to. smartmontools, for
example, has `ConditionVirtualization=no`, so on a VM systemd skips it ("start
condition unmet") and leaves it inactive without marking it failed. When the
last start of a `state = "running"` unit was skipped like this, by an unmet
`Condition*=` setting or an `ExecCondition=` command that exited 1 to 254,
mise does not start it again: status shows it as
`inactive; enabled; skipped by its own condition (start condition unmet)` and
not as drift. When the unit also needs enabling or unmasking, mise starts it
after that: the `daemon-reload` that enabling runs makes systemd forget the
skip, and starting it again records it, so the next status shows it settled. A
managed file that `notify`s the unit also starts it again, because the change
may be what the condition checks. A unit that failed an `Assert*=` check or
exited with an error is still drift, and apply starts it again.

### Windows services {#windows-services}

On Windows, an entry manages a service that is already installed, by its
service name. This starts the OpenSSH server, starts it with Windows from now
on, and restarts it when mise changes its configuration:

```toml
[bootstrap.services.sshd]
state = "running"
enabled = true

[bootstrap.files."C:/ProgramData/ssh/sshd_config"]
source = "./sshd_config"
notify = ["sshd"]
```

The keys have the meaning they have on Linux:

| Key                               | On Windows                                                                                          |
| --------------------------------- | --------------------------------------------------------------------------------------------------- |
| `enabled = true`                  | Startup type "Automatic". One set to "Automatic (Delayed Start)" stays delayed                      |
| `enabled = false`                 | Startup type "Manual": something else can still start it                                            |
| `masked = true`                   | Startup type "Disabled": nothing can start it                                                       |
| `on_change = "reload"`            | The service is told to read its settings again. Fails for a service that does not take that request |
| `on_change = "reload_or_restart"` | Reloads a service that takes that request, and restarts any other, such as `sshd`                   |

Use the service name, such as `sshd`, and not the name that the Services window
shows, such as "OpenSSH SSH Server". `Get-Service` lists both, and
`mise bootstrap services status` says which name to use if you swap them.

Windows cannot stop a service while others that need it are running, so mise
stops those first. After a restart it starts them again; with
`state = "stopped"` they stay stopped. The dry run lists each of them. If one
that you declare has a [`restart_when`](#restart-when) check, mise waits for
that check too, and refuses the change if two different checks would apply. mise
also refuses a restart that would stop a disabled service, because Windows
would not start it again.

Changing a service needs administrator rights, and mise does not ask for them:
run it in a terminal opened with "Run as administrator". Without them, plans
mark the change as `update (needs administrator)` and apply fails before it
changes any service. `status` and `plan` work without administrator rights for
most services.

mise does not install or remove Windows services, and leaves drivers alone.

## Services of plugins <Badge type="warning" text="experimental" /> {#plugin-services}

A [service plugin](/service-plugin-development.html) manages the services of
something mise does not know, such as the apps on a game console. Turn on
[`experimental`](/configuration/settings.html#experimental), install the plugin,
and write its name before the name of the service, with a colon between them:

```toml [mise.toml]
[settings]
experimental = true

[bootstrap.plugins]
ps5-apps = "https://github.com/your-org/mise-ps5-apps"

[bootstrap.services]
"ps5-apps:websrv" = {}
"ps5-apps:ftpsrv" = { state = "stopped" }
```

```sh
mise bootstrap plugins apply
mise bootstrap services status
mise bootstrap services apply
```

mise starts `websrv` if it is stopped, and restarts it if the plugin reports that
it needs a restart, such as after an upgrade. These keys work:

| Key            | Values                                                                                       | Default     |
| -------------- | -------------------------------------------------------------------------------------------- | ----------- |
| `state`        | `"running"` or `"stopped"`                                                                   | `"running"` |
| `on_change`    | `"restart"`, or `"none"` to leave a needed restart to you                                    | `"restart"` |
| `restart_when` | A check that must pass before mise restarts or stops the service; see [below](#restart-when) |             |
| `os`           | The machines that manage the service; see [below](#os)                                       | All         |

A managed file can [`notify`](/bootstrap/files.html#restart-a-service-after-a-change)
the service by its full name, such as `notify = ["ps5-apps:websrv"]`. mise
refuses any other key, such as `enabled` or `masked`, before it changes anything.

`mise bootstrap` applies these services after the packages and settings of
plugins, and not with the other system services. So one run can install an app on
the device and then start it.

If a device does not answer, the state of its services is `unknown`. mise leaves
them alone, applies everything else, and then fails. A restart that a file asked
for is kept for the next apply. In [pull mode](./pull.md), plugins run as root,
and such a run counts as failed, so pull retries it with
[growing waits](/bootstrap/pull.html#when-a-run-fails).

### Names with a colon {#names-with-a-colon}

An entry belongs to a plugin if the text before the first colon can be the name of
a plugin: letters, digits, `-` and `_`. If a unit or Windows service of your
machine has such a name, set `scope = "system"`. A systemd unit's full name, such
as `foo:bar.service`, always means that unit:

```toml
[bootstrap.services]
"foo:bar" = { scope = "system" }
"foo:bar.timer" = {}
```

## Choose platforms {#os}

Set `os` on any service to manage it only on matching
machines. It takes one selector or a list, with the same names as
[OS-specific tools](/dev-tools/tool-options.html#os-specific-tools), such as
`linux`, `macos`, `windows`, `unix`, and `macos/arm64`:

```toml
[bootstrap.services.ssh-agent]
scope = "user"
os = ["linux"]
command = "ssh-agent -D -a %t/ssh-agent.socket"
```

On other machines mise leaves the service alone, as with
[`skip = true`](/bootstrap.html#skip). Status, plan, and dry run do not list it,
and a managed file does not `notify` it. Naming it in
`mise bootstrap services apply` is an error.

If mise already installed a user service on a machine that `os` now leaves out,
it stays installed and keeps running. Remove it there with
[`mise bootstrap services remove <name>`](#remove-and-disable).

mise versions without `os` on services warn about the unknown key and apply the
service on every platform, so set
[`min_version`](/configuration.html#minimum-mise-version) in a config that uses
it.

## Wait for registration {#requires-paths}

A CI runner may need a separate registration step after installation. On Linux,
set `requires_paths` to the files or directories that registration creates:

```toml
[bootstrap.services.runner]
requires_paths = ["/var/lib/runner/.registered"]
```

If a required path is missing, bootstrap still installs managed files and writes
new user units. It reports the first missing path, including on a dry run, and
defers enabling, starting, or restarting the service. Once all paths exist, run
`mise bootstrap` again to activate it. Bootstrap pull retries pending activations even when
the config commit has not changed. For system services, mise retries a permission-denied path check with
non-interactive sudo when available. User services always check as the
current user.

This also works for [systemd user services](/bootstrap/systemd.html).
Declarations for the same unit share prerequisites. A user timer targeting a
waiting service also waits, as do managed units that pull it in through
`wants`, `requires`, or `binds_to`. An ordering rule such as `after` can still
apply independently.

The check applies when mise would enable or start a service. It does not watch for
changes, stop an already running service, or prevent starts outside mise.

## Restart only when it is safe {#restart-when}

Applying a changed service restarts its running process, which interrupts
whatever it is doing: a CI runner loses its job, a queue worker its message.
`restart_when` names a command that must exit 0 before mise restarts, reloads,
or stops a running service. mise runs it until it passes, then applies the
service:

```toml
[bootstrap.macos.launchd.daemons."ci.actions-runner"]
user = "mise-ci"
program = "/opt/mise-ci/actions-runner/run.sh"
run_at_load = true
keep_alive = true
# the runner runs Runner.Worker only while it has a job
restart_when = { run = "! pgrep -f '^/opt/mise-ci/actions-runner/bin/Runner.Worker'", timeout = "15m", on_timeout = "skip" }
```

| Key          | Values                                                                   | Default  |
| ------------ | ------------------------------------------------------------------------ | -------- |
| `run`        | Shell command that exits 0 when the service may be restarted             | Required |
| `timeout`    | How long to keep checking, such as `"15m"` or `"1h"`                     | `"15m"`  |
| `interval`   | How long to wait between checks                                          | `"10s"`  |
| `on_timeout` | `"fail"` or `"skip"`: what happens when the check has not passed in time | `"fail"` |

The check runs only when applying the entry would interrupt a running
process, which includes removing a running service with `state = "absent"`. A
service that is not running, or that is installed for the first time, is
applied at once. Every other entry is applied first, and system services wait
until the user services that don't set `requires_tools` are applied; user
services with `requires_tools` are applied later in the run, after the wait.
If applying a user service fails, mise reports the error at once, still applies
the waiting system services, and then fails. The waiting checks run side by
side,
and each service restarts as soon as its own check passes, so a slow or busy
service holds up no other. Services restart one at a time: when another
service restarted after a check passed, mise runs that check again first, so a
service that took new work in the meantime is not interrupted.

When the timeout passes, mise leaves the service as it is, still running its
old definition. With `on_timeout = "fail"`, the apply fails after the other
entries are applied. With `"skip"`, mise warns, lists the service in the
summary at the end of `mise bootstrap`, and succeeds. Either way, status still
reports the service as changed, so the next apply checks again.

In [pull mode](./pull.md), a restart that a pull skipped makes the next pull
apply the full bootstrap again even if the commit hasn't changed. Pull does not
retry a restart that another run skipped, such as `mise bootstrap remote` or a
`mise bootstrap` you start on the host: that run may have applied a different
commit, other environments, or uncommitted files. The summary of such a run
says so; run the same command again once the service can restart.

mise cannot always tell that a host uses pull mode with a custom `--dir`: on
Windows, and after `pull install --no-service`. Set `MISE_BOOTSTRAP_PULL_DIR` to
that directory for the other runs to get the note there too.

To skip the checks, pass `--force-restart` to `mise bootstrap`,
`mise bootstrap remote`, or the section's `apply` command. Every service that
the run has to restart or stop is then changed right away, interrupting its
work; a service that needs no change is not restarted:

```sh
mise bootstrap --force-restart
mise bootstrap macos launchd-daemons apply --force-restart
```

`--dry-run` runs no check. It prints the wait before the service's commands,
such as ``wait until `true` exits 0 (every 10s, up to 15m, then fail) before
restarting docker.service``, and [`mise bootstrap plan`](/cli/bootstrap/plan.html)
adds `a restart waits until ...` to the service's desired state.

The command runs with `sh -c` (`cmd /C` on Windows) as the user who runs mise,
not as root or the service's account, so a LaunchDaemon's check sees what that
user can see; `pgrep` and most health endpoints need no privileges. Its output
is discarded, and `MISE_DEBUG=1` logs its exit status. A check that is still
running when the timeout passes is stopped, along with the processes it
started, and the service times out.

`restart_when` works in `[bootstrap.services]` (user services, system
services, existing user units, and services of plugins), in
[`[bootstrap.linux.systemd.units]`](/bootstrap/systemd.html) services (not
timers), and in [`[bootstrap.macos.launchd.agents]` and
`.daemons`](/bootstrap/launchd.html). When a system service that a managed file
[notifies](/bootstrap/files.html#restart-a-service-after-a-change) is not
reloaded in that run, because its check timed out with `on_timeout = "skip"` or
`"fail"`, or applying it failed, mise keeps the reload pending and the next
apply makes it, even though the file no longer changes.

## How configs combine

Services merge by name across the
[config hierarchy](/configuration.html#configuration-hierarchy). A more local
config replaces the whole declaration for that name; mise does not merge keys
across files. That also holds where the more local entry's [`os`](#os) does not
match: the service is then left out, and the inherited entry does not apply.

To leave an inherited service alone instead of replacing it, set
[`skip = true`](/bootstrap.html#skip). Add `os` to skip it on some platforms
only.

## Preview and apply

`mise bootstrap services` covers both scopes:

```sh
mise bootstrap services status            # state of each service
mise bootstrap services status --json     # the same, as JSON
mise bootstrap services status --missing  # exit 1 if any service would change
mise bootstrap services apply --dry-run   # print the commands
mise bootstrap services apply             # apply after a confirmation prompt
mise bootstrap services apply --yes       # apply without prompting
mise bootstrap services apply <name>...   # apply only the named services
mise bootstrap services remove <name>     # remove an installed user service
```

Naming services limits `apply`, and its `--dry-run`, to those entries: every
other declared service is left as it is, whether or not it differs from the
config. A name that `[bootstrap.services]` does not declare fails before
anything changes. On macOS, where system services are not supported, naming
your user services applies them from a config that also declares units for
Linux; `apply` with no name refuses that config unless those units set
[`os = ["linux"]`](#os). When two
entries name one unit, such as `docker` and `docker.service`, or a user
service and an entry for the `dev.mise.<name>` unit it runs as, name both.

`mise bootstrap status` and `mise bootstrap plan` list user services as
`user-service:<name>`. `mise bootstrap status --json` includes each user
service's generated definition under `user_services`, so you can inspect it
before applying.

## On macOS and Windows

User services work on all three platforms.

System services work on Linux and [Windows](#windows-services). On Windows,
`mise bootstrap` leaves out a declared service that the computer does not have,
with a warning, and `mise bootstrap services apply` fails for it.

On macOS, `mise bootstrap`, `mise bootstrap status`, and `mise bootstrap plan`
ignore system services, while `mise bootstrap services status` and `apply` fail
when one is declared without an [`os`](#os) that leaves out macOS. To run a
program at boot on macOS, declare a
[LaunchDaemon](/bootstrap/launchd.html#launchdaemons).

A name that means something else on each platform, such as `docker`, needs
[`os`](#os), or a config that only those machines load, such as a
[machine module](/bootstrap/modules.html).

## See also

- [Bootstrap](/bootstrap.html#how-it-runs) for where services fall in the run
  order.
- [Service plugins](/service-plugin-development.html) to write a plugin that
  manages services.
- [System files and directories](/bootstrap/files.html) for unit files and the
  configuration that `notify` watches.
- [systemd user units](/bootstrap/systemd.html) and
  [macOS LaunchAgents](/bootstrap/launchd.html) for platform-specific features.
