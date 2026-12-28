# mise for Claude Code

[mise](https://mise.jdx.dev) installs a project's tools, sets its environment variables and runs its tasks. This plugin makes that setup available to Claude Code, using the mise you have installed.

- **Tools and environment.** Claude's Bash commands get the tools and `[env]` variables of the directory they start in, without `mise exec` in front of each command. After `cd` into another project, the next command gets that project's.
- **Instructions.** A short skill sends Claude to the mise instructions and documentation that are built into your version of mise, before it changes `mise.toml` or runs a task.

## Install

```text
/plugin install mise --marketplace https://mise.jdx.dev/claude-code/marketplace.json
```

Then start a new session, because the hook runs when a session starts.

## Requirements

- mise on the `PATH` that Claude Code runs commands with. The plugin does not install it: see [Installing mise](https://mise.jdx.dev/installing-mise.html). Without mise, the hook does nothing.
- bash or zsh. On Windows, install Git Bash.

Run `mise install` in a project to install its tools. If its config needs trust, review it and run `mise trust`. The plugin does neither for you.

## What it runs

- When a session starts, `hooks/session-start.sh` adds a few lines to the environment file Claude Code keeps for that session. They run `mise hook-env` before each Bash command. `mise hook-env` reads the mise config that applies to the current directory. If you have trusted that config, this includes the scripts and templates in its `[env]`. The hook leaves out shell aliases, completions and `[hooks]`.
- mise keeps the environment it printed in a directory beside that file (`$CLAUDE_ENV_FILE.mise`), which only you can read, and reuses it until something an activated shell's prompt would notice changes. An environment with decrypted values or ones marked `redact = true` is not kept, and neither is one from a shell that direnv has set up. mise does not notice a change to a file that only a `_.source` script or an `exec()` command reads until `env_cache_ttl` has passed (1 hour by default).
- Both of these need a mise whose `hook-env` has the `--env-only` option. With an older one the plugin still works, but every command loads the config again and gets aliases, completions and hooks too.
- When Claude uses the skill, it runs `mise --cd / skills ls --json` and reads the files at the path that prints.

The plugin has no server, makes no network requests of its own, and collects no data. mise can use the network, for example to look up tool versions.

Documentation: <https://mise.jdx.dev/agents.html>. Help: <https://github.com/jdx/mise/discussions>.
