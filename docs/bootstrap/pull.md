---
description: "Keep a host converged with a configuration repository: a service fetches it on a timer and checks SSH commit signatures by default."
socialDescription: "Keep hosts converged by pulling signed commits from a configuration repository."
---

# Pull mode

With pull mode, a host keeps itself up to date. A service fetches a
configuration repository on a timer and runs `mise bootstrap` from each new
commit. Nobody needs a terminal on the host or an SSH session into it. Use it
for a fleet such as self-hosted CI runners, where
[`mise bootstrap remote`](/bootstrap/remote.html) would need someone at a
terminal for sudo on every apply.

The service runs the repository's configuration as root or, on Windows, as
SYSTEM. By default it applies
only commits signed by an SSH key you allowed when you set it up.

## Set up a host

You need:

- macOS, Linux with systemd, or [Windows with Task Scheduler](#windows)
- Git 2.34 or later and OpenSSH 8.8 or
  later (`ssh-keygen`), the versions that verify SSH signatures
- a repository with a `mise.toml`, laid out like a
  [bootstrap project](/bootstrap/from-repository.html#a-bootstrap-project)
- one or more SSH keys that sign the commits you want hosts to apply, in an
  allowed signers file

An allowed signers file has one key per line, in the same format as Git's
`gpg.ssh.allowedSignersFile`:

```text
ops@example.com namespaces="git" ssh-ed25519 AAAAC3Nza... ops
```

On macOS or Linux, run this as root:

```sh
sudo mise bootstrap pull install \
  --repo https://github.com/example/fleet.git \
  --ref main \
  --allowed-signers ./allowed_signers \
  --env mac-ci \
  --user admin \
  --interval 30m
```

`install` does the following:

1. Copies the allowed signers file into the pull directory, named by its
   SHA-256 digest.
2. Writes the URL, ref, environments, bootstrap user, interval, and that
   digest to `pull.toml` there. A relative local `--repo` path is stored as an
   absolute one.
3. Installs the service and starts the first run:
   - on macOS, the LaunchDaemon
     `/Library/LaunchDaemons/dev.mise.bootstrap-pull.plist`
   - on Linux, `mise-bootstrap-pull.service` and `mise-bootstrap-pull.timer`
     in `/etc/systemd/system`
   - on Windows, a scheduled task named `mise-bootstrap-pull-<hash>` for that
     pull directory

The pull directory is `/var/db/mise/bootstrap-pull` on macOS,
`/var/lib/mise/bootstrap-pull` on Linux and `%ProgramData%\mise-bootstrap-pull`
on Windows. Choose another with `--dir` or
`MISE_BOOTSTRAP_PULL_DIR`. Add `--dry-run` to print the files without writing
them.

`--ref` takes a branch, which is `main` by default, or a full ref such as
`refs/tags/live`. `--env` sets the
[config environments](/configuration/environments.html) the bootstrap loads.
Without it, the host's own miserc chooses them. `--user` names the account
the bootstrap acts for; see [Act for an account](#user).

The service runs the mise executable that first ran `install`. Pass
`--mise-bin` to choose another. The executable and every directory above it must be owned
by root and writable only by root, and on macOS no access control list may
let another user change them. Otherwise another user could replace the
program that root runs. A `~/.local/bin/mise` therefore does not qualify; see
[Install a root-owned mise](#root-owned-mise).

A local `--repo` path must be root's alone, like the mise executable: Git
reads the source repository's own config when it fetches from it, before any
signature is checked. A run refuses a local repository, its Git directory, or
its `config` that another user owns or can write.

Fetching a private repository uses root's Git credentials, such as a deploy
key in `/var/root/.ssh` (macOS) or `/root/.ssh` (Linux) for an SSH URL. Git
never prompts, so a missing credential fails the fetch and `status` shows the
error.

### Install a root-owned mise {#root-owned-mise}

On Linux and macOS, when mise is in a home directory or anywhere else a user can
change, `pull install` and `mise bootstrap setup --pull` stop, name the file or
directory that is the problem, and print the commands for this machine. mise
does not run them for you. They look like this:

```sh
sudo install -d -o root -g 0 -m 755 /usr/local/libexec
curl -fsSL https://mise.run | sudo /usr/bin/env MISE_VERSION=v2026.10.4 MISE_INSTALL_PATH=/usr/local/libexec/mise MISE_INSTALL_HELP=0 sh
ls -l /usr/local/libexec/mise
/usr/local/libexec/mise --version
sudo /usr/local/libexec/mise bootstrap pull install --repo ... --allowed-signers ...
```

On macOS, they also use the system's `install` and `PATH`, because `sudo` keeps
your `PATH` there.

The [install script](/installing-mise.html#mise-run) downloads the release
and checks its SHA-256, so the service's copy does not depend on the file in your
home directory, which anything running as you could have replaced. To check the
script itself first, see
[Verify the install script](/installing-mise.html#verify-the-install-script).

If something else is already at `/usr/local/libexec/mise`, the printed commands
use `/opt/mise/bin/mise` and leave the existing file alone. If a root-owned mise
is already there, they use it.

The service's copy and your own mise are then separate, and `mise self-update`
updates only the one you run it with. To update the service's copy, run
`sudo /usr/local/libexec/mise self-update`, or let the service
[keep it up to date](#self-update).

#### Automate it {#automate-root-owned-mise}

A [hook that runs as root](/bootstrap.html#run-as-root) can install the copy and
update it on every `mise bootstrap`:

```toml
[bootstrap.hooks.pre-packages]
description = "Install or update the root-owned mise for pull mode"
run_as = "root"
run = '''
set -eu
export PATH=/usr/bin:/bin:/usr/sbin:/sbin
dir=/usr/local/libexec
[ -d "$dir" ] || install -d -o root -g 0 -m 755 "$dir"
# the installer runs the copy that is there, so stop if anyone but root can change it
set -- / /usr /usr/local "$dir" "$dir/mise"
unsafe=$(find "$@" -prune \( -type l -o ! -user 0 -o -perm -020 -o -perm -002 \) 2>/dev/null || true)
if [ "$(uname)" = Darwin ]; then # access control lists
  unsafe=$unsafe$(ls -lde "$@" 2>/dev/null | grep ' allow ' || true)
fi
[ -z "$unsafe" ] || { echo "not only root can change: $unsafe" >&2; exit 1; }
script=$(curl -fsSL https://mise.run)
printf '%s\n' "$script" | env MISE_INSTALL_PATH="$dir/mise" MISE_INSTALL_HELP=0 sh
'''
```

Without `MISE_VERSION`, the script installs the newest release that is at least
24 hours old and keeps a copy that is already as new, so the hook never
downgrades one that `--self-update` updated. The hook stops if the file, or a
directory above it, is a symbolic link or can be changed by another user. It creates only the
executable: run `pull install` with it once afterwards. Don't call
`pull install` from a hook in the repository that the service applies, because
it waits for the run that started it.

On Debian, Ubuntu, Fedora, and RHEL, mise from the
[apt or dnf repository](/installing-mise.html) also qualifies, as
`/usr/bin/mise`. The package manager then updates it, so leave `--self-update` off.

### Use a dedicated GitHub deploy key

On Linux and macOS, generate a key on the machine that needs access to the repository.

```sh
sudo mise bootstrap pull key --repo example/fleet
```

Add the printed public key under **Settings → Deploy keys** in the repository on
GitHub. Leave **Allow write access** unchecked. Then enable that identity for pulls.

```sh
sudo mise bootstrap pull install --repo git@github.com:example/fleet.git \
  --deploy-key --allowed-signers ./allowed_signers
```

The deploy key lets the service fetch the repository. Use **different** keys to
sign the commits that authorize root to apply changes. The service pins GitHub's
SSH host key and uses only the generated identity for these fetches. It ignores
SSH config and agents. Use the same `--dir` for both commands if you change it.

Repeating `pull key` prints the same public key. Reinstalling keeps the selection
for that URL. Switching repositories clears the selection. The private key stays
in the pull directory until you purge it. Removing the service or purging local
files does **not** revoke access on GitHub. Delete the matching entry in
**Settings → Deploy keys** when retiring a host or switching repositories.
`pull status` shows the public key and the settings link.

If you stop before installation, remove just that unused local key with
`sudo mise bootstrap pull uninstall --deploy-key example/fleet`.
This leaves the service and other keys alone. It refuses to remove a pinned key.

### Windows {#windows}

Open PowerShell as Administrator. Use a [protected copy of
mise](#windows-protected-mise) and put
Git for Windows and OpenSSH on the system `PATH`. For example:

```powershell
$mise = "$env:ProgramFiles\mise\mise.exe"
& $mise bootstrap pull install --repo https://github.com/example/fleet.git --allowed-signers .\allowed_signers --env win-ci --interval 30m
& $mise bootstrap pull status
```

The task runs immediately, at startup and every interval (one minute to
31 days), even when nobody is signed in. It runs as LocalSystem. Omit
`--user`. A private repository needs non-interactive Git credentials available
to SYSTEM. The signed-in user's profile and SSH agent won't be available.

Let mise create the pull directory on a local drive. It grants access to
SYSTEM and Administrators and disables inherited permissions. Elevated runs
refuse paths that other users can replace, including reparse points such as
junctions. This applies to the executable, the pull directory, the pin, the
signers and local repository inputs. Use `--no-service` for a manual pull.
To run without elevation, also choose a separate `--dir` you can write.

#### Install a protected mise {#windows-protected-mise}

The task runs mise as SYSTEM, so only administrators and SYSTEM may be able to
change the executable, its directory and the directories above it. A mise in
`~\.local\bin` does not qualify. `pull install` then stops, names the file or
directory that is the problem, and prints the PowerShell commands for this
machine. mise does not run them for you. They look like this:

```powershell
$env:PSModulePath = "$PSHOME\Modules"
$dir = 'C:\Program Files\mise'
$acl = New-Object Security.AccessControl.DirectorySecurity
$acl.SetSecurityDescriptorSddlForm('O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)')
$tmp = "$dir\tmp-$([guid]::NewGuid())"
[void][IO.Directory]::CreateDirectory($tmp, $acl)
$env:TEMP = $env:TMP = $tmp
$env:MISE_VERSION = 'v2027.1.1'
$env:MISE_INSTALL_PATH = 'C:\Program Files\mise\mise.exe'
$env:MISE_INSTALL_MODIFY_PATH = '0'
$env:MISE_INSTALL_HELP = '0'
irm https://mise.run/powershell | iex
& 'C:\Program Files\mise\mise.exe' --version
$env:TEMP = $env:TMP = "$env:SystemRoot\Temp"
Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
```

Run them in a new window: press <kbd>Win</kbd>+<kbd>R</kbd>, enter
`powershell -NoProfile`, and press
<kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>Enter</kbd> to open it as administrator.
They need Windows PowerShell, not PowerShell 7.

- Each directory is created with its final permissions: administrators and SYSTEM
  can change it, and users can read and run what is in it. The temporary one has
  a new name each time, because creating a directory that exists would keep its
  permissions.
- The [install script](/installing-mise.html#windows-script) downloads the
  release and checks its SHA-256, so the service's copy does not depend on the
  file that was refused.
- An administrator window has your environment. `TEMP` and `PSModulePath` would
  point to directories that your other programs can write, so the commands set
  both. They leave your user `Path` alone.

This keeps another program from replacing a file during the installation. It
does not help when a program that already runs as you wants to attack you: it can
change what your administrator windows do. If that is a concern, use a separate
administrator account.

If something else is already at `C:\Program Files\mise\mise.exe`, the printed
commands use `C:\Program Files\mise-pull\mise.exe` and leave the existing file
alone. If a protected mise is already there, they use it.

The service's copy and your own mise are then separate. Let the service
[keep its copy up to date](#self-update) with `--self-update`. To update it by
hand, open the same kind of window and set `$mise` to the path that the service
uses, which is `mise_bin` in `pull.toml`. Point `TEMP` to a new
directory beside it, which gets the same permissions:

```powershell
$mise = 'C:\Program Files\mise\mise.exe'
$tmp = "$(Split-Path -LiteralPath $mise)\tmp-$([guid]::NewGuid())"
[void][IO.Directory]::CreateDirectory($tmp)
$env:TEMP = $env:TMP = $tmp
& $mise self-update --no-plugins
if ($LASTEXITCODE -eq 0) { Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue }
$env:TEMP = $env:TMP = "$env:SystemRoot\Temp"
```

#### Automate the protected copy {#automate-windows-protected-mise}

A [hook](/bootstrap.html#hooks) can install the copy and update it on every
`mise bootstrap`. Save this script in the repository:

```powershell [scripts/protected-mise.ps1]
$ErrorActionPreference = 'Stop'
$env:PSModulePath = "$PSHOME\Modules"
$administrators = 'S-1-5-32-544'
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
if (-not ([Security.Principal.WindowsPrincipal]$identity).IsInRole([Security.Principal.SecurityIdentifier]$administrators)) {
  throw 'run mise bootstrap as administrator to install the protected mise'
}
$dir = Join-Path ([Environment]::GetFolderPath('ProgramFiles')) 'mise'
$acl = New-Object Security.AccessControl.DirectorySecurity
$acl.SetSecurityDescriptorSddlForm('O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)')
[void][IO.Directory]::CreateDirectory($dir, $acl)

# the installer runs the copy that is there, so stop if others can change it
$sid = [Security.Principal.SecurityIdentifier]
# SYSTEM, administrators, TrustedInstaller, and whoever owns a file
$trusted = 'S-1-5-18', $administrators, 'S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464'
$read = 0x1200a9 -bor 0xA0000000
foreach ($path in $dir, "$dir\mise.exe") {
  if (-not (Test-Path -LiteralPath $path)) { continue }
  $item = Get-Item -LiteralPath $path -Force
  $found = Get-Acl -LiteralPath $path
  $others = @($found.GetAccessRules($true, $true, $sid) | Where-Object {
      $_.AccessControlType -eq 'Allow' -and ($_.FileSystemRights.value__ -band -bnot $read) -and
      ($trusted + 'S-1-3-0', 'S-1-3-4') -notcontains $_.IdentityReference.Value
    })
  # new files in a directory that inherits its access list may not be protected
  $inherits = $path -eq $dir -and -not $found.AreAccessRulesProtected
  if ($others -or $inherits -or $trusted -notcontains $found.GetOwner($sid).Value -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
    throw "not installing mise: others can change $path or new files in it, or it is a link"
  }
}

$tmp = "$dir\tmp-$([guid]::NewGuid())"
[void][IO.Directory]::CreateDirectory($tmp, $acl)
$env:TEMP = $env:TMP = $tmp
$env:MISE_VERSION = $null # the newest, also where the commands above set one
$env:MISE_INSTALL_PATH = "$dir\mise.exe"
$env:MISE_INSTALL_MODIFY_PATH = '0'
$env:MISE_INSTALL_HELP = '0'
Invoke-RestMethod https://mise.run/powershell | Invoke-Expression
$env:TEMP = $env:TMP = "$env:SystemRoot\Temp"
Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
# what an update could not remove while it was running
Remove-Item "$dir\*.exe.old-*" -ErrorAction SilentlyContinue
```

And run it from the configuration:

```toml
[bootstrap.hooks.pre-packages]
description = "Install or update the protected mise for pull mode"
run_windows = 'powershell -NoProfile -ExecutionPolicy Bypass -File "{{ config_root }}\scripts\protected-mise.ps1"'
```

Run `mise bootstrap` as administrator: `run_as = "root"` does nothing on
Windows, and the script stops without administrator rights. The script installs
the newest release that is at least 24 hours old and keeps a copy that is already
as new. It creates only the executable: run `pull install` with it once
afterwards, and not from a hook in the repository that the service applies.

## Act for an account {#user}

A configuration written for [`mise bootstrap remote`](/bootstrap/remote.html)
or for `mise bootstrap` at a terminal expects a person's account to run it:
Homebrew in a prefix that account owns, preferences in its home, and hooks
that call `sudo` and read `SUDO_USER`. Pull mode runs as root, so tell it
which account plays that part:

```sh
sudo mise bootstrap pull install --repo ... --allowed-signers ... --user admin
```

The bootstrap still runs as root, and parts that need root, such as system
files, LaunchDaemons, system services, and hooks, run as root. A hook with
[`run_as = "bootstrap-user"`](/bootstrap.html#run-as) runs as the account. With
`--user`:

- The bootstrap sees the account as `SUDO_USER`, `SUDO_UID`, and `SUDO_GID`,
  as if the account had run `sudo mise bootstrap`, and as
  `MISE_BOOTSTRAP_USER`. Hooks, tasks, and templates can read them, for
  example <code v-pre>{{ env.MISE_BOOTSTRAP_USER }}</code>,
  in root's run and in the account's parts alike.
- `sudo` in a hook or task finds a wrapper first on `PATH`, in `bin/` of the
  pull directory. A real `sudo` run by root would set `SUDO_USER` to `root`,
  so the wrapper runs `sudo command`, with any of `-E`, `-H`, and `-n`,
  directly as root and keeps the environment. Other options, such as
  `sudo -u`, go to the real `sudo`, which root runs without a password.
- These parts run as the account, with its user and group IDs and an
  environment from its account entry:
  - Homebrew formulae and casks (`brew:` and `brew-cask:` packages)
  - per-user [macOS preferences](/bootstrap/macos-defaults.html) and login items
  - [LaunchAgents](/bootstrap/launchd.html)
  - [systemd user units](/bootstrap/systemd.html) and
    [user services](/bootstrap/services.html#user-services); see
    [User units on Linux](#user-units)
  - [dotfiles](/dotfiles.html), [shell activation](/bootstrap/shell.html), and
    [repositories](/bootstrap/repos.html)
  - [tools](/dev-tools/index.html), installed in the account's mise directories
- The [host checks](/bootstrap/macos-host.html) run as root but treat the
  account as the user running bootstrap: `auto_login = true` expects it, and
  `screen_lock` reads the account's screen lock, in its login session
  (`launchctl asuser`).

In parts that run as root, `~` is root's home, not the account's. For example,
`[bootstrap.files."~/app.conf"]` writes `/root/app.conf` on Linux, also with
`--user`. Use [dotfiles](/dotfiles.html) for files in the account's home.

### How per-user parts run

For each per-user part, root starts a `mise` process as the account and sends
it a copy of the checkout (without `.git`) on stdin. That process unpacks the
copy into `bootstrap-user/config` inside its own
[state directory](/directories.html), normally
`~/.local/state/mise/bootstrap-user/config`, which only the account can read,
and applies the part from there without hooks. A hook with
[`run_as = "bootstrap-user"`](/bootstrap.html#run-as) runs in the same directory.

The first per-user part of a run replaces that directory. Each later part
updates only what changed in root's checkout since, for example in a hook: it
writes new and edited files, and removes deleted ones unless the account has
changed them. When both changed a file that root still has, root's version wins.
A file that a hook creates in root's checkout goes to the account with the next
part, whatever its mode, so keep what only root may read elsewhere. A relative [repository](/bootstrap/repos.html) cloned into the directory,
or a mise config that a dotfile edits there, stays as it is for the rest of the
run and is cloned or edited again on the next run. Tools that only a dotfile
with [`requires_tools`](/dotfiles/lifecycle.html#requires-tools) adds to a config there are not
installed, because each run writes that dotfile after the tools. Dotfiles linked
from the repository link into that copy. A dry run previews from a separate
copy, so it leaves existing links alone but lists every linked dotfile, and
every user unit whose template uses `config_root`, as changed.

The account never reads root's checkout, and root never writes into a directory
the account owns, so root never works inside a Homebrew prefix or home
directory that the account could redirect. The account's own global config is
not loaded (only the verified checkout applies), and secret inputs that only
root can read are not available to these parts. For the same reason, these parts
and hooks record no [dotfile history](/dotfiles/history.html): the account's
watcher saves what they change in its tracked files.

Machine-wide preferences, Spotlight, power settings, the login shell, and
everything else run as root. Package, settings and service plugins also run as
root, so a plugin whose `requires` names a tool from `[tools]` does not find
the copy the account's tools part installed.

The account must exist when you run `install`, and must not be root. The
mise executable must be one the account can run, which a root-owned
`/usr/local/bin/mise` or `/usr/local/libexec/mise` is. Changing `--user`
applies the current commit again, and `--no-user` removes it.

### User units on Linux {#user-units}

The account's [`[bootstrap.linux.systemd.units]`](/bootstrap/systemd.html) and
its `scope = "user"` entries of
[`[bootstrap.services]`](/bootstrap/services.html#user-services) are written to
the account's `~/.config/systemd/user` and applied with `systemctl --user` as
the account. An entry with `state = "absent"` is removed the same way.

This needs the account's systemd user manager to be running. systemd starts it
when the account logs in and stops it after the last session ends, so on a
server where nobody logs in as the account, turn on
[lingering](/bootstrap/accounts.html#linger) in the configuration:

```toml
[bootstrap.users.admin]
group = "admin"
linger = true
```

mise applies accounts first, so the same run then applies the units.
`sudo loginctl enable-linger admin` does the same by hand.

Without a running user manager, mise leaves these units and services as they
are, applies everything else, and lists what it skipped in the follow-up
summary at the end of `pull.log`:

```text
bootstrap: follow-up
  - systemd: 2 unit(s) skipped (no systemd user manager runs for admin; `linger = true` in [bootstrap.users.admin] keeps one running)
```

The commit still counts as applied. Once the user manager runs, apply it again
with `sudo mise bootstrap pull run --force`.

To check the units, log in as the account and ask systemd:

```sh
systemctl --user list-units --all 'dev.mise.*'
journalctl --user -u dev.mise.sync
```

## Keep mise up to date {#self-update}

The service runs the pinned mise executable, and nothing changes it unless
you ask. Pass `--self-update` to `install` to update it with each apply, and
`--no-self-update` to stop:

```sh
sudo mise bootstrap pull install --self-update
```

Each run that applies a commit first installs the newest eligible mise release
(one at least `self_update.minimum_release_age` old) over the pinned executable,
after checking the release's signature. It then hands the run over to the new
version, which fetches and verifies the commit again, applies it, and records
the result.

A run with no new commit to apply checks for a new release too, once a day by
default. When it installs one, it applies the current commit again with the new
mise in the same way, so configuration that needs a newer mise takes effect
without anyone pushing a commit. When there is no new release, it changes nothing.

The check runs from the applied commit, verified again, with the pinned
environments, so the repository's settings, such as
`self_update.minimum_release_age`, apply to it as they do to an apply. Choose
how often with `--self-update-interval`, or pass `0` to update mise only with
an apply (of a new commit or with `run --force`). Installing again keeps the
interval, and `--no-self-update` removes it:

```sh
sudo mise bootstrap pull install --repo ... --allowed-signers ... \
  --self-update --self-update-interval 12h
```

`pull.toml` records an interval other than the default as
`self_update_interval_secs`. A mise older than this option cannot read that
key, so `install` refuses an interval other than the default when the pinned
mise is that old: update it first.

A failed update fails the run, like a failed apply: the host stays on the
mise and the commit it has, and the update is retried on the next run, then
with the same growing backoff. When the update succeeds but applying the
commit with the new mise fails, that apply is retried the same way, until it
succeeds. That includes a new mise that does not start, and a run that stops
between the update and the apply. A run updates mise and hands over at most
once. `run --force` retries at once. Self-update needs a
mise installed from a release binary, not one that a package manager such as
Homebrew installed.

`--self-update` updates only the executable the service runs. A mise that
the [bootstrap user](#user) runs from its own home, such as
`~/.local/bin/mise`, stays as it is; point it at the service's copy, or
update it from the configuration.

## What each run does

`mise bootstrap pull run` is the command the service runs. You can also run it
yourself. Each run:

1. Fetches the pinned ref from the pinned URL into the checkout in the pull
   directory.
2. Checks that the checkout's `origin` is still the pinned URL.
3. Stops if the ref still names the commit that last applied, unless a
   [scheduled mise update](#self-update) is due, the pin changed, or a
   [service restart](./services.md) is pending.
4. Checks the commit against the installed signature policy.
5. Checks that the commit descends from the last commit that applied.
6. Checks out the commit and runs `mise bootstrap --yes` from it. The
   checkout is trusted for this run, and config search stops at the pull
   directory.
7. Records the commit as the last good one and writes `last-applied.json`.

The bootstrap runs with no terminal: stdin is closed, `--yes` answers
confirmations, and its output goes to `pull.log`. Because it runs as root,
steps that need root, such as packages, services, LaunchDaemons, and hooks
that call `sudo`, run directly and never ask for a password. Anything that
would still prompt, such as a missing
[secret input](/bootstrap/secrets.html), fails instead, so make the values
available on the host.

A run that takes longer than 4 hours, such as one stuck on a fetch or a hung
bootstrap step, stops itself and the commands it started, and records the
timeout as its error.

If a service's `restart_when` times out with `on_timeout = "skip"`, the run
succeeds and `mise bootstrap pull status` shows how many restarts are pending.
The next pull retries the full bootstrap, including tasks and hooks. If the same
restart is pending again, pull logs a warning. Failures still use the usual backoff.

Only restarts that a pull skipped are retried. If `mise bootstrap remote` or a
`mise bootstrap` run by hand skips one on this host, run it again once the
service can restart, or use `run --force` if you want the pinned commit applied
instead.

To apply the current commit again by hand,
for example after fixing something on the host by hand, run
`sudo mise bootstrap pull run --force`. The installed signature policy still applies.

### When a run fails

Each run that cannot fetch, refuses a commit, or fails to apply it exits
with status 1 and records the error. The host stays on its last good state:

- A refused commit is never checked out.
- After a failed bootstrap, mise checks out the last good commit again, so
  the files on disk match what last applied. Whatever the failed bootstrap
  changed before it stopped stays changed.

A commit whose bootstrap fails is retried on the next run. After that, mise
waits twice as long as the previous wait before each retry, up to a day. A
new commit is tried right away, so pushing a fix is the quickest way out.
`run --force` retries at once.

## Check on a host {#status}

```sh
mise bootstrap pull status
```

```text
repository:  https://github.com/example/fleet.git (refs/heads/main)
environment: mac-ci
interval:    30m
service:     /Library/LaunchDaemons/dev.mise.bootstrap-pull.plist
applied:     4c1f… at 2026-11-28T18:02:11Z, signed by ops@example.com
last run:    rejected at 2026-11-28T18:32:09Z (9a7e…)
last apply:  applied 4c1f… at 2026-11-28T18:02:11Z in 3m12s with mise 2026.11.5 (self-updated from 2026.11.4)
changes:     3 changed, 118 unchanged (package 2, file 1)
last error:  rejected at 2026-11-28T18:32:09Z: 9a7e…: the commit is not signed
log:         /var/db/mise/bootstrap-pull/pull.log
```

`last apply` describes the last run that started the bootstrap, and stays
while later runs find nothing new or refuse a commit:

- whether the bootstrap applied or failed, the commit, when it finished, and
  how long it took
- the mise version that ran it. With [`--self-update`](#self-update), the
  version is read from the pinned executable before and after the bootstrap,
  so `self-updated from` shows when the update installed a new release
- `changes`, when the bootstrap finished: how many resources it planned to
  change and found unchanged, from the
  [record a bootstrap writes](/cli/bootstrap/status.html), followed by the
  kinds that changed. A bootstrap that counted no resources, such as one
  with only hooks and tasks, has no `changes` line

On Unix a running service also writes a small `progress.json` heartbeat.
The `progress` field of `mise bootstrap pull status --json` gives the phase,
elapsed seconds, activity counts, retries, waits and bytes transferred by
active downloads. A transfer counts as stalled after 15 seconds without a
change in its byte count. A heartbeat older than ten seconds is ignored.
Between runs `progress` is `null`. The last run and last failure remain in
`state` until superseded or cleared.

Use `mise bootstrap status --watch` to follow the local machine or
[watch a fleet](/bootstrap/remote-fleet.html#watch-a-fleet) by tag.
`mise bootstrap status --live --json` returns one compact snapshot for
automation. Set `MISE_BOOTSTRAP_PULL_DIR` to monitor a custom pull directory.

None of this includes the bootstrap's output, secret inputs, or environment
values. Those stay in `pull.log`.

On Windows, run `mise bootstrap pull status` in an Administrator terminal
for a scheduled installation. Only SYSTEM and Administrators can read its
pull directory.

On macOS and Linux, every user can read the pin, state and last-applied
record with `status`. Only root can read the log and checkout, which can
contain secrets, or hold the run lock.

`--json` prints the
pin, `state.json`, and `last-applied.json` together, with the last apply as
`state.last_apply`.

The pull directory holds:

| File                       | Contents                                                                                                                                                                                          |
| -------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `pull.toml`                | What `install` pinned: `repository`, `ref`, `env`, `interval_secs`, `mise_bin`, `user`, `self_update`, `self_update_interval_secs`, and `allowed_signers_sha256` or `skip_signature_verification` |
| `allowed_signers.<sha256>` | The signers that `install` copied, named by the digest in `pull.toml`                                                                                                                             |
| `state.json`               | The last good commit, the last run, the last apply and its mise versions and resource counts, the last error, the backoff, and when mise last checked for a new release                           |
| `last-applied.json`        | The commit that last applied, with its repository, ref, signer, time, and host name                                                                                                               |
| `pull.log`, `pull.log.1`   | Each run's progress and the bootstrap's output, rotated at 4 MiB; root's only                                                                                                                     |
| `service.log`              | On macOS, what launchd captured from `mise bootstrap pull run` itself: its progress lines, without the bootstrap's output                                                                         |
| `checkout/`                | The Git checkout the bootstrap runs from                                                                                                                                                          |
| `bin/sudo`                 | The `sudo` wrapper for a bootstrap that [acts for an account](#user)                                                                                                                              |

`last-applied.json` is meant for tools that report on a fleet:

```json
{
  "format": 2,
  "source": "pull",
  "repository": "https://github.com/example/fleet.git",
  "ref": "refs/heads/main",
  "commit": "4c1f…",
  "signer": "ops@example.com",
  "env": ["mac-ci"],
  "user": "admin",
  "applied_at": "2026-11-28T18:02:11Z",
  "mise_version": "2026.11.0",
  "hostname": "ci-mac-01"
}
```

Format 2 allows a null `signer` when the host skipped verification. Format 1
always contained a signer string. mise reads both versions.

## Change or remove the setup

`install` waits for a run in progress to finish. Run `install` again to
change the repository, the ref, the signers, the environments, the bootstrap
user, the interval, the mise executable, or self-update. It changes only what
you pass and keeps the rest of the pin, including the pinned copy of the
signers, so a host that is already set up needs only the change:

```sh
sudo mise bootstrap pull install --self-update
```

```text
mise bootstrap pull: changed self_update: false -> true
mise bootstrap pull: changed self_update_interval: (none) -> 24h
```

`install` prints each value it changes, or that the pin is unchanged. Add
`--dry-run` to see the changes first. Kept signers must still match the
digest in `pull.toml`; if they do not, pass `--allowed-signers` again. To
clear a value, pass its negation:

| Flag               | Effect                                                     |
| ------------------ | ---------------------------------------------------------- |
| `--no-env`         | Removes the environments, so the host's own miserc chooses |
| `--no-user`        | Removes the bootstrap user, so root acts for itself        |
| `--no-self-update` | Stops updating the mise executable                         |

The new pin and its signers take effect together, because the pin names its
signers file by digest. A different `--repo` or `--ref` also discards the
checkout, the run state, and `last-applied.json`, and the new ref starts from
its head, which need not descend from the old one. Different `--env` or
`--user` values make the next run apply the current commit again with them.

```sh
sudo mise bootstrap pull uninstall
sudo mise bootstrap pull uninstall --purge
```

On macOS and Linux, `uninstall` stops the service first, which ends a run the service started,
then waits for a run started by hand to finish, and then removes the service.
If the service cannot be stopped, or a run still holds the lock after 5
minutes, it removes nothing, so you can run it again. On Windows, `uninstall`
unregisters the task first, then waits up to 5 minutes for any active run
to finish before removing files. `--purge` also deletes the pull
directory, and refuses a directory with no `pull.toml`. What the bootstrap installed stays on the host either way.

## Sign commits {#signing}

Sign with an SSH key, the same way you sign for GitHub's verified badge:

```sh
git config gpg.format ssh
git config user.signingkey ~/.ssh/id_ed25519.pub
git commit -S -m "runners: add mbx cache"
```

Set `commit.gpgsign = true` to sign every commit. A merge made on GitHub's
website is signed with GitHub's GPG key, which pull mode never accepts, so
merge locally and push a merge commit you signed with an allowed SSH key.

Only the commit a run applies needs to be signed. A signature covers the
commit's whole tree, so commits beneath it can be unsigned. Whoever signs a
merge vouches for everything it brings in.

## Threat model {#threat-model}

Pull mode protects a host from changes that you did not sign. These people
and failures cannot run code on the host:

- someone who can push to the repository, or who controls its hosting, but
  does not hold an allowed signing key
- someone who can intercept or redirect the fetch
- someone who can change the repository's own files, including its
  `mise.toml`
- a user on the host who is not root

### Security controls

#### Pinned trust

The URL, the ref, and the allowed signers come only from `pull.toml` and the
signers file it names in the pull directory, which only root can write. Nothing
in the repository can change them: a commit cannot add signers, and pull mode
never follows a changed URL. Every fetch names the pinned URL itself, and a
checkout whose `origin` was changed is refused.

#### Commit signatures

By default, mise requires a signature from an allowed SSH key.

Unsigned commits, commits signed by a key that is not an allowed signer, and
signatures that do not verify are refused. Git must verify the signature and
report the key as fully trusted for the signing principal. GPG and X.509
signatures, and commits with more than one signature header, are refused before
Git checks them, even when root's keyring would trust them.

#### Skipping signature verification

Use this only when everyone who can advance the pinned ref is trusted to
execute code as root on this host. That includes automation that merges changes.
Even with `--user`, parts of bootstrap still run as root.

```sh
sudo mise bootstrap pull install --repo https://github.com/example/workstation.git \
  --ref main --skip-signature-verification --interval 30m
```

This installation accepts unsigned commits and commits signed by any key.
It skips the signature check entirely. The pinned URL and ref, transport checks,
fast-forward requirement and verification of mise releases still apply.
A missing or broken signers file never switches a signed installation to this mode.

Use either `--allowed-signers` or `--skip-signature-verification`. Reinstalling
without either flag preserves the policy. Disabling checks on a signed host
requires confirmation at a terminal. Installing with `--allowed-signers` turns
checks back on. The next run verifies the tip even if the same commit was
previously applied without checking it. If mise cannot read the existing pin,
restore it or replace it with `--repo` and `--allowed-signers` first. This
prevents a broken pin from silently disabling checks.

`mise bootstrap pull status --json` reports the active policy in
`signature_verification`. The last applied record has a null `signer` if that
apply skipped verification.

#### No rollback

A commit must descend from the last good commit. A ref moved back to an older
signed commit is refused, because the older commit may have a known flaw. So is
a rewritten history. To go back, sign a new commit that reverts the change.

#### Root-owned inputs

When `run` runs as root, it refuses a pull directory, pin, or signers file that
belongs to another user or that another user can write, including any directory
above them. A symbolic link on the way, such as `/var` on macOS, is followed
only when root owns it, and every directory its target passes through is
checked the same way. The pin and signers file cannot be links themselves. The
same checks apply to the mise executable at `install`, and to a local
repository and its Git config at each run.

On macOS, each of these paths, and each directory and link on the way to them,
is also refused when an access control list entry lets a user other than root
change it, for example one added with
`chmod +a "staff allow add_file,delete_child"`: such an entry grants what the
mode bits deny. Remove it with `chmod -N`.

#### Root-owned tools

As root, `git`, `ssh-keygen`, and the `ssh` that Git starts come only from
`PATH` directories that root alone can change. A user-owned `/opt/homebrew/bin`
is skipped, so nobody can plant a `git` that runs before the signature is
checked. The bootstrap itself still gets the full `PATH`, because it runs
package managers such as Homebrew.

#### Isolated per-user execution

With `--user`, root starts a mise as the account for the account's parts and
only waits for it. The account gets a copy of the checkout and no way to ask
root for anything, so the account can change only what it could change anyway.
Root keeps refusing to write into a Homebrew prefix that another account owns.

#### Fails closed

A failed fetch or verification changes nothing on the host. Git hooks,
submodules, and HTTP redirects are off during the fetch. Only HTTPS, SSH, and
local repositories are accepted, and Git remote helpers are not.

### What pull mode does not protect against

| Risk                             | Mitigation                                                                                                                                                                                                                               |
| -------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| A stolen signing key             | Anyone who holds an allowed key can run code as root on every host that trusts it. Keep signing keys off shared machines, prefer hardware-backed keys (`sk-ssh-ed25519`), remove lost keys everywhere, and use `valid-before` lifetimes. |
| What a signed commit does        | A signature says who approved a commit, not that the commit is safe. Review what you sign.                                                                                                                                               |
| Withheld updates                 | Someone who controls the repository's hosting can stop serving new commits, leaving hosts on their last good commit. Watch `applied_at` in `status` or `last-applied.json` for hosts that fall behind.                                   |
| Root on the host                 | Root can change everything pull mode relies on.                                                                                                                                                                                          |
| Programs the bootstrap user owns | Hooks and tasks run as root with the full `PATH`, which on a Homebrew host includes a `/opt/homebrew/bin` the [bootstrap user](#user) (or prefix owner) can change. Name programs by absolute path when you must not run that copy.      |

## Compared with other ways to bootstrap

| Command                                                    | Who starts it             | Runs as                                                  | Verifies commits |
| ---------------------------------------------------------- | ------------------------- | -------------------------------------------------------- | ---------------- |
| [`mise bootstrap --from`](/bootstrap/from-repository.html) | You, on the host          | You, with sudo                                           | No               |
| [`mise bootstrap remote`](/bootstrap/remote.html)          | You, from another machine | The SSH user                                             | No               |
| `mise bootstrap pull`                                      | A scheduled service       | SYSTEM on Windows, root with optional `--user` elsewhere | Yes              |
