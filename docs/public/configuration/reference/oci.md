# `oci` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`, experimental

configuration for `mise oci build`.

- `oci.from` (`string`): Base image reference (overrides the oci.default_from setting).
- `oci.tag` (`string`): Default tag applied to the built image.
- `oci.workdir` (`string`): Working directory baked into the image config.
- `oci.entrypoint` (`string[]`): Entrypoint baked into the image config.
- `oci.cmd` (`string[]`): Cmd baked into the image config.
- `oci.user` (`string`): User baked into the image config.
- `oci.user_id` (`integer`): Numeric UID assigned to tar layer entries.
- `oci.group_id` (`integer`): Numeric GID assigned to tar layer entries. Defaults to user_id when unset.
- `oci.mount_point` (`string`): Override where mise installs go in the image (default /mise).
- `oci.copy` (`table[]`): Host files or directories copied into the image as independent layers.
- `oci.copy[].host` (`string`): host path to copy, relative to the config file when not absolute.
- `oci.copy[].image` (`string`): absolute non-root image path without `.` or `..` components.
- `oci.env` (`table`): Extra env vars baked into the image config.
- `oci.env.<NAME>` (`string`): value of this environment variable.
- `oci.labels` (`table`): Labels baked into the image config.
- `oci.labels.<key>` (`string`): value of this image label.

## Examples

### `oci`

```toml
[oci]
from = "debian:bookworm-slim"
tag = "ghcr.io/my-org/devenv:v1"
workdir = "/workspace"
cmd = ["bash"]

[oci.env]
EDITOR = "vim"

[oci.labels]
"org.opencontainers.image.source" = "https://github.com/my-org/my-app"
```

### `oci.from`

```toml
[oci]
from = "debian:bookworm-slim"
```

### `oci.copy`

```toml
[[oci.copy]]
host = "./config"
image = "/etc/my-app"
```
