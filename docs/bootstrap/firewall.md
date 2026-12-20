---
description: "Manage a Linux host firewall with nftables, firewalld, or UFW, or the macOS Application Firewall, from mise.toml."
socialDescription: "Manage a Linux host firewall or the macOS Application Firewall from mise.toml."
---

# Host firewall

Declare a Linux host firewall in `[bootstrap.linux.firewall]` and mise applies
it with nftables, firewalld, or UFW. mise keeps its rules apart from rules that
other tools or people added, so you can adopt it on a host that already has a
firewall.

On macOS, declare the built-in Application Firewall in
[`[bootstrap.macos.firewall]`](#macos) instead. It filters by application, not
by port or address, so it has its own, smaller set of keys.

## Example

This example denies incoming traffic except HTTPS from anywhere and SSH from
one administration address. Replace `203.0.113.10/32` with your network and
`22` with your SSH port before you apply it. `backend = "auto"` uses a firewall
that is already installed; it does not install one.

```toml
[bootstrap.linux.firewall]
backend = "auto"
default_incoming = "deny"
default_outgoing = "allow"

[[bootstrap.linux.firewall.rules]]
name = "https"
port = 443
protocol = "tcp"

[[bootstrap.linux.firewall.rules]]
name = "ssh-admin"
port = 22
protocol = "tcp"
source = "203.0.113.10/32"
action = "limit"
```

Check the policy with
[`mise bootstrap firewall status`](/cli/bootstrap/firewall/status.html),
preview the commands with `--dry-run`, then apply them with
[`mise bootstrap firewall apply`](/cli/bootstrap/firewall/apply.html):

```sh
mise bootstrap firewall status
mise bootstrap firewall apply --dry-run
mise bootstrap firewall apply
```

The full [`mise bootstrap`](/bootstrap.html) applies the firewall after
packages, files, and system services, and before Compose projects.

## Avoid locking yourself out {#ssh-lockout-protection}

When you run mise over SSH with an incoming policy of `deny` or `reject`, mise
reads `SSH_CONNECTION` and refuses the configuration unless a present incoming
TCP `allow` or `limit` rule covers your client address, the server address, and
the SSH port, without an `interface`. The rule in the example above does that
for a client at `203.0.113.10` connecting to port 22.

Until a covering rule exists, `mise bootstrap firewall apply` and
`mise bootstrap` refuse before they change anything. The read-only commands,
`mise bootstrap firewall status`, `apply --dry-run`, `mise bootstrap status`,
`mise bootstrap plan`, and `mise bootstrap --dry-run`, report the firewall as
`unknown` with the reason instead. A dry run then warns that the change needs
manual action and still exits 0, so a CI check on `mise bootstrap --dry-run`
does not catch the lockout. mise also refuses when:

- `SSH_CONNECTION` is missing, for example because `sudo` removed it, and mise
  finds an `sshd` parent process or cannot inspect its process ancestry.
- A `deny` or `reject` rule that covers the connection comes before the allow
  rule (nftables and UFW), or covers it at all (firewalld, which cannot
  guarantee that the allow wins).

Set `allow_lockout = true` only when you have another way into the host, such
as a provider console.

Each backend switches to the new ruleset without a gap: nftables replaces its
table in one transaction, firewalld changes its permanent policies and then
reloads once, and UFW adds the new rules before it removes the old ones and
applies the default policy last. A half-applied ruleset does not drop your
session.

## Choose a backend {#backends}

| `backend`          | What mise manages                                                                                                                                                       |
| ------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `"auto"` (default) | The backend an earlier mise run used, if still installed; else an active firewalld or UFW; else nftables, firewalld, or UFW, whichever is installed first in that order |
| `"nftables"`       | Its own `inet mise_bootstrap` table, saved to `/etc/mise/bootstrap/firewall.nft` and loaded at boot by `mise-bootstrap-firewall.service`                                |
| `"firewalld"`      | Permanent policies `mise-bootstrap-in` and `mise-bootstrap-out`; mise starts firewalld if it is not running                                                             |
| `"ufw"`            | Rules whose comment is `mise:<name>`, in declared order; mise enables UFW after the rules are in place                                                                  |

The nftables input chain always accepts established and related connections,
loopback traffic, and ICMP and ICMPv6 before the declared rules, whatever
`default_incoming` says. mise checks the generated ruleset before it loads it,
and firewalld validates its permanent configuration before mise reloads it.

### Boot units {#boot-units}

Each backend has a systemd unit that loads its rules at boot:
`mise-bootstrap-firewall.service` for nftables, which mise writes, and
`firewalld.service` and `ufw.service`, which the packages ship. An apply that
enables the firewall also enables and starts or reloads that unit, so
`systemctl is-active` on it says whether the rules are loaded and they load
again after a reboot. Starting it leaves no gap: the nftables unit loads the
same ruleset again in one transaction, and the others do nothing while their
rules are loaded. mise writes the nftables rules file and unit before it loads
the rules, and before a switch removes another backend's rules, so a full disk
fails the apply before anything changes, but puts them in place only after the
rules load, so a reload never loads rules an apply did not
finish loading; two applies at once take turns. `state = "disabled"` stops and
disables the nftables unit; mise leaves `firewalld.service` and `ufw.service`
running, and enabled or not as it found them. mise notes each of those two
that an apply has to enable for boot, before it does so. A switch away from that
backend disables its unit again once mise's rules are gone, a successful apply
for another backend disables one that an apply which stopped early left
enabled (status reports such a unit as drift),
and `state = "absent"` disables every unit mise enabled.

`mise bootstrap firewall status` shows the unit's state after the backend,
for example `enabled via nftables; mise-bootstrap-firewall.service active,
enabled`. A unit that is stopped or would not start at boot counts as drift,
and the next apply fixes it. Only `enabled` counts as starting at boot:
`enabled-runtime` ends at the next reboot, so an apply enables the unit for
good. A masked unit also counts as drift, and the apply fails to enable it
rather than skipping it; unmask it with `systemctl unmask`. So does a missing
`ufw.service` or `firewalld.service`: without it nothing loads the rules at
boot. A masked
`mise-bootstrap-firewall.service`, or nftables rules that `nft -c` rejects,
stops a switch to nftables before it removes the old backend's rules. With
`state = "absent"`, a `mise-bootstrap-firewall.service`, rules file or table
that an earlier apply left behind is disabled and deleted, whichever backend is
in use now, so it cannot load the rules again at boot. When the old backend's
rules are gone but its unit cannot be stopped, a switch to another backend
still goes ahead once the unit and rules files are deleted, and warns;
`state = "absent"` reports the failure instead, whichever backend it names,
and the next apply stops the unit, which stays active after its file is
deleted. If the
table cannot be deleted, the apply stops before it touches the unit or its
files, so the old rules stay in force now and at boot.

The nftables backend neither needs nor starts the distribution's
`nftables.service`, which is disabled by default on Ubuntu and Debian. If you
use it, its `/etc/nftables.conf` usually starts with `flush ruleset`, so
`mise-bootstrap-firewall.service` loads after it at boot, stops when it stops,
and loads its table again when it restarts or reloads. Starting
`nftables.service` while mise's unit is running is the exception: it removes
mise's table and leaves the unit active. `status` reports that as drift, and
an apply loads the table again.

If you name a backend and its command is not installed, apply fails instead of
falling back to another backend. `status` and `plan` show which backend is in
use. When the backend changes, for example from UFW to nftables, mise removes
its rules from the old backend as part of the apply.

### Install the backend in the same run

Because the firewall comes after packages and system services in
`mise bootstrap`, one config can install the backend and then apply the policy:

```toml
[bootstrap.packages]
"apt:nftables" = "latest"

[bootstrap.linux.firewall]
backend = "nftables"
default_incoming = "deny"
# plus rules, such as the SSH rule from the example above
```

`mise bootstrap firewall apply` on its own does not install packages, so run
the full `mise bootstrap` the first time.

## Write rules

Each `[[bootstrap.linux.firewall.rules]]` entry is one rule. mise identifies a
rule by its `name`, so keep names stable.

| Field         | Values                                     | Default      | Notes                                                          |
| ------------- | ------------------------------------------ | ------------ | -------------------------------------------------------------- |
| `name`        | Up to 64 ASCII letters, digits, `-`, `_`   | Required     | Unique within the firewall                                     |
| `state`       | `"present"`, `"absent"`                    | `"present"`  | `"absent"` removes a rule mise added earlier                   |
| `direction`   | `"incoming"`, `"outgoing"`                 | `"incoming"` |                                                                |
| `action`      | `"allow"`, `"limit"`, `"deny"`, `"reject"` | `"allow"`    | `"limit"` needs incoming TCP and is not available on firewalld |
| `protocol`    | `"tcp"`, `"udp"`, `"sctp"`, `"dccp"`       | Any          | UFW supports only `"tcp"` and `"udp"`                          |
| `port`        | Number, or a range such as `"8000-8010"`   | Any          | Needs `protocol`                                               |
| `source`      | IPv4 or IPv6 CIDR, such as `"10.0.0.0/8"`  | Any          |                                                                |
| `destination` | IPv4 or IPv6 CIDR                          | Any          | Same address family as `source`                                |
| `interface`   | Interface name, such as `"eth0"`           | Any          | nftables and UFW only                                          |

With nftables and UFW, rules apply in the order you declare them, and the
first rule that matches wins; after a successful apply, mise's rules are in
that order. An apply moves existing rules when you reorder them. nftables
replaces its whole table in one transaction.

UFW checks incoming and outgoing rules separately, so mise orders each
direction on its own. It moves its rules within UFW's rule files
(`/etc/ufw/user.rules` for IPv4 and `user6.rules` for IPv6), each into a place
one of its rules held, so rules it does not manage keep their places. A rule
you edit goes back between the same rules as before. An apply adds all of
mise's rules again at the end before it puts them back, so it first saves
where they were in `/var/lib/mise/bootstrap/ufw-order.json`; if it fails in
between, status reports drift and the next apply puts them back by that file.
Rules you add or delete after the failed apply are fine; mise's rules stay on
the side of an added rule that they were on when you added it. If you moved a
rule instead, mise cannot tell where you meant it to go relative to its own, so
it refuses until you put that rule back, or delete that file to keep mise's
rules where they are. mise cannot always tell a change made while it applies
from its own, so don't change UFW's rules during an apply.
mise refuses to move one of its rules past a rule it does not manage that was
added or changed in the meantime, as it cannot tell where that rule belongs;
delete it, apply, and add it back. While it rewrites the
files, mise holds UFW's own lock, so a `ufw` command run meanwhile waits rather
than having its change overwritten; a hand edit of those files is not covered.
mise loads each file with `iptables-restore -n`, which replaces that address
family's UFW chains in one transaction, and writes the files only after every
family has loaded. If a load or a file write fails, mise loads and writes back
the previous order of every family it had changed, so once that succeeds the
two families, and UFW's live rules and its files, agree again. A file it cannot
write back keeps the new order live too. If loading a previous order back
fails, or mise itself is killed in the middle, UFW's live rules can differ from
its files: the error says so, and `ufw reload` loads the order in the files.
Status reads the files, and reports drift until the next apply finishes. An
order that would move one of mise's rules past a rule mise does not manage
could change what either rule lets in, so the apply refuses it, before changing
anything for a rule that was there before the apply, and `--dry-run` shows only
that refusal. A switch from another backend to UFW
checks this before it removes the other backend's rules. With `IPV6=no` in
`/etc/default/ufw`, mise checks only the IPv4 rules.

firewalld checks every deny and reject rule in a policy before
any allow rule, whatever the order. When a rule needs a feature the chosen
backend lacks, mise asks you to pick another backend instead of applying a
weaker rule.

`action = "limit"` rate-limits new incoming TCP connections from each source
address. UFW uses its own limit, which rejects an address after six connection
attempts within 30 seconds. The nftables backend drops new connections from an
address that exceeds 12 a minute, after a burst of five. The two backends'
limits are not identical. firewalld can only limit a rule as a whole, which
would let one address use up everyone's budget, so mise refuses `limit` rules
there.

## How configs combine

When several config files declare `[bootstrap.linux.firewall]`, the most local
value of each top-level key wins, and rules merge by `name`: a more local rule
replaces an inherited rule with the same name. Declaring the same name twice in
one file is an error.

## Remove rules or the firewall {#ownership-and-deletion}

Deleting a rule, or the whole section, from your configuration does not delete
anything on the host. mise keeps the rules it applied until you remove them
explicitly, so several config files can each add rules without removing each
other's. The rule's place can still change: see the next list.

- To remove one rule, keep its `name` and set `state = "absent"`.
- A rule kept on record moves after every declared rule on the next
  successful apply, and kept rules keep their order among themselves. With
  nftables and UFW a rule that no config declares then never overrides one
  that a config does. So if you remove the declaration of an allow rule that
  came before an overlapping deny, the allow stays but moves behind the deny,
  and stops letting that traffic in.
- `state = "disabled"` removes mise's policy from the running firewall but
  keeps its rules on record. With UFW it disables UFW for the whole host.
- `state = "absent"` deletes mise's rules and its record of them, and leaves
  other rules alone.
- `exclusive = true` drops any mise rule that the current configuration does
  not declare. With UFW it runs `ufw reset`, which also deletes rules that mise
  did not create.

A rule that mise keeps on record but no config declares any more stays in
force while the firewall is enabled, so `status` and `plan` list it with
`not declared, kept on record` and the two ways to remove it. They list it with
`state = "disabled"` too, although the firewall does not enforce it then. With
`exclusive = true` they list it as a rule the next apply removes; a disabled
firewall only drops it from the record, and disabled UFW keeps it among its
own rules.

Removing the whole `[bootstrap.linux.firewall]` section also keeps the
firewall, but leaves mise nothing to compare it with, so status cannot list
its rules. It says that an earlier run applied a firewall that no config
declares; declare the section again to see the rules, or set
`state = "absent"` in it to remove them. If status cannot look for that record,
for example because root wrote it into a directory other users cannot enter,
it reports the firewall as unknown; run status as root to check.

Status shows `coexisting` or `exclusive` for the last choice. Disabling or
deleting the firewall, removing a rule, and exclusive mode are flagged as
destructive changes in the confirmation prompt. `--yes` and non-interactive
runs skip that prompt, so check `exclusive` before you apply. With UFW, the
`apply --dry-run` preview lists the `ufw --force reset` that exclusive mode
runs and the `ufw default` policy commands.

## Preview and apply

```sh
mise bootstrap firewall status            # backend, boot unit, policy, and each rule
mise bootstrap firewall status --json     # the same, as JSON
mise bootstrap firewall status --missing  # exit 1 if anything would change
mise bootstrap firewall apply --dry-run   # print the backend commands
mise bootstrap firewall apply             # apply after a confirmation prompt
mise bootstrap firewall apply --yes       # apply without prompting
```

A plan describes the changes mise makes, not whether a service is reachable.
mise's rules filter traffic to and from the host itself. Forwarded
traffic, such as connections to ports that Docker publishes for containers,
does not pass through them, and other firewall tools on the host can still
block or allow traffic. Test reachability from the networks that use each
service.

## Reference

| Key                | Values                                                        | Default     |
| ------------------ | ------------------------------------------------------------- | ----------- |
| `backend`          | `"auto"`, `"nftables"`, `"firewalld"`, `"ufw"`                | `"auto"`    |
| `state`            | `"enabled"`, `"disabled"`, `"absent"`                         | `"enabled"` |
| `default_incoming` | `"allow"`, `"deny"`, `"reject"`                               | `"deny"`    |
| `default_outgoing` | `"allow"`, `"deny"`, `"reject"`                               | `"allow"`   |
| `exclusive`        | `true` drops mise rules this configuration does not declare   | `false`     |
| `allow_lockout`    | `true` skips the [SSH lockout check](#ssh-lockout-protection) | `false`     |
| `rules`            | Array of [rules](#write-rules)                                | `[]`        |

### Privileges

On Linux, firewall management needs root, even to read the current state. When you are
not root, mise runs its firewall helper through `sudo` for `status`, `plan`,
and `apply`, and passes the plan to it on standard input rather than through a
shell. Set
[`system_packages.sudo = false`](/configuration/settings.html#system_packages.sudo)
to forbid elevation. mise records what it applied in
`/var/lib/mise/bootstrap/firewall.json`.

## macOS Application Firewall {#macos}

`[bootstrap.macos.firewall]` turns the macOS Application Firewall on or off,
sets its options, and allows or blocks incoming connections for individual
applications. mise applies it with
`/usr/libexec/ApplicationFirewall/socketfilterfw`.

```toml
[bootstrap.macos.firewall]
state = "enabled"
stealth_mode = true
allow_signed_downloaded = false

[bootstrap.macos.firewall.apps]
"/opt/homebrew/bin/node" = "allow"
"/Applications/Example.app" = "block"
"/Applications/Old.app" = "absent"
```

The same `mise bootstrap firewall status` and `mise bootstrap firewall apply`
commands manage it, and the full `mise bootstrap` applies it at the same step
as the Linux firewall.

| Key                       | Values                                  | Default       | `socketfilterfw` option                           |
| ------------------------- | --------------------------------------- | ------------- | ------------------------------------------------- |
| `state`                   | `"enabled"`, `"disabled"`               | `"enabled"`   | `--setglobalstate`                                |
| `block_all`               | `true`, `false`                         | Left as it is | `--setblockall`                                   |
| `stealth_mode`            | `true`, `false`                         | Left as it is | `--setstealthmode`                                |
| `allow_signed`            | `true`, `false`                         | Left as it is | `--setallowsigned`                                |
| `allow_signed_downloaded` | `true`, `false`                         | Left as it is | `--setallowsignedapp`                             |
| `allow_lockout`           | `true` skips the SSH check              | `false`       |                                                   |
| `apps`                    | Path → `"allow"`, `"block"`, `"absent"` | `{}`          | `--add`, `--unblockapp`, `--blockapp`, `--remove` |

- `allow_signed` lets built-in signed software, such as macOS's own services,
  receive incoming connections. `allow_signed_downloaded` does the same for
  downloaded software with a valid signature.
  Older macOS versions report only one signed-software setting; there mise
  leaves `allow_signed_downloaded` alone, because it cannot read it back.
- `stealth_mode` stops the Mac from answering pings and connection attempts to
  closed ports.
- Each key of `apps` is an absolute path to an application bundle or an
  executable; `~/` is your home directory. `"allow"` and `"block"` add the
  application to the firewall's list if it is not there yet; `"absent"`
  removes it.

mise reads everything back from `socketfilterfw`, so it keeps no record of what
it applied. Declaring the section turns the firewall on unless you set
`state = "disabled"`, as on Linux. Every other option that the merged config
leaves out, and an application it does not list, stay as they are. `state` is
the exception: it defaults to `"enabled"` when the merged config omits it, so
deleting the only `state = "disabled"` turns the firewall on at the next apply. Deleting a local line can also expose
a value that an inherited config sets. When
several config files declare `[bootstrap.macos.firewall]`, the most local value
of each key wins, and `apps` merge by path.

The order of changes keeps the firewall from blocking anything you allow:
mise adds and unblocks applications and sets the options first, and turns the
firewall on last. Turning it off comes first.

### Remote Login (SSH) {#macos-ssh}

With the firewall on, Remote Login keeps working while built-in signed
software is allowed, which is the macOS default; macOS also lists
`/usr/libexec/sshd-keygen-wrapper` as allowed when Remote Login is turned on.
Three settings can still cut off SSH:

- `block_all = true` blocks every incoming connection except basic internet
  services such as DHCP and Bonjour. That includes Remote Login, whatever
  `apps` allows.
- `allow_signed = false` stops allowing sshd automatically.
- Blocking or removing `/usr/sbin/sshd`, `/usr/libexec/sshd-keygen-wrapper`, or
  `/usr/libexec/sshd-session` in `apps`.

When mise runs over SSH, or cannot tell whether it does, it refuses each of
these unless `state = "disabled"` or `allow_lockout = true`. With
`state = "disabled"`, `block_all = true` is still refused when apply would have
to turn block all on, because setting it turns the firewall back on in older
macOS versions; a Mac that already has block all set passes. Older macOS
versions keep block all as a firewall state that turning the firewall off
clears, so there `block_all = true` and `state = "disabled"` cannot both hold,
and apply reports that. With `state = "disabled"`, apply
turns the firewall off and confirms it is off before it makes any other change,
and turns it off again if a change turned it back on. When the firewall
is off, mise also checks the settings that turning it on keeps from the Mac, so
a config with only `state = "enabled"` is refused on a Mac that already has
block all set. An sshd path counts however it is spelled, such as
`/usr/libexec/./sshd-keygen-wrapper` or a symlink to it. An app the firewall
lists under the file a symlink points to, such as a Homebrew executable in the
Cellar, matches the symlink's path in `apps`. App paths may not
contain `..`. mise knows it runs
over SSH from `SSH_CONNECTION`, or from an `sshd` process among its parents.
`allow_signed = false` is accepted when `apps` also allows
`/usr/libexec/sshd-keygen-wrapper`:

```toml
[bootstrap.macos.firewall]
allow_signed = false

[bootstrap.macos.firewall.apps]
"/usr/libexec/sshd-keygen-wrapper" = "allow"
```

`apply` changes the application rules first and reads them back. If one did not
take, it stops before it changes `allow_signed` or `block_all`, so a refused
sshd allow cannot be followed by turning off the setting that let SSH in.

The read-only commands report the firewall as `unknown` with the reason, and a
dry run warns, as on [Linux](#ssh-lockout-protection). Set
`allow_lockout = true` for `block_all` only on a Mac you can also reach from
its own keyboard or through a management tool that does not go over the
network.

### Privileges on macOS

`status` and `apply --dry-run` read the firewall without `sudo`, because
`socketfilterfw` reports its settings to any user. `apply` runs the changes as
root through `sudo`, then reads the firewall again and fails if a setting did
not change, for example because a configuration profile manages the firewall.
An application marked `"allow"` or `"block"` must exist when `apply` runs, so
install it earlier in the same `mise bootstrap`. An `"absent"` rule does not
need the application, so you can remove the rule of one already uninstalled.

## Other platforms

The Linux firewall runs only on Linux, and the Application Firewall only on
macOS. Elsewhere, `mise bootstrap` and `mise bootstrap plan` skip the section
with the warning `ignoring [bootstrap.linux.firewall] on non-Linux host` or
`ignoring [bootstrap.macos.firewall] on non-macOS host`.
`mise bootstrap firewall apply` fails on a Mac whose config has only
`[bootstrap.linux.firewall]`, and on Windows when the config declares either
section. With no firewall section, it reports that no bootstrap firewall is
configured and succeeds.

mise still parses both sections on every platform. An invalid value, such as
`backend = "iptables"`, is an error on a Mac that loads the config, not only on
the Linux machines that apply it.

To avoid the warning, keep each section in a config that only its platform
loads, such as a [machine module](/bootstrap/modules.html) that only those
machines select, or a `mise.linux.toml` or `mise.macos.toml` file with
[platform environments](/configuration/environments.html#platform-environments)
turned on.

## Troubleshooting

| Problem                                                     | What to do                                                                                                                                    |
| ----------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------- |
| "refusing firewall default incoming deny over SSH"          | Add an incoming TCP rule that covers your address and SSH port, or see [lockout](#ssh-lockout-protection)                                     |
| "firewall backend 'ufw' requires command 'ufw'"             | Install that backend, or use `backend = "auto"`                                                                                               |
| A rule fails with "select backend"                          | The rule uses `limit`, `interface`, or a protocol the backend lacks; change the rule or backend                                               |
| A container port is reachable although the policy denies it | Docker forwards published ports past these rules; publish the port on `127.0.0.1` in the Compose file, or restrict it in Docker               |
| "only supported on Linux" on a Mac                          | `[bootstrap.linux.firewall]` runs only on Linux; use [`[bootstrap.macos.firewall]`](#macos) on a Mac. See [other platforms](#other-platforms) |
| "refusing [bootstrap.macos.firewall] over SSH"              | The settings would block Remote Login; see [Remote Login](#macos-ssh)                                                                         |
| "the Application Firewall did not take these changes"       | A configuration profile may manage the firewall; change it there                                                                              |

## See also

- [Bootstrap](/bootstrap.html#how-it-runs) for where the firewall falls in the
  run order.
- [Docker Compose projects](/bootstrap/compose.html) for services the firewall
  exposes.
