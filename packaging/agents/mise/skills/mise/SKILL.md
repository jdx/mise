---
name: mise
description: Read, change or debug a project's mise setup, including the tools, env, vars, tasks, hooks and settings in mise.toml, and running commands or tasks through mise. Use when a repository has mise.toml, .mise.toml, mise.lock, .tool-versions or a mise-tasks directory, before editing any of them, before adding a version manager, direnv, make or just there, and when a mise command fails.
---

# mise

The instructions for mise are not in this plugin. The installed mise carries them, with its documentation, for the version it is.

1. Run `mise --cd / skills ls --json`. `--cd /` leaves out the project's config, which fails the command when it is not trusted.
2. Take the `path` of the entry named `mise`, and read `SKILL.md` in that directory before you do anything else with mise. Its `docs/` directory is the documentation.

If `mise` is not found, try `~/.local/bin/mise`. If that is missing too, tell the user that mise is not installed and point them to <https://mise.jdx.dev/installing-mise.html>.

If the command fails or lists no `mise` entry, this mise is too old to carry the skill or has `skills.builtin` turned off. Use `mise --cd / <command> --help` and <https://mise.jdx.dev/llms.txt>, which may describe a newer release.

Before loading project config, check that the same mise executable supports agent trust. Run `mise --cd / env --require-trust --paths` outside the project. If it fails, stop and ask the user to upgrade mise or fix the lookup. Do not fall back to unguarded project commands, even in CI.

Set `__MISE_REQUIRE_EXPLICIT_TRUST=agent` and `MISE_AUTO_INSTALL=0` before the first project lookup and keep them set for every project mise command. Start with:

```sh
__MISE_REQUIRE_EXPLICIT_TRUST=agent MISE_AUTO_INSTALL=0 mise status
```

If the config is untrusted or you cannot establish trust, stop and show the user the file. Never run `mise trust` yourself. A trusted config can run code.

Ask before installing missing tools. Lazy tools can install on first use through a shim or `mise exec` even when automatic installation is disabled. Check for missing lazy tools before running a command or task that uses them and get approval first. Check `mise tasks` for an existing task before writing a new command. For example:

```sh
__MISE_REQUIRE_EXPLICIT_TRUST=agent MISE_AUTO_INSTALL=0 mise run test
```

If your shell lacks mise activation, use the same environment with `mise exec -- COMMAND` from the intended working directory. Never dump the environment to check activation.
