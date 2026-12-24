---
description: "Write a global mise task that adds tools and tasks to a new project, such as a Python and uv setup."
---

# Project scaffolding tasks

A scaffolding task is a [file task](/tasks/file-tasks.html) in your global
config that initializes a new project's `mise.toml` with `mise use` and
`mise tasks add`.

If you want projects to share live task definitions rather than copying tasks
into each repository, use [task templates](/tasks/templates.html) inside a
monorepo or [remote git includes](/tasks/task-discovery.html#remote-git-includes)
across repositories instead.

## Scaffold a Python project {#example-python-preset}

Create the global task directory:

```sh
mkdir -p ~/.config/mise/tasks/scaffold
```

File tasks in `~/.config/mise/tasks` are
[global tasks](/tasks/task-discovery.html#global-tasks), available in every
directory. Save this script as `~/.config/mise/tasks/scaffold/python`:

```bash [~/.config/mise/tasks/scaffold/python]
#!/usr/bin/env bash
#MISE description="Add Python, uv, ruff, and standard tasks to the current project"
#MISE dir="{{cwd}}"
#USAGE arg "[version]" default="3.14" help="Python version"
#USAGE flag "--force" help="Replace existing tasks with the same names"
set -euo pipefail

existing_tasks="$(mise tasks ls --no-global --hidden --name-only | sed 's|^//[^:]*:||; s|^:||')"

add_task() {
  local name="$1"
  shift
  if [[ "${usage_force:-false}" != "true" ]] && printf '%s\n' "$existing_tasks" | grep -qxF "$name"; then
    echo "Skipping existing task '$name' (pass --force to replace it)"
    return
  fi
  if [[ "${usage_force:-false}" == "true" ]]; then
    mise tasks add --force "$name" "$@"
  else
    mise tasks add "$name" "$@"
  fi
}

mise use "python@${usage_version}" uv@latest ruff@latest

add_task sync \
  --description "Sync locked dependencies" \
  --sources "pyproject.toml" --sources "uv.lock" \
  --outputs ".venv/.synced" \
  -- sh -c 'uv sync --locked && touch .venv/.synced'

add_task lint \
  --description "Lint with ruff" \
  --alias l \
  -- ruff check .

add_task test \
  --description "Run tests with pytest" \
  --alias t \
  --depends sync \
  -- uv run --locked pytest
```

<span v-pre>`#MISE dir="{{cwd}}"`</span> runs the task in the directory where
you invoke it rather than in `~/.config/mise`. The subdirectory name becomes the
task's namespace (`scaffold:python`), and the `#USAGE` comments declare the
optional `version` argument (`$usage_version`) and `--force` flag
(`$usage_force`).

The `add_task` helper checks `mise tasks ls --no-global --hidden --name-only`
(stripping any monorepo path prefix such as `//projects/api:`) before adding
each task, and stops if `mise tasks ls` fails. Running the script in a
repository that already defines `sync`, `lint`, or `test` leaves those tasks
alone unless you pass `--force` explicitly, avoiding `mise tasks add`'s
deprecated implicit overwrite. `tasks.sync` writes a `.venv/.synced` stamp file
after `uv sync --locked` succeeds so an empty `.venv` directory does not make
`sync` appear up to date.

Make the script executable:

```sh
chmod +x ~/.config/mise/tasks/scaffold/python
```

## Use it in a new project {#use-it-in-a-new-project}

```sh
mkdir my-project
cd my-project
mise run scaffold:python
mise exec -- uv init --bare
mise exec -- uv add --dev pytest
```

Pass a version argument such as `mise run scaffold:python 3.13` to pick another
Python release, or `--force` to replace existing tasks. The task installs
Python, uv, and ruff and writes this `mise.toml`:

```toml [mise.toml]
[tools]
python = "3.14"
ruff = "latest"
uv = "latest"

[tasks.sync]
description = "Sync locked dependencies"
sources = ["pyproject.toml", "uv.lock"]
outputs = [".venv/.synced"]
run = "sh -c 'uv sync --locked && touch .venv/.synced'"

[tasks.lint]
description = "Lint with ruff"
alias = "l"
run = "ruff check ."

[tasks.test]
description = "Run tests with pytest"
alias = "t"
depends = ["sync"]
run = "uv run --locked pytest"
```

uv then creates `pyproject.toml`, `uv.lock`, and `.venv`. Add your code and
tests, then run `mise run test` or `mise run lint`. Commit `mise.toml`,
`pyproject.toml`, and `uv.lock`, and add `.venv/` to `.gitignore`.

## Share reusable tasks without copying them {#share-reusable-tasks}

Scaffolding copies task definitions into each project so every repository can
customize them independently. When you want a team's repositories to stay in
sync with one shared set of tasks instead:

- Use [`[task_templates]`](/tasks/templates.html) inside a monorepo so each
  package extends shared templates with `extends = "..."`.
- Use [`task_config.includes`](/tasks/task-discovery.html#remote-git-includes)
  with a pinned `git::` URL to pull shared tasks from a central repository:

```toml [mise.toml]
[task_config]
includes = [
  "git::https://github.com/myorg/shared-tasks.git//python?ref=v1.0.0",
  "mise-tasks",
  ".mise/tasks",
]
```

Because `task_config.includes` replaces mise's
[default task directories](/tasks/task-discovery.html#default-task-directories),
list any local task directories your repository uses after the `git::` entry so
existing local tasks stay loaded and can override shared ones.
