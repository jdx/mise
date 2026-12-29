---
description: "Set up a shell hook for Claude Code, Codex or another agent that starts a fresh process for each command."
---

# Agent shell setup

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

Each plugin points the agent to [the skill and docs in your installed mise](/agents/skill.html#mise-skill).
Review each project before trusting it. If you declare a lazy tool, running
it for the first time can install it through a shim or `mise exec`, even with
`MISE_AUTO_INSTALL=0`.
Like your own shell, an agent running a project command can access secrets in
`[env]`. Trusted configs can run scripts.

OpenCode and Pi use `mise env --json --require-trust` to load trusted config,
even in CI. The result adds or overrides variables but cannot unset inherited
ones. If the lookup fails, the command keeps its original environment, and its
output gets a line for the agent that says why, at the start in OpenCode and at
the end in Pi:

```text
mise did not load this project's tools and environment: the mise config is not trusted. Ask the user to review it and to run `mise trust`.
```

The agent sees this once per session and directory, until the reason changes.
The line leaves out mise's own error, which can quote values from the config.
Run `mise doctor` to see it.
With older versions that lack this flag, the plugins for OpenCode, Pi, Codex, Copilot CLI and Cursor can still point to
the bundled docs. Upgrade mise before asking the agent to run project commands.

These two agents look the environment up before every command, so mise keeps the
result and prints it again while it is current. The next command loads the config
in full when one of these changes:

- the directory or a variable of the agent
- the project's trust
- something an activated shell's prompt would notice, such as an edited config, a
  new `.nvmrc` if mise reads those, a new tool or a file that a template read with
  `read_file()`
- whether a virtualenv that mise activates exists, for example after `uv sync`

It also does once [`env_cache_ttl`](/configuration/settings.html#env_cache_ttl)
has passed: set that to `"0s"` to load the config for every command, as an older
mise does. The same changes go unnoticed as with the
[Claude Code hook](#claude-code-hook).

The files hold your `[env]` values unencrypted in `env-cache/agent/` in mise's
[state directory](/directories.html#local-state-mise), where only you can read
them. `mise cache clear` deletes them. mise does not keep an environment that has
decrypted values, values marked `redact = true`, a plugin that asks to run each
time or a [flake shell](/dev-tools/backends/nix.html#project-flake).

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

- The hook from [the next section](/agents/shells.html#claude-code-hook), for bash and zsh. It does
  nothing when `mise` is not on the `PATH` of Claude's shell. In that case add
  mise's directory to `PATH`, or set up the hook by hand with an absolute path.
  Aliases, completions and `[hooks]` are for a shell you type in, so Claude's
  commands do not get them. An older mise, whose `hook-env` has no `--env-only`
  option, still loads them, and loads everything again for each command.
- A short skill that sends Claude to [the skill inside mise](/agents/skill.html#mise-skill), so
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

3. Start a new session. If the project's config [needs trust](/security.html#configuration-trust),
   review it yourself before running `mise trust` in the cloud environment.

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
            "command": "[ -n \"$CLAUDE_ENV_FILE\" ] && echo 'eval \"$(mise hook-env -s bash --env-only --session-dir ~/.claude/mise-env)\"' >> \"$CLAUDE_ENV_FILE\"; true"
          }
        ]
      }
    ]
  }
}
```

The hook appends one line:

```sh
eval "$(mise hook-env -s bash --env-only --session-dir ~/.claude/mise-env)"
```

Use `-s zsh` if Claude Code runs commands in zsh. The line runs before every
command, so it follows the directory the agent is in when a command starts:
after the agent runs `cd subproject`, its next command gets that project's
tools, and leaving removes them. It does not refresh in the middle of one
command, so in `cd subproject && node --version` the `node` is still the
parent project's.

- `--env-only` leaves out `[shell_alias]`, completions, `[hooks]` and
  `[[watch_files]]`, which are for a shell you type in.
- `--session-dir` keeps the result in that directory. A new shell knows nothing
  of the command before it, so without this every command loads the config and
  resolves the tools again. With it, `hook-env` prints the kept result until the
  directory, an environment variable or something an activated shell's prompt
  would notice changes, such as an edited config, a new tool or a file that a
  template read with `read_file()`, or until a virtualenv that mise activates is
  created or removed. It is also dropped once
  [`env_cache_ttl`](/configuration/settings.html#env_cache_ttl) has passed. Like that prompt, mise misses a file replaced by one with an older
  modification time, and changes to the files that a `_.source` script or an
  `exec()` command reads. If those change often, set `env_cache_ttl` to a shorter
  time in that project, or to `"0s"` to load it for every command. Changes to
  `SHLVL`, `OLDPWD`, `TRACEPARENT` and `TRACESTATE` do not count.

The directory holds your `[env]` values in files only you can read. mise does
not keep an environment that has decrypted values, values marked
`redact = true`, or a plugin that asks to run each time, so those projects load
in full for every command. So does one with a config you have not trusted, one
with a tool that fails to say what it sets, and every project in a shell that
direnv has set up. A secret written in plain text or printed by `exec()` is kept unless you mark it
with [`redact = true`](/environments/secrets/#redaction). If you mark one later,
delete the directory, which for the plugin is the path in `$CLAUDE_ENV_FILE` with
`.mise` added: mise removes the old result only where the next command runs. An
older mise without these flags needs plain `mise hook-env -s bash`.

The line must be able to find `mise`. The installer can leave `~/.local/bin` off
the `PATH` of a shell that does not run `mise activate`, which includes the
agent's. If `command -v mise` fails there, write the absolute path into the
hook instead: `~/.local/bin/mise hook-env …`.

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
A shim gives `[env]` to the tool and its children. For shell expansion in a
project you've reviewed and trusted, have Codex run the shell through mise
with the same safeguards the skill uses.

```sh
__MISE_REQUIRE_EXPLICIT_TRUST=agent MISE_AUTO_INSTALL=0 mise exec -- sh -c 'echo "$NODE_ENV"'
```

Codex [command rules](https://learn.chatgpt.com/docs/agent-configuration/rules)
match the command as Codex writes it, and do not look inside `mise exec` or
`mise run`. A rule that forbids `git push`, or asks before it, does not apply to
`mise exec -- git push`. Adding a rule for `mise exec -- git push` does not close
the gap, because variables set in front of the command, like the two above, also
stop a rule from matching. The sandbox still applies. If you rely on a rule for a
command, tell Codex in `AGENTS.md` to run that command directly, without mise or
variables in front of it. That is only an instruction to the agent: it makes the
rule more likely to match, but does not enforce it.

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

## Other agents

Any agent that sources a file before each command, or lets you point its shell
at an rc file, can use the same line. A command that only runs once at session
start is not enough on its own, because it changes just that process and its
children, and later commands do not inherit it. That is why the Claude Code
hook writes to a file instead of running `hook-env` itself. If the agent offers
neither, the fallback is [shims on `PATH`](/ide-integration.html#adding-shims-to-path-default-shell)
in the login profile, which require a version selected in the working directory.

Return to [coding agents](/agents.html).
