---
description: Reuse a daemon declaration across projects, start a daemon defined in another repository, or share one PostgreSQL, CockroachDB, or NATS server across checkouts.
socialDescription: "Use another repository's daemon, or share one database server."
---

# Share daemons across projects <Badge type="warning" text="experimental" />

A project reference runs a daemon that another repository declares, as one
process for every project that uses it. A shared server provider runs one
database or NATS server from your global config and gives each checkout its
own database or account on it.

::: warning Experimental
Daemons are experimental. Enable them with `experimental = true` under
`[settings]`; see [Requirements](/daemons.html#requirements).
:::

|             | Project reference               | Shared server provider                                          |
| ----------- | ------------------------------- | --------------------------------------------------------------- |
| Declared in | The other project's `mise.toml` | Your global config, `~/.config/mise/config.toml`                |
| Shared      | The whole process and its data  | The server; each checkout gets its own database or NATS account |
| Works with  | Any daemon                      | The `postgres`, `cockroachdb`, and `nats` presets               |
| Platforms   | All                             | Not Windows                                                     |

To share one daemon across the Git worktrees of one repository, use
[`main_checkout = true`](/daemons/worktrees.html#share-one-daemon-across-worktrees)
instead.

## Reuse a declaration across projects

When several projects run the same daemon, declare it once as a template and
have each project extend it. For example, in `~/.config/mise/config.toml`:

```toml
[daemon_templates.redis]
image = "redis:7"
command = ["redis-server", "--appendonly", "yes"]
port = { auto = true, base = 6379 }
container_port = 6379
data_mount = "/data"
proxy = false
url = "redis://127.0.0.1:{{ port }}"
ready_cmd = "{{ runtime }} exec {{ container }} redis-cli ping"
```

A project takes it with `extends`, and can set any key again:

```toml
[daemons.redis]
extends = "redis"
port = { auto = true, base = 26379 }
```

The daemon belongs to the project that declares it, as if the whole block were
written there. Each project, and each checkout, gets its own process, ports and
data directory, and relative paths resolve against that project. `auto` offsets
the port of a [linked worktree](./worktrees.md), not of separate
repositories. Give projects that run at the same time port ranges that do not
overlap, counting the slots their worktrees use: each slot adds `stride` (1 by
default) to `port.base`. Two linked worktrees can also land on the same slot and
ask for the same port; give one of them another port in its `mise.local.toml`.

A key on the daemon replaces the template's, except `env`, `options` and
`ports`, which are merged by name with the daemon's entries winning. A template
can hold any keys of a daemon, including `preset`, but cannot extend another
template.

A daemon can use templates from your global config and from configs in its own
directory or above it. When two have the same name, the nearest one is used,
except that one in your global `config.override.toml` beats the project's.
Anyone else who runs the project needs the template too, so commit it to the
repository if it is not yours alone.

## Use a daemon from another project

Use `project` to run a daemon that another checkout defines, without copying
its declaration. For example, `../mirror-pipeline/mise.toml` declares a worker:

```toml
[daemons.worker]
run = "exec npm run worker"
port = 4100
```

Reference it from your application's `mise.toml`:

```toml
[daemons.pipeline]
project = "../mirror-pipeline"
name = "worker"

[daemons.api]
run = "exec npm run dev"
depends = ["pipeline"]
```

After reviewing the other project's config, trust it and start the API. mise
registers and starts the worker first, because `api` depends on it:

```sh
mise trust ../mirror-pipeline
mise daemons start api
```

Use the local name, `pipeline`, in commands, in `depends`, and in a task's
`daemons`. mise resolves it to the worker's full ID, so you do not need to
configure a namespace. Starting follows `depends` across projects, but `stop`
and `logs` act only on the daemons this project names, in the projects that own
them. A reference cannot be a [`[daemon_groups]`](/daemons.html#groups) member,
because a group covers only the daemons this project declares.

### Paths and configuration

`project` takes an absolute path or a path relative to the declaring project's
root. A reference in `.config/mise/config.toml` also resolves against the
project root, not the config file's directory, and an inherited reference
resolves against its parent project's root.

`name` selects the daemon in the referenced project and defaults to the local
name. The referenced project can inherit daemon declarations and settings from
its parent config files. Reference the project that defines the daemon; a
reference cannot point to another reference. A reference table accepts only
`project` and `name`, so set environment variables and other daemon options in
the project that defines the daemon.

All of the referenced project's config must be trusted, including inherited
files: a `.tool-versions` or an idiomatic version file such as `.node-version`
in a parent directory counts as much as a `mise.toml`. Files that are already
part of your own project's config do not need trusting again, but a project
nested inside yours is not covered by your project's trust. mise reports the
path and the `mise trust` command to run after you review it. `mise run` and `mise daemons start` never trust another project's
config for you.

### Environment and lifecycle

The worker runs in its own project, with that project's tools, environment,
namespace, and data directories. Referencing a preset does not add its exports,
such as `DATABASE_URL`, to your application's environment; configure the
application's connection yourself.

A reference does export the daemon's port and URL, named after the reference
rather than the daemon it points at. The `pipeline` reference above exports
`PIPELINE_PORT` and, when the daemon has a [stable URL](/daemons/worktrees.html#stable-urls-per-worktree),
`PIPELINE_URL`. They follow the rules for a local daemon's
`<NAME>_PORT` and `<NAME>_URL`: two names
that fold onto one variable export neither, and a variable one of your own
daemons already exports keeps its value. Pointing the reference at another
checkout, for example in `mise.local.toml`, moves the variables with it:

```toml
[env]
PIPELINE_API_URL = "{{ env.PIPELINE_URL }}"
```

When the reference is in a daemon's `depends`, templates can use the same name:
<code v-pre>{{ daemons.pipeline.url }}</code> in `run`, `ready_cmd` or the daemon's `env`. This
needs pitchfork 2.36.0 or later; with an older pitchfork, templates reach the
dependency by its qualified key, which includes a namespace mise generates per
checkout.

`mise daemons start` and `restart` install missing tools in each project, then
start the selected daemons and their dependencies. The referenced project's
other daemons stay registered and can keep running on their own.
[Start and stop with your shell](/daemons.html#automatic-start-and-stop) covers
only the current project's own daemons, so start a referenced daemon with
`mise daemons start`.

### Missing or untrusted projects

If the referenced checkout is missing or untrusted, mise drops the reference
and the rest of your config keeps working, so `mise run` and `mise exec` work
for teammates who have not checked out every repository. Naming the missing
daemon, or starting a daemon that `depends` on it, fails with the expected path
or the `mise trust` command to run. Other daemon commands warn and continue, so
you can still list and stop your own daemons. mise never trusts a checkout for
you.

## Shared server providers

A provider is one PostgreSQL, CockroachDB, or NATS server that all your
checkouts share, with a separate database or NATS account for each checkout.
Use one when running a server per worktree costs too much memory or disk.
Define providers in your global config, `~/.config/mise/config.toml`:

```toml
[daemon_providers.local-postgres]
preset = "postgres"
version = "18"
```

A provider accepts `preset`, `version`, `port`, `ports`, `options`, `data_dir`,
`tool` (to install the server from a different tool than the preset's
default), and `ready_timeout`. Provider names use lowercase letters, digits, and
hyphens.
mise rejects a `[daemon_providers]` entry from any other config file when the
entry is used, by `mise daemons providers` or by a daemon that selects it.

A start waits up to 5 minutes for the server's readiness check, including
first-start initialization, then stops the server and fails. A server that
needs longer, for example to recover a large database, can set
`ready_timeout`:

```toml
[daemon_providers.local-postgres]
preset = "postgres"
version = "18"
ready_timeout = "15m"
```

A provider's `port` defaults to `"auto"`. For a provider, that always offsets
the preset's default port by a slot derived from the provider's state
directory, so the server does not collide with a project's own preset on the
default port. Set an integer `port` for a fixed one. `mise daemons providers ls --json`
shows the resolved port.

Providers are not supported on Windows; use an ordinary project preset there.

Manage providers by name:

```sh
mise daemons providers ls --json
mise daemons providers start local-postgres
mise daemons providers stop local-postgres
mise daemons providers restart local-postgres
```

Providers do not join project daemon groups or shell sessions, and they do not
stop when idle. To change a provider's settings, edit the global config and run
`mise daemons providers restart`; mise refuses to change a running provider's
configuration through another start.

By default, provider data lives in
`$MISE_STATE_DIR/daemon-providers/<name>/data`. Set `data_dir` to choose
another location; a relative path resolves inside the provider's state
directory. Removing a project leaves the provider's data in place, and
renaming a provider does not move its data. See
[Clean up after deleted checkouts](#clean-up-after-deleted-checkouts) for the
databases of deleted projects.

A provider's server and readiness checks run with the provider's own tools and
a minimal environment, without the invoking project's environment, tools, or
profile. Servers listen on loopback and use the presets' local-development
authentication.

### Use a provider from a project

Keep an ordinary preset declaration when a checkout should own its server and
data. To share the server while keeping a separate database, select the
provider:

```toml
[daemons.db]
provider = "local-postgres"
```

A provider lives in your own global config, so select it from
`mise.local.toml` or a profile file such as `mise.dev.toml`, not the shared
`mise.toml`. That declaration [replaces](/daemons.html#override-a-daemon) the
project's own `db`, and teammates without the provider keep their own server.
mise never picks a provider for you, and naming a missing provider is an error.
A provider reference accepts only `provider` and `resource`; the server's
version, options, and storage belong in the global config.

mise derives a database name from the checkout's canonical path and the
daemon's name, so each worktree or unrelated project gets its own database on
the same server. Symlinked paths to the same checkout keep the same database.
Moving the checkout changes the name. The old database stays on the provider
until [`mise daemons prune`](#clean-up-after-deleted-checkouts) drops it, if
this version of mise prepared the checkout's daemons before the move.

To share the database too, use the same `resource` name in each consumer:

```toml
[daemons.db]
provider = "local-postgres"
resource = "shared_app"
```

Resource names start with a lowercase letter and contain at most 63 lowercase
letters, digits, or underscores. Names starting with `mise_` are reserved for
the databases mise names after each checkout, which prune drops with their
checkout, so an explicit `resource` cannot select one. To share such a
database, rename it with the server's own client and use the new name. This keeps trusted local projects apart during
development. It is not a security boundary: SQL clients use the preset's local
superuser authentication.

PostgreSQL and CockroachDB resources export the preset's usual connection
variables, pointing at the selected database. Explicit `[env]` values still
win. The provider's tool version does not become a tool requirement of the
consumer.

Starting `db`, running a task with `daemons = ["db"]`, or starting a daemon
with `depends = ["db"]` waits for the server and for the database to be
created. `mise daemons register` prepares this chain without starting the
server or creating databases, so a later request to an application's hostname
can start it.

Each consumer has a small readiness process managed by pitchfork. Stopping a
consumer stops that process and leaves the shared server and its data in place.
Starting another consumer creates its database even when the provider's data
already exists. Concurrent creation is serialized, and existing databases are
kept. mise does not run application migrations.

After you change a consumer's `resource`, restart its daemon.
`mise daemons ls --json` shows each daemon's `provider`, `resource`, and
`ownership`; `mise daemons providers ls --json` shows the server's port and
storage location.

### Clean up after deleted checkouts

When you delete a checkout, for example with `git worktree remove`,
[`mise daemons prune`](/daemons/data.html#clean-up-deleted-projects) drops the
PostgreSQL or CockroachDB database that mise named after it, along with the
checkout's daemon state. The preview lists each database next to the
checkout it belonged to:

```sh
mise daemons prune --dry-run
```

Prune drops only databases that mise named after a deleted checkout. It keeps:

- databases with an explicit `resource`, which other checkouts may share
- the databases of checkouts that still exist
- NATS accounts
- databases that an older mise created for a checkout deleted before this
  version recorded them

The provider has to be running for prune to drop a database. If it is stopped,
or mise cannot ask its supervisor, prune keeps the deleted checkout's state,
says which provider to start, and drops the database on a later run. PostgreSQL
refuses to drop a database that a client is still connected to, so prune keeps
the state then too: close the connection and prune again. CockroachDB drops the
database even while a client is connected to it.

If the provider's state directory, `$MISE_STATE_DIR/daemon-providers/<name>`,
no longer exists, prune removes the checkout's state without contacting a
server. With the default `data_dir`, the provider's data went with that
directory. A provider with a `data_dir` outside it keeps its data there, and
prune no longer tracks the databases in it, so drop those with the server's own
client. If you removed only the provider from your global config, its state and
data remain. Put its `[daemon_providers]` entry back and start it to let prune
finish, or delete its state directory once you no longer need any of its
databases.

### Share NATS without sharing messages

A NATS provider gives each resource its own account. Accounts have separate
subject and JetStream namespaces, so two checkouts can use the same stream and
subject names without receiving each other's messages:

```toml
# ~/.config/mise/config.toml
[daemon_providers.local-nats]
preset = "nats"
version = "2"
```

```toml
# mise.local.toml in the project
[daemons.messages]
provider = "local-nats"
```

As with SQL providers, leave out `resource` for an account per checkout, or set
the same `resource` in several consumers to share an account and its messages.
`NATS_URL` includes the account's username and password.

mise generates persistent credentials the first time it resolves a NATS
resource's connection settings, including when you inspect the environment.
Credentials and the managed server config are stored in private files under the
provider's state directory. Inspecting the environment does not start NATS or
create a live account. Daemon listings omit passwords; treat an exported
`NATS_URL` as a credential.

Starting a consumer adds its account through a validated configuration reload.
Existing accounts and their connections stay available. Restarting the provider
keeps credentials and JetStream data, and stopping a consumer does not remove
its account. `options.jetstream = false` turns off JetStream and keeps the
separate subject namespaces.

NATS providers require mise-managed, loopback-only configuration: they reject
custom configuration files and TLS or certificate authentication. Use an
ordinary NATS daemon for those setups. mise does not rewrite an existing NATS
configuration or certificate mapping.

## Next steps

- [Ports, URLs, and worktrees](/daemons/worktrees.html): namespaces, and the
  port and URL variables a reference exports.
- [Data and cleanup](/daemons/data.html): where project and provider data
  live, and what pruning removes.
- [Set up a development stack](/daemons/development-stack.html): a shared
  service in a worked example.
