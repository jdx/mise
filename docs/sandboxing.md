---
description: "Restrict the files, network access, and environment variables available to commands that mise exec and mise run start."
socialDescription: "Restrict files, network, and environment for commands run by mise exec and mise run."
---

# Sandboxing

[`mise exec`](/cli/exec.html) and [`mise run`](/cli/run.html) can limit what
the command they start may read, write, reach on the network and see in its
environment. Add a `--deny-*` or `--allow-*` flag, or set the matching property
on a task.

The sandbox covers only that command. mise loads config, installs tools and runs
hooks outside it. To load config you have not reviewed, use
[safe mode](/security.html#safe-mode) instead.

## Platform support

| Restriction                                                                       | Linux                                      | macOS                                   | Windows          |
| --------------------------------------------------------------------------------- | ------------------------------------------ | --------------------------------------- | ---------------- |
| Reads and writes (`--deny-read`, `--deny-write`, `--allow-read`, `--allow-write`) | Landlock, Linux 5.13 (writes: 6.2)         | Seatbelt (`sandbox-exec`)               | Not enforced     |
| All network access (`--deny-net`)                                                 | seccomp, on x86_64 and arm64               | Seatbelt                                | Not enforced     |
| Outbound TCP by port (`--allow-connect-port`)                                     | Landlock 6.7+, seccomp on x86_64 and arm64 | Error                                   | Error            |
| Access to particular hosts (`--allow-net`)                                        | Not supported; mise exits with an error    | Not supported; mise exits with an error | Not enforced     |
| Connections to Unix sockets (`--deny-unix`, `--allow-unix`)                       | Landlock, Linux 7.1; older kernels fail    | Not supported; mise exits with an error | Not enforced     |
| Environment variables (`--deny-env`, `--allow-env`)                               | Filtered by mise                           | Filtered by mise                        | Filtered by mise |

On Windows, mise filters the environment and warns that file, network and
process restrictions are not supported, then runs the command without them. In a container, the host kernel provides Landlock and seccomp; if
Landlock is unavailable, the command fails instead of running unrestricted. See
[platform details](#platform-details).

## Quick start

<a id="run-untrusted-script-with-no-filesystem-writes"></a>

```sh
# Block network access
mise exec --deny-net -- npm run build

# Run a script that must not write files outside /tmp
mise exec --deny-write -- bash script.sh

# Write only to ./dist (on Linux it must already exist)
mkdir -p dist
mise exec --allow-write=./dist -- npm run build

# Deny everything, then allow reading the project and writing ./dist
mise exec --deny-all --allow-read=. --allow-write=./dist -- node build.js

# Pass only MYAPP_* variables, plus the essential ones
mise exec --allow-env='MYAPP_*' -- node app.js
```

`--deny-all` still allows the [implicit access](#implicit-access) that programs
need to start, such as system libraries and `/tmp`. Add any caches your command
uses, such as `~/.npm`, to the allowed paths. On Linux, an allowed path must
exist before the command starts ([why](#linux)).

## Flags and task properties {#cli-flags}

Most flags work with `mise exec` and `mise run` and have an equivalent task
property. Repeat an `--allow-*` flag to allow more values.

| Flag                          | Task property      | Effect                                                                                           |
| ----------------------------- | ------------------ | ------------------------------------------------------------------------------------------------ |
| `--deny-all`                  | `deny_all`         | Turn on the read, write, network and environment restrictions                                    |
| `--deny-read`                 | `deny_read`        | Block reads, except the [implicit paths](#implicit-access)                                       |
| `--deny-write`                | `deny_write`       | Block writes, except to `/tmp` and `/dev`                                                        |
| `--deny-net`                  | `deny_net`         | Block network sockets and io_uring; Unix sockets still work (see `--deny-unix`)                  |
| `--deny-env`                  | `deny_env`         | Pass only the [essential variables](#environment-variables)                                      |
| `--allow-read=<path>`         | `allow_read`       | Allow reads under a path, and block other reads                                                  |
| `--allow-write=<path>`        | `allow_write`      | Allow reads and writes under a path, and block other writes                                      |
| `--deny-unix`                 | `deny_unix`        | Block connections to Unix sockets, except those allowed (Linux 7.1 or later)                     |
| `--allow-unix=<path>`         | `allow_unix`       | Allow connections to a socket, or to every socket under a directory, and block other sockets     |
| `--allow-env=<var>`           | `allow_env`        | Pass a variable or a `*` pattern, and block other variables                                      |
| `--allow-net=<host>`          | `allow_net`        | Does not work on any platform; see [access to particular hosts](#access-to-particular-hosts)     |
| `--allow-connect-port=<port>` |                    | Allow [outbound TCP by port](#access-to-particular-tcp-ports-on-linux) with `mise exec` on Linux |
|                               | `pass_through_env` | Experimental. Pass a variable without adding it to the task cache key; does not filter by itself |

## Sandbox every command {#default-restrictions}

The `sandbox.*` settings apply deny rules to every `mise exec` and `mise run`:

```toml
[settings]
sandbox.deny_net = true
```

The settings are [`sandbox.deny_all`](/configuration/settings.html#sandbox.deny_all),
`sandbox.deny_read`, `sandbox.deny_write`, `sandbox.deny_net` and
`sandbox.deny_env`, with environment variables such as `MISE_SANDBOX_DENY_NET`.
Put them in a project's `mise.toml` to apply them to everyone who runs its tasks,
or in your global config. Tasks and flags can still allow particular paths and
environment variables, but not particular hosts.

## Task sandboxing

Declare restrictions next to the command:

```mise-toml
[tasks.build]
run = "npm run build"
deny_net = true
allow_write = ["./dist"]

[tasks.lint]
run = "npm run lint"
deny_write = true

[tasks.test]
run = "npm test"
deny_net = true
allow_write = ["./coverage", "./node_modules/.cache"]
allow_env = ["NODE_*", "npm_*"]
```

On Linux, create `dist`, `coverage` and `node_modules/.cache` before the first
run. Allowing `NODE_*` and `npm_*` also passes any credentials or runtime options
with those names; list exact names for a narrower policy.

Settings, task properties and flags combine. Any of them can turn a restriction
on, and the task's allow lists and the flags' allow lists are merged, so a flag
adds an exception rather than replacing the task's. Flags on `mise run` apply to
every task that command runs, including dependencies.

Relative paths in a task resolve from the task's working directory, and relative
paths in flags from the directory where you run mise. Paths can start with `~`,
and task paths can use templates such as <code v-pre>{{config_root}}</code>. An
empty path, or a template that renders to nothing, allows no path but still
blocks the other reads or writes. See the
[task configuration reference](/tasks/task-configuration.html) for each property.

A task with an artifact cache can have mise work out the allowed paths from its
`sources` and `outputs` instead: see
[Refuse undeclared inputs on Linux](/tasks/caching.html#cache-sandbox).

The project usually holds the code you are sandboxing, and a checkout can ship
`dist` as a symlink to `/`. So when an allowed path goes through a symlink in
the current directory, the project root or the task's directory, and that link
leads out of the directory it is in, mise exits with an error instead of
allowing what the link points to:
`sandbox: ./dist leads out of <directory> through the symlink ...`. To allow
the target anyway, name it directly. Symlinks elsewhere, including directly in
your home directory, such as a `~/.npm` that points to another disk, are
followed as before.

## Implicit access

When filesystem restrictions are on, these paths stay available so that programs
can start.

### Always readable

- Linux: `/usr`, `/lib`, `/lib64`, `/bin`, `/sbin`, `/etc`, `/dev`, `/proc`,
  `/sys`, `/tmp`, `/nix`, `/snap`, `/home/linuxbrew`, and the file
  `/etc/resolv.conf` points to
- macOS: `/System`, `/Library`, `/usr`, `/bin`, `/sbin`, `/dev`, `/etc`,
  `/var/run`, `/tmp`, `/private/tmp`, `/private/etc`, `/private/var/run`,
  `/opt/homebrew`, `/nix`
- mise's data directory (`MISE_DATA_DIR`), so installed tools can run. On Linux
  this also covers `MISE_INSTALLS_DIR` when it is outside the data directory.

`--allow-read` adds to these paths; it does not replace them. Paths you allow for
writing are also readable.

### Always writable

- `/tmp`, and `/private/tmp` on macOS
- `/dev`, for `/dev/null`, `/dev/tty` and similar files

A command can still write to the terminal, but on Linux it cannot push input
into it: the `TIOCSTI` and `TIOCLINUX` ioctls, which would let it type a
command into your shell after it exits, fail with `Operation not permitted`
under any file, network or process restriction.

### Environment variables

When environment filtering is on, the command gets only `PATH`, `HOME`, `USER`,
`SHELL`, `TERM`, `COLORTERM` and `LANG`, plus the variables you allow. Variables
set in `[env]` are dropped too unless you allow them. `PATH` still
includes the tools mise adds. A task also keeps the variables in its
`pass_through_env` and in its cache `env`. On Windows a few more variables
stay; see [Windows](#windows).

The filter decides what the command is given; it does not hide variables that
other processes hold. On Linux, `mise run` keeps the command from reading the
full environment back from mise's own `/proc/<pid>/environ`: while an
environment-filtered task runs, mise marks itself non-dumpable, which also
stops the command from attaching to mise with ptrace. `mise exec` replaces
itself with the command, so no mise process is left holding the variables.
Neither covers the shell or other process that started mise: a variable
exported there stays readable to a command running as the same user. None of
this holds for a command running as root. Against a command you do not trust,
also restrict writes with `--deny-write` or `--deny-all`: on Linux a command
under a read or write restriction runs in a Landlock domain, which cannot read
the environment of processes outside it. On macOS a command under environment
filtering or a read or write restriction cannot read the environment of processes
outside its sandbox; see [macOS](#macos).

## When the sandbox blocks something

A blocked operation fails inside the command, and the command decides what to
print. It sees an ordinary error such as `Permission denied` or
`Operation not permitted`; a blocked DNS lookup often appears as
`Could not resolve host`. mise does not report these.

mise itself reports problems that affect the sandbox before the command runs: a
missing allowed path on Linux is a warning, while `--allow-net`, an allowed
path that a project symlink leads out of the project, and an unavailable
Landlock are errors.

## Access to particular hosts

`--allow-net` and the `allow_net` task property cannot limit network access to
particular hosts:

- On Linux and macOS, mise exits with an error before it runs the command:
  `per-host network filtering (--allow-net=<host>) is not supported on Linux`
  (or `on macOS`). Landlock and seccomp cannot name a host, and Seatbelt
  accepts only `*` or `localhost` as a network host.
- On Windows, mise warns and runs the command without network restrictions.

Use a firewall outside mise when a command may reach only certain hosts.
On Linux, mise can also [allow outbound TCP by port](#access-to-particular-tcp-ports-on-linux).

## Access to particular TCP ports on Linux

Use `mise exec --allow-connect-port=<port> -- <command>` to allow outbound
TCP connections only to the given destination port. Repeat the flag to allow
multiple ports. This requires Landlock ABI 4 (Linux 6.7 or later) and seccomp
support on x86_64 or arm64. The command fails to start if mise cannot enforce
the restrictions. This flag conflicts with `--deny-net`, `--deny-all`, and
`--allow-net`, including deny settings from configuration.

An allowed port is reachable on **any IPv4 or IPv6 address**, including
remote hosts. Use an external firewall or network isolation to restrict the
destination address to a local proxy. The sandbox denies explicit TCP binds,
creation of UDP and other IP sockets, and io_uring. Unix sockets are controlled
separately by `--deny-unix` and `--allow-unix`. Launch the command without
inherited network sockets if it should only use connections it opens under
this policy.

## Platform details

### Linux

Filesystem rules use [Landlock](https://landlock.io/), available since Linux
5.13. Restricting writes needs Linux 6.2 or later, because an older kernel
cannot stop a command from truncating files; on such a kernel `--deny-write`,
`--allow-write` and `--deny-all` fail instead of running with a weaker
sandbox. If Landlock is unavailable or cannot apply the rules, the command
fails.

`--deny-net` uses a
[seccomp-bpf](https://www.kernel.org/doc/html/latest/userspace-api/seccomp_filter.html)
filter that allows Unix and netlink sockets and blocks every other socket
family. It also blocks io_uring, which can create sockets the filter does not
see, so a program that needs io_uring does not run under `--deny-net`. It
supports x86_64 and arm64; on other architectures, `--deny-net` is an error.

Under `--deny-net` the command also runs in a Landlock domain, the same one
as its file restrictions if it has any. The domain refuses TCP bind and
connect, including on a socket the command was handed, and keeps the command
from attaching to or reading the memory of processes outside the sandbox, so
it cannot make one of them open a socket for it. A Landlock domain also
refuses `mount`. Landlock handles network access from Linux 6.7: on an older
kernel the domain refuses no TCP, and a command under `--deny-net` with no
file restriction gets no domain.

Every Linux sandbox with a file, network or process restriction installs a
seccomp filter, which also refuses terminal input injection (see
[Always writable](#always-writable)). The filter stops a process that makes a
system call for another architecture, so a 32-bit x86 program does not run
under any of these restrictions. On architectures other than x86_64 and arm64,
file restrictions run without the filter.

Every allowed path must exist when the command starts. Landlock attaches a rule
to an open file, so mise drops the rule for a missing path and warns:
`sandbox: <path> does not exist, so its rule was dropped`. To let a task create
`node_modules`, allow its existing parent directory instead:

```mise-toml
[tasks.install]
run = "npm install"
allow_write = [".", "~/.npm"] # node_modules does not exist yet
```

Allowing a directory allows everything in it.

#### Unix sockets

`--deny-net` leaves Unix sockets alone, and a read or write restriction does not
stop a command from connecting to a socket it cannot write to, such as an SSH
agent, a password manager or a container runtime. `--deny-unix` closes that gap
with Landlock, which needs Linux 7.1 or later; on an older kernel mise exits with
an error instead of running the command without the restriction.

Under `--deny-unix` a command cannot connect to a socket that has a path, such as
`/run/user/1000/ssh-agent.sock`, unless `--allow-unix` names the socket or a
directory above it. It also cannot connect to an abstract socket made outside the
sandbox, but the processes the command starts can still reach each other's
abstract sockets. Abstract sockets cannot be allowed one at a time.

The allowed socket must exist when the command starts, like any other allowed
path. A socket the command creates itself is not reachable unless its directory
is allowed, so allow that directory too. Programs that talk to a local daemon
through a socket, such as `nscd`, `systemd-resolved` or `syslog` in `/dev/log`, stop working
unless it is allowed. `--deny-all` does not turn on `--deny-unix`.

```mise-toml
[tasks."agent:omp"]
run = "omp"
allow_write = ["."]
deny_unix = true
allow_unix = ["/run/user/1000/allowed-service.sock"]
```

### macOS

mise writes the rules into a Seatbelt profile and runs the command through
`sandbox-exec`. Seatbelt rules are path patterns, so an allowed path does not
need to exist yet.

`$TMPDIR` usually points under `/var/folders`, which is not in the writable list.
If a program writes temporary files there, allow it with
`--allow-write="$TMPDIR"`.

When reads are restricted, sandboxed programs can still list the names directly
under `/` and look up the directories that lead to each allowed path, which many
runtimes need to find their own location. They cannot list those directories or
read anything else in them.

When environment variables, reads or writes are restricted, a command cannot read the
environment of processes outside its sandbox. Their IDs and names stay visible, and
some programs that come with macOS still show their arguments, so do not pass secrets
as arguments. The command can still look up its own processes.

A restricted command can start another restricted command only if the same rules apply
to both, because macOS refuses a second sandbox that differs from the first. Give both
the same read, write, network and process restrictions. If these restrict neither reads
nor writes, also restrict environment variables in both or in neither. Which variables
they allow may differ. For example, a task with `deny_env = true` cannot run a task with
only `deny_net = true`, and if just one of two tasks with only `deny_net = true` also
sets `deny_env` or `allow_env`, the inner one does not start.

### Windows

Windows has no filesystem, network or process sandbox. When one of those is
requested, mise warns and runs the command without it, so a successful run with
those flags is not evidence that the policy held.

Environment filtering works as on the other platforms. Besides the usual
variables, `--deny-env` keeps the ones Windows programs need to start:
`SystemRoot`, `SystemDrive`, `windir`, `ComSpec`, `PATHEXT`, `TEMP`, `TMP`,
`USERPROFILE` and `USERNAME`. Names match without regard to case.
