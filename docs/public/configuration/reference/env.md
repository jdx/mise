# `env` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table | table[]`

environment variables to set.

- `env._` (`table`): environment modules.
- `env._.file` (`table | string | (string | table)[]`): files to load variables from (dotenv, json, yaml, or toml).
- `env._.file.path` (`string | string[]`): file to load, or a list of them; may be a glob pattern.
- `env._.file.paths` (`string[]`): files to load; each may be a glob pattern.
- `env._.file.tools` (`boolean`): load tools before resolving.
- `env._.file.expand` (`boolean`): enable shell-style variable expansion for values loaded by env._.file. Default: `false`.
- `env._.file.find_up` (`boolean`): search the config root and each parent directory for a relative env._.file path. The config root is not always the directory of the config file: for .mise/config.toml or .config/mise.toml it is the directory that holds .mise or .config. An absolute path searches its own directory and each parent for its file name. Default: `false`.
- `env._.file.redact` (`boolean`): redact the value from logs.
- `env._.file.required` (`boolean | string`): no effect on a file or script: a path that does not exist is skipped whether or not this is set.
- `env._.path` (`table | string | (string | table)[]`): directories to add to PATH, ahead of tool paths unless `position = "append"`.
- `env._.path.path` (`string | string[]`): directory to add to PATH, or a list of them.
- `env._.path.paths` (`string[]`): directories to add to PATH.
- `env._.path.tools` (`boolean`): load tools before resolving.
- `env._.path.position` (`string`): where env._.path puts the directory. prepend (the default) adds it ahead of tool paths. append adds it after tool paths and ahead of the inherited PATH. Choices: `"prepend"`, `"append"`. Default: `"prepend"`.
- `env._.python` (`table`): python environment.
- `env._.python.venv` (`string | table`): python virtual environment to activate.
- `env._.python.venv.create` (`boolean`): create a new virtual environment if one does not exist. Default: `false`.
- `env._.python.venv.path` (`string`): path to python virtual environment to use.
- `env._.python.venv.python` (`string`): python version to use.
- `env._.python.venv.python_create_args` (`string[]`): additional arguments to pass to python when creating a virtual environment.
- `env._.python.venv.uv_create_args` (`string[]`): additional arguments to pass to uv when creating a virtual environment.
- `env._.source` (`table | string | (string | table)[]`): bash scripts to run, taking the variables they export; a table reads `path` or `paths`, `tools` and `redact`, and its `expand`, `find_up` and `required` have no effect. Same keys as `env._.file`.
- `env.<NAME>` (`table | string | integer | boolean`): an environment variable: its value, or a table with `value`, `default`, `required` or `age`.
- `env.<NAME>.value` (`string | integer | boolean`): environment variable value; false removes the variable.
- `env.<NAME>.tools` (`boolean`): load tools before resolving.
- `env.<NAME>.redact` (`boolean`): redact the value from logs.
- `env.<NAME>.required` (`string | boolean`): a variable with its own value cannot be required; only `required = false` is accepted; or a variable without a value must be required: `true` or help text on how to set it; or require this environment variable to be defined before mise runs or in another config file. Can be a boolean or a help string. A variable that carries its own `value` cannot also be `required = true`.
- `env.<NAME>.default` (`string | integer`): fallback value to use when the environment variable is unset or empty.
- `env.<NAME>.age` (`string | table`, experimental): age-encrypted value (simplified format); or [experimental] age-encrypted value (complex format).
- `env.<NAME>.age.value` (`string`, experimental): age-encrypted value.
- `env.<NAME>.age.format` (`string`, experimental): compression format for the encrypted value. Choices: `"raw"`, `"zstd"`.
- `env.<NAME>.age.tools` (`boolean`): load tools before resolving.
- `env.<NAME>.age.redact` (`boolean`): redact the value from logs.
- `env.<NAME>.age.required` (`boolean | string`): require this environment variable to be defined before mise runs or in another config file. Can be a boolean or a help string. A variable that carries its own `value` cannot also be `required = true`.

## Examples

### `env`

```toml
[env]
NODE_ENV = "development"
DATABASE_URL = "postgres://localhost/app_dev"
PORT = 3000                                  # numbers and booleans work too
APP_ROOT = "{{ config_root }}"               # templates
PATH_EXTRA = "{{ env.HOME }}/bin"
UNWANTED = false                             # unset a variable set elsewhere

[env._]
file = ".env"                                # load a dotenv file
path = ["node_modules/.bin", "./bin"]        # prepend to PATH
```

### `env._`

```toml
[env._]
file = ".env"
path = ["node_modules/.bin"]
source = "scripts/env.sh"
```

### `env._.file`

```toml
[env._]
file = ".env"                                    # one file

# or several, with options
# file = [".env", { path = ".env.secrets", redact = true }]
```

### `env._.file.tools`

```toml
[env._]
file = { path = ".env", tools = true }
```

### `env._.file.expand`

```toml
[env._]
file = { path = ".env", expand = true }
```

### `env._.file.find_up`

```toml
# Use the nearest .env, in this directory or above it
[env._]
file = { path = ".env", find_up = true }
```

### `env._.file.redact`

```toml
[env._]
file = { path = ".env.secrets", redact = true }
```

### `env._.file.required`

```toml
# Accepted, but it changes nothing: a file that does not exist is skipped either way
[env._]
file = { path = ".env.local", required = false }
```

### `env._.path`

```toml
[env._]
path = ["node_modules/.bin", "{{ config_root }}/bin"]
```

### `env._.python`

```toml
[env._.python]
venv = { path = ".venv", create = true }
```

### `env._.python.venv`

```toml
[env._.python]
venv = { path = ".venv", create = true }
```

### `env._.source`

```toml
# Run a script and keep the variables it exports
[env._]
source = "scripts/env.sh"
```

### `env.<NAME>`

```toml
[env]
NODE_ENV = "development"
PORT = 3000
DEBUG = true
APP_ROOT = "{{ config_root }}"
GOPATH = false                    # remove it from the environment
```

### `env.<NAME>.value`

```toml
[env.API_URL]
value = "https://staging.example.com"
tools = true                      # can read what installed tools set
```

### `env.<NAME>.tools`

```toml
# Evaluated after tools are on PATH
[env.GOBIN]
value = "{{ env.GOPATH }}/bin"
tools = true
```

### `env.<NAME>.redact`

```toml
# Hidden in output and logs
[env.API_TOKEN]
value = "{{ env.EXTERNAL_API_TOKEN }}"
redact = true
```

### `env.<NAME>.required`

```toml
# Fail with this message when it is not set
[env.DATABASE_URL]
required = "Set DATABASE_URL, for example in .env.local"
```

### `env.<NAME>.default`

```toml
# Keep a value that is already set; otherwise use this
[env.LOG_LEVEL]
default = "info"
```

### `env.<NAME>.age`

```toml
# `mise set --age-encrypt API_KEY=…` writes this
[env]
API_KEY = { age = "YWdlLWVuY3J5cHRpb24ub3JnL3YxCi0+IFgyNTUxOSBN..." }

# or, to set options on it
[env.DB_PASSWORD]
age = { value = "YWdlLWVuY3J5cHRpb24ub3JnL3YxCi0+IFgyNTUxOSBN...", format = "zstd", redact = true }
```
