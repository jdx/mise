---
description: "Set the order in which files are applied, choose permissions and check what happens to local edits before removing a file."
---

# Permissions and removal

Set the order in which files are applied, choose permissions and check what happens to local edits before removing a file.

## Wait for other entries {#depends}

By default, `mise dot apply` plans every entry before it writes any of them, so
a template or an [fnox](/dotfiles/content.html#fnox) entry cannot use a file that the same apply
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
directory is empty, it goes too, as [for templates](/dotfiles/content.html#remove-empty).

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

[Target variants](/dotfiles/targets.html#platform-specific-destinations) work with `absent`, so you
can remove a file on some machines only:

```toml
[dotfiles."~/.bash_profile"]
mode = "absent"
variants = [{ os = "macos" }]
```

Machines that match no variant skip the entry.

## Unapply {#unapplying}

Deleting an entry from your config leaves its file, block, or line in place.
Run [`mise dot unapply <target>`](/cli/dotfiles/unapply.html) first, while
mise can still identify what the entry created, or replace the entry with
[`mode = "absent"`](/dotfiles/lifecycle.html#absent) to remove the file on machines that already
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

Return to [managing a file](/dotfiles/managed.html).
