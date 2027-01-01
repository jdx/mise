---
description: "Link, copy, or render configuration files from sources you maintain, and control their permissions, conflicts, and removal."
socialDescription: "Link, copy, or render dotfiles from sources you maintain."
---

# Managed files

Use managed files when you want to keep a source in your dotfiles repository
and put it to work on one or more machines. If you want to keep editing a file
in place and save its history, [track it instead](/dotfiles/history.html).

## Adopt one file

Suppose you want your existing `~/.inputrc` in your dotfiles repository.
Back it up first. Preview the change with `mise dot add --dry-run ~/.inputrc`.
If the source already exists, compare the files before proceeding because
`add` can overwrite it. With the default settings, the first command below moves `~/.inputrc` to
`~/.dotfiles/.inputrc`, records the entry in your global config and puts a
symlink at the original path.

```sh
mise dot add ~/.inputrc
mise dot status
mise dot edit ~/.inputrc
mise dot diff
```

Check the link with `mise dot status`. With a symlink, an edit to the source
is immediately visible at the target, so an empty diff is expected. For a
[copy](#modes), review the diff and run `mise dot apply` to update the target.
If the destination already has changes you want, save them before you
[resolve a conflict](#conflicts).

Once that file works, choose the next change you need.

- [Render a template or use encrypted content](/dotfiles/content.html).
- [Deploy a directory or choose different paths per machine](/dotfiles/targets.html).
- [Set permissions, order changes or remove an entry](/dotfiles/lifecycle.html).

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
`source` or [inline `content`](/dotfiles/content.html#inline-content).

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

[`unapply`](/dotfiles/lifecycle.html#unapplying) also reads the current value. If a var changed since the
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
is on; see [Windows](/dotfiles/targets.html#windows).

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
deleted, renamed or excluded, until you
[prune the leftover copies](#prune-directory-copies).

A copied file takes its source's permissions as well as its content. When only
the permissions differ, for example after `chmod +x` on the source, `status` and
`diff` report it and the next apply sets them. To give the target permissions
other than its source's, set
[`permissions`](/dotfiles/lifecycle.html#permissions). Windows has no such
permissions, so only the content is compared there.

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
link leads. It does the same with a link to the directory being copied, such as
the one left when you change an entry from `symlink` to `copy`, whoever made it.
The source keeps its files. A link to any other part of the source stops the
apply until you remove it. A directory link you made yourself that leads
somewhere else stays, and files are written through it.

::: warning Copies do not flow back
Applying a `copy` entry overwrites changes made directly to the target. Save
them to the source first with `mise dot add`; see
[Adopt files and capture edits](#capturing-changes).
:::

### Remove leftover copies {#prune-directory-copies}

`--prune` removes the copies of a directory `copy` entry that it no longer
deploys, and leaves every other file in the target alone:

```toml
[dotfiles]
"~/.config/app/conf.d" = { source = "conf.d", mode = "copy" }
```

```sh
mv conf.d/20-old.conf conf.d/20-new.conf
mise dot apply --prune --dry-run  # copies 20-new.conf, then: rm ~/.config/app/conf.d/20-old.conf
mise dot apply --prune            # asks before it removes anything, unless you pass --yes or there is no terminal
mise bootstrap --prune-dotfiles   # the same, as part of a bootstrap run
```

- mise removes only what it has recorded in its
  [state directory](/dotfiles/reference.html#state-files). Each apply records
  the files that hold what their source holds. Copies made by a mise from before
  it kept this record therefore need one `mise dot apply` while their source is
  still there. A file that already had the same content before the first apply
  counts as mise's.
- A copy that changed since stays, and mise says so each time. `--force`, which
  also replaces [conflicting files](#conflicts), removes it.
- A file that an [edit](/dotfiles/edits.html) in your config manages a part of
  stays.
- A symlink that mise recreated is removed as a link. A path that is reached
  through a linked directory stays.
- A directory goes with its last file if mise created it.
- If the source has no files at all, as when its disk is not mounted, nothing is
  removed and mise warns. An apply with a missing source fails.
- When you remove the entry from its config file, its copies are pruned too.
  They stay when the entry is only disabled, not valid, or for another machine,
  and when its config file is not loaded or no longer exists. Pruning in one
  project therefore leaves the copies of another alone.

The files of a [group](/dotfiles/groups.html#deselecting-and-removing-groups)
are pruned by the same command, with the rules described there.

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

Run it again on a directory deployed with `symlink-each`, on its own or as part
of a [group](/dotfiles/groups.html), to capture the files you created or
replaced there since. Files that already link to their source stay as they are,
and so do source files the directory does not have, such as excluded ones. To
stop deploying a file, delete it from the source.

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
tracked or [permissions-only](/dotfiles/lifecycle.html#permissions) entry it opens the file itself,
and for [inline `content`](/dotfiles/content.html#inline-content), an `absent` entry, or an edit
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
warned about. Scripts can read the same check from
[`mise dot status --json`](/dotfiles/reference.html#since-last-write) before
they apply. Check `mise dot diff` before you change which source a target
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
leaves the file in place unless you pass `--force`; see [Unapply](/dotfiles/lifecycle.html#unapplying).
If the target lives in a repository, ignore it there so a token you add is not
committed.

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

## See also

- [Groups](/dotfiles/groups.html) deploy a directory tree and choose its parts
  per machine.
- [Edit part of a file](/dotfiles/edits.html) covers blocks, lines, and merged
  keys in files you do not own entirely.
- [Dotfiles history](/dotfiles/history.html) saves versions of the files you
  edit in place.
- [Dotfiles reference](/dotfiles/reference.html) lists every entry key and
  which keys each mode accepts.
