---
description: "Declare which public keys may log in as each user, create SSH keys held by the Secure Enclave or TPM, and keep SSH client Host entries in ~/.ssh/config, with mise bootstrap."
socialDescription: "Declare authorized keys, hardware-held SSH keys, and SSH client Host entries."
---

# SSH keys and agents

`[bootstrap.ssh]` declares a machine's SSH trust instead of hand-editing it
over SSH:

- [`[bootstrap.ssh.authorized_keys.<user>]`](#authorized-keys) sets the public
  keys that may log in as a user.
- [`[bootstrap.ssh.hardware_keys.<user>]`](#hardware-keys) creates an SSH key
  for a user that this machine's hardware holds: the Secure Enclave on a Mac,
  the TPM on Linux.
- [`[bootstrap.ssh.config]`](#client-host-entries) keeps `Host` entries in a
  marked region of your `~/.ssh/config`, such as the agent socket that holds
  your keys.

mise never creates or copies a private key that could leave the machine. Keep
private keys in hardware: in a key that mise creates there, in an app such as
[Secretive](https://github.com/maxgoedjen/secretive), or in a security key.
Other machines only need its `.pub` line.

These sections work on Linux and macOS.

## Example: CI hosts that accept only hardware keys

A fleet of Mac mini CI runners accepts exactly two keys for the maintainer
account: the maintainer's Secretive key, held in the Secure Enclave of their
Mac, and the TPM-sealed key of `bamboo`, a Linux box that drives the fleet. A
key on disk, such as an old `id_ed25519`, must not work. The policy is two
lines, so it is easy to review:

```toml
# mise.mac-ci.toml, applied to each runner
[bootstrap.ssh.authorized_keys.jdx]
mode = "exact"
key_files = [
  "keys/jdx-secretive.pub", # ecdsa-sha2-nistp256, Secure Enclave
  "keys/bamboo-tpm.pub",    # ecdsa-sha2-nistp256, bamboo's TPM
]
```

The `.pub` files live in the config repository next to this file. Preview the
change before you apply it; in exact mode the dry run lists every key it would
remove and the diff of the file. `-E mac-ci` loads `mise.mac-ci.toml`:

```sh
mise -E mac-ci bootstrap ssh apply --dry-run
```

```text
mise WARN  ssh: exact authorized_keys for jdx removes 1 key(s) the config does not declare:
mise WARN  ssh:   - ssh-ed25519 SHA256:pB1u4C0... jdx@old-laptop
--- /Users/jdx/.ssh/authorized_keys
+++ /Users/jdx/.ssh/authorized_keys (desired)
...
mise ssh: the current file is saved to /Users/jdx/.ssh/authorized_keys.mise-backup-20261128T153000 first
would create directory /Users/jdx/.ssh
would write file /Users/jdx/.ssh/authorized_keys.mise-backup-20261128T153000
would write file /Users/jdx/.ssh/authorized_keys
```

On the maintainer's Mac, every host uses Secretive's agent:

```toml
[bootstrap.ssh.config."*"]
identity_agent = "secretive"
```

On `bamboo`, the runner entries use the TPM agent, and offer only the TPM key:

```toml
[bootstrap.ssh.config."mac-ci-*"]
user = "jdx"
identity_agent = "~/.ssh/tpm-agent.sock"
identity_file = "~/.ssh/id_ecdsa_tpm.pub"
identities_only = true
```

`IdentityFile` names the `.pub` file, which tells ssh which of the agent's keys
to offer; the private half never leaves the TPM. See
[Run the TPM agent](#tpm-agent) for the agent itself.

## Authorized keys {#authorized-keys}

Each table under `[bootstrap.ssh.authorized_keys]` is named after a local user
and writes that user's `~/.ssh/authorized_keys`:

```toml
[bootstrap.ssh.authorized_keys.deploy]
keys = [
  "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIIdM/MDuMaebX95SANsoQ+GnX3Ogc4IDx6RAYmLvp933 ci@example",
  'from="10.0.0.0/8",no-pty ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBDF8ui0ORl/Abze/g20BYijE4hFFtXr6pII+T5NyQBsfwp8cemP10sSOp7+a7r4mAMDMRX74VnzU+QD5x+Nv1tU= backup',
]
key_files = ["keys/alice.pub"]
```

| Key         | Meaning                                                                                                                                          |
| ----------- | ------------------------------------------------------------------------------------------------------------------------------------------------ |
| `keys`      | authorized_keys lines: optional options, the key type, the base64 key, and an optional comment                                                   |
| `key_files` | files of such lines, such as `.pub` files, relative to the declaring config file or starting with `~/`; blank lines and `#` comments are skipped |
| `mode`      | `"ensure"` (the default) adds the declared keys and keeps the others; `"exact"` writes only the declared keys                                    |
| `os`        | OS or OS/arch selectors, as for [system files](/bootstrap/files.html#choose-platforms); the entry is skipped elsewhere                           |

mise checks every declared line before it writes anything: a line that is not a
public key, a key whose base64 does not decode to its stated type, an option
sshd does not know (such as `no-ptty`, which makes sshd ignore the whole line)
or a value it rejects (such as `permitopen="host"` without a port),
or a line that holds two keys run together is an error, which names the entry
and the file the line came from.

### Ensure and exact

`mode = "ensure"` adds each declared key the file lacks, on a line of its own,
and keeps every other line as it is. A key counts as present when the file
holds the same key type and base64, whatever its comment. When the file
authorizes a declared key with other options, mise keeps that line and warns,
since replacing it would change what the key may do; use exact mode for that.
Ensure never removes a key.

`mode = "exact"` writes a header comment and then exactly the declared keys,
in the order declared, and removes every other line. Before it replaces a file
whose content differs, mise saves the old file next to it as
`authorized_keys.mise-backup-<timestamp>`, with the same owner and mode `0600`.
The dry run and apply both list each key that is removed, by type, SHA256
fingerprint, and comment, and the dry run prints the diff.

### Don't lock yourself out {#lockout-guard}

Exact mode can remove the key you are logged in with. When mise runs over SSH
(`SSH_CONNECTION`, `SSH_CLIENT`, or `SSH_TTY` is set) or under sudo, an exact
entry for the user you log in as is refused when:

- sshd exposes the keys this session authenticated with
  ([`ExposeAuthInfo yes`](https://man.openbsd.org/sshd_config#ExposeAuthInfo),
  read from `SSH_USER_AUTH`), and any one of them would be dropped. A login
  that needed two keys (`AuthenticationMethods publickey,publickey`) needs
  both kept. Or
- sshd does not expose them, the file authorizes at least one key now, and
  none of those keys stays. Or
- sshd does not expose them, or exposes one mise cannot read, and the file
  has a line mise cannot read as a key, such as a key type it does not know.
  Exact mode removes that line, and it may be the one you log in with.

A key stays only when the lines that authorize it now come first among its declared lines, with the same options and in the same order; a new line for that key goes after them. sshd uses the first line for a key that lets the client in, so a changed, reordered, or inserted line may change which one applies. Adding
`from=` or `restrict` to the key you log in with may refuse your next login,
and mise cannot tell whether it would, so that also needs `--force`.

```text
mise ERROR refusing to apply [bootstrap.ssh.authorized_keys] in exact mode, which could lock you out of this SSH session:
  /Users/jdx/.ssh/authorized_keys: no key authorized now stays authorized with the same options
Add a key you log in with to the config, or run `mise bootstrap ssh apply --force` if you have another way in.
```

Nothing is written when the guard refuses. A dry run warns instead of failing.
`mise bootstrap ssh apply --force` applies the entry anyway; the full
`mise bootstrap` has no such flag, so run the forced apply on its own first.
Under sudo, the user you log in as is `SUDO_USER`.

Keep a second session open while you change the keys of a remote machine, and
test a new login before you close it.

### Files mise writes

| Path                                         | Owner    | Mode   |
| -------------------------------------------- | -------- | ------ |
| `~<user>/.ssh`                               | the user | `0700` |
| `~<user>/.ssh/authorized_keys`               | the user | `0600` |
| `~<user>/.ssh/authorized_keys.mise-backup-*` | the user | `0600` |

Every line mise writes ends with a newline, and ensure mode first adds the
missing newline at the end of a file that lacks one, so an appended key is
never glued onto the last line. `mise bootstrap ssh status` warns about a line
that already holds two keys run together, since only the first of them works.

For your own user, mise reads and writes under `$HOME` as you, never through
sudo, so your files stay yours. That holds for `~/.ssh/config` too. A file of
yours that mise cannot read or change is an error naming it. When `$HOME` belongs to someone else, as it can under
sudo, mise uses the home directory the account database names for you instead,
so root never writes its files into another user's home. For another user, it writes under the home directory the account database names, as that
user's owner and primary group. That change runs as root: through sudo unless
mise already runs as root, as with [system files](/bootstrap/files.html#how-mise-applies-changes).
Reading another user's file to compare it also uses sudo. The user must exist;
to create one, see [Linux users and groups](/bootstrap/accounts.html), which
`mise bootstrap` applies first.

## Hardware keys {#hardware-keys}

Each table under `[bootstrap.ssh.hardware_keys]` is named after a local user and
gives that user one SSH key that cannot leave the machine:

```toml
[bootstrap.ssh.hardware_keys.deploy]
```

`mise bootstrap` creates the key when it is missing and prints its public half,
which you add to [`authorized_keys`](#authorized-keys) on the machines it may
log in to:

```text
mise ssh: created the hardware key of deploy, /home/deploy/.ssh/id_hardware.pub; add its public key, printed here too, to authorized_keys on the machines it may log in to
ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBDF8ui0ORl/Abze/g20BYijE4hFFtXr6pII+T5NyQBsfwp8cemP10sSOp7+a7r4mAMDMRX74VnzU+QD5x+Nv1tU= deploy@build-1
```

Read it again later from `~deploy/.ssh/id_hardware.pub`, or compare the
fingerprint that `mise bootstrap ssh status` shows.

| Key    | Meaning                                                                                                                |
| ------ | ---------------------------------------------------------------------------------------------------------------------- |
| `name` | the key's file name in the user's `~/.ssh`, `"id_hardware"` by default; the public key is this name with `.pub`        |
| `os`   | OS or OS/arch selectors, as for [system files](/bootstrap/files.html#choose-platforms); the entry is skipped elsewhere |

|                     | macOS                                              | Linux                                                                 |
| ------------------- | -------------------------------------------------- | --------------------------------------------------------------------- |
| Held by             | the Secure Enclave                                 | the TPM 2.0                                                           |
| Created with        | `sc_auth`, part of macOS                           | mise                                                                  |
| Key type            | `sk-ecdsa-sha2-nistp256@openssh.com`               | `ecdsa-sha2-nistp256`                                                 |
| `~/.ssh/<name>`     | a reference to the key, useless on another machine | does not exist                                                        |
| `~/.ssh/<name>.tpm` | does not exist                                     | the private key, encrypted so that only this machine's TPM can use it |
| Used by ssh         | directly, through `security_key_provider`          | through [mise's agent](#tpm-agent), with `identity_agent`             |

The key has no passphrase and asks for no touch, so that scripts and services
can use it. Anyone who can run commands as the user can log in with it while
they are on the machine, but nobody can take it with them.

mise only adds. It never replaces or deletes a key, in hardware or in
`~/.ssh`. When a file with the key's name is something else, such as an
ordinary private key, or a key copied from another Mac, status shows what is
in the way and apply stops. A machine without a Secure Enclave or TPM is an
error too: mise does not fall back to a key on disk. When only the files are
gone and the Secure Enclave still holds the key, mise writes them again.

An existing key works too. If `~/.ssh/id_ecdsa_tpm.tpm` and
`~/.ssh/id_ecdsa_tpm.pub` are there already, set `name = "id_ecdsa_tpm"` and
mise finds it.

The key belongs to the declared user. For a user other than the one running
mise, as in [pull mode](/bootstrap/pull.html), mise uses root only to become
that user, and does the rest as them.

### Use the key

One Host entry covers both systems, because each ignores the other's option:

```toml
[bootstrap.ssh.config."*.example.com"]
identity_file = "~/.ssh/id_hardware"
identities_only = true
security_key_provider = "/usr/lib/ssh-keychain.dylib" # macOS
identity_agent = "~/.ssh/tpm-agent.sock"              # Linux
```

If the same hosts also use a FIDO security key on Linux, give each system its
own entry with `os`, since `security_key_provider` applies to those keys.

`[bootstrap.ssh.config]` writes the `~/.ssh/config` of the user running mise.
In pull mode that is root, so write the account's file with
[`[dotfiles]`](/dotfiles.html) there.

### On a Mac {#secure-enclave}

The user must be logged in at the Mac's screen, both to create the key and to
use it. The screen may be locked. After a restart or a logout the key does not
work until the user logs in there again, because that login opens the keychain
that protects it. An SSH login does not, not even with a password.

While the user is logged out, `mise bootstrap` fails to create a key and says
why. A key that exists still shows as unchanged, and a server accepts its
public half, but signing fails and ssh reports `device not found`.

On a Mac nobody sits at, turn on automatic login and stay logged in. A key
that has to work with nobody logged in cannot be held this way. That includes
a service account that never logs in, and root.

`sc_auth list-ctk-identities` lists the key as `mise-<name>` with a date two
years ahead and `Valid: NO`. Both are about a certificate that macOS makes
with the key and ssh does not use. The key still logs in after that date.

To remove a key, find its hash with `sc_auth list-ctk-identities`, run
`sc_auth delete-ctk-identity -h <hash>` as the user, and delete the two files.

This needs a macOS whose `sc_auth` has `create-ctk-identity`. It was tested on
macOS 15 and 27.

### On Linux {#tpm}

The user needs access to `/dev/tpmrm0`, which most distributions give to the
group `tss`, and nothing else: mise talks to the TPM itself. It creates the key
with the groups the account database lists, so a membership that the same run
has just added counts, even though it does not reach sessions that are already
open.

ssh reaches the key through [mise's agent](#tpm-agent), which has to be running.

The `.tpm` file is in the TPM 2.0 key file format, which
[ssh-tpm-agent](https://github.com/Foxboron/ssh-tpm-agent) uses too. Its
P-256 keys without a PIN work here, and mise's keys work there. Clearing the
TPM, in the firmware settings for example, makes every such key useless.

To remove a key, delete its two files.

## Client Host entries {#client-host-entries}

`[bootstrap.ssh.config]` writes `Host` entries into your `~/.ssh/config`. Each
key is a Host pattern, or several separated by spaces:

```toml
[bootstrap.ssh.config."build-*.internal"]
user = "ci"
port = 2222

[bootstrap.ssh.config.bastion]
hostname = "203.0.113.10"
identity_agent = "1password"
```

| Key                     | ssh_config option     | Value                                                                                                                |
| ----------------------- | --------------------- | -------------------------------------------------------------------------------------------------------------------- |
| `hostname`              | `HostName`            | the real host name or address                                                                                        |
| `user`                  | `User`                | the user to log in as                                                                                                |
| `port`                  | `Port`                | the port                                                                                                             |
| `identity_agent`        | `IdentityAgent`       | an agent socket path, `"none"`, `"SSH_AUTH_SOCK"`, or an [agent name](#agents)                                       |
| `identity_file`         | `IdentityFile`        | the key to offer; for an agent's key, its `.pub` file                                                                |
| `identities_only`       | `IdentitiesOnly`      | `true` to offer only the configured identity                                                                         |
| `security_key_provider` | `SecurityKeyProvider` | the library that reaches a security key; `/usr/lib/ssh-keychain.dylib` is the Mac's [Secure Enclave](#hardware-keys) |
| `os`                    | none                  | OS or OS/arch selectors; the entry is skipped elsewhere                                                              |

mise keeps the entries between two marker comments and leaves the rest of the
file alone:

```text
Host personal
  User me
# >>> mise:ssh >>> managed by mise — do not edit between markers
Host build-*.internal
  User ci
  Port 2222

Host bastion
  HostName 203.0.113.10
  IdentityAgent "~/Library/Group Containers/2BUA8C4S2C.com.1password/t/agent.sock"

# what follows applies to every host again
Match all
# <<< mise:ssh <<<
```

Apply replaces what is between the markers, appends the region when the file
has none, and creates the file when it is missing. It works like a
[`block` in a system file](/bootstrap/files.html#blocks): `~/.ssh/config` must
be a regular file, so a symlinked dotfile is refused. Removing every entry from
the config leaves the last region in place; delete it by hand.

ssh uses the first value it finds for each option, reading the file from the
top. Entries are written in the order declared, except that a `Host *` entry
goes last, so a specific entry can override it. Your own lines above the region
come first, so a `Host *` of yours with an `IdentityAgent` wins over the
region's; move it below the region or into the config. The region ends with
`Match all`, so your lines below it apply to every host, as they would without
the region, and not only to its last entry.

A value with a space or an apostrophe, or one that starts with `#`, is written
in double quotes. A value that holds a double quote or a newline is rejected,
and so is a Host pattern with a quote or apostrophe in it.

Entries merge by Host pattern across the
[config hierarchy](/configuration.html#configuration-hierarchy): the most local
declaration of a pattern is used as a whole.

### Agents {#agents}

`identity_agent` accepts the name of an app that keeps keys in hardware or a
vault, and writes that app's socket path:

| Name          | Platform | Socket                                                                      |
| ------------- | -------- | --------------------------------------------------------------------------- |
| `"secretive"` | macOS    | `~/Library/Containers/com.maxgoedjen.Secretive.SecretAgent/Data/socket.ssh` |
| `"1password"` | macOS    | `~/Library/Group Containers/2BUA8C4S2C.com.1password/t/agent.sock`          |
| `"1password"` | Linux    | `~/.1password/agent.sock`                                                   |

Status and apply warn when the socket does not exist yet, which usually means
the app is not installed or not running. mise does not install these apps.
Secretive is a GUI app; to install it with mise, add its cask to
[`[bootstrap.packages]`](/bootstrap/packages/brew-cask.html):

```toml
[bootstrap.packages]
"brew-cask:secretive" = "latest"
```

### Run the TPM agent {#tpm-agent}

<a id="run-ssh-tpm-agent"></a>

On Linux, ssh reaches a key in the TPM through an agent, and mise has one:

```sh
mise bootstrap ssh agent
```

It listens on `~/.ssh/tpm-agent.sock` until you stop it, and serves every `.tpm`
key in `~/.ssh`. Keys added later need no restart. Only the user who started it
can connect, and it refuses to add, remove or lock keys.

This creates the key for the user `deploy` on Debian or Ubuntu, and runs the
agent as a system unit, so that it is there without a login:

```toml
# may open the TPM; declared here because the package that creates it comes later
[bootstrap.groups.tss]
system = true

# other groups and fields of an existing account stay as they are
[bootstrap.groups.deploy]
[bootstrap.users.deploy]
group = "deploy"
groups = ["tss"]

[bootstrap.packages]
"apt:tpm-udev" = "latest" # gives /dev/tpmrm0 to the group tss

[bootstrap.files."/etc/systemd/system/mise-ssh-agent-deploy.service"]
content = """
[Unit]
Description=SSH agent for the TPM keys of deploy

[Service]
User=deploy
ExecStart=/usr/local/bin/mise bootstrap ssh agent
Restart=on-failure
RestartSec=5

[Install]
WantedBy=multi-user.target
"""
notify = ["mise-ssh-agent-deploy"]

[bootstrap.ssh.hardware_keys.deploy]

[bootstrap.services.mise-ssh-agent-deploy]
state = "running"
```

Put the path of your mise in `ExecStart`. The user must be able to run it, so a
mise in another user's home does not work. Bootstrap applies these
[in the order shown](/bootstrap.html#how-it-runs).

For keys with a PIN or RSA keys, which mise's agent does not serve, run
`ssh-tpm-agent -l ~/.ssh/tpm-agent.sock` instead. It loads keys only when it
starts, so restart it after adding one.

## Preview and apply

```sh
mise bootstrap ssh status            # one row per user and key, and one for ~/.ssh/config
mise bootstrap ssh status --json     # the same, with origin details
mise bootstrap ssh status --missing  # exit 1 if anything would change
mise bootstrap ssh apply --dry-run   # list removed keys, the diff, and each write
mise bootstrap ssh apply             # apply after a confirmation prompt
mise bootstrap ssh apply --yes       # apply without prompting
mise bootstrap ssh apply --authorized-keys  # only authorized_keys, no Host entries or hardware keys
```

`mise bootstrap` applies `ssh` after [system files](/bootstrap/files.html) and
before [services](/bootstrap/services.html); select it with `--only ssh` or
leave it out with `--skip ssh`. `mise bootstrap status` lists the same rows.
