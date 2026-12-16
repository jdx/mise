---
name: mise
description: Read, change or debug a project's mise setup, including the tools, env, vars, tasks, hooks and settings in mise.toml, and running commands or tasks through mise. Use when a repository has mise.toml, .mise.toml, mise.lock, .tool-versions or a mise-tasks directory, before editing any of them, before adding a version manager, direnv, make or just there, and when a mise command fails.
---

# mise

mise installs a project's tools, sets its environment variables and runs its tasks, all from `mise.toml`, in place of nvm or pyenv, direnv, and make or just. Use what `mise.toml` declares: run a task, not the command it wraps, and add tools, variables and tasks there (commands below), not to a `.envrc`, `Makefile` or `justfile` the project does not already use. npm, uv and cargo still install packages. `mise status` lists all of it, and any untrusted config it skipped.

This skill ships inside mise and matches the running version (`mise version`). Where it is silent, trust `mise <command> --help` over memory; <https://mise.jdx.dev> may describe a newer release.

## Ask mise instead of parsing mise.toml

One file is not the configuration. mise merges the global config, every `mise.toml` from the filesystem root down to the current directory, `mise.local.toml` and environment files, and a request such as `latest` or `24` only becomes a version when mise resolves it. Run these from the directory you are working in:

| Question                                                 | Command                        |
| -------------------------------------------------------- | ------------------------------ |
| Which config files apply, lowest precedence first        | `mise config ls`               |
| What each key of a file does, and which keys are ignored | `mise config explain`          |
| Which tools are selected, and the version each resolved  | `mise ls --current --json`     |
| Which executable a command name runs                     | `mise which node`              |
| The environment a command gets, with `PATH`              | `mise env --json`              |
| Each `[env]` variable and the file that sets it          | `mise set`                     |
| Each `[vars]` value and the file that sets it            | `mise vars`                    |
| The effective value of a setting                         | `mise settings get jobs`       |
| The tasks                                                | `mise tasks ls --json`         |
| Everything about one task                                | `mise tasks info build --json` |
| What is wrong with the setup                             | `mise doctor`                  |

`mise env`, `mise set` and `mise vars` print real values, secrets included. Do not paste their output anywhere.

## Change config with a command where there is one

These pick the right file, keep its formatting and comments, and install what they add:

```sh
mise use node@24            # add or change a tool, and install it
mise unuse node             # remove a tool
mise set NODE_ENV=test      # set an [env] variable
mise unset NODE_ENV         # remove it
mise settings --local jobs=4
mise tasks add lint -- cargo clippy
mise upgrade --bump --pr --deps # experimental: one PR, tools and lockfiles
```

By default they write the shared `mise.toml`. `mise.local.toml` holds one person's overrides and is not committed, so write there only when asked: `mise use --env local node@25`. `mise unuse` is the exception: it edits the first config that declares the tool, which can be `mise.local.toml`, so name the file when that matters: `mise unuse --path mise.toml node`.

## Rules that are easy to guess wrong

A `mise.toml` that uses the common sections:

```toml
[tools]
node = "24"

[env]
NODE_ENV = "development"

[vars]
region = "us-east-1"

[tasks.deploy]
description = "Deploy to the region"
run = "./scripts/deploy --region {{ vars.region }}"
```

- A value in `[env]` or `[vars]` is a string, an integer or a boolean, or a table of options for that one variable (`value`, `default`, `required`). It is never an array or nested data, and `[vars.name]` holding keys of your own is an error.
- Data that only your own scripts read goes under `[_]`, the one table mise never reads.
- `[vars]` are for templates, as in `{{ vars.name }}`, and are not exported. `[env]` is what commands see.
- A top-level key mise does not know only warns (`unknown field`), so a misspelled section does nothing and nothing fails. `mise config explain` marks it `not a key mise reads`.
- Add to `PATH` with `env._.path`. A `PATH` key in `[env]` is ignored.
- A version request of `"24"` is a prefix, not a range. `^24` and `>=20` are not accepted. Versions are not always semver, so do not sort or compare them yourself: `mise latest node@24` and `mise ls-remote node 24` answer for the tool.
- Never edit `mise.lock` by hand. `mise lock` writes it.
- `enter`, `leave` and `cd` hooks and `[[watch_files]]` run only in a shell with `mise activate`. They do not run for the commands you run or in CI; use a task or a `postinstall` hook for those.
- A file task must be executable, or mise does not list it.
- Your shell probably has no activation, so a project's tools may not be on `PATH`. `mise exec -- <command>` and `mise run <task>` use the project's tools and `[env]`, and install what is missing first unless the `auto_install` setting or the one for that command (`exec_auto_install`, `task.run_auto_install`) is off. A missing tool is then not an error: the command runs whatever `PATH` has, so check `mise ls --current` for `(missing)` before you trust the version that ran.

## Check your change

```sh
mise config explain     # is every key one mise reads?
mise ls --current       # do the tools resolve? (missing) means: mise install
mise tasks validate     # after changing tasks
mise run --dry-run build
```

## The documentation

`docs/` next to this file holds every page of the mise documentation for this version, as Markdown. Read the page that matches the work instead of guessing:

- [docs/index.md](docs/index.md): every page with a one-line description. Start here when nothing below fits.
- [docs/configuration/reference.md](docs/configuration/reference.md): every key mise reads from `mise.toml`, with a file for each section, such as [docs/configuration/reference/vars.md](docs/configuration/reference/vars.md)
- [docs/configuration.md](docs/configuration.md): which config files mise loads and which one wins
- [docs/configuration/settings.md](docs/configuration/settings.md): every setting, its default and its environment variable
- [docs/tasks/index.md](docs/tasks/index.md): TOML tasks, file tasks, arguments and dependencies
- [docs/cli/index.md](docs/cli/index.md): every command. `mise use` is `docs/cli/use.md` and `mise tasks add` is `docs/cli/tasks/add.md`.
- [docs/troubleshooting.md](docs/troubleshooting.md): a tool that is not found, the wrong version, an untrusted config, failed installs
