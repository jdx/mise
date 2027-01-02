---
description: "Write system files and directories with exact content, owner, and permissions, using sudo only where a change needs it."
socialDescription: "Write system files and directories with exact content, owner, group, and mode."
---

# System files and directories

Use `[bootstrap.files]` and `[bootstrap.directories]` for paths that need
specific content, an owner, a group, or a mode, such as configuration under
`/etc` or a service's data directory. mise creates, updates, or removes each
declared path and uses `sudo` only for the changes that need it.

Both sections can also write files in your home directory. Use
[`[dotfiles]`](/dotfiles.html) for files you edit and keep in a dotfiles
repository, since mise can link them and save your edits back. Use
`[bootstrap.files]` for files outside your home directory, files that need a
particular owner or group, and files that should reload a service when they
change.

These sections work on Linux, macOS, and Windows. Windows has no modes and no
`sudo`, so entries there set permissions with `acl` instead of `mode` and
`group`; see [Windows](#windows). Give entries in a shared config an
[`os` selector](#choose-platforms), such as `unix` or `windows`.

`[dotfiles]` spells some of the same things differently, because its `mode`
chooses how a file is deployed:

| To                             | `[bootstrap.files]`              | `[dotfiles]`           |
| ------------------------------ | -------------------------------- | ---------------------- |
| Set permissions                | `mode = "0600"` or `permissions` | `permissions = "0600"` |
| Render a template              | `template = true`                | `mode = "template"`    |
| Remove the file                | `state = "absent"`               | `mode = "absent"`      |
| Remove it when it is empty     | `remove_empty = true`            | `remove_empty = true`  |
| Set an owner or a group        | `owner`, `group`                 | Not available          |
| Link to a file in a repository | Not available                    | `mode = "symlink"`     |

## Example

```toml
[bootstrap.directories."/opt/example"]
owner = "root"
group = "root"
mode = "0755"

[bootstrap.files."/etc/example.conf"]
source = "./files/example.conf"
owner = "root"
group = "root"
mode = "0644"
```

Create `files/example.conf` next to this `mise.toml`, then preview and apply
with [`mise bootstrap files apply`](/cli/bootstrap/files/apply.html):

```sh
mise bootstrap files apply --dry-run
mise bootstrap files apply
```

mise creates `/opt/example`, copies the source to `/etc/example.conf`, and sets
the declared owner, group, and mode on both. Because the entries name an owner,
both changes need root, and mise runs them through `sudo`. The full
[`mise bootstrap`](/bootstrap.html) applies these sections too.

## Set a file's content

Content comes from `source`, a file mise reads, or from inline `content`. A
file can use one of them, not both:

```toml
[bootstrap.files."/etc/sysctl.d/90-inotify.conf"]
content = """
fs.inotify.max_user_watches = 524288
"""
```

A relative `source` is resolved from the directory that contains the declaring
config file, and a `source` that starts with `~/` from your home directory.

Targets must be absolute paths or start with `~/`. By default `~` is the home
directory of the user who runs mise, which is root in
[pull mode](/bootstrap/pull.html#user), also with `--user`.
[`MISE_TILDE_HOME`](/configuration/environment-variables.html#mise-tilde-home)
can change it. mise refuses to manage `/` itself. A file without `source`, `content`, or a [`block`](#blocks) manages
only its [permissions](#permissions-without-content).

### Render content as a template

Set `template = true` to render the content with mise's
[template engine](/templates.html). Without it, a literal
<code v-pre>{{ ... }}</code> in the content is written unchanged.

```toml
[vars]
cache_dir = "/var/cache/example"

[bootstrap.files."/etc/example.conf"]
template = true
content = """
cache_dir = {{ vars.cache_dir }}
written_to = {{ target }}
"""
```

A file template can use `vars`, `env`, <code v-pre>{{ target }}</code> (the
destination path), <code v-pre>{{ bootstrap.host }}</code> (the machine being
set up; see [per-host values](/bootstrap/remote.html#per-host-values)), and
<code v-pre>{{ config_root }}</code>. Here
`config_root` is the directory that contains the declaring config file, for
example `.mise/` for `.mise/config.toml` or `~/.config/mise` for the global
config. This differs from [systemd units](/bootstrap/systemd.html),
[LaunchAgents](/bootstrap/launchd.html), and
[Compose projects](/bootstrap/compose.html), where `config_root` is the
config's root: the project directory, or `MISE_GLOBAL_CONFIG_ROOT` (default
`$HOME`) for the global config.

A template can read a declared [secret input](/bootstrap/secrets.html) with
<code v-pre>{{ secret(name="api_token") }}</code>. Secret values never appear
in plans, dry runs, status output, or the output of mise's privileged helper.
For a file that contains credentials, set `mode = "0600"` and an owner that
only the service account or root can read. See
[templates in bootstrap](/bootstrap.html#templates) for which bootstrap values
are templates and where `exec()` works.

### Remove the file when a template renders empty

Set `remove_empty = true` with `template = true` to delete the target whenever
the template renders to nothing but whitespace. One declaration can then turn a
file on and off:

```toml
[vars]
proxy_host = "proxy.internal:3128"

[bootstrap.files."/etc/apt/apt.conf.d/95proxy"]
template = true
remove_empty = true
content = """
{% if vars.proxy_host %}Acquire::http::Proxy "http://{{ vars.proxy_host }}";
{% endif %}"""
```

With `proxy_host` set, mise writes the file. Set it to `""` and the next apply
removes it: the plan shows `absent (template rendered empty)`, and `notify`
fires as for any other change. mise still refuses to remove a directory at the
target. If a secret the template uses is unavailable, mise cannot tell whether
the template is empty, so status reports the file as `unknown` (not inspected),
mise leaves the file in place, and apply fails. The entry is still validated as
a present file, so its parent cannot be a directory declared absent.

## Keep a block in a file something else owns {#blocks}

To manage one part of a file and leave the rest alone, such as a line group in
`/etc/hosts` or a setting block in `/etc/ssh/sshd_config`, set `block` and an
`id` instead of `source` or `content`:

```toml
[bootstrap.files."/etc/hosts"]
id = "dev"
block = """
127.0.0.1 dev.local
127.0.0.1 api.local
"""
```

mise keeps the block between two marker comments named by the `id`:

```text
# >>> mise:dev >>> managed by mise — do not edit between markers
127.0.0.1 dev.local
127.0.0.1 api.local
# <<< mise:dev <<<
```

Apply replaces what is between the markers, appends the block when the markers
are missing, and creates the file with only the block when it does not exist.
Everything outside the markers stays as it is. An existing file keeps its
owner and mode unless the entry declares them; without a declared `mode`, a
file mise creates gets `0644`. Like other system files, the change runs
through `sudo` only when the current user cannot make it. The
marker comment is `#` unless the file's extension calls for another, such as
`//` for `.js` or `--` for `.lua`. Dotfile blocks use the same markers; see
[block edits](/dotfiles/edits.html#blocks) for the details.

A `block` can use `template = true`, `os`, `notify`, `owner`, `group`, and
`mode`. It cannot be combined with `source`, `content`, `replace`,
`remove_empty`, or `state = "absent"`. An entry holds one block, so a file takes
one block. To remove a block, delete its lines and the markers by hand.

## Create directories

A declared directory is created with any missing parents, like `mkdir -p`. The
declared owner, group, and mode apply only to the declared directory; parents
that mise creates on the way get the operating system defaults. Declare a
parent separately when it needs its own owner or mode.

Files are different: mise does not create a missing parent directory for a
`[bootstrap.files]` target. Status and plan still show `create`, but apply
fails because the parent does not exist. When the parent might not exist yet,
declare it in `[bootstrap.directories]`, which creates any missing parents as
well. mise creates declared directories before the files inside them.

## Choose platforms

Set `os` on a file or directory to manage it only on matching machines. It
takes one selector or a list. A selector is an operating system (`linux`,
`macos`, or `windows`), or `unix` for every platform except Windows, optionally
followed by an architecture, such as `linux/x64` or `macos/arm64`. It uses the
same names as [OS-specific tools](/dev-tools/tool-options.html#os-specific-tools), so aliases
such as `darwin`, `win`, and `aarch64` also work.

```toml
[bootstrap.files."/etc/docker/daemon.json"]
os = "linux"
source = "./files/docker-daemon.json"

[bootstrap.directories."~/.colima/default"]
os = "macos"

[bootstrap.files."~/.colima/default/colima.yaml"]
os = "macos"
source = "./files/colima.yaml"
```

The Colima file declares its parent directory because `~/.colima/default` does
not exist until Colima has run once.

An entry whose selectors do not match the machine is skipped as if it were not
declared: apply, status, and dry run ignore it, and mise does not touch the
target.

## Manage permissions only {#permissions-without-content}

Leave out `source` and `content` to manage a file's mode, owner, or group while
something else manages what it contains, such as a package, an installer, or
you:

```toml
[bootstrap.files."/etc/ssh/sshd_config"]
mode = "0600"
owner = "root"
```

Declare at least one of `mode`, `owner`, or `group`. mise compares and changes
only the declared fields: without `mode`, the mode stays as it is rather than
being reset to `0644`. The file is changed in place, so its content and inode
are untouched, and hard links and open handles keep pointing at it. Changing
the owner or group can clear setuid and setgid bits, as `chown` does; declare
`mode` to keep them.

These entries never create, replace, or remove the file:

- A missing target is skipped with a warning, and apply still succeeds.
- A symlink, directory, or other non-regular file is reported as `unknown`, and
  apply warns and leaves it alone. mise opens the file without following
  symlinks, so a change never lands on a symlink's target.
- `template`, `remove_empty`, and `replace` need `source` or `content`, so they
  are rejected here.
- [`mise bootstrap unapply`](/cli/bootstrap/unapply.html) keeps the file,
  because mise never managed its content.

`notify` fires when mise changes the file's permissions.

A mode change to a file you own runs as you, and so does a declared `owner` or
`group` you can give the file yourself (see
[How mise applies changes](#how-mise-applies-changes)). Any other declared
`owner` or `group`, or a mode change to another user's file, runs as root. On Linux and macOS, the
owner of a file can change its mode without `sudo` even when they cannot read
it; other Unix systems may retry that change through `sudo`. Where root would
cross an untrusted symlink, as described in
[How mise applies changes](#how-mise-applies-changes), apply warns and leaves a
permissions-only file unchanged instead of failing.

## Owners and groups {#owners-and-groups}

`owner` and `group` take a user or group name, or a numeric ID written in
digits only, such as `owner = "450"`. mise uses a numeric ID as given, like
`chown 450`, even when no account has that ID.

mise checks that each owner and group exists when the files step runs, after
the steps and [hooks](/bootstrap.html#hooks) before it, and before it changes
any path in that step. An account that `[bootstrap.users]`, a system package, or a
`pre-packages` hook creates can own files in the same run, and so can one from a
`post-packages` hook when no plugin packages are configured (those move the
hook after the files step):

```toml
[bootstrap.hooks]
pre-packages = "id ci-runner >/dev/null 2>&1 || sudo useradd --system ci-runner"

[bootstrap.directories."/var/lib/ci-runner"]
owner = "ci-runner"
mode = "0750"
```

A name that still does not exist then fails the step, so a typo writes nothing.
`mise bootstrap --dry-run` installs no package and runs no hook, so when system
packages or such hooks would run first, it warns about a missing owner or
group and shows the rest of the plan instead of failing.
`mise bootstrap files apply` checks against the accounts that exist now.
`mise bootstrap status`, `mise bootstrap files status`, and
`mise bootstrap plan` also accept an owner or group that names a
`[bootstrap.users]` or `[bootstrap.groups]` entry the accounts step would
create, and show the file as a change to make.

An all-digit `owner` or `group` that is not a usable ID (above `4294967294`)
fails before any step runs, dry run included.

## Windows {#windows}

On Windows, `owner` and `acl` take the place of `owner`, `group`, and `mode`:

```toml
[bootstrap.files.'C:\ProgramData\ssh\administrators_authorized_keys']
source = "./files/authorized_keys"
owner = "Administrators"
acl = { Administrators = "full", SYSTEM = "full" }

[bootstrap.directories.'C:\ci\hooks']
owner = "Administrators"
acl = { Administrators = "full", SYSTEM = "full", ci-runner = "read" }
```

Only administrators and the system can open the first file, as OpenSSH requires.
The `ci-runner` account can read and run what is in the hooks directory but not
change it.

Quote a path with single quotes, as above, or write it with forward slashes:
`"C:/ci/hooks"`.

### Set who has access with `acl` {#acl}

`acl` maps each account to its access:

| Access   | Allows                                                 |
| -------- | ------------------------------------------------------ |
| `read`   | Reading and running files, and listing directories     |
| `modify` | `read`, plus writing, creating, renaming, and deleting |
| `full`   | `modify`, plus changing the permissions and the owner  |

The list is complete: an account that it does not name gets no access from it,
and the path no longer inherits permissions from its parent. A directory passes
its list on to what is inside it, including files that inherit permissions and
are already there. An empty `acl` is an error.

Without `acl`, a new path inherits its permissions from its parent directory,
and an existing one keeps the permissions it has. Many directories under
`C:\ProgramData` let every user read what is inside and create files of their
own, so declare `acl` for anything secret.

Declare `owner` together with `acl` where another account must not be able to
change a path. The owner of a file can always change its permissions, whatever
the list says.

`mode`, `permissions`, and `group` are errors on Windows, because ignoring
`mode = "0600"` would leave a file open to others. `acl` is an error on every
other platform. To [manage permissions only](#permissions-without-content) on
Windows, declare `owner`, `acl`, or both.

### Name accounts

`owner` and the names in `acl` are users or groups: a name such as `ci-runner`
or `Administrators`, a qualified name such as `EXAMPLE\builds`, or a
[security identifier](https://learn.microsoft.com/en-us/windows-server/identity/ad-ds/manage/understand-security-identifiers)
such as `S-1-5-32-544`. Windows translates the names of built-in groups in some
languages, for example `Administratoren` in German. Their identifiers are the
same everywhere:

| Account             | Identifier     |
| ------------------- | -------------- |
| Administrators      | `S-1-5-32-544` |
| SYSTEM              | `S-1-5-18`     |
| Users               | `S-1-5-32-545` |
| Authenticated Users | `S-1-5-11`     |

A name that no account has fails the step before it changes anything. An
identifier is used as given, even when no account has it.

### Run as administrator

Paths that you can write, such as those in your home directory, need no
administrator rights. Setting another account as the owner and writing most
paths outside your home directory do. mise does not ask for them: open a
terminal with **Run as administrator** and run mise there.

When a change needs administrator rights that the run does not have, apply fails
before its first change. Plans, status, and dry runs work without them and mark
those changes, as `create (needs administrator)`.

A run as administrator follows a symbolic link or junction in a path only when
it belongs to you, Administrators, SYSTEM, or TrustedInstaller, and no other
account can change it. Otherwise that account could redirect the write.
Status reports such a path as `unknown`; declare the resolved path instead.

## Run files before packages {#files-before-packages}

Set `phase = "pre-packages"` on files and directories the package manager
needs, such as repository definitions and signing keys:

```toml
[bootstrap.directories."/etc/apt/keyrings"]
mode = "0755"
phase = "pre-packages"

[bootstrap.files."/etc/apt/keyrings/vendor.asc"]
source = "./files/vendor.asc"
phase = "pre-packages"

[bootstrap.files."/etc/apt/sources.list.d/vendor.sources"]
source = "./files/vendor.sources"
phase = "pre-packages"

[bootstrap.packages]
"apt:vendor-tool" = "latest"
```

Put the vendor's key and repository definition in the source files. Changing
repository files does not refresh package metadata, so run
`mise bootstrap --update` to refresh it in the same run. For apt,
[`[bootstrap.apt.sources]`](/bootstrap/packages/apt.html#sources) downloads and
checks the key itself and refreshes the lists when a source changes. For dnf,
[`[bootstrap.dnf.repos]`](/bootstrap/packages/dnf.html#copr) enables COPR
repositories.

`mise bootstrap` applies files with `phase = "pre-packages"` after accounts and
package manager plugins and before the `pre-packages` hook. Files with the
default phase, `"post-packages"`, are applied after built-in package
installation. Each file is applied once per run.

A declared parent directory must be created no later than its children and
removed no earlier than them, so a `pre-packages` file inside a declared
directory needs that directory in the `pre-packages` phase too. Conflicting
phases fail validation before bootstrap changes anything.

`mise bootstrap --only files` runs both phases and `--skip files` skips both.
`--only packages` does not apply files. `mise bootstrap files apply` applies
every file and directory regardless of phase. Plans show each entry's phase.

## Restart a service after a change

Add `notify` to a file or directory to reload or restart
[system services](/bootstrap/services.html#system-services) when mise changes
it:

```toml
[bootstrap.files."/etc/docker/daemon.json"]
content = '{ "log-driver": "local" }'
notify = ["docker"]

[bootstrap.services.docker]
state = "running"
```

Each name must be a system service declared in `[bootstrap.services]`; a user
service or an undeclared name fails validation before anything changes. The
service's `on_change` setting chooses whether to reload, restart, or do
nothing, and a service declared `state = "stopped"` is never started by a
notification. A [service of a plugin](/bootstrap/services.html#plugin-services)
can be notified too, by its full name, such as `"ps5-apps:websrv"`.

Notifications run only after a change succeeds. `mise bootstrap` collects them
from both file phases and runs them in its services step, or for a service of a
plugin after the packages and settings of plugins.
`mise bootstrap files apply` runs them right after its own changes; it also
offers any other pending changes to declared system services, behind a separate
prompt that `--yes` answers. `mise bootstrap services apply` makes no file
changes, so it has no new notifications to run.

A reload or restart that a notification asked for stays pending until it is
made. mise records it in its state directory before writing the file. If a run
does not complete the notification (because the service's
[`restart_when`](/bootstrap/services.html#restart-when) check timed out,
applying it failed, or the run stopped even right after writing the file), the
next `mise bootstrap`, `mise bootstrap files apply`, or
`mise bootstrap services apply` completes it. That happens even though the file
no longer changes, and without the separate prompt, because the file change it
belongs to was already confirmed.

A run that stops before writing the file can leave the reload recorded too; a
later run then makes it with the file as it was, and the file notifies again
when a run writes it. `mise bootstrap status` and `mise bootstrap plan` show
the reloads and restarts that pending file changes and pending notifications
would cause.

## Run a command after a change

Add `on_change` to a file or directory to run a command after mise changes it,
such as one that makes the system read the new file:

```toml
[bootstrap.files."/etc/sysctl.d/99-inotify.conf"]
content = "fs.inotify.max_user_watches = 524288"
on_change = { run = "sysctl --system", run_as = "root" }

[bootstrap.files."/etc/udev/rules.d/70-keyboard.rules"]
source = "udev/70-keyboard.rules"
on_change = { run = ["udevadm control --reload-rules", "udevadm trigger"], run_as = "root" }

[bootstrap.files."/etc/default/grub.d/50-console.cfg"]
content = 'GRUB_CMDLINE_LINUX="console=ttyS0"'
on_change = { run = "update-grub", run_as = "root" }
```

The value is one command, a list of them, or a table with `run` and `run_as`.
Commands run like [bootstrap hooks](/bootstrap.html#hooks): in the default inline
shell, as the user running mise, with the same template variables.

A command that needs root has to ask for it, even when the file itself is written
with root. `run_as = "root"` runs the commands of the entry
[as root](/bootstrap.html#run-as-root), the way mise writes the file: through
`sudo`, or directly when mise already runs as root. mise versions without it
refuse the table. A config has to be
[trusted](/cli/trust.html) for any of this to apply.

### When `on_change` commands run

The commands of each files phase run after all of that phase's files and
directories are written:

- In `mise bootstrap`, `pre-packages` commands run before packages are
  installed, and all `on_change` commands run before the services step (so
  before reloads and restarts that `notify` asks for, and before the firewall).
- In `mise bootstrap files apply`, both phases apply together, and `on_change`
  commands run before `notify` reloads and restarts.
- A command that removes a unit or rule can use `on_change` on a
  `state = "absent"` entry.

Entries that list the same command run it once per phase (and once in
`mise bootstrap files apply`). When entries list several commands, the order
within each list is preserved, so `["a", "reload"]` and `["b", "reload"]` run
`a`, `b`, then `reload`. Lists that put the same commands in opposite orders
cannot both be preserved, and each command still runs once.

### Durability and retries

A command stays pending until it succeeds. mise records the entry in its state
directory before it changes the file, so if a command fails or the run stops,
the next `mise bootstrap` or `mise bootstrap files apply` runs it even though
the file no longer changes. The first failing command stops the run, and an
entry runs all of its commands again until all of them succeed, so write
commands that are safe to repeat. A run that stops before it writes the file
can leave the command pending too. If mise cannot write the record, the apply
fails before changing any file.

A [`notify`](#restart-a-service-after-a-change) reload or restart does not wait for these
commands: a `mise bootstrap services apply` run after one fails still sends it.

The record holds the entry's path and config file, not the command. A later run
uses the command the config declares then, so you can correct a command that
failed, and removing `on_change` or the entry drops it.

Retries also work with [`mise bootstrap remote`](/bootstrap/remote.html), which
unpacks the project into a new directory on each run: mise tells projects apart
by their Git origin and their path in that repository, or by their path on the
machine you run it from when there is no origin. If that changes, a command that
was still pending is not retried. In
[pull mode](/bootstrap/pull.html), a failed command fails the commit, and the
retry of that commit runs it.

### See which commands are due

`mise bootstrap files status`, `mise bootstrap status`, and
`mise bootstrap plan` list each command that the next apply would run, with the
action `run`. That covers the commands of entries that would change and the ones
still pending from an earlier run, whose files already match:

<!-- cli: skip -->

```text
$ mise bootstrap files status
unchanged  file:/etc/default/grub.d/50-console.cfg  file mode 0644 uid 0 gid 0  file mode 0644    ~/fleet/mise.toml
run        on-change:1                              failed or not run earlier   update-grub (as root)  ~/fleet/mise.toml
```

A command that is due counts as a difference: `status --missing` exits with
status 1, `plan --detailed-exitcode` with status 2, and
`mise bootstrap remote status` reports the host as drifted. In JSON, its `id`
has the kind `on-change`, and `depends_on` names the files and directories that
ask for it.

`--dry-run` prints the commands without running them.
`mise --no-hooks bootstrap`, the `no_hooks` setting, and safe mode run none,
and leave them pending; their dry runs, plans, and status list none, as with
hooks. Status, plans, and shell activation never run them.

`on_change` in [`[bootstrap.services]`](/bootstrap/services.html#system-services)
is a different key: it picks what a notification does to the service.

## How configs combine

Entries merge by target path across the
[config hierarchy](/configuration.html#configuration-hierarchy). When several
config files declare the same path, the most local declaration is used as a
whole; mise does not merge keys across files. Within one file, two keys that
resolve to the same path, such as `"~/.oldrc"` and `"/home/you/.oldrc"`, are
an error.

To leave an inherited file or directory alone instead of replacing it, set
[`skip = true`](/bootstrap.html#skip).

A path cannot be declared as both a file and a directory, and a path declared
present cannot sit inside a directory declared absent.

## Remove files and directories {#removing-resources}

Deleting a declaration leaves its target in place. To remove a path, declare it
absent:

```toml
[bootstrap.files."/etc/obsolete.conf"]
state = "absent"

[bootstrap.directories."/opt/obsolete"]
state = "absent"

[bootstrap.files."~/.oldrc"]
state = "absent"
```

An absent file is removed whatever its content, and once it is gone, applying
again changes nothing. A file you own in your home directory is removed without
`sudo`.

A directory must be empty before mise removes it; apply fails otherwise. To
delete a directory and everything in it, add `recursive = true`. The dry run
shows this as `remove directory <path> recursively`, and mise runs it through
`sudo` so that an unreadable entry cannot stop it halfway.

To remove the files and directories a [machine module](/bootstrap/modules.html)
contributed, run `mise bootstrap unapply <env>` before you delete its
declarations. See
[Remove a module's resources](/bootstrap/modules.html#remove-a-module-s-resources).

## Preview and apply

```sh
mise bootstrap files status            # state of each declared path
mise bootstrap files status --json     # the same, with origin details
mise bootstrap files status --missing  # exit 1 if anything would change or run
mise bootstrap files apply --dry-run   # print the changes without making them
mise bootstrap files apply             # apply after a confirmation prompt
mise bootstrap files apply --yes       # apply without prompting
```

Status lists each path as `create`, `update`, `remove`, `unchanged`, or
`unknown`, with its current and desired state and the config that declared it.
A change that runs through `sudo` is marked, as `create (sudo)` in status
and `mise bootstrap plan`, `"needs_sudo": true` in their JSON, and
`(with sudo)` after the line in a dry run.
`unknown` means mise cannot change the path safely: it has the wrong type, it
crosses an untrusted symlink, or it cannot be read. The status line says why,
and apply refuses it. Status may use `sudo` to read protected targets.

`--prompt-secrets` on `status` and `apply` prompts for missing
[secret inputs](/bootstrap/secrets.html) instead of failing.
`mise bootstrap plan` orders each file after its managed parent directory, and
removes children before their parents.

## How mise applies changes

mise compares content, type, mode, owner, and group (on Windows, content, type,
owner, and `acl`), and changes only what differs. A file is written to a temporary file in the target directory and then
renamed over the target, so readers never see a partial file.

### When mise uses sudo

This is about Linux and macOS. On Windows, see
[Run as administrator](#run-as-administrator).

Each change runs as you when it can, so paths you can write need no `sudo`. A
change inside a directory that mise creates as you earlier in the same run is
judged with that directory in place, so a file you own in a new directory under
`/var/tmp` needs no `sudo`. When the filesystem refuses a change with a
permission error, mise retries it and the remaining changes in one batch
through `sudo`; plans and dry runs mark those remaining changes too.

These operations always use `sudo`:

- replacing a path of another type (`replace = true`)
- recursive directory removal (`recursive = true`)
- inspecting a target or parent directory you cannot read or search
- setting an `owner`, `group`, or mode bit you cannot apply yourself

A declared `owner` and `group` run without `sudo` when all of the following
hold: the owner is you, the group is one of yours, the mode sets no root-only
bit (the sticky bit on a file, or setgid without a `group` of yours), and the
path (if it exists) plus the nearest existing parent directory are already
yours. For example, `[bootstrap.files."~/.local/bin/tool"]` with
`owner = "<you>"` applies without `sudo` even without a terminal, while a file
in `/etc` asks for it.

mise asks for `sudo` only when at least one change needs it. When a change is
known to need `sudo`, mise checks that `sudo` can run before changing anything
as you. File content reaches the elevated helper on standard input, never on
its command line. Set
[`system_packages.sudo = false`](/configuration/settings.html#system_packages.sudo)
to forbid elevation; changes that need root then fail unless mise already runs
as root.

### Symlinks and type mismatches

When a change runs as you, symlinked parent directories are followed like any
other path, so `~/.ssh/config` works when `~/.ssh` is a symlink.

When a change runs as root (or when mise itself runs as root), mise resolves
parent directories one at a time. It follows a symlink only inside a directory
that root owns and no other user can write, as `/etc` is on macOS. Any other
symlinked parent is refused, because a user who controls it could redirect
root's write to a file such as `/etc/shadow`. Status and dry run report such a
target as `unknown` with the symlink it crosses, and apply fails; declare the
resolved path instead.

A target of the wrong type, such as a directory where a file is declared, is
reported as `unknown`, and apply leaves it alone. Set `replace = true` to
replace it. A file replaces only an empty directory; to delete a directory with
contents, declare it absent with `recursive = true`.

## Reference

| Key            | Applies to  | Values                                                                      | Default                                                   |
| -------------- | ----------- | --------------------------------------------------------------------------- | --------------------------------------------------------- |
| `source`       | files       | Path to read the content from                                               |                                                           |
| `content`      | files       | Inline content                                                              |                                                           |
| `block`        | files       | Content kept between marker comments; needs `id`. See [blocks](#blocks)     |                                                           |
| `id`           | files       | Name in the block's marker comments, without whitespace; needs `block`      |                                                           |
| `template`     | files       | `true` renders the content as a template                                    | `false`                                                   |
| `remove_empty` | files       | `true` removes the target when the template renders empty; needs `template` | `false`                                                   |
| `owner`        | both        | User name or numeric UID; on Windows, an account name or SID                | Not managed                                               |
| `group`        | both        | Group name or numeric GID; not on Windows                                   | Not managed                                               |
| `acl`          | both        | Accounts and their access, on Windows only. See [`acl`](#acl)               | Not managed                                               |
| `mode`         | both        | Octal string, such as `"0640"`                                              | `"0644"` for files with content, `"0755"` for directories |
| `permissions`  | both        | Another name for `mode`, as in `[dotfiles]`; set only one of the two        |                                                           |
| `state`        | both        | `"present"` or `"absent"`                                                   | `"present"`                                               |
| `recursive`    | directories | `true` deletes contents; only with `state = "absent"`                       | `false`                                                   |
| `replace`      | both        | `true` replaces a path of another type                                      | `false`                                                   |
| `phase`        | both        | `"pre-packages"` or `"post-packages"`                                       | `"post-packages"`                                         |
| `os`           | both        | Selector or list of selectors                                               | Every platform                                            |
| `notify`       | both        | Names of system services, or services of plugins, in `[bootstrap.services]` | `[]`                                                      |
| `on_change`    | both        | A command, a list of commands, or a table, to run after a change            | `[]`                                                      |

An absent file cannot set `source`, `content`, `block`, or `remove_empty`. A
file without `source`, `content`, or `block` that sets no `mode`, `owner`,
`group`, or `acl` is an error.

### JSON output

The JSON output from `mise bootstrap plan`, `mise bootstrap status`, and
[`mise bootstrap files status`](/cli/bootstrap/files/status.html) includes an
`origin` object for each file and directory. It names the declaring config,
that config's `config_root`, any
[config environment](/configuration/environments.html) in its file name, and
the resolved source path when the file uses `source`. Paths are plain strings
when they are valid UTF-8. On Unix, a path that contains other bytes is written
as `mise:path-bytes:<base64url>`, so no information is lost.

## Troubleshooting

| Problem                                                   | What to do                                                                                                                             |
| --------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------- |
| Apply fails because a file's parent does not exist        | Declare the parent in `[bootstrap.directories]`; see [Create directories](#create-directories)                                         |
| A path shows as `unknown`                                 | Read the reason in `mise bootstrap files status`. Set `replace = true` for a wrong type, or declare the resolved path past a symlink   |
| A change that needs root fails without a terminal         | mise uses `sudo` there only when it needs no password. Run mise as root, allow passwordless `sudo`, or apply interactively             |
| An entry is missing from status                           | Its `os` selector does not match this machine                                                                                          |
| "Run as administrator" on Windows                         | Open a terminal with **Run as administrator** and apply there; see [Run as administrator](#run-as-administrator)                       |
| "user '...' does not exist" for an account a hook creates | Run the whole `mise bootstrap`, or include `packages` in `--only`, so the hook runs first; see [Owners and groups](#owners-and-groups) |

## See also

- [Bootstrap](/bootstrap.html#how-it-runs) for where files fall in the run
  order.
- [Secret inputs](/bootstrap/secrets.html) for credentials in file templates.
- [Services](/bootstrap/services.html#system-services) for the services that
  `notify` reloads.
