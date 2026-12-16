# `vars` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`

variables to set for use in config templates.

- `vars._` (`table`): vars modules.
- `vars._.file` (`table | string | (string | table)[]`): files to load variables from (dotenv, json, yaml, or toml). Same keys as `env._.file`, in [`env`](https://mise.jdx.dev/configuration/reference/env.md).
- `vars._.source` (`table | string | (string | table)[]`): bash scripts to run, taking the variables they export; a table reads `path` or `paths`, `tools` and `redact`, and its `expand`, `find_up` and `required` have no effect. Same keys as `env._.file`, in [`env`](https://mise.jdx.dev/configuration/reference/env.md).
- `vars.<name>` (`string | integer | true | table`): a variable: its value, or a table with `value`, `default`, `required` or `age`.
- `vars.<name>.value` (`string | integer | true`): value of variable.
- `vars.<name>.tools` (`boolean`): load tools before resolving.
- `vars.<name>.redact` (`boolean`): redact the value from logs.
- `vars.<name>.default` (`string | integer`): fallback value, used when the process environment, another config file and a saved answer all leave the variable unset or empty.
- `vars.<name>.prompt` (`string`): question to ask once, on a machine with no saved answer, when a command is run with a prompt flag such as mise bootstrap --prompt-vars.
- `vars.<name>.required` (`true | string`): fail unless the process environment, another config file, or a saved answer supplies a value: true, or help text shown in the error.
- `vars.<name>.age` (`string | table`, experimental): age-encrypted value (simplified format); or [experimental] age-encrypted value (complex format).
- `vars.<name>.age.value` (`string`, experimental): age-encrypted value.
- `vars.<name>.age.format` (`string`, experimental): compression format for the encrypted value. Choices: `"raw"`, `"zstd"`.
- `vars.<name>.age.tools` (`boolean`): load tools before resolving.
- `vars.<name>.age.redact` (`boolean`): redact the value from logs.

## Examples

### `vars`

```toml
[vars]
region = "us-east-1"
image = "ghcr.io/me/app:{{ vars.region }}"

[tasks.deploy]
run = "deploy --region {{ vars.region }}"
```

### `vars._.file`

```toml
[vars._]
file = "vars.toml"
```

### `vars._.source`

```toml
[vars._]
source = "scripts/vars.sh"
```

### `vars.<name>`

```toml
[vars]
region = "us-east-1"
replicas = 3

[tasks.deploy]
run = "deploy --region {{ vars.region }} --replicas {{ vars.replicas }}"
```

### `vars.<name>.default`

```toml
[vars.region]
default = "us-east-1"
```

### `vars.<name>.prompt`

```toml
# Asked once by `mise bootstrap --prompt-vars`, then remembered
[vars.region]
prompt = "Which region?"
default = "us-east-1"
```

### `vars.<name>.required`

```toml
[vars.region]
required = "Set region in mise.local.toml"
```

### `vars.<name>.age`

```toml
[vars.api_key]
age = { value = "YWdlLWVuY3J5cHRpb24ub3JnL3YxCi0+IFgyNTUxOSBN...", format = "zstd" }
```
