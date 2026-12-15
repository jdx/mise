# `history` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`

dotfiles history: what is never captured, reload commands, and the setup repository (https://mise.jdx.dev/dotfiles/history.html).

- `history.encryption` (`table`): encryption for dotfiles tracked with encrypt = true.
- `history.encryption.recipients` (`string[]`): shared age, SSH, or age-plugin public recipients for all encrypted dotfiles.
- `history.exclude` (`string[]`): globs never captured by dotfiles history; a `!glob` entry re-includes a path an earlier glob excluded.
- `history.git_email` (`string`): email used for history commit authors and committers; {hostname} expands to this machine's hostname.
- `history.git_name` (`string`): name used for history commit authors and committers; {hostname} expands to this machine's hostname.
- `history.machine` (`string`): this machine's name in per-machine streams (variants = [{ machine = true }]) instead of the name generated with the history store.
- `history.reload` (`table`): commands run once after a rollback, undo, pull, or dotfiles apply writes a path matching the glob (trusted global or system config only).
- `history.reload.<key>` (`string`): command to run once when a rollback, undo, pull, or dotfiles apply writes a path matching this glob.
- `history.origin` (`table`): the setup repository this machine publishes to and fetches from; machine-local, written by `mise dot origin set`.
- `history.origin.url` (`string`): the repository url.
- `history.origin.branch` (`string`): the setup branch. Default: `"main"`.
