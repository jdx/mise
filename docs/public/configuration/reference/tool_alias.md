# `tool_alias` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`

Tool version aliases.

- `tool_alias.<tool>` (`string | table`): the backend this tool name points to, or a table with its backend and version aliases.
- `tool_alias.<tool>.backend` (`string`): where the alias goes.
- `tool_alias.<tool>.versions` (`table`): tool version aliases.
- `tool_alias.<tool>.versions.<key>` (`string`): version alias points to.
- `tool_alias.<tool>.<key>` (`string`): version alias points to.

## Examples

### `tool_alias`

```toml
[tool_alias]
# `tf` is another name for terraform, and `my-cli` installs from a GitHub release.
tf = "terraform"
my-cli = "github:my-org/my-cli"
```

### `tool_alias.<tool>`

```toml
[tool_alias]
tf = "terraform"
"my-cli" = "github:my-org/my-cli"

[tool_alias.node.versions]
lts = "22"
stable = "24"
```

### `tool_alias.<tool>.backend`

```toml
[tool_alias.ripgrep]
backend = "aqua:BurntSushi/ripgrep"
```

### `tool_alias.<tool>.versions`

```toml
# `mise use node@lts` now means node 22.
[tool_alias.node.versions]
lts = "22"
stable = "24"
```
