---
description: Use man pages, shell completions, and agent skills from packslip releases, plus declare completions for tools from other backends.
socialDescription: Version-matched man pages, completions, and agent skills from packslip releases.
---

# Man pages, completions, and skills

Tools installed with the [packslip backend](/dev-tools/backends/packslip.html)
can ship man pages, shell completions, and agent skills that follow the tool
version active in each project. The publisher declares them in the release
manifest. You can also [declare completions](#declared-completions) for tools
from other backends, and manage agent skills from tools, Git repositories, npm
packages, or local directories on the [Agent skills](/dev-tools/skills.html)
page.

## Man pages

When an installed tool's manifest declares a static `man` resource, mise adds
the tool's man pages to `MANPATH` while that tool version is active. This works
in an activated shell and in the environments that `mise exec`, `mise run`, and
`mise env` create. Switching projects selects the matching version's pages.

mise keeps these pages under `.mise-packslip/man` in the tool's installation and
prepends that directory to an existing `MANPATH`. When `MANPATH` was unset, mise
keeps the operating system's default manual-page locations. If an installation
has no `.mise-packslip/man` directory although its release declares man pages,
reinstall it once (`mise install --force TOOL@VERSION`).

Man pages can come from the release archive, a separately signed release asset,
or the source repository at the release commit. A file such as `tool.1` is
placed under `man1`, and compressed pages such as `tool.5.gz` also work. mise
does not install man pages that would need a generator command (`exec`) or that
exist only as a `cli-spec`.

## Completions

Completions work in zsh, bash, fish, and PowerShell, and they follow the tool
version active in each project, so you never reinstall them after switching
versions.

### Use completions

Registering completions adds time to shell startup and to each directory change,
so [shell activation](/shell-setup.html) only does it when you ask. Add
`--completions` to the line in your startup file:

::: code-group

```sh [bash]
eval "$(mise activate bash --completions)"
```

```sh [zsh]
eval "$(mise activate zsh --completions)"
```

```sh [fish]
mise activate fish --completions | source
```

```powershell [PowerShell]
(&mise activate pwsh --completions) | Out-String | Invoke-Expression
```

:::

Or turn it on for every shell with
[`activate_completions`](/configuration/settings.html#activate_completions), and
restart your shell:

```sh
mise settings activate_completions=true
```

mise registers completions only in an interactive shell. Scripts, and commands
that an AI agent runs, never get them, even when they load the same startup file.
In PowerShell, mise registers them the first time you press Tab.

A tool's completions are then available whenever the tool is active in your
project:

```sh
mise use packslip:github.com/jdx/hk
mise exec -- hk --version
```

Then type `hk` and press Tab. hk ships native completion scripts, so no extra
setup or `usage` install is needed. mise registers a loader in the shell and
reads the publisher's script only when you complete a command. Switching
projects or tool versions selects the matching completion, and leaving the
project removes its registration.

In zsh, registration needs `compdef`. If it is not defined yet, activation runs
`compinit -i` itself. A plugin manager that defers `compinit` (zinit, for
example) can turn that off with
[`packslip.compinit`](/configuration/settings.html#packslip.compinit) set to
`false`; mise then skips registration until `compdef` exists.

### Manual setup without shell activation

Without shell activation, mise can install a completion file for a tool whose
manifest declares completions. Replace `TOOL` with the executable's name:

| Shell      | Command                                            |
| ---------- | -------------------------------------------------- |
| zsh        | `mise completion zsh --tool TOOL --install`        |
| bash       | `mise completion bash --tool TOOL --install`       |
| fish       | `mise completion fish --tool TOOL --install`       |
| PowerShell | `mise completion powershell --tool TOOL --install` |

Follow any one-time setup the command prints, then load the completion file or
start a new shell. mise writes the completion file but does not edit your shell
configuration, and it does not overwrite an existing file it did not create
unless you pass `--force`. The installed file calls mise when you complete a
command, so after you change directories or run `mise use`, the next completion
uses that directory's active version.

To print a completion script without installing it, leave out `--install`:

```sh
mise completion zsh --tool TOOL
```

`--tool` accepts the executable name (`hk`) or the tool identifier
(`packslip:github.com/jdx/hk`). With `--install`, pass the executable name,
because the installed file is named after it. If a release contains several
commands, name the one you want to complete. Without `--tool`,
[`mise completion`](/cli/completion.html) generates completions for mise itself.

<span id="static-files-usage-specs-and-generated-scripts"></span>

### Generated completions

A publisher can provide a completion file, a static usage CLI specification, or
a command that generates either one. mise prefers a completion file, then a
static specification, then the command. A completion derived from a usage
specification uses the engine built into mise, so you do not need to install
`usage`.

If a completion needs the publisher's generator command, mise runs it on demand
and caches successful output for the installed version, executable, and shell.
That can happen during tab completion or a direct `mise completion --tool` run,
but not at shell startup. Static completion files are read in place, without
writing a cache, so they also work from read-only or shared installs.
[`packslip.exec`](/configuration/settings.html#packslip.exec) applies only
during installation; it does not stop on-demand completion generation.

### Completions for tools from other backends {#declared-completions}

A tool installed with another backend, such as `aqua:` or `github:`, has no
manifest to declare its completions. In `[completions]`, give each command a
script file or a command line that prints the script. This feature is
experimental, so turn on
[`experimental`](/configuration/settings.html#experimental) first.

```toml
[settings]
experimental = true

[tools]
kubectl = "1.35"

[completions]
kubectl = "kubectl completion {shell}"
```

With [completions on](#use-completions), `kubectl` then completes as a packslip
tool does: mise registers a loader while a tool that provides `kubectl` is
active, completes with the version active in the current directory, and removes
the registration when you leave the project. Without activation,
`mise completion zsh --tool kubectl --install` installs a completion file as in
[manual setup](#manual-setup-without-shell-activation).

Each key names a command. Unless you specify an [absolute script path](#system-completions),
an entry does nothing until an active tool provides that command. So you can declare the commands you use once, in
your global config, and each completes in the projects that have its tool.
Files combine per command and the nearest file wins, so a project can replace
an entry of your global config.

`{shell}` stands for `bash`, `zsh`, `fish`, or `powershell`. When the command
does not print a script for all four, list the shells it supports. In the other
shells mise registers nothing for the command, so they keep the completion they
already had:

```toml
[settings]
experimental = true

[completions]
scw = { run = "scw autocomplete script shell={shell}", shells = ["bash", "zsh", "fish"] }
```

Before committing `file` or `files` to a shared mise.toml, upgrade every client
that reads it. Older versions that support only `run` reject the whole config
even with experimental completions off. For mixed versions, keep these entries
in your own global config or use the registry default.
Before rolling back to an older client, remove the file declarations from any
config it reads or replace them with supported commands.

For a tool that ships completion scripts in its archive, use `file`. mise
replaces `{shell}` in the path with the shell name.

```toml
[completions]
hyperfine = { file = "autocomplete/hyperfine.{shell}", shells = ["bash", "fish"] }
```

Use `files` when the names differ by shell. Only the listed shells use this entry.

```toml
[completions.hyperfine.files]
bash = "autocomplete/hyperfine.bash"
fish = "autocomplete/hyperfine.fish"
powershell = "autocomplete/_hyperfine.ps1"
zsh = "autocomplete/_hyperfine"
```

For tool completions, paths are relative to the directory containing the active executable after
following symlinks. Both the executable and the script must resolve inside the
tool installation. When you press Tab, mise reads the script for that version
without running the tool. If the file is missing, the shell keeps its previous
completion. The shell loads the script from its own path, so a script can find
files next to itself. The shell runs the script, so use files you trust.

Some tools print their completion script when an environment variable is set,
not when they are given arguments. CLIs built on Python's Click, for example,
print it for `_TOOL_COMPLETE={shell}_source tool`. Set such variables in
`env`. mise sets them only for the command that prints the script, and `{shell}`
stands for the shell in their values as it does in `run`:

```toml
[settings]
experimental = true

[tools]
"github:microsoft/apm" = "latest"

[completions]
apm = { run = "apm", env = { _APM_COMPLETE = "{shell}_source" }, shells = ["bash", "zsh", "fish"] }
```

`run` still starts with the tool's own executable; a variable is not set by
running `env`. A variable in `env` replaces one of the same name in the
environment mise runs the command in. `PATH` is the exception: mise sets it for
the command, so `env` cannot.

mise caches the printed script and runs the command again when the tool's
executable changes. When the script also depends on other files, such as the
TypeScript modules a local CLI imports, list them in `sources`:

```toml
[settings]
experimental = true

[tools]
"github:example/mycli" = "path:."

[completions]
mycli = { run = "mycli --completions {shell}", sources = ["src/**/*.ts", "package.json"] }
```

The next time you press Tab after one of these files is changed, added, or
removed, mise runs the command again. Entries are paths or glob patterns, matched
as in a task's [`sources`](/tasks/incremental-builds.html#sources), and an entry that
starts with `!` excludes files. They are relative to the
[config root](/configuration.html#config-root), not to the directory you are in. mise
checks the files each time it completes the command, so keep the patterns
narrow. `sources` works only with `run`, because mise reads a `file` each time.

mise versions without `sources` reject a config that uses it, so upgrade every
client that reads a shared mise.toml first.

`false` turns a command's completions off, whether a parent config declares
them or a packslip release ships them:

```toml
[settings]
experimental = true

[completions]
kubectl = false
```

A declared command takes the place of the completion a packslip release ships
for the same command and shell.

#### Completions from the registry {#registry-completions}

For some of the tools in mise's [registry](/registry.html), the registry entry
already says how the tool prints its completions. With `experimental` and
[completions](#use-completions) on, a tool you install by its registry shorthand completes with no `[completions]` entry:

```toml
[settings]
experimental = true

[tools]
kubectl = "1.35"
uv = "latest"
```

Here `kubectl`, `uv`, and `uvx` complete, because `registry/kubectl.toml` and
`registry/uv.toml` each have a `completions` table. The
[registry guide](/contributing/registry.html#completions) describes the key.

Without `experimental`, `mise completion SHELL --tool COMMAND` says that the
registry's completion needs it. `--install` still installs the file, and warns
when it can tell that there is no script to load for the active version. It does
not run the tool to find out.

The registry gives the command line that the tool's latest release takes. An
older version may not have that command, or not for your shell. mise then has
no script for it, and when you press Tab the completion the command had in
that shell before mise registered its own takes over again. The same holds for
a command line mise does not run, such as one that starts with another program.
`mise completion SHELL --tool COMMAND` exits with status 3 in those cases, so
the loader can tell them from a failure that may pass, such as a timeout. After
one of those the previous completion answers as well, and the loader asks mise
again at the next prompt.

The registry is the default, not the last word. For one command and shell, mise
uses your `[completions]` entry if there is one (`false` turns the command
off), then the completion a packslip release ships, then the registry. A tool
you name by a backend, such as `aqua:kubernetes/kubernetes/kubectl`, does not
use the registry entry of the shorthand, so declare its command in
`[completions]`.

mise runs the command when the shell completes `kubectl`, not at a prompt or
while registering the loader, and caches the script it prints for that version
of the tool. It does not pass the command to a shell. It splits the line into
words and runs the first word, which must be an executable of the tool that
provides the completed command, in a temporary directory with no stdin and
under the [limits of a publisher's command](#resource-selection-and-command-execution).
[Safe mode](/security.html#safe-mode) ignores `[completions]` in project
config.

### Completions for system commands {#system-completions}

For a command installed by [bootstrap packages](/bootstrap/packages/) or
another package manager, give the absolute path to a trusted completion
script in your **global** `~/.config/mise/config.toml`. For example, if the
Docker Desktop cask linked `_docker` under the default macOS prefix, use

```toml
[settings]
experimental = true

[completions.docker.files]
zsh = "/opt/homebrew/share/zsh/site-functions/_docker"
```

With [completions on](#use-completions), zsh loads the script on Tab. You can inspect it with
`mise completion zsh --tool docker`. Both `file` and `files` accept absolute
paths in global config. The script applies wherever the file exists, even if
a project provides a different `docker` or the command is missing. A project
can override the entry or disable it with `docker = false` in `[completions]`.

To share a global config between macOS and Linux, start a `file` or `files`
path with <code v-pre>{{ system_brew_prefix }}/</code>. For example, for a
Brew installation of `gh` that includes its zsh completion, use

```toml
[completions.gh.files]
zsh = "{{ system_brew_prefix }}/share/zsh/site-functions/_gh"
```

This selects `/opt/homebrew` on macOS and `/home/linuxbrew/.linuxbrew` on Linux
by default. An override from the original shell must be absolute. Changing
directories or activating a project's environment cannot redirect the prefix.
Only this leading placeholder and `{shell}` are expanded. Use a path under the
prefix without `..`.

The script may read other files in its directory. For example, git's zsh
completion loads `git-completion.bash` from next to itself:

```toml
[completions.git.files]
zsh = "{{ system_brew_prefix }}/share/zsh/site-functions/_git"
```

Your shell runs the file, and whatever that script loads, so check who can change
them and any symlink target. mise does not search `PATH` for a generator or check
which package owns the file.

## Agent skills

When a packslip release declares agent skills, mise fetches them at install time
(or generates them from an `exec` command when
[`packslip.exec`](/configuration/settings.html#packslip.exec) is on) so each
installed tool version carries its own copy.

See [Agent skills](/dev-tools/skills.html) for listing and syncing skills into
`.agents/skills` and other agent directories, excluding a tool's skills,
declaring repository, npm, or local skills in `[skills]`, locking them in
`mise.lock`, and upgrading them.

## When mise runs a publisher's command {#resource-selection-and-command-execution}

If a completion or skill is available only as a command, mise runs the installed
executable with its bin directory on `PATH` and the manifest's environment
variables, in a temporary directory with no stdin. Each run has a five-second
limit and a 4 MiB output limit, and mise cleans up child processes when it ends.
Empty output, a failure, or a timeout is not cached, and mise tries the next
source. The run is not sandboxed: the
[verification checks](/dev-tools/backends/packslip.html#what-is-verified)
establish whose executable it is.

When a release offers several sources for one resource, mise prefers one
declared for the exact artifact it installed over one declared for a platform.
Among equally specific sources, it prefers a file inside the artifact, then a
separate signed asset, then a file from the source repository. The
[packslip resources guide](https://packslip.dev/docs/resources/) describes the
full selection rules for publishers.

## Troubleshooting

| Symptom                                        | Next step                                                                                                                                                                                                   |
| ---------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Tool was installed through another backend     | Check `mise ls`, then install with an explicit `packslip:` identifier from a release that declares the resource, or [declare its completion](#declared-completions).                                        |
| No completion declared                         | Confirm the release supports your shell and executable. If it does not, the publisher must add a completion or CLI spec.                                                                                    |
| `--install` rejects a tool identifier          | Pass the executable name, such as `hk`, instead of `packslip:github.com/jdx/hk`.                                                                                                                            |
| A completion file already exists               | Inspect the existing file before replacing it with `--force`.                                                                                                                                               |
| Script prints but tab completion does not work | Check that [completions are on](#use-completions) and the tool is active in this project. With manual setup, follow the instructions printed by `--install`. mise handles usage-derived completions itself. |
| Completion generation fails                    | Check that the publisher's command produces nonempty output within the time and size limits. Report a failing generator to the publisher.                                                                   |
| Man page not found                             | Check that the tool is active (`mise ls --current`) and that its release declares a man page. Reinstall the tool if its installation has no `.mise-packslip/man` directory.                                 |
| Skills missing, skipped, or stale              | See [Agent skills troubleshooting](/dev-tools/skills.html#troubleshooting).                                                                                                                                 |

For every flag, see [`mise completion`](/cli/completion.html),
[`mise skills ls`](/cli/skills/ls.html), and
[`mise skills sync`](/cli/skills/sync.html). Publishers can follow the
[packslip resources guide](https://packslip.dev/docs/resources/) to declare
these resources.
