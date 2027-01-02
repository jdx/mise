---
description: "Create, update, and remove local users and groups on Linux, macOS, and Windows with mise bootstrap."
---

# Users and groups

`[bootstrap.groups]` and `[bootstrap.users]` declare local accounts, such as a service user and its groups. mise applies them before it writes
[system files](/bootstrap/files.html), so a file can name an account from the
same config as its owner.

## Example

This creates a system user for a cache service, with its own group and read
access to container logs through a second group:

```toml
[bootstrap.groups.mise-cache]
system = true

[bootstrap.groups.container-readers]
system = true

[bootstrap.users.mise-cache]
system = true
group = "mise-cache"
groups = ["container-readers"]
home = "/var/lib/mise-cache"
shell = "/usr/sbin/nologin"
comment = "mise cache service"
create_home = true
```

Preview the changes, then apply them:

```sh
mise bootstrap accounts apply --dry-run
mise bootstrap accounts apply
```

For the others, see [On macOS](#on-macos) and [On Windows](#on-windows).

## Before you apply

On Linux and macOS, applying changes needs root. Unless you are already root, mise starts a
privileged copy of itself with sudo. On Linux that copy runs the shadow-utils
commands `groupadd`, `groupmod`, `groupdel`, `useradd`, `usermod`, and
`userdel`. sudo can prompt for a password in an interactive terminal; otherwise
mise needs passwordless sudo.
[`system_packages.sudo = false`](/configuration/settings.html#system_packages.sudo)
forbids elevation, so only root can apply. Names reach these commands as
arguments, never through a shell.

Minimal images may lack those commands, and mise then stops with
`required account command 'useradd' was not found`. Install the package that
provides them, such as `shadow` on Alpine. On macOS the copy runs `dscl` and
`dseditgroup` instead; see [On macOS](#on-macos).

## Change existing accounts

mise manages only the fields you set and leaves the rest of an account as it
is. Inspect the dry run before you change an account that already exists: UID,
GID, and group changes affect the account database even for files outside this
config.

- `uid` and `gid` pin numeric IDs. If the requested ID belongs to another
  account, mise reports the resource as `unknown` and does not apply it.
- On Linux, changing an existing user's `uid` or primary `group` runs
  `usermod`, which also re-owns that user's files inside the home directory and
  mail spool. Files elsewhere keep the old IDs, and mise does not rewrite them.
  macOS never renumbers an existing account; see [On macOS](#on-macos).
- On Linux, changing a group's `gid` updates the group database only.
- `system = true` picks the system ID range when mise creates an account. It
  does not reclassify an account that already exists.
- `groups` adds missing supplementary groups and keeps memberships that are not
  listed. With `exclusive_groups = true`, the list is exact, and
  `groups = []` removes every supplementary membership.
- Changing `home` updates only the account entry, unless you also set
  `move_home = true` to move the existing directory.
- mise does not change the UID 0 user or the GID 0 group. One that differs from
  its declaration is reported as `unknown`, and apply fails.

## Lingering {#linger}

systemd runs a user's [units](/bootstrap/systemd.html) and
[services](/bootstrap/services.html#user-services) in that user's own manager,
which starts at login and stops after the last session ends. On Linux,
`linger = true` keeps it running from boot, so an account that nobody logs in
to can run them:

```toml
[bootstrap.groups.deploy]

[bootstrap.users.deploy]
group = "deploy"
linger = true
```

mise runs `loginctl enable-linger` and waits for the user manager to start. If
the user manager has stopped since, the next run starts it again.
Accounts come first in a run, so [pull mode](/bootstrap/pull.html#user-units)
applies the account's units in the same run that turns lingering on.
`mise bootstrap plan` shows the user's current setting next to the declared one.

`linger = false` runs `loginctl disable-linger`. If the user has no session,
systemd then stops the user manager and every unit in it. A full
`mise bootstrap` does this last, after the `bootstrap` task and the final hooks,
so one commit can remove a user's units and turn lingering off. If the run fails
before that, lingering stays on and mise names the users. Without `linger`, mise
leaves the current setting alone.

`userdel` refuses to remove a user whose manager is running. To remove a user
that lingers, first apply `linger = false`, then declare `state = "absent"`.

`linger` needs systemd-logind, and it fails on macOS, where a
[LaunchDaemon](/bootstrap/launchd.html#launchdaemons) runs without a login session.

## Sub-UIDs and sub-GIDs

Rootless containers, such as Podman's, map a range of host IDs into each
container. `/etc/subuid` and `/etc/subgid` list the ranges each user may use.
`useradd` gives a new user 65536 IDs, enough for one container's user
namespace, but too few for Podman's `--userns=auto`, which gives each container
its own range. On Linux, `subuids` and `subgids` declare a user's range:

```toml
[bootstrap.groups.e2e]

[bootstrap.users.e2e]
group = "e2e"
# IDs 1000000 through 3097151: 32 containers of 65536 IDs each
subuids = { start = 1000000, count = 2097152 }
subgids = { start = 1000000, count = 2097152 }
```

`subuids` and `subgids` work only on Linux; on macOS they fail. `mise bootstrap status`
and `mise bootstrap plan` show the user's current ranges next to the declared
ones.

### Migrating Podman after range changes

Podman keeps the ID mapping it started with. After mise changes the range of a
user that already had one, the plan and apply warn you, even when a later
account change fails: run `podman system migrate` as that user, and
`podman system reset` if its existing images or containers no longer start.
mise runs neither.

Stopping a former owner's processes does not migrate the container storage it
created under that range. Before a run that hands a range from one user to
another, run `podman system migrate` (or `podman system reset`) as the former
owner, or hand the range over in two runs: move the former owner first, migrate
it, then declare the range for the new user.

### Range ownership and default allocation

The declared range becomes the user's only range in that file. mise removes the
user's other lines, because the kernel refuses a container ID map that spans
two ranges.

When a run declares any range, `useradd` gives newly created users no default
ranges. Once every declared range is in place, mise assigns each new non-system
user the default range `useradd` would have given for each kind it does not
declare, following `useradd`'s rules:

- Only users with a UID between `UID_MIN` and `UID_MAX` get a default range.
- mise picks the first free range that fits `SUB_UID_MIN`, `SUB_UID_MAX`, and
  `SUB_UID_COUNT` (or the `SUB_GID_` keys) from `/etc/login.defs`.
- A default range never takes a range that was held when the run began or that
  the run declares.

### Overlaps and handing ranges between users

A range that overlaps another user's line in the file is reported as `unknown`,
and apply fails. Two declared users cannot have overlapping ranges of the same
kind.

A range that the same run frees can be handed over in that run. mise runs every
account command first, so new users exist before old ones are removed. Then it
updates ranges in an order that frees each range before giving it away: it
removes the former owner (an existing user declared `state = "absent"`;
`userdel` refuses while that user has processes), or moves the owner to another
range first. The plan says `takes over ... which this run releases first`.

A user that is already gone frees nothing, so delete its leftover line by hand.
Two users that swap ranges stay `unknown`; move one of them to a free range
first.

### Safety checks and file updates

Right before giving a user a range, mise refuses if:

- a running process uses an ID in that range outside the user's existing ranges
  (as its own ID, a supplementary group, or through its user namespace's ID
  map), which catches a container or Podman pause process that a former owner
  started before moving
- the user's UID changed since the plan, as when someone removed and re-created
  the account

mise edits `/etc/subuid` and `/etc/subgid` only through
`usermod --del-subuids`, `--add-subuids`, `--del-subgids`, and `--add-subgids`,
which lock and rewrite them atomically. Two runs of mise never change accounts
at the same time, and right before writing mise checks again that no other user
holds the range.

A line that names the user's UID by number rather than its name counts as the
user's, but `usermod` cannot delete it. When such a line would have to go, or
the user's `uid` is about to change, the user is reported as `unknown` until
you delete the line by hand.

## How configs combine

When several config files declare the same user or group, the most local
declaration is used as a whole; mise does not merge fields across files.

Within a run, mise creates and updates groups before users, and accounts before
the [system files and directories](/bootstrap/files.html) that name them as
owner or group. Removals run in the other order: users before the groups they
depend on. `mise bootstrap plan` shows these dependencies.

## Remove users and groups

Deleting a declaration leaves the account in place. To remove an account,
declare it absent:

```toml
[bootstrap.users.old-service]
state = "absent"
remove_home = true

[bootstrap.groups.old-service]
state = "absent"
```

mise keeps a user's home directory unless you set `remove_home = true`, which
also deletes the mail spool. `remove_home` works only on Linux: on macOS, leave
it out and delete the home directory yourself after the user is removed. mise refuses to remove UID 0, GID 0, or the user
running mise, and the operating system's own checks still apply; for example,
`groupdel` rejects a group that is still another user's primary group.

On most Linux distributions, `userdel` also removes the group named after the
user. If you declare that group present, mise creates it again with the same GID
right after it removes the user.

## Preview and apply

```sh
mise bootstrap accounts status
mise bootstrap accounts status --json
mise bootstrap accounts apply --dry-run
mise bootstrap accounts apply --yes
```

`mise bootstrap` applies accounts first, before every other part. To use a new
account as a file owner with `--only`, include both parts:
`mise bootstrap --only accounts,files`.

## Reference

Account names use at most 32 ASCII letters, digits, `_`, or `-`, start with a
letter or `_`, and may end with `$`. A user's `group` and `groups` may also name
an existing group with dots, such as macOS's `com.apple.access_ssh`, and on
Windows `groups` may name any existing local group. Two present accounts of the
same kind cannot declare the same `uid` or `gid`.

User fields:

| Field              | Default                                 | Effect                                                                                          |
| ------------------ | --------------------------------------- | ----------------------------------------------------------------------------------------------- |
| `group`            | Required, unless `state = "absent"`     | Linux and macOS only: primary group. Declare it in the same config or have it exist on the host |
| `groups`           | Not managed                             | Supplementary groups to add                                                                     |
| `exclusive_groups` | `false`                                 | Remove supplementary groups that `groups` does not list; needs `groups`                         |
| `uid`              | Not managed                             | Numeric user ID                                                                                 |
| `home`             | Not managed                             | Home directory, as an absolute path without `..`                                                |
| `create_home`      | `true`, or `false` with `system = true` | Create the home directory for a new user                                                        |
| `move_home`        | `false`                                 | Move the existing home directory when `home` changes; needs `home`                              |
| `shell`            | Not managed                             | Login shell, as an absolute path without `..`                                                   |
| `comment`          | Not managed                             | Comment (GECOS) field, or `RealName` on macOS, without `:` or line breaks                       |
| `system`           | `false`                                 | Create the user in the system ID range                                                          |
| `state`            | `"present"`                             | `"absent"` removes the user; it then takes only `remove_home`                                   |
| `remove_home`      | `false`                                 | With `state = "absent"`, also delete the home directory and mail spool                          |
| `hidden`           | Not managed                             | macOS only: hide the user from the login window and user lists                                  |
| `subuids`          | Not managed                             | Linux only: the user's only `/etc/subuid` range, as `{ start, count }`                          |
| `subgids`          | Not managed                             | Linux only: the user's only `/etc/subgid` range, as `{ start, count }`                          |
| `linger`           | Not managed                             | Linux only: keep the user's systemd manager running without a login                             |

Group fields:

| Field    | Default     | Effect                                                             |
| -------- | ----------- | ------------------------------------------------------------------ |
| `gid`    | Not managed | Numeric group ID                                                   |
| `system` | `false`     | Create the group in the system ID range                            |
| `state`  | `"present"` | `"absent"` removes the group; it then cannot set `gid` or `system` |

## On macOS

mise manages local accounts on macOS through Directory Services: the
privileged copy runs `dscl .` to create, change, and delete user and group
records and `dseditgroup` to change memberships, so the accounts land in the
local node, as `sysadminctl` or System Settings would put them. This declares a
service account for a LaunchDaemon:

```toml
[bootstrap.groups.mise-ci]
gid = 450

[bootstrap.users.mise-ci]
uid = 450
group = "mise-ci"
home = "/opt/mise-ci/home"
shell = "/usr/bin/false"
comment = "mise CI"
hidden = true

[bootstrap.directories."/opt/mise-ci/work"]
owner = "mise-ci"
group = "mise-ci"
mode = "0750"
```

One `mise bootstrap` creates the group, then the user, then the directory it
owns. The account differs from one that macOS creates for a person:

- It has no password (`Password` is `*`), so nobody can log in as it with a
  password; launchd's `UserName` key needs none, and mise never sets one. That
  does not block SSH public-key login, and a shell such as `/usr/bin/false`
  does not block port forwarding. To deny SSH, limit Remote Login to the
  `com.apple.access_ssh` group and leave the account out of it, or list the
  account in sshd's `DenyUsers`.
- It is not an administrator. mise adds the user only to the groups in
  `groups`, so it joins `admin` only if you list `admin`.
- `hidden = true` sets `IsHidden`, which keeps the account out of the login
  window and the Users & Groups list. `hidden = false` sets `IsHidden` to `0`;
  other macOS settings, such as the login window's `Hide500Users`, can still
  hide the account.
- With `home` set, mise creates that directory for a new user, mode `0700`,
  owned by the user and its group, unless `create_home = false`. A directory
  that already exists is used as it is: mise does not change its owner or mode.
  Without `home`, the home directory is `/var/empty`, as for Apple's own service
  accounts.
- A user or group that macOS finds only through a directory service, such as
  LDAP, and not in the local node shows as `unknown`: mise edits only local
  accounts. So does a user that would be created or changed with such a group
  as its primary group or in `groups`.

### Field differences on macOS

| Field or action                                                                          | Behavior on macOS                                                                                                                                                                      |
| ---------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `uid`, `gid` on create                                                                   | Required, because `dscl` does not pick or deduplicate IDs. Apple accounts use IDs below 500 and add new ones in OS updates; human accounts start at 501. A taken ID reports `unknown`. |
| `uid`, `gid` on update                                                                   | Never changed on an existing account. A declaration whose ID differs from the account's reports `unknown`, and apply fails.                                                            |
| `groups`                                                                                 | Compares and adds direct memberships listed in `GroupMembership`. Implicit macOS memberships, such as `everyone` and `localaccounts`, are neither listed nor compared.                 |
| Removing accounts                                                                        | Removing a user removes it from every group that lists it. Removing a group fails while it is still a user's primary group.                                                            |
| `system`, `exclusive_groups`, `move_home`, `remove_home`, `subuids`, `subgids`, `linger` | Fail on macOS rather than being ignored. Conversely, `hidden` fails on Linux.                                                                                                          |

### Creation rollback and pre-write checks

A new user's home directory is created before its record. If creating an
account fails partway, mise deletes the half-written record, any group
memberships it gained, and the home directory it just created if that is still
empty, so the next run creates it again. Anything it could not undo is named in
the error.

Two runs of mise never write accounts at the same time. Right before creating a
record, mise checks again that it is still missing, that no other record has
taken its UID or GID, that the primary group still has the planned GID, and
that every group in `groups` is in the local directory node (the only node mise
edits). Before updating a user, it checks that the name still has the user's
UID and adds only the memberships the user lacks at that moment.

## On Windows

On Windows, mise manages the local users and groups of the computer. This
declares an account for a CI job that people log in to with an SSH key:

```toml
[bootstrap.groups.ci-readers]

[bootstrap.users.mise-ci]
groups = ["Users", "ci-readers"]
comment = "mise CI"

[bootstrap.directories."C:/ci/work"]
owner = "mise-ci"
acl = { Administrators = "full", mise-ci = "modify", ci-readers = "read" }
```

Changing accounts needs administrator rights, and mise does not ask for them:
run it in a terminal opened with "Run as administrator". Without them, plans
mark the change as `needs administrator`, and apply fails before it changes an
account. `status` and `plan` work without them.

- **Password:** a new user gets a long random password that mise neither shows
  nor keeps, so nobody can log in with it. SSH keys work. mise never changes the
  password of an account; an administrator can set one later.
- **Groups:** the user joins only the groups in `groups`. List `Users` too for an
  account that should have what normal accounts have. Groups can also be given
  as a SID, such as `S-1-5-32-545` for Users, which is the same on a Windows in
  any language.
- **Removal:** `state = "absent"` removes the account and keeps its profile
  directory with its files.

A Windows service cannot run as such a user until an administrator sets a
password. Use the service's own account, `NT SERVICE\<name>`, which needs none.

mise does not change or remove the accounts that come with Windows, such as
Administrator, or remove the one that it runs as. Those show as `unknown`. Names
of users have at most 20 characters, and a user and a group cannot have the same
name.

### Fields on Windows

Only `state`, `groups`, `exclusive_groups`, and `comment`, which is the full name
of the user, work on Windows. The other fields, such as `group`, `uid`, `home`,
and `shell`, have no meaning there.

Every present user for Linux or macOS sets `group`, so one config can declare
accounts for all of them. `mise bootstrap` on Windows leaves out, with a
warning, users and groups that set a field it does not have, and groups that
only such users are in. `mise bootstrap accounts` fails for them instead. A group
without any fields, such as `[bootstrap.groups.docker]`, is also created on
Windows. Keep it in a config that only the other machines load, such as a
[machine module](/bootstrap/modules.html), if you don't want that.

## See also

- [Bootstrap](/bootstrap.html#how-it-runs) for where accounts fall in the run
  order.
- [System files and directories](/bootstrap/files.html) for files owned by these
  accounts.
