# `packages` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`, experimental

native packages for this project, keyed by name or `provider:name` with provider-specific version requirements.

- `packages.<key>` (`string`)

## Examples

### `packages`

```toml
[settings]
experimental = true
lockfile = true

# Use a mise version that supports lockfile revision 7 on every machine.
# Older writers can replace the lockfile and discard pins.
# On Unix, run mise lock, then mise install --locked. For lockfiles older
# than revision 5, use mise lock --upgrade first. With pkg-config installed,
# check the version with mise exec -- pkg-config --modversion zlib.
# Resolution uses Conda metadata. Installation rejects archives requiring
# binary prefix relocation, package hooks or a Python environment.
[packages]
zlib = "*"
```

### `packages.<key>`

```toml
[packages]
"conda:zlib" = ">=1.2"
```
