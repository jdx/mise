---
description: "Choose between shell activation, shims and mise exec, and run the right tool version from editors and scripts."
---

# Shims

A shim is a small executable named after a tool's command, such as `node`.
When a program runs it, the shim asks mise which version the current directory
selects, loads that project's environment, and runs the real executable. Put
the shim directory on `PATH` for editors and other programs that never see an
activated shell.

## Choose how to use mise tools {#overview}

| Method                                                    | Environment applies to                              | Updates                                     | Use it for                              |
| --------------------------------------------------------- | --------------------------------------------------- | ------------------------------------------- | --------------------------------------- |
| [`mise activate`](/cli/activate.html)                     | Your current shell                                  | At each prompt and, in most shells, on `cd` | Interactive terminals                   |
| [`mise activate --shims`](#how-to-add-mise-shims-to-path) | Adds the shim directories to the shell's `PATH`     | Each time a shimmed command runs            | Editors, IDEs, GUI apps, login profiles |
| A shim                                                    | The program it launches and that program's children | Each time it runs                           | Commands found through `PATH`           |
| [`mise exec`](/cli/exec.html)                             | One command and its children                        | Once per command                            | Scripts and CI                          |
| [`mise run`](/cli/run.html)                               | A task and its dependencies                         | Once per task                               | Named project commands                  |
| [`mise env`](/cli/env.html)                               | Prints assignments for another program to apply     | When you run it                             | Other environment tools                 |

Use `mise activate` in the shell you type into, so that `node` and `[env]`
variables follow you between projects. Use shims where a program needs a
stable path to a tool, such as an IDE configured with a Python executable;
[Shims vs PATH activation](#shims-vs-path) lists what they leave out. You can
do both: put `mise activate --shims` in a login profile and `mise activate` in
your interactive startup file, as shown in
[Add shims to PATH](#how-to-add-mise-shims-to-path). Set up activation from
[Shell setup](/shell-setup.html).

### Without activation or shims {#neither-shims-nor-path}

[`mise exec`](/cli/exec.html), [`mise run`](/cli/run.html), and
[`mise en`](/cli/en.html) load tools and environment variables without
changing any startup file:

```sh
mise exec -- node --version
mise run build # runs the task named build
```

This works in CI, scripts, and projects where you do not want to change shell
startup files. It needs `mise` on `PATH`, but no activation or shim directory.

## How shims work {#mise-activate-shims}

mise keeps two shim directories:

- Your user shim directory, `~/.local/share/mise/shims` (`%LOCALAPPDATA%\mise\shims`
  on Windows), set by [`shims_dir`](/configuration/settings.html#shims_dir).
- The system shim directory, `/usr/local/share/mise/shims`, for
  [system installs](/dev-tools/system-installs.html).

When you install a tool, mise adds a shim to the shim directory for every
executable the tool provides. On Unix each shim is a symlink to the `mise`
binary; on Windows it is a copy of the `mise-shim.exe` that ships beside
`mise.exe` by default (see
[`windows_shim_mode`](/configuration/settings.html#windows_shim_mode)). If an
update replaces `mise.exe` but leaves an older `mise-shim.exe` behind,
`mise doctor` and `mise reshim` report it, since every rebuilt shim would keep
the old launcher. Update mise with the package manager that installed it, or
run `mise self-update`, so both files are replaced, then `mise reshim --force`.

```sh
mise use node@24 npm:prettier@3
ls -l ~/.local/share/mise/shims/node
# ~/.local/share/mise/shims/node -> ~/.local/bin/mise
~/.local/share/mise/shims/prettier --version
```

On Windows, a tool may also provide PowerShell scripts. The shim for a `.ps1`
runs the script with `pwsh`, or with Windows PowerShell if `pwsh` is not
installed, so it works from `cmd` and other programs that cannot start a `.ps1`
themselves. Your PowerShell execution policy still applies.

A shim covers every installed version of its tool. Each time it runs, it reads
the config for the current directory, picks the version, sets that project's
`[env]` variables, and runs the real executable.

When a shim cannot find the configured version, it installs it, as long as
[`not_found_auto_install`](/configuration/settings.html#not_found_auto_install)
is on. Otherwise it runs the next executable with the same name on `PATH`. It
skips any executable that a lookup of that name on `PATH` passes before reaching
mise's shim, and runs one of those only if there is no other. So a wrapper
earlier on `PATH` that execs the shim reaches the program after the shim, not
itself again. That fallback is convenient for tools you also want outside mise, but for a command
the OS also ships, such as `python3` on Debian or Ubuntu, the shim can silently
run an unrelated system binary. Set
[`not_found_system_fallback`](/configuration/settings.html#not_found_system_fallback)
and `not_found_auto_install` to `false` to make an unresolved shim fail instead.

## Add shims to PATH {#how-to-add-mise-shims-to-path}

`mise activate --shims` prints the lines that put the shim directories and the
[command wrapper](#command-wrappers) directory on `PATH`. Add it to the startup
file that the program you care about reads, keeping your existing setup:

::: code-group

```sh [Bash: ~/.bash_profile]
# Use ~/.bash_login or ~/.profile instead if that is the file you already have.
eval "$(mise activate bash --shims)"
```

```sh [Bash: ~/.bashrc]
eval "$(mise activate bash)"
```

```sh [Zsh: ~/.zprofile]
eval "$(mise activate zsh --shims)"
```

```sh [Zsh: ~/.zshrc]
eval "$(mise activate zsh)"
```

```fish [Fish: ~/.config/fish/config.fish]
if status is-interactive
    mise activate fish | source
else
    mise activate fish --shims | source
end
```

:::

Login shells read the profile files, and interactive shells read `~/.bashrc`
and `~/.zshrc`. A login Bash reads only the first file it finds among
`~/.bash_profile`, `~/.bash_login`, and `~/.profile`, and it reads `~/.bashrc`
only if that file sources it. On Ubuntu and Debian, `~/.profile` usually
sources `~/.bashrc` and sets up `PATH`, so creating a new `~/.bash_profile`
stops `~/.profile` from loading. Add the line to the file you already have, or
make a new `~/.bash_profile` source `~/.profile`:

```sh [~/.bash_profile]
[[ -f ~/.profile ]] && source ~/.profile
eval "$(mise activate bash --shims)"
```

If `mise` is not on `PATH` when the profile runs, call it by its full path,
such as `eval "$($HOME/.local/bin/mise activate zsh --shims)"`, or add the user
shim directory directly. That line leaves out the system shim directory and
command wrappers:

```sh
export PATH="$HOME/.local/share/mise/shims:$PATH"
```

Editors and other GUI programs read these files only when they start, and some
desktop environments read the login profile only when you log in. Restart the
editor, or log out and back in, after the change. See
[IDE integration](/ide-integration.html) for editor-specific setup. A program
started by a scheduler, a service manager, or an IDE that does not read your
profile needs its own `PATH` setting, or can call `mise exec`.

On Windows, editors and other GUI programs do not read `$PROFILE`. Add
`%LOCALAPPDATA%\mise\shims` to your user `Path` as shown in
[Windows shells](/shell-setup.html#windows), and keep `mise activate pwsh` in
`$PROFILE` for PowerShell itself.

## Shims vs PATH activation {#shims-vs-path}

Shims cover the tools themselves. They do not set
[`[env]` variables](#env-vars-and-shims) in your shell, they run only the
install [hooks](#hooks-and-shims), and they make [`which`](#which) print the
shim. Use [PATH activation](#path-activation) for the shell you type into, and
shims for programs that do not start from it.

### PATH activation {#path-activation}

With [`mise activate`](/cli/activate.html), mise adds each selected tool's
`bin` directory to the front of `PATH`:

```sh
echo "$PATH"
# ~/.local/share/mise/installs/python/3.14.8/bin:/usr/local/bin:/usr/bin:/bin
```

mise sets `PATH` and `[env]` variables when the activation script runs, in
bash, zsh, fish, elvish, and PowerShell. Nushell and xonsh wait for the first
prompt or directory change. After that, mise refreshes the environment at each
prompt and, in shells with a [directory-change hook](#hook-on-cd), after each
`cd`. Child processes inherit the result.

By default, activation also keeps the shim directories on `PATH`, behind the
real tool directories, even in a directory with no `mise.toml`:

```sh
echo "$PATH"
# ~/.local/share/mise/shims:/usr/local/bin:/usr/bin:/bin
```

They let a command for a missing tool auto-install
([`not_found_auto_install`](/configuration/settings.html#not_found_auto_install),
on by default) and let [lazy tools](#lazy-tools) install on first use. See
[Keep shims out of mise activate](#activate-shims) to remove them.

### Directory changes {#hook-on-cd}

In most shells, mise also updates the environment when the directory changes,
not only when the prompt is drawn, so `cd ~/proj && node -v` uses the project's
version:

| Shell          | Updates on `cd`    | Mechanism                                               |
| -------------- | ------------------ | ------------------------------------------------------- |
| bash           | Yes                | Wraps `cd`, `pushd`, and `popd`, plus `PROMPT_COMMAND`  |
| zsh            | Yes                | `chpwd` hook                                            |
| fish           | Yes                | `--on-variable PWD` handler                             |
| elvish         | Yes                | `after-chdir` hook                                      |
| xonsh          | Yes                | `on_chdir` event                                        |
| PowerShell 7+  | Yes                | `LocationChangedAction`                                 |
| PowerShell 5.x | At the next prompt | Prompt hook only                                        |
| Nushell        | At the next prompt | `env_change.PWD` hook, which Nushell runs at the prompt |

In fish, set `mise_fish_mode` to `eval_after_arrow` to defer the update until
the next command starts, or to `disable_arrow` to update only at the prompt.

::: details Running several commands on one line

In PowerShell 5.x and Nushell, a one-line command keeps the tools of the
directory where the line started:

```sh
cd ~
cd ~/src/proj1 && node -v && cd ~/src/proj2 && node -v
```

Both `node -v` calls use the tools selected for `~`. Shims always resolve from
the current directory, so they handle this line correctly in every shell.

:::

### Environment variables {#env-vars-and-shims}

Reading an `[env]` variable in your shell works only under `mise activate`:

```sh
mise set NODE_ENV=production
echo "$NODE_ENV"
# production
```

A mise tool sees the variable either way. Activation exports it into the
shell, and a shim loads the environment before it runs the tool:

```sh
mise set NODE_ENV=production
node -p process.env.NODE_ENV
# production
```

`mise exec` and `mise run` load the environment even when a command needs no
mise tool. [Tasks](/tasks/) always run with it:

```sh
mise exec -- bash -c 'echo $NODE_ENV'
# production
```

### Hooks {#hooks-and-shims}

The `cd`, `enter`, and `leave` [hooks](/hooks.html) and
[`watch_files`](/hooks.html#watch-files-hook) run only with `mise activate`.
`preinstall` and `postinstall` run with shims too, because they run during
installation rather than from the shell.

### `which` {#which}

With shims, `which node` prints the shim's path, and `mise which node` prints
the real executable. With PATH activation, `which node` prints the installed
path:

```sh
which node
# ~/.local/share/mise/installs/node/24/bin/node
```

The path can go through a link named after the request, such as `node/24`,
rather than the resolved version. See
[install layout](/dev-tools/install-layout.html) for the experimental layout's
paths.

### Checking whether a tool is installed {#command-v}

With shims on `PATH`, `command -v node` succeeds even when `node` is not
installed or not active in the current directory, because the shim exists. A
script that uses `command -v` as its installed check therefore gets a false
positive. `which` and `whence` behave the same way.

Keep `command -v`, and ask mise only when it finds a shim. A shim is a symlink
to the `mise` binary, wherever
[`shims_dir`](/configuration/settings.html#shims_dir) or `system_shims_dir` puts
it. `command mise` skips the `mise` shell function that `mise activate` defines.
`mise which` exits non-zero unless the tool resolves in the current directory:

```sh [have.sh]
have() {
    p=$(command -v "$1") || return 1
    if [ -L "$p" ] && [ "$(basename "$(readlink "$p")")" = mise ]; then
        command mise which "$1" >/dev/null 2>&1
    else
        return 0
    fi
}

have prettier || echo "prettier is not installed"
```

Users without mise never take the `mise which` branch, so the same script works
for a team where only some people use mise. This example assumes symlink shims, so
it does not cover Windows. [Command wrappers](#command-wrappers) are also
symlinks to `mise`, and `mise which` does not resolve their names, so `have`
reports a wrapped command as missing even though running it works.

An unresolved shim can still run another executable with the same name later on
`PATH`, so `have` may report a tool as missing that the shim would run anyway.
Set `not_found_system_fallback` and `not_found_auto_install` to `false` to make
the shim fail in those cases too, unless a [lazy tool](#lazy-tools) can supply
it. See [How shims work](#mise-activate-shims).

### Performance {#performance}

PATH activation does its work at prompts and directory changes. Shims resolve
the environment each time a command runs, so a loop that calls a shim pays that
cost on every call. For example, this script resolves the environment 500
times:

```sh [benchmark.sh]
for i in {1..500}; do
    node script.js
done
```

Run it as `mise exec -- bash benchmark.sh` to resolve the environment once.
Child processes then find the real tool directories ahead of the shim
directory. A program launched by a shim passes the resolved environment on to
its children in the same way. A command wrapper in an activated shell pays the
cost once, see
[wrappers in an activated shell](#wrappers-in-an-activated-shell). See
[slow shell prompts](/troubleshooting.html#slow-shell-prompts) to diagnose
activation overhead. For a global tool that is called often,
[static shims](#static-shims) skip mise altogether.

### Scripts and shell startup files {#using-mise-in-rc-files}

A script never shows a prompt. After activation, it sees the environment that
the activation script applied, plus directory changes in shells with a
[`cd` hook](#hook-on-cd). It does not see config changes made while it runs.
Run `eval "$(mise hook-env -s bash)"` to refresh it, or run the command with
`mise exec`.

A shell startup file such as `~/.zshrc` is a script too. In bash, zsh, and
fish, a tool is available on the line after activation:

::: code-group

```sh [activate]
eval "$(mise activate zsh)"
node some_script.js
```

```sh [shims]
eval "$(mise activate zsh --shims)" # should be first
eval "$(mise activate zsh)"
node some_script.js
```

:::

In Nushell and xonsh, which apply the environment at the first prompt, put the
shims on `PATH` first or use `mise exec`.

## Rebuild shims with mise reshim {#mise-reshim}

mise adds and removes shims when it installs, upgrades, or removes a tool. Run
[`mise reshim`](/cli/reshim.html) when another program adds executables to an
existing installation, for example after a global package install. The Node.js
core tool does this for `npm install -g` through its
[`node.npm_shim`](/configuration/settings.html#node.npm_shim) wrapper; other
package managers have no such hook.

`mise reshim` only adds and removes shims. It does not fix a wrong version or a
broken installation; run it when a command you expect is missing from the shim
directory. `mise reshim --system` rebuilds the system shim directory.

The user shim directory can be a shared directory such as `~/.local/bin`:
`mise reshim` replaces or removes only entries it recognizes as mise shims.
Activation and hook-env treat the whole directory as a shim directory, though,
so use a dedicated [`shims_dir`](/configuration/settings.html#shims_dir) with
activation.

## Exclude commands from shims {#excluding-command-names}

Some commands are also provided by the OS, and other software on the machine
depends on getting the system one. [`shims.exclude`](/configuration/settings.html#shims.exclude)
keeps those names out of the shim directory. mise still installs and manages
the tool; it only skips the shim. This command adds the setting to your global
config:

```sh
mise settings shims.exclude=python,python3,pip,pip3
```

On Arch Linux, for example, `/usr/bin/python` is the distribution's interpreter
and its modules live in a matching `site-packages` directory. Without the
exclusion, entering a project that pins `python` changes which interpreter a
`#!/usr/bin/env python` script gets, and a `PKGBUILD` that calls `python`
during a build picks up the pinned version.

The next `mise reshim` removes excluded names, and lazy-tool bootstrap shims
and plugin-provided shims skip them too. Version-qualified shims stay, so
`python3.12` still resolves to the version a config selects. With no shim,
mise is out of that command's path and no longer loads config each time it
runs.

Excluding `python3` means `python3 -m venv` silently builds a virtualenv from
the system interpreter. Use the version-qualified command, such as
`python3.12 -m venv`, to get the mise-managed version. The setting affects only
shims: under `mise activate` without `--shims`, a tool's whole `bin` directory
joins `PATH`, so excluded names are still found there.

### Exclude one tool's commands {#exclude-tool-commands}

Set `exclude_bins` on a tool to skip shims for commands it ships that you never
run. It works with every backend, core tools included:

```toml
[tools]
node = { version = "lts", exclude_bins = ["install_tools", "nodevars"] }
java = { version = "temurin-21", exclude_bins = ["jabswitch", "jaccessinspector"] }
```

List command names without a path; `.exe` and `.cmd` are optional on Windows. A
comma-separated string works too, and a name the tool does not have is ignored,
so one list can serve every platform. Run `mise reshim` after changing the
option. Unlike `shims.exclude`, it leaves a command of the same name from
another tool alone.

All your projects share one shims directory, so a command loses its shim only
when every config that lists the tool, global config included, excludes it. If
a project lists `java = "21"` without the option, the shims stay. Use
`shims.exclude` in global config to drop a name whatever each project says.
While mise cannot read the config of a project it knows, because it is untrusted
or invalid, shims that already exist stay; `mise --debug reshim` names the file.
Only system config can exclude a command from a separate system shims directory.
Set the option under `[tools]`: in a task's own `tools`, it covers only the shims
of [lazy tools](#lazy-tools) that are not installed yet.

Like `shims.exclude`, this affects only shims. Under `mise activate` without
`--shims` the commands are still found in the tool's directory. The `github`,
`gitlab`, `forgejo` and `http` backends can keep commands off `PATH` too, with
an allow list: [`filter_bins`](/dev-tools/backends/github.html#filter-bins).

::: warning
Do not install shells such as `bash` or `zsh` with mise. Nearly every script
runs them by name, so a shim for one affects everything. Install them with your
system package manager, which [`mise bootstrap`](/bootstrap.html) can manage.
:::

## Run global tools without starting mise {#static-shims}

::: warning
Static shims are [experimental](/configuration/settings.html#experimental) and
not available on Windows yet.
:::

A shim loads your config each time it runs. For a global tool you call often, such
as `rg` or `jq`, set `shim = "static"` in global config:

```toml [~/.config/mise/config.toml]
[settings]
experimental = true

[tools]
ripgrep = { version = "latest", shim = "static" }
```

After `mise reshim`, the shim is a small `sh` script that starts the global
version directly. Editors, scripts and cron jobs that find tools through the
shims directory then skip mise's startup. Installing, upgrading or removing the
tool with mise updates the script.

A project that declares the tool still gets its own version. The script lists the
projects mise knows of that declare the tool, declare another tool with the same
command, wrap the command, or have a
[`[flake]` shell](/dev-tools/backends/nix.html#project-flake), and goes through
mise anywhere inside them. In a new project the shim runs the global version
until mise updates the script. If you use shims without shell activation, run
`mise trust` in the project after reviewing its config. With the requested
version already installed, the first invocation then uses the project version.
You can repeat `mise trust` in an already trusted project. Run it in each
checkout or nested project you use, even if it inherits trust. Running `mise install`,
`mise exec` or `mise reshim` there or entering it in an activated shell also
updates the script.
The same goes for a project whose `.miserc.toml` overrides config filenames or
selects [environments](/configuration/environments.html). What counts is the directory
the command starts in.

After `mise trust`, a
[version file](/configuration.html#idiomatic-version-files) such as `.nvmrc`
sends only the commands of the tools that can read it through mise, such as
`node` and `npm`. Every command goes through mise when the file's name does not
settle that, such as when a plugin may read the file, an alias changes one of its
tools, it is for Rust (`cargo install` adds commands outside the install), or
paranoid mode checks config. After a package manager adds a command to one of
these tools, as `pip install` does, run `mise reshim` so that static shims of the
same name notice it. mise does this itself for `npm install -g`.

Outside those projects the shim does not load any config, so it:

- does not set `[env]` variables, from global or project config
- does not check for [automatic updates](/dev-tools/#automatic-tool-updates)
- works in a project whose config is untrusted or broken, if mise has not seen it

It goes through mise when `MISE_ENV`, `MISE_AUTO_ENV`, `MISE_FLAKE` or the tool's
`MISE_<TOOL>_VERSION` is set, and when the global version has been removed. After
you edit global config by hand, run `mise reshim` to refresh the global version.
`mise trust` only registers projects with existing shims.

A tool keeps its ordinary shims when one of its commands is a script, as with
`npm`, when mise sets environment variables for it, as with Go and Java, or when
mise cannot work out what it runs.
`mise reshim` and `mise doctor` say which tools those are. The option has no
effect in project config, and [system shims](#mise-reshim) are never static.

## Run an installed version when none is configured {#fallback-to-installed}

A shim run in a directory where no config file selects its tool fails with
`No version is set for shim`, and names the `mise use -g` and `mise x` commands
that fix it, using an installed version. Set
[`shims.fallback_to_installed`](/configuration/settings.html#shims.fallback_to_installed)
to run the latest installed version instead:

```sh
mise settings shims.fallback_to_installed=true
```

It is off by default because the version it runs is one nobody chose. It never
replaces a tool a config file does select: a pinned version that is missing
still fails, as does a command named like a configured tool. It applies to Unix
shims; Windows `.exe` shims still fail with the one-line error.

## Shims in untrusted projects {#untrusted-config}

A shim never trusts a config. In a project whose config
[needs trust](/security.html#configuration-trust) and has none, it asks when it
can and otherwise fails, even for a tool only your global config declares.
Programs that start a tool without a terminal, such as an editor or a coding
agent running an MCP server in a fresh clone or worktree, hit that error.

To have shims leave untrusted config out instead, set
[`shims.untrusted_config`](/configuration/settings.html#shims.untrusted_config)
in global config:

```toml
[settings.shims]
untrusted_config = "skip"
```

The shim then warns on stderr and runs with the rest of your config. Nothing in
the skipped file applies, including its tool versions and `[env]`, so the tool
may run at a different version than the project asks for. Run `mise trust` there
to use the project's config.

## Keep shims out of mise activate {#activate-shims}

PATH activation puts real tool directories first. While
[`activate_shims`](/configuration/settings.html#activate_shims) is on (the
default), it also keeps the user and system shim directories on `PATH` behind
them, so running a missing tool's command can still install it. With
`not_found_auto_install` on (also the default) this applies whether or not the
current directory has any tools; with it off, the shims stay only while a
[lazy tool](#lazy-tools) is declared. To remove the shim directories from
activation entirely, run `mise settings activate_shims=false` and restart
your shell. See [`activate_shims`](/configuration/settings.html#activate_shims)
for what stops working. [Command wrappers](#command-wrappers) keep working,
because they use their own directory, and an explicit `mise activate --shims`
still adds the shims.

## Lazy tools {#lazy-tools}

Set `lazy = true` on a tool to install it the first time one of its commands
runs instead of during `mise install`:

```toml [mise.toml]
[tools]
node = { version = "24", lazy = true }
```

For registry tools, mise creates bootstrap shims from the registry's command
list. A tool with an explicit backend, or one that is not in the registry,
names its commands with `lazy_bins`:

```toml [mise.toml]
[tools]
"github:example/acme" = { version = "1.2.3", lazy = true, lazy_bins = ["acme", "acmectl"] }
```

Running one of a lazy tool's commands installs it, plus any configured tools it
[depends](/dev-tools/tool-options.html#tool-dependencies) on that are missing, and then runs the
command. Nothing else is installed. This works even when
`not_found_auto_install` is off. A lazy declaration never overrides a
higher-precedence config that selects the same tool without `lazy`.

A bare `mise install` skips lazy tools, and a bare `mise upgrade` skips the ones
that are not installed yet. `mise install --include-lazy` installs them all now,
and `mise install node` or `mise upgrade node` installs one. `mise outdated`
still lists them, marked `[MISSING] (lazy)`. After installation,
`mise activate` puts the real tool ahead of its shim, so later calls cost
nothing extra. `mise activate --shims` keeps dispatching every call through
mise.

Tasks, `mise exec`, and `mise env` add the bootstrap shims behind the tool
directories whenever the toolset has a lazy tool, so a task installs a lazy
tool the first time it runs one of its commands. `mise run` does not install
lazy tools ahead of time. `mise use` rebuilds shims when it changes a lazy
declaration; run `mise reshim` after editing one by hand.

The shims directory serves every project, so `mise reshim` in one project keeps
the bootstrap shims of lazy tools that other projects declare. The next
`mise reshim` removes them once the config that declares the tool drops it or is
deleted, or once nothing can use it there because of
[`disable_tools`](/configuration/settings.html#disable_tools),
[`enable_tools`](/configuration/settings.html#enable_tools),
[`disable_backends`](/configuration/settings.html#disable_backends) or
[`enable_backends`](/configuration/settings.html#enable_backends). Reshim goes by
the config files of each project, so a project that sets `disable_tools = []`
keeps the shim of a tool that global config disables. A variable such as
`MISE_DISABLE_TOOLS` narrows one command, so it never removes the shim of a tool
that the config files allow. If mise cannot tell which lazy tools another project's config declares,
for example because the file is not valid TOML, reshim keeps every existing shim
until it can.

In [safe mode](/security.html#safe-mode), lazy tools in project config get no
bootstrap shims and do not install on first use. Neither does a lazy option
that a project's `[tool_alias]` adds to a tool in global config.

## Command wrappers {#command-wrappers}

A command wrapper keeps a command's name but runs another program. For example,
to have `terraform` run OpenTofu:

```toml [mise.toml]
[tools]
opentofu = "1"

[wrappers]
terraform = "tofu"
```

Run `mise reshim` after adding or removing a wrapper. Wrappers work with both
`mise activate` and `mise activate --shims` and take precedence over an
executable with the same name. The wrapper directory is the first entry of the
`PATH` that `mise exec`, tasks and `mise env` set, ahead of directories you list
before mise's shims, such as `~/.cargo/bin`, so a script or build tool started
there also gets the wrapper. If the configured tool that provides the
wrapper's command is missing, the wrapper installs it first, as that command's
own shim would, subject to `not_found_auto_install` unless the tool is lazy.

The table form inserts arguments before the user's own, and can set
environment variables:

```toml [mise.toml]
[tools]
uv = "latest"

[wrappers.python]
command = "uv"
args = ["run", "python"]
```

A wrapper can also name its own command, to set environment variables or add
arguments only when that command runs. The command keeps its name, so your
shell's completion for it keeps working, and the variables are not exported
into your shell:

```toml [mise.toml]
[tools]
rclone = "latest"

[wrappers.rclone]
command = "rclone"
env = { RCLONE_CONFIG = "{{ config_root }}/rclone.conf" }
```

The programs that `rclone` starts inherit the variables. A wrapper that names
itself needs `args`, `env` or [`daemons`](#wrapper-daemons).

When Rust comes from rustup or the system rather than mise, this routes every
`cargo` call through [Mr Boxington](https://mr-boxington.jdx.dev/):

```toml [mise.toml]
[tools]
mr-boxington = "latest"

[wrappers.cargo]
command = "mbx"
env = { MBX_CARGO_SHIM_MODE = "1" }
```

`command`, `args`, `env` and `daemons` values are [templates](/templates.html), so a wrapper
can use `vars`, `env`, `config_root` and functions such as `join_path`. Relative paths
in functions such as `read_file` resolve from the directory of the file that declares
the wrapper. `command` sees only `vars`, `config_root`, `config_source` and the process
environment, because it may be what installs the project's tools:

```toml [mise.toml]
[wrappers.foo]
command = "foo-real"
env = { FOO_HOME = "{{ [xdg_data_home, 'foo'] | join_path }}" }
```

In `args`, `env` and `daemons` values, `argv` is the list of arguments the user typed after the
command name. It does not include the wrapper's own `command` or `args`, which still
come first; the user's arguments are forwarded unchanged. `argv[0]` on an empty list
is not an error; it compares unequal. For example, to run `rails test` with
the `test` secrets profile and everything else with `development`:

```toml [mise.toml]
[wrappers.rails]
command = "fnox"
args = [
  "--profile={{ 'test' if argv[0] == 'test' else 'development' }}",
  "exec", "--", "rails",
]
```

`rails test models/user_test.rb` runs `fnox --profile=test exec -- rails test
models/user_test.rb`, and plain `rails` runs `fnox --profile=development exec -- rails`.
`argv` can also pick an `env` value:

```toml [mise.toml]
[wrappers.myserver]
command = "myserver-real"
env = { RUST_LOG = "{{ 'debug' if '--verbose' in argv else 'info' }}" }
```

A literal <span v-pre>`{{`</span> or <span v-pre>`{%`</span> in a value, such as Docker's
<span v-pre>`{{.Names}}`</span> format string, is parsed as a template. Wrap it
in a raw block:

```toml [mise.toml]
[wrappers.docker]
command = "podman"
args = ["ps", "--format", "{% raw %}{{.Names}}{% endraw %}"]
```

While a wrapper's command runs, that wrapper is skipped for the command and
everything it starts, so `mbx` finds the real Cargo: mise-managed Rust when
configured, otherwise rustup or the system installation. For mise-managed Rust,
the [Rust guide](/lang/rust.html#share-cargo-builds-with-mr-boxington) sets this
up with the `mr_boxington` tool option and the `mr-boxington` tool.

The `cargo`, `npm` and `pipx` backends run their install commands without command
wrappers on `PATH`, so a `cargo` wrapper does not take over the `cargo install` that
a `cargo:` tool runs. A tool's `postinstall` hook keeps the wrapper directory where
your `PATH` already has it, behind the tool's own directories.

All projects share one wrapper directory. A shim that another project's wrapper left
there does nothing in a project that does not wrap that command: the command runs as
it would without the shim, with the `PATH` and environment the shim was started
with, so a directory you list before mise's shims still wins over a mise tool, and
the shim does not run `auto_update` for a tool of that name.
The exception is a Windows `exe` or `file` shim, which runs the command with
`mise exec`, and that looks mise's tools up first.

Other wrappers still apply. If `pnpm` and `node` are both wrapped, a script that
`pnpm` runs gets the `node` wrapper, with its `args` and `env`, while `pnpm`'s own
lookups of `pnpm` reach the real tool. mise records the running wrappers in the
`__MISE_ACTIVE_WRAPPERS` environment variable.

Tool shims on `PATH` stay available to wrapped commands. For example, with Cargo
wrapped by mbx, `cargo mutants` can install `cargo-mutants` on first use when it
is configured as a lazy tool.

### Start daemons before a wrapped command <Badge type="warning" text="experimental" /> {#wrapper-daemons}

`daemons` starts [project daemons](/daemons.html) before the command runs and waits
until they are ready. It takes the names a task's
[`daemons`](/daemons.html#tasks-that-require-daemons) takes: one name, a list, or `true`
for every daemon the project declares.

```toml [mise.toml]
[daemons]
postgres = "18"

[wrappers.psql]
command = "psql"
daemons = "postgres"
```

When only some calls need a daemon, use a table of daemon names, each with `true`, `false`
or a template that renders to one of them. Here `mycli chat` starts Ollama, and every
other `mycli` command runs without it:

```toml [mise.toml]
[daemons.ollama]
run = "exec ollama serve"
port = 11435
env.OLLAMA_HOST = "http://127.0.0.1:{{ port }}"
ready_cmd = "curl -fsS http://127.0.0.1:$PORT/"

[wrappers.mycli]
command = "mycli"
daemons = { ollama = "{{ argv[0] == 'chat' }}" }
env.OLLAMA_HOST = "http://127.0.0.1:{{ env.OLLAMA_PORT }}"
```

A daemon that is already running is reused, and it keeps running after the command exits:
stop it with `mise daemons stop`. There is no `stop = "after"` as there is for tasks.
If a daemon does not start, the command does not run. Waiting for a daemon that is
running but not ready yet, for example because an earlier call was interrupted, needs
pitchfork 2.34.0 or later; an older one runs the command at once.

Names mean the daemons of the project you call the wrapper in, wherever the wrapper is
declared. The command gets that project's environment too, so when a subproject overrides
a daemon, the one that starts is the one its port variables are for.

A wrapper that runs inside a daemon, or in a daemon's `ready_cmd`, starts no daemons; use
the daemon's `depends` instead. Shell completion does not start daemons either.

### Wrappers in an activated shell {#wrappers-in-an-activated-shell}

A wrapper is a shim, so a call loads the config and resolves every tool before
it runs its command. In a shell with `mise activate` the prompt has already done
that work. The first call of a wrapper there remembers the command it ran, and
later calls run it directly with the same arguments and environment. A call
loads the config again when any of these changed:

- a config file, a lockfile, a `[[watch_files]]` file or the installed tools,
  even before the next prompt
- a `MISE_*` environment variable
- the directory: only calls from the prompt's directory are remembered
- `PATH`, or a variable the config sets, as in `FOO=bar cargo build`

Some wrappers are never remembered, and load the config on every call:

- a wrapper whose `command`, `args` or `env` is a template
- a wrapper with `daemons`, which can have stopped since
- a wrapper in a config that sets a variable to a value the shell does not
  hold, such as an `[env]` template that renders differently each time
- a wrapper called while a configured tool version is not installed, unless
  that tool is [lazy](#lazy-tools), while a tool has `auto_update` on, or with
  a [sandbox](/sandboxing.html) setting

A remembered call gives the command the environment the prompt built. An `[env]`
template that reads another variable is therefore not rendered again when you
change that variable by hand, as for any other command in an activated shell.
It also runs the same file as before, so a program of the same name added to
an earlier `PATH` directory is found once something above changes.

Set [`shims.wrapper_cache`](/configuration/settings.html#shims.wrapper_cache) to
`false` to load the config on every call. `mise cache clear` forgets what was
remembered. This does not apply on Windows or with `mise activate --shims`.
