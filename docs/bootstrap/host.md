---
description: "Set a machine's hostname and timezone from mise.toml, on Linux, macOS, and Windows."
socialDescription: "Set a machine's hostname and timezone with mise bootstrap."
---

# Hostname and timezone

A new server comes with whatever hostname and timezone its provider gave it.
`[bootstrap.settings.host]` declares them, so `mise bootstrap` sets them instead
of `hostnamectl set-hostname` and `timedatectl set-timezone` by hand:

```toml
[bootstrap.settings.host]
hostname = "web-1"
timezone = "UTC"
```

Both keys are optional. mise reads each value from the machine, compares it with
the config, and changes only the ones that differ, so a second run changes
nothing. Changing them needs root, so mise runs the commands with `sudo`,
through the same privileged helper it uses for
[system files](/bootstrap/files.html). On Windows, run mise in a terminal opened
with "Run as administrator".

| Key        | Value                                                   | Linux                                                       | macOS                                                          | Windows                            |
| ---------- | ------------------------------------------------------- | ----------------------------------------------------------- | -------------------------------------------------------------- | ---------------------------------- |
| `hostname` | A hostname, such as `web-1` or `web-1.example.com`      | `hostnamectl set-hostname`, and the `127.0.1.1` hosts entry | `scutil --set` for `HostName`, `LocalHostName`, `ComputerName` | The computer name, after a restart |
| `timezone` | An IANA timezone name, such as `UTC` or `Europe/Berlin` | `timedatectl set-timezone`                                  | `systemsetup -settimezone`                                     | The matching Windows time zone     |

A hostname is one or more dot-separated parts of letters, digits, and hyphens.
Each part is 1 to 63 characters and does not start or end with a hyphen, and
the whole name is at most 64 characters. Windows allows
[fewer names](#on-windows). On Linux and macOS, a timezone must be a zone file under
`/usr/share/zoneinfo`, not one of its tables such as `zone.tab`; a minimal
container image may need the `tzdata` package first. A missing zone stops the
apply before either key changes.

## One config for every host {#templates}

Both values are [templates](/bootstrap.html#templates), so one configuration can
name each machine of a [remote inventory](/bootstrap/remote.html) after its
entry:

```toml
[bootstrap.remote.hosts.web-1]
host = "203.0.113.10"
user = "admin"

[bootstrap.remote.hosts.web-2]
host = "203.0.113.11"
user = "admin"

[bootstrap.settings.host]
hostname = "{{ bootstrap.host.name }}"
timezone = "UTC"
```

`mise bootstrap remote web-1` sets that host's name to `web-1`. On a local
`mise bootstrap`, <code v-pre>{{ bootstrap.host.name }}</code> is the machine's
running hostname, and a hostname template that renders that name leaves the
hostname alone: it does not copy a temporary running name into
`/etc/hostname`, or on macOS over the computer's other names. The timezone is
still set. A config root whose template leaves the hostname alone and another
root that sets one are an error. A host's
[`vars`](/bootstrap/remote.html#per-host-values) work too, such as
<code v-pre>{{ bootstrap.host.vars.hostname | default(value=bootstrap.host.name) }}</code>.

Dotfiles and hooks render when they run, so those after the host step see the
new name in `bootstrap.host.hostname`, and so does a dry run's preview of them.
[System files](/bootstrap/files.html), services and
Compose projects are rendered and checked before anything changes, so on the run
that renames the machine they still see the old one, and so does
`bootstrap.host.name` on a local run. In those templates, write the hostname
itself. Under `mise bootstrap remote`, `bootstrap.host.name` is the inventory
name, which works there when it is also the hostname you set.

## Linux

mise reads the configured hostname from `/etc/hostname` and the running one from
the kernel, and sets both with `hostnamectl set-hostname`, which needs systemd.

It also keeps `/etc/hosts` naming the machine, so tools such as `sudo` can
resolve it. The first `127.0.1.1` line gets the new name in place of its
names, with the short name after a fully qualified one, as Debian writes it:

```text
127.0.1.1 web-1.example.com web-1
```

A `127.0.1.1` line that already lists the name is left alone. Without such a
line, mise adds one, unless another line already names the machine, such as one
for its public address. Other lines are not changed.

The timezone is the zone `/etc/localtime` links to, set with
`timedatectl set-timezone`. `UTC` and `Etc/UTC` are different links, so declare
the name the machine already uses if you want no change on an existing machine.
`posix/Europe/Berlin` is the same zone as `Europe/Berlin`. When
`/etc/localtime` is a copy rather than a link, mise compares it with the
declared zone's file.

mise replaces `/etc/hosts` with a new file, so a failed write leaves the old one
in place. When `/etc/hosts` is a mount point, as in a container, or in a
read-only `/etc`, mise writes it in place, and keeps the old content in
`/etc/hosts.mise-bak`, or a temporary file, until the write succeeds. A backup
left by an earlier failed write is kept as it is, and the new one goes to
`/etc/hosts.mise-bak.1` and so on. mise does not write through a
link: when `/etc/hosts` is one and needs the new name, status reports the
hostname as unknown and apply refuses before changing anything.

::: tip Cloud images
cloud-init sets the hostname from the provider's metadata on every boot unless
`preserve_hostname` is true. If a rebooted server gets its old name back, keep
cloud-init's hands off it with a [system file](/bootstrap/files.html):

```toml
[bootstrap.files."/etc/cloud/cloud.cfg.d/99-preserve-hostname.cfg"]
content = "preserve_hostname: true\n"
```

:::

## macOS

`hostname` sets three names with `scutil --set`: `HostName` and `ComputerName`
to the hostname, and `LocalHostName`, the Bonjour name, to its first part,
since that one cannot hold dots. Status compares all three.

The timezone is the zone `/etc/localtime` links to, set with
`systemsetup -settimezone`. systemsetup accepts only the zones
`systemsetup -listtimezones` shows, which leave out some that macOS has, such as
`UTC` and `Etc/UTC`; for those, mise links `/etc/localtime` to the zone's file,
which is what systemsetup does for the zones it accepts.

## Preview and apply

`mise bootstrap` applies the section first, before accounts and packages, so
the rest of the run and the services it starts see the new name and timezone.
It belongs to the `settings` part, so `--skip settings` leaves it out.

`mise bootstrap status`, `mise bootstrap plan`, and `mise bootstrap --dry-run`
show what would change:

```text
$ mise bootstrap plan
Action  Resource       Phase  Current                                Desired  Config
update  host:hostname         debian (/etc/hosts 127.0.1.1: debian)  web-1
update  host:timezone         Europe/Berlin                          UTC

$ mise bootstrap --dry-run --only settings
mise bootstrap: host
mise host: would set hostname debian (/etc/hosts 127.0.1.1: debian) -> web-1
mise host: would set timezone Europe/Berlin -> UTC
```

The current value names each part that disagrees, such as a running hostname
that differs from `/etc/hostname`, or a `/etc/hosts` line for another name.

`mise bootstrap settings` works on the section too:

```sh
mise bootstrap settings status host
mise bootstrap settings apply host --dry-run
```

Across config files, a more local config's value for a key wins. Independent
bootstrap roots that set a key to different values are an error.

## On Windows

`hostname` is the computer name. **Windows starts using a new name when it
restarts**, which mise does not do for you. Until then, status shows both names
and mise reminds you to restart, but a second run changes nothing.
<code v-pre>{{ bootstrap.host.hostname }}</code> is the new name as soon as mise
has set it, also in later runs before the restart.

Windows does not take every name:

- It has no dots. Use `web-1`, not `web-1.example.com`.
- It is not only digits.
- Older network protocols see only the first 15 characters, so keep names that
  differ only after those apart in another way.

mise does not compare upper and lower case, as Windows does not. It refuses to
rename a computer that is in an Active Directory domain, since the domain has to
rename its account too. A name that mise refuses shows as unknown, and apply
fails before it changes either key.

Windows has its own names for time zones. mise translates the IANA name with the
list that comes with Windows, so `Europe/Berlin` becomes
`W. Europe Standard Time`, which status shows as the current value. Several IANA
names can mean the same Windows time zone. Changing one for another then changes
nothing. When someone turned off "Adjust for
daylight saving time automatically", mise turns it on again for a zone that has it. Translating needs Windows 10 version 1703, Windows Server 2019, or
later.

## See also

- [Remote bootstrap](/bootstrap/remote.html) to apply a config to a fleet of
  machines.
- [macOS power and host checks](/bootstrap/macos-host.html) for other
  machine-wide settings on a Mac.
