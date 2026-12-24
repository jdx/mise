# `daemons_settings` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`, experimental

Project-wide daemon options.

- `daemons_settings.namespace` (`string`): Fixed pitchfork namespace for this project, replacing the hashed default so other projects can refer to its daemons by qualified ID.
- `daemons_settings.namespace_per_worktree` (`boolean`): Append a worktree-specific suffix to an explicit namespace when the project root is a linked git worktree. Default: `true`.
- `daemons_settings.label` (`string`): Project component of this project's proxy hostnames, shared with other projects that set the same label, so their daemons are served as one project. Daemon IDs still use the namespace. Needs pitchfork 2.41.0 or later.

## Examples

### `daemons_settings`

```toml
[daemons_settings]
namespace = "my-app"
namespace_per_worktree = true
label = "my-system"
```
