---
description: "Manage one block, one line, or a few keys of a file that something else owns, and leave the rest of the file alone."
socialDescription: "Manage one block, line, or set of keys in a file that something else owns."
---

# Edit part of a file

An edit entry manages one piece of a file and leaves the rest alone: a block
between marker comments, a single line, or a few keys of a JSON, TOML, YAML, or
INI file. Use it for a file that you or an application also edit by hand.

Edit entries live in `[dotfiles]`. Each key is the target path followed by an
id that names the edit within that file:

```toml
[dotfiles]
"~/.zshrc/aliases" = { block = '''
alias ll='ls -l'
alias la='ls -la'
''' }
"~/.ssh/config/include" = { line = "Include ~/.ssh/config.d/*", position = "prepend" }
"~/.gitconfig/identity" = { source = "snippets/git-identity.tmpl", template = "tera" }
```

`"~/.zshrc/aliases"` edits `~/.zshrc` with the id `aliases`. Ids can contain
letters, digits, `_`, `-`, and `.`. `mise dot apply` applies edits along with
the rest of `[dotfiles]`, and `mise dot status` and `mise dot diff` report
them.

To add `mise activate` to your shell's startup file, use
[shell activation](/bootstrap/shell.html) instead of writing the block
yourself.

## Blocks {#blocks}

A `block` sits between two marker comments named by the entry's id. The
`aliases` entry above writes:

```sh
# >>> mise:aliases >>> managed by mise — do not edit between markers
alias ll='ls -l'
alias la='ls -la'
# <<< mise:aliases <<<
```

Applying replaces whatever is between the markers. If the block is missing,
mise appends it to the file. Everything else in the file stays as it is.

mise picks the marker comment from the file extension: `--` for Lua, `"` for
`.vim` files, `;;` for Lisp, `;` for INI, `//` for C-like languages such as
JavaScript, Go, and Rust, and `#` for everything else, including files without
an extension such as `.zshrc`. Set `comment = "..."` to use another prefix.
`~/.vimrc` has no extension, so it gets `#`, which Vim does not read as a
comment; set `comment = '"'` on edits to `~/.vimrc`.

A file that cannot hold line comments, such as JSON, cannot take a block. To
set keys in a JSON, TOML, YAML, or INI file, use a [merge entry](#merge);
otherwise [manage the whole file](/dotfiles/managed.html).

### Block content from a file {#block-content-from-a-file}

To keep a block's content in its own file instead of inline, set `source` and
`template = "tera"`, as the `identity` entry above does. mise renders the file
with [Tera](/templates.html) before it writes the block, and content without
Tera syntax renders unchanged. A relative `source` starts from the directory of
the config file that declares the entry. A table with only `source` is a
[whole-file entry](/dotfiles/managed.html#whole-file-entries), not an edit.

## Lines {#lines}

A `line` entry adds the given text if that exact line is missing. By default
mise appends it; set `position = "prepend"` to insert it at the beginning of the
file. Once the line is there, apply leaves it wherever it is. Other bytes,
including line endings, stay unchanged. The value must be a single line; use a
block for several.

## Set keys in a config file {#merge}

Some applications write their own state into the file that holds the settings
you care about: Codex rewrites `~/.codex/config.toml`, Claude Code rewrites
`~/.claude/settings.json`, and other tools rewrite a YAML file on every change.
A `symlink` or `copy` entry fights them for the whole file, and a block does
not survive an application that rewrites the file.

A `merge` entry owns only the keys in its source. Everything else in the file
stays the application's:

```toml
[dotfiles]
"~/.codex/config.toml/shared" = { source = "codex/shared.toml", merge = true }
"~/.claude/settings.json/shared" = { source = "claude/shared.json", merge = true }
"~/.omp/agent/config.yml/shared" = { source = "omp/shared.yml", merge = true }
```

The source holds the keys you want, in the same format as the target, which
mise infers from the target's `.json`, `.jsonc`, `.toml`, `.yaml`, `.yml`, or
`.ini` extension. For a file whose extension doesn't name its format, set
`format` to `"json"`, `"jsonc"`, `"toml"`, `"yaml"`, or `"ini"`:

```toml
[dotfiles]
"~/.config/Code/User/settings.json/shared" = { source = "vscode/shared.json", merge = true, format = "jsonc" }
"~/.config/pip/pip.conf/shared" = { source = "pip/shared.conf", merge = true, format = "ini" }
```

With `codex/shared.toml` containing:

<!-- schema: skip -->

```toml
model = "gpt-5"

[tui]
theme = "light"
```

applying sets `model` and `tui.theme` and leaves the rest of
`~/.codex/config.toml` as it is, including `[plugins.*]` tables and comments
the application wrote. A missing target is created from the source.

### How keys merge

- Tables and objects that exist on both sides merge recursively; all other
  values, including arrays, are replaced by the source's value.
- Keys that exist only in the target stay untouched. Removing a key from the
  source leaves it in the target unless the entry sets
  [`prune = true`](#merge-prune).
- `mise dot status` and `mise dot diff` inspect only keys present in the source,
  and with `prune` the keys that left it, so keys added by the application never
  show as drift.
- `template = "tera"` renders the source before merging, as for blocks.
- Omitting `source` reads the target's path under
  [`dotfiles.root`](/configuration/settings.html#dotfiles.root) (for example,
  `"~/.codex/config.toml/shared" = { merge = true }` reads
  `<dotfiles.root>/.codex/config.toml`).
- Two merge entries that set the same key in one file to different values are
  refused. For a `template = "tera"` entry, conflict checking happens when both
  entries apply in the same run (not when filtering to one target). mise does
  not compare a merge entry against block or line edits on the same file, so do
  not let both own the same key.

### Supported formats

| Format     | Extension / `format`         | Behavior                                                                                                                                                                                                                                                                                                                                                                                   |
| ---------- | ---------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| TOML, YAML | `.toml`, `.yaml`, `.yml`     | Edited in place: comments, key order, and formatting of untouched keys stay intact.                                                                                                                                                                                                                                                                                                        |
| JSON       | `.json`                      | Preserves key order and indentation and rewrites only when an owned key differs. Rejects comments (use `jsonc` instead).                                                                                                                                                                                                                                                                   |
| JSONC      | `.jsonc`, `format = "jsonc"` | Edited in place like TOML and YAML, keeping comments, indentation, trailing commas, and untouched keys (applies to the source too). Other JSON5 syntax, such as single-quoted strings or unquoted keys, is rejected.                                                                                                                                                                       |
| INI        | `.ini`, `format = "ini"`     | Follows Python `configparser` rules: `[name]` sections (top-level keys belong to none), `key = value` or `key: value` (or valueless keys), indented continuation lines (including blank lines), `#` or `;` full-line comments only (`a = b ; c` keeps `; c` in the value), flat case-sensitive sections and keys, last value wins for duplicates, and untouched lines are never rewritten. |

Any target that fails to parse in its configured format is reported and never
overwritten.

### Remove keys that leave the source {#merge-prune}

By default, a key you delete from the source stays in every target it was
merged into. Set `prune = true` to retire it there too:

```toml
[dotfiles]
"~/.codex/config.toml/shared" = { source = "codex/shared.toml", merge = true, prune = true }
```

Suppose `codex/shared.toml` enabled a plugin:

<!-- schema: skip -->

```toml
[plugins."old@market"]
enabled = true
```

After you delete that table from the source, `mise dot status` reports the entry
as `differs (no longer in the source: plugins."old@market".enabled)`, and
`mise dot apply` removes the key and the tables it leaves empty.

- mise records which keys the entry wrote, with a digest of each value. The
  record starts with the first apply that has `prune = true`, so keys that left
  the source before then stay. Apply once with `prune = true` before you delete
  a key.
- A key goes only if it still holds the value mise last wrote. If the value
  changed, apply leaves it, says so once, and no longer counts it as mise's.
- A key that another merge entry for the same file sets stays. When you apply
  only some entries and another one for the file is a template, the removal
  waits for an apply that includes both. `status` and `diff` with a target
  argument show the same.
- In YAML, a key that is not text (such as `80:`), a mapping with a tag, and a
  list with a tag inside it stay with the same message, because mise cannot
  tell whether the application changed them.
- An array is one value, so a removed item is an ordinary change to the array.
- Every key in the source counts as mise's, including one the file already had.
  When you [switch from a symlink](#switch-from-symlink-to-merge), trim the
  source down to the keys you own before you add `prune`.
- `prune` needs `merge = true`. With `merge = "missing"` the application may have
  chosen the value, so mise ignores an entry that has both, with a warning.
- Deleting the whole entry removes nothing. To retire all of its keys, empty the
  source file and apply, then delete the entry.
- `mise dot unapply` leaves the keys in the file and stops counting them as
  mise's. With `--group`, that goes for what the merges of that group wrote.
- An entry is its target, its id, and the config file that declares it, so an
  entry in another project does not remove what this one wrote. When you move
  one to another config file, apply once before you delete a key from its source.
- The next `mise dot apply` or `mise bootstrap` that loads the config file drops
  the record of a deleted entry. If you add the entry back before then, it still
  owns its old keys.
- On a host that [`mise bootstrap remote`](/bootstrap/remote.html) copies projects
  to, a project is known by its Git origin and its path in that repository, or by
  its path on the machine you run it from when it has no origin. When that
  changes, apply once before you delete a key from a source.

### Switch from symlink to merge

Point the merge entry at the same source as the old `symlink` entry. If the
target is a link to that source, `mise dot apply` replaces the link with a
regular copy before merging so the application's keys survive when you later
trim the source down to owned keys. A target linking anywhere else is refused.

### Defaults the application may change {#merge-missing}

Some keys are worth shipping as a default but belong to the application once
it has picked a value, such as the model a `/model` command writes. Use
`merge = "missing"` for those. It sets only the keys the target has no value
for, next to a regular `merge = true` entry for the keys you enforce:

```toml
[dotfiles]
"~/.codex/config.toml/shared" = { merge = true }
"~/.codex/config.toml/defaults" = { source = "codex/defaults.toml", merge = "missing" }
```

- A key the target already has keeps its value, even a different one. A key
  the application removes is filled in again on the next apply.
- A table that exists on both sides is compared key by key, so a default
  inside it is added without touching its siblings. A value that is not a
  table counts as present, so a source table under it is skipped.
- `mise dot status` and `mise dot diff` report only missing keys, never a
  differing value.
- A `missing` entry never conflicts with another entry for the same key: the
  other entry's value wins whichever applies first.

### Set permissions when mise creates the file {#merge-permissions}

A `merge` entry takes `permissions`, an octal string such as `"0600"`. mise sets
that mode when apply creates the target and never changes the mode of a file
that already exists, because the application that writes it owns the file. That
suits a file you seed with placeholders and then fill in, such as a token:

```toml
[dotfiles]
"~/.config/mise/conf.d/private.local.toml/seed" = { source = "templates/private.toml", merge = "missing", permissions = "0600" }
```

The first apply creates the file from the source at `0600`. Later applies add
only the keys it lacks, so the token you type stays, and a deleted file is
created again. To keep an existing file's mode too, add a
[permissions-only entry](/dotfiles/lifecycle.html#permissions) for the same path.
Merge entries for one file that declare different modes are refused, and
`permissions` is ignored with a warning on Windows. Block and line edits do not
take `permissions`.

### Fill in secrets for missing keys {#merge-secrets}

A `merge = "missing"` entry with `template = "tera"` can call
<code v-pre>{{ secret(name="...") }}</code> for a declared
[secret input](/bootstrap/secrets.html). mise reads or prompts for a secret only
when the key it fills is missing from the target, so a key you have already
set never asks for its value again:

```toml
[bootstrap.secrets]
github_token = "MISE_GITHUB_TOKEN"
npm_token = "NPM_TOKEN"

[dotfiles]
"~/.config/mise/conf.d/private.local.toml/seed" = { source = "templates/private.toml", template = "tera", merge = "missing", permissions = "0600" }
```

```toml
# templates/private.toml
[env]
MISE_GITHUB_TOKEN = "{{ secret(name='github_token') }}"
NPM_TOKEN = "{{ secret(name='npm_token') }}"
```

With `mise dot apply --prompt-secrets`, a new machine is prompted for both
tokens and the file is created. Later, add `PYPI_TOKEN` to the source and apply
again: mise prompts only for that token and leaves the other two as they are.

| Aspect               | Behavior                                                                                                                                                                             |
| -------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `status` and `diff`  | Never read or prompt for a secret; missing keys show as missing, and diffs display <code v-pre>‹secret:name›</code>.                                                                 |
| `mise bootstrap`     | Cannot preflight these secrets up front because needed keys depend on the file at apply time; an unavailable secret stops the run at that entry.                                     |
| Declarations         | Every `secret()` must be declared in `[bootstrap.secrets]`, even if its target key already exists.                                                                                   |
| Template expressions | Insert each `secret()` directly without filters (such as `\| upper`) that alter or drop the placeholder.                                                                             |
| Escaping             | Values are inserted verbatim, so quotes or newlines may need escaping for the target format; if the merged file fails to parse, mise reports the error without printing secret text. |
| `merge = true`       | Cannot use `secret()`, because an enforced merge would overwrite values you changed later.                                                                                           |

## Conflicts and removal {#conflicts}

Edits apply without `--force`. mise reports an error when a block's markers
are damaged, or when the target is a symlink; point the edit at the real file
you want to change instead. A `[dotfiles]` edit to a root-owned file, such as
`/etc/hosts`, requires running mise as root; see
[Files outside your home directory](/dotfiles/targets.html#root-owned-files).
To keep a block in such a file as a normal user, declare it under
[`[bootstrap.files]`](/bootstrap/files.html#blocks), which makes the change
with root privileges when the filesystem refuses it.

Deleting an edit entry from your config leaves its block, line, or keys in the
file. [`mise dot unapply`](/cli/dotfiles/unapply.html) removes a block
together with its markers. A plain line has no marker to prove mise added it,
so removing one needs `mise dot unapply --force`. Merged keys stay, because
the application may have changed them since, and `unapply` also clears the
record that [`prune`](#merge-prune) uses.

Edit entries merge across config files by target path and id, so a more local
config replaces an edit with the same id. An edit declared in
[a dotfile group](/dotfiles/groups.html#group-edits) applies only while that
group is selected. The
[reference](/dotfiles/reference.html#edit-keys) lists every edit key. A key
that belongs to a whole-file entry, such as `mode`, `variants`, or `enabled`,
makes mise warn and ignore the edit entry.
