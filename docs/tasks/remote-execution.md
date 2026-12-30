---
description: "Run a task's commands on another machine over SSH with mise run --on, and get its output and declared outputs back."
socialDescription: "Run a task on another machine over SSH and get its outputs back."
---

# Remote task execution <Badge type="warning" text="experimental" />

`mise run --on <host>` runs a task's commands on another machine over SSH. mise
sends the files the task declares as `sources`, runs the task there with the
project's tools, prints its output on your terminal, and brings its declared
`outputs` back into your working tree. Use it to run a build or a test suite on
a larger machine without committing or copying anything by hand.

::: warning Experimental
Remote task execution requires `experimental = true`. It runs tasks on one host
that you name; it does not yet schedule tasks across several machines.
:::

## First run

Give the task `sources`, and `outputs` if it writes files you want back:

```toml
[settings]
experimental = true

[tools]
node = "24"

[tasks.build]
run = ["npm ci", "npm run build"]
sources = ["package.json", "package-lock.json", "index.html", "src/**"]
outputs = ["dist"]
```

Then name a host you can already reach with `ssh`:

```sh
mise run --on devbox build
```

```text
[build] $ mise run build (on devbox)
mise devbox: staging mise
mise devbox: using mise 2026.12.8 linux-x64 (2026-12-10)
> build
> vite build
```

`dist` is now in your working tree. The task's exit status is the status of
`mise run`, so a task that fails on the host fails the run here.

## Requirements

- The machine you run from needs Linux or macOS and OpenSSH's `ssh`.
- The host needs a POSIX shell with `cksum`, `mktemp`, `tar` and `uname`.
  Windows hosts are not supported.
- Every task of the run, including the dependencies that run, declares
  [`sources`](/tasks/incremental-builds.html#sources). mise sends nothing a task
  does not declare, so a task without `sources` is refused before anything
  connects:

  ```text
  task test cannot run with --on: it declares no `sources`, so mise cannot tell which files to send; declare the files it reads
  ```

If the project selects its [flake's development shell](/dev-tools/backends/nix.html#project-flake)
with `[flake]`, the host prepares that shell too, from the files it gets. Add
`flake.nix`, `flake.lock` and the files they read to the `sources` of a task that
needs the shell. Pass `--no-flake` to run without it. Your machine does not
prepare the shell for such a run: `skip_if`, `confirm` and `cache.command_inputs`
run without its tools, and a result that your machine stored in the
[artifact cache](#freshness-and-the-artifact-cache) is not used.

mise also refuses, before it connects:

- a task with `raw = true` or `interactive = true`, and `--raw`: a task on a
  host gets no terminal;
- a task that receives [`secrets`](/tasks/task-configuration.html#secrets), and
  `--secrets`;
- a task with a `run` entry that starts other tasks or parallel scripts
  (`{ task = ... }`, `{ tasks = [...] }`, `{ parallel = [...] }`); make those
  tasks [dependencies](#dependencies) instead;
- a task with a [`matrix`](/tasks/task-configuration.html#matrix): the host
  would run every combination where your machine runs one;
- a task that requires [`daemons`](/tasks/dependency-order.html#daemons):
  mise would start them on your machine, not on the host;
- a global task, a task whose directory or sources lie outside the project,
  also when a linked directory of the project leads there, and tasks from two
  unrelated projects in one run;
- a dependency that the task depending on it gives environment variables
  (`depends = ["MODE=release build"]`): the host loads `build` by its name and
  would not see them;
- the `--allow-*` and `--deny-*` sandbox flags, `--shell`, `--tool`, and a flake
  shell selected with `--flake` or `MISE_FLAKE`.

`--dry-run` prints the tasks as it does without `--on` and connects to nothing.

## Choose a host

`--on` takes the name of a host in the
[`[bootstrap.remote.hosts]` inventory](/bootstrap/remote.html#inventory-configuration),
or else an SSH destination such as `devbox` or `ci@build.example.com`:

```toml
[bootstrap.remote.hosts.build-box]
host = "build.example.com"
user = "ci"
identity_file = "~/.ssh/build-box"
install_mise = true
```

```sh
mise run --on build-box test
```

An inventory host uses its `user`, `port`, `identity_file`, `ssh_config` and
`ssh_options`. mise also reads your `~/.ssh/config`, or the file
[`ssh_config`](/bootstrap/remote.html#ssh-config) names instead, and keeps
OpenSSH's host-key checks.

mise gets onto the host the way it does for
[`mise bootstrap remote`](/bootstrap/remote-provisioning.html#provisioning-mise-itself): by
default it uploads the mise you are running, or downloads the same version's
official release when the host has another platform, into the temporary
directory of the run. An inventory host can set `mise_bin`, `remote_mise`,
`bootstrap_command` or `install_mise` instead. With `install_mise = true`, mise
stays on the host and is not uploaded again while the version matches. A
`remote_mise` that is a path in the project, such as `./bin/mise`, is refused:
mise is looked for on the host before the project's files are there.

## What is sent, and what comes back

For each task that runs, mise sends:

- the files the task's `sources` select, with the script of a
  [file task](/tasks/file-tasks.html). A symbolic link to a file is sent as a
  link, along with the file in the project it leads to; an absolute link into
  the project becomes a relative one, so it leads to the same file on the host.
  A link to a file outside the project is sent alone. `sources` select files,
  here as for [freshness](/tasks/incremental-builds.html#sources): a link to a
  directory, or one that leads nowhere, is not sent for being named in them.
  Select the files the task reads beneath a linked directory instead;
- the project's config files that mise loaded, and the
  [`mise.lock`](/dev-tools/mise-lock.html) next to each, with the dependency
  graphs it pins npm and pipx tools with (`.mise/locks/`). A graph that holds a
  URL with credentials in it, as an older mise could store, stops the run before
  it is sent; `mise lock` stores it again without them;
- the declared `outputs` of the tasks it depends on directly, as they are in
  your working tree, without what those tasks exclude with a `!` pattern.

Nothing else leaves your machine: no other project files, no `.git`, no global
config, and nothing of your shell's environment except the variables described
under [Environment and secrets](#environment-and-secrets). A file that the task
reads but does not declare is missing on the host, so the task fails there.
List it in `sources`, or share it through
[`task_config.global_inputs`](/tasks/caching.html#inputs-shared-by-every-task).

Nothing in `.git` is sent, even when a source, a symlink or an output leads into
it. The same goes for the directory a `.git` file names, as with
`git init --separate-git-dir`. A symlink that points there is sent as a link,
without the file it points to.

The files go to a directory that `mktemp` creates under the host's `/tmp`,
readable by the SSH user alone. mise removes it when the run ends, whether the
tasks pass or fail. The tasks of one run share it, so a later task also finds
what an earlier one left there, such as a `node_modules` or `target` directory.
A file is sent once per run unless it changes, and one that mise sent and that
is gone from your machine when a later task starts is removed there. What the
host's mise records
about a run, such as task history, is kept in that directory and removed with
it. Only the tools it installs and its download cache stay on the host.

When a task succeeds, mise replaces the task's declared `outputs` in your
working tree with the ones on the host. An output the task did not produce there
is removed here; what the task excludes from its outputs with a `!` pattern
stays as it is on your machine. A file the task writes without declaring it stays on the host
and is removed with the directory. `outputs = []` and a task with `sources` but
no `outputs` bring back nothing but the output and the exit status.

## Dependencies

mise resolves the task graph on your machine as usual, and every task that has
to run runs on the host. A dependency that is
[up to date](/tasks/caching.html#what-makes-a-task-stale), or restored from the
[artifact cache](/tasks/caching.html#enable-artifact-caching), does not run
anywhere; mise sends its outputs to the host when a task that depends on it
runs there.

```toml
[tasks.build]
run = "cargo build --release"
sources = ["Cargo.toml", "Cargo.lock", "src/**"]
outputs = ["target/release/app"]

[tasks.smoke]
depends = ["build"]
run = "./target/release/app --self-test"
sources = ["tests/smoke/**"]
outputs = []
```

`mise run --on devbox smoke` builds on the host, brings `target/release/app`
back, and runs the smoke test on the host. `--jobs` applies as usual: tasks that
can run at the same time do so over the same SSH connection.

A task sees the outputs of its direct dependencies. To read a file that a
dependency of a dependency wrote, list it in `sources`.

The tasks of one run share the directory on the host, as they share the project
on your machine. What a task changes or deletes there is what the later tasks of
the run find, and only its declared `outputs` come back.

## Tools and `[deps]`

The mise on the host reads the config files that were sent and installs the
task's tools before the task runs, as `mise run` does on your machine. With a
[lockfile](/dev-tools/mise-lock.html), the host installs the versions you have
locked. Tools stay in the SSH user's mise data directory on the host, so a later
run finds them installed.

Tools from your global config are not available on the host; declare what a task
needs in the project's config. The host's own global config and settings, and
the environment of its non-interactive SSH shell, apply there.

[`[deps]` providers](/dev-tools/deps.html) with `auto = true` run on the host
before the task, from the files that were sent. A provider needs its manifest
and lockfile there, so list them in the task's `sources`. `--no-deps` skips the
providers on both machines.

mise still installs the project's tools on your machine first, because
`skip_if`, `confirm` and
[`cache.command_inputs`](/tasks/caching.html#command-inputs) run there. Pass
`--skip-tools` if none of these need the tools.

## Environment and secrets

The host's mise builds the task's environment from the config files that were
sent: `[env]`, the task's own `env`, and `[vars]`. Templates in them are
rendered on the host, so <code v-pre>{{ env.HOME }}</code> is the SSH user's home
directory.

- Your shell's environment is not sent. The exception is a variable the task
  names in [`cache.env`](/tasks/caching.html#environment-variables-and-cache-keys),
  to which `task_config.global_env` adds its names for a task that has a `cache`
  table: it decides the task's result, so the host gets your value for it, or
  has it unset when it is unset here. The values travel in
  a file that only the SSH user can read and that is removed before the task
  starts. They are never part of a command line.
- A file that `[env]` loads, such as `_.file = ".env"`, is on the host only when
  the task lists it in `sources`.
- `pass_through_env` variables are not sent.
- Secrets are not sent. A task with `secrets` is refused, and so is
  `--secrets`. A value that `[env]` reads from a secret provider is read on the
  host, with whatever credentials the host has.
- The [config environments](/configuration/environments.html) you selected with
  `-E` or `MISE_ENV` are selected on the host too.

`skip_if` and `confirm` are checked on your machine before the task is sent.

## Freshness and the artifact cache

Remote execution changes where a task's commands run, not how mise decides
whether to run them. Before a task is sent, mise checks its
[freshness](/tasks/caching.html#skip-up-to-date-tasks) and, for a task with
`cache = { enabled = true }`, the [artifact cache](/tasks/caching.html), on
your machine. A task that is up to date or has a cache entry is skipped or
restored without a connection.

After a task ran on the host and its outputs are back, mise records the task as
up to date, as it does after a local run. It does not store the result in the
artifact cache: the cache key holds what your machine resolved (its platform,
the values your config renders to), and the outputs are what the host made of
its own. A later run without `--on` therefore runs a cached task on your machine
once, and stores that:

```sh
mise run --on devbox build   # runs on devbox
rm -rf dist
mise run build               # runs here, and stores the result
rm -rf dist
mise run --on devbox build   # restored outputs from cache 7ede…, no connection
```

### A host on another platform

When the host has another operating system or architecture than your machine,
mise warns once per run:

```text
mise WARN  remote host 'devbox' is linux-x86_64, not this machine's macos-aarch64: what the tasks build there is for that platform
```

The outputs still come back, and they are the host's: a binary built on a Linux
host is a Linux binary in your working tree. The task counts as up to date
afterwards, since its outputs are newer than its sources; run it with `--force`
to build it for your own machine.

## Output, timeouts and Ctrl-C

The task's stdout and stderr arrive as it prints them and go through the
[output style](/tasks/running-tasks.html#output) of the run, like a local
task's, with the task's prefix, redactions and `silent` settings. What mise
prints on the host while it installs tools arrives on stderr.

A task's [`retry`](/tasks/task-configuration.html#retry) and `--retry` are
counted on your machine: each attempt sends what changed and runs the task on
the host once more.

A task's `timeout`, `--timeout`, and Ctrl-C end the SSH client, which a task
without a terminal does not notice. When a task fails or times out, mise
therefore ends what it still runs on the host right away, with the processes
the task started, so that a retry does not run beside it. Before mise removes
the directory of the run, it does the same for every task. It asks the
processes to end, kills what is left after five seconds, and warns if
something outlives that. This needs `ps` and `awk` on the
host; without them a task keeps running until it next writes output. A process
that detached itself from the task is not found.

A run that ends while mise still connects to the host, or still puts mise
there, stops waiting for that and removes the directory if it exists by then.
A `bootstrap_command` that is already running on the host is not stopped.

## Limitations

This is a first version. It does not yet:

- choose among several hosts, or spread the tasks of one run over them;
- keep a workspace on the host between runs, so each run starts from the
  declared sources and nothing else;
- forward secrets or `pass_through_env` variables;
- let the host download tools with your machine's GitHub credentials, as the
  [GitHub relay](/bootstrap/github-relay.html) does for a bootstrap;
- run from Windows;
- give a task under [`cache.sandbox`](/tasks/caching.html#cache-sandbox) on a
  Linux host read access to its dependencies' outputs: list them in the task's
  `allow_read` or `sources`.
