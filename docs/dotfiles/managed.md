---
description: "Link, copy, or render configuration files from sources you maintain, and control their permissions, conflicts, and removal."
socialDescription: "Link, copy, or render dotfiles from sources you maintain."
---

# Managed files

A managed file is a target that mise creates from a source you maintain: a
link to the source, a copy of it, a rendered template, or content written in
the config itself. Declare each target in `[dotfiles]` and run
[`mise dot apply`](/cli/dotfiles/apply.html).

## Entries {#whole-file-entries}

Each entry in `[dotfiles]` uses the target path as its key. Use an absolute
path or one that starts with `~/`. A source can be a file or a directory:

```toml
[dotfiles]
"~/.zshrc" = { mode = "symlink" }
"~/.ssh/config" = { source = "ssh/config", mode = "copy" }
"~/.config/nvim" = "dotfiles/nvim"
```

When you omit `source`, mise looks under
[`dotfiles.root`](/configuration/settings.html#dotfiles.root) (`~/.dotfiles`
by default) at the same path relative to your home directory: `~/.zshrc`
reads `~/.dotfiles/.zshrc`, and `~/.config/foo.toml` reads
`~/.dotfiles/.config/foo.toml`. A target outside your home directory needs a
`source` or [inline `content`](#inline-content).

A relative `source` starts from the directory of the config file that declares
it, so `source = "ssh/config"` in `~/.config/mise/config.toml` refers to
`~/.config/mise/ssh/config`. A string value, as in the `~/.config/nvim` entry
above, is a source that uses the mode from
[`dotfiles.default_mode`](/configuration/settings.html#dotfiles.default_mode).

To check your work, preview with `mise dot apply --dry-run` (add `--verbose`
to see content diffs) or [`mise dot diff`](/cli/dotfiles/diff.html), apply with
`mise dot apply`, and confirm with
[`mise dot status`](/cli/dotfiles/status.html). Apply skips targets that
already match. Name a target, or a directory, to limit any of them to
[part of your dotfiles](/dotfiles/groups.html#apply-part-of-a-group). The [reference](/dotfiles/reference.html#entry-keys) lists
every entry key.

`mise dot diff` reads the entries declared in your config, not only those you
created with `mise dot add`. It prints the difference for each target that
would change. When none would, it reports `files: all files are applied` for
whole-file entries and `edits: all edits are applied` for
[edits](/dotfiles/edits.html); `track` entries are skipped, because
[`mise dot history diff`](/cli/dotfiles/history/diff.html) covers them.

### Templates in source paths {#source-templates}

A `source` can be a template, so one entry can deploy a different file
depending on [`[vars]`](/configuration/vars.html):

<div v-pre>

```toml
[vars]
theme = "dark"

[dotfiles]
"~/.config/kitty/kitty.conf" = "themes/{{ vars.theme }}/kitty.conf"
```

</div>

To switch themes on one machine, override the var in a more local config file,
such as `~/.config/mise/config.local.toml`, and apply again:

```toml
[vars]
theme = "light"
```

The same applies to the `source` of an [edit](/dotfiles/edits.html) and of a
[group entry](/dotfiles/groups.html#group-entries). A source path template has
`vars` and the context every config file gets (`env`, `xdg_config_home`,
`config_root`, ...), but not `exec()`. A relative result starts from the
directory of the config file, as a literal path does, or from the group root
for a group entry. A `source` without
template syntax is used as written.

If a source template does not render, for example because it names a var that
is not set, `apply`, `status`, `diff`, and `unapply` fail and name the entry;
the history commands warn and leave it out. mise does not fall back to the same
entry from a broader config file. It does not fail for an entry that is not
deployed here: one with `enabled = false`, one in a group this machine does not
select, or one that a more local config file replaces.

mise renders the path each time it reads your config and does not remember the
previous result. After a var changes, `mise dot apply` points the target at the
new source; `copy` and `template` targets that differ are replaced under the
usual [conflict rules](#conflicts). `mise dot add --source` takes a path, not
a template, so write a template into `[dotfiles]` yourself.

[`unapply`](#unapplying) also reads the current value. If a var changed since the
last apply, run `mise dot apply` first; otherwise `unapply` sees a target that
does not match its source and asks for `--force`.

## Modes {#modes}

`mode` decides how mise creates the target from its source. Without it, mise
uses `dotfiles.default_mode`, which is `symlink` unless you change it.

| Mode           | What happens when you apply                                       | Use when                                                              |
| -------------- | ----------------------------------------------------------------- | --------------------------------------------------------------------- |
| `symlink`      | Create one link to a file or a whole directory.                   | Edits through the target should change the source.                    |
| `symlink-each` | Create directories and link each file within them.                | The target directory also holds files you want mise to leave alone.   |
| `copy`         | Copy a file or directory, overwriting matching files.             | The application needs a regular file or writes its own configuration. |
| `template`     | Render a source file with the [template engine](/templates.html). | The output depends on machine-specific variables.                     |
| `absent`       | Remove a file or symlink at the target; takes no source.          | A file you no longer use should not exist on any machine.             |
| `fnox`         | Write the file fnox stores for the target; takes no source.       | The file holds a secret that must stay out of your repository.        |

`mode = "track"` and `mode = "track-local"` are not deployment modes: they
save the history of a file where it is, without a source. See
[Dotfiles history](/dotfiles/history.html). On Windows, `symlink` can fall
back to copying and `symlink-each` copies unless
[`dotfiles.windows_symlinks`](/configuration/settings.html#dotfiles.windows_symlinks)
is on; see [Windows](#windows).

To link a directory as a whole:

```toml
[dotfiles]
"~/.config/nvim" = { source = "dotfiles/nvim", mode = "symlink" }
```

`symlink-each` requires a directory source. When you delete or exclude a
source file, the next apply removes its link, and other files in the target
directory stay in place. mise remembers the links it created in its
[state directory](/dotfiles/reference.html#state-files), so keep that
directory: later applies use it to update or remove those links. When two
[config environments](/configuration/environments.html) point the same
`symlink-each` target at different sources, applying with the other
environment, such as `mise -E work dot apply`, removes links that only the old
source had, repoints shared paths, and leaves unmanaged files alone.

A directory `copy` is additive. It keeps target files whose sources you
deleted or excluded, so remove those leftover copies yourself.

A symlink inside the source of a directory `copy` is recreated at the target
with the same link text, like `cp -P`, whether it leads to a file, to a
directory, or to nothing yet. With [`dot_prefix`](/dotfiles/groups.html), the
names the link goes through are translated too. A relative link that leads out
of the source directory to a file, itself or through another link, is copied as
that file instead, because the same text would lead somewhere else from the
target. On Windows, mise recreates
links only with
[`dotfiles.windows_symlinks`](/configuration/settings.html#dotfiles.windows_symlinks)
on: without it, a link to a file is copied as that file, and any other link is
an error.

When mise made such a link and an entry now places a file beneath it, apply
replaces the link with a directory first, so the file does not land where the
link leads. A directory link you made yourself stays,
and files are written through it.

::: warning Copies do not flow back
Applying a `copy` entry overwrites changes made directly to the target. Save
them to the source first with `mise dot add`; see
[Adopt files and capture edits](#capturing-changes).
:::

## Adopt files and capture edits {#capturing-changes}

To start managing a file you already have, run
[`mise dot add`](/cli/dotfiles/add.html):

```sh
mise dot add ~/.inputrc
```

mise moves the file to its source path under `dotfiles.root`
(`~/.dotfiles/.inputrc`), adds an entry to your global config, and applies it.
With the default `symlink` mode, `~/.inputrc` becomes a link to the moved
file. When the source is on another filesystem, mise copies the file, keeping
symlinks and permissions, instead of moving it.

- `--mode copy` keeps a regular file at the target. `--mode` takes `symlink`,
  `symlink-each`, `copy`, or `template`.
- `--source <path>` uses that source instead of one under `dotfiles.root`. A
  relative path starts from the current directory; the entry records it
  relative to the config file's directory when it lies inside it, and as an
  absolute path otherwise.
- `--no-apply` copies the file to its source and writes the entry without
  changing the original file, so you can review both first. It still writes
  the source: when the source already exists with different contents, `add`
  overwrites it with the live file, and asks first only in a terminal (`--force`
  or `--yes` skip the prompt).
- `--dry-run` prints the source and config changes without making them. It
  prints a `cp` line for every target that exists, whether or not its contents
  already match the source, so compare an existing source with the live file
  yourself before you add.

The entry goes to your global config, or to the file named by
[`write_targets.dotfiles`](/configuration/settings.html#write_targets.dotfiles).
Use `--local` to write the project config or `--path` to name another file.
`add` leaves out a source it can infer and the default `symlink` mode, so the
example writes `"~/.inputrc" = {}`. A mode you pass with `--mode` is always
written.

If you edit a copied target in place, run `mise dot add` on it again to save
the change back to its source:

```sh
$EDITOR ~/.config/starship.toml
mise dot add ~/.config/starship.toml
```

When the source of a file in a directory `copy` is a symlink, `mise dot add`
does not replace the link: it has nothing to capture while the target matches,
and stops if you changed the target. Edit what the link leads to instead, or
pass `--force` to replace the link with the changed file.

`mise dot add` refuses to capture a `template` target, because the rendered file
would replace the template code in the source, and any `exec()` output with it;
edit the source instead. `--force` overwrites the source anyway.

`mise dot add --changed` updates the sources of every changed regular file
managed in `copy` mode, including the files a copy-mode
[group](/dotfiles/groups.html) discovers in its tree. Each file's config must
be trusted. It skips other directory copies, symlinks, templates, and inline
content.

A copied target can also be [tracked](/dotfiles/history.html) for its
history. `mise dot add` still saves its edits to the source and leaves the
tracking entry as it is.

A target inside a [group](/dotfiles/groups.html#adding-files-to-a-group)'s
tree is captured into that group's root instead, without a new entry.

[`mise dot edit <target>`](/cli/dotfiles/edit.html) opens the target's source
in your editor, and `--apply` applies the target when the editor exits. For a
tracked or [permissions-only](#permissions) entry it opens the file itself,
and for [inline `content`](#inline-content), an `absent` entry, or an edit
without a source file it opens the config file that declares it. For a target
that is not managed yet, it first adds it the way `mise dot add --no-apply`
does, after asking (`--yes` skips the question).

## Conflicts {#conflicts}

A `symlink` or `symlink-each` entry never replaces a real file or directory
where a link should go, or a directory where a file should go. Apply stops
and lists the conflicting paths; `mise dot apply --force` replaces them,
after [keeping the old ones](#backups). A real file needs `--force` even when
its contents and permissions match the source. To keep the file's content
instead, [adopt it](#capturing-changes) with `mise dot add`.

An existing symlink that points elsewhere is repointed without `--force`. The
`--dry-run` output and the confirmation list show where it points now, which
may be a directory outside `dotfiles.root` that another tool manages:

```text
ln -sf ~/.dotfiles/zshrc ~/.zshrc
  ~/.zshrc currently links to ~/other-dotfiles/zshrc
```

A `copy`, `template`, or inline `content` entry overwrites the target's
content without `--force`, and replaces a symlink at the target with a file.
A directory where a copied, templated, or inline file should go, or a file
where a directory copy should go, is still a conflict and needs `--force`.

When `apply` is about to overwrite a `template` or `copy` target that you
edited since mise last wrote it, it warns first, so you can move the edit into
the source. For a `copy` target, `--dry-run` and the confirmation list mark it
too. A file mise has no record of, such as one that predates the entry, is not
warned about. A directory `copy` outside a
[dotfile group](/dotfiles/groups.html) has no per-file record, so its files
are not checked. Check `mise dot diff` before you change which source a target
uses.

Without a terminal (a script, `ssh` without `-t`, an agent shell), `apply` cannot
ask before replacing a `copy` target whose content differs from the source,
unless the file is [tracked](/dotfiles/history.html), because `mise dot undo`
cannot bring an untracked edit back. It stops with an error that names `--yes`;
pass `--yes` to replace the content. Copies that already match the source, and
tracked files, apply without asking.

[Edit entries](/dotfiles/edits.html#conflicts) apply without `--force`.

### Backups {#backups}

Before `--force` (or `--force-dotfiles`) replaces a real file or directory
with a link, a directory with a file, or a file with a directory, it moves the
old one into mise's state directory. It does the same before it removes a file
of yours because a `remove_empty` template renders empty. Each backup keeps the
full path it came from:

```text
~/.local/state/mise/dotfiles-backups/20261222-101500/home/me/.zshrc
~/.local/state/mise/dotfiles-backups/<time>/<full path>
```

On Windows the drive letter is the first directory, as in
`<time>\C\Users\me\.zshrc`. `<time>` is local, and gets `-2`, `-3`, and so
on when needed, so no backup is ever overwritten. Apply prints where each one
went, and `--dry-run` and the confirmation list what would move, with `<time>`
not yet filled in. `MISE_STATE_DIR` moves the state directory.

Backup guarantees and edge cases:

- `dotfiles-backups` is readable only by you.
- On the same filesystem, a backup renames the original so it keeps its
  permissions. Across filesystems, mise copies modes, owner, times, links, and
  extended attributes, then removes the original only after the copy finishes
  (a Windows copy from another drive takes the backup directory's ACL, and macOS
  does not copy a directory's ACL).
- If a backup cannot be made, including when replacing a directory that holds
  the state directory, apply stops and leaves the original untouched.
- If apply is killed mid-copy across filesystems, the original may remain at
  `<target>.mise-moving-<number>`; rename it back.

To put one back, first remove the entry from `[dotfiles]` so a later apply does
not replace it again, then:

```sh
rm ~/.zshrc # the link mise made
mv ~/.local/state/mise/dotfiles-backups/20261222-101500/home/me/.zshrc ~/.zshrc
```

mise never deletes backups, so remove the ones you no longer need.
[History](/dotfiles/history.html) does not save the state directory.

A file that a `copy`, `template`, or inline `content` entry overwrites is not
backed up, and neither is anything `mise dot unapply --force` or
`--prune --force` removes.

## Create a file only if it is missing {#create-if-missing}

`copy`, `template`, and inline `content` entries overwrite the target on every
apply. To seed a file that you then edit on the machine, such as a template for
local API tokens, set `create_if_missing = true`:

```toml
[dotfiles]
"~/.config/mise/conf.d/private.local.toml" = { source = "templates/private.toml", mode = "copy", permissions = "0600", create_if_missing = true }
```

- If nothing exists at the target, apply writes it and sets `permissions`.
- If anything but a directory exists there, including a symlink, apply leaves it
  as it is, content and permissions included. `status` reports it as applied and
  `diff` shows nothing, so edits you make are never drift.
- If you delete the target, the next apply creates it again.

The source is not read, and a template is not rendered, while its target
exists, so deleting the source does not make `apply` or `status` fail. A
directory at the target is still a [conflict](#conflicts). `create_if_missing`
requires a file source (`copy`, `template`, or inline `content`); see
[Modes and keys](/dotfiles/reference.html#modes-and-keys) for allowed key
combinations.

If an application rewrites the file and you only own some of its keys, a
[`merge`](/dotfiles/edits.html#merge) entry fits better: it sets the keys you
ship and leaves the rest alone.

Because mise did not write what you have since edited, `mise dot unapply`
leaves the file in place unless you pass `--force`; see [Unapply](#unapplying).
If the target lives in a repository, ignore it there so a token you add is not
committed.

## Templates {#templates}

A `template` entry renders its source with mise's
[Tera templates](/templates.html) on every apply:

```toml
[dotfiles]
"~/.gitconfig" = { source = "dotfiles/gitconfig.tera", mode = "template" }

[vars]
email = "you@example.com"
```

<div v-pre>

```jinja
[user]
    email = {{ vars.email }}
{% if os() == "macos" %}
[credential]
    helper = osxkeychain
{% endif %}
```

</div>

Templates can use `env`, `vars`, `exec()`, and the rest of the
[template context](/templates.html#variables). They can also read a declared
[bootstrap secret input](/bootstrap/secrets.html) with
<span v-pre>`{{ secret(name="logical_name") }}`</span>. Pass `--prompt-secrets`
to a dotfiles command to prompt securely for missing values. Applying a
template writes its rendered content and gives the target the source file's
permissions, or the ones [`permissions`](#permissions) sets. A later apply
also repairs changed permissions.

`exec()` finds the installed tools of your [`[tools]`](/dev-tools/) on `PATH`,
even when the shell you run mise from has not activated them. It also gets the
variables those tools set, such as `JAVA_HOME`, but not your `[env]`. A tool that is not
installed yet is not there, and mise does not install it to render a template.

`status`, `diff`, and `apply` render templates to compare their output. This
runs any `exec()` calls in those templates with your trusted config. Secret
values are redacted from diffs and other command output. With `--dry-run`,
mise skips rendering dotfile templates and labels them `(if changed)`. Other
config expressions can still run during a dry run, so use it only with
trusted config.

The experimental [`mise oci build`](/dev-tools/mise-oci.html#bootstrap-and-dotfiles-in-oci-images)
renders templates with a restricted context; see that page for what it
rejects.

### Share template parts between files {#template-includes}

A dotfile template can include another file, which is rendered in its place with
the same variables and functions. Here two targets share one block:

```toml
[dotfiles]
"~/.claude/CLAUDE.md" = { source = "claude.tera", mode = "template" }
"~/.codex/AGENTS.md" = { source = "codex.tera", mode = "template" }

[vars]
who = "Ada"
```

`claude.tera` has its own heading, then the shared part:

<div v-pre>

```jinja
# Claude Code
{% include "shared.tera" %}
```

</div>

`shared.tera` is itself a template:

<div v-pre>

```jinja
Rules for {{ vars.who }}.
{% if os() == "macos" %}Install packages with brew.{% endif %}
```

</div>

A relative path starts from the directory of the config file that declares the
entry, as for [`read_file()`](/templates.html#exec), in an included file too.
The name must be a literal string. An included file can include others, but not
one that includes it. A missing file is an error.

An included file can do whatever the template that includes it can, such as run
commands with `exec()`. Include only files you trust.

[Components](/templates.html#parameterized-snippets-with-components) that an
included file defines can be called from the template that includes it.

`include` also works in [blocks and merge sources](/dotfiles/edits.html) with
`template = "tera"`. It does not work in the values of `mise.toml`, and
[safe mode](/security.html#safe-mode) refuses it.

### Remove the target when a template renders empty {#remove-empty}

A template normally writes its output even when that output is empty. With
`remove_empty = true`, an output that is empty or holds only whitespace
removes the target instead. One template can then decide whether a file
exists at all, for example a work-only config:

```toml
[dotfiles]
"~/.config/app/work.toml" = { source = "work.toml.tera", mode = "template", remove_empty = true }
```

<div v-pre>

```jinja
{% if env.WORK == "1" %}
[proxy]
url = "http://proxy.example.com"
{% endif %}
```

</div>

With `WORK=1`, `mise dot apply` writes the file. Without it, the template
renders empty and the next apply removes the file. Setting the variable again
recreates it. `status` and `diff` show a pending removal before any apply.

mise removes the target only when the file is empty, holds only whitespace,
or still holds exactly what mise last wrote there. If you edited it, apply
reports a [conflict](#conflicts) and keeps the file; `mise dot apply --force`
removes it anyway. A directory at the target, and a target mise cannot read
(for example one written with `permissions = "0200"`), are conflicts too.
The record of what mise wrote is [kept locally](/dotfiles/reference.html#state-files),
so on a machine that has never applied the template, an existing target with
other content is a conflict.

Parent directories that mise created for the target are removed with it once
they are empty. In the example, if `~/.config/app` did not exist before the
first apply, removing `work.toml` also removes `app`. Directories that already
existed, that still hold other files, or that another entry needs are kept.
mise removes only directories physically inside your home directory, never
the home directory itself: `/opt/app` stays for a target `/opt/app/app.toml`,
and so does `~/.config/app` when `~/.config` is a symlink to a directory
outside your home.

`remove_empty` requires `mode = "template"`. When the target is also
[tracked](/dotfiles/history.html), `mise dot rollback` and `mise dot undo`
bring back a file this removed.

## Inline content {#inline-content}

Use `content` to write a whole file from a string in the config instead of
keeping a separate source file. On Unix the file gets permissions `0600`, so
only its owner can read and write it, unless [`permissions`](#permissions)
sets others:

```toml
[dotfiles]
"~/.config/example.conf" = { content = "enabled = true\n" }
```

`content` takes the place of `source` and `mode`. It can be combined with
`permissions`, [`create_if_missing`](#create-if-missing), `enabled`, `depends`, `requires_tools`,
and selector-only `variants`; see
[Modes and keys](/dotfiles/reference.html#modes-and-keys) for the full
compatibility table.

## Files stored in fnox {#fnox}

`mode = "fnox"` deploys a file whose content [fnox](https://fnox.jdx.dev)
stores, such as a credentials file, so the content never sits in your dotfiles
repository. fnox keys the file by the same path as the target, so the entry
takes no `source`:

```toml
[dotfiles]
"~/.npmrc" = { mode = "fnox" }
```

Store the file with fnox 1.44.0 or newer first. fnox encrypts it with one of
its providers, such as age, and keeps it in its global config:

```sh
mise use -g fnox
fnox set --file ~/.npmrc
```

`mise dot apply` runs `fnox get --file` for the target and writes the result
with permissions `0600`, unless [`permissions`](#permissions) sets others.
`mise dot edit ~/.npmrc` runs `fnox edit --file`, which stores your change in
fnox; apply again to deploy it. mise uses the `fnox` installed from `[tools]`,
or else the one on `PATH`, and only the one on `PATH` in
[safe mode](/security.html#safe-mode). When a variant
selects another `target`, fnox looks the file up by that path, so store it
there with `fnox set --file`. `mise dot add` does not capture fnox files,
because it would copy the secret into your dotfiles repository.

Reading a file from fnox can prompt, for example for a passphrase. `--dry-run`
lists fnox entries without reading them, and `mise dot diff` says that the
content differs without printing it. `mise dot status` reads the file to
compare it, as it renders a template. `mise oci build` skips fnox entries,
because anyone who can pull an image can read its layers.

## Wait for other entries {#depends}

By default, `mise dot apply` plans every entry before it writes any of them, so
a template or an [fnox](#fnox) entry cannot use a file that the same apply
creates. `depends` makes an entry wait. It lists dotfile groups, by name, and
whole-file entries, by target path:

```toml
[dotfile_groups.secrets]
root = "secrets"
mode = "copy"
target = "~/.config/fnox"

[dotfiles]
"~/.workrc" = { mode = "fnox", depends = ["secrets"] }
"~/.npmrc" = { mode = "fnox", depends = ["~/.ssh/encryption_ed25519"] }
"~/.ssh/encryption_ed25519" = { mode = "template", source = "ssh/encryption_ed25519.tera" }
```

mise writes the dependencies first, then renders or reads the entries that
depend on them. Entries without `depends` are written in the first round.

- A group can name other groups and entries. Its entries wait for the same
  dependencies, in addition to their own.
- A dependency that the apply leaves out, such as an entry you did not name in
  `mise dot apply <target>`, counts as already applied.
- A name that is neither a group nor an entry target is an error, as is a cycle.
- If a round fails, mise stops there: the rounds before it stay written, and
  mise lists the entries that were not applied because of it.
- `--dry-run` lists the entries that depend on others without rendering or
  reading them, and the confirmation prompt appears once per round.
- Edits and `mode = "track"` entries take no `depends`.

### Wait for your tools in a bootstrap {#requires-tools}

[`mise bootstrap`](/bootstrap.html#how-it-runs) applies dotfiles before it
installs `[tools]`, so that a dotfile can add tools to the config. An entry that
runs one of those tools has to wait for them. Set `requires_tools = true`:

```toml
[tools]
fnox = "latest"

[dotfiles]
"~/.npmrc" = { mode = "fnox", requires_tools = true }

[dotfile_groups.secrets]
mode = "copy"
requires_tools = true
```

`mise bootstrap` then applies the entry after the tools and the `post-tools`
hook. A group's key covers its tree and all of its entries, and a block, line,
or merge edit accepts the key too. Whatever depends on a waiting entry waits
with it, and so does an edit of a file that such an entry writes. When one edit
of a file waits, the other edits of that file wait too. A mise configuration
that a waiting entry writes applies in the same run, except that tools it adds to
`[tools]` are installed by the next `mise bootstrap` or `mise install`.
`--prune-dotfiles` runs after the waiting entries. With `--skip tools`, these entries still apply. `mise dot apply`
installs no tools and treats the entry like any other. `mode = "track"` entries
do not take `requires_tools`.

`mise dot status` reads each entry as it is on disk, so before the first apply it
reports a template that reads a file which does not exist yet.

## Permissions {#permissions}

Set `permissions` to an octal string to give the target those permissions
instead of the ones it would otherwise get. It works with `copy` and
`template` entries that have a file source, and with inline `content`:

```toml
[dotfiles]
"~/.netrc" = { source = "netrc.tera", mode = "template", permissions = "0600" }
```

`mise dot status` reports a target whose permissions have changed since, and
the next apply sets them again.

On its own, `permissions` manages only the permissions of a file or directory
that already exists. mise never creates it, never changes its content, and
never infers a source for it from `dotfiles.root`:

```toml
[dotfiles]
"~/.ssh" = { permissions = "0700" }
"~/.ssh/config" = { permissions = "0600" }
```

For a path outside your home directory, or one that needs an owner and group,
use [`[bootstrap.files]`](/bootstrap/files.html#permissions-without-content)
instead. It accepts `permissions` too, as another name for its `mode`.

When a permissions-only target does not exist, apply warns and skips it, and
`status` counts it as `applied` with the reason
`target absent; permissions not applied`, so `mise dot status --missing` does
not fail. A directory that another entry creates in the same apply still gets
its permissions. mise does not follow a symlink at the target: `status`
reports it, apply skips it with a warning, and a link swapped in while mise
runs is refused. `mise dot edit` does not create a missing permissions-only
target, and `mise dot unapply` never removes one.

A mode that denies even the owner read access, such as `0200`, makes mise
check only the target's permissions, because it cannot read the content back.

`permissions` applies only to file entries (`copy`, `template`, inline `content`,
`fnox`, or permissions-only without wildcards), not symlinks, directory sources,
or `track`; see [Modes and keys](/dotfiles/reference.html#modes-and-keys). On
Windows, `permissions` is ignored with a warning.

## Remove files {#absent}

Use `mode = "absent"` to remove a file you no longer want on your machines,
such as the configuration of a tool you replaced:

```toml
[dotfiles]
"~/.oldrc" = { mode = "absent" }
```

`mise dot apply` deletes `~/.oldrc` if it exists and does nothing once it is
gone. The entry is the instruction, so mise removes a regular file or a symlink
without comparing its content. It removes a symlink itself, never the file or
directory the link points to. `mise dot apply --dry-run` prints
`rm <target>`, and `mise dot status` shows the entry as `would remove` while
the file is there and `absent` once it is gone.

An `absent` entry never removes a directory, or anything else that is not a
regular file or symlink, such as a socket or FIFO. For those targets, `status`
and `apply` report an error naming the path, even with `--force`, and you
remove it yourself. The one exception is a parent directory that mise created
when an earlier entry wrote this target: once the file is gone and the
directory is empty, it goes too, as [for templates](#remove-empty).

An `absent` entry accepts `enabled`, `depends`, `requires_tools`, and `variants`, plus `autosave`
(no effect) and explicit `false` values for `encrypt`, `relative`, and
`main_checkout` (see [Modes and keys](/dotfiles/reference.html#modes-and-keys)).
mise warns and ignores an entry that sets another entry or edit key; an unknown
key (such as a misspelled `enable = false`) warns and ignores only that key,
leaving the entry active. No other entry can place a file beneath an `absent`
target, and an edit entry cannot change the file it removes. The target names
one path and cannot contain `*`, `?`, or `[`; to remove a file whose name
contains those characters, declare `state = "absent"` under
[`[bootstrap.files]`](/bootstrap/files.html#removing-resources).

When the removed path is [tracked](/dotfiles/history.html), the removal is
recorded like any other apply, so `mise dot undo` restores the file.
`mise dot unapply` leaves the target alone, because mise did not create the
file. In an image built with the experimental
[`mise oci build`](/dev-tools/mise-oci.html#bootstrap-and-dotfiles-in-oci-images),
an `absent` entry hides the base image's file at that path.

[Target variants](#platform-specific-destinations) work with `absent`, so you
can remove a file on some machines only:

```toml
[dotfiles."~/.bash_profile"]
mode = "absent"
variants = [{ os = "macos" }]
```

Machines that match no variant skip the entry.

## Directories

### Match several source files {#matching-multiple-source-files}

Source paths can contain the glob wildcards `*`, `**`, `?`, and `[ab]`. When a
wildcard source matches several paths, the target must contain matching
wildcards so that each source expands to its own target:

```toml
[dotfiles]
"~/.config/*.toml" = "dotfiles/config/*.toml"
"~/.local/share/app/**/*.json" = { source = "dotfiles/app/**/*.json", mode = "copy" }
"~/.config/app?.toml" = "dotfiles/config/app?.toml"
"~/.config/theme-[ab].toml" = "dotfiles/config/theme-[ab].toml"
```

### Exclude files {#excluding-files}

`symlink-each` entries, and `copy` entries with a directory source, walk the
source directory. Add an `exclude` list of glob patterns to skip files in it,
for example when the source is the repository that also holds `mise.toml`:

```toml
[dotfiles]
"~" = { source = ".", mode = "symlink-each", exclude = ["mise.toml", "*.md", ".git"] }
```

Patterns are relative to the source directory and follow the
[pattern syntax](/dotfiles/reference.html#patterns): a pattern without `/`,
such as `*.md`, matches a name at any depth, and a pattern with `/`, such as
`nvim/spell`, is anchored to the source root. Use `**` to match across
directories.

For `symlink-each`, excluding a file that mise linked before removes its link
on the next apply, as deleting the source would. A directory `copy` is
additive: exclusions prevent future copies but leave existing target files in
place. To leave files out of a [tracked directory](/dotfiles/history.html#exclude-files-from-one-directory),
use the tracked entry's own `exclude` list.

`exclude` is a field of the entry, so set it by editing the entry in your
config. [`mise dot exclude`](/cli/dotfiles/exclude.html) is a different,
global rule: it adds a glob to `[history] exclude` and applies to every
tracked path.

### Deploy only files committed to Git {#git-tracked-directories}

Set `manifest = "git"` on a `symlink-each` or directory `copy` entry to manage
only the files in Git's index. Use it for a dotfiles repository whose
`.gitignore` ignores everything (`*`) and opts files in with `git add -f`: the
index is already the list of files to deploy, so you do not repeat it in
mise:

```toml
[dotfiles]
"~" = { source = ".", mode = "symlink-each", manifest = "git" }
```

mise runs `git ls-files` in the source directory. Ignored and untracked files
are left alone, and removing a file from the index removes its `symlink-each`
link on the next apply. `exclude` filters the Git file list further. A Git
manifest requires a directory source and `symlink-each` or `copy` mode.

Git's `safe.directory` check stays on, so a source repository that another
user owns is an error until you add it to `safe.directory` in your Git config.

### Visible source names {#dot-prefix}

Set `dot_prefix = true` on a `symlink-each` or directory `copy` entry to keep
the files in your dotfiles repository visible. As with GNU Stow's
`--dotfiles` option, every path component named `dot-<name>` deploys as
`.<name>`, and other names deploy unchanged:

```toml
[dotfiles]
"~" = { source = "home", mode = "symlink-each", dot_prefix = true, exclude = ["README.md"] }
```

| Source                            | Target                      |
| --------------------------------- | --------------------------- |
| `home/dot-bashrc`                 | `~/.bashrc`                 |
| `home/dot-config/foo/config.toml` | `~/.config/foo/config.toml` |
| `home/bin/dot-helper`             | `~/bin/.helper`             |
| `home/.editorconfig`              | `~/.editorconfig`           |

`exclude` and `manifest = "git"` match the source names, such as
`dot-bashrc`. If two source paths deploy to the same target, such as
`dot-bashrc` and `.bashrc`, apply fails and reports both paths. `mise dot add`
refuses to capture into a `dot_prefix` entry, because it would copy target
names into the source; edit the source directly instead. A
[group](/dotfiles/groups.html) with `dot_prefix` does accept new files and
stores them under `dot-` names.

## Different targets on different machines {#platform-specific-destinations}

`variants` means one thing on a deployed entry and another on a tracked entry.
Here it picks the target path for each machine. On a
[tracked entry](/dotfiles/history.html#variants), it keeps separate contents
at the same path instead.

To deploy one source to a different path on each operating system:

```toml
[dotfiles."vscode/settings.json"]
source = "dotfiles/vscode/settings.json"
mode = "copy"
variants = [
  { os = "macos", target = "~/Library/Application Support/Code/User/settings.json" },
  { os = "linux", target = "~/.config/Code/User/settings.json" },
  { os = "windows", target = "~/AppData/Roaming/Code/User/settings.json" },
]
```

Target variants work with every deployment mode and with
[permissions-only](#permissions) entries, but not with inline `content`, whose
variants can only select. Each variant selects machines by `os` (optionally
with an architecture, such as `os = "macos/arm64"`), by `profile` (a
[config environment](/configuration/environments.html) selected with `-E` or
`MISE_ENV`), or with `default = true`. The most specific matching variant
wins, a tie makes the entry invalid, and a machine that matches no variant and
has no default skips the entry. The [variant selectors](/dotfiles/reference.html#variant-selectors)
reference has the scoring rules.

A variant's `target` overrides the table key. When every variant supplies a
`target`, the key can be a logical name, as above. Otherwise the key must be
an absolute or home-relative target path. Every target must be absolute or
start with `~/`.

A variant's `target` is a template, so a destination can follow a machine's
configuration, such as an `XDG_CONFIG_HOME` that is not `~/.config`:

```toml
[dotfiles.examplectl]
source = "dotfiles/examplectl"
mode = "symlink"
variants = [{ default = true, target = "{{ xdg_config_home }}/examplectl" }]
```

To link into the directory mise reads its config from, even when `MISE_CONFIG_DIR`
moves it, use `{{ mise_config_dir }}`:

```toml
[dotfiles."git-tools"]
source = "git"
mode = "symlink"
variants = [{ default = true, target = "{{ mise_config_dir }}/conf.d/git-tools" }]
```

The template has `vars` and the context every config file gets (`env`,
`xdg_config_home`, `config_root`, ...), but not `exec()`. It must render to an
absolute or `~/` path. The entry key is not rendered.

Changing a var that a `target` reads does not remove what was deployed at the old
path. To remove it, run `mise dot unapply <old path>` before you change the var.

When every variant supplies a `target`, you can omit `source`, and mise reads
the source from the entry key as a path under `dotfiles.root`:

```toml
[dotfiles."vscode/settings.json"]
mode = "copy"
variants = [
  { os = "macos", target = "~/Library/Application Support/Code/User/settings.json" },
  { os = "linux", target = "~/.config/Code/User/settings.json" },
]
```

This reads `~/.dotfiles/vscode/settings.json` on both machines. Such a key
cannot contain `..`. An explicit `source` applies to every variant (it can be a
[template](#source-templates)) and,
when relative, resolves from the directory of the config file. If any variant
omits `target`, the entry needs an explicit `source`, and that variant uses
the table key as its target:

```toml
[dotfiles."~/.config/example/settings.json"]
source = "dotfiles/example/settings.json"
mode = "symlink"
variants = [
  { profile = "work", target = "~/.config/example-work/settings.json" },
  { default = true },
]
```

`status`, `diff`, `apply`, and `unapply` use the selected target. Changing
which target a machine selects does not remove the file deployed at the old
one.

### Deploy an entry only for a profile {#only-for-a-profile}

A variant without a `target` only selects. With no `default` variant, a machine
that matches none skips the entry, so one entry can wait for an environment
while another file selects the rest of the setup. This entry in
`mise.ssh.toml` deploys only when `work` is also selected:

```toml
[dotfiles."~/.ssh/work_key"]
source = "ssh/work_key"
mode = "symlink"
variants = [{ profile = "work" }]
```

`MISE_ENV=ssh` skips `~/.ssh/work_key`, and `MISE_ENV=ssh,work` links it.
`profile` names one entry of the `MISE_ENV` list, in any position.

Block, line, and merge edits take no `variants`, and dotfile entries take no
`env` key; mise warns about a key it does not read. To apply edits, hooks, or
anything else only for a combination of environments, give the combination
its own config file, such as `mise.ssh-work.toml`, and select it with the
rest: `MISE_ENV=ssh,work,ssh-work`.

To give a whole set of entries to one operating system, put them in a
platform config file such as `config.macos.toml` instead, with the
[`auto_env`](/configuration/settings.html#auto_env) setting on; see
[Platform environments](/configuration/environments.html#platform-environments).
Use `variants` when one entry needs a different target on each machine.

## Relative symlinks {#relative}

By default, links point at their source by an absolute path. Set
[`dotfiles.relative_symlinks`](/configuration/settings.html#dotfiles.relative_symlinks)
to link by a path relative to the link's directory instead, as GNU Stow does.
Relative links keep working when the home directory is mounted at a different
path on another machine, for example over NFS, or when the whole tree moves:

```toml
[settings]
dotfiles.relative_symlinks = true

[dotfiles]
"~/.config/foo" = { source = "~/dotfiles/foo", mode = "symlink" } # ~/.config/foo -> ../dotfiles/foo
"~/.bashrc" = { source = "~/dotfiles/bashrc", relative = false }  # stays absolute
```

An entry's `relative` key overrides the setting, and `relative = true`
requires `symlink` or `symlink-each`. With relative links on, the next apply
repoints absolute links to the same source. Turning them off leaves relative
links that already reach the source in place. Windows ignores the option,
because directory links there are junctions, which cannot be relative.

## Links from a Git worktree {#main-checkout}

A link applied from a linked Git worktree points into that worktree, so it
breaks once the worktree is removed. Set `main_checkout = true` on a `symlink`
or `symlink-each` entry to link to the same path in the repository's main
checkout instead:

```toml
[dotfiles]
"~/.config/mise/config.toml" = { source = "mise.global.toml", main_checkout = true }
```

Applied from `~/src/project-wt`, a linked worktree of `~/src/project`, this
links `~/.config/mise/config.toml` to `~/src/project/mise.global.toml`. The
source resolves as usual, so a relative path still starts at the declaring
config's directory and a wildcard matches files in the worktree, and mise then
swaps the worktree for the main checkout in each path. A source outside a
linked worktree, such as one applied from the main checkout itself, is linked
as it is.

The link shows the main checkout's copy, not the worktree's, so the source
must exist there: a file added on the worktree's branch can be linked once it
is in the main checkout. mise reads the worktree's Git metadata from disk and
runs no Git command. A worktree of a bare repository has no main checkout, so
mise warns and links its source as written.

## Unapply {#unapplying}

Deleting an entry from your config leaves its file, block, or line in place.
Run [`mise dot unapply <target>`](/cli/dotfiles/unapply.html) first, while
mise can still identify what the entry created, or replace the entry with
[`mode = "absent"`](#absent) to remove the file on machines that already
applied it. A `state = "absent"` declaration under
[`[bootstrap.files]`](/bootstrap/files.html#removing-resources) also removes a
file that no entry created.

`mise dot unapply` removes targets without removing their `[dotfiles]`
entries or source files. It uses the current config, the filesystem, and what
mise recorded about earlier applies to decide what each entry owns:

| Entry                                   | What unapply removes                                                                         |
| --------------------------------------- | -------------------------------------------------------------------------------------------- |
| `symlink`                               | The link, only while it still points to the configured source.                               |
| `symlink-each`                          | Exact source-to-target links, including dangling ones for deleted sources. Other files stay. |
| `copy` file, `template`, inline content | The file, only while its content still matches. A changed target needs `--force`.            |
| `copy` directory                        | Matching files one by one. Unmanaged files stay.                                             |
| `permissions` only                      | Nothing.                                                                                     |
| `absent`                                | Nothing. mise does not recreate the file it removed.                                         |
| Block and line edits                    | Blocks with their markers. A plain line has no marker and needs `--force`. Merged keys stay. |

When a `symlink-each` or `copy` directory entry removes its files, empty
subdirectories under its target that mise created go too, while directories you
made stay. For a target deployed by an older mise, directory tracking begins on
the first `mise dot apply` that applies an entry at that target (even with
nothing to change): until then, any directory a removal empties goes; once
tracked, directories already holding `symlink-each` links or group-recorded
files count as mise's, whereas pre-existing directories of an ordinary `copy`
directory entry outside a group stay unowned and are left behind on unapply (see
[Groups](/dotfiles/groups.html) for group directory cleanup).

When a `symlink`, `copy`, `template`, or inline `content` target is removed,
the parent directories that mise created for it go too, once they are empty.
Directories that existed before mise wrote the target, that hold other files,
or that another remaining entry needs are kept. mise removes only directories
physically inside your home directory, never the home directory itself or
anything outside it, including through a symlinked parent.

When an entry needs `--force`, unapply stops before it removes anything and
names the entry. If you deleted a source file from a copied directory,
unapply cannot identify its old copy, so remove that file yourself. Use
`--dry-run` to preview removals.

Once a file is [tracked](/dotfiles/history.html), every `mise dot apply`,
`add`, `unapply`, and `edit` saves a checkpoint of your tracked files before
and after it runs, so [`mise dot undo`](/cli/dotfiles/undo.html) can reverse
the change.

## Files outside your home directory {#root-owned-files}

mise writes dotfiles as the user running it and never uses `sudo`. A target
such as `/etc/hosts` works only when mise runs as root, for example in a
container; otherwise apply fails with a permission error. To manage a
root-owned file from a normal user, declare it under
[`[bootstrap.files]`](/bootstrap/files.html) instead, which retries a change
with root privileges when the filesystem refuses it. It can write the whole
file or keep [one block](/bootstrap/files.html#blocks) of it. A `[dotfiles]`
block or line edit has no such retry, so on a root-owned file it still requires
running mise as root.

When mise runs as root, it refuses to follow a symlinked parent directory of a
target unless that parent sits inside a directory owned by root and writable
only by root (matching [`[bootstrap.files]`](/bootstrap/files.html)), preventing
another user from redirecting a root write, edit, or removal:

- `mise dot status` and `apply` report the symlink such a target crosses, and
  `apply` and `unapply` fail for that entry. Declare the resolved path instead.
- As any non-root user, mise follows symlinked parents normally, so `~/.config`
  can still be a link.

## Manage the mise config itself {#self-managing-mise-config}

The global mise config and `dotfiles.root` can be dotfiles too:

```toml
[settings]
dotfiles.root = "~/.dotfiles"

[dotfiles]
"~/.dotfiles" = "~/src/dotfiles"
"~/.config/mise/config.toml" = "~/src/dotfiles/mise/config.toml"
```

Clone the real repository (`~/src/dotfiles` here) before the first
`mise dot apply` or `mise bootstrap`. Use the real repository path for sources
the first run needs, because `~/.dotfiles` does not exist until mise creates
that link. Replacing `~/.config/mise/config.toml` changes what every later
mise command reads, so make sure the source holds a valid config before you
apply it.

## Windows {#windows}

By default on Windows, symlinks work as follows (`relative` and `permissions`
are ignored, and `mise dot status` accepts either links or fallback copies):

- `symlink` creates a symbolic link for a file when Windows allows it (without
  elevation once Developer Mode is on) and falls back to copying otherwise; a
  directory link is a junction.
- `symlink-each` copies each file. Because a copy does not follow its source, a
  later source edit turns it into a regular file where a link belongs, so
  `mise dot apply` refuses to overwrite it without `--force` (keeping the old
  copy in [backups](#backups)). Refresh one entry with
  `mise dot apply --force <target>`, use `mode = "copy"` to always overwrite, or
  enable `dotfiles.windows_symlinks`.
- A directory `copy` copies the file a symlink in its source leads to, and fails
  on a link that does not lead to a file.

To require real file links for both `symlink` and `symlink-each`, set
[`dotfiles.windows_symlinks`](/configuration/settings.html#dotfiles.windows_symlinks)
to `true` (requires Developer Mode or an elevated shell):

- Files that cannot be linked fail `apply` instead of falling back to copies.
- A directory `copy` recreates the symlinks in its source, as on other systems.
- Replacing earlier fallback copies with links requires `--force`.
- Turning the setting off later affects only new files: existing links stay
  links, and `mise dot unapply` on a `symlink-each` entry containing links
  requires `--force` unless the setting is on.

`~` is the user profile (`C:\Users\<user>`) on Windows, even from an MSYS2 or
Cygwin shell whose home is elsewhere. To deploy and track the dotfiles in that
shell's home, set [`MISE_TILDE_HOME`](/configuration/environment-variables.html#mise-tilde-home)
to it, for example `export MISE_TILDE_HOME="$(cygpath -w "$HOME")"` in
`~/.bashrc`. Set it for every shell you run `mise dot` from, such as with
`setx MISE_TILDE_HOME C:\msys64\home\<user>`: in a shell without it `~` is
the profile again, so `mise dot apply` there deploys to the profile.

## See also

- [Groups](/dotfiles/groups.html) deploy a directory tree and choose its parts
  per machine.
- [Edit part of a file](/dotfiles/edits.html) covers blocks, lines, and merged
  keys in files you do not own entirely.
- [Dotfiles history](/dotfiles/history.html) saves versions of the files you
  edit in place.
- [Dotfiles reference](/dotfiles/reference.html) lists every entry key and
  which keys each mode accepts.
