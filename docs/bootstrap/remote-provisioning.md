---
description: "Connect to a fresh server as root, hand off to a regular account and choose how to install mise on the host."
---

# Provision a remote host

Connect to a fresh server as root, hand off to a regular account and choose how to install mise on the host.

## Hosts that start with only root {#hosts-that-start-with-only-root}

Rented servers and cloud images often come with only `root`, or one account
such as `ubuntu`, while your configuration creates the account you maintain
the host as and closes sshd to everyone else:

```toml
[bootstrap.remote.hosts.web1]
host = "203.0.113.10"
user = "ops"

[bootstrap.groups.ops]

[bootstrap.users.ops]
group = "ops"
shell = "/bin/bash"

[bootstrap.ssh.authorized_keys.ops]
key_files = ["keys/ops.pub"]

[bootstrap.files."/etc/sudoers.d/90-ops"]
content = "ops ALL=(ALL) NOPASSWD:ALL\n"
mode = "0440"

[bootstrap.files."/etc/ssh/sshd_config.d/010-mine.conf"]
content = "PermitRootLogin no\nAllowUsers ops\n"
notify = ["ssh"]

[bootstrap.services.ssh]
state = "running"
on_change = "reload"
```

`ops` cannot log in before the first run, and a first run as `root` would put
every per-user part (tools, user services, files under `~`) in root's home,
then lock root out partway through. Pass the account the host starts with as
`--initial-user` instead:

```sh
mise bootstrap remote web1 --initial-user root --dry-run
mise bootstrap remote web1 --initial-user root
```

mise then hands the host over in steps, and stops at the first one that fails:

1. It connects as `ops`. If `ops` can log in and use sudo without a password,
   there is nothing to hand over, and the run goes on as usual, so the flag is
   safe to leave in a script. If that sudo comes from a grant an earlier run
   left (see below), this run keeps the grant until it ends, then removes it.
2. It connects as `root` and applies only
   [`[bootstrap.users]` and `[bootstrap.groups]`](/bootstrap/accounts.html) and
   [`[bootstrap.ssh.authorized_keys]`](/bootstrap/ssh.html#authorized-keys),
   leaving out what they declare for `root` itself, and any group declared
   absent that `root` is in, since changing the account this step runs as
   could cut it off. Nothing else is applied as `root`: no
   files, services, or firewall.
3. Over a new connection, it checks that `ops` can log in, and that it can use
   sudo without a password. If `ops` has no such sudo yet, mise lets it sudo
   for this run in `/etc/sudoers.d/mise-first-run`, checked with `visudo`
   first, and checks again. A file already at that path, which mise did not
   write, is left alone and stops the run.
4. It runs the whole `mise bootstrap` as `ops`, then removes
   `/etc/sudoers.d/mise-first-run`. A sudo rule the configuration declares,
   such as `/etc/sudoers.d/90-ops` above, is in place by then. mise then
   checks that `ops` can still sudo without a password, and warns if not:
   later runs would need `--ask-sudo-password`.

If step 2 or 3 fails, nothing that could lock `root` out has run, and
`root` can still log in: fix the configuration and run the command again.

The grant lasts for one run only: mise removes it whenever the run stops after
writing it, including after an error, a failed bootstrap in step 4, or an
interrupt. If mise cannot remove it (for example after a dropped connection),
the run fails and reports the leftover file; the next `mise bootstrap` on the
host removes it at the end (after using it if needed), or the next
`--initial-user` run keeps and then removes it. `mise bootstrap status` reports
the grant until it is gone.

mise recognizes the grant by its exact content (a marker comment and one rule)
and reports, without removing, any other file at that path. Hand a host over
from one machine at a time: two concurrent `--initial-user` runs share the
grant, and the first to finish removes it. If step 4 fails before the
configuration writes its own sudo rule, `ops` can log in but not sudo, so the
next `--initial-user` run hands over again.

The initial account must be root or have passwordless sudo, and the host's
inventory entry (or `--host user@host`) must name the target user. Steps 1 and
3 log in with a key only, never a password (an interactive terminal can still
prompt for a key passphrase). A dry run shows step 2's plan and what would
follow; the rest cannot be previewed until the account exists.

`--initial-user` cannot be combined with `--adopt`, `--ask-sudo-password`, or
`--sudo-askpass`, and `--only` or `--skip` must keep `accounts` and `ssh`. mise
picks the account for each step itself, so `ssh_options` and `--ssh-option`
cannot set `User`. Step 2 always uploads mise for itself, ignoring
`remote_mise`, `bootstrap_command`, and `install_mise`, since those would
install it for `root`.

## Get mise onto the host {#provisioning-mise-itself}

By default, mise gives each host the same mise version you are running, so the
host reads your configuration the way your machine does. If your executable
runs on the host, mise uploads it. Otherwise it downloads that version's
official release for the host's platform (Linux x64, arm64, or armv7 with glibc
or musl, or macOS x64 or arm64), checks its signature and checksum, and uploads
it. Hosts on the same platform share one download. Before bootstrapping, mise
runs `mise version` on the host to check that the executable works.

mise substitutes an official release only for an official release. A debug
build, a source build with local changes, or a mise packaged by a distribution
cannot be swapped, and neither can a platform outside that list or a Linux host
whose libc mise cannot identify. For those, choose one of these options:

| Config key, flag                           | What it does                                                                                      |
| ------------------------------------------ | ------------------------------------------------------------------------------------------------- |
| `mise_bin`, `--mise-bin`                   | Upload a mise you built yourself, for example for an architecture with no official release        |
| `remote_mise`, `--remote-mise`             | Use a mise already installed on the host                                                          |
| `bootstrap_command`, `--bootstrap-command` | Run a shell command on the host that installs mise, such as a package manager or a site installer |

```toml
[bootstrap.remote.hosts.arm-lab]
host = "arm-lab.example.com"
mise_bin = "./artifacts/mise-linux-armv5"

[bootstrap.remote.hosts.nix-builder]
host = "builder.example.com"
bootstrap_command = "nix profile install nixpkgs#mise"
```

You can set only one of these per host, and a command-line option replaces the
one the inventory sets.

`remote_mise` is an executable name or path, not a shell expression. A bare
name resolves through the host's login `PATH`, a `~/` path uses the host's home
directory, and an absolute path is used as written. A relative path such as
`./bin/mise` resolves inside the staged project and cannot point outside it.

`bootstrap_command` runs in a login shell. mise then opens a fresh login shell
to find `mise`, preferring an executable that is new or changed since before
the command, so an older mise earlier on `PATH` cannot shadow the new one. If
it cannot tell which executable is new, it stops and asks you to set
`remote_mise`. A dry run never runs this command: it uses a mise already on the
host, or stops and asks you to set `remote_mise` or `mise_bin`.

::: details How mise decides whether your executable runs on the host
mise detects the host's operating system, architecture, and, on Linux, libc
family. On Linux it also reads your executable's ELF interpreter. A static
executable needs no libc check. A dynamically linked one needs the same
interpreter path and libc family on the host. For glibc, the host's loader must
provide the highest `GLIBC_*` symbol version the executable requires. For musl,
the host's loader must be at least as new as yours. `mise version` on the host
has the final say.

Before it downloads a release for another platform, mise checks that your
executable matches one of the signed checksums for its own official release.
It verifies the release's `SHASUMS256.txt` with its minisign signature and
mise's embedded release key, then the downloaded file's SHA-256 checksum.
:::

### Keep mise on the host {#leaving-mise-installed-on-the-host}

Set `install_mise` to keep the executable mise used on the host after the run:

```toml
[bootstrap.remote]
install_mise = true

[bootstrap.remote.hosts.cache]
host = "cache.example.com"
install_mise = "/usr/local/bin/mise"
```

`true` installs to `~/.local/bin/mise`, where [mise.run](https://mise.run)
installs it. A string names a different executable path. It must be absolute
or start with `~/`, and it cannot be an existing directory. The same choices
work on the command line:

```sh
mise bootstrap remote cache --install-mise
mise bootstrap remote cache --install-mise=/usr/local/bin/mise
mise bootstrap remote cache --no-install-mise
```

A path needs the `=`, so a bare `--install-mise` cannot swallow a host name.
`--install-mise` replaces a `remote_mise` or `bootstrap_command` that the
inventory sets. In config, `install_mise` works with `mise_bin` but not with
`remote_mise` or `bootstrap_command`, which already provide a mise on the host;
use `bootstrap_command` when the host should own the install through its
package manager.

mise installs the executable it would otherwise have staged, then runs the
bootstrap with it, so the host ends on the version you ran. Replacing a mise
that is running is safe, and an identical executable is not uploaded again. A
dry run reports whether mise is already installed at the install path; if it
would install it, the dry run uses a temporary copy.

::: warning Protect the install directory
mise does not use sudo to install itself, so the SSH user must be able to write
the install path; `/usr/local/bin/mise` needs a user who owns that directory.
Anyone else who can write to the directory can replace `mise` for that user, so
keep it writable only by that user. mise checks the installed file's digest,
but only when the host has `sha256sum` or `shasum`, and the check cannot cover
later changes. Without `install_mise`, mise stages into a private `mktemp -d`
directory instead.
:::

Installing mise does not put its directory on the host's `PATH`. The run
itself does not need it, because mise calls the installed executable by its
full path, but `mise` by name in a new terminal or over `ssh host mise` does,
and so do the [`[bootstrap.mise_shell_activate]`](/bootstrap/shell.html)
blocks. `~/.local/bin` is on `PATH` by default on many Linux distributions,
but not on macOS.

mise does not edit the host's shell startup files for this. After the
bootstrap, it reads `PATH` from the SSH user's login shell. When the run
installed or replaced mise and that `PATH` lacks the install directory, mise
warns with a [`[dotfiles]` line entry](/dotfiles/edits.html#lines) for the
startup file that shell reads first. On a Mac with the default zsh:

```text
WARN  /Users/admin/.local/bin/mise is not on mac-mini's login PATH, so `mise` by name does not find it there; add /Users/admin/.local/bin to PATH in the login shell's startup file, for example with this entry in the bootstrap config:
[dotfiles]
"~/.zshenv/mise-path" = { line = 'export PATH="$HOME/.local/bin:$PATH"' }
```

Add the entry to the config the host bootstraps from. The next run applies it
before the check, so the warning goes away. A run that finds the same
executable already installed reports the missing directory only in debug
output, so the warning appears once per install, not on every run. For bash,
the entry names `~/.bash_profile`, `~/.bash_login`, or `~/.profile`,
whichever the login shell reads; for fish, `~/.config/fish/config.fish`. When
`ZDOTDIR` or `XDG_CONFIG_HOME` moves those files, or the path holds characters
the entry cannot quote, the warning says only which directory to add. See
[Put mise on PATH first](/bootstrap/shell.html#put-mise-on-path-first) for the
same entries written by hand.

Return to [remote hosts](/bootstrap/remote.html).
