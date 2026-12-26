---
description: "Move from nvm, pyenv, direnv and Make, keep credentials local, and run Python tests in a uv virtual environment."
---

# Everyday workflows

Each recipe is independent. Save the block as `mise.toml` at the project root,
review it and run the check from that directory.

## Keep nvm and pyenv version files {#version-files}

Start with a repository containing `.nvmrc` and `.python-version`, each with
one supported numeric version. If your `.envrc` only exports an application
mode, move that value into the same config.

```toml
[settings]
idiomatic_version_file_enable_tools = ["node", "python"]

[env]
APP_MODE = "development"

[tasks.versions]
run = ["node --version", "python --version", "node -p process.env.APP_MODE"]
```

Run `mise install` and `mise run versions`. Expect both project versions
followed by `development`. Check `mise ls --current` for the two file paths.
For scripts with more complex exports, follow [the direnv guide](/direnv.html).

## Keep credentials out of Git {#credentials}

With Git and a POSIX shell, add `.env.local` to `.gitignore` and check
`git check-ignore .env.local` **before** creating the file. Start with a
dummy line `APP_TOKEN=example` and no inherited `APP_TOKEN`.

```toml
[env]
APP_MODE = "development"
_.file = { path = ".env.local", redact = true }

[tasks.check-token]
run = 'test -n "$APP_TOKEN" && echo "Token present"'
```

`mise run check-token` should print `Token present` without printing the
value. The file stays plaintext on disk and its variables are available
to child processes. For narrower access use a [secrets provider](/environments/secrets/).
Commit the config and ignore rule only.

## Move one Make target at a time {#make}

For a repository with Make installed and a working `make test` target,
keep the old entry point while teaching the team the new one.

```toml
[tasks.test]
run = "make test"

[tasks.check]
depends = ["test"]
```

Run `mise run check` and compare its result with `make test`. Once callers
use the task, replace `make test` in the config with the actual test command.
Avoid making the Make target call back into the same task.

## Run Python tests with uv {#uv}

For a Python package with a `tests` directory containing standard-library
`unittest` tests and no external dependencies, let uv create the environment
and use its interpreter explicitly. This example uses POSIX paths.

```toml
[tools]
python = "3.14"
uv = "latest"

[tasks.venv]
run = "uv venv --python python .venv"
outputs = [".venv/pyvenv.cfg"]
sources = ["mise.toml"]

[tasks.test]
depends = ["venv"]
run = ".venv/bin/python -m unittest discover -s tests"
```

Ignore `.venv/` in Git. Run `mise run test` in a fresh checkout and check
the test count and `OK`. For an existing `uv.lock`, use
[uv sync](/mise-cookbook/python.html#mise-uv) instead.
