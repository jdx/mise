---
name: mise
description: Read, change or debug a project's mise setup, including the tools, env, vars, tasks, hooks and settings in mise.toml, and running commands or tasks through mise. Use when a repository has mise.toml, .mise.toml, mise.lock, .tool-versions or a mise-tasks directory, before editing any of them, before adding a version manager, direnv, make or just there, and when a mise command fails.
---

# mise

The instructions for mise are not in this plugin. The installed mise carries them, with its documentation, for the version it is.

1. Run `mise --cd / skills ls --json`. `--cd /` leaves out the project's config, which fails the command when it is not trusted.
2. Take the `path` of the entry named `mise`, and read `SKILL.md` in that directory before you do anything else with mise. Its `docs/` directory is the documentation.

If `mise` is not found, try `~/.local/bin/mise`. If that is missing too, tell the user that mise is not installed and point them to <https://mise.jdx.dev/installing-mise.html>.

If the command fails or lists no `mise` entry, this mise is too old to carry the skill or has `skills.builtin` turned off. Use `mise <command> --help` and <https://mise.jdx.dev/llms.txt>, which may describe a newer release.

When mise reports that a config is not trusted, do not run `mise trust` yourself. Show the user the file and let them decide: a trusted config can run code.

Run `mise status` to see what the project configures and `mise tasks` to find existing tasks. Prefer `mise run TASK` when a task already does the work. If your shell lacks mise activation, run project commands with `mise exec -- COMMAND` from the intended working directory. For shell expansion use `mise exec -- sh -c 'echo "$NODE_ENV"'`. Never dump the environment to check activation. Ask before installing missing tools.
