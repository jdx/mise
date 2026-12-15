# `daemon_providers` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`, experimental

Shared servers owned by the user. Only allowed in global configuration.

- `daemon_providers.<name>` (`table`): A PostgreSQL, CockroachDB or NATS server that every checkout shares, with a separate database or NATS account for each.
- `daemon_providers.<name>.preset` (`string`): Service preset that runs the server. Choices: `"postgres"`, `"cockroachdb"`, `"nats"`.
- `daemon_providers.<name>.version` (`string`): Version request for the preset's tool.
- `daemon_providers.<name>.port` (`integer | "auto" | table`): The server's port, the same in every checkout: a fixed port, or "auto" (the default) for the preset's default port moved by a slot derived from the provider's state directory, `$MISE_STATE_DIR/daemon-providers/<name>`, so it is never the preset's default port itself.
- `daemon_providers.<name>.port.auto` (`true`): Derive the port from the provider's slot.
- `daemon_providers.<name>.port.base` (`integer`): Port the slot is counted from. Defaults to the preset's port. The server never gets this port itself: its slot is at least 1.
- `daemon_providers.<name>.port.stride` (`integer`): Distance between consecutive slots. Defaults to 1.
- `daemon_providers.<name>.ports` (`table`): Overrides for the preset's additional named ports.
- `daemon_providers.<name>.ports.<key>` (`integer | table`): Port for this named port of the preset: a fixed port, or an allocation that gives each linked git worktree its own.
- `daemon_providers.<name>.ports.<key>.auto` (`true`): Enable per-worktree allocation of this named port.
- `daemon_providers.<name>.ports.<key>.base` (`integer`): Port used by the primary checkout. Defaults to the preset's default for this port; independent of the daemon's own `port`.
- `daemon_providers.<name>.ports.<key>.stride` (`integer`): Distance between consecutive worktree slots. Defaults to 1.
- `daemon_providers.<name>.options` (`table`): Preset options, such as `database`.
- `daemon_providers.<name>.data_dir` (`string`): Persistent server data directory; a relative path resolves inside the provider's state directory. Defaults to `$MISE_STATE_DIR/daemon-providers/<name>/data`.
- `daemon_providers.<name>.tool` (`string`): Tool to install the server from, in place of the preset's default.
- `daemon_providers.<name>.ready_timeout` (`string`): How long to wait for the server's readiness check before stopping it and failing the start, for example "15m". The wait includes first-start initialization. Defaults to "5m".
