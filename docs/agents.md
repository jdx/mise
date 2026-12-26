---
description: "Put a project's mise tools and environment variables on the PATH of a coding agent's non-interactive shell, with a tested Claude Code hook."
socialDescription: "Give coding agents a project's mise tools without wrapping every command in mise x."
---

# Coding agents

Install the plugin for your agent after [installing mise](/installing-mise.html).
Start a new session with your trusted `mise` installation first on the agent's
`PATH`. Keep the current directory and checkout-controlled directories out of
the search path ahead of mise. Shell hooks run that executable before it can
check whether you trust the project.
Try asking **Which tools and tasks does this project define?**

| Agent                                                                  | How project commands get tools and `[env]`                 |
| ---------------------------------------------------------------------- | ---------------------------------------------------------- |
| [Claude Code](#claude-code-plugin)                                     | Automatically before each Bash command                     |
| [OpenCode](#opencode)                                                  | Automatically when a shell starts                          |
| [Pi](#pi)                                                              | Automatically for the Bash tool                            |
| [Codex](#codex), [GitHub Copilot CLI](#copilot-cli), [Cursor](#cursor) | The skill tells the agent to use `mise exec` or `mise run` |

Each plugin points the agent to [the skill and docs in your installed mise](#mise-skill).
You still decide which configs to trust and when to install tools.
Like your own shell, an agent running a project command can access secrets in
`[env]`. Trusted configs can run scripts.

An agent's shell may skip the interactive startup files where you put
`mise activate`. Automatic activation uses the directory where the command
starts. To switch projects, start a new command in the other directory so the
hook checks that project's config. A `cd` inside a command keeps the original
environment until the command ends.

## Claude Code {#claude-code}

### Install the plugin {#claude-code-plugin}

The `mise` plugin sets up Claude Code for every project on the machine. In a
Claude Code session, add mise's marketplace and install the plugin from it:

```text
/plugin marketplace add https://mise.jdx.dev/claude-code/marketplace.json
/plugin install mise@mise
```

In a terminal, run `claude plugin` with the same arguments. Start a new session
afterwards, because the hook runs when a session starts.

The plugin has two parts, and both use the mise you have installed:

- The hook from [the next section](#claude-code-hook), for bash and zsh. It does
  nothing when `mise` is not on the `PATH` of Claude's shell. In that case add
  mise's directory to `PATH`, or set up the hook by hand with an absolute path.
- A short skill that sends Claude to [the skill inside mise](#mise-skill), so
  the instructions match your version. If your global config puts another skill
  named `mise` in its place, Claude reads that one. You do not need
  `mise skills sync` for Claude Code as well.

The plugin does not install mise or a project's tools, and does not trust
config. Remove the hook from your `settings.json` if you added it by hand. On
Windows, the hook needs Git Bash.

Claude Code does not update plugins from this marketplace by itself unless you
turn on auto-update for it in `/plugin`. `claude plugin update mise@mise`
updates it by hand.

### Use the plugin in cloud sessions {#claude-code-cloud}

[Cloud sessions](https://code.claude.com/docs/en/claude-code-on-the-web) load
plugins from your claude.ai account, not from your machine or from a
marketplace in the repository's `.claude/settings.json`:

1. On [claude.ai](https://claude.ai/customize/plugins), add `jdx/mise` as a
   marketplace, then add the `mise` plugin from it. The address above does not
   work here: claude.ai takes a repository, and `mise.jdx.dev` is not one of the
   domains a cloud environment allows by default.
2. In the cloud environment's setup script, install mise:

   ```sh
   npm install -g mise
   ```

3. Start a new session, and ask Claude to run `mise trust` if the project's
   config [needs trust](/security.html#configuration-trust). Until then,
   commands such as `node` can fail with a trust error.

### Set up the hook by hand {#claude-code-hook}

Claude Code sources the file named by `$CLAUDE_ENV_FILE` before each Bash
command it runs. Only `SessionStart`, `Setup`, `CwdChanged` and `FileChanged`
hooks can write to it. Add this to
`~/.claude/settings.json`, or to a project's `.claude/settings.json`:

```json
{
  "hooks": {
    "SessionStart": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "[ -n \"$CLAUDE_ENV_FILE\" ] && echo 'eval \"$(mise hook-env -s bash)\"' >> \"$CLAUDE_ENV_FILE\"; true"
          }
        ]
      }
    ]
  }
}
```

The hook appends one line:

```sh
eval "$(mise hook-env -s bash)"
```

Use `-s zsh` if Claude Code runs commands in zsh. The line runs before every
command, so it follows the directory the agent is in when a command starts:
after the agent runs `cd subproject`, its next command gets that project's
tools, and leaving removes them. It does not refresh in the middle of one
command, so in `cd subproject && node --version` the `node` is still the
parent project's. When nothing changed since the last command, `hook-env`
prints nothing and costs a few milliseconds.

The line must be able to find `mise`. The installer can leave `~/.local/bin` off
the `PATH` of a shell that does not run `mise activate`, which includes the
agent's. If `command -v mise` fails there, write the absolute path into the
hook instead, for example `eval "$(~/.local/bin/mise hook-env -s bash)"`.

If you prefer a fixed environment for the whole session, write the output of
[`mise env`](/cli/env.html) once instead. It is evaluated at session start, in
the directory the session started in, and does not follow `cd`:

```sh
mise env -s bash >> "$CLAUDE_ENV_FILE"
```

Either way, the agent can then run `node`, `cargo` or `python` directly, and
the project's `[env]` variables are set.

mise does not install missing tools on its own here. Run
[`mise install`](/cli/install.html) in the project first, or have the agent do
so. A config that mise does not [trust](/cli/trust.html) is not loaded.

## Codex {#codex}

```sh
codex plugin marketplace add jdx/mise --sparse .agents/plugins --sparse packaging/agents/mise
codex plugin add mise@mise
```

The skill guides Codex to run project commands through mise. For bare commands,
you can also [add shims to your login profile](/dev-tools/shims.html#how-to-add-mise-shims-to-path).
A shim gives `[env]` to the tool and its children. For shell expansion use
`mise exec -- sh -c 'echo "$NODE_ENV"'`.

## GitHub Copilot CLI {#copilot-cli}

```sh
copilot plugin marketplace add jdx/mise
copilot plugin install mise@mise
```

## Cursor {#cursor}

Import [jdx/mise](https://github.com/jdx/mise) as a team marketplace and
install **mise**. For a local install, [get the plugin files](#plugin-files)
and copy the `mise` directory to `~/.cursor/plugins/local/mise`, then reload
Cursor. Your organization may restrict local plugins.

## Get the plugin files {#plugin-files}

For OpenCode, Pi or a local Cursor install, keep a small checkout of the plugin:

```sh
git clone --depth 1 --filter=blob:none --sparse https://github.com/jdx/mise.git ~/.local/share/mise-plugins
git -C ~/.local/share/mise-plugins sparse-checkout set packaging/agents/mise
```

Update with `git -C ~/.local/share/mise-plugins pull --ff-only`. Refresh any
copies you made and restart the agent.

## OpenCode {#opencode}

[Get the plugin files](#plugin-files). In OpenCode 2, add the absolute path
to the plugin directory to `plugins` in `~/.config/opencode/opencode.json`.
Replace `/home/me` with your home directory.

```json
{
  "plugins": ["file:///home/me/.local/share/mise-plugins/packaging/agents/mise"]
}
```

For OpenCode 1 use `plugin` and the adapter file instead:

```json
{
  "plugin": ["file:///home/me/.local/share/mise-plugins/packaging/agents/mise/opencode-v1.js"]
}
```

## Pi {#pi}

[Get the plugin files](#plugin-files), then install the local package:

```sh
pi install ~/.local/share/mise-plugins/packaging/agents/mise
```

This extension replaces Pi's Bash tool. Avoid combining it with another
extension that replaces the same tool.

OpenCode and Pi use `mise env --json --require-trust` to load only trusted
config, even in CI. Older mise versions that reject this flag still provide
the skill but skip automatic activation. The plugins merge the result into each command's
environment. This adds or overrides variables, but cannot unset inherited ones.
If mise is missing or the lookup fails, the command runs unchanged.

## Other agents

Any agent that sources a file before each command, or lets you point its shell
at an rc file, can use the same line. A command that only runs once at session
start is not enough on its own, because it changes just that process and its
children, and later commands do not inherit it. That is why the Claude Code
hook writes to a file instead of running `hook-env` itself. If the agent offers
neither, the fallback is [shims on `PATH`](/ide-integration.html#adding-shims-to-path-default-shell)
in the login profile, with the limits described above.

## What mise covers in a project {#mise-status}

An agent that knows mise only as a version manager reaches for direnv, a
Makefile target or a setup script for work the project already gives to mise.
`mise status` shows what the project in the current directory declares:

```sh
mise status
```

```text
mise 2026.12.9 in ~/src/app

Config files (lowest precedence first; `mise config ls`)
  ~/.config/mise/config.toml  (global)
  ~/src/app/mise.toml

Tools (`mise ls --current`)
  node    24.11.0 (requested 24)
  python  3.13.1  missing
  and 4 tools from global config

Tasks (`mise run <task>`; `mise tasks ls`)
  build  Build the app
  test   Run the tests

Environment (names only; `mise env` prints values)
  sets: NODE_ENV, DATABASE_URL
  loads: .env

Lockfile
  ~/src/app/mise.lock

Next
  `mise install` installs the missing tools.
```

It never prints an environment variable's value, and it lists an untrusted
config without loading it or asking to trust it, so it is safe to run in a
checkout nobody has reviewed. Versions resolve from what is installed and
cached, without the network. `mise status --json` gives the same summary to a
script.

What mise takes over in a project that uses it:

| Instead of                                    | Use                                                               |
| --------------------------------------------- | ----------------------------------------------------------------- |
| nvm, pyenv, asdf                              | `[tools]` and [`mise use`](/cli/use.html)                         |
| direnv and `.envrc`                           | `[env]` and [`mise set`](/cli/set.html)                           |
| Makefile targets, `justfile` recipes, scripts | `[tasks]` and [`mise run`](/cli/run.html)                         |
| Renovate or Dependabot                        | [`mise upgrade --pr`](/dev-tools/upgrade-prs.html) (experimental) |

npm, uv, cargo and the other package managers still install a project's
packages; mise provides the tools that run them. With `--deps`, `mise upgrade`
also refreshes existing Cargo, npm and uv lockfiles within the manifests'
ranges, in the same pull request. A project that already standardizes on make
or direnv keeps them until someone decides to move.

To point an agent at this from `AGENTS.md` or `CLAUDE.md`, one line is enough:

```md
This project uses mise for its tools, environment variables and tasks. Run
`mise status` before adding a version manager, an `.envrc`, or a Makefile target.
```

[`mise skills sync --agents-md`](/cli/skills/sync.html) adds that line for
you, at the end of `AGENTS.md`, of `CLAUDE.md` when only that exists, or in a
new `AGENTS.md`. It writes nothing when the file already mentions
`mise status`, and goes through a `CLAUDE.md` that links to `AGENTS.md`, so the
line appears once. An agent that loads skills gets the same guidance from the
[mise skill](#mise-skill) without it.

## The mise skill {#mise-skill}

mise carries an agent skill named `mise` for the version that is running. Its
`SKILL.md` tells an agent to ask mise for the merged configuration instead of
parsing `mise.toml`, and lists the rules that are easy to guess wrong, such as
that a `[vars]` value is never a table of your own keys and that an unknown
section only warns. Next to it, `docs/` holds every page of this documentation
as Markdown, with an index and the
[`mise.toml` reference](/configuration/reference.html) as one file for each
section, so the agent can look up a key, a setting, or a command without a
network. The skill is compiled into the binary, so it matches your mise however
you installed it:

```sh
mise skills ls
```

```text
Skill  Tool  Version    Path
mise   mise  2026.12.9  ~/.local/share/mise/builtin-skills/mise
```

Link it under your home directory, where an agent finds it in every project:

```sh
mise skills sync --global
```

This links the skill into `~/.agents/skills`, into `~/.claude/skills` when only
that exists, or into the directories you
[chose](/dev-tools/skills.html#choose-a-skill-directory). To put it
in one project instead, name the directory: `mise skills sync --dir .agents/skills`.
A plain `mise skills sync` links only the skills of the project's own tools, as
it does for the skills of global tools. With
[`skills.auto_sync`](/configuration/settings.html#skills.auto_sync) on, mise
makes the home directory's link after the next install.

The link points at a directory mise rewrites in place, so it survives an
upgrade of mise. mise brings the files up to date the next time it lists skills
or installs a tool.

A skill named `mise` that [`[skills]`](/dev-tools/skills.html#declared-skills)
declares or an active tool ships is used in place of the built-in one. Set
[`skills.builtin`](/configuration/settings.html#skills.builtin) to `false` to
leave the built-in skill out.

### The skill in mise's releases {#mise-skill-packslip}

mise's [packslip](/dev-tools/backends/packslip.html) declares the same skill, as
a separate signed archive named `mise.skill.tar.gz` on the GitHub release.
Anything that reads the packslip can link the skill without running the binary
it came with.

That includes mise installing mise:

```toml [mise.toml]
[tools]
"packslip:github.com/jdx/mise" = "latest"
```

Where that tool is active, `mise skills ls` lists one `mise` skill, the
installed release's, under that tool. It describes that version, which need not
be the mise you are running. `skills.builtin = false` does not leave it out,
since it is the tool's. [`skills = false`](/dev-tools/skills.html#leave-out-a-tools-skills)
on the tool does, and the built-in skill is listed again. It is also what you
get with a release that has no `mise.skill.tar.gz`.

## Read the docs as Markdown {#docs-as-markdown}

An agent without the skill can read the same pages from the site. Every page
has a Markdown copy at its own address with `.md` in place of `.html`, such as
<https://mise.jdx.dev/configuration.md>, and a section's first page is its
`index.md`, such as <https://mise.jdx.dev/tasks/index.md>. The copies have no
scripts to run: settings and the `mise.toml` reference are written out in full.

- <https://mise.jdx.dev/llms.txt> lists the pages with a one-line description
  of each. The command pages are linked from the CLI overview it lists.
- <https://mise.jdx.dev/llms-full.txt> is every page in one file, about 4 MB.

The site describes the newest release. The skill describes the mise you have.

## Provision a sandbox {#sandbox-provisioning}

Review the checkout and its mise configuration before running provisioning
commands. Config can load scripts, evaluate templates, and run hooks.
Use [explicit trust](/cli/trust.html) to approve reviewed config files when
needed. In normal mode, `CI=1` and `--yes` can allow mise to trust config
automatically, even during an install preview. They are not a way to inspect an
unreviewed checkout. [Paranoid config mode](/paranoid.html) requires
content-bound trust and does not inherit trust from the main worktree.

With a reviewed checkout and a committed lockfile that covers the sandbox
platform, run the appropriate chain from the project directory. Each chain
stops at the first failure, so later checks cannot mask a failed install.

For a project without configured monorepo roots:

```sh
mise install --locked --include-lazy &&
  mise doctor --json &&
  mise doctor project --json
```

This provisions both eager and lazy tools declared in `[tools]`. For a
sandbox that requires all tool versions to be pinned, declare every required
tool there, including tools used by tasks, and avoid task overrides that
select different versions. Check the sandbox's
[global override files](/configuration.html#override-file) too: an override
can replace a project pin and is exempt from `--locked`. Use a sandbox config
without overrides for the tools that must match the project's lockfile.
Without a lockfile, omit `--locked`.

For a configured monorepo, run this chain instead from the monorepo root:

```sh
mise install --locked --include-lazy &&
  mise install --locked --include-lazy --monorepo &&
  mise doctor --json &&
  mise doctor project --json
```

[`--monorepo`](/cli/install.html) installs the effective tools for each declared
config root. If a child replaces a root tool and no other child inherits it,
the monorepo install alone can leave the root version missing.

If you also want to install tools declared only in `[tasks.<name>.tools]`,
add [`--include-task-tools`](/cli/install.html). This installs those tools
without running the tasks, but even with `--locked`, a task-only tool can
resolve without a matching lockfile entry. Do not use that option as a
substitute for declaring required tools in `[tools]`.

Each check answers a different question:

- [`mise install --dry-run-code`](/cli/install.html) with the same install flags
  previews pending installs; status 1 can mean work is needed or the command
  failed. It does not verify that existing executables still work.
- [`mise doctor --json`](/cli/doctor.html) reports mise diagnostics, including
  missing installations. A populated install directory can still be missing
  its executable. Likewise, [`--locked`](/dev-tools/verify-tools.html#restored-caches)
  checks downloads, not files already present in the install directory.
- [`mise doctor project --json`](/configuration/project-diagnostics.html)
  runs the checks you declare. For tools the agent relies on, check the
  expected executable and version, not just whether a same-named command on
  `PATH` succeeds. Add checks for prerequisites such as system libraries or
  services. These checks run project code and are not sandboxed by mise.

If a specific install is damaged, prefer a clean sandbox or a fresh private
install directory. A forced reinstall can remove the old version before the new
one has succeeded. Use [`mise reshim`](/cli/reshim.html) for stale shims, not
for missing binaries. Don't automatically run `mise prune` to repair a shared
store: [`mise ls --prunable --json`](/cli/ls.html) lists unused versions based on
tracked configurations and running processes, not just the current checkout.

## Worktrees {#worktrees}

Agents often work in a git worktree, such as `.claude/worktrees/<name>`. The
`hook-env` line needs nothing per worktree, because it reads the config of
whichever directory the command runs in. Shims are the likelier trap here: a
worktree is often where `No version is set for shim` appears, since the shim
resolves tools from the worktree's own config.

Installed tools live in mise's data directory, not in the worktree, so a new
worktree does not reinstall them.

## What mise changes under an agent {#agent-detection}

mise recognizes a coding agent from the environment variables the agent sets,
such as `CLAUDECODE` or `CODEX_SANDBOX`, or the vendor-neutral `AI_AGENT`. That
does not change which tools or variables a command gets, only what mise prints:

- Progress is printed as appended lines, as in CI, instead of bars that redraw.
- Output is not truncated to the terminal width.
- Hints and the new-version notice are not shown.

## Related

- [AI assistants (MCP)](/mcp.html) lets an assistant read a project's tasks and
  config and run tasks through `mise mcp`.
- [Shims](/dev-tools/shims.html) explains the trade-offs between shims and
  `PATH` activation.
