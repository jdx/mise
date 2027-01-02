# `dotfile_groups` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`

named directory trees of dotfiles, applied with `mise dotfiles apply` or `mise bootstrap` while [bootstrap] dotfile_groups selects them (or is unset).

- `dotfile_groups.<name>` (`table`): a directory tree of dotfiles deployed into a target directory.
- `dotfile_groups.<name>.root` (`string`): the directory tree the group deploys, by default the directory named after the group; a relative path resolves against dotfiles.root.
- `dotfile_groups.<name>.target` (`string`): target directory, absolute or starting with ~/; a Tera template with the context variant targets get, such as "{{ env.HOME }}". Default: `"~"`.
- `dotfile_groups.<name>.depends` (`string[]`): dotfile groups (by name) and whole-file entries (by target path) mise writes before it deploys this group and its entries.
- `dotfile_groups.<name>.requires_tools` (`boolean`): `mise bootstrap` applies this group and its entries after it installs [tools] instead of before, for files that need one of the tools; `mise dot apply` treats it like any other. What depends on it waits too. Default: `false`.
- `dotfile_groups.<name>.mode` (`string`): how the tree is deployed. Choices: `"symlink-each"`, `"copy"`, `"symlink"`. Default: `"symlink-each"`.
- `dotfile_groups.<name>.exclude` (`string[]`): glob patterns of source paths to skip, as for [dotfiles] exclude, in addition to the dotfiles.exclude setting.
- `dotfile_groups.<name>.dot_prefix` (`boolean`): deploy each source path component named `"dot-<name>"` as `".<name>"`, like GNU Stow's --dotfiles. Default: `false`.
- `dotfile_groups.<name>.manifest` (`string`): source manifest used to select managed files from the tree. Choices: `"git"`.
- `dotfile_groups.<name>.relative` (`boolean`): link by a path relative to the link's directory; overrides the dotfiles.relative_symlinks setting (ignored on Windows).
- `dotfile_groups.<name>.entries` (`table`): entries for parts of the tree, written like [dotfiles] entries and applied only while the group is selected. A whole-file entry is keyed by its target path and cut out of the walk; a block, line, or merge edit is keyed by the path of the file it edits, then "/" and an id. A missing source is found under the root at the entry's path inside the group's target, and a relative source starts at the root; an entry outside the group's target needs a source.
- `dotfile_groups.<name>.entries.<key>` (`string | table`): an entry of a group: a whole-file entry's source path, or a table as in [dotfiles] for a whole-file entry or a block, line, or merge edit.
- `dotfile_groups.<name>.entries.<key>.encrypt` (`boolean`): encrypt tracked file contents before storing them in Git; the live file remains plaintext. Default: `false`.
- `dotfile_groups.<name>.entries.<key>.allow_plaintext` (`boolean`): track modes only: accept that credential-named files are saved in plaintext history and any connected origin. Applies to a directly tracked file, or to the files the "include" list of a directory selects, which are then saved without a warning. A directory without "include" keeps the builtin credential filtering. Default: `false`.
- `dotfile_groups.<name>.entries.<key>.source` (`string`): source file or directory.
- `dotfile_groups.<name>.entries.<key>.content` (`string`): literal inline file content; alternative to source.
- `dotfile_groups.<name>.entries.<key>.mode` (`string`): how to apply a whole-file source to the target; omitted uses the group's mode. "absent" removes a file or symlink at the target and takes no source. "track" saves the file's history where it is, and "track-local" saves it in this machine's local-only history, which is never shared. "fnox" writes the file fnox stores for the target (`fnox set --file`) with mode 0600 and takes no source. Choices: `"symlink"`, `"symlink-each"`, `"copy"`, `"template"`, `"absent"`, `"track"`, `"track-local"`, `"fnox"`.
- `dotfile_groups.<name>.entries.<key>.exclude` (`string[]`): glob patterns to skip when the mode walks a directory (symlink-each, copy with a directory source, or a tracked directory, where they are relative to the tracked path); a pattern without "/" matches any path component, one with "/" is anchored to the root.
- `dotfile_groups.<name>.entries.<key>.include` (`string[]`): history only (mode = "track"): the only paths of the tracked directory that are captured, relative to it and matched like "exclude"; without it the whole tree is captured with the builtin credential filtering, and an explicit "exclude" still wins. A selected file is captured even when it looks like a credential store, in plaintext unless the entry sets encrypt.
- `dotfile_groups.<name>.entries.<key>.manifest` (`string`): source manifest used to select managed files from a directory. Choices: `"git"`.
- `dotfile_groups.<name>.entries.<key>.remove_empty` (`boolean`): template mode only: remove the target when the template renders empty or whitespace-only; a target that changed since mise last wrote it needs --force. Default: `false`.
- `dotfile_groups.<name>.entries.<key>.create_if_missing` (`boolean`): copy and template modes, or inline content: write the target only when nothing exists there yet, leaving an existing file's content and permissions alone; a target that was deleted is created again on the next apply. Not for directory sources. Default: `false`.
- `dotfile_groups.<name>.entries.<key>.dot_prefix` (`boolean`): symlink-each and directory copy only: deploy each source path component named `"dot-<name>"` as `".<name>"`, like GNU Stow's --dotfiles; exclude still matches source names. Default: `false`.
- `dotfile_groups.<name>.entries.<key>.main_checkout` (`boolean`): symlink and symlink-each only: when the source is inside a linked Git worktree, link to the same path in the repository's main checkout instead, so the link keeps working after the worktree is removed; the source must exist there.
- `dotfile_groups.<name>.entries.<key>.relative` (`boolean`): symlink and symlink-each only: link by a path relative to the link's directory instead of an absolute one; overrides the dotfiles.relative_symlinks setting (ignored on Windows).
- `dotfile_groups.<name>.entries.<key>.permissions` (`string`): octal permissions for the target, such as "0600"; overrides what copy, template, and inline content entries set, and on its own manages only the permissions of an existing target; on a merge entry it sets the mode only when apply creates the target, never on one that exists (Unix only).
- `dotfile_groups.<name>.entries.<key>.autosave` (`boolean`): track only: false saves the path only on `mise dotfiles save <path>`.
- `dotfile_groups.<name>.entries.<key>.enabled` (`boolean`): false turns off an entry inherited from another config file.
- `dotfile_groups.<name>.entries.<key>.variants` (`table[]`): OS/profile variants: history streams for track mode, or optional destinations for deployment modes. Same keys as `dotfiles.<target>.variants`, in [`dotfiles`](https://mise.jdx.dev/configuration/reference/dotfiles.md).
- `dotfile_groups.<name>.entries.<key>.depends` (`string[]`): dotfile groups (by name) and whole-file entries (by target path) mise writes before it renders or reads this entry, in addition to the group's own. Not for edits or track modes.
- `dotfile_groups.<name>.entries.<key>.requires_tools` (`boolean`): `mise bootstrap` applies this entry after it installs [tools] instead of before, for a template, a fnox file or an edit that runs one of the tools; `mise dot apply` treats it like any other. What depends on it waits too. Always true in a group that sets it. Default: `false`.
- `dotfile_groups.<name>.entries.<key>.block` (`string`): edit entry: block content, maintained between marker comments.
- `dotfile_groups.<name>.entries.<key>.template` (`string`): template engine to render block content with; currently only "tera". Choices: `"tera"`.
- `dotfile_groups.<name>.entries.<key>.line` (`string`): edit entry: exact line to ensure exists.
- `dotfile_groups.<name>.entries.<key>.position` (`string`): where to insert a missing line. Choices: `"append"`, `"prepend"`. Default: `"append"`.
- `dotfile_groups.<name>.entries.<key>.comment` (`string`): comment prefix for edit marker lines; inferred from the file extension when omitted.
- `dotfile_groups.<name>.entries.<key>.merge` (`boolean | string`): edit entry: true sets the keys of source (default: the file's path under the group root) on a JSON, JSONC, TOML, YAML, or INI target and leaves the target's other keys to the application that also writes it; "missing" sets only the keys the target has no value for; the format comes from the target's extension unless "format" names it. Choices: `true`, `"missing"`.
- `dotfile_groups.<name>.entries.<key>.format` (`string`): merge only: the format of the target and source when the target's extension doesn't name it, such as "jsonc" for VS Code's settings.json or "ini" for an extensionless INI file. Choices: `"json"`, `"jsonc"`, `"toml"`, `"yaml"`, `"ini"`.
- `dotfile_groups.<name>.entries.<key>.prune` (`boolean`): merge = true only: also remove a key from the target when it leaves the source, if it still holds the value mise last wrote there; a key whose value changed since stays, with a warning. mise records the keys it writes from the first apply with prune = true, so keys that left the source earlier stay. Default: `false`.

## Examples

### `dotfile_groups`

```toml
[dotfile_groups.nvim]
root = "nvim"
target = "~/.config/nvim"
mode = "symlink-each"
exclude = ["README.md"]
```

### `dotfile_groups.<name>`

```toml
[dotfile_groups.nvim]
root = "nvim"
target = "~/.config/nvim"
mode = "symlink-each"
```
