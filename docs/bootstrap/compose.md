---
description: "Keep Docker Compose projects running, stopped, or removed on a host, after mise bootstrap installs Docker and writes their files."
socialDescription: "Keep Docker Compose projects running, stopped, or removed on a host."
---

# Docker Compose projects

Use `[bootstrap.compose]` to keep a Docker Compose project running, stopped, or
removed on a host. The same config can install Docker and write the project's
files, which suits self-hosted services.

## Example

```toml
[bootstrap.compose.app]
project_dir = "/opt/app"
```

```sh
mise bootstrap compose apply --dry-run
mise bootstrap compose apply
```

[`mise bootstrap compose apply`](/cli/bootstrap/compose/apply.html) runs
`docker compose up --detach --wait` for the Compose file in `/opt/app` and
waits until its services are running and, where they define a health check,
healthy. Later runs change nothing until the project drifts from its Compose
model.

## Install Docker and run a project

[`mise bootstrap`](/bootstrap.html) applies Compose projects after packages,
files, system services, and the firewall, so one config can install Docker,
write the Compose file and its secrets, and start the project. This example
targets an Ubuntu host, whose repositories provide the `docker.io` and
`docker-compose-v2` packages:

```toml
[bootstrap.secrets]
s3_access_key = "S3_ACCESS_KEY" # read from $S3_ACCESS_KEY
s3_secret_key = "S3_SECRET_KEY"

[bootstrap.packages]
"apt:docker.io" = "latest"
"apt:docker-compose-v2" = "latest"

[bootstrap.services.docker]
state = "running"
enabled = true

[bootstrap.directories."/opt/mise-cache"]
mode = "0755"

[bootstrap.files."/opt/mise-cache/compose.yaml"]
source = "./infra/mise-cache/compose.yaml"
mode = "0644"

[bootstrap.files."/opt/mise-cache/.env"]
content = """
S3_ACCESS_KEY={{ secret(name="s3_access_key") }}
S3_SECRET_KEY={{ secret(name="s3_secret_key") }}
"""
template = true
owner = "root"
group = "root"
mode = "0600"

[bootstrap.compose.mise-cache]
project_dir = "/opt/mise-cache"
files = ["compose.yaml"]
env_files = [".env"]
project_name = "mise-cache"
sudo = true # the bootstrap user cannot reach the Docker socket
depends_on = ["package:apt:docker.io", "service:docker"]
```

Create `infra/mise-cache/compose.yaml` next to this `mise.toml`, set both
[secret inputs](/bootstrap/secrets.html), and run `mise bootstrap`. The
environment file template assumes single-line values that are valid in
Compose's `.env` format.

The project depends on the files in `/opt/mise-cache` without saying so,
because mise links a project to managed entries for its `project_dir`,
`files`, and `env_files`. `depends_on` adds the Docker package and service.

## Choose the project's state {#lifecycle-and-convergence}

| `state`               | Command               | Converged when                                                                                  |
| --------------------- | --------------------- | ----------------------------------------------------------------------------------------------- |
| `"running"` (default) | `compose up --detach` | Every selected service runs, is healthy if it has a health check, and matches the Compose model |
| `"stopped"`           | `compose stop`        | No selected container is running; containers and data are kept                                  |
| `"absent"`            | `compose down`        | No container of the project remains                                                             |
| `"unchanged"`         | None                  | Always; mise does not look at the project                                                       |

For a running project, mise compares Compose's config hash for each service
with the `com.docker.compose.config-hash` label on its containers. Editing a
Compose file, an interpolated variable, a profile, or a service definition
therefore shows up as an update even while the old containers keep running.

List services that run once and exit in `oneshot`. They count as converged
after they exit with code 0, so a migration or setup job does not keep the
project out of date.

With `remove_orphans = true`, the default, mise also removes containers for
services that are no longer in the Compose model: `up` and `down` pass
`--remove-orphans`, and a stopped project removes them with the container
engine.

### Leave a project to something else {#unchanged}

Set `state = "unchanged"` for a project that something else starts and stops,
such as one that [Sablier](https://sablierapp.dev/) wakes on demand:

```toml
[bootstrap.compose.recipes]
project_dir = "/srv/recipes"
state = "unchanged"
```

mise then neither starts, stops, nor removes it, and does not inspect it or read
its secrets for `status`, `plan`, or `apply`. The declaration is there for
[`mise bootstrap compose run`](#run).

## Select files, profiles, and services {#project-selection}

`project_dir` is required and must be an absolute path. mise passes it to
Compose as `--project-directory`, and relative entries in `files` and
`env_files` are resolved from it. Without `files`, Compose finds the project's
Compose file the usual way. mise passes several files and environment files in
the order you list them, so later files override earlier ones as Compose
defines.

```toml
[bootstrap.compose.edge]
project_dir = "/srv/edge"
files = ["compose.yaml", "compose.prod.yaml"]
env_files = [".env"]
profiles = ["monitoring"]
services = ["proxy", "grafana"]
```

`services` limits `up` and `stop` to those services; without it, mise manages
every service that the files and profiles enable.

Set `files` if a service uses `network_mode: service:vpn`, `ipc: service:`, or
`pid: service:`. Compose hashes those after
resolving them to container ids, so mise pins them to the running containers
before comparing hashes, and it can only do that with explicit `files`. Without
`files`, a project that uses them reports an update on every run. `volumes_from`
references to a service cannot be pinned and also report an update on every run.

## Pass secrets {#secrets}

List [`[bootstrap.secrets]`](/bootstrap/secrets.html) inputs in `secrets`, and
mise sets them in the environment when it runs Compose for that project. Compose
then interpolates them without an environment file on disk:

```toml
[bootstrap.secrets.syncthing_api_key]
env = "SYNCTHING_API_KEY"
fnox = "SYNCTHING_API_KEY"    # optional: fetch it with fnox when it is unset
fnox_dir = "stacks/household" # where that project's fnox.toml is

[bootstrap.compose.household]
project_dir = "{{ config_root }}/stacks/household"
secrets = ["syncthing_api_key"]
```

```yaml
# stacks/household/compose.yaml
services:
  syncthing:
    image: syncthing/syncthing
    environment:
      STGUIAPIKEY: ${SYNCTHING_API_KEY:?}
```

When the secrets are in fnox, [`fnox_secrets`](#fnox-secrets) does the same
without an entry for each one.

`secrets` holds the names of the inputs, and each value goes in the variable that
the input's `env` names. mise adds only the inputs that a project lists, and does
not pass them to the container engine commands. A variable that is already in
mise's own environment still reaches Compose whether or not you list it.

mise reads the values whenever it inspects a project, including for `status`,
`plan`, and `apply --dry-run`, because they are part of the model that Compose
compares. Changing a secret therefore shows up as an update. If a value is
unavailable, those commands report the project as `unknown` or not inspected,
and applying stops before it changes anything. Add `--prompt-secrets` to be
asked for missing values that do not come from fnox.

mise keeps the values out of command lines, and redacts them in its own output and
in what Compose prints when mise applies the project. With `sudo = true`
it runs Compose through `sudo sh`, which reads the values on standard input, so a
sudoers rule that allows only `docker` is not enough for a project with `secrets`.
Compose stores a value that you put in a service's `environment`
in the container's configuration, where anyone who can use the Docker socket can
read it. To give a container a file instead, use Compose's own
[`secrets`](https://docs.docker.com/compose/how-tos/use-secrets/) with an
`environment` source.

Other tools that need the values on disk, or running `docker compose` by hand,
call for an environment file that a [`[bootstrap.files]`](/bootstrap/files.html)
template writes with mode `0600`. Never put secret values in `mise.toml`.

### Pass many fnox secrets {#fnox-secrets}

List [fnox](https://fnox.jdx.dev/) secrets by name in `fnox_secrets`. Each name
is both the fnox secret and the environment variable, and needs no
`[bootstrap.secrets]` entry:

```toml
[bootstrap.compose.matrix]
project_dir = "{{ config_root }}/stacks/matrix"
fnox_secrets = ["POSTGRES_PASSWORD", "REGISTRATION_SECRET", "TURN_SECRET"]
```

mise runs `fnox get` for each one in `project_dir`, so fnox finds the
`fnox.toml` there or above it. mise reads the values before a full `mise bootstrap`
changes anything, so a `fnox.toml` that the same run writes is too late. Set `fnox_dir` to start in another directory: a
relative path starts at the config root, not at `project_dir`, and `~/` is your
home directory. The values are read, redacted, and passed to Compose like those
in `secrets`.

- A variable that already has a value in mise's environment is used as it is,
  without running fnox.
- If fnox is not installed or has no value for a name, the project's secrets are
  unavailable, as described above. `--prompt-secrets` does not ask for them.
- A project cannot get the same variable from both `secrets` and `fnox_secrets`.
- With [`mise bootstrap remote`](/bootstrap/remote.html), fnox runs on the host.
  To use a value from your machine instead, declare that variable in
  `[bootstrap.secrets]` and
  [forward it](/bootstrap/secrets.html#forward-to-remote-hosts); `fnox_secrets`
  then finds it in the host's environment.

Use `[bootstrap.secrets]` for a secret that needs a prompt, another variable
name, or a fnox profile.

## Use Podman or another engine {#engines-and-privileges}

mise uses `docker compose` when it is available, and otherwise a standalone
Docker Compose v2 `docker-compose`. Compose v1 is not supported, because it
lacks the inspection and lifecycle flags that mise relies on. Set `command` to
use another Compose frontend, such as Podman or a remote Docker context, and
`engine_command` for the container engine that mise uses to read container
labels and remove orphaned containers. Both are argument lists, run without a
shell:

```toml
[bootstrap.compose.edge]
project_dir = "/srv/edge"
command = ["podman", "compose"]
engine_command = ["podman"]
```

When `command` contains a `compose` argument, the engine defaults to the
arguments before it, so `engine_command` above only makes the default explicit.
Otherwise the engine is `docker`.

Set `sudo = true` when the project belongs to the system Docker daemon and the
bootstrap user cannot reach its socket. mise then runs every Compose and engine
command, including the ones `status` uses, through `sudo`, and follows
[`system_packages.sudo`](/configuration/settings.html#system_packages.sudo). It
authenticates before it captures command output, so a `sudo` password prompt
is never hidden.

## Use templates {#templates}

Project values are [Tera templates](/templates.html), rendered before mise
checks `project_dir` or resolves `files` and `env_files`. That lets a portable
config use values from `[vars]`, the environment, or its own location:

```toml
[vars]
site = "prod"

[bootstrap.compose.app]
project_dir = "{{ config_root }}/compose"
files = ["compose.yaml", "compose.{{ vars.site }}.yaml"]
env_files = ["{{ config_root }}/compose/.env"]
```

Here <code v-pre>{{ config_root }}</code> is the declaring config's root: the
project directory for a project config, or `MISE_GLOBAL_CONFIG_ROOT` (default
`$HOME`) for the global config. It does not change with the directory you run
mise from.

Text values and lists of text are rendered, including entries in `files`,
`env_files`, `secrets`, `fnox_secrets`, `command`, `services`, `profiles`, and `depends_on`. Fields with a
fixed set of values, such as `state`, `pull`, `build`, `recreate`, and
`down_images`, must be written literally. A value without template syntax is
used unchanged. `exec()` is not available, because `status`, `plan`,
`apply --dry-run`, and `apply` must render the same declaration; see
[templates in bootstrap](/bootstrap.html#templates). A template error stops the
command and names the declaring config file.

## How configs combine

Projects merge by name across the
[config hierarchy](/configuration.html#configuration-hierarchy). A more local
config replaces the whole declaration for that name; mise does not merge keys
across files.

To leave an inherited project alone instead of replacing it, set
[`skip = true`](/bootstrap.html#skip).

## Remove a project

Deleting a declaration leaves the project as it is. To stop and remove it, set
`state = "absent"` and apply, then delete the entry:

```toml
[bootstrap.compose.mise-cache]
project_dir = "/opt/mise-cache"
state = "absent"
down_volumes = true
```

`down_volumes = true` also deletes the project's named and anonymous volumes,
and `down_images` removes its `"local"` or `"all"` images. Both destroy data
that `compose up` cannot recreate, so set them only when you mean to.
[`mise bootstrap unapply`](/bootstrap/modules.html#remove-a-module-s-resources)
does not remove Compose projects; declare them absent instead.

## Preview and apply

Check each project's state with
[`mise bootstrap compose status`](/cli/bootstrap/compose/status.html), and
preview the commands before you apply them:

```sh
mise bootstrap compose status            # state of each project
mise bootstrap compose status --json     # the same, as JSON
mise bootstrap compose status --missing  # exit 1 if any project would change
mise bootstrap compose apply --dry-run   # print the Compose commands
mise bootstrap compose apply             # apply after a confirmation prompt
mise bootstrap compose apply --yes       # apply without prompting
```

`mise bootstrap compose apply` changes only Compose projects. It does not
install Docker or write the project's files, and a project whose Compose file
does not exist yet is reported as `unknown`. When the same config provides
those, preview and apply them together:

```sh
mise bootstrap plan
mise bootstrap --only packages,files,services,compose --dry-run
```

`mise bootstrap` inspects projects again after the earlier steps finish, so a
Compose file or Docker installation created in the same run is picked up. A dry
run cannot show whether an image starts or passes its health check.

## Run other Compose commands {#run}

[`mise bootstrap compose run`](/cli/bootstrap/compose/run.html) runs any Compose
command for one project, with the settings it is declared with. Everything after
`--` goes to Compose:

```sh
mise bootstrap compose run household -- logs -f syncthing
mise bootstrap compose run household -- exec -it grocy sh
mise bootstrap compose run household -- up -d --no-deps grocy
```

It uses the project's `project_dir`, `project_name`, `files`, `env_files`,
`profiles`, `command`, `sudo`, and secrets, and exits with Compose's status.
`services` does not limit it. A missing secret stops it before Compose starts;
add `--prompt-secrets` before `--` to be asked for values that do not come from fnox.

`run` does the same whatever the project's `state` is. It does not change the
declaration, so the next `mise bootstrap compose apply` brings a running,
stopped, or absent project back to its declared state, and leaves an
[`"unchanged"`](#unchanged) one alone.

The command gets your terminal, so prompts, colors, and `exec -it` work. mise
cannot redact secrets there: a command such as `config` shows their values. Where
standard output or standard error goes to a file or a pipe, mise replaces the
values of the project's secrets in it with `[redacted]`. That also applies to a
database dump that you redirect to a file. Everything else in it stays as it is.

With `sudo = true`, a project with secrets needs a sudoers rule that lets you
keep variables (`SETENV`), which `ALL` includes: mise names the variables with
`--preserve-env` and keeps their values off the command line. `run0` works too,
but `doas` has no such option, so there `run` needs a project without secrets.

## Reference

| Key                       | Values                                                                                                                         | Default                                  |
| ------------------------- | ------------------------------------------------------------------------------------------------------------------------------ | ---------------------------------------- |
| `project_dir`             | Absolute path                                                                                                                  | Required                                 |
| `project_name`            | Lowercase letters, digits, `-`, and `_`, starting with a letter or digit                                                       | Chosen by Compose                        |
| `files`                   | Compose files, passed with `--file`                                                                                            | Compose's own discovery                  |
| `env_files`               | Interpolation files, passed with `--env-file`                                                                                  | `[]`                                     |
| `secrets`                 | Names of [`[bootstrap.secrets]`](#secrets) inputs to set in Compose's environment                                              | `[]`                                     |
| `fnox_secrets`            | Names of [fnox secrets](#fnox-secrets) to set in Compose's environment, each in the variable with the same name                | `[]`                                     |
| `fnox_dir`                | Directory where fnox looks for `fnox.toml` for `fnox_secrets`, relative to the config root                                     | `project_dir`                            |
| `profiles`                | Profiles, passed with `--profile`                                                                                              | `[]`                                     |
| `services`                | Services to manage                                                                                                             | Every enabled service                    |
| `oneshot`                 | Services that may stay exited after code 0; must also be in `services` when it is set                                          | `[]`                                     |
| `depends_on`              | Bootstrap resources to apply first, as `<kind>:<name>` with kind `package`, `file`, `directory`, `service`, `user`, or `group` | `[]`                                     |
| `state`                   | `"running"`, `"stopped"`, `"absent"`, `"unchanged"`                                                                            | `"running"`                              |
| `pull`                    | `"missing"`, `"always"`, `"never"`                                                                                             | `"missing"`                              |
| `build`                   | `"auto"`, `"always"` (`--build`), `"never"` (`--no-build`)                                                                     | `"auto"`                                 |
| `recreate`                | `"auto"`, `"always"` (`--force-recreate`), `"never"` (`--no-recreate`)                                                         | `"auto"`                                 |
| `wait`                    | `true` passes `--wait` to `up`                                                                                                 | `true`                                   |
| `wait_timeout`            | Seconds for `--wait-timeout`                                                                                                   | None                                     |
| `timeout`                 | Seconds for `--timeout` on `up`, `stop`, and `down`                                                                            | None                                     |
| `remove_orphans`          | `true` removes containers no longer in the model                                                                               | `true`                                   |
| `renew_anonymous_volumes` | `true` passes `--renew-anon-volumes` to `up`                                                                                   | `false`                                  |
| `down_volumes`            | `true` passes `--volumes` to `down`                                                                                            | `false`                                  |
| `down_images`             | `"local"` or `"all"`, passed as `--rmi`                                                                                        | None                                     |
| `sudo`                    | `true` runs Compose and engine commands through `sudo`                                                                         | `false`                                  |
| `command`                 | Compose command as an argument list                                                                                            | `docker compose`, or `docker-compose` v2 |
| `engine_command`          | Engine command as an argument list                                                                                             | Derived from `command`, or `docker`      |

Some combinations are rejected while mise plans the run:

- `services` cannot be combined with `state = "absent"`, because `compose down`
  removes the whole project.
- `down_volumes` and `down_images` require `state = "absent"`.
- `renew_anonymous_volumes` requires `state = "running"`.
- `wait_timeout` requires `wait = true` and a value above zero.
- Each `secrets` entry must name a declared input, and two inputs of one project
  cannot use the same variable.
- Each `depends_on` entry must name a declared resource, so a misspelling fails
  during planning. A [service of a plugin](/bootstrap/services.html#plugin-services)
  fails too, because it is applied after Compose projects.

See Docker's references for
[`docker compose`](https://docs.docker.com/reference/cli/docker/compose/),
[`up`](https://docs.docker.com/reference/cli/docker/compose/up/), and
[`down`](https://docs.docker.com/reference/cli/docker/compose/down/).

## See also

- [Bootstrap](/bootstrap.html#how-it-runs) for where Compose projects fall in
  the run order.
- [Linux firewall](/bootstrap/firewall.html), which does not filter ports that
  Docker publishes.
- [Daemons](/daemons.html) for development services that run per project rather
  than per host.
