---
description: Use the man pages, shell completions, and agent skills a packslip release declares, matched to the tool version active in each project.
socialDescription: Version-matched man pages, completions, and agent skills from packslip releases.
---

# Man pages, completions, and skills

Tools installed with the [packslip backend](/dev-tools/backends/packslip.html)
can ship man pages, shell completions, and agent skills that follow the tool
version active in each project. The publisher declares them in the release
manifest. Install the tool with a `packslip:` identifier to get them; an
installation from another backend does not have them, apart from the
completions you [declare for it](#declared-completions).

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

With [mise activated](/shell-setup.html), a tool's completions are available
whenever the tool is active in your project:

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
manifest to declare its completions. `[completions]` declares them instead: for
each command, the command line that prints its completion script. It is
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

With [mise activated](/shell-setup.html), `kubectl` then completes as a packslip
tool does: mise registers a loader while a tool that provides `kubectl` is
active, completes with the version active in the current directory, and removes
the registration when you leave the project. Without activation,
`mise completion zsh --tool kubectl --install` installs a completion file as in
[manual setup](#manual-setup-without-shell-activation).

Each key is a command, not a tool, and an entry does nothing until an active
tool provides that command. So you can declare the commands you use once, in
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
already says how the tool prints its completions. With `experimental` on, a tool
you install by its registry shorthand completes with no `[completions]` entry:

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

## Skills

A skill is a directory containing `SKILL.md` and supporting files. mise fetches
the skills a release declares when it installs the tool, so each version carries
its own. See the skills from the tools active in your project:

```sh
mise skills ls
mise skills ls --json
```

The list also has `mise`, [mise's own skill](/agents.html#mise-skill), which
is built into the binary and belongs to no tool. mise's releases
[declare that skill too](/agents.html#mise-skill-packslip), so where mise is
installed as a tool, the release's copy is listed in its place.

Link them where your agent reads skills:

```sh
mise skills sync --dir .agents/skills
```

These are symlinks into the active tool version's install directory, not
portable copies, so they should not be committed; have each developer run sync
on their own machine. mise records the links it owns in `.mise-skills.json` in
the same directory. A link stays recorded while it points where mise pointed it,
and sync leaves any other link or file alone. If sync reports that a link into
mise's installs is not recorded, remove the link and sync again.

Inside a git repository, sync lists those links and `.mise-skills.json` in the
repository's `.git/info/exclude`, in a block marked `mise skills` that it keeps
up to date. That file belongs to your clone alone, so nothing in the repository
changes and `git status` does not offer the links for commit. Outside a git
repository, and in a linked `git worktree` (which shares that file with every
other worktree), sync does not do this. Nor does it write anywhere but a `.git`
directory or a submodule's directory under `.git/modules`: a `.git` that is a
symbolic link or names another directory is left alone, and so is an
`info/exclude` that is a link.

The directory can also hold handwritten skills: mise leaves user-created
directories and unrelated links alone, reports any conflicting names as skipped,
and git still sees them. Run sync again after a version change to update the
links.

### Choose a skill directory

Without `--dir`, sync uses the [`skills.dir`](/configuration/settings.html#skills.dir)
setting under the nearest mise project root; `--dir` overrides it for one run.

Left unset, mise uses `.agents/skills` if it exists, then `.claude/skills` if it
exists. When neither exists it creates `.agents/skills`, the directory most
agents read, and makes `.claude/skills` a symlink to it for Claude Code. If you
prefer one location, symlink the other to it yourself and mise will use whichever
exists first. Set `skills.dir` to pin a directory.

`mise skills sync --global` uses the same setting under your home directory
instead. An absolute directory is used as written.

#### Link into several directories

Agents don't all read the same directory. List each one in
[`skills.dirs`](/configuration/settings.html#skills.dirs), which takes the place
of `skills.dir`:

```toml
[settings.skills]
# under the project root
dirs = [".agents/skills", ".claude/skills", ".github/skills", ".windsurf/skills"]
# under the home directory, for `mise skills sync --global` and `mise use -g`
global_dirs = [".agents/skills", ".claude/skills", ".copilot/skills", ".codeium/windsurf/skills"]
```

Every directory gets the same links, unless a declared skill
[names its own](#link-a-skill-into-only-some-directories), and `--prune` and the git exclude block work
in each. Without [`skills.global_dirs`](/configuration/settings.html#skills.global_dirs),
the home directory uses the same list as a project. mise no longer visits a
directory you take off a list, so remove the links there yourself, or run
`mise skills sync --dir <dir> --prune` with the skills removed.

#### Link a skill into only some directories

A skill that [`[skills]` declares](#declared-skills) can name the directories it
belongs in with `dirs`. This links `review` into both directories and `triage`
only into `.claude/skills`:

```toml
[settings]
experimental = true

[settings.skills]
dirs = [".agents/skills", ".claude/skills"]

[skills.review]
source = "github:example/team-skills"

[skills.triage]
source = "github:example/team-skills"
dirs = [".claude/skills"]
```

Each entry names one of the directories sync already links into: those of
`skills.dirs`, or `skills.global_dirs` for a skill the global config declares.
mise warns about one that is not among them and does not link the skill there. If
you add `dirs` to a skill that is already linked, `mise skills sync --prune`
removes the links mise made in the other directories. `mise skills sync --dir`
ignores `dirs` and links every skill into the directory you give it.

Skills that tools ship have no `dirs` and go into every directory. One with the
same name as a declared skill does not take its place in a directory `dirs`
leaves out.

### Keep project links up to date

Add this to the project's `mise.toml`, or to your global config to apply it
everywhere:

```toml
[settings.skills]
dir = ".agents/skills"
auto_sync = true
prune = true
```

With `auto_sync`, mise syncs after `mise install`, after `mise use` changes a
version, and after `mise upgrade`. The project's directory gets the tools its
own config declares, and any tool a `MISE_<TOOL>_VERSION` variable selects.
Other tools only your global config declares are linked under your home
directory instead. `prune = true` removes links mise made for
skills that are no longer active; without it, stale links stay. To prune on one
manual run:

```sh
mise skills sync --dir .agents/skills --prune
```

Automatic sync needs a mise project root, and changing directories does not
trigger it. Reload skills in your agent if it does not notice the change.

#### In a monorepo {#auto-sync-monorepo}

[`mise install --monorepo`](/tasks/monorepo.html#tools) syncs the monorepo root
and every project in `[monorepo].config_roots`, whether or not a tool had to be
installed. Each one gets the links that `mise skills sync` makes when you run it
there:

- A project's directory takes the skills of its own config and of the configs
  above it, so a skill the root declares is linked in every project. The root's
  directory takes only the root's.
- Each project's own settings apply: `skills`, `lockfile`, `locked`, and which
  tools and backends are enabled. So does its `[tool_alias]`. One project can
  choose another `dir`, or stay out with `auto_sync = false`.
- Projects that share a directory, such as an absolute `skills.dir` or the one
  under your home directory, get the skills of all of them there. mise prunes it
  only if it can read every project and each has `prune` and `auto_sync` on, and
  removes only links that none of them wants. If two of them have different skills of one name, the first
  is linked and mise warns about the other. A skill in the first one's `[skills]`
  keeps its name even while it is missing. A project that stays out does not
  hold a name: another project's skill can replace the link it has there.
- A sync in one project alone knows only that project's skills. With pruning on,
  it removes the links of the others from a directory they share, and the next
  `mise install --monorepo` restores them.

### Leave out one tool's skills {#leave-out-a-tools-skills}

Installing a tool and handing its skills to your agent are separate choices. Set
`skills = false` on a tool to keep it while leaving its skills out:

```toml
[tools]
"packslip:github.com/jdx/hk" = { version = "latest", skills = false }
```

`mise skills sync` then links none of that tool's skills, and `mise skills ls`
does not list them or report them missing. Like other tool options, it can be
set for one platform only, under `platforms.<os>-<arch>`. The option belongs to the config
entry that sets it: a project that lists the tool again without it gets the
tool's skills in the project's directory. A `MISE_<TOOL>_VERSION` variable
selects another version and keeps the entry's options, so the tool's skills stay
unsynced. Links sync already made stay until a sync with `--prune` (or
[`skills.prune`](/configuration/settings.html#skills.prune)) removes them. mise still fetches the skills at install time, so setting the
option back to `true` needs only a sync, not a reinstall; turn off
[`skills.fetch`](/configuration/settings.html#skills.fetch) to stop fetching
skills for every tool.

### Skill settings {#choose-whether-to-fetch-or-generate-skills}

| Setting                                                                 | Default | Effect                                                             |
| ----------------------------------------------------------------------- | ------- | ------------------------------------------------------------------ |
| [`skills.fetch`](/configuration/settings.html#skills.fetch)             | `true`  | Fetch the skills tools and `[skills]` declare.                     |
| [`skills.dir`](/configuration/settings.html#skills.dir)                 | unset   | Choose the directory sync links into.                              |
| [`skills.dirs`](/configuration/settings.html#skills.dirs)               | unset   | Link into several directories instead.                             |
| [`skills.global_dirs`](/configuration/settings.html#skills.global_dirs) | unset   | Choose different directories under the home directory.             |
| [`skills.auto_sync`](/configuration/settings.html#skills.auto_sync)     | `false` | Sync after install, use, and upgrade within a mise project.        |
| [`skills.prune`](/configuration/settings.html#skills.prune)             | `false` | Remove stale mise-owned links during sync.                         |
| [`packslip.exec`](/configuration/settings.html#packslip.exec)           | `false` | Run the installed tool to generate a resource during installation. |

A skill can come from the artifact, a separate signed asset, or the source
repository at the release commit, and fetching it does not run the tool. A
separate asset must match its signed digest, and a mismatch is a verification
failure. A skill directory in the source repository may hold at most 1024
entries, files and subdirectories together, counting the symlinks and
submodules mise leaves out; a larger one is not fetched. A skill offered only
as an `exec` command is generated during
installation when `packslip.exec` is on; that command runs the newly installed
executable and must print `SKILL.md` content.

Turning off `skills.fetch` skips fetching from then on. It does not delete
skills already fetched or existing links; run sync with `--prune` to remove
links to skills that are no longer active.

### When a declared skill is not installed

`mise skills ls` and `mise skills sync` name each skill a release declares that
is missing from the install, with the reason: `skills.fetch` is off, the skill
is generated by an `exec` command and `packslip.exec` is off, or the download
failed at install time, in which case reinstalling the tool fetches it.

### Skills from a repository or a directory {#declared-skills}

`[skills]` declares skills that no tool ships: a directory holding `SKILL.md`
in a GitHub repository, [another git repository](#git-skills), [an npm package
your project depends on](#node-modules-skills), or [on this
machine](#local-skills). It is experimental, so turn on
[`experimental`](/configuration/settings.html#experimental) first.

```toml
[settings]
experimental = true

[skills.web-design-guidelines]
source = "github:vercel-labs/agent-skills"
# the skill's directory; skills/<name> when omitted
path = "skills/web-design-guidelines"
# a branch, tag or commit; the default branch when omitted
ref = "main"
```

```sh
mise install       # fetch the skills mise does not hold yet
mise skills ls
mise skills sync
```

A repository that holds a single skill often keeps its `SKILL.md` at the root.
`path = "."` names the root, and the whole repository is the skill:

```toml
[skills.design-doc-mermaid]
source = "github:SpillwaveSolutions/design-doc-mermaid"
path = "."
```

The table's key is the name the skill is linked under. A skill in your project's
config links into the project, and one in your global config links under your
home directory, the same as tool skills with
[`skills.auto_sync`](#keep-project-links-up-to-date) or `mise skills sync`. Where
a tool ships a skill of the same name, the declared one is linked, and the
tool's is not linked in its place while the declared one cannot be fetched.

`mise install` without a tool argument fetches the skills. A skill that cannot be
fetched fails the command, after the tools and the other skills are installed.

#### GitHub Enterprise {#enterprise-skills}

A skill can come from a GitHub Enterprise host that you list in
[`github.enterprise_hosts`](/configuration/settings.html#github.enterprise_hosts).
List it in your global config, as mise ignores this setting in a project's:

```toml [~/.config/mise/config.toml]
[settings.github]
enterprise_hosts = ["github.mycompany.com"]
```

Then name the host before the repository, in `mise.toml`:

```toml
[skills.review]
source = "github:github.mycompany.com/my-org/my-repo"
path = "skills/review"
```

or give `mise skills add` the URL, or the same `github:host/owner/repo`:

```sh
mise skills add https://github.mycompany.com/my-org/my-repo/tree/main/skills/review
```

mise reads the repository through `https://<host>/api/v3`
(`https://api.<host>` for a `*.ghe.com` host) with the
[token it resolves for the host](/dev-tools/github-tokens.html#github-enterprise).
`ref`, `version`, `exclude`, `patches` and `mise.lock` work as they do for github.com.
Anyone else who uses the config needs the host listed too.

#### Other git repositories {#git-skills}

`git::<url>` takes a skill from any repository git can clone, such as one on
GitLab, Gitea or your own server, or a GitHub repository you only reach over
SSH:

```toml
[skills.review]
source = "git::ssh://git@git.example.com/my-org/my-repo.git"
path = "skills/review"
ref = "v1.2.0"
```

The URL is `ssh://`, `git@host:path`, `https://`, `http://` or `file://`. The
skill's directory and ref go in `path` and `ref`, as for GitHub. `mise skills add`
also takes them in the source, the way plugin sources are written:

```sh
mise skills add "git::ssh://git@git.example.com/my-org/my-repo.git//skills/review?ref=v1.2.0"
```

git does the fetching, so it authenticates as it does anywhere else: your SSH
agent and configuration, or your credential helpers. mise never prompts for a
password, and a URL cannot hold one. `patches`, `mise.lock` and
`mise skills upgrade` work as they do for GitHub. `version` does not, since it
follows GitHub releases; pin a tag with `ref` instead. Files stored with Git LFS
are fetched as their pointer files.

#### Adding a skill from a URL {#adding-skills}

`mise skills add` writes the entry from the URL of a skill's directory, or of
its `SKILL.md`, as the browser shows it:

```sh
mise skills add https://github.com/anthropics/skills/tree/main/skills/pdf
```

```toml
[skills.pdf]
source = "github:anthropics/skills"
ref = "main"
```

It also takes a repository followed by the directories to add, and writes to the
global config with `--global`:

```sh
mise skills add github:jdx/hk skills/hk-configure skills/hk-debug
mise skills add --global https://github.com/org/repo/tree/v1.2.0/skills/foo
```

A repository with no directories after it, or the URL of a `SKILL.md` at its
root, is the skill at the root. It is added under the repository's name with
`path = "."`:

```sh
mise skills add https://github.com/SpillwaveSolutions/design-doc-mermaid
```

Each skill is fetched before the file is written, so a path that holds no
`SKILL.md` leaves the config as it was, and `mise.lock` records it as
`mise install` would. The name is the directory's (the repository's for the root),
or `--name`'s for a single skill; `path` is left out where it is `skills/<name>`. An entry that already has
the name is replaced. `--ref` sets `ref`. A URL does not say where a branch name
holding a `/` ends, so mise tries the shortest name first; `--ref` names it
outright, and is needed for the root of such a branch.

With `--path` into another directory, mise runs the command as `--cd` there
would: that project's settings apply, and the skill is locked and linked there. A
directory that does not exist yet takes the settings it inherits.

`--all` adds every skill in a directory of the repository, which is `skills`
unless you name one:

```sh
mise skills add --all github:anthropics/skills
mise skills add --all github:org/repo plugins/foo/skills
mise skills add --all https://github.com/org/repo/tree/main/skills
```

It writes one entry for each direct child that holds a `SKILL.md`, all fetched
from the same commit. A skill whose name is already declared is left as it is,
`ref` and `patches` included, so running the command again adds only what the
repository has gained.

When you name no directory and `skills` holds no skill, mise searches the whole
repository, so you do not have to look up where a repository keeps its skills.
`--dry-run` shows what it finds without adding anything:

```sh
mise skills add --all --dry-run github:arktypeio/arktype
```

```text
Would add skill arktype to ~/src/app/mise.toml: source = "github:arktypeio/arktype", path = "ark/type/skills/arktype"
```

That search leaves out directories whose name starts with a `.`, such as
`.agents/skills`, which usually hold the skills for working on the repository
itself, and any `SKILL.md` inside another skill. Name such a directory to add
its skills. If two skills share a directory name, mise adds none and lists
both paths. The search is one request to GitHub's git trees API, and mise stops
with an error for a repository too large for GitHub to list in one answer.

#### Removing a skill {#removing-skills}

`mise skills remove` (alias `rm`) deletes the `[skills.<name>]` entry from the
first config that declares it, or from the file `--global`, `--path` or `--env`
names, and leaves everything else in the file as it was:

```sh
mise skills remove pdf
mise skills remove --global review
```

The links mise made for the skill go with the next `mise skills sync --prune`,
or at once with `skills.auto_sync` and `skills.prune` on. In safe mode (`MISE_SAFE=1`) links are always left, since a sync there cannot see the project's skills; outside it, run `mise skills sync --prune --global` first if a global skill was removed, then `mise skills sync --prune`, the latter from the project of the config `--path` named. Run both with the same `MISE_ENV` as the removed skill's file, or links of skills declared only in another environment are pruned. A `--global` prune also removes the links of any project that shares a skill directory with the global ones; run `mise skills sync` in each such project to restore them. Its `mise.lock` entry
is dropped the next time `mise lock` runs, unless `lockfile_auto_prune` is off. A skill that a tool ships is not in
`[skills]`; it goes away with the tool.

#### Every skill of a directory {#skill-groups}

A `path` that ends in `/*` declares every skill in a directory, so that one
entry follows what the repository holds:

```toml
[skills.anthropics]
source = "github:anthropics/skills"
path = "skills/*"
ref = "main"
```

Each direct child of the directory that holds a `SKILL.md` is linked under its
directory's name. The key, `anthropics` here, only labels the entry. `path =
"*"` takes the skills at the repository's root.

The whole entry stands at one commit, and which skills it has comes with that
commit, so a skill the repository gains arrives only when the entry moves:
`mise skills upgrade` lists what it adds and removes, and `--dry-run` shows that
without changing anything. `mise.lock` records the entry under its label, with
the names of its skills, and each skill under its own name. Naming one of its
skills in `mise skills upgrade` moves the whole entry.

- A skill declared on its own wins over one of the same name from a directory,
  which is how to pin or patch one of them. A directory entry takes no
  `patches`, but its [`frontmatter`](#skill-frontmatter) changes apply to each
  of its skills.
- Two directory entries of one config file cannot hold a skill of the same
  name, unless one of the two is an [npm package's](#node-modules-skills): then
  `mise skills sync` links the skill of the entry written first and warns, so that
  updating a package cannot break `mise install`. Across files, the file that ranks
  higher wins, without a warning.
- `ref`, `version` and `exclude` work as for a single skill.
- Projects of a [monorepo](/tasks/monorepo.html) share a lockfile. Where several
  take the same directory with the same `ref` or `version`, they stand at one
  commit: `mise skills upgrade` in one moves it for all of them. That upgrade
  needs `[monorepo].config_roots`, so it can check the other projects first.
  A skill declared on its own with the same name, `source`, path, and `ref` or
  `version` as one of the directory's shares its lock entry: upgrade the
  directory entry to move both.

To write a separate entry for each skill instead, use
[`mise skills add --all`](#adding-skills).

#### Following releases {#skill-releases}

A `ref` that names a tag stays on that tag. To move to newer releases, set
`version` instead:

```toml
[skills.hk-configure]
source = "github:jdx/hk"
version = "2"
```

`version` is `latest`, or a version or version prefix, and selects a GitHub
release as a [`github:`](/dev-tools/backends/github.html) tool's version does: a
leading `v` is left off the tag, and prereleases are skipped unless named in
full. As for a tool, a release whose version is exactly what you wrote wins over
longer ones: where `v2` is the only release whose version is `2`, `version =
"2"` stays on it, and of several such releases, such as `v2` and `2`, the one
listed newest wins. The release needs no assets, because mise reads the skill
from the source at its tag. A skill takes `ref` or `version`, not both. Tags
with no GitHub release, and other tag prefixes such as `cli-2.0.0`, need `ref`.

`mise upgrade` and `mise skills upgrade` move a skill within its `version`. To
move to a newer release line, as `--bump` does for tools, add `--bump`: with
`version = "2.12"` and `v2.17.0` out, `mise upgrade --bump` (or `mise skills
upgrade --bump [NAME]`) writes `version = "2.17"`, keeping the precision you
wrote, and fetches that release. `mise outdated --bump` lists such skills as
`skill:<name>` with the new `version` in its `bump` column. Skills declared with
`ref`, and the skills of a directory entry's members, have no `version` of
their own to bump.

#### Leaving files out {#excluding-skill-files}

`exclude` keeps some of a repository skill's files out of the skill mise links,
such as scripts you don't want an agent to run, or large references you don't
need:

```toml
[skills.pdf]
source = "github:anthropics/skills"
ref = "main"
exclude = ["scripts/**"]
```

Each entry is a glob matched against paths relative to the skill's directory,
with `/` between their parts. `*` stays within one name and `**` crosses
directories, so `*.md` matches the Markdown files at the top of the skill and
`**/*.md` matches all of them. A glob that matches a directory leaves out
everything in it. A glob that matches `SKILL.md` is an error, so write one such
as `refs/**/*.md` to leave out other Markdown files. On a directory entry
(`path = "skills/*"`) the globs apply to each of its skills. On a single skill,
mise warns when a glob matches nothing.

`exclude` limits which files are in the linked skill, not what its instructions
say: `SKILL.md` may still tell the agent to run a script that is not there. It
is not a sandbox either. The full skill stays in mise's data directory, which is
what `mise.lock` pins, and `mise skills sync` links a copy without the excluded
files. `mise skills ls --json` lists what was left out under `excluded`. After
you change `exclude`, run `mise install` and then `mise skills sync`.

`exclude` applies before [`patches`](#patching-skills), so a patch cannot change
a file that was left out.

#### Patching a fetched skill {#patching-skills}

`patches` keeps a few local changes to a skill from a repository, such as a
narrower `description` so it activates less often, without forking it:

```toml
[skills.web-design-guidelines]
source = "github:vercel-labs/agent-skills"
ref = "main"
patches = ["patches/web-design-guidelines.patch"]
```

Each patch is a unified diff, applied in order. Its paths are relative to the
skill's directory, under the leading `a/` and `b/` that `git diff` writes, so
`a/SKILL.md` is the skill's `SKILL.md`. A patch file's path starts at the
[config root](/configuration.html#config-root), as a `path:` source's does. To
write one in a clone of the skill's repository, diff from inside the skill's
directory:

```sh
cd skills/web-design-guidelines
git diff --relative >~/src/my-project/patches/web-design-guidelines.patch
```

`diff -ruN original/ changed/` output works too, to change and add files; without
`-N`, `diff` only lists added files as `Only in` lines, and mise refuses such a
patch. A plain diff cannot tell deleting a file from emptying it, so to delete
one, use `git diff`. A patch cannot change binary files.

`mise install` applies the patches to a copy of the fetched skill, and that copy
is what `mise skills sync` links. `mise.lock` still pins the commit and the
digest of the files fetched; the patch files live beside your config, so review
them as you would the config. After you change a patch, run `mise install`
again to apply it.

When a patch no longer applies, the command fails and names the patch, the file
and the hunk. `mise skills upgrade` then leaves the skill at its current commit,
and `mise lock --bump` writes no lockfile, so you can update the patch for the
new upstream files and run it again.

#### Changing frontmatter {#skill-frontmatter}

A skill's YAML frontmatter decides when and how an agent uses it, so it is often
all you want to change. `frontmatter` sets keys there, and `frontmatter_remove`
removes them, with no patch to keep up to date:

```toml
[skills.pdf]
source = "github:anthropics/skills"
frontmatter_remove = ["license"]

[skills.pdf.frontmatter]
disable-model-invocation = true
description = "Fill and merge PDF forms. Use only when asked about PDFs."
metadata = { owner = "me" }
```

A table merges into upstream's table of the same name, so `metadata.owner` is
added beside upstream's other `metadata` keys. Any other value replaces the one
upstream has, and keys you don't name stay as upstream wrote them. The body of
`SKILL.md` is never changed; use [`patches`](#patching-skills) for that. When an
entry has both, the patches are applied first.

mise does not check the keys, since they differ between agents. Every skill
directory links the same copy, so all your agents read the same frontmatter; a
key only one of them knows, such as Claude Code's `disable-model-invocation`, is
for the others to ignore.

On a [directory entry](#skill-groups) the changes apply to each of its
skills. A skill declared on its own takes its own entry's changes instead:

```toml
[skills.anthropics]
source = "github:anthropics/skills"
path = "skills/*"
frontmatter = { disable-model-invocation = true }
```

As with patches, `mise install` changes a copy of the fetched skill, and
`mise.lock` pins the files fetched. The command fails if `SKILL.md` has no
frontmatter, or has frontmatter that is not valid YAML, such as an unquoted value
containing `:`. Patch such a skill instead.

A key you set or remove stays that way when upstream rewrites it, so your value
can fall out of date with the skill it describes. When `mise skills upgrade`,
`mise upgrade` or `mise lock` moves such a skill, mise compares upstream's
`SKILL.md` at the old and new commits and warns about each of those keys that
changed:

```text
mise WARN  skill pdf: upstream changed `description`, which `frontmatter` in ~/project/mise.toml overrides (1a2b3c4d5e6f -> 6f5e4d3c2b1a)
  was: "Fill PDF forms."
  now: "Fill, merge and sign PDF forms."
```

In a table that merges, only the keys you set are compared. The warning does not
stop the upgrade and is not repeated by a later run, and `--dry-run` and
`mise outdated` fetch nothing, so they do not show it.

#### Local skills {#local-skills}

A `path:` source links a directory where it is, so a skill kept in your
repository reaches every [skill directory](#choose-a-skill-directory) without
being published first:

```toml
[settings]
experimental = true

[skills.release-notes]
source = "path:skills/release-notes"
```

The directory holds `SKILL.md`. A relative path starts at the
[config root](/configuration.html#config-root) of the file
that declares it, which for a project's `mise.toml` is the directory it is in,
and for the global config is your home directory. Absolute paths and a leading
`~` work too. It takes no `path`, `ref`, `version`, `exclude`, `patches` or
`frontmatter`, and
`mise outdated` and `mise skills upgrade` leave it alone.

Name the directory itself: a source that goes through a link `mise skills sync`
made is refused, since a later sync may move or prune that link. As with a skill
that cannot be fetched, `mise install` fails when the directory cannot be used,
for instance when it holds no `SKILL.md`.

`mise install` looks at the directory after it has installed the tools and run
their hooks, so a tool that writes its own skill can do so in `postinstall`:

```toml
[settings]
experimental = true
skills.auto_sync = true

[tools."github:example/mytool"]
version = "latest"
postinstall = "mkdir -p ~/.local/share/mytool/skill && mytool skill > ~/.local/share/mytool/skill/SKILL.md"

[skills.mytool]
source = "path:~/.local/share/mytool/skill"
```

Nothing is fetched or locked: the link points at the directory, so an agent sees
your edits at once. Run `mise skills sync` after adding or renaming an entry. A
skill kept inside one of the skill directories, such as
`path:.agents/skills/release-notes`, stays as it is there and is linked into the
others.

#### Skills from npm dependencies {#node-modules-skills}

Some npm packages ship skills beside their code. A `node_modules:` source links
them out of the package your project has installed, so the skill always matches
the version of the package you use:

```toml
[settings]
experimental = true

# node_modules/@acme/foo/skills/foo
[skills.foo]
source = "node_modules:@acme/foo"

# every skill in node_modules/@acme/toolkit/skills
[skills.toolkit]
source = "node_modules:@acme/toolkit"
path = "skills/*"
```

`path` is the skill's directory in the package, and means what it does for a
repository: `skills/<name>` when omitted, `.` for the package's root, and a
directory followed by `/*` for [every skill in it](#skill-groups). Only the
packages you name are looked at. mise does not search `node_modules` for others.

mise looks for the package in the `node_modules` of the
[config root](/configuration.html#config-root), then of each directory above it
up to the root of the git repository, so a config in one package of a workspace
finds what is installed at the workspace's root. A workspace package works as
long as it is linked in `node_modules`. Yarn Plug'n'Play has no `node_modules`,
so its packages are not found.

Your package manager installs the package, and its lockfile pins the version.
mise fetches nothing and writes nothing to `mise.lock` for it, and `mise outdated`
and `mise skills upgrade` leave it alone. It takes no `ref`, `version`, `exclude`,
`patches` or `frontmatter`.

`mise install` can run before the package is installed: it goes on without the
skill. Once your dependencies are in place, link the skills:

```sh
mise install
npm install
mise skills sync
```

`mise skills sync` names each skill whose package is not installed. To have npm
run it after each install, make it a script in `package.json`. Everyone who installs
the project's dependencies then needs mise on `PATH`:

```json
{
  "scripts": {
    "prepare": "mise skills sync"
  }
}
```

A link leads through `node_modules`, so it follows the package when you upgrade
it. Sync again when the package gains, renames or loses a skill. While the
package is not installed or cannot be read, a sync keeps the links made for it,
even with `--prune`, and no tool's skill takes their names. That holds in the
directories the entry still links into: `--prune` removes the links in one that
its `dirs` no longer names.

#### Locking declared skills {#locking-declared-skills}

A branch or tag can move, so [`mise.lock`](/dev-tools/mise-lock.html) pins each
declared skill to a commit and to a digest of the files mise fetched:

<!-- schema: skip -->

```toml
[[skills.web-design-guidelines]]
source = "github:vercel-labs/agent-skills"
path = "skills/web-design-guidelines"
ref = "main"
commit = "<the commit main named>"
checksum = "blake3:<digest of the files>"
```

```sh
mise lock            # lock tools and skills
mise lock --global   # the skills of your global config
mise lock --check    # fail if a declared skill is not locked as configured
mise lock --bump     # move every tool and skill to the newest its config allows
```

For a skill with `version`, the entry also records the `version` and the `tag` of
the release it selected.

`mise install` also adds skills to a lockfile that exists, and creates one for a
project that sets [`lockfile = true`](/dev-tools/mise-lock.html#enabling-lockfiles).
With an entry, mise fetches that commit and fails the install if the files do not
match the digest. An entry stands while the config's `source`, `path`, `ref` and
`version` stay as they were; after a change the skill is locked afresh. With
[`locked`](/dev-tools/mise-lock.html#strict-lockfile-mode), a declared skill with
no entry is an error.
[`locked_scopes`](/dev-tools/mise-lock.html#locking-selected-scopes) applies to
skills by the config that declares them, and a directory that sets
[`tool_config.locked`](/dev-tools/mise-lock.html#locking-one-configuration-root)
needs an entry for each of its skills.

Every project that uses a skill at one commit links the same copy in mise's data
directory, so mise makes its files read-only (on Linux and macOS). If they are
changed anyway, mise no longer treats the copy as the skill: `mise skills ls`
reports it as missing, and the next `mise install` fetches the commit again. It
moves the changed files to `.<name>.edited-<n>` beside the new copy and prints
that path. To change a skill and still take upstream updates, use
[`patches`](#patching-skills); to keep your own version of it, copy it into your
project as an ordinary directory and remove its `[skills]` entry.

A lockfile that records a skill has `lockfile_version = 6`. Older mise releases
cannot read it, so update everyone who shares the file first. A lockfile in an
earlier format than 5 needs `mise lock --upgrade` before it can record skills.

Without a lockfile, mise remembers the commit a branch, tag or version first
resolved to and keeps using it, with no network access, until you upgrade the
skill or its `ref`, `version` or `path` changes. Another machine resolves the branch for itself.

#### Upgrading declared skills {#upgrading-declared-skills}

```sh
mise upgrade                       # tools and skills
mise skills upgrade                # every declared skill
mise skills upgrade --dry-run      # name the commits it would move between
mise skills upgrade web-design-guidelines
mise outdated                      # tools and skills that would move
```

[`mise outdated`](/cli/outdated.html) without a tool argument lists each skill an
upgrade would move as `skill:<name>`, with release tags for a skill that has
`version` and short commits otherwise. Where the project and the global config
both declare a name that would move, `--json` keys the global one
`skill:<name>:global`.

An upgrade resolves each skill's `ref` or `version` again, fetches the commit it names, and
records it in `mise.lock`. A `ref` that is a full commit SHA never moves, and
`mise upgrade` that names tools, or uses `--interactive` or `--vulnerable`,
leaves skills alone. Links follow with
[`skills.auto_sync`](#keep-project-links-up-to-date); otherwise run `mise skills
sync`, with `--global` for the global config's skills. A skill that cannot be
upgraded fails the command, after the others have moved. The
[`locked`](/dev-tools/mise-lock.html#strict-lockfile-mode) setting keeps skills
where they are;
[`tool_config.locked`](/dev-tools/mise-lock.html#locking-one-configuration-root)
holds back installs and leaves upgrades to move them, given a lockfile to record
the move in.

`mise lock --bump` moves skills in `mise.lock` the same way, without linking
them, which is how Renovate's lock file maintenance upgrades them. Renovate runs
mise in [safe mode](/security.html#safe-mode), where `mise lock` still pins a
project's skills from GitHub. `[skills]` is experimental, and safe mode does not
apply a project's `[settings]`, so Renovate's environment needs
`MISE_EXPERIMENTAL=1`, such as through `customEnvVariables` in a self-hosted
Renovate.

[`minimum_release_age`](/security.html#minimum-release-age), 24 hours by
default, holds back new releases for `version`, by their publish date, and new
commits of a branch or of the default branch. A release named in full is taken
whatever its age, and an upgrade never leaves the release you have for an older
one because yours is too new. For a branch, mise takes the newest commit that is
old enough, by its commit date, and never moves back past the commit you already
have. It reads at most 1000 commits of history, and a commit you have that is not
among them no longer holds an upgrade back. A `ref` that names a tag or a commit
SHA is taken as it is. Pass `--minimum-release-age 0s` to take the newest now, or
list `github:owner/repo` in
[`minimum_release_age_excludes`](/configuration/settings.html#minimum_release_age_excludes).

A skill is instructions, and often scripts, that your coding agent acts on, so
read what you declare. mise downloads files and links them; it runs nothing from
a skill. Symbolic links and submodules are left out, downloaded files are not
marked executable, and a skill directory may hold at most 1024 entries, with
fewer than 1000 in any one directory. A
private repository is read with your [GitHub token](/dev-tools/github-tokens.html).
[Safe mode](/security.html#safe-mode) ignores a project's `[skills]`, except
that `mise lock` still pins those from GitHub, and the `config` category of
[paranoid mode](/paranoid.html#config) requires `ref` to be a full commit SHA.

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

| Symptom                                        | Next step                                                                                                                                                                              |
| ---------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Tool was installed through another backend     | Check `mise ls`, then install with an explicit `packslip:` identifier from a release that declares the resource, or [declare its completion](#declared-completions).                   |
| No completion declared                         | Confirm the release supports your shell and executable. If it does not, the publisher must add a completion or CLI spec.                                                               |
| `--install` rejects a tool identifier          | Pass the executable name, such as `hk`, instead of `packslip:github.com/jdx/hk`.                                                                                                       |
| A completion file already exists               | Inspect the existing file before replacing it with `--force`.                                                                                                                          |
| Script prints but tab completion does not work | Check that mise is activated and the tool is active in this project. With manual setup, follow the instructions printed by `--install`. mise handles usage-derived completions itself. |
| Completion generation fails                    | Check that the publisher's command produces nonempty output within the time and size limits. Report a failing generator to the publisher.                                              |
| Man page not found                             | Check that the tool is active (`mise ls --current`) and that its release declares a man page. Reinstall the tool if its installation has no `.mise-packslip/man` directory.            |
| No skills listed                               | Check `mise skills ls`, the active version, and whether its manifest declares skills. Check `skills.fetch`; an exec-only skill also needs `packslip.exec` during installation.         |
| A skill link is skipped                        | Inspect the conflicting path; mise does not touch user-owned files and directories.                                                                                                    |
| Links point to an old version                  | Run `mise skills sync`, or enable `skills.auto_sync` for future installs.                                                                                                              |

For every flag, see [`mise completion`](/cli/completion.html),
[`mise skills ls`](/cli/skills/ls.html), and
[`mise skills sync`](/cli/skills/sync.html). Publishers can follow the
[packslip resources guide](https://packslip.dev/docs/resources/) to declare
these resources.
