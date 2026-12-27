---
description: "Set up a shell hook for Claude Code, Codex or another agent that starts a fresh process for each command."
---

# Agent shell setup

Set up a shell hook for Claude Code, Codex or another agent that starts a fresh process for each command.

An interactive shell normally updates PATH at the prompt. A fresh
non-interactive shell may never run that hook. For a single command, try
`mise exec -- node --version`. For a longer session, evaluate the
output of the shell hook in the process that launches the commands. A [shim](/dev-tools/shims.html) needs a version selected in that
command's working directory.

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

Codex runs commands through your login shell by default, so the tools in your
login profile apply. Add [shims to your login profile](/dev-tools/shims.html#how-to-add-mise-shims-to-path)
and run `mise install` in the project. Shims are weaker than the Claude Code
setup: they put a project's `[env]` variables only on the tool they launch and
its children, so `echo "$FOO"` in the shell still sees nothing, and a tool the
current directory's config does not select fails with `No version is set for
shim`. Check
Codex's own documentation for how it selects the shell, because mise cannot
change that. This setup has not been tested here the way the Claude Code hook
has.

## Other agents

Any agent that sources a file before each command, or lets you point its shell
at an rc file, can use the same line. A command that only runs once at session
start is not enough on its own, because it changes just that process and its
children, and later commands do not inherit it. That is why the Claude Code
hook writes to a file instead of running `hook-env` itself. If the agent offers
neither, the fallback is [shims on `PATH`](/ide-integration.html#adding-shims-to-path-default-shell)
in the login profile, which require a version selected in the working directory.

Return to [coding agents](/agents.html).
