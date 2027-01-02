---
description: "Write an experimental Lua plugin that starts, stops and restarts services from mise.toml, such as apps on a console, a NAS or a container host."
socialDescription: "Write a Lua plugin that lets mise start, stop and restart the services of any device or program."
---

# Writing service plugins <Badge type="warning" text="experimental" />

::: warning Experimental
Service plugins are experimental. Users must set
[`experimental = true`](/configuration/settings.html#experimental) or
`MISE_EXPERIMENTAL=1` to run them.
:::

A service plugin is the service manager behind
`[bootstrap.services."<plugin>:<service>"]` entries. It can manage anything
that runs and stops: apps on a game console, services on a NAS, containers, or
an init system that mise does not know. The plugin says what state its services
are in, and starts or stops one. mise does the rest: it compares the states with
the config, asks before it changes anything, waits for `restart_when`, and
restarts a service when a managed file that notifies it changes. Users declare
services as described in [services of plugins](/bootstrap/services.html#plugin-services).

## Layout {#layout}

A service plugin is a Lua plugin with three hooks:

```text
mise-ps5-apps/
├── metadata.lua
├── mise.plugin.toml
└── hooks/
    ├── service_status.lua   # report the state of services
    ├── service_start.lua    # start one service
    └── service_stop.lua     # stop one service
```

mise treats a directory with `metadata.lua` and all three hooks as a service
plugin. A plugin has one type, so a package manager or settings plugin for the
same device goes in a repository of its own.

There is no restart hook: a restart is `ServiceStop` and then `ServiceStart`.

Link your working copy under the name that users write before the colon, and
declare a service that is safe to start and stop:

```toml [mise.toml]
[settings]
experimental = true

[bootstrap.services]
"ps5-apps:websrv" = {}
```

```sh
mise plugins link ps5-apps ./mise-ps5-apps
mise bootstrap services status
mise bootstrap services apply --dry-run ps5-apps:websrv
mise bootstrap services apply ps5-apps:websrv
```

## metadata.lua {#metadata-lua}

`metadata.lua` sits at the plugin root and defines the `PLUGIN` table. `name`
and `version` are required; see [metadata.lua](/plugin-lua-modules.html#metadata)
for the other fields:

```lua [metadata.lua]
PLUGIN = {
  name = "ps5-apps",
  version = "0.1.0",
  description = "Start and stop homebrew apps on a PS5",
}
```

## mise.plugin.toml {#mise-plugin-toml}

`mise.plugin.toml` is optional. Its `[service-manager]` table describes what the
plugin needs:

```toml [mise.plugin.toml]
[service-manager]
requires = ["curl"]     # programs the hooks run
os = ["linux", "macos"] # platforms the plugin runs on
status_timeout = "10s"  # for ServiceStatus; 30s by default
action_timeout = "5m"   # for each ServiceStart and ServiceStop; 2m by default
```

On a platform that `os` leaves out, mise skips the plugin's services, and they do
not count as missing. When a program in `requires` is missing, their state is
unknown. A time limit can be at most `1h`.

The hooks run with the same
[environment as package manager hooks](/package-plugin-development.html#hook-environment),
including the `[env]` values of the config mise loaded, so users can set the
address of a device there.

## ServiceStatus {#servicestatus}

`ctx.services` is a list of tables, each with the `name` of a service: the part
of the entry's key after the first colon. Return a list `services` with a table
for each:

| Field           | Value                                                                                       |
| --------------- | ------------------------------------------------------------------------------------------- |
| `name`          | The name from `ctx.services`                                                                |
| `state`         | `"running"`, `"stopped"`, or `"unknown"`                                                    |
| `needs_restart` | `true` if the service runs but has to restart, such as after an upgrade; `false` by default |
| `reason`        | Optional text: why the service has to restart, or why its state is unknown                  |

```lua [hooks/service_status.lua]
local cmd = require("cmd")
local json = require("json")

function PLUGIN:ServiceStatus(ctx)
  local out = cmd.exec('curl -fsS --max-time 5 "http://$PS5_HOST:8080/apps"')
  local apps = json.decode(out)
  local services = {}
  for _, service in ipairs(ctx.services) do
    local app = apps[service.name]
    if not app then
      table.insert(services, {
        name = service.name,
        state = "unknown",
        reason = "not installed on the console",
      })
    elseif not app.running then
      table.insert(services, { name = service.name, state = "stopped" })
    else
      table.insert(services, {
        name = service.name,
        state = "running",
        needs_restart = app.running_version ~= app.installed_version,
        reason = "version " .. app.installed_version .. " is installed",
      })
    end
  end
  return { services = services }
end
```

mise calls this hook for status, plans and dry runs, and before and after each
change. Keep it free of side effects and prompts.

### Never guess a state {#unknown}

Only report `"stopped"` if you know that the service is stopped. If the device
does not answer, raise an error, or report `"unknown"` for the services you
cannot tell about. mise then leaves those services alone, applies the others, and
fails at the end. A service that the hook does not return is unknown too.

### Restart after an upgrade {#needs-restart}

A plugin that can tell that a running service is outdated reports
`needs_restart`. mise then restarts it in the next apply. A full
`mise bootstrap` applies services of plugins after it installs packages, so one
run upgrades an app and restarts it. Nothing in the config has to connect the
two. mise ignores `needs_restart` on a service that is not running.

## ServiceStart and ServiceStop {#servicestart}

`ctx.service.name` is the service to start or stop. Raise an error if it does not
work. The return value is ignored:

```lua [hooks/service_start.lua]
local cmd = require("cmd")

function PLUGIN:ServiceStart(ctx)
  cmd.exec('curl -fsS -X POST "http://$PS5_HOST:8080/apps/$APP/start"', {
    env = { APP = ctx.service.name },
  })
end
```

```lua [hooks/service_stop.lua]
local cmd = require("cmd")

function PLUGIN:ServiceStop(ctx)
  cmd.exec('curl -fsS -X POST "http://$PS5_HOST:8080/apps/$APP/stop"', {
    env = { APP = ctx.service.name },
  })
end
```

mise calls `ServiceStatus` after each one and fails if the service is not in its
new state within 10 seconds. If yours needs longer, wait for it in the hook.

## Time limits {#time-limits}

A hook that runs longer than its time limit fails. mise stops the command that it
is running through `cmd.exec`, `cmd.stream` or `os.execute` and continues with
the other services. It cannot stop a hook that waits in another way, such as in
`io.popen` or a Lua loop: it gives up on the hook, which can go on until mise
exits. So use `cmd.exec`, see [its timeouts](/plugin-lua-modules.html#timeouts) for what
it stops, and give network commands a shorter time limit of their
own, such as `curl --max-time`, for a better error message.

## Rules {#rules}

- Change only the service in `ctx.service`.
- Starting a service that runs and stopping one that is stopped must do no harm:
  its state can change between the status and the action.
- Do not ask for input. mise asks before it calls a hook that changes something.
- Pass names through `env`, as above, rather than into the command text.
- List every program the hooks run in `requires`.

The hooks can use the `cmd`, `http`, `json`, and other modules in the
[Plugin Lua reference](/plugin-lua-modules.html).

## Troubleshooting {#troubleshooting}

| Symptom                                                   | Cause and fix                                                                                                                                                                          |
| --------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `no service plugin named <name> is installed`             | Install or link the plugin under the name before the colon. If the name is a service of your machine, set [`scope = "system"`](/bootstrap/services.html#plugin-services) on the entry. |
| `plugin <name> is not a service plugin`                   | The directory must contain `metadata.lua` and all three hooks, and must not contain the hooks of another plugin type.                                                                  |
| `the plugin did not report it`                            | `ServiceStatus` returned no entry with this `name`.                                                                                                                                    |
| `the plugin started service <name>, which is now stopped` | `ServiceStart` returned, but `ServiceStatus` did not report `"running"` within 10 seconds.                                                                                             |
| A hook fails with an unclear error                        | Run `MISE_DEBUG=1 mise bootstrap services status` to see Lua tracebacks and command output.                                                                                            |

To publish the plugin, see [publishing plugins](/plugin-publishing.html).
