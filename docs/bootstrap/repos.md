---
description: "Clone Git repositories to declared paths and keep them on a branch, tag, or commit with mise bootstrap."
socialDescription: "Clone Git repositories to declared paths with mise bootstrap."
---

# Git repositories

Declare Git checkouts in `[bootstrap.repos]`, keyed by where each one should
live. [`mise bootstrap`](/bootstrap.html) clones missing ones before it applies
[dotfiles](/dotfiles.html), so a new machine can clone your dotfiles repository
and link files from it in one run.

## Example

```toml
[bootstrap.packages]
"apt:git" = "latest"

[bootstrap.repos]
"~/src/dotfiles" = { url = "git@github.com:example/dotfiles.git", ref = "main" }
"~/src/project" = { url = "https://github.com/example/project.git" }

[dotfiles]
"~/.zshrc" = "~/src/dotfiles/zshrc"
```

```sh
mise bootstrap repos apply --dry-run
mise bootstrap
```

`mise bootstrap` installs Git, clones both repositories, and then links
`~/.zshrc` to the file in the new checkout. Git must be able to authenticate to
each `url`, for example with an SSH key for the `git@github.com:` form.

Until the repository is cloned, a dry run of the full `mise bootstrap` stops at
dotfiles whose source is inside it, so preview the repositories on their own the
first time.

To work with repositories alone, use
[`mise bootstrap repos apply`](/cli/bootstrap/repos/apply.html).

## Declare a repository

Each key is the path of the checkout, and `url` is required. A path can be
absolute, start with `~/`, or be relative. A relative path is resolved from the
project root of the config that declares it and must name a directory inside
that root: it cannot be empty or `.`, and it cannot leave the root with `..` or
an absolute segment. Relative paths therefore work only in a project config,
not in the global config `~/.config/mise/config.toml`.

A key can use a [`[vars]`](/configuration/vars.html) value, for example
<code v-pre>"{{ vars.repos_dir }}/project"</code>. Combined with a `prompt` on the var, each
machine chooses its own base directory once while the declarations stay in the
shared config:

```toml
[vars.repos_dir]
default = "~/src"
prompt = "Where should repositories be cloned?"

[bootstrap.repos]
"{{ vars.repos_dir }}/project-a" = { url = "git@github.com:example/project-a.git" }
```

Reading a var never prompts; an unanswered one uses its `default`. Run
[`mise vars prompt`](/cli/vars/prompt.html) to answer it.

The optional `ref` is a branch, a tag, or a full commit SHA. An invalid entry
is reported with a warning and skipped.

`url` and `ref` can use vars and process environment variables (`env.NAME`)
too, so one file can serve several branches. Values from a config's `[env]`
table are not available, as in checkout paths:

```toml
[vars]
branch = "main"

[bootstrap.repos]
"~/src/project" = { url = "git@github.com:example/project.git", ref = "{{ vars.branch }}" }
```

## Clone options

These optional fields shape the first clone of a missing repository. They have
no effect on an existing checkout, which keeps the shape it was cloned with.

| Field        | Effect                                                                                                                                  |
| ------------ | --------------------------------------------------------------------------------------------------------------------------------------- |
| `filter`     | Passes `--filter=<spec>`, for example `"blob:none"` for a blobless clone                                                                |
| `depth`      | Passes `--depth <n> --no-single-branch` for a shallow clone; cannot be combined with a full commit SHA or a `ref` starting with `refs/` |
| `submodules` | When `true`, passes `--recurse-submodules` (and `--also-filter-submodules` with `filter`)                                               |
| `config`     | A `key=value` string, or a list of them, each passed as `--config=<key=value>` to set Git config in the new repository                  |

```toml
[bootstrap.repos]
"~/src/large" = { url = "git@github.com:example/large.git", filter = "blob:none", depth = 1 }
"~/src/work" = { url = "git@github.com:example/work.git", config = ["user.email=me@work.example", "core.autocrlf=false"] }
```

Git applies `config` before it fetches anything, so settings such as
`remote.origin.fetch` shape the clone itself. To change the config of a
repository that already exists, run `git config` in it, or use
[`mise bootstrap repos exec`](#run-a-command-in-every-repository).

## Bare repositories {#bare}

Set `bare = true` to clone with `git clone --bare`. The path is the repository
itself, with no working tree, which suits a repository you work on through
[`git worktree`](https://git-scm.com/docs/git-worktree) checkouts.

A bare clone copies the remote's branches as its own local branches and sets no
fetch refspec, so a later `git fetch` updates no branch. To track the remote's
branches as `origin/*`, set the refspec with `config`:

```toml
[bootstrap.repos]
"~/src/project.git" = { url = "git@github.com:example/project.git", bare = true, config = "remote.origin.fetch=+refs/heads/*:refs/remotes/origin/*" }
```

A bare repository is `current` once it exists and its origin matches `url`.
`apply` only clones a missing one. `update` runs
`git fetch --prune --tags origin` in it, which updates the refs your fetch
refspecs name and leaves local branches, which worktrees may have checked out,
where they are.

A declared bare repository works when Git's
[`safe.bareRepository`](https://git-scm.com/docs/git-config#Documentation/git-config.txt-safebareRepository)
is `explicit`: mise allows it on the command line for that repository only.
Git's ownership check still applies, as for any checkout.

`bare` cannot be combined with `ref` or `submodules`, which need a working tree.
A checkout with a working tree where `bare = true` is declared, or a bare
repository where it is not, is a conflict.

## Optional repositories {#optional}

By default, a repository that Git cannot clone or update stops the run, and the
steps after it, such as [dotfiles](/dotfiles.html), do not run. Set
`optional = true` on a repository that may not be reachable yet. When Git fails
on it, mise prints a warning, leaves it as it is, and continues. The next run
tries again.

This helps on a new machine where Git can reach a private repository only after
something you do by hand, such as signing in to 1Password and turning on its SSH
agent:

```toml
[bootstrap.ssh.config."*"]
identity_agent = "1password"

[bootstrap.repos]
"~/src/dotfiles" = { url = "https://github.com/example/dotfiles.git" }
"~/src/private" = { url = "git@github.com:example/private.git", optional = true }
```

[`[bootstrap.ssh]`](/bootstrap/ssh.html) runs before repositories, so the
`IdentityAgent` line is already in `~/.ssh/config` when mise clones. Dotfiles
whose source is inside a repository that was never cloned still fail, because
the source does not exist yet.

When an update of an existing checkout fails at its checkout or pull, mise
returns the checkout to the branch and commit it was on, so dotfiles apply from
the files they used before. Files that Git ignores are not part of this: a
checkout of the new ref can replace one, and returning does not bring it back.
If mise cannot return the checkout, because returning fails or the checkout had
no commits yet, the run stops.

`optional` covers Git failures only. A checkout with local changes, or one whose
origin is a different repository, still stops the run.

A clone that fails partway, for example on a submodule or on checking out a
commit `ref`, can leave a checkout that would otherwise look current. mise marks
it as unfinished, status shows it as `differs`, and the next `apply` or `update`
finishes it: with a `ref`, it updates to `ref` as for any checkout (fetching
first), and it initializes submodules. Without a `ref`, `apply` does not fetch,
while `update` first fetches and fast-forwards as usual. The mark is cleared only
once both steps succeed. When
the clone succeeds but checking out a commit `ref` fails, the run stops even
for an optional repository, because the checkout is still on the remote's
default branch and later steps must not use it as `ref`. The same holds for a
later run that still cannot bring the unfinished clone to `ref`, for example
because it is offline: unlike other failures of an optional repository, it stops
the run instead of warning and continuing.

## Choose a ref {#choose-apply-or-update}

What `apply` and
[`mise bootstrap repos update`](/cli/bootstrap/repos/update.html) do with an
existing checkout depends on `ref`:

| Declaration  | `apply` on an existing checkout                                                    | `update`                                     |
| ------------ | ---------------------------------------------------------------------------------- | -------------------------------------------- |
| No `ref`     | Leaves it at its current commit                                                    | Fetches and fast-forwards the current branch |
| Branch `ref` | Unless it already matches origin's branch, checks out the branch and fast-forwards | Same as `apply`                              |
| Tag `ref`    | Unless it is already at the tag, fetches and checks out the tag                    | Same as `apply`                              |
| Commit `ref` | Unless it is already at the commit, fetches and checks out the commit              | Same as `apply`                              |

Both commands clone missing repositories, at `ref` when one is set. With a
branch or tag `ref`, status asks the remote for its current commit with
`git ls-remote`, so it needs network access; when the remote cannot be
reached, the repository shows as `differs`. A commit `ref` is checked locally.
`update` skips an unpinned repository whose `HEAD` is detached, with a warning.

The full `mise bootstrap` applies repositories; `mise bootstrap --update` runs
`update` for them instead.

## Protect local work

mise never overwrites local work. Before it changes any repository, apply and
update fail if a checkout has uncommitted or untracked changes, if a target is
a non-empty directory that is not a Git checkout, or if a checkout's `origin`
does not match `url`. An empty directory is treated as missing and cloned into.

Pass `--skip-dirty` to skip repositories with local changes, with a warning,
and update the rest. Conflicts still stop the run before anything changes.

### Checkouts owned by another user

mise leaves Git's [`safe.directory`](https://git-scm.com/docs/git-config#Documentation/git-config.txt-safedirectory)
check on, so a checkout that another user owns is a conflict: its
`.git/config` can name commands that Git runs, such as `core.fsmonitor`. If
you trust such a checkout, tell Git so once:

```sh
git config --global --add safe.directory /srv/app
```

When mise runs as root, a checkout path that crosses a symlink in a directory
another user can write is a conflict too, as it is for
[`[bootstrap.files]`](/bootstrap/files.html): that user could point the clone
or update at a directory of their choosing. Declare the resolved path instead.

### How origins are matched

These forms count as the same repository, with host names compared
case-insensitively:

- `git@host:owner/repo`
- `ssh://git@host/owner/repo`
- `https://host/owner/repo`

A different host, SSH alias, port, path, or SSH user is a conflict. Any other
URL must match exactly, except that a trailing `/` is ignored and, on network
URLs, so is a trailing `.git`. Exact matching applies to:

- `http://` and `git://` URLs, so an insecure transport never stands in for the
  `https://` form
- SSH URLs without a user, which Git resolves to your login name rather than
  `git`
- URLs with a query string or fragment, and `https://` URLs with a user name or
  password
- local paths and `file://` URLs

## Run a command in every repository

[`mise bootstrap repos exec`](/cli/bootstrap/repos/exec.html) runs a command
in each checkout that exists and whose origin matches, including checkouts with
local changes. It runs the command directly, without a shell, with the checkout
as the working directory, and skips missing and conflicting repositories with a
warning. It clears the variables that tie Git to one repository, such as
`GIT_DIR` and `GIT_INDEX_FILE`, so Git commands act on each repository even
when they are set, as in a Git hook:

```sh
mise bootstrap repos exec -- git status --short
mise bootstrap repos exec ~/src/project -- git log -1
mise bootstrap repos exec --continue-on-error -- git fetch
mise bootstrap repos exec --dry-run -- git pull
```

Paths before `--` limit the command to those checkouts. By default it stops at
the first failure; with `--continue-on-error`, it visits every checkout and
reports all failures at the end. With `--dry-run`, it prints the command for
each checkout without running it.

## How configs combine

Entries merge by expanded path across the
[config hierarchy](/configuration.html#configuration-hierarchy), so
`"~/src/project"` and `"/home/you/src/project"` are the same entry. A more
local config replaces the whole entry for that path.

To leave an inherited repository alone instead of replacing it, set
[`skip = true`](/bootstrap.html#skip).

## Leave out global repositories {#no-global}

A command run in a project also takes the repositories that your global config
declares. Pass `--no-global` to `apply`, `update`, `status` or `exec` to leave
out those from global and system configs, for example in a task that everyone
working on the project runs:

```toml
[bootstrap.repos]
"repos/app" = { url = "https://github.com/example/app.git" }

[tasks.update-repos]
run = "mise bootstrap repos update --no-global --yes"
```

A path that both your global config and the project declare is kept, with the
project's settings. Passing `update` or `exec` a path that only global or system
config declares is an error.

## Remove a repository

mise never deletes a checkout. Deleting a declaration only stops mise from
managing it, and
[`mise bootstrap unapply`](/bootstrap/modules.html#remove-a-module-s-resources)
reports how many repository entries a module declares but leaves the checkouts
for you to delete. Delete the directory yourself when you no longer need it.

## Preview and apply

Check each repository with
[`mise bootstrap repos status`](/cli/bootstrap/repos/status.html), and preview
the Git commands before you apply them:

```sh
mise bootstrap repos status                  # state of each repository
mise bootstrap repos status --json           # the same, as JSON
mise bootstrap repos status --missing        # exit 1 if any repository is not current
mise bootstrap repos apply --dry-run         # print the Git commands
mise bootstrap repos apply                   # clone or move checkouts to their ref
mise bootstrap repos apply --yes             # apply without prompting
mise bootstrap repos apply --skip-dirty      # skip checkouts with local changes
mise bootstrap repos update                  # also fast-forward unpinned checkouts
mise bootstrap repos update ~/src/project    # update one configured path
mise bootstrap repos update --skip-dirty     # skip checkouts with local changes
mise bootstrap repos update --no-global      # only the project's repositories
```

`update` takes the same `--dry-run` and `--yes` flags. Paths passed to it must
match a configured path, as written or expanded.

| State      | Meaning                                                                |
| ---------- | ---------------------------------------------------------------------- |
| `current`  | The checkout exists, its origin matches, and it is at `ref`            |
| `missing`  | The path does not exist or is an empty directory                       |
| `differs`  | The checkout is clean but not at `ref`                                 |
| `dirty`    | The checkout has uncommitted or untracked changes                      |
| `conflict` | The path is not a directory, not a Git checkout, or has another origin |

## Reference

| Key          | Values                                                                           | Default                         |
| ------------ | -------------------------------------------------------------------------------- | ------------------------------- |
| `url`        | Repository URL or path                                                           | Required                        |
| `ref`        | Branch, tag, or full commit SHA                                                  | None; the checkout is not moved |
| `filter`     | Partial clone filter, such as `"blob:none"`; see [Clone options](#clone-options) | None                            |
| `depth`      | Number of commits for a shallow clone, at least `1`                              | None; full history              |
| `submodules` | `true` clones submodules too                                                     | `false`                         |
| `bare`       | `true` makes a bare clone; see [Bare repositories](#bare)                        | `false`                         |
| `config`     | `key=value` Git config for the first clone, or a list of them                    | None                            |
| `optional`   | `true` warns instead of stopping when Git fails; see [Optional](#optional)       | `false`                         |

## See also

- [Bootstrap](/bootstrap.html#how-it-runs) for where repositories fall in the
  run order, before dotfiles.
- [Dotfiles](/dotfiles.html) for linking files from a cloned repository.
- [Bootstrap from a repository](/bootstrap/from-repository.html) to start a
  machine from a configuration repository.
