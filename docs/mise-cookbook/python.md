---
description: "Set up Python projects with mise: a requirements.txt virtualenv, a uv project, and uv scripts with inline dependencies."
socialDescription: "Set up a requirements.txt virtualenv, a uv project, or uv scripts with mise."
---

# Python

Set up a Python project with mise: a `requirements.txt` project with a
virtualenv, a complete uv project with tasks or `[deps.uv]`, or standalone
scripts with inline dependencies. For installing Python and the virtualenv
settings, see [Python](/lang/python.html).

## Use a `requirements.txt` project with a virtualenv {#a-python-project-with-virtualenv}

This recipe expects `requirements.txt`, `app.py`, and a `tests/` directory, with
`pytest` in `requirements.txt`. mise creates and activates `.venv`, and the
`install` task populates it only when `requirements.txt` changes or the stamp
file is missing:

```toml [mise.toml]
[tools]
python = "3.14"
uv = "latest"
ruff = "latest"

[env]
_.python.venv = { path = ".venv", create = true }

[tasks.install]
description = "Install dependencies from requirements.txt"
alias = "i"
sources = ["requirements.txt"]
outputs = [".venv/.installed"]
run = [
  "uv pip install -r requirements.txt",
  '''python -c "from pathlib import Path; Path('.venv/.installed').touch()"''',
]

[tasks.app]
description = "Run the application"
depends = ["install"]
run = "python app.py"

[tasks.test]
description = "Run tests"
alias = "t"
depends = ["install"]
run = "python -m pytest tests/"

[tasks.lint]
description = "Lint the code"
alias = "l"
run = "ruff check ."
```

`install` tracks `.venv/.installed` instead of `.venv` itself because
`_.python.venv` creates the empty `.venv` directory before the task runs. If
`requirements.txt` includes other files with `-r` (such as `-r base.txt`), list
those files in `sources` too so edits trigger a reinstall. With
`depends = ["install"]`, running `mise run test` or `mise run app` installs
missing or updated packages automatically and skips `uv pip install` when
nothing changed. To reinstall every package from scratch, remove `.venv` and run
`mise run install`, or run `mise exec -- uv pip install --reinstall -r requirements.txt`.

Add `.venv/` to `.gitignore`. See [`_.python.venv`](/lang/python.html#python-venv)
for its other options.

## Use a uv project {#mise-uv}

This recipe expects a project created by `uv init` (with `pyproject.toml`,
`.python-version`, and `uv.lock`, plus `pytest` and `ruff` in your dev
dependencies). mise reads the Python version from `.python-version`, points uv
at mise's interpreter via `UV_PYTHON`, activates `.venv` automatically, and
exposes common project commands as tasks:

```toml [mise.toml]
[settings]
idiomatic_version_file_enable_tools = ["python"]
python.uv_venv_auto = "create|source"

[tools]
uv = "latest"

[env]
UV_PYTHON = { value = "{{ tools.python.path }}", tools = true }

[tasks.sync]
description = "Sync locked dependencies"
sources = ["pyproject.toml", "uv.lock"]
outputs = ["{{ env.UV_PROJECT_ENVIRONMENT | default(value='.venv') }}/.synced"]
run = [
  "uv sync --locked",
  '''python -c "import os; from pathlib import Path; Path(os.environ.get('UV_PROJECT_ENVIRONMENT') or '.venv', '.synced').touch()"''',
]

[tasks.test]
description = "Run tests"
alias = "t"
depends = ["sync"]
run = "uv run --locked pytest"

[tasks.lint]
description = "Lint with ruff"
alias = "l"
depends = ["sync"]
run = "uv run --locked ruff check ."

[tasks.fmt]
description = "Format with ruff"
depends = ["sync"]
run = "uv run --locked ruff format ."
```

`UV_PYTHON` with `tools = true` resolves after mise loads Python, so `uv sync`
and `uv run` use the interpreter mise installed rather than downloading a
separate copy. `tasks.sync` writes a `.synced` stamp inside the active uv
environment (`.venv`, or `UV_PROJECT_ENVIRONMENT` when set) so an empty `.venv`
created by `python.uv_venv_auto = "create|source"` does not make `sync` appear
up to date.

For a brand-new repository without `uv.lock` yet, run `mise install` and then
`mise exec -- uv sync` once to generate `uv.lock` and `.venv`. mise discovers
the uv project through `uv.lock`, so
[`python.uv_venv_auto`](/lang/python.html#uv-projects) takes effect once that
file exists. Use `"source"` instead of `"create|source"` if only uv should
create `.venv`.

Run `mise run test`, `mise run lint`, or `mise run fmt` from the project root.
In an activated shell, `python` also resolves to `.venv/bin/python` at the next
prompt. Check without shell activation:

```sh
mise exec -- python -c 'import sys; print(sys.executable)'
# /path/to/project/.venv/bin/python
```

### Sync dependencies automatically with `[deps.uv]` {#sync-with-deps-uv}

The experimental [`[deps.uv]`](/dev-tools/deps.html) provider replaces the
`sync` task and runs `uv sync` automatically before `mise run` and `mise exec`
whenever `pyproject.toml` or `uv.lock` changes or `.venv` is missing. Keep
`python.uv_venv_auto = "source"` so `[deps.uv]` creates `.venv` while mise
activates it:

```toml [mise.toml]
[settings]
experimental = true
idiomatic_version_file_enable_tools = ["python"]
python.uv_venv_auto = "source"

[tools]
uv = "latest"

[env]
UV_PYTHON = { value = "{{ tools.python.path }}", tools = true }

[deps.uv]
auto = true
run = "uv sync --locked"

[tasks.test]
description = "Run tests"
alias = "t"
run = "uv run --locked pytest"

[tasks.lint]
description = "Lint with ruff"
alias = "l"
run = "uv run --locked ruff check ."

[tasks.fmt]
description = "Format with ruff"
run = "uv run --locked ruff format ."
```

Setting `run = "uv sync --locked"` prevents the automatic provider from
rewriting a stale `uv.lock` before `--locked` tasks run. On a fresh clone with
no `.venv` yet, run `mise deps install uv` once before `mise exec -- python` so
`python.uv_venv_auto = "source"` sees and activates `.venv` on the first
command (`uv run --locked ...` tasks already run inside `.venv`). Check provider
status or run a manual sync with:

```sh
mise deps install uv --explain
mise deps install uv
```

### Share Python installs with uv {#syncing-python-versions-installed-by-mise-and-uv}

[`mise sync python --uv`](/cli/sync/python.html) makes the Python versions
installed by mise and by uv available to both. It shares installed
interpreters only: it does not change `.python-version`, select the project's
version, or sync packages. Use `uv sync` for project dependencies.

## Run scripts with inline dependencies {#uv-scripts}

A file task can run with `uv run` in its shebang and declare its dependencies
in a [PEP 723](https://peps.python.org/pep-0723/) block. uv installs them into a
cached environment the first time the script runs:

```python [mise-tasks/print_peps.py]
#!/usr/bin/env -S uv run --script
# /// script
# dependencies = ["requests<3", "rich"]
# ///

import requests
from rich.pretty import pprint

resp = requests.get("https://peps.python.org/api/peps.json", timeout=30)
resp.raise_for_status()
data = resp.json()
pprint([(k, v["title"]) for k, v in data.items()][:10])
```

`--script` is required when the file name does not end in `.py`. Declare uv in
`[tools]` as in the uv project recipe, make the file executable with
`chmod +x mise-tasks/print_peps.py`, and run it:

```sh
mise run print_peps
```

```text
[print_peps] $ ~/uv-project/mise-tasks/print_peps.py
Installed 9 packages in 8ms
[
│   ('1', 'PEP Purpose and Guidelines'),
│   ('2', 'Procedure for Adding New Modules'),
    #...
]
```

The same script also works inline as a `run` value in `mise.toml`; see
[TOML tasks](/tasks/toml-tasks.html#other-languages).
