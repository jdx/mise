# `flake` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`, experimental

the flake development shell this project's environment includes, below the project's tools and [env]. `mise activate`, `mise exec`, `mise run` and `mise env` use it; `mise install` prepares it. Only for project config.

- `flake.shell` (`string | false`): which development shell to load: the name of one in the flake of this directory, such as "default"; a flake directory with an optional #name, such as "./nix#ci"; or false for none, which turns off one that a config further up selects.
