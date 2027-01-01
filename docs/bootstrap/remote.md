---
description: "Apply your bootstrap configuration to other machines over SSH, from an inventory or from ad-hoc hosts."
socialDescription: "Apply your bootstrap configuration to other machines over SSH."
---

# Remote hosts

`mise bootstrap remote` sends a bootstrap project to other machines over SSH,
stages mise on each one, and runs `mise bootstrap` there. Hosts come from an
inventory in your configuration or from `--host` on the command line.

| Topic                                                              | Section                                                                                                                     |
| ------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------- |
| Hand off a fresh root-only server (`--initial-user`)               | [Hosts that start with only root](/bootstrap/remote-provisioning.html#hosts-that-start-with-only-root)                      |
| Declare hosts, tags, and per-host template values                  | [Inventory](#inventory-configuration) and [Per-host values](#per-host-values)                                               |
| Run across fleets in parallel or in health-checked batches         | [Several hosts](/bootstrap/remote-fleet.html#several-hosts) and [Rolling apply](/bootstrap/remote-fleet.html#rolling-apply) |
| Forward sudo passwords safely across hosts                         | [Sudo](/bootstrap/remote-fleet.html#sudo)                                                                                   |
| Run local commands before/after a run or host                      | [Run commands on this machine around a run](/bootstrap/remote-fleet.html#controller-hooks)                                  |
| Install a config or setup repository on a host (`--adopt`)         | [Adopt a configuration repository on a host](#private-configuration-repositories)                                           |
| Check host reachability, mise version, and drift (`remote status`) | [Check hosts](#remote-status)                                                                                               |
| Run an ad-hoc command across hosts (`remote exec`)                 | [Run a command on hosts](#remote-exec)                                                                                      |
| Let hosts pull signed commits on a timer                           | [Let hosts pull instead](#pull-mode)                                                                                        |
| Share local GitHub credentials during a run                        | [Borrow GitHub access](#borrow-github-access)                                                                               |

## Requirements

- The machine you run from (Linux, macOS, or Windows) needs OpenSSH's `ssh` and
  `tar`.
- Each host needs a POSIX shell plus `cksum`, `mktemp`, `tar`, and `uname`.
  Minimal images may need these installed first.
- Windows hosts, which use native SSH with PowerShell, are not supported.

## First run

Use a project whose bootstrap configuration you have reviewed, and an SSH host
you can already reach. Replace `devbox` with your SSH host or alias:

```sh
ssh devbox uname -s
mise bootstrap remote --host devbox --dry-run
mise bootstrap remote --host devbox
```

`--source <DIR>` picks the project directory to send. It defaults to the current
directory, or to an inventory host's `source`. A remote dry run still connects,
sends the project, stages mise, and inspects the host. It skips only the
bootstrap's changes, so it is not an offline plan.

mise prints one line per step it takes on the host, then everything the host's
`mise bootstrap` prints, including its prompts:

```text
mise bootstrap remote devbox (you@devbox)
mise devbox: uploading /home/you/project/.
mise devbox: staging mise
mise devbox: using mise 2026.11.0 linux-x64 (2026-11-20)
mise devbox: running mise bootstrap
```

Add `-v` (or set `MISE_VERBOSE=1`) to also see each internal `ssh` command mise
runs. When one of them fails, the error names the command and what it printed.

::: warning The host does not keep mise
By default, mise runs from a temporary staging directory and removes it
afterwards. The host keeps the tools it installed under `~/.local/share/mise`,
but not mise itself. Add `--install-mise` if the configuration writes shell
activation, runs user services, or should run again on the host. See
[Keep mise on the host](/bootstrap/remote-provisioning.html#leaving-mise-installed-on-the-host).
:::

Check what the project sends before you send a repository that holds local
secrets or generated data; see [What gets sent](#what-gets-sent).

## Provision a remote host

Connect to a fresh server as root, hand off to a regular account and choose how to install mise on the host. See [Provision a remote host](/bootstrap/remote-provisioning.html).

## Inventory {#inventory-configuration}

Declare hosts under `[bootstrap.remote.hosts]` so you can select them by name or
tag:

```toml
[bootstrap.remote]
source = "."
exclude = [".env.local", "artifacts"]
mise_env = ["linux", "server"]

[bootstrap.remote.hosts.cache]
host = "cache.example.com"
user = "ubuntu"
tags = ["cache", "production"]
mise_env = ["linux", "cache"]
```

| Key                 | Set in                         | Meaning                                                                     |
| ------------------- | ------------------------------ | --------------------------------------------------------------------------- |
| `host`              | A host                         | SSH host name or alias (required)                                           |
| `user`              | A host                         | SSH user                                                                    |
| `port`              | A host                         | SSH port                                                                    |
| `identity_file`     | A host                         | SSH private key                                                             |
| `ssh_config`        | `[bootstrap.remote]` or a host | OpenSSH config file to use; see [Use your own SSH config file](#ssh-config) |
| `ssh_options`       | A host                         | OpenSSH `-o` options, such as `ServerAliveInterval=30`                      |
| `tags`              | A host                         | Labels that `--tag` selects                                                 |
| `vars`              | `[bootstrap.remote]` or a host | Values for the host's templates; see [Per-host values](#per-host-values)    |
| `source`            | `[bootstrap.remote]` or a host | Local project directory to send                                             |
| `exclude`           | `[bootstrap.remote]` or a host | Patterns to leave out of what is sent                                       |
| `copy_link`         | `[bootstrap.remote]` or a host | Symbolic links to send as their targets                                     |
| `copy_links`        | `[bootstrap.remote]` or a host | Send every symbolic link as its target                                      |
| `mise_env`          | `[bootstrap.remote]` or a host | [Config environments](/configuration/environments.html) to load on the host |
| `install_mise`      | `[bootstrap.remote]` or a host | Keep mise on the host: `true`, `false`, or an executable path               |
| `mise_bin`          | A host                         | Local mise executable to upload                                             |
| `remote_mise`       | A host                         | A mise already installed on the host                                        |
| `bootstrap_command` | A host                         | Shell command that installs mise on the host                                |
| `forward`           | `[bootstrap.remote]`           | Secret inputs to resolve on this machine and forward                        |

These rules decide each host's final settings:

- Relative `source`, `identity_file`, `ssh_config`, and `mise_bin` paths resolve
  from the config file that declares them.
- Top-level `source`, `ssh_config`, `mise_env`, `install_mise`, `copy_link`, and
  `copy_links` are defaults for the hosts declared in the same config file. A host's own
  value replaces the default, except `copy_link`, which adds to it.
  `install_mise = false` opts one host out of a default.
- Top-level `vars` are defaults for the hosts declared in the same config
  file. A host's `vars` replace them key by key.
- Top-level `exclude` patterns from every loaded config file apply to every
  host, including `--host` targets, so a project can add secret patterns to an
  inventory that lives in global config. A host's `exclude` adds to them.
- When two config files declare the same host name, the more local one wins.
- `mise_env` is passed to the host's `mise bootstrap` as `MISE_ENV`.
  `--remote-env <ENV>` replaces it for every selected host. When neither is
  set, mise clears any inherited `MISE_ENV`, `MISE_PROFILE`, and
  `MISE_ENVIRONMENT` on the host and the host's own
  [miserc](/configuration/environments.html) chooses the environments. An
  explicit `mise_env = []` selects no environments instead.
- For [Git-backed conf.d folders](/bootstrap/modules.html#git-folders), enable
  experimental features on both ends. The controller reads the source's
  static miserc files and exports only the folders selected for each host.
  The target reports its active environments, including platform names.
  Its global environment sets take precedence over project sets. If this
  would add a role the controller did not select, name the role explicitly
  in `mise_env` or `--remote-env` before sending its folders. Tera comments
  are fine in files that select environments. If a file uses expressions
  or control flow, the controller cannot determine which selections it
  overrides. Name the roles directly instead of using a set from that file
  or an earlier one. Keep Git declarations in plain TOML. The controller
  sends the selected files and revisions without the Git checkout or its
  credentials. Repeat runs reuse matching snapshots on the target without
  fetching them again. Pass `--update` to refresh selected folders.
  When sending a project, an excluded miserc file contributes no folders.
  If an exclusion matches part of a selected Git folder, mise stops before
  sending the folder. `--adopt` sends the complete Git bundle. Project
  exclusions do not apply to that bundle or its Git folders. If the bundle
  leaves the account's `miserc.local.toml` in place, the host fetches its
  personal folders with its own Git credentials.
  With `--initial-user`, enable experimental features for both the initial
  account and the inventory user so the account and authorized key steps
  can use those folders. The target account handles its own global sources
  separately when you send a project.
- mise checks only the hosts you select, and it checks all of them, with
  command-line overrides applied, before it opens any connection. A stale entry
  you did not select does not block a run, and an invalid selected one cannot
  cause a partial run.

The `mise bootstrap` that runs on a host ignores `[bootstrap.remote]`, so a host
never bootstraps other hosts.

## Per-host values

Bootstrap templates on a host can read the inventory entry the run was started
for as <code v-pre>{{ bootstrap.host }}</code>, so one configuration can differ
per machine where it must. Here two Mac minis log in as different users, and the
SSH daemon allows only that user:

```toml
[bootstrap.remote.hosts.mini-1]
host = "mini-1.lan"
user = "admin"
tags = ["ci"]

[bootstrap.remote.hosts.mini-2]
host = "mini-2.lan"
user = "jdx"
tags = ["ci"]
vars = { ssh_port = 2222 }

[bootstrap.files."/etc/ssh/sshd_config.d/100-ci.conf"]
template = true
mode = "0644"
owner = "root"
content = """
AllowUsers {{ bootstrap.host.user }}
{% if bootstrap.host.vars.ssh_port is defined %}Port {{ bootstrap.host.vars.ssh_port }}
{% endif %}"""
```

| Value                                                     | On a remote host                                | On a local `mise bootstrap` |
| --------------------------------------------------------- | ----------------------------------------------- | --------------------------- |
| <code v-pre>{{ bootstrap.host.name }}</code>              | The inventory name, or the `--host` destination | This machine's hostname     |
| <code v-pre>{{ bootstrap.host.host }}</code>              | The inventory `host`                            | This machine's hostname     |
| <code v-pre>{{ bootstrap.host.hostname }}</code>          | The host's own hostname                         | This machine's hostname     |
| <code v-pre>{{ bootstrap.host.user }}</code>              | The inventory `user`, or the user mise runs as  | The user mise runs as       |
| <code v-pre>{{ bootstrap.host.port }}</code>              | The SSH port, when one is set                   | Not set                     |
| <code v-pre>{{ bootstrap.host.tags }}</code>              | The inventory `tags`                            | An empty list               |
| <code v-pre>{{ bootstrap.host.vars.&lt;name&gt; }}</code> | The host's `vars` over the top-level `vars`     | Not set                     |
| <code v-pre>{{ bootstrap.host.remote }}</code>            | `true`                                          | `false`                     |

A `--port` on the command line replaces the inventory port here too, and a
`--host` destination has no tags or `vars`. `vars` can hold any TOML value. A template that reads a var the host lacks fails to
render, so a configuration that also runs locally, or on hosts without that
var, should test it with `is defined` or give a `default(value=...)`.

`bootstrap.host` works in every [bootstrap template](/bootstrap.html#templates):
file content with `template = true`, hooks, units, agents, Compose projects,
repository paths, dotfile templates, and the
[hostname](/bootstrap/host.html#templates), so each host can be named after its
inventory entry. Dotfiles built into
[OCI image](/dev-tools/mise-oci.html) layers are the exception: an image runs on machines
other than the one that builds it, so it has no `bootstrap.host`. The
`mise bootstrap` on the host also
receives the entry as JSON in the `MISE_BOOTSTRAP_HOST` environment variable,
so hooks and the `bootstrap` task can read it from the environment, for example
with `jq -r .user`.

To declare a different number of the same entries per host, such as one CI
runner per slot, take the count from `vars` in a
[`[bootstrap.repeat]`](/bootstrap/repeat.html) block.

mise sends the entry to the host as one quoted word of the remote command, so
the host's shell never interprets a value. The values are not secret: they are
visible in the host's process list while the bootstrap runs. Use
[secret inputs](/bootstrap/secrets.html) for credentials.

## Select hosts {#selecting-hosts}

A bare `mise bootstrap remote` selects nothing, so a mistyped command cannot
reach every server in an inventory. Name the hosts you want:

```sh
# one or more inventory hosts by name
mise bootstrap remote cache

# every inventory host, or the hosts with any of these tags
mise bootstrap remote --all
mise bootstrap remote --tag cache --tag canary

# a server that is not in the inventory
mise bootstrap remote --host ubuntu@cache.example.com \
  --identity-file ~/.ssh/mise-cache \
  --source ./infra/mise-cache
```

You can combine these. Hosts start in this order: named hosts first, in
command-line order, then the other hosts that `--all` or `--tag` select, in
inventory order, then `--host` destinations in command-line order.
[Several hosts](/bootstrap/remote-fleet.html#several-hosts) describes running them in parallel, stopping
after failures, and sudo across hosts.

Command-line options apply to every selected host. `--port`, `-i`, and `-F`
replace the host's inventory value. `--ssh-option` adds to the host's `ssh_options` and
is passed after them; OpenSSH uses the first value it gets for an option, so it
cannot replace an option the inventory already sets.

| Option                    | Effect                                                                      |
| ------------------------- | --------------------------------------------------------------------------- |
| `--port <PORT>`           | SSH port                                                                    |
| `-i`, `--identity-file`   | SSH private key                                                             |
| `-F`, `--ssh-config`      | OpenSSH config file to read instead of `~/.ssh/config`                      |
| `--ssh-option <OPTION>`   | One OpenSSH `-o` option, such as `ProxyJump=bastion`; repeat for more       |
| `--connect-timeout <SEC>` | OpenSSH `ConnectTimeout` for every connection, 10 seconds unless you set it |

mise passes its own `ConnectTimeout` before any of these options, so a
`ConnectTimeout` in `--ssh-option` or `ssh_options` has no effect; use
`--connect-timeout` instead.

mise also reads your normal `~/.ssh/config` and keeps OpenSSH's host-key checks.

### Use your own SSH config file {#ssh-config}

If a project keeps its hosts in an SSH config file of its own, set `ssh_config`
so mise and plain `ssh -F ssh_config` read the same file. A host then needs only
its alias, and the user, port, key, and jump host stay in that file:

```ssh-config
# ssh_config
Host cache
  HostName cache.example.com
  User ubuntu
  Port 2222
  IdentityFile ~/.ssh/mise-cache
```

```toml
[bootstrap.remote]
ssh_config = "ssh_config"

[bootstrap.remote.hosts.cache]
host = "cache"
tags = ["production"]
```

mise passes the file to OpenSSH with `-F`, so OpenSSH does not read
`~/.ssh/config` or the system-wide `/etc/ssh/ssh_config`. To keep your own
settings too, add `Include ~/.ssh/config` to the file.

A host's own `ssh_config` replaces the top-level one, and `-F` replaces both.
`--host` destinations, and [`mise run --on`](/tasks/remote-execution.html) with a
destination that is not in the inventory, use the top-level `ssh_config` of the
most local config file that sets it, so `mise bootstrap remote --host cache`
works without an inventory entry.

mise reads `user` and `port` for
[per-host template values](#per-host-values) from `mise.toml`, not from the SSH
config file.

## Roll out to several hosts

Select hosts from your inventory, forward sudo credentials and roll out changes in batches with health checks. See [Roll out to several hosts](/bootstrap/remote-fleet.html).

## What gets sent

mise archives the source directory and sends it to each host, leaving out
`.git`, `target`, and `node_modules`. Add `exclude` entries or `--exclude`
flags for local secrets and generated files. `--keep-staging` keeps the staging
directory on the host for debugging and prints its path.

mise refuses a source that is your home directory or `/`, and stops when the
source holds more than 512 MiB or 100,000 files after the excludes apply, naming
the largest entries so you can exclude them or pick a narrower `--source`. Pass
`--yes` to send such a directory anyway.

When you run from a Mac, extended attributes are not sent, so a file reaches
the host without the quarantine flag or anything else macOS attached to it.

Symbolic links are sent as links. To send a link's target instead, list the
link, relative to the source, in `copy_link` or pass `--copy-link <PATH>`. A
directory link becomes a real directory while links inside it stay links, so
you can share selected modules or playbooks without changing other links. A
host's `copy_link` entries add to the top-level list, and command-line entries
add to both.

`copy_links = true` or `--copy-links` replaces every link with its target, like
`rsync --copy-links`. That can pull in large vendored, generated, or dependency
trees, and files from outside the source directory. It also makes mise ignore
`copy_link`.

## Options and secrets {#bootstrap-controls-and-secrets}

Remote runs accept the same `--dry-run`, `--yes`, `--update`, `--only`,
`--skip`, `--force-dotfiles`, and `--prompt-secrets` options as
[`mise bootstrap`](/bootstrap.html#choose-what-runs), plus `--remote-env` to
choose config environments on the host:

```sh
mise bootstrap remote cache --dry-run
mise bootstrap remote cache --yes --update
mise bootstrap remote cache --only packages,files,services,compose
mise bootstrap remote cache --skip tools,task
mise bootstrap remote cache --force-dotfiles
mise bootstrap remote cache --prompt-secrets
mise bootstrap remote cache --remote-env linux,server
```

mise does not copy your local environment to the host. A local `-E` only
changes which local config files mise reads; the host loads the environments in
`mise_env` or `--remote-env`, or the host's own miserc `env` when neither is
set. [Secret inputs](/bootstrap/secrets.html) set on
this machine are not available there either, unless
[`[bootstrap.remote.forward]`](/bootstrap/secrets.html#forward-to-remote-hosts)
forwards them: mise then resolves them here, from the environment or a local
command such as `gh api ...`, and passes them to the host's bootstrap without
putting them on a command line. Otherwise use `--prompt-secrets` for an
attended run, or make the values available on the host.

## Check hosts {#remote-status}

`mise bootstrap remote status` checks inventory hosts without changing them.
For each host it shows whether SSH connects, the host's mise version next to
yours, the host's [last-applied record](/bootstrap.html#last-applied), and
whether the host has drifted from the config:

```sh
mise bootstrap remote status                 # every inventory host
mise bootstrap remote status --tag mac-ci
mise bootstrap remote status mac2 --json
```

<!-- cli: skip -->

```text
Host  SSH  mise                         Last applied                Drift
mac1  ok   2026.11.4 (local 2026.11.5)  bfb7b1f 2h ago by me@laptop  2 pending (package 1, service 1)
mac2  ok   2026.11.5                    bfb7b1f 2h ago by me@laptop  clean; unknown: file 1 (needs sudo)
```

The drift column comes from `mise bootstrap plan` run on the host against the
source you would send, so it covers what [the plan](/bootstrap.html#plan-declarative-resources)
covers: accounts, packages, files and directories, services, the firewall,
Compose projects, and repositories. An
[`on_change` command](/bootstrap/files.html#run-a-command-after-a-change) that
is due, such as one that failed in the last run, counts as pending. Dotfiles, tools, and the other parts the plan
does not cover are not checked. Like a run, `status` uploads the source and
stages mise in a temporary directory on each host, then removes it. It checks
each source first, as a run without `--yes` does, and refuses a source such as
your home directory or one over the size limit.

`status` never asks for a password. SSH runs with `BatchMode=yes`, and the plan
runs with `--unprivileged`: a file, directory, or firewall that only root can
inspect shows `unknown (needs sudo)`, unless `sudo -n` works on the host. Hosts
are checked four at a time; change that with `--jobs`.

It exits with status 1 when a host is unreachable, cannot be checked, or has
pending changes, so a scheduled job can alert on it. A host whose only
problem is `unknown` resources does not fail. Pass `--no-fail` to exit 0
whatever the hosts report; an error before any host is checked, such as `ssh`
or `tar` missing on this machine, still fails. A host that takes longer than
`--timeout` seconds (default 600) is reported as failed.

## Adopt a configuration repository on a host {#private-configuration-repositories}

`--adopt` installs a configuration repository on each host instead of sending a
project. It accepts the same two kinds of repository as
[local adoption](/bootstrap/from-repository.html):

```sh
mise bootstrap remote --host devbox --install-mise --adopt you/mise-config
```

`OWNER/REPO` expands to `https://github.com/OWNER/REPO.git`. HTTPS and SSH URLs,
and local paths on this machine, work too. Write a relative path as
`./OWNER/REPO`: mise refuses a bare `OWNER/REPO` that also exists in the current
directory.

Other transports and custom Git helpers are rejected, and clones do not follow
HTTP redirects, so use the repository's canonical URL. `--adopt` cannot be
combined with `--source`, `--copy-link`, `--copy-links`, or `--exclude`. Hosts
still come from `--host` or the inventory, never from the adopted repository's
inventory.

mise fetches the repository once on this machine, with this machine's Git
credentials, pins that commit for every selected host, and sends it to each one
as a Git bundle over SSH. It does not change this machine's global config or
copy its Git configuration, and a private repository needs no extra flags. Add
`--install-mise` when the host does not have mise yet.

You do not need the [GitHub relay](/bootstrap/github-relay.html) for this
transfer. Add `--github-relay-read-only --github-relay-repo OWNER/REPO` only
when the bootstrap that follows needs other private GitHub content, such as a
private `[bootstrap.repos]` entry or a private release, and repeat
`--github-relay-repo` for each repository.

### Global configuration

A repository of global mise config becomes a checkout in the host's global
config directory, with the original credential-free origin, branch, and
upstream. The checkout stays after the run. On the host:

- An existing checkout with the same origin is reused, and `--update`
  fast-forwards it. Until then, mise reuses installed Git folders from the
  retained checkout and skips new sources declared only in the latest bundle.
- Uncommitted changes, a different origin, conflicting files, or repository
  files ending in `.local.toml` stop the run for you to fix.
- A non-empty directory that is not a Git checkout can be adopted after you
  confirm, and its existing files and local overrides are kept.

With `--dry-run`, mise does everything except change the host: it fetches,
connects, stages, runs every check, and reports whether it would clone,
fast-forward, or adopt, with the number of new files. If the host already has a
global config, the bootstrap that follows is previewed too.

### Setup repository

For a setup repository, one connected with `mise dot origin set`, the host
restores your tracked files instead of checking the repository out, then records
the origin. Track the mise config and template sources the bootstrap needs on
your first machine; a file that is only referenced is not included. If that
config declares the history watcher, bootstrap installs it like any other user
service. If a file already on the host differs, setup stops before bootstrap
runs.

```sh
mise bootstrap remote --host devbox --install-mise --adopt you/setup --dry-run
```

With `--dry-run`, the host shows the files it would write and any held for a
decision, and records nothing. A setup preview can stage decrypted tracked
configuration, so treat a directory kept with `--keep-staging` as sensitive.

If setup succeeds but the host cannot reach the repository on its own
afterwards, the bootstrap says so. Give the host its own credentials for
ongoing synchronization, for example by running `gh auth login` and
`gh auth setup-git` there, or by setting an SSH URL with
`mise dot origin set`.

## Let hosts pull instead {#pull-mode}

`mise bootstrap remote` applies a configuration when you run it, from a
terminal where you can answer sudo. To keep a fleet converged without anyone
at a terminal, set each host up once with
[pull mode](/bootstrap/pull.html). A root service on the host then fetches
the configuration repository on a timer and applies each new commit that an
allowed SSH key signed. Once the host has a root-owned mise and the allowed
signers file, the setup is one command over SSH:

```sh
ssh -t devbox sudo /usr/local/libexec/mise bootstrap pull install \
  --repo https://github.com/example/fleet.git \
  --allowed-signers /etc/mise/allowed_signers
```

## Borrow GitHub access

`mise bootstrap remote` accepts the same `--github-relay-*` flags as
[`mise ssh`](/cli/ssh.html), which let Git and mise on the host read private
GitHub repositories with this machine's credentials for the length of the run.
See [GitHub relay](/bootstrap/github-relay.html).

## Run a command on hosts {#remote-exec}

`mise bootstrap remote exec` runs one command on inventory hosts without
bootstrapping them. It selects hosts and connects the same way as
`mise bootstrap remote`: by name, `--tag`, `--all`, or `--host`, with each host's
`user`, `port`, `identity_file`, `ssh_config`, and `ssh_options`, and the
`--port`, `-i`, `-F`, `--ssh-option`, and `--connect-timeout` overrides. Nothing
is uploaded, and the host does not need mise.

```sh
# one host
mise bootstrap remote exec mac1 -- uptime

# every host tagged mac-ci, through sudo
mise bootstrap remote exec --tag mac-ci --sudo -- \
  launchctl print system/dev.mise.ci.actions-runner

# a terminal on the host, so sudo can ask for a password
mise bootstrap remote exec mac1 --sudo -t -- softwareupdate --install --all

# a secret on stdin, never in the command line
gh auth token | mise bootstrap remote exec mac1 -- \
  sh -c 'umask 077; rm -f ~/.runner-token; cat > ~/.runner-token'
```

The command goes after `--`. mise quotes each word for the remote POSIX shell,
so an argument with spaces, quotes, or `$` arrives exactly as given; for pipes,
redirection, or variables expanded on the host, run `sh -c '...'` yourself.
`--sudo` runs the command as `sudo -- <command>`.

Without `-t`, sudo cannot prompt for a password, and in an unattended run mise
sets `BatchMode=yes` as it does for a bootstrap, so a prompt fails instead of
waiting. `--parallel` with several hosts sets it too, so their SSH passphrase
and host-key prompts cannot fight over one terminal. `-t` asks OpenSSH for a terminal (`-tt`) when stderr is a terminal.

Hosts run one after another, in the order described in
[Select hosts](#selecting-hosts). `--parallel` runs them all at once; it cannot be
combined with `-t`. With one host, stdin, stdout, and stderr go straight to it,
and mise exits with the command's exit status. With more than one:

- each line of output starts with the host's name, unless `-t` is given;
- piped stdin is read once and sent to every host. With `--parallel`, it is
  read only as fast as the slowest running host takes it. mise keeps it in a
  temporary file for hosts that start later, up to 1 GiB; a larger input fails
  the run, so send it to one host at a time. Stdin from a terminal
  goes to each host in turn when they run one after another, and to none of
  them with `--parallel`;
- every host runs even after one fails, then mise lists each host's exit status
  and exits with status 1 if any failed. Status 255 usually means SSH itself
  failed, for example because the host was unreachable.
- if the input could not be kept or replayed, the hosts may have received only
  part of it, so mise reports that and fails, after listing each host's status.

`exec` is a subcommand name, so `mise bootstrap remote exec` never bootstraps
an inventory host named `exec`.

```text
$ mise bootstrap remote exec --tag mac-ci -- sw_vers -productVersion
mac1 | 15.1
mac2 | 15.1
```

## How a remote run works {#transport-and-staging}

For each host, mise:

1. Opens an OpenSSH connection with your normal SSH config and host-key policy.
2. Creates a private `/tmp/mise-bootstrap.*` staging directory with `mktemp`.
3. Archives the source directory locally and extracts it into the staging
   directory, or sends the repository bundle for `--adopt`.
4. Provides mise, [staged or installed](/bootstrap/remote-provisioning.html#provisioning-mise-itself).
5. Sends any [forwarded secrets](/bootstrap/secrets.html#forward-to-remote-hosts)
   into a private file in the staging directory, which is read and removed
   before mise starts (not in a dry run).
6. Runs `mise bootstrap` from the staged project or the adopted configuration.
   From the staged project, config search stops at the staging directory, so
   a `mise.toml` that another user left in the target's `/tmp` is not loaded.
   Hooks and tasks start in the staged project, which only the SSH user can
   read; see [Run commands as another account](#run-commands-as-another-account).
   With `--adopt`, a real run starts them in the host's global configuration
   directory instead.
7. Removes the staging directory, even after a failed bootstrap, unless you
   pass `--keep-staging`.

The remote `mise bootstrap` also receives the source's Git commit and your
`user@host`, which it keeps in its
[last-applied record](/bootstrap.html#last-applied). For a local source it also
receives whether the checkout had uncommitted changes; with `--adopt` it gets
the adopted revision, without a dirty flag. Nothing else about this machine is
sent.

On Unix, every command for one host shares one OpenSSH control connection. When
nobody is at the terminal, mise sets `BatchMode=yes`, so a password prompt fails
instead of hanging. In an attended terminal, the bootstrap of a single host, or
of each host of a sequential run without sudo options, gets a TTY, so SSH,
sudo, confirmation, and `--prompt-secrets` prompts work; see
[Several hosts](/bootstrap/remote-fleet.html#several-hosts) for the other cases. mise never relaxes
OpenSSH's host-key checks.

A Mac can idle to sleep and drop off the network during a long step, above all
a MacBook on battery. While mise runs on a macOS host, dry runs included, it
keeps the host awake with `caffeinate -i -s` in a second session, which ends
with the run. If the connection breaks instead, it ends within two minutes. This
only holds off idle sleep: mise cannot wake a Mac that is already asleep, and a
MacBook still sleeps when you close its lid.

### Run commands as another account

The staging directory is private to the SSH user (mode `0700`). Without
`--adopt`, hooks and the `bootstrap` task start in the staged project inside
it. With `--adopt`, a real run starts them in the host's global configuration
directory, which is usually private to the SSH user as well. A command that a
hook or task runs as another account, such as `sudo -u mise-ci ...`, starts in
a directory that account cannot read. Many programs fail there. On macOS,
`rustup-init` stops with:

```text
error: Unable to proceed. Could not locate working directory.: Permission denied (os error 13)
```

Change to a directory the other account can read before switching. In a hook,
`cd` first:

```toml
[bootstrap.hooks.post-tools]
run = "cd / && sudo -u mise-ci -H rustup-init -y"
```

A task can set [`dir`](/tasks/task-configuration.html#dir) instead:

```toml
[tasks.bootstrap]
dir = "/"
run = "sudo -u mise-ci -H rustup-init -y"
```

A command that needs files from the project, such as a script the task runs,
cannot read them as the other account either. Copy what it needs to a place
that account can read, or run it as the SSH user.

mise keeps the staging directory private on purpose. It sits in the host's
shared `/tmp` and holds the staged configuration, the files it uses, a setup
preview that can hold decrypted configuration, and whatever hooks and tasks
write into the project while they run. Opening it to other accounts would
open all of that to every account on the host, not only the one a command
switches to. `--exclude` keeps files out of the archive, but it cannot cover
what the bootstrap writes there.
