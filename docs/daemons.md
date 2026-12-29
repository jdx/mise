---
description: Run databases, message brokers, and development servers for a project with mise and pitchfork.
---

# Daemons <Badge type="warning" text="experimental" />

A daemon is a process that keeps running between commands, such as a database,
a message broker, or a development server. Declare daemons in `mise.toml`: mise
installs their tools and gives them the project's environment, and
[pitchfork](https://pitchfork.jdx.dev/) supervises the processes and their
readiness checks.

Daemons belong to a project: you start them with `mise daemons start`, a task
can start the ones it needs, and each worktree can have its own. To keep a
program running on a machine from login, whatever project you are in, declare a
[user service](/bootstrap/services.html#user-services) in
`[bootstrap.services]` instead.

::: warning Experimental
Daemon support can change in any release. Enable it with `experimental = true`
under `[settings]`.
:::

## Quick start

Declare a daemon in the project's `mise.toml`. This one is a PostgreSQL
database from a [service preset](/daemons/presets.html):

```toml
[settings]
experimental = true

[daemons]
postgres = "18"
```

Start it from the project directory:

```sh
mise daemons start
```

mise installs PostgreSQL and pitchfork if they are missing, starts the
database, and waits until it is ready. `mise daemons` lists the project's
daemons and their status. The preset exports connection variables, including
`DATABASE_URL`, to `mise env`, `mise exec`, and tasks, and keeps the database's
data between runs.

To have a task start the database when it needs it, add `daemons` to the task:

```toml
[tools]
node = "24"

[tasks.dev]
daemons = "postgres"
run = "npm run dev"
```

`mise run dev` starts PostgreSQL if it is not already running, waits until it
is ready, and then runs your application's `dev` script.

PostgreSQL keeps running when the task exits, and later runs reuse it. Run
`mise daemons stop postgres` when you no longer need it, or
[start and stop it with your shell](#automatic-start-and-stop).

## Requirements

- `experimental = true` under `[settings]`, or `MISE_EXPERIMENTAL=1`.
- pitchfork 2.25.0 or later. When `[tools]` requests a version,
  `mise daemons start`, `restart`, and `register`, and `mise run` for a task
  with `daemons`, install that version if it is missing. Otherwise they use
  the pitchfork on your `PATH` or in the bin directory of a tool mise has
  installed, such as one installed with `cargo install pitchfork-cli` (with a
  system or mise-managed rust) or Homebrew, and install the latest release
  only when there is none.
- A project config file. `mise daemons` commands run inside a project.
- [Safe mode](/security.html#safe-mode) off. Safe mode ignores project daemon
  declarations, and `mise daemons` refuses to run in it.

[Start and stop with your shell](#automatic-start-and-stop) needs more than
this; that section lists what.

Some features need a newer pitchfork release:

| Feature                                                                                                              | Minimum pitchfork |
| -------------------------------------------------------------------------------------------------------------------- | ----------------- |
| Daemons, service presets, and tasks with `daemons`                                                                   | 2.25.0            |
| [Stable URLs](/daemons/worktrees.html#stable-urls-per-worktree) (`proxy`, `proxy_tls`)                               | 2.26.0            |
| [`proxy_idle_timeout`](/daemons/worktrees.html#stop-idle-daemons)                                                    | 2.27.0            |
| [Daemons that run a task](#daemons-that-run-a-task)                                                                  | 2.28.0            |
| Clean PostgreSQL shutdown on [Windows](/daemons/presets.html#windows)                                                | 2.29.0            |
| <code v-pre>{{ env.NAME }}</code> and <code v-pre>{{ vars.NAME }}</code> in [`run`](#use-env-and-vars-in-run)        | 2.30.0            |
| [Command wrappers](/dev-tools/shims.html#wrapper-daemons) that wait for a running daemon that is not ready yet       | 2.34.0            |
| <code v-pre>{{ daemons.NAME.url }}</code> for a [project reference](/daemons/sharing.html#environment-and-lifecycle) | 2.36.0            |

## Declare a daemon

Each entry under `[daemons]` declares one daemon. Choose the form by what you
want to run:

| Declaration                                | Runs                                                                                            |
| ------------------------------------------ | ----------------------------------------------------------------------------------------------- |
| `postgres = "18"` under `[daemons]`        | The [service preset](/daemons/presets.html) named like the entry, at that version               |
| `preset = "postgres"` and `version = "18"` | A named instance of a preset, with optional overrides                                           |
| `run = "exec npm run dev"`                 | A shell command                                                                                 |
| `task = "dev:core"`                        | A [mise task](#daemons-that-run-a-task), with optional `args`                                   |
| `image = "postgres:18"`                    | A [container](/daemons/containers.html) run with Docker, Podman or wslc                         |
| `project = "../services"`                  | A daemon declared in [another project](/daemons/sharing.html#use-a-daemon-from-another-project) |
| `provider = "local-postgres"`              | A database on a [shared server](/daemons/sharing.html#shared-server-providers)                  |

For example, declare a development server and a second PostgreSQL instance:

```toml
[daemons.api]
run = "exec npm run dev"
ready_port = 3000

[daemons.analytics]
preset = "postgres"
version = "18"
port = 5433
```

A `run` command runs in the project's tool environment, so declare the tools
it needs in `[tools]`; a preset installs its own tool. Start the long-running
command with `exec` so it receives stop signals directly.

Set a readiness check that passes when the service can accept work, such as
`ready_port` or `ready_cmd`; the example above waits for port 3000. Tasks and
dependent daemons wait for it. A check on a custom daemon has no deadline unless
you give it one, as in `ready_cmd = { run = "curl -fsS localhost:3000", timeout = "2m" }`;
[presets set their own](/daemons/presets.html#declare-a-preset). Set `port` to a number for a fixed port. To
[give each worktree its own](/daemons/worktrees.html#automatic-ports), use
`port = { auto = true, base = 3000 }` on a custom daemon; `port = "auto"` alone
works only on a preset, which supplies the base.

Daemon names can contain ASCII letters, numbers, `.`, `_`, and `-`. They cannot
start or end with `-`, or contain `..` or `--`.

### Override a daemon

A daemon declared in a higher-precedence file, such as `mise.local.toml`,
replaces the whole declaration, so repeat every key you need. A daemon declared
in a parent directory's config also applies in child projects, and it keeps the
parent's project root and namespace.

### Use `[env]` and `[vars]` in `run`

::: v-pre
A `run` command can read `{{ env.NAME }}` from [`[env]`](/environments/) and
`{{ vars.NAME }}` from [`[vars]`](/configuration/vars.html), and use mise
[template](/templates.html) filters such as `quote`. pitchfork's own variables,
such as `{{ port }}` and `{{ url }}`, also work. The values are rendered when
the daemon starts, so `[env]` values are never written to the generated
pitchfork file. Only `run` is rendered this way.
:::

```toml
[env]
AUDIENCE = "world"

[vars]
greeting = "hello"

[daemons.hello]
run = "exec echo {{ vars.greeting | quote }} {{ env.AUDIENCE | quote }}"
```

## Daemon templates {#daemon-templates}

Define a daemon template under `[daemon_templates.<name>]` when several daemons
share keys. Each daemon names its template with `extends` and overrides only
what differs. A template is not a daemon and starts nothing on its own:

```toml
[daemon_templates.registry]
port = { auto = true, base = 5432 }
proxy = false
env = { POSTGRES_PASSWORD = "dev" }
init = "{{ runtime }} image inspect {{ image }} >/dev/null 2>&1 || {{ runtime }} pull {{ image }}"
ready_cmd = "{{ runtime }} exec {{ container }} pg_isready -U postgres"

[daemons.db]
extends = "registry"
image = "registry.example.com/team/db:3"
data_mount = "/var/lib/postgresql"

[daemons.reporting]
extends = "registry"
image = "registry.example.com/team/reporting:7"
port = { auto = true, base = 5532 }
env = { POSTGRES_DB = "reporting" }
```

A template accepts the same keys as a daemon except `extends`, `project`,
`provider`, and `resource`. A key set on the daemon replaces the template's
(including lists such as `init` and `runtime_args`), while `env`, `ports`, and
`options` merge by key. Container `init` commands can use the
[container variables](/daemons/containers.html#variables).

A daemon can extend a template from its own project, a parent directory, or
global config; when several files define one name, the highest-precedence file
wins. See [Reuse a declaration across projects](/daemons/sharing.html#reuse-a-declaration-across-projects)
for global templates, path resolution, and port spacing across repositories.

## Daemon keys

| Key                    | Forms                           | Meaning                                                                                                                                                                                                                                          |
| ---------------------- | ------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `extends`              | custom, task, container, preset | The [daemon template](#daemon-templates) to inherit keys from.                                                                                                                                                                                   |
| `run`                  | custom, preset                  | Shell command for the long-running process. On a preset, it replaces the preset's command.                                                                                                                                                       |
| `task`, `args`         | task                            | A mise task to run as the process, and the arguments passed to it. See [Run a task as a daemon](#daemons-that-run-a-task).                                                                                                                       |
| `image`                | container                       | A container image to run with Docker, Podman or wslc. See [Container daemons](/daemons/containers.html), which also covers `command`, `container_port`, `ports`, `volumes`, `data_mount`, `runtime`, and `runtime_args`.                         |
| `preset`, `version`    | preset                          | A [service preset](/daemons/presets.html) and the version request for its tool.                                                                                                                                                                  |
| `tool`                 | preset                          | Installs the server from a different tool than the preset's default.                                                                                                                                                                             |
| `options`              | preset                          | [Preset options](/daemons/presets.html#preset-options), such as `options.database`.                                                                                                                                                              |
| `port`                 | custom, task, container, preset | A fixed port, `"auto"`, or `{ auto = true, base = 3000 }`. `"auto"` alone works only on a preset; every other form needs a `base`. See [Ports](/daemons/worktrees.html#ports).                                                                   |
| `ports`                | custom, task, preset, container | Overrides for a preset's [named ports](/daemons/worktrees.html#named-ports), a container's [published ports](/daemons/containers.html#several-ports), or a custom daemon's [named ports](/daemons/worktrees.html#named-ports-on-custom-daemons). |
| `init`                 | custom, task, container, preset | [Setup commands](#setup-before-the-process-starts) that run before the process starts.                                                                                                                                                           |
| `mise`                 | custom, task, container         | `false` runs the process and its setup without the project's tool environment.                                                                                                                                                                   |
| `data_dir`             | preset, container               | Where the preset keeps its data. See [Keep data in the checkout](/daemons/data.html#keep-data-in-the-checkout). On a container it is the host side of `data_mount`.                                                                              |
| `proxy`                | custom, task, container, preset | The daemon's hostname label, or `false` for no hostname. See [Per-daemon proxy settings](/daemons/worktrees.html#per-daemon-proxy-settings).                                                                                                     |
| `proxy_tls`            | custom, task, container, preset | `"terminate"` or `"passthrough"`: whether the proxy or the daemon handles TLS.                                                                                                                                                                   |
| `proxy_idle_timeout`   | custom, task, container, preset | How long a proxy-started daemon may sit idle before it stops. See [Stop idle daemons](/daemons/worktrees.html#stop-idle-daemons).                                                                                                                |
| `project`, `name`      | reference                       | Another project's directory, and the daemon's name there. See [Use a daemon from another project](/daemons/sharing.html#use-a-daemon-from-another-project).                                                                                      |
| `provider`, `resource` | provider                        | A shared server, and the database or account to use on it. See [Shared server providers](/daemons/sharing.html#shared-server-providers).                                                                                                         |

A daemon's `depends` can name a daemon that a parent config declares, such as
one in a monorepo's root:

```toml
# in a subproject, where the root declares [daemons.postgres]
[daemons.api]
run = "npm start"
depends = ["postgres"]
```

Any other key, such as `ready_port`, `ready_cmd`, `depends`, `auto`,
[`hooks`](#hooks), or `boot_start`, is passed to pitchfork. mise adjusts two of them: it rewrites a
`depends` entry that names a [`project` reference](/daemons/sharing.html#use-a-daemon-from-another-project)
or a daemon inherited from a parent config to that daemon's full ID, and it runs `ready_cmd` and `health_cmd`
through `mise x`, so they see the project's tools and `[env]`, unless the
daemon sets `mise = false`. Either can also be an argument array, which
pitchfork 2.30.0 and later runs without a shell. See
pitchfork's
[configuration reference](https://pitchfork.jdx.dev/reference/configuration).
A `project` reference accepts only `project` and `name`, and a `provider`
reference accepts only `provider` and `resource`.

## Start daemons before a task {#tasks-that-require-daemons}

For a complete test setup, [start PostgreSQL and Redis for an npm test](/mise-cookbook/services.html#databases).

Add `daemons` to a task to start its services before any task body runs:

```toml
[daemons]
postgres = "18"
redis = "8"

[tasks.test]
daemons = ["postgres", "redis"]
run = "npm test"
```

`mise run test` starts the requested daemons and waits for pitchfork to report
them ready. Daemons that are already running are reused, and they keep running
after the task exits unless you ask to [stop them](#stop-after-the-run). This replaces prerequisite tasks that launch a background
process and poll it.

A task with `daemons` and no `run` only starts them:

```toml
[tasks."db:start"]
daemons = ["postgres", "redis"]
```

Use a string for one daemon, a list for several, or `true` for every daemon
the task's project declares. A task can also name a daemon
[from another project](/daemons/sharing.html#use-a-daemon-from-another-project) by
its local name or full ID; `true` does not include those. Daemon startup counts
as a dependency, so `--skip-deps` skips it.

### Stop a daemon after the run {#stop-after-the-run}

A server that only exists for one test run should not outlive it. Write the
entry as a table with `stop = "after"`:

```toml
[daemons]
postgres = "18"

[daemons.api]
run = "cargo run --bin api-server"
port = 50051

[tasks."test:api"]
daemons = [{ name = "api", stop = "after" }, "postgres"]
run = "cargo test --test api"
```

`mise run test:api` starts both, and stops `api` when the run ends, whether it
succeeds, fails, reaches `--timeout` or is interrupted with Ctrl-C. `postgres`
keeps running.

- If you started `api` yourself, mise reuses it and leaves it running.
- When overlapping runs request `stop = "after"`, the last run to finish
  stops the daemon. A run counts as soon as it acquires the daemon, even
  while waiting for a task [lock](/tasks/resource-locks.html#lock).
  This also applies across worktrees sharing a `main_checkout` daemon.
- The daemon stops after the whole run, including `depends_post` tasks, not
  after the single task that asked for it.
- It keeps running if any task in the same or an overlapping run requires it without
  `stop = "after"`, or if a daemon that stays up depends on it.
- Its `depends` daemons keep running. List one with `stop = "after"` to stop it
  as well.
- Killing mise (`SIGTERM` or `SIGKILL`) releases its claim without stopping
  the daemon. Another participating run can still stop it when it finishes.

The table form requires mise 2026.12.16 or later. For shared cleanup,
all overlapping runs need a version that supports it.

Only the tasks resolved before the run starts, the tasks you name and their
`depends`, start their daemons. A task called from `run = [{ task = "..." }]`
does not. See the [`daemons` task option](/tasks/dependency-order.html#daemons)
for name resolution in monorepos, `--dry-run`, and safe mode, and run
`mise tasks info <task>` to see a task's daemons.

To start daemons when you call a command directly, without `mise run`, set
[`daemons` on a command wrapper](/dev-tools/shims.html#wrapper-daemons).

## Run a task as a daemon {#daemons-that-run-a-task}

Use `task` when the long-running command is already a mise task:

```toml
[tasks."dev:core"]
run = "cargo run --bin core --"

[daemons.core]
task = "dev:core"
args = ["--verbose"]
ready_port = 8080
```

Start it with `mise daemons start core`. `args` passes arguments to the task;
here Cargo forwards `--verbose` to the `core` program. Configure the readiness
check on `[daemons.core]`, not on the task.

`task` cannot be combined with `run` or `preset`, and `args` requires `task`.
The task must exist when the daemon is registered. In a monorepo, name it as
you would for `mise run` in the daemon's project: `dev:core` or `:dev:core`
for that project's own task, or `//other/project:dev:core` for another's.

The daemon runs the task with `mise run`, so the task gets its tool environment
and its `depends` run first, as on the command line. mise starts the task
without a shell, so `args` reach it exactly as written on every platform. If
the daemon also has [`init`](#setup-before-the-process-starts), the setup
commands and the task share one shell.

The task's own `daemons` requirement is skipped, because starting it would
start this daemon again. Start the services the task needs with the daemon's
`depends`, or start them separately.

A daemon's task runs without mise [secrets](/tasks/task-configuration.html#secrets).
If that task, or a task it depends on, lists `secrets` or uses
<code v-pre>{{ secrets.* }}</code>, the run fails with an error when the daemon
starts. Run such a task directly with `mise run` instead.

## Run setup commands first {#setup-before-the-process-starts}

Use `init` for setup that must finish before the process starts. It takes one
command or a list, and works with `run`, `task`, and presets:

```toml
[daemons.api]
init = ["npm ci", "npm run migrate"]
run = "exec npm start"
ready_port = 3000
```

Each command must succeed before the next runs. The setup commands and the
long-running command share a shell, so an exported variable or a `cd` carries
through to the commands after it. A task daemon still applies the task's own
environment and working directory. Setup runs in the project's tool
environment; `mise = false` turns that off for both setup and the process.

`init` runs on every start and restart, including automatic restarts, so make
each command safe to repeat: `npm ci`, or a migration tool that skips applied
migrations.

Readiness checks start after setup, so tasks and daemons that wait for this
daemon also wait for `init`. On a preset, the preset's own data initialization
runs before your `init` commands, even when you override `run`.

## Run a command when a daemon is ready {#hooks}

pitchfork's [lifecycle hooks](https://pitchfork.jdx.dev/guides/lifecycle-hooks)
work in a mise daemon: mise passes the `hooks` table through. Use `on_ready` to
do something that needs the daemon's port, such as writing it into an editor's
data source file in each [Git worktree](/daemons/worktrees.html):

```toml
[daemons.postgres]
preset = "postgres"
version = "18"
port = "auto"
hooks = { on_ready = "mise run ide:datasource" }

[tasks."ide:datasource"]
shell = "sh -c"
run = ''': "${PGPORT:?}" && test -r .idea/dataSources.xml && perl -pi -e 's#(jdbc:postgresql://localhost:)\d+#$1$ENV{PGPORT}#g' .idea/dataSources.xml'''
```

The example needs a Unix shell and Perl. It rewrites the port of every
`localhost` PostgreSQL URL in the file that already includes one. A URL without a
port, such as `jdbc:postgresql://localhost/mydb`, stays as it is, as do other data
sources. The task fails without touching the file if `PGPORT` is empty, and fails if the file is missing
or unreadable. Do not
use it on a symlinked file: `perl -pi` replaces the link with a regular file.

The task sees the variables the daemon exports, here `PGPORT`. The hook command
itself also gets `PITCHFORK_PORT`, the daemon's first port.

`on_ready` runs each time the daemon starts and passes its readiness check, so
make the command safe to repeat. It does not run when the daemon is already
running. It runs in the background: `mise daemons start` and tasks that
[require the daemon](#tasks-that-require-daemons) do not wait for it, and a
failing hook does not fail the start. Its output is discarded.

## Manage daemons {#manage-running-daemons}

Daemon names in these commands can be short (`api`) or full IDs (`shop/api`).
Other flags pass through to pitchfork. With [shell completions](/cli/completion.html)
installed, pressing Tab after `start`, `stop`, `restart`, `status` or `logs`
offers the project's daemon and [group](#groups) names.

| Command                                                     | What it does                                                                                                                                                                                                                                            |
| ----------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [`mise daemons start [NAME…]`](/cli/daemons/start.html)     | Installs missing tools, registers the project with pitchfork, starts the daemons and their `depends`, and waits until they are ready. With no names, starts the [`default` group](#groups) if the project declares one, otherwise every project daemon. |
| [`mise daemons stop [NAME…]`](/cli/daemons/stop.html)       | Stops daemons. With no names, stops every daemon the project has registered.                                                                                                                                                                            |
| [`mise daemons restart [NAME…]`](/cli/daemons/restart.html) | Restarts daemons, choosing them as `start` does.                                                                                                                                                                                                        |
| [`mise daemons ls [--json]`](/cli/daemons/ls.html)          | Lists daemons and their status without registering anything or starting a supervisor. `mise daemons` alone does the same.                                                                                                                               |
| [`mise daemons status [NAME…]`](/cli/daemons/status.html)   | Shows pitchfork's status for each daemon.                                                                                                                                                                                                               |
| [`mise daemons logs [NAME…]`](/cli/daemons/logs.html)       | Shows daemon output.                                                                                                                                                                                                                                    |
| [`mise daemons urls [--json]`](/cli/daemons/urls.html)      | [Lists hostnames and ports](/daemons/worktrees.html#list-urls).                                                                                                                                                                                         |
| [`mise daemons register`](/cli/daemons/register.html)       | Registers every daemon without starting any, for [on-demand startup](/daemons/worktrees.html#register-for-on-demand-startup).                                                                                                                           |
| [`mise daemons prune`](/cli/daemons/prune.html)             | [Removes state left by deleted projects](/daemons/data.html#clean-up-deleted-projects).                                                                                                                                                                 |
| [`mise daemons tui`](/cli/daemons/tui.html)                 | Opens pitchfork's dashboard.                                                                                                                                                                                                                            |
| [`mise daemons providers`](/cli/daemons/providers.html)     | Manages [shared servers](/daemons/sharing.html#shared-server-providers).                                                                                                                                                                                |

`logs` and `tui` need a running supervisor and fail otherwise; start a daemon
first. A change to a daemon's declaration takes effect on its next start or
restart. Only one [`MISE_ENV`](/configuration/environments.html) profile can run
a project's daemons at a time; stop the project's daemons and leave its shell
sessions before switching profiles.

## Start and stop with your shell {#automatic-start-and-stop}

To start a daemon when you `cd` into the project, and stop it when the last
shell leaves, set pitchfork's `auto` key:

```toml
[daemons.postgres]
preset = "postgres"
version = "18"
auto = ["start", "stop"]
```

This needs:

- [Shell activation](/shell-setup.html) in Bash, Zsh, or Fish.
- pitchfork already installed, for example with `mise use -g pitchfork`. The
  shell hook never installs tools.
- `experimental = true` in your global config, for example with
  `mise settings experimental=true`. mise stops updating daemon sessions
  in any directory where `experimental` is off. With the setting only in the
  project's `mise.toml`, leaving the project does not end the shell's session,
  so `auto = ["stop"]` does not fire until the shell enters a directory where
  the setting is on, or exits.

The `postgres = "18"` shorthand cannot set `auto`; use a table. The hook starts
daemons in the background, so your prompt does not wait for them. A daemon
keeps running while any shell is still in the project. Leaving for another
directory releases this shell's session, even when the new directory has no
daemons. Only the project's own daemons start this way; start a daemon
[from another project](/daemons/sharing.html#use-a-daemon-from-another-project)
with `mise daemons start`.

If a start fails, the hook prints the error and tries again on the next
directory or config change. To retry now, run the hook with your shell's PID:

```sh
eval "$(mise hook-env --force --shell-pid $$ -s zsh)"   # use -s bash in Bash
mise hook-env --force --shell-pid $fish_pid -s fish | source   # Fish
```

A forced hook, like `mise daemons start`, also reattaches a generated config
that was detached with pitchfork. Nothing starts in safe mode or when hooks are
disabled. If mise prints
`[daemons] auto lifecycle requires updated shell activation`, restart your
shell.

pitchfork daemons with their own `auto` setting share these shell sessions. See
pitchfork's [shell hook guide](https://pitchfork.jdx.dev/guides/shell-hook).

## Group daemons {#groups}

Name a set of daemons in `[daemon_groups]` and use the group name anywhere a
daemon name works. A group named `default` is what `mise daemons start` and
`restart` start when you give no names.

```toml
[daemon_groups]
default = ["postgres", "api"]
full = ["default", "worker", "search"]
```

```sh
mise daemons start           # postgres and api
mise daemons start full      # all four
mise daemons start --all     # every daemon in this project
mise daemons stop            # every daemon this project has registered
mise daemons stop --group full
```

Members are daemons or groups declared in the same project, and a member group
expands in place. mise checks members when it loads the config, so a group
never selects a daemon outside the project, including a same-named daemon in a
parent or child project. A group needs at least one member and cannot share a
name with a daemon in the same project. A table form, matching pitchfork's
syntax, also works:

```toml
[daemon_groups.full]
daemons = ["default", "worker", "search"]
```

`--group NAME` selects only a `[daemon_groups]` group, never a daemon of that
name, and rejects a group defined only in pitchfork's own config, because such
a group can include daemons outside the project. Use pitchfork directly for
those. `--all` on `start`, `stop`, or `restart` covers every daemon in this
project, including those a `default` group leaves out. Unlike pitchfork's own
`--all`, it never reaches other projects' daemons, and it cannot be combined
with names or `--group`.

Removing a group from the config does not stop the daemons it started.
`mise daemons ls` still lists them, and `mise daemons stop` with no names stops
them.

### Groups in nested projects

In nested projects, each project resolves a name itself: its group of that
name if it has one, otherwise its daemon. Each project also applies its own
`default` group, so a `default` group in one project does not limit what
another starts.

When a child project [redefines](#override-a-daemon) a daemon that a parent's
group lists, the group starts the child's definition, so you still get one
process. For example, with a parent declaring `default = ["postgres", "api"]`
and a child redefining `postgres`, starting from the child runs the child's
`postgres` and the parent's `api`.

### Groups in pitchfork

mise writes groups into the generated pitchfork config with full daemon IDs, so
`pitchfork start --group full` works too. pitchfork group names are global to
its configuration, so choose names that differ across projects if you run
pitchfork directly.

## Windows

pitchfork runs `run` and `init` commands with `cmd /C` on Windows. Write them
for cmd: leave out `exec`, which cmd does not have, and expect the `quote`
filter to quote for cmd rather than a POSIX shell. A
[task daemon](#daemons-that-run-a-task) without `init` needs no shell, so its
`args` work unchanged; with `init`, write the setup steps as cmd commands.

[Service presets](/daemons/presets.html#windows) have their own Windows
limits, [container daemons](/daemons/containers.html#windows) run through
`mise daemons __container`, and
[shared server providers](/daemons/sharing.html#shared-server-providers) do not
run on Windows. Start and stop with your shell needs Bash, Zsh, or Fish.

## Next steps

- [Set up a development stack](/daemons/development-stack.html): several
  services, one URL per worktree, and a supervisor that starts at login.
- [Service presets](/daemons/presets.html): PostgreSQL, Redis, CockroachDB,
  NATS, and SpiceDB, and their options.
- [Container daemons](/daemons/containers.html): run container images with
  Docker, Podman, or wslc alongside project daemons.
- [Ports, URLs, and worktrees](/daemons/worktrees.html): run the same daemons
  in several Git worktrees at once.
- [Share daemons across projects](/daemons/sharing.html): start another
  repository's daemon, or share one database server.
- [Data and cleanup](/daemons/data.html): find, reset, and prune daemon data.
