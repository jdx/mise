---
description: "Deploy whole directory trees of dotfiles as named groups, and choose which groups each machine applies."
socialDescription: "Deploy directory trees of dotfiles as groups, and choose which groups each machine applies."
---

# Groups

A group is a named directory tree of dotfiles, such as one per application or
one per machine role. mise deploys every file in the tree without a list of
entries, and each machine chooses which groups it applies.

## Define a group {#define-a-group}

Declare a group with a `[dotfile_groups.<name>]` table:

```toml
[dotfile_groups.zsh]
root = "zsh"           # links ~/.dotfiles/zsh/.zshrc to ~/.zshrc

[dotfile_groups.home]
root = "home"          # ~/.dotfiles/home
target = "~"
mode = "symlink-each"
dot_prefix = true
exclude = ["README.md"]
```

mise walks the root and deploys each file at the same path under the target.
A table that leaves `root` out deploys the directory named after the group, so
`[dotfile_groups.zsh]` with no `root` also reads `~/.dotfiles/zsh`. A relative
`root` always starts at
[`dotfiles.root`](/configuration/settings.html#dotfiles.root), not at the
directory of the config file that declares the group. Group names can contain
letters, digits, `-`, `_`, and `.`. If a more local config file defines a
group with the same name, its table replaces the whole group.

To skip the same files in every group, such as `.DS_Store` or `node_modules`,
list them once in the
[`dotfiles.exclude`](/configuration/settings.html#dotfiles.exclude) setting. A
group's own `exclude` adds to that list:

```toml
[settings.dotfiles]
exclude = [".git", ".DS_Store", "node_modules", "__pycache__"]

[dotfile_groups.zsh]

[dotfile_groups.kitty]
exclude = ["README.md"]   # and the four names above
```

### Group keys {#group-keys}

| Key              | Default        | Meaning                                                                                                                                                                                                                    |
| ---------------- | -------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `root`           | the group name | The directory tree to deploy. A relative path starts at `dotfiles.root`.                                                                                                                                                   |
| `target`         | `~`            | The directory the tree deploys into. A template; see [Target templates](#group-target-templates).                                                                                                                          |
| `mode`           | `symlink-each` | `symlink-each` links each file, `copy` copies each file and [recreates symlinks](/dotfiles/managed.html#modes), and `symlink` links the whole tree. `dot_prefix`, `manifest`, and `entries` need `symlink-each` or `copy`. |
| `exclude`        |                | Paths under the root to skip, using the [pattern syntax](/dotfiles/reference.html#patterns).                                                                                                                               |
| `dot_prefix`     | `false`        | Deploy `dot-<name>` names as `.<name>`, as described in [Visible source names](/dotfiles/targets.html#dot-prefix).                                                                                                         |
| `manifest`       |                | `"git"` deploys only files in Git's index, as described in [Deploy only files committed to Git](/dotfiles/targets.html#git-tracked-directories).                                                                           |
| `relative`       |                | Link by relative paths, as described in [Relative symlinks](/dotfiles/targets.html#relative).                                                                                                                              |
| `depends`        |                | Groups (by name) and whole-file entries (by target path) mise writes before this group and its entries, as described in [Wait for other entries](/dotfiles/lifecycle.html#depends).                                        |
| `requires_tools` | `false`        | `mise bootstrap` deploys this group and its entries after it installs `[tools]`, as described in [Wait for your tools in a bootstrap](/dotfiles/lifecycle.html#requires-tools).                                            |
| `entries`        |                | Whole-file entries for parts of the tree; see [Group entries](#group-entries). Requires `symlink-each` or `copy`.                                                                                                          |

A group with `mode = "symlink"` and an `entries` table is invalid: mise warns
and ignores the whole group. With `symlink`, mise also ignores `dot_prefix`
and `manifest`.

### Target templates {#group-target-templates}

A group's `target` is a template, rendered like a
[variant's target](/dotfiles/targets.html#platform-specific-destinations),
so the directory a group deploys into can come from the machine's
environment:

```toml
[dotfile_groups.home]
root = "home"
target = "{{ env.HOME }}"
```

The template has `vars` and the context every config file gets (`env`,
`xdg_config_home`, `config_root`, ...), but not `exec()`. It must render to an
absolute or `~/` path; otherwise mise warns and ignores the whole group. If
the template that did not work reads `vars` and the group is selected on this
machine, `apply`, `status`, `diff`, and `unapply` fail instead; the history
commands only warn. A group entry's `source` can be a
[template](/dotfiles/managed.html#source-templates) too; `root` cannot. Entry keys are not rendered, so an entry under a templated target is
keyed by its full path.

## Group entries {#group-entries}

`[dotfile_groups.<name>.entries]` describes parts of the tree with the same
syntax as [`[dotfiles]` entries](/dotfiles/managed.html#whole-file-entries),
keyed by target path. Each entry is cut out of the walk, so it decides how its
path is deployed. For example, to link a directory as a whole instead of each
file in it, so that files the application creates there also land in your
dotfiles:

```toml
[dotfile_groups.home]
root = "home"
dot_prefix = true

[dotfile_groups.home.entries]
"~/.config/kitty" = { mode = "symlink" }                     # ~/.config/kitty -> home/dot-config/kitty
"~/.ssh/config" = { mode = "copy", permissions = "0600" }
"~/.gitconfig" = { source = "git/config.tmpl", mode = "template" }
"~/.kitty-old.conf" = { mode = "absent" }
```

- An entry without `source` finds it under the root, at its path inside the
  group's target: `~/.config/kitty` in the `home` group reads
  `~/.dotfiles/home/dot-config/kitty`. With `mode = "template"`, a missing
  file falls back to the same path plus `.tera`, so
  `"~/.config/git/config" = { mode = "template" }` renders
  `home/dot-config/git/config.tera` and does not also deploy it with the
  suffix.
- A relative `source` starts at the root. When it lies inside the root, or
  inside the tree of another entry that walks a directory, that walk skips it,
  so `git/config.tmpl` is rendered to `~/.gitconfig` and not also linked to
  `~/git/config.tmpl`.
- An entry without `mode` deploys like the group: a directory the group's way,
  a file as one link, or as one copy in a `copy` group. The exception is an
  entry that sets only `permissions`: it does not inherit the group's `mode`,
  deploys nothing, and only adjusts the permissions of an existing target (see
  [Permissions](/dotfiles/lifecycle.html#permissions)). To deploy a file and set
  its permissions, set `mode` too, for example
  `{ mode = "copy", permissions = "0600" }`.
- An entry that walks a directory inherits the group's `dot_prefix` and
  `manifest`, and the group's `exclude` patterns that contain no `/`, unless
  it sets its own. The `dotfiles.exclude` setting always applies to it.
- An entry, and each target its `variants` name, cannot be the group's target
  or a directory that contains it. An entry beneath another walking entry is
  cut out of that one too. An entry beneath a directory linked as a whole
  would change a file in the root itself, so mise reports it as a conflict
  before anything is written.

To put an entry in a group, declare it under `[dotfile_groups.<name>.entries]`;
a `[dotfiles]` entry with a `group` key is invalid.

### Entries outside the target {#entries-outside-the-target}

An entry can deploy outside the group's target, so a package whose files land
in more than one place is still one group. For example, on Windows VS Code
reads its settings from `~/AppData/Roaming/Code` but an extension reads
`~/.crossnote`:

```toml
[dotfile_groups.vscode]
root = "vscode/.config"
target = "~/AppData/Roaming"

[dotfile_groups.vscode.entries]
"~/.crossnote" = { source = "crossnote", mode = "symlink" }
```

`vscode/.config/Code` is walked into `~/AppData/Roaming/Code`, and
`~/.crossnote` links to `vscode/.config/crossnote`, which the walk skips.

- An entry outside the target has no path in the tree, so it needs a `source`,
  unless its mode takes none, such as `absent`.
- The entry belongs to the group like any other: it applies only while the
  group is selected, and `mise dot unapply --group` and `mise dot apply --prune`
  remove it with the rest of the group.

To deploy only the entries and nothing else from the root, exclude everything
at the top of the tree. The `/` anchors the pattern, so entries that walk a
directory do not inherit it:

```toml
[dotfile_groups.vscode]
root = "vscode"
exclude = ["/*"]

[dotfile_groups.vscode.entries]
"~/AppData/Roaming/Code/User/settings.json" = ".config/Code/User/settings.json"
"~/.crossnote" = ".config/crossnote"
```

### Edits in a group {#group-edits}

An entry can also [edit part of a file](/dotfiles/edits.html) instead of
deploying one. Key it like a `[dotfiles]` edit, with the path of the file
followed by an id, and write it as a table with `block`, `line`, or `merge`:

```toml
[dotfile_groups.common]
root = "common"

[dotfile_groups.common.entries]
"~/.config/mise/conf.d/private.local.toml/defaults" = { source = "../templates/private.toml", merge = "missing", permissions = "0600" }
```

- The edit applies only while the group is selected. A machine that selects
  other groups leaves the file alone.
- A relative `source` starts at the group root, like the group's other
  entries, and a `merge` without one reads the file at the same path inside the
  root. A walking group does not also deploy a file that an edit reads or
  changes.
- The file being edited can be outside the group's target; a `merge` there
  needs a `source`. An edit takes the keys it takes in `[dotfiles]`, and a key
  that only whole-file entries take, such as `mode`, makes mise ignore the
  whole group with a warning.
- Deselecting the group stops the edit but leaves what it wrote in the file.
  `mise dot unapply --group` removes only the group's deployed files, so to
  remove an edit's block or line, run `mise dot unapply <path>` while the group
  is still selected.

## Select groups {#selecting-groups}

Every declared group applies until you select some. Use
`[bootstrap] dotfile_groups` to choose the groups a machine applies, for
example in that machine's `~/.config/mise/config.local.toml`:

```toml
[bootstrap]
dotfile_groups = ["home", "zsh"]
```

A more local config file's list replaces the others. `[dotfiles]` entries
apply on every machine, whichever groups it selects; the entries of a group,
including its [edits](#group-edits), apply only while it is selected.

Two selected groups cannot deploy the same target file, and one group cannot
link a directory as a whole while another places files inside it. mise
reports either case as a conflict naming both groups, before anything is
written.

### Groups without a table {#groups-without-a-table}

A selected name that no `[dotfile_groups]` table declares, but that names a
directory under [`dotfiles.root`](/configuration/settings.html#dotfiles.root),
is a group with the defaults: its directory is the root, deployed into `~`
file by file. A directory of packages then needs no tables at all:

```text
~/.dotfiles/
├── kitty/.config/kitty/kitty.conf
├── nvim/.config/nvim/init.lua
└── zsh/.zshrc
```

```toml
[bootstrap]
dotfile_groups = ["kitty", "nvim", "zsh"]
```

`~/.config/kitty/kitty.conf` links to `~/.dotfiles/kitty/.config/kitty/kitty.conf`,
and so on. Write a table only for a group that needs more, such as
`entries`, `dot_prefix`, or another `target`. The table holds only what
differs, since its `root` is still the directory of that name:

```toml
[dotfile_groups.kitty]
exclude = ["README.md"]
```

A group without a table exists only while a list selects it, while a declared
group also applies when no list is set. mise warns when the list names
something that is neither declared nor a directory.

## Apply part of a group {#apply-part-of-a-group}

`mise dot apply`, `diff`, and `status` take a file or directory that a group
deploys, and act only on what lies there:

```sh
mise dot diff ~/.config/app/a.conf   # one file of the group
mise dot apply ~/.config/app         # one directory; the rest of the group is left as it is
```

This works for `symlink-each` and `copy` groups, and for `[dotfiles]` entries
that deploy a directory with those modes. A directory also covers the
[group entries](#group-entries), other entries, and
[edits](/dotfiles/edits.html) whose targets lie inside it. A path that is
itself the target of an entry selects that entry only. A relative path starts
from the current directory.

Everything mise knows about the rest of the group stays recorded, so a later
`mise dot apply --prune` or `mise dot unapply --group` still finds it. A
`symlink` group is a single link, so it has no parts to apply. Where one link
stands in for a whole directory of a `symlink-each` group, as
[Stow](#coming-from-gnu-stow) leaves it, applying a file inside replaces that
link with a real directory and deploys everything your config has for that
directory. A directory link that leads anywhere else is a conflict, and
`--force` replaces it the same way.

A path that the group excludes or does not hold is an error, also when another
argument matches, and then nothing is applied. So is a path inside an entry
whose source does not exist yet, such as one that another entry creates: apply
both entries, or the whole config, first.

`unapply` takes only the targets of entries, or a whole group with `--group`.

## Deselect and remove groups {#deselecting-and-removing-groups}

Deselecting a group, or deleting its table, leaves its files in place, and
`mise dot status` lists them as `orphaned`. mise knows those files because it
records what each group deployed in its
[state directory](/dotfiles/reference.html#state-files). A file also becomes
orphaned when a selected group stops deploying it, for example after a new
`exclude` pattern or after you delete a copied source file. A file that any
active entry still deploys is never orphaned, even when the entry has moved to
another group. A permissions-only entry deploys nothing, so it does not keep a
file from being orphaned: dropping `mode` from an entry that deployed a file
leaves that file orphaned, and `--prune` removes it. If mise cannot read a
group, for example because its `root` is missing, it warns about the group
instead of listing its files.

To remove orphaned files, or every file of one group:

```sh
mise dot apply --prune           # apply, then remove orphaned files
mise bootstrap --prune-dotfiles  # the same, as part of a bootstrap run
mise dot unapply --group work    # remove one group's files
```

`--prune` and `unapply --group` remove a link only while it still points at
the source mise linked, and a copied file only while it still holds what mise
wrote. They leave anything you changed in place with a warning; add `--force`
to remove changed copies too. Directories that mise created and that they
empty are removed, up to the target of the group or entry that deployed the
file; a directory you made stays, even when it is empty. A target that an
older mise deployed is tracked from the first `mise dot apply` after the
upgrade that applies an entry at that target, even one with nothing to change; a
group left unselected is not applied, so its target is not tracked yet. Until
then, any directory these commands empty goes, and from then on a directory
that already held something mise deployed counts as mise's.
`unapply --group` works whether or not the group is still selected or declared. `--prune` asks before
it removes anything unless you pass `--yes`, and it covers every group and every
[directory `copy` entry](/dotfiles/managed.html#prune-directory-copies), so it
takes no target arguments.

Both commands compare files with what mise last wrote, not with the current
source, so editing a group's root does not stop `unapply --group` from
removing an untouched copy. Neither removes a path that resolves through a
linked directory, for example after you link a directory as a whole, or a path
inside `dotfiles.root`, even with `--force`, so they never delete source files.

## Add files to a group {#adding-files-to-a-group}

[`mise dot add`](/cli/dotfiles/add.html) captures a file inside a group's
target into that group's root, without writing an entry. In a `dot_prefix`
group, the source gets the `dot-` name. With the `zsh` and `home` groups from
[Define a group](#define-a-group), which both deploy into `~`, name the group
for a new file:

```sh
mise dot add --group home ~/.config/starship.toml   # -> ~/.dotfiles/home/dot-config/starship.toml
```

When several groups contain the path, mise picks the one whose target is
deepest. Among groups at the same depth, the one whose root already holds the
file wins. For a new file that no root holds yet, mise refuses until you pass
`--group`.

[`mise dot edit`](/cli/dotfiles/edit.html) opens the group's source file for a
path inside a group's tree, and takes `--group` the same way when it has to
create the file. A group with `manifest = "git"` deploys only files in Git's
index, so `add` refuses to capture into it; copy the file into the root and
`git add` it instead.

## Coming from GNU Stow {#coming-from-gnu-stow}

Groups cover the same ground as Stow packages:

| GNU Stow                        | mise                                                                                                                             |
| ------------------------------- | -------------------------------------------------------------------------------------------------------------------------------- |
| A package directory             | A directory under `dotfiles.root` that `[bootstrap] dotfile_groups` names; see [Groups without a table](#groups-without-a-table) |
| `stow --dotfiles`               | `dot_prefix = true`                                                                                                              |
| Relative links (Stow's default) | [`dotfiles.relative_symlinks`](/configuration/settings.html#dotfiles.relative_symlinks) or `relative = true`                     |
| `stow -D <package>`             | `mise dot unapply --group <name>`                                                                                                |
| `stow --adopt`                  | `mise dot add --group <name> <file>`                                                                                             |
| `--ignore` in `.stowrc`         | [`dotfiles.exclude`](/configuration/settings.html#dotfiles.exclude), with globs instead of regular expressions                   |
| Choosing which packages to stow | `[bootstrap] dotfile_groups`                                                                                                     |

Stow links a whole directory when nothing else lives in it. A `symlink-each`
group always links file by file; to link a directory as a whole, add a
`symlink` [group entry](#group-entries) for it.

To switch a machine from Stow, select the same packages and run
`mise dot apply`; there is no need to unstow first. Where Stow linked a whole
directory, such as `~/.config/kitty` to `~/.dotfiles/kitty/.config/kitty`,
`mise dot status` reports the link, and apply replaces it with a real
directory that links each file. A link into the group's root that does not
point at the directory belonging there is refused, even with `--force`,
because writing through it would change the files in the root.

## See also

- [Managed files](/dotfiles/managed.html) covers the modes, templates,
  permissions, and conflict rules that group entries share with `[dotfiles]`.
- [Edit part of a file](/dotfiles/edits.html) covers the block, line, and merge
  edits a group can declare.
- [Dotfiles reference](/dotfiles/reference.html) lists every entry key and
  status state.
