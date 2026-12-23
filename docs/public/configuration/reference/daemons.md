# `daemons` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`, experimental

Project daemons: custom pitchfork commands or managed presets.

- `daemons.<name>` (`string | table`): A daemon: a version request for the preset of the same name, or a table describing a custom command, task, preset, another project's daemon, or a shared provider.
- `daemons.<name>.run` (`string`): Shell command for the daemon's long-running process.; or Shell command that replaces the preset's command.
- `daemons.<name>.init` (`string | string[]`): idempotent setup commands run before the daemon's long-running process.
- `daemons.<name>.mise` (`boolean`): false runs the process and its setup without the project's tool environment.; or false runs the daemon's setup steps and probes without the project's tool environment; the task itself always runs through `mise run`.; or false runs setup commands and readiness checks without the project's tool environment.; or false runs the daemon's setup steps and probes without the project's tool environment.
- `daemons.<name>.port` (`integer | "auto" | table | integer[]`): A fixed port, or "auto" to derive one from the project root so the primary checkout keeps the base port and each linked git worktree gets its own.
- `daemons.<name>.port.auto` (`true`): Enable per-worktree port allocation.
- `daemons.<name>.port.base` (`integer`): Port used by the primary checkout. Defaults to the preset's port; required for custom daemons.
- `daemons.<name>.port.stride` (`integer`): Distance between consecutive worktree slots. Defaults to 1.
- `daemons.<name>.ports` (`table`): More named ports, each exported as `<NAME>_<PORT>_PORT` and moved by the same worktree slot as `port`.; or Overrides for the preset's additional named ports.; or More published ports by name, each exported as `<NAME>_<PORT>_PORT`.; or Named ports, merged with the template's by name.
- `daemons.<name>.ports.<key>` (`integer | table`): Port for this named port of the daemon: a fixed port, or an allocation that gives each linked git worktree its own.
- `daemons.<name>.ports.<key>.auto` (`true`): Enable per-worktree allocation of this named port.; or Enable per-worktree port allocation, instead of a fixed host port.
- `daemons.<name>.ports.<key>.base` (`integer`): Port used by the primary checkout.; or Port used by the primary checkout. Defaults to the preset's default for this port; independent of the daemon's own `port`.; or Host port used by the primary checkout. Defaults to the container port.
- `daemons.<name>.ports.<key>.stride` (`integer`): Distance between consecutive worktree slots. Defaults to 1.
- `daemons.<name>.ports.<key>.container` (`integer`): Port the container listens on.
- `daemons.<name>.ports.<key>.host` (`integer`): Fixed host port. Defaults to the container port.
- `daemons.<name>.proxy` (`string | boolean`): Hostname label the reverse proxy routes to this daemon, "@" to serve it at its checkout's own address, false to opt out, or true to use the daemon's name. Only a daemon with a port is routed. The hostname is `<proxy>.<worktree>.<project>.<tld>` in a linked git worktree and `<proxy>.<project>.<tld>` in the primary checkout, or `<proxy>.<primary_label>.<project>.<tld>` there when pitchfork's `primary_label` is set. A worktree of a bare repository has no `<worktree>` part. "@" leaves out `<proxy>`, and needs pitchfork 2.39.0 or later.
- `daemons.<name>.proxy_tls` (`string`): Whether the proxy terminates TLS for this daemon or passes the connection through to it. Choices: `"terminate"`, `"passthrough"`.
- `daemons.<name>.proxy_idle_timeout` (`string | boolean`): Stop this daemon after this long without proxy traffic when the proxy started it, for example "30m". false exempts it from idle shutdown even when pitchfork's proxy.idle_timeout is set; "0" does the same. Idle shutdown is off unless this or pitchfork's proxy.idle_timeout is set, and a daemon started with `mise daemons start` is never stopped for inactivity. Requires pitchfork 2.27.0. Choices: `false`.
- `daemons.<name>.url` (`string`): URL the daemon answers on, a template that sees `port`, `ports` and `name`, such as `redis://127.0.0.1:{{ port }}/0`. Used when the proxy does not serve the daemon, for example with `proxy = false`: mise exports it as `<NAME>_URL` and pitchfork gives it as `{{ daemons.<name>.url }}`. Needs pitchfork 2.36.0 or later.; or URL the daemon answers on, a template that sees `port`, `ports` and `name`.
- `daemons.<name>.main_checkout` (`boolean`): In a linked Git worktree, use the daemon this project declares in the repository's main checkout instead of running one per worktree: the same process, port and data. A worktree of a bare repository has no main checkout and runs its own.; or In a linked Git worktree, use the daemon declared in the repository's main checkout.
- `daemons.<name>.task` (`string`): mise task run as this daemon's long-running process.
- `daemons.<name>.args` (`string[]`): arguments passed to the task after `--`.
- `daemons.<name>.data_dir` (`string`): Persistent preset data directory, relative to the declaring project root or absolute. Defaults to mise state storage.; or Host directory mounted at data_mount, relative to the declaring project root or absolute. Defaults to mise state storage.; or Data directory, relative to the declaring project root or absolute.
- `daemons.<name>.preset` (`string`): Service preset that supplies the daemon's command, port and data directory. Choices: `"cockroachdb"`, `"nats"`, `"postgres"`, `"redis"`, `"spicedb"`.
- `daemons.<name>.version` (`string`): Version request for the preset's tool.
- `daemons.<name>.tool` (`string`): Tool to install the server from, in place of the preset's default.
- `daemons.<name>.options` (`table`): Preset options, such as `database`.
- `daemons.<name>.image` (`string`): Container image the daemon runs with Docker, Podman or wslc, for example `postgres:18`. mise runs it in the foreground, so its output is the daemon's log, and stops it when the daemon stops.; or Container image the daemon runs with Docker, Podman or wslc.
- `daemons.<name>.runtime` (`string`): Docker, Podman or wslc (Windows only). `auto` uses Docker when it is on PATH, otherwise Podman, and on Windows otherwise wslc. The MISE_CONTAINER_RUNTIME environment variable overrides this with any docker-compatible CLI.; or Docker, Podman or wslc (Windows only), or `auto`. Choices: `"auto"`, `"docker"`, `"podman"`, `"wslc"`.
- `daemons.<name>.command` (`string | string[]`): The command and arguments the container runs in place of the image's default: shell text, or an argument array.
- `daemons.<name>.container_port` (`integer`): Port the container listens on for `port`. Defaults to the port's `base`, or to the port itself when it is fixed.; or Port the container listens on for `port`.
- `daemons.<name>.volumes` (`string[]`): Volumes as `source:target[:options]`. A source starting with `.`, `/` or `~` is a path, relative to the project root, and is created when missing; anything else is a named volume.; or Volumes as `source:target[:options]`.
- `daemons.<name>.data_mount` (`string`): Path inside the container where a host data directory is mounted. The directory is data_dir, or per-checkout mise state storage by default.; or Path inside the container where a host data directory is mounted.
- `daemons.<name>.runtime_args` (`string[]`): Extra arguments for `<runtime> run`, such as `--shm-size=1g`, placed before the image.; or Extra arguments for `<runtime> run`.
- `daemons.<name>.project` (`string`): Directory of a project whose mise configuration declares the daemon. A relative path resolves against this project root.
- `daemons.<name>.name` (`string`): Daemon name inside the referenced project, when it differs from this key.
- `daemons.<name>.provider` (`string`): Name of a globally defined shared server provider.
- `daemons.<name>.resource` (`string`): Database or NATS account shared by consumers choosing this name. Omit for a checkout-specific resource.
- `daemons.<name>.extends` (`string`): Name of the `[daemon_templates]` entry to inherit. Keys set here replace the template's; `env`, `ports` and `options` are merged by key.

## Examples

### `daemons`

```toml
[settings]
experimental = true

[daemons]
postgres = "18"                  # a service preset

[daemons.api]
run = "exec npm run dev"         # a command of your own
port = 3000
```

### `daemons.<name>`

```toml
[daemons]
postgres = "18"

[daemons.api]
run = "exec npm run dev"
port = 3000
```

### `daemons.<name>.run`

```toml
[daemons.api]
run = "exec npm run dev"
```

### `daemons.<name>.port`

```toml
[daemons.api]
run = "exec npm run dev"
port = { auto = true, base = 3000 }   # a different port in each worktree
```

### `daemons.<name>.task`

```toml
[tasks.serve]
run = "exec npm run dev"

[daemons.api]
task = "serve"
```

### `daemons.<name>.preset`

```toml
[daemons.analytics]
preset = "postgres"
version = "18"
port = 5433
```

### `daemons.<name>.extends`

```toml
[daemon_templates.dev-server]
run = "exec npm run dev"

[daemons.web]
extends = "dev-server"
port = 3000
```
