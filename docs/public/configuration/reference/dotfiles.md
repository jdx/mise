# `dotfiles` in mise.toml

Part of the [mise.toml reference](https://mise.jdx.dev/configuration/reference.md), generated from https://mise.jdx.dev/schema/mise.json. Names in angle brackets, such as `tasks.<name>`, stand for a key you choose,
and `<list>[].<key>` is a key of each table in a list.

Type: `table`

dotfiles applied with `mise dotfiles apply` or `mise bootstrap`, keyed by target path or a logical name when every variant overrides the target; an omitted source for the latter resolves the relative key under dotfiles.root.

- `dotfiles.<target>` (`string | table`): a dotfile: the source path of a whole-file entry, or a table describing a whole-file entry or an edit.
- `dotfiles.<target>.encrypt` (`boolean`): encrypt tracked file contents before storing them in Git; the live file remains plaintext. Default: `false`.
- `dotfiles.<target>.allow_plaintext` (`boolean`): track modes only: accept that credential-named files are saved in plaintext history and any connected origin. Applies to a directly tracked file, or to the files the "include" list of a directory selects, which are then saved without a warning. A directory without "include" keeps the builtin credential filtering. Default: `false`.
- `dotfiles.<target>.source` (`string`): source file or directory.
- `dotfiles.<target>.content` (`string`): literal inline file content; alternative to source.
- `dotfiles.<target>.mode` (`string`): how to apply a whole-file source to the target; omitted uses dotfiles.default_mode. "absent" removes a file or symlink at the target and takes no source. "track" saves the file's history where it is, and "track-local" saves it in this machine's local-only history, which is never shared. "fnox" writes the file fnox stores for the target (`fnox set --file`) with mode 0600 and takes no source. Choices: `"symlink"`, `"symlink-each"`, `"copy"`, `"template"`, `"absent"`, `"track"`, `"track-local"`, `"fnox"`.
- `dotfiles.<target>.exclude` (`string[]`): glob patterns to skip when the mode walks a directory (symlink-each, copy with a directory source, or a tracked directory, where they are relative to the tracked path); a pattern without "/" matches any path component, one with "/" is anchored to the root.
- `dotfiles.<target>.include` (`string[]`): history only (mode = "track"): the only paths of the tracked directory that are captured, relative to it and matched like "exclude"; without it the whole tree is captured with the builtin credential filtering, and an explicit "exclude" still wins. A selected file is captured even when it looks like a credential store, in plaintext unless the entry sets encrypt.
- `dotfiles.<target>.manifest` (`string`): source manifest used to select managed files from a directory. Choices: `"git"`.
- `dotfiles.<target>.remove_empty` (`boolean`): template mode only: remove the target when the template renders empty or whitespace-only; a target that changed since mise last wrote it needs --force. Default: `false`.
- `dotfiles.<target>.create_if_missing` (`boolean`): copy and template modes, or inline content: write the target only when nothing exists there yet, leaving an existing file's content and permissions alone; a target that was deleted is created again on the next apply. Not for directory sources. Default: `false`.
- `dotfiles.<target>.dot_prefix` (`boolean`): symlink-each and directory copy only: deploy each source path component named `"dot-<name>"` as `".<name>"`, like GNU Stow's --dotfiles; exclude still matches source names. Default: `false`.
- `dotfiles.<target>.main_checkout` (`boolean`): symlink and symlink-each only: when the source is inside a linked Git worktree, link to the same path in the repository's main checkout instead, so the link keeps working after the worktree is removed; the source must exist there.
- `dotfiles.<target>.relative` (`boolean`): symlink and symlink-each only: link by a path relative to the link's directory instead of an absolute one; overrides the dotfiles.relative_symlinks setting (ignored on Windows).
- `dotfiles.<target>.permissions` (`string`): octal permissions for the target, such as "0600"; overrides what copy, template, and inline content entries set, and on its own manages only the permissions of an existing target; on a merge entry it sets the mode only when apply creates the target, never on one that exists (Unix only).
- `dotfiles.<target>.autosave` (`boolean`): track only: false saves the path only on `mise dotfiles save <path>`.
- `dotfiles.<target>.enabled` (`boolean`): false turns off an entry inherited from another config file.
- `dotfiles.<target>.block` (`string`): block content, maintained between marker comments.
- `dotfiles.<target>.template` (`string`): template engine to render block content with; currently only "tera". Choices: `"tera"`.
- `dotfiles.<target>.line` (`string`): exact line to ensure exists.
- `dotfiles.<target>.position` (`string`): where to insert a missing line. Choices: `"append"`, `"prepend"`. Default: `"append"`.
- `dotfiles.<target>.comment` (`string`): comment prefix for edit marker lines; inferred from the file extension when omitted.
- `dotfiles.<target>.merge` (`boolean | string`): tracked file (mode = "track"): "union" keeps both sides' lines when this machine and another changed the same lines, instead of pausing sync on a conflict; for append-only files. edit entry: true sets the keys of source (default: the target's path under dotfiles.root) on a JSON, JSONC, TOML, YAML, or INI target and leaves the target's other keys to the application that also writes it; "missing" sets only the keys the target has no value for; the format comes from the target's extension unless "format" names it. Choices: `"missing"`, `"union"`, `true`.
- `dotfiles.<target>.format` (`string`): merge only: the format of the target and source when the target's extension doesn't name it, such as "jsonc" for VS Code's settings.json or "ini" for an extensionless INI file. Choices: `"json"`, `"jsonc"`, `"toml"`, `"yaml"`, `"ini"`.
- `dotfiles.<target>.prune` (`boolean`): merge = true only: also remove a key from the target when it leaves the source, if it still holds the value mise last wrote there; a key whose value changed since stays, with a warning. mise records the keys it writes from the first apply with prune = true, so keys that left the source earlier stay. Default: `false`.
- `dotfiles.<target>.variants` (`table[]`): OS/profile variants: history streams for track mode, or optional destinations for deployment modes.
- `dotfiles.<target>.variants[].os` (`string | string[]`): operating system (linux, macos, windows, or unix), optionally with an architecture such as linux/arm64; a list matches any of its values.
- `dotfiles.<target>.variants[].profile` (`string`): mise environment selected with -E or MISE_ENV.
- `dotfiles.<target>.variants[].default` (`boolean`): true marks the fallback for machines that match no other variant; takes no os or profile.
- `dotfiles.<target>.variants[].machine` (`boolean`): track mode only: a separate stream on every machine, never applied on another machine; must be the only variant and cannot be combined with encrypt.
- `dotfiles.<target>.variants[].target` (`string`): deployment destination override; requires either an explicit source or a safe relative entry key when every variant has a target, and is not supported in track mode.
- `dotfiles.<target>.depends` (`string[]`): dotfile groups (by name) and whole-file entries (by target path) mise writes before it renders or reads this entry, so a template, a fnox file or a copy can use files they create. A dependency that fails stops this entry and everything after it; a cycle or a name that is neither is an error. Not for edits or track modes.
- `dotfiles.<target>.requires_tools` (`boolean`): `mise bootstrap` applies this entry after it installs [tools] instead of before, for a template, a fnox file or an edit that runs one of the tools; `mise dot apply` treats it like any other. What depends on it waits too. Not for track modes. Default: `false`.

## Examples

### `dotfiles`

```toml
[dotfiles]
"~/.gitconfig" = { source = "git/config", mode = "copy" }
"~/.config/nvim" = { source = "nvim" }      # a symlink, the default mode
"~/.zshrc" = { mode = "track" }             # leave it in place, keep its history
```

### `dotfiles.<target>`

```toml
[dotfiles]
"~/.gitconfig" = { source = "git/config", mode = "copy" }
"~/.config/nvim" = { source = "nvim" }
```

### `dotfiles.<target>.source`

```toml
[dotfiles]
"~/.config/nvim" = { source = "nvim" }
```

### `dotfiles.<target>.mode`

```toml
[dotfiles]
"~/.config/nvim" = { source = "nvim", mode = "symlink" }
"~/.gitconfig" = { source = "git/config", mode = "copy" }
"~/.zshrc" = { mode = "track" }
```
