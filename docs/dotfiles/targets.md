---
description: "Deploy a directory, choose a destination for each platform and control where a link points across worktrees."
---

# Directories and target paths

Deploy a directory, choose a destination for each platform and control where a link points across worktrees.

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
place until you [prune them](/dotfiles/managed.html#prune-directory-copies). To leave files out of a [tracked directory](/dotfiles/history.html#exclude-files-from-one-directory),
use the tracked entry's own `exclude` list.

To skip the same names in every entry and
[group](/dotfiles/groups.html), set
[`dotfiles.exclude`](/configuration/settings.html#dotfiles.exclude) instead.
An entry's own `exclude` adds to that list:

```toml
[settings.dotfiles]
exclude = [".DS_Store", "node_modules"]
```

`exclude` is a field of the entry, so set it by editing the entry in your
config. [`mise dot exclude`](/cli/dotfiles/exclude.html) is a different
rule, for history: it adds a glob to `[history] exclude` and applies to every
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
[permissions-only](/dotfiles/lifecycle.html#permissions) entries, but not with inline `content`, whose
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
[template](/dotfiles/managed.html#source-templates)) and,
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

## Windows {#windows}

By default on Windows, symlinks work as follows (`relative` and `permissions`
are ignored, and `mise dot status` accepts either links or fallback copies):

- `symlink` creates a symbolic link for a file when Windows allows it (without
  elevation once Developer Mode is on) and falls back to copying otherwise; a
  directory link is a junction.
- `symlink-each` copies each file. Because a copy does not follow its source, a
  later source edit turns it into a regular file where a link belongs, so
  `mise dot apply` refuses to overwrite it without `--force` (keeping the old
  copy in [backups](/dotfiles/managed.html#backups)). Refresh one entry with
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

Return to [managing a file](/dotfiles/managed.html).
