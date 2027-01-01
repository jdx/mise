---
description: Run the same daemons in several Git worktrees at once, with separate daemon IDs, ports, and stable HTTPS hostnames.
socialDescription: Separate daemon IDs, ports, and HTTPS hostnames for each Git worktree.
---

# Ports, URLs, and worktrees <Badge type="warning" text="experimental" />

Run the same daemons in several Git worktrees of one project at once. Each
checkout gets its own daemon IDs, ports, and data, and pitchfork's proxy gives
each HTTP daemon a hostname that stays the same when its port changes.

::: warning Experimental
Daemons are experimental. Enable them with `experimental = true` under
`[settings]`; see [Requirements](/daemons.html#requirements).
:::

| Topic                                                                   | Covers                                                                            |
| ----------------------------------------------------------------------- | --------------------------------------------------------------------------------- |
| [Namespaces](#namespaces)                                               | Predictable daemon IDs, parent inheritance, and per-worktree suffixes             |
| [Share one daemon across worktrees](#share-one-daemon-across-worktrees) | Run one heavy service in the main checkout with `main_checkout = true`            |
| [Ports](#ports)                                                         | Fixed, named, and automatic per-worktree ports, exported variables, and conflicts |
| [Stable URLs per worktree](#stable-urls-per-worktree)                   | Pitchfork HTTPS proxy hostnames, labels, on-demand startup, and idle timeouts     |

With `namespace = "shop"` and `port = { auto = true, base = 3000 }`, an `api`
daemon looks like this in the primary checkout and in a linked worktree:

|                | Primary checkout `~/src/shop` | Linked worktree `~/src/shop-pr-42`      |
| -------------- | ----------------------------- | --------------------------------------- |
| Daemon ID      | `shop/api`                    | `shop-<hash>/api`                       |
| Port           | `3000`                        | One of `3001` to `3511`, from its path  |
| URL            | `https://api.shop.localhost`  | `https://api.shop-pr-42.shop.localhost` |
| State and data | Its own directory             | Its own directory                       |

[Run a web app and API together](/tasks/web-api.html#ports) to see how two
servers in one project use separate port ranges.

## Namespaces

A daemon's full ID is `<namespace>/<name>`. Unless the project sets a namespace
or has its own pitchfork configuration file, mise derives the namespace from
the project directory name and a hash of its path to separate checkouts (see
the order below). Set `namespace` to give daemons predictable IDs that other
projects can use in `depends`:

```toml
[daemons_settings]
namespace = "services"

[daemons.db]
preset = "postgres"
version = "18"
```

In the primary checkout, the database's ID is `services/db`. A daemon in
another project can use `depends = ["services/db"]` once that database is
registered with pitchfork. Use a
[`project` reference](/daemons/sharing.html#use-a-daemon-from-another-project) when
mise should also load and register the other project's config.

Namespaces follow the same rules as daemon names: ASCII letters, numbers, `.`,
`_`, and `-`, not empty or `.`, with no leading or trailing `-`, and no `..` or
`--`.

mise chooses the namespace in this order:

1. `namespace` in `[daemons_settings]`, with a
   [suffix](#namespaces-in-git-worktrees) in a linked worktree unless
   `namespace_per_worktree = false`.
2. `namespace` in the project's own pitchfork configuration, checked in
   `pitchfork.local.toml`, `pitchfork.toml`, `.config/pitchfork.local.toml`,
   then `.config/pitchfork.toml`.
3. The project directory's name, when one of those files exists without a
   `namespace`.
4. Otherwise, `<directory>-<hash>`.

Stop the project's daemons before you change its namespace. The next start
adopts the new namespace and removes the old IDs from mise's state.

### Namespace inheritance

`[daemons_settings]` merges key by key across config files, so setting only
`namespace_per_worktree` in `mise.local.toml` keeps `namespace` from
`mise.toml`. Global and system config cannot set `[daemons_settings]`; mise
ignores it there with a warning.

When child projects inherit a namespace from a parent config:

- Give each project's daemons distinct names (or set a per-project `namespace`).
  mise rejects duplicate IDs among loaded projects, but cannot detect collisions
  with unrelated projects outside that hierarchy and its references.
- mise registers the parent directory with pitchfork (unless the parent config
  lives above the git repository, in which case each project registers its own
  directory), so all inheriting projects share one proxy project name (such as
  `http://api.shop.localhost`) while each daemon still runs from its own project
  directory.
- Entering one project starts only its own `auto = ["start"]` daemons, not the
  other projects' daemons in that namespace. mise starts them, so activate mise
  in your shell rather than relying on pitchfork's shell hook alone.
- pitchfork 2.39.0 and older cannot move an already-registered namespace to
  another directory. An existing registration keeps working where it is while
  mise warns that a newer pitchfork is needed before other projects in the
  namespace can start; after upgrading pitchfork, stop any running daemons in
  that project and start again to move the registration.

### Namespaces in Git worktrees

A linked Git worktree adds a suffix to a `[daemons_settings]` namespace; a
namespace read from a pitchfork file is used unchanged in every worktree. With
`namespace = "services"`, the primary checkout uses `services` and a linked
worktree uses `services-<hash>`, where `<hash>` is a hexadecimal hash (up to 16
characters) of the project root's path in that worktree. Each checkout has
separate daemon IDs and state.

A literal dependency on `services/db` always means that exact ID; it does not
follow the current worktree's suffix. Use a local daemon name or a `project`
reference when the dependency should resolve within a particular checkout.

To share one namespace across worktrees, turn the suffix off:

```toml
[daemons_settings]
namespace = "services"
namespace_per_worktree = false
```

Do this only when you mean to share daemon IDs. Starting the same daemons from
several worktrees at once then makes them collide.
To run one daemon for all of them, use
[`main_checkout`](#share-one-daemon-across-worktrees) instead.

## Share one daemon across worktrees

Some daemons are too expensive to run once per worktree, such as a database
with a large restored dataset. Set `main_checkout = true` to run one for the
whole repository, in its main checkout:

```toml
[daemons.postgres]
preset = "postgres"
version = "18"
port = "auto"
main_checkout = true

[daemons.api]
run = "exec npm run dev -- --port $API_PORT"
port = { auto = true, base = 3000 }
depends = ["postgres"]
```

In the main checkout, `postgres` runs as declared. In a linked worktree, it is
the main checkout's daemon: one ID, process, port and data directory. `api`
still runs once per worktree.

- `mise daemons start`, `stop`, `restart`, `status` and `logs` act on the main
  checkout's daemon, so `mise daemons stop` in one worktree stops it for all of
  them. `depends`, a task's `daemons` and [`[daemon_groups]`](/daemons.html#groups)
  use its name as usual.
- The worktree gets the same variables the main checkout does, such as `PGPORT`
  and `DATABASE_URL`, and the preset's tool.
- The declaration that runs is the main checkout's, including anything its
  `mise.local.toml` overrides. It must declare a daemon of the same name, and
  its config must be [trusted](/cli/trust.html).
- `mise daemons prune` after `git worktree remove` leaves the daemon running.
- A worktree of a bare repository has no main checkout, so mise warns and runs
  the daemon for that worktree.

To keep each worktree's data apart on the shared server, name it after the
checkout in your own setup, such as a database or key prefix. The
[`worktree_name` template filter](/templates.html#worktree-name) makes the name:

```toml
[env]
PGDATABASE = "app_{{ config_root | worktree_name }}"
DATABASE_URL = "postgresql://postgres@127.0.0.1:{{ env.PGPORT }}/{{ env.PGDATABASE }}"

[tasks."db:create"]
daemons = ["postgres"]
run = 'psql -d postgres -c "CREATE DATABASE $PGDATABASE"'
```

The main checkout uses the database `app_main`, and a worktree in the directory
`fix-login` uses `app_fix_login`. Run `mise run db:create` once in each checkout.
mise does not create these databases, or drop them when you remove a worktree.

The [`postgres`, `cockroachdb` and `nats` providers](/daemons/sharing.html#shared-server-providers)
create a database or account for each worktree themselves, and `mise daemons prune`
drops the databases of deleted ones. The names are hashes.

With [`auto`](/daemons.html#automatic-start-and-stop), a shell in a linked
worktree starts the daemon too. If every daemon the main checkout auto-starts is
shared this way, the worktree's shell counts as a shell of the main checkout,
for stopping as well. Otherwise it only starts the shared ones, so that the main
checkout's other daemons stay stopped, and `auto = ["stop"]` does not count that
shell: the daemon can stop when the last shell leaves the main checkout. A shell
that came from the main checkout is the exception. It keeps counting until it
leaves for somewhere that shares none of these daemons, so that moving into a
worktree does not stop what the worktree needs.

### Worktrees inside the main checkout

A worktree inside its main checkout, such as `.claude/worktrees/fix`, also reads
the main checkout's `mise.toml`, because it is a [parent directory's
config](/configuration.html). Tools, env vars and tasks are inherited from it,
but daemons are not: the main checkout's daemons hold its data, and a branch
that does not declare one would run its tests or migrations against it.

The worktree gets the daemons its own config declares, plus the main checkout's
`main_checkout = true` daemons. Daemons from configs above the main checkout and
[`project`](/daemons/sharing.html) references are inherited as usual. When
several configs declare the same daemon, the nearest declaration decides: a
`mise.local.toml` override in the main checkout needs `main_checkout = true` too.
A [group](/daemons.html#groups) from the main checkout keeps only the members the
worktree can reach, and a `default` group with none left starts nothing.

An inherited task runs in the main checkout's directory, so it uses the main
checkout's daemons and gets their variables. A task that runs in the worktree,
for example with `dir = "{{cwd}}"`, can only require the worktree's daemons.

## Ports

### Fixed ports

Set `port` to an integer for a port that is the same in every checkout. mise
does not search for a free port or pick another one, so every port you
configure must be free when the daemon starts. A custom daemon also accepts
pitchfork's structured `port` table, which mise passes on unchanged; a preset
accepts only an integer or an [automatic port](#automatic-ports).

### Named ports

Presets with more than one listener have named ports, listed in the
[preset table](/daemons/presets.html). Override one with `ports.<name>`,
alongside the primary port if you like:

```toml
[daemons.crdb]
preset = "cockroachdb"
version = "26"
port = 26258
ports.http_port = 8081
```

A daemon's primary port and named ports must all differ. With `port = "auto"`,
the named ports move with the primary port, so each checkout keeps a complete
set. A named port you set to an integer is used exactly as written.

To give a named port its own range, allocate it per worktree with its own
`base`, the same way as the primary port:

```toml
[daemons.cockroach]
preset = "cockroachdb"
version = "26"
port = { auto = true, base = 26258 }
ports.http_port = { auto = true, base = 27000 }
```

The primary checkout uses `27000`, and each linked worktree adds the same slot
it adds to the primary port, so every checkout gets its own HTTP port whatever
the primary port's `base` is. Leave out `base` to start from the preset's
default for that port (`8080` here). That also works when the primary port is a
fixed integer; the slot then comes from the project root. `stride` spaces the
slots apart, as for [automatic ports](#automatic-ports), and defaults to `1`.
A named port without `auto` is still an integer or the preset's default, so
existing configuration is unaffected.

When mise loads the config it rejects an allocated named port that resolves to
a port another daemon in the same project uses, or that runs past 65535 in a
worktree. That check covers one project in one checkout. Ranges that overlap can still
collide across checkouts: slots run up to 511 times the `stride`, so one
daemon's `27000` in a worktree can equal another daemon's `27000 + n` in a
different checkout. Give each daemon, and each named port, a `base` at least 512
ports (more with a larger `stride`) away from the others.

mise warns when a worktree's slot moves one of a custom daemon's ports onto the
number the primary checkout uses for another of its ports, for example `app`
at `5173` and `db` at `5432` in a worktree on slot 259, because both cannot run
at once. When you start a daemon, mise also checks its named ports against the
daemons other checkouts are running, as it does for `port`; the error names the
daemon, the port and the checkout holding it.

mise exports each named port as `<NAME>_<PORT_NAME>`, with the daemon's name
folded as for [port variables](#port-variables): a `crdb` daemon from the
`cockroachdb` preset exports `CRDB_HTTP_PORT`, and a `spicedb` daemon named
`authz` exports `AUTHZ_HTTP_PORT` and `AUTHZ_METRICS_PORT`. The value is the
port the daemon uses, so read it instead of adding an offset yourself:

```toml
[daemons.crdb]
preset = "cockroachdb"
version = "26"
port = "auto"

[env]
COCKROACH_CONSOLE = "http://127.0.0.1:{{ env.CRDB_HTTP_PORT }}"
```

### Named ports on custom daemons

A `run` or `task` daemon can declare several ports of its own, for example a
Docker Compose stack that publishes more than one. Each gets a name, and an
allocated one needs a `base` because there is no preset default to start from:

```toml
[daemons.stack]
run = "docker compose up"
ports.app = { auto = true, base = 8080 }
ports.db = { auto = true, base = 5432 }
```

The primary checkout uses `8080` and `5432`, and each linked worktree adds the
same slot to both. mise exports them as `STACK_APP_PORT` and `STACK_DB_PORT`
before the daemon starts, so `mise env` and `mise exec` see them, and you can map
them to the names the stack reads:

```toml
[env]
APP_PORT = "{{ env.STACK_APP_PORT }}"
DB_PORT = "{{ env.STACK_DB_PORT }}"
```

Named ports take part in the same collision checks as on a preset.

### Automatic ports

For a project you can run in two checkouts, [give each worktree a port](/mise-cookbook/services.html#ports).

Use `port = "auto"` to run the same daemon in the primary checkout and in
linked worktrees without assigning ports by hand:

```toml
[daemons.postgres]
preset = "postgres"
version = "18"
port = "auto"
```

The primary checkout uses the preset's default port, `5432`. In a linked
worktree, mise adds an offset derived from the project root's path. Connection
variables such as `PGPORT` and `DATABASE_URL` follow the resolved port, so the
application's config works unchanged in each checkout.

mise resolves automatic ports when it loads the config, so `mise env` and
`mise exec` show them before a daemon starts. It does not search for a free
port or move the port when it is taken; see [Port conflicts](#port-conflicts).

A custom daemon has no default port, so use the table form and give it a
`base`:

```toml
[daemons.api]
run = "exec npm run dev -- --port $API_PORT"
port = { auto = true, base = 3000 }
```

mise exports the resolved port as `API_PORT`; see
[Port variables](#port-variables). This example assumes the application's `dev`
script accepts `--port`. The primary checkout uses `3000`, and linked worktrees
use ports from `3001` through `3511`. A fixed `ready_port` does not follow an
automatic port, so leave it out or use a readiness check that reads the
resolved port.

| Option   | Meaning                                   | Default                                                |
| -------- | ----------------------------------------- | ------------------------------------------------------ |
| `auto`   | Turns on automatic ports. Must be `true`. | Required in the table form                             |
| `base`   | Port for the primary checkout             | The preset's default port; required for custom daemons |
| `stride` | Distance between worktree slots           | `1`                                                    |

There are 511 worktree slots. With the default stride, PostgreSQL uses `5433`
to `5943` in linked worktrees and Redis uses `6380` to `6890`. For a service
that binds a range of consecutive ports, set `stride` to the size of the range,
for example `port = { auto = true, base = 3000, stride = 10 }`. That keeps
different slots ten ports apart; it does not stop two projects from landing on
the same slot. Loading the config fails if a resolved port would exceed
`65535`.

For a server that mise does not run as a daemon, the
[`worktree_slot` template filter](/templates.html#worktree-slot) gives the
directory's slot: <span v-pre>`{{ config_root | worktree_slot }}`</span> in
`[env]`. For a daemon, use its exported port variable.

### Port variables

A custom daemon with an integer or automatic `port` exports `<NAME>_PORT`.
mise uppercases the daemon name and replaces punctuation with underscores:
`[daemons.api]` exports `API_PORT`, and `[daemons.web-ui]` exports
`WEB_UI_PORT`. A preset exports its own connection variables with the resolved
port instead, such as `PGPORT` and `REDIS_URL`. The variables are available
through `mise env`, `mise exec`, and the daemon's own environment. Explicit
`[env]` values take precedence over them.

If a daemon name starts with a digit, or two names fold to the same variable
(`web-ui` and `web_ui`), mise warns and exports no `<NAME>_PORT` or
`<NAME>_URL` for them. The daemons still run, and pitchfork still sets `$PORT`
in the process. A preset's own variables win over a derived one, so a custom
daemon whose `<NAME>_PORT` matches a preset's named-port variable gives way to
the preset.

### Project layout and port stability

mise finds the enclosing checkout even when `mise.toml` is nested in a
directory such as `packages/api`. Each project root inside a linked worktree
gets its own slot. Submodules follow their enclosing checkout: they get an
offset inside a linked worktree and keep the base port inside a primary
checkout.

Independent clones, including `git clone --separate-git-dir`, and projects
outside Git keep the base port. Worktrees of a bare repository all get offsets,
because there is no primary checkout. To give one checkout a fixed port,
[redeclare the daemon](/daemons.html#override-a-daemon) with an integer `port`
in a gitignored `mise.local.toml`.

Once a daemon is registered, it keeps its automatic port across mise upgrades.
Changing `base` or `stride` assigns a new port; restart the daemon afterward.
`mise daemons ls --json` shows each daemon's `port`, and `port_auto` is `true`
for an automatic one.

### Port conflicts

Two daemons in one project cannot share a port. mise reports it when it loads
the config, instead of letting the second fail to bind. Two instances of one
preset usually cause this, because they share a base port. Give the second its
own `port`, or its own `base` when both use `port = "auto"`:

```toml
[daemons]
postgres = "18"

[daemons.analytics]
preset = "postgres"
version = "18"
port = { auto = true, base = 5500 }
```

Automatic ports come from paths, so different projects can get the same port.
When another mise project has a running daemon on that port, the start fails
with an error that names the daemon and its project root. Change one project's
`base`, or stop the other daemon, and start again.

Stopped daemons do not hold their ports. The check covers only the daemons
being started, so `mise daemons start redis` is not blocked by a conflict on
this project's PostgreSQL port. It applies to fixed ports as well as automatic
ones.

The check does not reserve ports or see every listener. An unmanaged process,
an unreachable supervisor, or two projects starting at the same moment can
still cause an ordinary bind failure. mise keeps the selected port rather than
trying another, so open shells keep the same connection settings.

If the port is already taken, pitchfork fails to start the daemon. For an
automatic port, mise adds a warning that names the daemon and the port and says
whether the port is the base or a worktree offset. To use another port in this
checkout, redeclare the daemon in a gitignored `mise.local.toml` with a fixed
`port` or a different `base`, repeating its other keys:

```toml
# mise.local.toml
[daemons.api]
run = "exec npm run dev -- --port $API_PORT"
port = 3100
```

### Resources worktrees cannot split

Some things exist once on the machine: a database the tests do not namespace, a
port a test suite hard-codes, a simulator or a device. Give the tasks that use
one a [`lock`](/tasks/resource-locks.html#lock), so runs from different
worktrees take turns instead of colliding.

## Stable URLs per worktree

Separate ports mean each service has to be told where its neighbors are.
pitchfork's reverse proxy removes that step for HTTP services: it routes a
stable hostname to whatever port the daemon bound, and mise derives the same
hostname when it loads the config. The proxy must be enabled in pitchfork; see
[Before you start](/daemons/development-stack.html#before-you-start) in the
development stack guide.

A daemon gets a hostname when it has a `port` and has not set `proxy = false`:

```text
<daemon>.<project>.<tld>              in the primary checkout
<daemon>.<worktree>.<project>.<tld>   in a linked Git worktree
```

The daemon component is the daemon's name. The project component is the
[`[daemons_settings] label`](#share-a-label-between-projects) or `namespace` when
set, otherwise the primary checkout's directory name (see [Choose hostname labels](#choose-hostname-labels)). A
linked worktree adds a component of its own. A project with `namespace = "shop"`
checked out at `~/src/shop` serves its `api` daemon at
`https://api.shop.localhost`, and a linked worktree at `~/src/shop-pr-42`
serves it at `https://api.shop-pr-42.shop.localhost`. Both can run at once, and
neither URL changes when a port moves.

mise exports the URL as `<NAME>_URL`, next to `<NAME>_PORT` and with the same
naming rules, so another service can use it without knowing the port:

```toml
[daemons.api]
run = "exec npm run dev -- --port $API_PORT"
port = { auto = true, base = 3000 }

[env]
APP_BASE_URL = "{{ env.API_URL }}"
```

When every HTTP service reaches its neighbors this way, several worktrees of
one project can run at once without a table of ports. Databases keep
`port = "auto"` instead: the proxy speaks HTTP and database clients do not, so
every preset opts out of the proxy and keeps exporting its own connection
variables, such as `PGPORT`, `DATABASE_URL`, and `REDIS_URL`.

A daemon without a `port`, or with `proxy = false`, gets no hostname and no
`<NAME>_URL` of this kind. `mise daemons urls` still lists it, without a URL,
and shows its port when it has one. A daemon can declare the URL it answers on
instead, as described in [Declare a URL](#declare-a-url).

### Share a label between projects

A system split over several repositories can serve its daemons under one name,
such as `api.billing.localhost` and `web.billing.localhost`. Set the same
`label` in each project:

```toml
# billing-api/mise.toml; billing-web sets namespace = "billing-web"
[daemons_settings]
namespace = "billing-api" # daemon IDs: billing-api/api
label = "billing"         # hostname: api.billing.localhost
```

`label` replaces only the project component of the hostname and `<NAME>_URL`.
Daemon IDs still use the namespace, so give the projects different namespaces or
leave `namespace` unset. This needs pitchfork 2.41.0 or later.

mise registers the project with `pitchfork config add --label billing --shared`.
Every project under the label has to share it, so set `label` in each rather than
registering one by hand. Start a project's daemons once after you add or change
its label to register it.

The projects share one set of hostnames. If two daemons take the same daemon
component, from their names or their `proxy` keys, pitchfork routes neither.
mise reads one project at a time, so it still prints the URL; `pitchfork proxy
status` lists the conflict. Set a different `proxy` label on one of them. If any
project sets [`primary_label`](#choose-hostname-labels), set the same one in all
of them, or the URLs mise prints for some of them do not route.

Projects that inherit one namespace from a parent config have one label: set
`label` beside that `namespace`.

### Per-daemon proxy settings

A daemon can use a different hostname label, or have no hostname:

```toml
# https://front.shop.localhost, not https://web.shop.localhost
[daemons.web]
run = "exec npm run dev"
port = 5173
proxy = "front"

# No hostname and no WORKER_URL; reachable only on its port.
[daemons.worker]
run = "exec npm run worker"
port = 9000
proxy = false
```

Set `proxy = false` on a custom daemon that does not speak HTTP. The proxy
serves HTTP, so a custom Redis daemon named `redis` would otherwise get an
`https://` hostname and a `REDIS_URL` pointing at it, which is not what a Redis
client expects.

`proxy = true` gives a preset a hostname, using the daemon's name as the label.
The preset still exports no `<NAME>_URL`.

`proxy = "@"` serves a daemon at its checkout's own address, without a daemon
label. This suits an app's front door, or an app that reads a tenant from the
first label of the hostname:

```toml
# https://shop.localhost, and https://shop-pr-42.shop.localhost in a worktree
[daemons.web]
run = "exec npm run dev"
port = 3000
proxy = "@"
```

`WEB_URL` is that address. With pitchfork's `proxy.wildcard` (on by default),
names under it that no other daemon claims reach this daemon too, such as
`acme.shop.localhost`. The daemon replaces pitchfork's page at that address, so
`mise daemons urls` leaves the page out when it lists a daemon there. One daemon per checkout can take the
address; if two ask for it, neither gets a URL. It needs pitchfork 2.39.0 or
later.

`proxy_tls` sets what the proxy does with TLS. The default, `"terminate"`,
serves HTTPS at the proxy and forwards plain HTTP to the daemon. Use
`"passthrough"` when the daemon serves TLS itself and the connection should
reach it unbroken:

```toml
[daemons.api]
run = "exec npm run dev:https"
port = 3000
proxy_tls = "passthrough"
```

`proxy_tls` applies only to a daemon the proxy routes: setting it with
`proxy = false`, or on a daemon without a `port`, is an error.

Both keys need pitchfork 2.26.0 or later. An older supervisor starts the
daemons but does not serve their hostnames.

### Declare a URL

A daemon the proxy does not serve has no hostname, so nothing says what address
to give its clients, or which scheme it speaks. `url` declares it, as a
template that sees the daemon's `port`, `ports` and `name`:

```toml
[daemons.cache]
run = "exec redis-server --port $PORT"
port = 6380
proxy = false
url = "redis://127.0.0.1:{{ port }}/0"

[env]
REDIS_ENDPOINT = "{{ env.CACHE_URL }}"
```

mise exports `CACHE_URL` as `redis://127.0.0.1:6380/0`, and pitchfork gives the
same address as <code v-pre>{{ daemons.cache.url }}</code> in its own templates. A daemon the
proxy does serve keeps its hostname: `url` applies only when there is none,
because `proxy = false` is set, a hostname collision withdrew it, or the daemon
has no `port`. A `project` reference to a daemon with a `url` exports it as
`<NAME>_URL`, named after the reference.

<code v-pre>{{ port }}</code> is the port the daemon is configured for. A port that `auto`
resolves is the resolved one. mise renders only `port`, `ports` and `name`; a
`url` that reads another variable, such as `namespace`, works in pitchfork's
templates but exports no `<NAME>_URL`, and mise warns. `url` needs pitchfork
2.36.0 or later.

### Choose hostname labels

- Project label: `[daemons_settings] label` if set, otherwise `namespace`
  without its worktree suffix, otherwise the primary checkout's directory name
  (a namespace read from a pitchfork file is not used). mise passes this label
  to pitchfork on registration; if an older pitchfork cannot take a label, set
  `namespace` and leave `label` unset so URLs route properly.
- Worktree label: defaults to the linked worktree's directory name. Override it
  in a pitchfork config file inside that worktree (`pitchfork.local.toml`,
  gitignored unless it is a template so each worktree gets its own label):

<!-- schema: skip -->

```toml
# pitchfork.local.toml, in the worktree
worktree_label = "pr-42"
```

- Primary label: the primary checkout has no label of its own unless a pitchfork
  config file sets `primary_label` (pitchfork 2.39.0 or later), such as
  `primary_label = "main"` for `https://api.main.shop.localhost` (and
  `https://main.shop.localhost` with `proxy = "@"`). If a linked worktree
  already has that name, the worktree keeps it and the primary checkout has no
  label.

Label resolution details:

- Both `worktree_label` and `primary_label` accept
  [pitchfork templates](https://pitchfork.jdx.dev/guides/port-management.html)
  (using pitchfork's template functions, not mise's, so they cannot run commands
  or read files). mise reads them from the checkout root, then from the
  project's directory when nested; set them at the checkout root when a checkout
  holds several projects so mise and pitchfork agree.
- Adding the first pitchfork file to a checkout that has no
  `[daemons_settings] namespace` changes its namespace from `<directory>-<hash>`
  to its directory name (step 3 of [Namespaces](#namespaces)); stop its daemons
  before adding the file.
- Labels fold to lowercase letters, digits, and `-`. When two daemons,
  worktrees, or projects fold to the same hostname, pitchfork routes none of
  them, mise warns and exports no URL, and the daemons still run on their ports.
  If exactly one claimant is a `project` reference, its own project registers
  and serves that hostname while local daemons get no URL.
- Worktrees of a bare repository have no primary checkout, so each is labeled by
  its own directory name with no worktree component (`api.main.localhost`, not
  `api.main.shop.localhost`). Do not put a shared `namespace` in their tracked
  config or they collide on one hostname (which `worktree_label` cannot
  separate); set a per-worktree namespace in gitignored `mise.local.toml`:

```toml
# mise.local.toml, in one worktree of the bare repository
[daemons_settings]
namespace = "shop-pr-42"
```

### Register for on-demand startup

Run [`mise daemons register`](/cli/daemons/register.html) in each checkout to
install missing tools, validate definitions and dependencies (including daemons
outside `default` and referenced projects), and register the project with
pitchfork without starting or restarting daemons or initializing database data.

Once registered with the proxy enabled, the first request to a daemon's URL
starts it and its dependencies; see
[Open it by URL](/daemons/development-stack.html#open-it-by-url) for the
walkthrough. Listing URLs does not register a project.

### List URLs

[`mise daemons urls`](/cli/daemons/urls.html) prints each daemon's hostname
next to the port it binds, grouped by project root, followed by the pages
pitchfork serves for the whole stack. Take this config, checked out in a linked
worktree at `~/src/shop-pr-42` with the `worktree_label = "pr-42"` from above:

```toml
[daemons_settings]
namespace = "shop"

[daemons.api]
run = "exec npm run dev -- --port $API_PORT"
port = { auto = true, base = 3000 }
proxy_tls = "passthrough"

[daemons.web]
run = "exec npm run dev"
port = { auto = true, base = 5173 }
proxy = "front"

[daemons.postgres]
preset = "postgres"
version = "18"
port = "auto"
```

```text
~/src/shop-pr-42
Daemon                          URL                                 Port  Proxy        Status
shop-33110356f24e9076/api       https://api.pr-42.shop.localhost    3187  passthrough  running
shop-33110356f24e9076/web       https://front.pr-42.shop.localhost  5360  terminate    running
shop-33110356f24e9076/postgres  -                                   5619  off          running
  stack:   https://pr-42.shop.localhost
  project: https://shop.localhost
```

The ID suffix is the worktree's
[namespace hash](#namespaces-in-git-worktrees), and all three daemons use the
same worktree slot, 187. The Proxy column shows the daemon's `proxy_tls` mode,
or `off` when it has no hostname; a database still appears, with its port. The
primary checkout prints no stack page, because its stack is the project.
`mise daemons ls --json` has the same information in its `host`, `url`, and
`proxy` fields.

### Stop idle daemons

By default, proxy-started daemons stay running. Set `proxy_idle_timeout` per
daemon (or pitchfork's machine-wide `proxy.idle_timeout`, as shown in
[Open it by URL](/daemons/development-stack.html#open-it-by-url)) to stop idle
stacks automatically:

```toml
[daemons.web]
run = "exec npm run dev"
port = 5173
depends = ["db"]
proxy_idle_timeout = "30m"

[daemons.db]
preset = "postgres"
version = "18"
```

| `proxy_idle_timeout`     | Effect                                                                                                                     |
| ------------------------ | -------------------------------------------------------------------------------------------------------------------------- |
| Not set                  | Uses the timeout of the daemon whose request started this one, otherwise pitchfork's `proxy.idle_timeout` (off unless set) |
| `"30m"`, `"1h"`, `"90s"` | Stops the daemon after that long without proxy traffic                                                                     |
| `false` or `"0"`         | Never stops the daemon for inactivity, even as a dependency of a daemon with a timeout or when `proxy.idle_timeout` is set |

Idle shutdown rules:

- Only proxy-started daemons stop this way; daemons started with
  `mise daemons start`, the shell hook, or `boot_start` (and their dependencies)
  stay running. A dependency that is already running keeps the timeout it
  started with.
- Active responses, WebSockets, streaming responses, and TLS passthrough
  connections count as activity. Traffic sent directly to a daemon's port does
  not, so set `proxy_idle_timeout = false` on daemons clients reach directly.
- pitchfork checks on `general.interval` and stops a daemon only when no running
  dependent daemon or tracked shell session needs it, so a daemon can outlive
  its timeout briefly. Set `PITCHFORK_PROXY_IDLE_TIMEOUT` or
  `[settings.proxy] idle_timeout` in pitchfork's user config for a default across
  all stacks; see pitchfork's
  [idle shutdown](https://pitchfork.jdx.dev/guides/port-management#idle-shutdown)
  rules.

### Where the scheme and port come from

mise builds each URL the way pitchfork does: the scheme follows `proxy.https`,
the TLD follows `proxy.tld`, and the port appears only when it is not the
standard one for the scheme. mise reads these settings from
`/etc/pitchfork/config.toml`, from the user file
`~/.config/pitchfork/config.toml` (`$PITCHFORK_CONFIG_DIR/config.toml` when
that variable is set), and from `PITCHFORK_PROXY_*` environment variables,
which take precedence. A project's own `[settings.proxy]` in a pitchfork file
is ignored. In pitchfork's LAN mode (`proxy.lan = true` or a `proxy.lan_ip`),
the TLD is `local`.

If something forwards port 443 to the proxy, such as the redirect
`pitchfork proxy setup` installs for an unprivileged port, advertise that port
in pitchfork's user config to leave the port out of these URLs:

<!-- schema: skip -->

```toml
# ~/.config/pitchfork/config.toml
[settings.proxy]
enable = true
port = 8443
advertised_port = 443
```

LAN mode ignores `advertised_port`. Pitchfork needs a version with this setting
to show the same URLs; see
[its guide](https://pitchfork.jdx.dev/guides/port-management#advertised-port).

Set the `PITCHFORK_PROXY_*` variables in your shell or in pitchfork's config
files rather than in a project's `[env]`. One supervisor serves every project
and reads them when it starts, so with a value from `[env]` mise can print an
address the proxy does not serve.

Without any pitchfork config, mise uses pitchfork's defaults: `https://` on
port 443 under `.localhost`. `mise env` therefore exports a URL even before the
proxy is turned on. See pitchfork's
[port management guide](https://pitchfork.jdx.dev/guides/port-management) to
enable the proxy and trust its certificate.

## Next steps

- [Set up a development stack](/daemons/development-stack.html): turn on the
  proxy and use these ports and URLs in a worked example.
- [Share daemons across projects](/daemons/sharing.html): share one process or
  one database server between worktrees instead of running one each.
- [Data and cleanup](/daemons/data.html): prune the state a removed worktree
  leaves behind.
