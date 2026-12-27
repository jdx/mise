---
description: "Put a project's mise tools and environment variables on the PATH of a coding agent's non-interactive shell, with a tested Claude Code hook."
socialDescription: "Give coding agents a project's mise tools without wrapping every command in mise x."
---

# Coding agents

[Install the mise plugin for your agent](/agents/shells.html) to find project
tasks and use the documentation that matches your version of mise.

If a project command works in your terminal but fails in a coding agent,
check the working directory and executable in both places. For a trusted
Node project, run these commands from the project root in each session.

```sh
mise ls --current node
mise which node
node -p process.execPath
mise exec -- node -p process.execPath
```

Compare the selected version and config file first. If those differ,
[trace the config](/diagnose.html). If only the direct `node` command
fails or prints a different path, the agent's shell may start without your
interactive profile. Try `mise exec -- node --version` or a project task. Repeat the original command in a new agent shell to check the fix.

- [Set up the agent's shell](/agents/shells.html) to load the environment on each command.
- [Prepare a sandbox or worktree](/agents/sandbox.html) when the agent starts from a fresh checkout.
- [Give the agent the built-in docs](#mise-skill) for your installed version.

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

Run `mise skills ls` to find the bundled `mise` skill. It contains instructions
for working with a project and a local copy of the docs. See
[the bundled skill](/agents/skill.html) for installation, release artifacts
and reading a specific page as Markdown.

## What mise changes under an agent {#agent-detection}

mise recognizes a coding agent from the environment variables the agent sets,
such as `CLAUDECODE` or `CODEX_SANDBOX`, or the vendor-neutral `AI_AGENT`. That
does not change which tools or variables a command gets, only what mise prints:

- Progress is printed as appended lines, as in CI, instead of bars that redraw.
- Output is not truncated to the terminal width.
- Hints and the new-version notice are not shown.

## Related

[Give an agent a Python check command](/mise-cookbook/team.html#agents)
to verify its runtime and run the same tests as CI.

- [AI assistants (MCP)](/mcp.html) lets an assistant read a project's tasks and
  config and run tasks through `mise mcp`.
- [Shims](/dev-tools/shims.html) explains the trade-offs between shims and
  `PATH` activation.
