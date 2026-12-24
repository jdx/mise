---
description: "Control which project config can run code, verify downloads, hold back new releases, and restrict the commands mise starts."
socialDescription: "Control config trust, verify downloads, delay new releases, and restrict commands."
---

# Security overview

Each mise security control covers one stage, from loading a project's config to
running the commands it starts. The one you meet first is
[configuration trust](#configuration-trust), which controls when a
repository's config can run code.

## What mise protects against

| Risk                                                                     | Control                                         | Default                                                      |
| ------------------------------------------------------------------------ | ----------------------------------------------- | ------------------------------------------------------------ |
| A repository's config runs code when you enter it or run mise there      | [Configuration trust](#configuration-trust)     | On                                                           |
| Automation has to read config that someone else wrote                    | [Safe mode](#safe-mode)                         | Off; set `MISE_SAFE=1`                                       |
| A trusted config changes after you reviewed it                           | [Paranoid mode](/paranoid.html)                 | Off                                                          |
| A download was tampered with or replaced                                 | [Download verification](#download-verification) | On, where the backend and the upstream project support it    |
| A newly published release is malicious                                   | [Minimum release age](#minimum-release-age)     | 24 hours for [every backend](#which-backends-have-a-default) |
| A task or command reads, writes or reaches more than it needs            | [Sandboxing](/sandboxing.html)                  | Off; Linux and macOS only                                    |
| A secret ends up in your shell, a log or a process that does not need it | [Secrets](#secrets)                             | Opt in                                                       |

## Threat model

- **Project configuration.** mise assumes you or your administrator control
  global and system config. [Configuration trust](#configuration-trust) limits
  what project config can do without your approval. Treat trusting a project as
  trusting its code: trusted config can run commands as you. Some commands
  [imply trust](#implicit-trust), and CI trusts project config by default.
  Use [safe mode](#safe-mode) when automation only needs to read project config
  you have not reviewed.
- **Edits to a trusted project.** Default trust is bound to the config's path,
  not its content, so a later edit to a trusted `mise.toml` stays trusted. That
  includes an edit made by a sandboxed coding agent that can write to your
  workspace: the next `cd` into the project runs its new `[hooks]` or `[env]`
  commands through `mise activate`, outside the sandbox. If you run coding agents
  in projects you have trusted, turn on
  [`paranoid = ["config"]`](/paranoid.html#coding-agents) so an edit needs your
  approval again. A project covered by `trusted_config_paths` stays trusted by
  path even with this setting, so remove every entry that covers it first.
- **Tools and plugins.** Choose tools, packages, and asdf or vfox plugins from
  sources you trust. Plugins and install scripts can run with your permissions
  during installation, before you ever run the tool.
  [Download verification](#download-verification) checks the artifact against
  the evidence available from the backend and upstream publisher. It does not
  tell you whether that publisher or its software is safe.
- **Running commands.** mise runs as your user. Optional
  [sandboxing](/sandboxing.html) limits supported operations of the commands you
  run with it. It does not sandbox mise while it evaluates config, installs
  tools, or runs hooks. Run untrusted projects or tools in an isolated
  environment without access to your usual files or credentials.
- **Resource exhaustion.** Input that mise reads before you trust it, or that
  comes from the network, must not make mise hang, crash, or use unbounded
  memory, disk or CPU. A report that such input does is a security bug. This
  covers:
  - project config, `.tool-versions` and `mise.lock` you have not
    [trusted](#configuration-trust), and any `.miserc.toml`, which never needs
    trust, including what [`mise activate`](/cli/activate.html) reads when you
    `cd` into a repository you just cloned
  - anything mise reads in [safe mode](#safe-mode)
  - remote metadata, such as version lists, release APIs, checksum lists,
    registry templates and OAuth responses
  - downloaded archives, such as decompression bombs or archives with too many
    entries, even when [download verification](#download-verification) passes

  Trusted config and the tools and tasks it runs are out of scope. Trusted
  config can already run commands as you, so a trusted config that loops or
  allocates a lot is a bug, not a vulnerability. The same goes for a tool you
  chose to install that is large.

## Configuration trust

Project config can run code. Templates can call `exec()`, hooks and `[env]`
directives run commands or change variables such as `PATH`, and tool options
such as `postinstall` run scripts. mise loads a config that can do any of this
only after it is trusted.

### What needs trust

A `mise.toml` loads without trust when it has no template syntax
(<span v-pre>`{{`</span>, `{%` or `{#`) and contains only:

- `min_version`
- `[tools]` entries whose values are version strings or arrays of version
  strings, with no options in the tool name (`"tool[opt=value]"`), no `spm:`
  name that is the URL of a host other than github.com or gitlab.com, which
  mise would send your forge token to, no `npm:` tarball URL, `npm:` Git URL or
  `pypi:` Git URL that is fetched over `http(s)` from a host other than
  github.com, gitlab.com or bitbucket.org, which mise or git would send your
  `~/.netrc` and Git credential-helper logins to, and no
  [`path:`](/dev-tools/versions.html) version, which puts a directory on `PATH`
  without an install, and no `ref:` or `rev:` version, which can name any
  commit the forge serves, such as a pull request from a fork (`tag:` and
  `branch:` versions load without trust). An `npm:`, `pypi:` or `pipx:` tool
  installed from Git reads a version without a prefix as a Git ref too, so for
  those tools a [version that can name such a commit](#git-refs) counts as well
- `[tasks]`, as long as no task lists `secrets`

Anything else needs trust, including tool option tables, `[env]`, `[hooks]`,
`[settings]`, `[tool_alias]` and `include`. mise ignores the `[settings]` of a
config that is not trusted, so a repository cannot change mirrors, build
commands or other settings before you trust it. Other files follow the same
idea:

- `.tool-versions` needs trust only when it contains template syntax, inline
  tool options such as `node[postinstall=...] 24`, one of the tool names above
  that needs trust, or one of the versions above that needs trust.
- Idiomatic version files such as `.nvmrc` need trust only when they contain a
  version that needs trust.
- A project's [`mise.lock`](/dev-tools/mise-lock.html) is read with its config.
  Until that config is trusted, the lockfile only pins versions and checksums:
  mise ignores an entry that locks a tool to a backend other than the one its
  tool key or the registry selects, that adds options, or that locks a version
  that needs trust, and downloads from
  where the backend normally would instead of the lockfile's URLs and
  dependency graphs.
- Task files, including TOML files from
  [`task_config.includes`](/tasks/task-discovery.html), need trust only when they
  contain template syntax or list `secrets`.
  `mise lock` still asks for trust before it resolves a task's tools that carry
  options, as it would for a tool option table.
- A [tool stub](/dev-tools/tool-stubs.html) needs no trust to run, since running
  it is your approval. `mise lock` also reads the stubs that `mise.lock` lists
  under `tool-stubs`, and `mise generate tool-stub --lock` reads the stub it
  locks, and for that the project's config needs trust. In safe mode neither
  applies the options of those stubs.
- A [`.miserc.toml`](/configuration.html#miserc) never needs trust. It only
  holds early settings that choose which config files load, and mise finds it
  by walking up from the current directory. A project's `env` list can add
  environments but cannot drop or reorder one that a global or system
  `miserc.toml` selects. The project's own environments come after the global
  ones and override them, so a global environment protects only settings that
  project config cannot set, such as `paranoid`. An environment a project
  adds also loads the matching global or system `config.<env>.toml`, so keep
  settings such as `yes` out of global environment files whose names a
  project could select. The other keys a project file can set change which
  project files load and how far up mise looks for them;
  they cannot hide global or system config. A project's `ignored_config_paths`
  adds to the list it inherits and cannot remove an entry, so a project under
  an ignored path stays ignored. Its environment names may use only letters,
  digits, `_`, `-` and `.`, so they cannot carry shell or template syntax into
  a trusted config that uses `{{ mise_env }}`. Its override filenames must be
  file names ending in `.toml` or `tool-versions`, so they cannot make mise
  read a file such as `~/.netrc` as config. Global and system `conf.d`
  fragments follow only the global and system `env_conf_d`. Templates in a
  project `.miserc.toml` see no environment variables and may use only `if`
  statements and a short list of functions and filters, so they cannot leak your
  environment or hang mise; see
  [templates in .miserc.toml](/templates.html#miserc-template-support).

Tasks that load without trust run nothing until you run one. Shell completion
of their arguments leaves out the commands a
[usage spec](/tasks/task-arguments.html) can name, `complete run=`,
`complete delegate=`, `choices run=` and `mount`, until the project is trusted.
It leaves out `choices env=` as well, which would offer the value of an
environment variable the task names.

[Paranoid mode](/paranoid.html) removes these exemptions apart from
`.miserc.toml`: every other config file outside global and system config needs
trust.

### Versions that are Git refs {#git-refs}

An `npm:`, `pypi:` or `pipx:` tool installed from a Git repository passes its
version to Git as a ref. A forge also serves commits that no maintainer of the
repository published, such as the head of a pull request, so a project config
needs trust when the version of such a tool is:

- hexadecimal digits only, four or more, which can be a commit ID (`5a457dc`)
- a ref outside `refs/heads/` and `refs/tags/`, such as `refs/pull/1/head`,
  `pull/1/head` or `merge-requests/1/head`
- anything with a character other than letters, digits, `.`, `_`, `-`, `+`, `/`
  and `@`, which can be a Git revision expression (`5a457dc^0`) or a selector
  the package manager reads (`commit=5a457dc`). `semver:` ranges and
  `&path:<directory>` are fine

This holds after a `tag:` or `branch:` prefix as well, and for a ref in the tool
name (`"npm:github:owner/repo#5a457dc"`). Other tag and branch
names load without trust. A tag of digits only, such as `20260901`, looks the
same as a short commit ID: run `mise trust`, or write it as
`refs/tags/20260901`.

A tool that you named yourself with a [tool alias](/dev-tools/aliases.html) is
checked by the backend the alias names. Where mise cannot tell that yet when it
loads the config, it asks for trust before it installs such a version.

### When mise asks

When a command needs a config that is not trusted:

- A command you type in a terminal trusts the config's directory without
  asking, records it as `mise trust` would, and says
  ``mise trusted <dir> because you ran a mise command there. Undo with `mise untrust <file>`.``<!-- cli: skip -->
  See [Typed in a terminal](#typed-in-a-terminal) for what counts.
- Otherwise, when stdin and stderr are a terminal, mise asks
  `mise config files in <dir> are not trusted. Trust them?`<!-- cli: skip -->
  with Yes, No and All, where All answers yes to every prompt in that command.
  No adds the
  directory to an ignore list, and mise skips that config without asking again
  until you run `mise trust` on it.
- Without a terminal, such as in a CI script or an editor extension, or in a
  background job, mise cannot ask, so the command fails with
  [`Config files in <path> are not trusted`](/errors.html#untrusted-config).
- Shell completion never asks. When a config it reads needs trust, completion
  fails as a command without a terminal does, so it completes no task names
  until you trust the config. A config that loads without trust, such as one
  that holds only `[tasks]`, still has its task names completed, but the
  commands in those tasks' usage specs do not run.
- The shell's command-not-found handler never asks and says nothing about it.
  It leaves the untrusted config out, so only trusted config, such as global
  config, decides what it
  [auto-installs](/configuration/settings.html#not_found_auto_install).
- A shim that cannot ask fails the same way, unless
  [`shims.untrusted_config`](/dev-tools/shims.html#untrusted-config) is `skip`,
  which makes it warn, leave the untrusted config out and run the tool.
- Shell activation never asks. It skips the untrusted config, warns
  `<path> is not trusted, run mise trust to enable it`, and still applies the
  trusted ones.
- Commands that read every tracked config, such as `mise prune`, skip untrusted
  ones.

`mise trust --show` lists the trust status of the config directories from the
current directory up. A directory that only picks tools, in files that load
without trust, shows as `untrusted (trust not needed)`: trusting it would change
nothing. The marker is left off wherever there is more to decide, such as
`[tasks]`, `[env]` or a `mise-tasks` directory, even if some of it also loads
without trust.

### Implicit trust

Some commands trust the config they load without asking, because running them
is already a decision to run the project's code. In normal mode outside CI,
these are `mise run`, the `mise <task>` shorthand, `mise install`,
`mise exec`, `mise watch`, and `mise daemons start`, `restart` and `register`.
They record trust for every non-global config they load, including configs in
parent directories, as if you had run `mise trust`. A config on the ignore list
stays ignored.

Asking for help or a preview records nothing: `mise run --help`, a task's help
with `mise run <task> --help`, `mise watch --manual`, and a dry run such as
`mise run --dry-run` or `mise install --dry-run`. Nor does a `mise <task>`
shorthand that names no task, such as a mistyped command. These still load config,
so one that needs trust prompts or fails as above. Neither does a command mise starts on your
behalf: the `mise x` a shim runs for a tool, the `mise run` of a task hook or a
[`watch_files`](/hooks.html#watch-files-hook) task, a task the
[MCP server](/mcp.html) runs, or the run that `mise run --at` starts at another
revision.

mise also trusts a config file when it writes one, for example with
[`mise use`](/cli/use.html) or [`mise set`](/cli/set.html). That trust covers the
file it wrote and nothing else in the project. Templated task files, scripts and
version files with a `path:` version there still need `mise trust`, and so does a
config file you add later. A project that is trusted already stays trusted as a
whole. If another config file in the config root needs trust, such as a
`mise.local.toml` or a `mise.staging.toml`, mise asks about it before writing,
the way it does when that file loads. In safe mode a write records no trust, and
neither does a write to global or system config, which is trusted without a
record: writing `~/.config/mise/config.toml` does not trust a `mise.toml` in your
home directory, and does not undo `mise trust --ignore` for it.

When a project config file is a symlink, or sits in a linked directory of the
project such as a `.config` or `.mise` that leads out of it, mise writes through
the link only if it stays in the config's directory, or the project was trusted before the command
started and safe mode is off. Trust that the same command grants does not
count, however it grants it: because you typed it in the project (see
[Typed in a terminal](#typed-in-a-terminal)), because you answered yes to the
prompt, or because `--yes` or `MISE_YES` is set. The prompt names the
directory, not where its links lead. Otherwise the write fails and names the link and
its target. Outside safe mode it tells you to run `mise trust` there and run the
command again. In safe mode trust does not help, so it tells you to write the file
the link leads to directly, or to replace the link. A link into mise's
state directory, a dangling link that leads out of the directory, and a
project's link to global config are never followed, trusted or not; write
global config with `-g`. A global config file that links into a dotfiles
checkout is written through.

### Nix flakes {#flakes}

A local flake needs the same trust as a config: trust in the root of its Git
worktree, or in the flake's own directory outside Git. That covers every flake
in the worktree except one under a directory you ignored, with
`mise trust --ignore` outside paranoid mode or with
[`ignored_config_paths`](/configuration/settings.html#ignored_config_paths).
Where the setting matches, only changing it helps.

A repository cloned into a directory ignored with `mise trust --ignore`, or any
flake there outside Git, is a project of its own. A CI or a trusted monorepo root
around it does not trust its flake, but `mise trust` there does, and so can a
`mise exec` you run there, which [trusts the config it loads](#implicit-trust).

Trust a worktree inherits counts here too, so a linked worktree with somebody
else's branch is trusted when the main checkout is.

A trusted flake's `shellHook` runs only when you pass `--hook`, as in
`mise exec --flake --hook -- <command>`. It runs on your machine with your
permissions, and mise does not ask again when it changes.
[`mise exec` implies trust](#implicit-trust) in the config it loads, so in a
repository with a mise config that command trusts the project and runs the hook.
Without `--hook`, mise leaves out variables that can run code, such as
`BASH_ENV`, and variables a mise started in the shell decides trust by, such as
`MISE_PARANOID`, `XDG_STATE_HOME` and `CI`. Variables that belong to your own
shell, such as `SHELL` and `SECONDS`, are never taken from the flake's
variables; only a hook you run can set them. The flake's programs still come
first on `PATH`, and running one runs the flake's code. In paranoid mode, mise [asks you to approve the hook](/paranoid.html#config).

### Typed in a terminal

Outside the commands that imply trust, typing any other mise command, such as `mise ls`
or `mise env`, in an untrusted project trusts that project without the prompt
when all of these hold:

- stdin, stdout and stderr are all a terminal. A command whose output is
  captured, such as `$(mise env)` in a prompt or `eval "$(mise env)"` in a
  shell startup file, still asks.
- On Unix systems such as Linux and macOS, mise is the command your shell
  started, not one that another program started. A mise command inside a script,
  a Makefile recipe or a Git hook still asks, also when you start that program
  from the terminal. Some programs get past this check, as described below.
- Paranoid mode's `config` category is off.
- mise is not running as a shim, as the `mise x` a shim runs, as a
  [tool stub](/dev-tools/tool-stubs.html), for shell completion, or for the
  shell's command-not-found handler after you mistype a command. Running a
  tool that a shim or stub provides is not a mise command.
- On Unix systems such as Linux and macOS, you own the config file and its
  directory, every other config file the trust would cover in that directory,
  including ones for another `MISE_ENV` such as `mise.prod.toml`, each
  directory between that directory and those files, and the target of each one
  that is a symlink. A config file another account left in a shared directory,
  such as a `.config/mise.toml` beside your own `mise.toml`, still asks. So does
  a symlink whose target, or a link it passes through on the way, sits below a
  directory that neither you nor root owns, or that another account can write
  to and that is not sticky like `/tmp`: that account could replace the target
  or repoint the link after the trust is recorded. Windows does not check
  ownership.

To tell who started it, mise checks that its own process leads the terminal's
foreground process group, as a command you type at a prompt with job control
does. This includes `env FOO=1 mise ls`, your shell's `time mise ls`, and an alias
or shell function that runs mise, such as the one `mise activate` defines. A few
commands you do type get the prompt instead: one behind a wrapper that starts mise
as a child, such as `/usr/bin/time mise ls`, one followed by other commands in a
subshell, such as `(mise ls; pwd)`, and any command in a shell without job
control, such as Bash after `set +m`, or PowerShell on Linux and
macOS.

The check cannot tell who wrote the command line. These trust the project
although you typed no mise command:

- a script that ends in `exec mise ...`, or that turns on job control with `set -m`
- a program that gives the mise command a terminal or a foreground process group of
  its own, such as `script -c "mise ls"`, `sudo -u "$USER" mise ls`, or an editor that runs
  its tasks in a built-in terminal
- a file you `source`, a shell function, a prompt hook or, in some shells such as
  zsh, a startup file that runs mise with its output on the terminal
- on Windows, which has no such process groups, any script or program you start
  in a terminal that runs mise with stdin, stdout and stderr still the terminal

Paranoid mode's `config` category turns all of this off.

mise trusts the config's directory as `mise trust` would and prints
``mise trusted <dir> because you ran a mise command there. Undo with `mise untrust <file>`.``<!-- cli: skip -->
once per directory, which `--quiet` hides. `<file>` is the config file whose
directory was trusted; `mise untrust` without it acts on the nearest config
only. mise quotes `<file>` for the shell `mise activate` set up. Without
activation it cannot tell which shell you typed in, so it shows `<file>` only
when the path needs no quoting, and otherwise prints the path and asks you to
quote it for your shell. When the project's settings then fail to load, mise removes the record
again and fails with the settings error, since every later command, `mise untrust`
too, would fail on that setting. A directory on the ignore list or
under `ignored_config_paths` stays ignored, and shell activation still skips
untrusted config. Only paranoid mode turns this off.

The same holds for a project whose config loads without trust, such as a
`[tasks]`-only `mise.toml`, when the command needs a task's trust: typing
`mise tasks info <task>` there trusts the project and reads the files the
task's usage spec includes, where a script or an editor extension running it does
not.

### CI and `--yes`

When mise detects CI, for example because `CI` is set, it treats every config as
trusted and records nothing. Configs on the ignore list or under
[`ignored_config_paths`](/configuration/settings.html#ignored_config_paths) still
do not load. `CI` also turns on [`yes`](/configuration/settings.html#yes).

An empty `CI`, `CI=0` and `CI=false` do not count as CI. The variable of a CI
service, such as `GITHUB_ACTIONS`, still does when it is set beside one of them.

Outside CI, `--yes` or `MISE_YES=1` answers the trust prompt with yes, which
records trust. That applies to a command you entered: shell activation, shell
completion and the shell's command-not-found handler run mise unasked, so they
neither ask nor take `--yes` or `MISE_YES=1` for an answer. Paranoid mode turns off both the CI exemption and
`--yes` for trust.

### Manage trust

```sh
mise trust --show              # trust status from here up
mise trust                     # trust the nearest untrusted config
mise trust path/to/mise.toml   # trust a reviewed file
mise trust --all               # trust configs here, above and below
mise trust --untrust           # remove trust
mise trust --ignore            # never load this config
```

In normal mode, trust belongs to a config root, usually the directory that holds
`mise.toml`, so it covers every config file there, such as `mise.local.toml` or
`.mise/config.toml`. That includes a `mise/`, `.mise/` or `.config/` directory
that is a git repository of its own, such as a tracked `~/code/.config`.
`mise trust --all` walks subdirectories, skipping hidden and gitignored ones and
`node_modules`, `vendor`, `target`, `dist` and `build`. Trust records are kept in
the [state directory](/directories.html). See [`mise trust`](/cli/trust.html)
for every flag.

A [conf.d folder](/configuration.html#conf-d-folders) and `.config/mise` are
config roots of their own inside a project. `mise trust --untrust` and
`mise trust --ignore` with a directory or no path act on the project and on
every such root in it, and an ignored project's nested roots stay ignored,
including ones added later. Name a file to act on that file's root alone, so
`mise untrust mise.toml` leaves a nested root you trusted on its own trusted.

A config that mise reaches through a symlink inside a project, such as a linked
`mise.toml`, a linked `conf.d` folder or a linked `.mise` or `.config`
directory, belongs to that project: it is trusted when the project is, and trust
in the file or directory the link leads to does not count. `mise trust` in the project trusts
it. Paranoid mode approves a file by its content and refuses such a config with
an error; replace the link with a copy, or add the project to
`trusted_config_paths`. Links in global config are yours and are not affected.

### Trust by path

Two settings decide trust by location:

- [`trusted_config_paths`](/configuration/settings.html#trusted_config_paths)
  trusts configs under these paths without a prompt, including projects you
  create there later. It overrides the ignore list, and `["/"]` trusts
  everything. It is global-only.
- [`ignored_config_paths`](/configuration/settings.html#ignored_config_paths)
  stops configs under these paths from loading. It overrides
  `trusted_config_paths` and `mise trust`. mise reads it before it looks for
  config files, so set it in a [`.miserc.toml`](/configuration.html#miserc) or
  in `MISE_IGNORED_CONFIG_PATHS`. A project's `.miserc.toml` cannot ignore
  global or system config, and it can add entries but cannot remove one set
  in a global or system `miserc.toml` or in a parent directory.

```toml
# ~/.config/mise/config.toml
[settings]
trusted_config_paths = ["~/src/work"]
```

### Monorepo roots

In normal mode, trusting a config with `monorepo_root = true` also trusts every
config file below its directory, so review the subprojects' config as part of
the repository. They stay trusted only while the root is: after
`mise trust --ignore` on the root, or once a `trusted_config_paths` entry that
covered it is gone, they need trust of their own again. See
[Monorepo tasks](/tasks/monorepo.html). A subproject you ignore with
`mise trust --ignore` stays ignored under a trusted root: mise does not load
its config or list its tasks, and a command that trusts the root does not
remove the ignore. In paranoid mode, trusting the root trusts only that file.

A command [typed in a terminal](#typed-in-a-terminal) in an untrusted monorepo
root, or in a subproject below it, trusts the root the same way, so the trust
covers every subproject config below it, including ones added later. The
ownership check looks only at the root's own config files, not at the
subprojects'. On a shared checkout, this means anyone who can write to the tree
can add a subproject config that the root's trust covers, and it loads without
asking.

Leaving the root untrusted does not prevent this. Even after `mise trust` in a
subproject, the next command you type there trusts the untrusted root above it
and prints the notice. To keep the root out, run `mise trust --ignore` on the
root's config, then run `mise trust` with the path to each subproject config
you want to approve, such as `mise trust app/mise.toml`. Without a path,
`mise trust` picks the nearest untrusted config, which can be the ignored root
once the subproject is trusted. Alternatively,
enable paranoid mode's `config` category. Typed commands then ask again, and
trusting the root trusts only that file.

### Git worktrees

A config in a linked git worktree is trusted when the same path in the main
checkout is trusted. `mise trust --untrust` in the worktree warns that the file
stays trusted for that reason; use `mise trust --ignore` there to stop it
loading. Paranoid mode does not share trust between worktrees.

The repository has to list the worktree at its current location: a `.git` file
that only names one of the repository's worktrees shares nothing. After moving a
worktree by hand, run `git worktree repair`. A path in the main checkout that is
a symlink, or sits below one, shares nothing either; trust the worktree's config
directly instead.

To trust a config in every checkout of a repository, run `mise trust --worktrees`
in any of them. This is how worktrees of a bare repository, which have no main
checkout, share trust. It covers the same path in the main checkout and in every
linked worktree, including worktrees created later, and nothing else: a config at
another path in a worktree still needs its own trust.

```sh
git -C ~/src/app.git worktree add ~/work/feature-x
cd ~/work/feature-x
mise trust --worktrees
```

The grant is kept in mise's trust store, keyed by the repository's git directory,
not in the repository, so a copy of the repository does not carry it.
`mise trust --untrust --worktrees` removes it, and `mise trust --ignore` in one
worktree still stops the config loading there. Paranoid mode refuses
`--worktrees`.

## Safe mode

Set `MISE_SAFE=1` when automation has to read config it does not control, such
as a bot that resolves tool versions on pull request branches. Safe mode loads
project config without asking for trust, because it stops that config from
running code or changing the environment while mise resolves versions:

```sh
MISE_SAFE=1 mise lock --bump --dry-run --json
```

Remove `--dry-run` to update the lockfile. Safe mode does not make a command
read-only. The [`safe`](/configuration/settings.html#safe) setting is
global-only, so a project cannot turn it off for itself.

Safe mode is meant for resolution and metadata commands such as `mise lock`,
`mise ls`, `mise env` and `mise outdated`.

::: warning
Safe mode does not make other commands safe to run on config you have not
reviewed. `mise install` can build a tool from source, which runs the tool's
build scripts, such as a `cargo:` crate's `build.rs`.
:::

### Refused operations

These fail with `<operation> is disabled in safe mode (MISE_SAFE=1)`:

- `exec()`, `read_file()`, `read_json()`, `read_yaml()`, `read_toml()` and
  `get_env()` in templates, the `hash_file`, `file_size`, `last_modified`,
  `canonicalize` and `worktree_slot` filters, and the `dir`, `file` and `exists` tests, in any
  config.
- Running tasks.
- The tool options `postinstall` and `install_env`, and the `spm:` backend's
  `install_command`. `mise lock` does not run uv for a `pypi:` tool that sets
  `install_env`, so it warns and locks that tool's version without a
  [dependency graph](/dev-tools/mise-lock.html#dependency-graphs).
- The `http:` backend's `version_expr`, `version_date_expr`,
  `version_date_next_expr` and `checksum_expr`, for a tool that project config
  or a project task declares, since nothing limits the memory or time an expression takes. The
  expressions the registry sets for a tool still run, and so do those of a tool
  that only global or system config declares.
- asdf plugin scripts, so tools from the `asdf:` backend cannot list or install
  versions.
- Requests to S3, which are signed with your AWS credentials, so tools from the
  `s3:` backend cannot list or install versions.
- Reading the local file that the `file://` `url` of an `http:` tool names, so
  such a tool cannot be installed or locked, unless global or system config
  requests the tool and no project config declares it. The checksum that
  `mise lock` records would otherwise tell what a file outside the project
  holds.
- Fetching a tool whose name is an `npm:` tarball URL, or an `npm:` or `pypi:`
  Git URL over `http(s)`, on a host other than github.com, gitlab.com or
  bitbucket.org, unless global or system config requests the tool and no
  project config declares it. mise or Git would send your `~/.netrc` and Git
  credential-helper logins for that host.
- Installing plugins. vfox plugins that are already installed or built in still
  run, because the operator chose them.
- mise secrets: `[secrets]` sources, `mise secrets ls`, tasks that list
  `secrets`, and `--secrets` and `--secrets-all` on `mise run` and `mise exec`.
- `mise daemons` commands and task daemons.
- The diagnostic commands in `[doctor.checks]` that `mise doctor project` runs.

### Ignored configuration

These are skipped without an error, so resolution commands keep working:

- Hooks and `[[watch_files]]` entries from every config, including global
  config, and bootstrap hooks, as with `--no-hooks`.
- Project `[env]`, `[vars]` and environment directives such as `_.path` and
  `_.file`.
- Project `path:` tool versions, and project `[tool_alias]` versions that point
  to one.
- The environment of the process that runs mise, in templates: `env` is empty
  in templates outside global and system config files, so a repository cannot
  put your credentials into a URL mise requests, into `mise.lock` or into
  command output. `vars` is empty there too, since what is left of it in safe
  mode is yours: global and system `[vars]` and answers saved with `mise vars`.
  A template that reads a variable without a `default` fails, as it does when
  the variable is unset. This covers a project's `.miserc.toml` too. The
  options of a tool from global or system config, including a global
  `[tool_alias]`, the tasks and dotfiles global or system config declares, and
  the file tasks in the global or system `tasks` directory keep `env` and
  `vars`. A task that `extends` a template does not.
- `_.source` in every config, including global config.
- Env files that mise finds by searching: the files a relative
  [`env_file`](/configuration/settings.html#env_file) name matches in the
  working directory or a parent, and the files a global `_.file` entry with
  `find_up = true` or a glob finds. This includes files outside a repository,
  such as `~/.env`, and files you trusted. An absolute `env_file` entry or a
  global `_.file` entry that names one file still loads. With paranoid mode's
  `env_files` category on, only the absolute `env_file` entry needs approval.
- Project `[shell_alias]`.
- The commands in a project task's usage spec that shell completion would run,
  and its `choices env=`, which completion would read from your environment.
- Project `[wrappers]` and the `rust` tool's `mr_boxington` option.
- The options of a vfox tool that project config declares, in the plugin's
  environment hooks, and the current directory: those hooks run their commands
  in your home directory, so the `pipenv` and `poetry` plugins activate no
  virtualenv. Outside safe mode the same holds in a directory you have not
  trusted. See [the hook environment](/plugin-lua-modules.html#hook-environment).
- Your credentials, for hosts project config chooses: a project `api_url` gets
  no GitHub, GitLab or Forgejo token, unless global config names the same
  scheme, host and port, or it is that forge's own public API over https
  (`github.com` and `api.github.com` for GitHub, `gitlab.com` for GitLab, `codeberg.org` for
  Forgejo). A tool that project config declares gets no `~/.netrc` credentials:
  not for the hosts its `url`, `checksum_url`, `version_list_url`,
  `version_date_url` or `api_url` names, and not for the hosts their answers
  send it on to, such as the asset link of a release. That includes a monorepo
  subproject's tools and a task's `tools`. Only tools that global or system
  config declares or aliases, and no project requests, keep theirs and keep
  `env` in their templates, as do the `tools` of a global task, including one
  from a task file that global config includes from anywhere; a tool named only
  on the command line, in a tool stub or by `MISE_<TOOL>_VERSION` does not. A
  project that points at a private forge or file server therefore cannot list
  or download versions there. A request that one
  of your [URL replacements](/url-replacements.html) sends to another host is
  the exception: you chose that host, so a project tool keeps the `~/.netrc`
  login for your mirror, unless the project names the mirror's host itself.
  The GitHub token that mise otherwise adds to any request for a GitHub API or
  `raw.githubusercontent.com` URL is withheld from the hosts a project tool's
  URL options name too, so a project URL cannot read a private repository's
  files with it.
  The `headers` of an `http:` tool in a global `[tool_alias]` go with the
  options written beside them: a project entry for that tool which sets an
  option of its own, such as `version_list_url`, gets none of them.
- A project `[tool_alias]` for a tool that global config declares, so a
  repository cannot point your tool at another backend, options or versions.
- Project [lazy tools](/dev-tools/shims.html#lazy-tools): mise writes no shims
  for their commands and does not install them on first use.
- Project `[settings]`, so a repository cannot turn off verification or redirect
  a backend. The exception is
  [`minimum_release_age`](#minimum-release-age): a project value applies when it
  holds releases back at least as long as global or system config does, or the
  24-hour default when neither sets one. A shorter project value is ignored.
  `MISE_MINIMUM_RELEASE_AGE`, when set, takes the place of the global value.
- A `minimum_release_age` tool option that would shorten that wait, unless
  global or system config declares the tool and no project requests it. To
  shorten the wait for one command, use `--minimum-release-age`.
- The `packslip:` backend's
  [`trust = "vendor"`](/dev-tools/backends/packslip.html#trust) option, unless a
  `[tools]` entry of global or system config sets it for the same tool, so a
  repository cannot exempt a release from the
  [`packslip.stampers`](/configuration/settings.html#packslip.stampers) you
  require. This applies to a tool named on the command line too.
- Remote `include` entries in project config, which mise does not fetch.
- Remote task files (`file = "https://…"` or `git::…`) in project config. Their
  tasks are listed from their TOML alone.
- Remote `task_config.includes` entries (`git::…`, `oci::…` or `zip::…`) in
  project config, which mise does not fetch. The tasks they hold are not listed.
- Project task files that resolve outside the project, whether named by `~`,
  an absolute path or `..`, or reached through a link. mise warns about each
  one. Task files elsewhere in the same git checkout or monorepo still load.
  After skipping either kind of task file, `mise lock` removes no tool or
  version from `mise.lock`, since it cannot tell which ones those tasks use.
- Project `[deps]`, so `mise deps` and `mise exec` do not run a repository's
  dependency providers. Providers in global and system config still run.
- Project `[oci]`, so a repository cannot have
  [`mise oci`](/dev-tools/mise-oci.html) copy files from the build host into
  the image with `[[oci.copy]]`, or pull a base image with your registry
  credentials. `mise oci` names the skipped files. `--from`, `--copy` and,
  with `--include-global`, the `[oci]` in global config still apply.
- Project daemon declarations. Daemons also do not start or stop when you change
  directories.
- Project [`[skills]`](/dev-tools/packslip-resources.html#declared-skills), so a
  repository cannot have mise download instructions for your coding agent.
  `mise lock`, `mise lock --bump` included, still pins them in `mise.lock`, which
  fetches a skill into mise's store without linking it, so a bot can keep skills
  current. It leaves the entry of a `git::` source as it is, since git would
  fetch that with your SSH agent and credential helpers, and so for a skill with
  a patch that resolves outside the project. While it leaves one, it removes no
  skill from that `mise.lock`, and when another project's skill shares the entry
  it leaves, it changes no skill there. `mise lock --check` does not report
  what these rules leave.
- Project [`[completions]`](/dev-tools/packslip-resources.html#declared-completions),
  so a repository cannot declare a completion command. A declaration from your
  global config or the registry still runs the executable of the tool version
  the project selects.
- Project `[bootstrap]`, `[dotfiles]` and `[dotfile_groups]`, and the
  `[bootstrap] config_roots` a project selects, because applying them writes
  files into your home directory, clones repositories and installs packages.
  [`mise bootstrap`](/cli/bootstrap.html) and
  [`mise dotfiles`](/cli/dotfiles.html) name the skipped files, still apply the
  ones in global and system config, and refuse `mise dotfiles apply --prune`
  while a project declares dotfiles they ignore.

Global and system config still applies, apart from these rules. Review it and the
environment of the process that runs mise.

### What still works

Version resolution keeps working for backends that query HTTP APIs, such as core
tools, `aqua:`, `github:`, `gitlab:`, `http:`, `cargo:`, `pypi:`, `gem:`,
`dotnet:` and `npm:`. The `go:` backend runs `go list` with
`GOTOOLCHAIN=local`, so a project's `go.mod` cannot make Go download another
toolchain. Listing installed tools and refreshing `mise.lock` work as usual,
except that a project's `mise.lock` is not written through a symlink that leaves
its directory.

Safe mode loads untrusted config without a prompt or an error, in paranoid mode
too. It does not mark the config trusted for later runs without safe mode, not
even when a command such as `mise use` or `mise set` edits it. A tool option
that `mise use` writes to another config file, such as global config with `-g`,
is written as its value and not as the template a project declares for it.
Syntax errors and refused operations still fail.

Safe mode limits what project config can do. It is not an operating-system
sandbox for mise, its network requests or the plugins the operator installed.
Use [sandboxing](/sandboxing.html) to restrict the commands mise starts.

## Download verification

<a id="software-verification"></a>

What mise checks depends on the backend and on what the upstream project
publishes. A checksum shows that the bytes match an expected digest. A signature
or provenance check also ties the artifact to a signer or a build. The expected
checksum, key or identity has to come from a source you trust.

To see which checks apply to a tool, run [`mise tool`](/cli/tool.html) and read
the `Security` line:

```sh
mise tool jq
# Security: checksum (sha256), github_attestations
```

| Backend or tool             | Checks                                                                                                                                                                                                                            | Settings and options                                                                                                                                                                                                                                                                                                                                            |
| --------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `aqua:`                     | Checksums, Cosign and Minisign signatures, SLSA provenance and GitHub artifact attestations, as the aqua registry declares them for the tool                                                                                      | [`aqua.cosign`](/configuration/settings.html#aqua.cosign), [`aqua.minisign`](/configuration/settings.html#aqua.minisign), [`aqua.slsa`](/configuration/settings.html#aqua.slsa), [`aqua.github_attestations`](/configuration/settings.html#aqua.github_attestations)                                                                                            |
| `github:`                   | GitHub artifact attestations when a github.com release publishes them; SLSA provenance when the tool names its signer                                                                                                             | [`github.github_attestations`](/configuration/settings.html#github.github_attestations), [`github.slsa`](/configuration/settings.html#github.slsa), and the [`github_attestations`](/dev-tools/backends/github.html#github-attestations) and [`slsa_signer_identity`](/dev-tools/backends/github.html#slsa-signer-identity-and-slsa-signer-issuer) tool options |
| `packslip:`                 | A signed release manifest, artifact digests and a pinned signer; see [verification and policy](/dev-tools/packslip-verification.html)                                                                                             | [Tool options](/dev-tools/backends/packslip.html#tool-options)                                                                                                                                                                                                                                                                                                  |
| Node.js                     | Checksums from `SHASUMS256.txt` and its OpenPGP signature, which must be present except on unofficial-builds                                                                                                                      | [`node.verify`](/configuration/settings.html#node.verify), [`node.gpg_verify`](/configuration/settings.html#node.gpg_verify)                                                                                                                                                                                                                                    |
| `npm:`                      | Sigstore provenance of the tool's own package, when it publishes one; only with the embedded aube package manager, and not for an unlocked install from a downloaded archive ([details](/dev-tools/backends/npm.html#provenance)) | [`npm.provenance`](/configuration/settings.html#npm.provenance)                                                                                                                                                                                                                                                                                                 |
| Go, Deno and Bun            | The SHA-256 checksum published with each release                                                                                                                                                                                  | [`go.skip_checksum`](/configuration/settings.html#go.skip_checksum), for Go                                                                                                                                                                                                                                                                                     |
| Swift on Linux              | OpenPGP signatures                                                                                                                                                                                                                | [`swift.gpg_verify`](/configuration/settings.html#swift.gpg_verify)                                                                                                                                                                                                                                                                                             |
| Zig                         | Minisign signatures, always                                                                                                                                                                                                       | None                                                                                                                                                                                                                                                                                                                                                            |
| Precompiled Ruby and Python | GitHub artifact attestations                                                                                                                                                                                                      | [`ruby.github_attestations`](/configuration/settings.html#ruby.github_attestations), [`python.github_attestations`](/configuration/settings.html#python.github_attestations)                                                                                                                                                                                    |

These checks are on by default. Setting the global
[`github_attestations`](/configuration/settings.html#github_attestations) or
[`slsa`](/configuration/settings.html#slsa) setting to `false` turns that check
off for the `aqua:` and `github:` backends. For precompiled Python and Ruby,
`github_attestations` is only the default, and an explicit
`python.github_attestations` or `ruby.github_attestations` overrides it.

mise verifies OpenPGP, Cosign, Minisign, SLSA and attestations itself, so it
needs no `gpg`, `cosign` or `gh` executable. If a check fails, read the
underlying error before you turn a setting off; see
[checksum errors](/errors.html#checksum-mismatch).

A [lockfile](/dev-tools/mise-lock.html#provenance-and-security) records checksums
and the provenance mise verified, and later installs reuse that result instead
of checking again. Set
[`locked_verify_provenance`](/configuration/settings.html#locked_verify_provenance)
or turn on [paranoid mode](/paranoid.html) to re-verify on every install.
Neither re-checks a tool that is already installed. The `npm:` provenance check
is not reused from the lockfile: where the table above says it applies, it runs
each time mise installs the tool. The lockfile records the repository the
provenance names, and a later install of that version must show the same
repository; see [npm provenance](/dev-tools/backends/npm.html#provenance).

mise checks its own releases too: `mise self-update` verifies each release's
signature before it replaces the binary. See
[self-update verification](/dev-tools/packslip-verification.html#self-update)
for the checks and [Updating mise](/installing-mise.html#updating) for the
commands.

## Software bill of materials

[`mise sbom`](/cli/sbom.html) prints a [CycloneDX](https://cyclonedx.org/) 1.6
JSON document of the tools a project uses, for a security or compliance process
that asks for one:

```sh
mise lock
```

```sh
mise sbom --no-global > mise.cdx.json
```

It covers the same tools as [`mise audit`](/cli/audit.html), which checks them
for known vulnerabilities, and takes the same `--monorepo` and `--no-global`
flags. Without `--no-global` it also lists the tools of your global config. A
tool whose [`os`](/dev-tools/#tool-options) excludes the machine you run
it on is left out, with a warning.

Each tool version is one component. The same version from two sources, such as
two registries set with tool options, is two, and `mise:option:*` properties say
which:

| Field                | Content                                                                                  |
| -------------------- | ---------------------------------------------------------------------------------------- |
| `name`, `version`    | The name in your config and the version it resolves to                                   |
| `purl`               | The [package URL](https://github.com/package-url/purl-spec), when the tool has one       |
| `externalReferences` | A `distribution` for each locked artifact (URL, hash, platform) and the `vcs` repository |
| `properties`         | `mise:backend`, `mise:requested`, `mise:source`, `mise:locked`, provenance and signer    |

For example, the jq entry of a project that asks for `"github:jqlang/jq" = "1.7"`
and has locked Linux, shortened:

```json
{
  "type": "application",
  "bom-ref": "pkg:github/jqlang/jq@jq-1.7",
  "name": "github:jqlang/jq",
  "version": "1.7",
  "purl": "pkg:github/jqlang/jq@jq-1.7",
  "externalReferences": [
    { "type": "vcs", "url": "https://github.com/jqlang/jq" },
    {
      "type": "distribution",
      "url": "https://github.com/jqlang/jq/releases/download/jq-1.7/jq-linux-amd64",
      "comment": "linux-x64",
      "hashes": [{ "alg": "SHA-256", "content": "5942c9b0…" }]
    }
  ],
  "properties": [{ "name": "mise:source", "value": "mise.toml" }]
}
```

**Platforms.** The document lists the artifacts of every platform in
[`mise.lock`](/dev-tools/mise-lock.html), not only the current one, so it
describes what the project can install wherever it is generated. Run
[`mise lock`](/cli/lock.html) first: a tool without a lockfile entry is listed
with no artifacts and `mise:locked` set to `false`.

**Versions that do not resolve.** When mise cannot tell which version a request
means, the tool is listed without one and the command exits with status 1. That
is so for a rolling channel that cannot be looked up, and for an asdf or vfox
plugin that is not installed, unless `mise.lock` records the version or that
version is installed.

**Package URLs.** npm, pipx, cargo, gem and dotnet tools get the URL of their
registry package; `go:` tools of their module, taken to end before `/cmd/`; tools
released from GitHub (github, aqua, packslip) and the core node, python, deno,
bun and erlang of their repository and release tag; core go is
`pkg:golang/stdlib`. The release tag is the one `mise.lock` downloads from, or
else the one the tool's version list records; when mise cannot tell it, such as
offline with nothing locked, the URL has no version. GitLab releases use
`pkg:generic` with a `vcs_url`. Other tools, and packages from a private
registry, have none and are listed all the same.

**Limits.** The document lists what mise installs, not what is inside it: the
dependencies of an npm or Python package or of a conda environment are not
listed, and neither are licenses. Its dependency completeness is marked
`unknown`. Download URLs have logins and credential parameters removed (for a
forge on a custom API, the URL is the API one mise downloads from), and
config paths are given relative to the repository, or to `~`.

## Minimum release age

mise skips versions published more recently than a cutoff when it picks a
version for a request such as `node@24` or `latest`. The default cutoff is 24
hours. The delay gives the community time to notice a compromised release; it
does not make an older release trustworthy.

```toml
[settings]
minimum_release_age = "7d" # raise the default 24h delay to 7 days
```

[`minimum_release_age`](/configuration/settings.html#minimum_release_age)
accepts relative durations (`7d`, `6mo`, `1y`) and dates (`2024-06-01`,
`2024-06-01T12:00:00Z`). Set `0s` to turn the delay off.

### What each backend can hold back {#which-backends-have-a-default}

Without a configured value, mise applies the 24-hour default to every backend.
Use [`minimum_release_age_excludes`](/configuration/settings.html#minimum_release_age_excludes)
to leave a tool or backend out.

A backend can filter only versions it knows a release date for:

| Capability                                       | Backends                                                                                                                        |
| ------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------- |
| Filter the tool's own versions                   | Backends that report release dates, such as `aqua:`, `cargo:`, `github:`, `gitlab:`, `go:`, `npm:`, `pypi:` and most core tools |
| Filter dependencies resolved during installation | `conda:`, `npm:` and `pypi:` (`pipx:` is an alias)                                                                              |

Versions without a release date are not filtered. When mise installs one it
warns that the cutoff could not be checked, so you know that version was not held
back. Switch to a backend that reports dates, or exclude the tool to silence the
warning.

Node.js releases are listed under the day their first file was built, which for
a security release can be days before it is published. For a release listed
within the 30 days before the cutoff, mise reads when it was published from the
`Last-Modified` header of its `SHASUMS256.txt` on
[`node.mirror_url`](/configuration/settings.html#node.mirror_url), and compares
the cutoff with that. If the header cannot be read, or is more than 30 days
after the listed date (as on a mirror that uploaded the file again), mise uses
the listed date, and warns at install when the header could not be read.

A version that comes from a git tag rather than a release, such as an `aqua:`
package with the `github_tag` version source, is dated by the committer date of
the tagged commit. Whoever pushes the tag sets that date, so a new tag on a
backdated commit passes the cutoff at once. To avoid picking up a new tag
automatically, review a version first, then pin it exactly or record it in
[`mise.lock`](/dev-tools/mise-lock.html). An `aqua:` package that downloads its
files from GitHub releases is dated by when the tag's release was published,
even when it lists versions from tags.

A branch of a [declared skill](/dev-tools/packslip-resources.html#upgrading-declared-skills)
is held back the same way, by committer dates, which whoever pushes sets too.
Review a skill's changes before committing the new commit in `mise.lock`.

Backends other than `conda:`, `npm:` and `pypi:` can hold back the tool's own
version, but not the dependencies its installer or compiler fetches. See the
[npm](/dev-tools/backends/npm.html) and [PyPI](/dev-tools/backends/pypi.html)
backend pages for how they pass the cutoff to their package managers. `conda:`
solves the environment without the packages released after the cutoff, so a new
build of an older version of the tool or of a dependency is held back too (see
[the exception for exact versions](#what-the-cutoff-applies-to)). A
package's release date is when the channel indexed it, or, when the channel does
not record that, the build time its builder recorded. A package with neither is
kept.

### What the cutoff applies to

The cutoff applies when mise has to choose a version, for a prefix such as
`node@24` or for `latest`. These are not filtered:

- An exact version such as `node@24.0.0`. For `conda:`, an exact version names
  no build and no dependency, so its solve still leaves out packages released
  after the cutoff where older ones do. A version that has an older build is
  installed from it. A version with none is installed from its newer builds. If
  those cannot be solved with older dependencies, newer ones are allowed, and
  mise then drops each one it can without bringing in another.
- A version recorded in [`mise.lock`](/dev-tools/mise-lock.html), so a reviewed
  selection stays reproducible while the release is inside the window. `npm:`
  and `pypi:` still apply the cutoff to transitive dependencies that the lockfile
  does not record. Installing a platform recorded in the lockfile does not solve
  again, but `conda:` does solve for `mise lock` and for a platform the lockfile
  lacks. A `latest` or prefix request gets no exception there, so that solve can
  fail if the platform only has builds of the recorded version inside the cutoff.
- An installed version that matches the request. The cutoff limits which new
  versions mise downloads; it does not deactivate one you have. `mise lock` with
  a configured cutoff, rather than the default, re-checks installed matches.

Two release tags can spell one version, such as `2.0.0` and `v2.0.0`. For
`github:`, `gitlab:` and `forgejo:` tools, a version the cutoff chose is
installed from a release of it that is older than the cutoff. If the only
release mise finds for it is newer, the install fails instead.

For `packslip:` tools, mise compares the cutoff with the release's verified
transparency-log time; see
[packslip verification](/dev-tools/packslip-verification.html#minimum-release-age).
The installer script and `mise self-update` apply their own delay to mise
releases; see [Installer options](/installing-mise.html#installer-options) and
[Updating mise](/installing-mise.html#updating).

### Per-tool cutoffs and exclusions

Set `minimum_release_age` as a tool option to override the global value for one
tool:

```toml
[settings]
minimum_release_age = "7d"

[tools.trivy]
version = "latest"
minimum_release_age = "1d" # security scanner updates are time-sensitive
```

The `--minimum-release-age` flag on commands such as `mise install`, `mise use`,
`mise upgrade` and `mise lock` overrides both. The order is: the flag, then the
tool option, then the setting or the built-in default.

To take one newer release before it passes the cutoff, run the command with
`0s` for just that tool, for example `mise upgrade --minimum-release-age 0s gh`.
The flag applies to that command only. A version you install this way is not
downgraded by a later `mise upgrade` that resolves to an older release.

To exempt tools from the setting and the default, list them in
[`minimum_release_age_excludes`](/configuration/settings.html#minimum_release_age_excludes):

```toml
[settings]
minimum_release_age = "7d"
minimum_release_age_excludes = ["trivy", "npm:*"]
```

An entry can be a backend wildcard (`npm:*`), a tool short name (`trivy`) or a
full backend ID (`npm:prettier`). A tool option or the flag still applies to an
excluded tool. Exclusions from several config files are merged, so a project can
add to the global list without repeating it.

## Secrets

Keep secret values out of `mise.toml` and out of your shell where you can.
[mise secrets](/environments/secrets/fnox.html) (experimental) fetch values from a
secret manager and pass them only to the tasks that list them. sops and age
values are decrypted into the environment like any other `[env]` value. See
[Secrets](/environments/secrets/) to choose an approach, and
[redaction](/environments/secrets/#redaction) to mask values in task output and
CI logs.

A config whose tasks list `secrets` always needs trust, and safe mode refuses
mise secrets. The [environment cache](/configuration/settings.html#env_cache)
never stores an environment that includes age values, sops files or redacted
values.

## Reporting a vulnerability

Report vulnerabilities privately by email, as described in
[SECURITY.md](https://github.com/jdx/mise/blob/main/SECURITY.md), not in a public
issue or discussion. SECURITY.md also has a PGP key for encrypting the report.
Fixes go into the latest release only.
