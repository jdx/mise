---
description: "Share the history of your tracked dotfiles between machines through a private Git repository, and resolve sync conflicts."
socialDescription: "Share tracked dotfiles between machines through a private Git repository."
---

# Sync across machines

Connect a private Git repository, called the origin, and mise shares the
history of your tracked files with every machine that uses it. An edit saved
on your laptop reaches your desktop, and edits on the desktop come back.

Your files stay where they are on each machine. Saved checkpoints travel
through the origin, and mise applies incoming changes to the tracked files on
the other machine. `mise dot status` and `mise dot origin` call the origin the
setup repository.

```mermaid
---
config:
  htmlLabels: false
---
flowchart TB
    accTitle: Tracked dotfiles across two machines
    accDescr: Each machine saves and restores a live regular file through local Git history. Saved history is pushed and fetched through a private Git remote.
    subgraph laptop["Laptop"]
        direction TB
        laptopFile["~/.zshrc<br/>Live regular file"]
        laptopHistory["Local Git history<br/>Saved checkpoints"]
        laptopFile -->|Save| laptopHistory
        laptopHistory -->|Apply / restore| laptopFile
    end
    remote["Private Git remote"]
    subgraph desktop["Desktop"]
        direction TB
        desktopHistory["Local Git history<br/>Saved checkpoints"]
        desktopFile["~/.zshrc<br/>Live regular file"]
        desktopHistory -->|Apply / restore| desktopFile
        desktopFile -->|Save| desktopHistory
    end
    laptop <-->|Push / fetch| remote
    remote <-->|Push / fetch| desktop
```

[Rehearse a conflict between two temporary homes](/dotfiles/second-machine.html)
before connecting your own repository.

## Before you connect {#before-you-connect}

Automatic sync needs the [watcher](/dotfiles/history.html#automatic-saves) on
each machine, and Git credentials that the watcher can use; see
[repository authentication](#repository-authentication).

Review your tracked files and their earlier checkpoints first. Connecting
shares the whole history, including intermediate saves made before you
connected, and a secret you delete from the current file stays in older
commits. Use a private repository, and set up
[encryption](/dotfiles/encryption.html) before you first save a file that
needs it. To keep a file out of the shared history, do not track it;
untracking or excluding a file later keeps its earlier versions in history.

## Connect an origin {#sharing-across-machines}

Create an empty private repository, replace `you/setup` with its name, and
connect it with [`mise dot origin set`](/cli/dotfiles/origin/set.html):

```sh
mise dot origin set https://github.com/you/setup.git --sync sync
mise dot status
```

For a GitHub repository, `OWNER/REPO` is short for
`https://github.com/OWNER/REPO.git`, as in
[`mise bootstrap --adopt`](/bootstrap/from-repository.html):

```sh
mise dot origin set you/setup --sync sync
```

If `you/setup` also exists as a path where you run the command, mise refuses it
rather than guess. Write `./you/setup` for the local repository, or the full URL
for GitHub. mise saves a relative local path as an absolute one, so later syncs
find the repository from any directory.

Any Git URL works, including a self-hosted server:

```sh
mise dot origin set git@gitea.example.com:you/setup.git --sync sync
```

The URL must not contain credentials, a query string, or a fragment.
Authenticate with an SSH agent, or with a Git credential helper for HTTPS.

Files that describe one machine, such as a monitor layout, should not be
applied on the others. Track them with a
[`machine` variant](/dotfiles/history.html#machine-variants) so each machine
keeps its own version.

mise prints a preview of the connection, connects, and runs a first sync. That
sync fetches in every mode and pushes your saved checkpoints unless the mode is
`fetch-only`, so `manual` also shares what you have saved when you connect.
After that, with `--sync sync`, the watcher pushes saved changes and
periodically fetches and applies changes from other machines;
[Choose a sync mode](#choose-a-sync-mode) covers the other modes. mise uses the repository's default branch unless you pass
`--branch`; a repository with no branches gets `main`, which the first push
creates.

mise writes the connection to `[history.origin]` in your
`~/.config/mise/config.local.toml`, so it stays on this machine, and the mode
to the [`history.sync`](/configuration/settings.html#history.sync) setting in
the same file. A mode you choose with `--sync` or at the prompt is written
there even when another config file already sets it, so removing that file
later does not change how this connection syncs.
`mise dot origin` shows what is connected, and `mise dot origin --remove`
disconnects; local checkpoints and fetched history stay.

To bring another machine into the same setup, follow
[Set up a machine](/bootstrap/setup.html#set-up-another-machine), which adopts
the repository with
[`mise bootstrap --adopt`](/bootstrap/from-repository.html#shared-dotfile-history).

### The origin and your global config {#origin-and-global-config}

The origin holds mise's history of your tracked files. `origin set` never pulls
or pushes a Git checkout on this machine, such as a `~/.config/mise` that you
adopted with
[`mise bootstrap --adopt`](/bootstrap/from-repository.html#global-mise-configuration);
keep that checkout in sync with Git yourself.

Give the origin a repository of its own. Connecting your global config
repository can put mise's history on its default branch, and from then on
`mise bootstrap --adopt` restores it as a setup repository instead of cloning
it into `~/.config/mise`. To keep the history in that repository anyway, put it
on a branch of its own as in [Keep your local checkpoints](#keep-local-checkpoints),
and adopt it on other machines with `mise bootstrap --adopt '<url>?ref=<branch>'`.
To share your global config through the origin instead, track its directory:
`mise dot track ~/.config/mise`. Files ending in `.local.toml` stay on each
machine.

### Repository authentication {#repository-authentication}

Network commands use your Git configuration, including credential helpers,
SSH, and URL rewrites. For a private GitHub repository, install the GitHub CLI
globally through mise and configure its credential helper:

```sh
mise use -g gh
mise exec gh -- gh auth login --hostname github.com --git-protocol https --web
mise exec gh -- gh auth setup-git --hostname github.com
```

The helper is written to `~/.gitconfig`. Keeping `gh` installed globally keeps
it available to the background watcher. If Git authentication already works in
the service's environment, you can use it as it is.

For SSH remotes, prefer a passphrase-protected key loaded into an SSH agent
that the service can reach. If unattended syncing needs a key without a
passphrase, use a deploy key scoped to this repository, grant write access
only when the machine needs to push, and restrict the private key file to your
user (for example, mode `0600` on Unix or an equivalent Windows ACL). Do not
reuse an unrestricted personal key.

## Choose a sync mode {#choose-a-sync-mode}

The [`history.sync`](/configuration/settings.html#history.sync) setting
controls what the watcher does on its own:

| Mode         | Behavior                                                                                                                                                                                                                         |
| ------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `sync`       | Push saved changes within [`history.sync_interval`](/configuration/settings.html#history.sync_interval). Fetch and apply incoming changes every [`history.fetch_interval`](/configuration/settings.html#history.fetch_interval). |
| `manual`     | Keep saving locally. Exchange and apply changes only when you run `mise dot sync` and `mise dot pull`.                                                                                                                           |
| `fetch-only` | Fetch remote changes. Never publish; apply incoming changes only when you run `mise dot pull`.                                                                                                                                   |

Choose a mode with `--sync manual`, `--sync sync`, or `--sync fetch-only` when
you connect, or change it later with `mise settings history.sync=manual`.
Without `--sync`, `origin set` asks whether to turn on automatic sharing,
because `sync` lets the origin write your live files, and declining selects
`manual`. With `--yes`, it uses the configured mode, which is
`sync` unless you changed it, so pass `--sync` in scripts.

## Sync now {#sync-immediately}

These commands run in every mode; in `fetch-only` mode, `sync` only fetches:

```sh
mise dot sync
mise dot pull
```

[`mise dot sync`](/cli/dotfiles/sync.html) fetches remote changes and, except
in `fetch-only` mode, pushes saved commits. It never changes your files.
[`mise dot pull`](/cli/dotfiles/pull.html) writes the fetched changes to your
tracked files. In `sync` mode, use them when you do not want to wait for the
next scheduled run. See [Pull and apply](#pull-and-apply) for when you also need
`mise dot apply`.

`mise dot sync --fetch-only` fetches without pushing in any mode, and
`mise dot pull --dry-run` shows what a pull would write without changing
anything. In a script that should continue when the origin is unreachable,
`mise dot sync --best-effort` warns instead of failing.

Each push includes all accumulated commits, including intermediate saves made
in manual mode. Files waiting for a manual save or a delayed watcher save
contribute their last saved contents.

`pull` applies the complete incoming file set, including configuration and the
sources it uses, together; you cannot pull part of it. It does not install
tools or services or render templates. When those declarations or their
sources change, run `mise bootstrap` to deploy them, or `mise dot apply` if only
`[dotfiles]` changed. You do not need a separate `apply` to restore the
contents of shared tracked files.

Pull saves a checkpoint first, records each file it writes, and runs the
matching [reload commands](/dotfiles/history.html#reload-an-application-after-restoring-files)
afterwards, as `rollback`, `undo`, and `mise dot apply` do. `mise dot undo`
reverses it. Files are written one at a time; an interrupted pull continues
with [`mise dot recover`](/dotfiles/reference.html#recovery-details).

A conflict or an unsaved edit pauses pushing and applying incoming changes for
all tracked files, while local saves and fetching continue. When a network or
authentication attempt fails, automatic sync retries with delays that grow
from one minute to one hour. `mise dot status` and `mise doctor` show the last
error.

## Pull and apply {#pull-and-apply}

`sync`, `pull`, and `apply` each do one job, on different files:

| Command          | Reads                              | Writes                                                                   |
| ---------------- | ---------------------------------- | ------------------------------------------------------------------------ |
| `mise dot sync`  | The remote and your saved history  | Only saved history, never your files.                                    |
| `mise dot pull`  | The history that `sync` fetched    | Tracked files, including the source of a `copy` or `template`.           |
| `mise dot apply` | `[dotfiles]` and the files on disk | `[dotfiles]` targets, including edits, permission changes, and removals. |

How each entry mode behaves:

| Entry mode         | `mise dot pull`                                 | `mise dot apply`                            |
| ------------------ | ----------------------------------------------- | ------------------------------------------- |
| `track`            | Writes the fetched version to the tracked path. | Does nothing for the file's contents.       |
| `copy`, `template` | Does not copy or render.                        | Copies or renders the source to the target. |

A tracked path is the file an application reads when it is tracked in place,
such as `~/.bashrc`. A template or copy source is a different path from the
file the application reads, even when it also lives under `~/`. Track the
source to share it between machines, and `apply` turns it into the target:

```toml
[dotfiles]
"~/.bashrc" = { mode = "track" }
"~/.dotfiles" = { mode = "track" }
"~/.gitconfig" = { mode = "template", source = "~/.dotfiles/gitconfig.tera" }
```

After a change to `~/.dotfiles/gitconfig.tera` is saved on another machine:

```sh
mise dot sync    # fetch the change
mise dot pull    # update ~/.bashrc and ~/.dotfiles/gitconfig.tera
mise dot apply   # render the template into ~/.gitconfig
```

`~/.gitconfig` is not tracked here, so its own history is a separate choice;
see [what history saves](/dotfiles/history.html#explicit-tracking-and-exclusions).
If you only edit a template on this machine, `mise dot apply` alone is enough.
In `sync` mode the watcher fetches and pulls on its own, but it does not
copy or render, so run `mise dot apply` after incoming sources change.

## Resolve a conflict {#resolve-a-conflict}

Compare the version saved on this machine with the fetched repository
version:

```sh
mise dot status
mise dot conflicts ~/.zshrc
```

[`mise dot conflicts`](/cli/dotfiles/conflicts.html) prints a unified diff
without changing either side. Pass `--difftool` to open the comparison in
Git's configured diff tool, or its merge tool when no diff tool is set, and
`--difftool --tool <name>` to choose a tool.

Take the remote version of a file, or keep the local one:

```sh
mise dot pull --take-remote ~/.zshrc
mise dot pull --keep-local ~/.zshrc
```

`--keep-local` publishes this machine's saved version, so save the file
first if it has never been recorded here. While sharing is paused, that
includes a file the incoming setup already tracks and this machine has
not applied yet: `mise dot save` records the live copy even though the
declaration is not in the local config until the pull finishes. That save
keeps this machine's current tracking changes and does not apply the
incoming enrollment. A machine that has no checkpoints yet keeps the live
file with `--keep-local` itself; saving first would start a separate
history.

To decide every conflict the same way in one command, use the blanket form.
`--keep-local` and `--take-remote` then name the exceptions:

```sh
mise dot pull --take-remote-all
mise dot pull --take-remote-all --keep-local ~/.zshrc
mise dot pull --keep-local-all
```

`--keep-local-all` requires every file it keeps to be saved already, so run
`mise dot save` first if you have unsaved edits.

To list the conflicts from a script, print the plan as JSON. Each path held for
a conflict has a `conflict` kind, such as `same-hunk`:

```sh
mise dot pull --dry-run --json | jq -r '.paths[] | select(.conflict) | .path'
```

To combine both sides, edit the live file using the conflict diff, save the
merged file explicitly (which also covers files tracked with `--no-autosave`),
and then keep the saved local version:

```sh
mise dot conflicts --difftool ~/.zshrc
mise dot save ~/.zshrc
mise dot pull --keep-local ~/.zshrc
```

The path given to `--take-remote` or `--keep-local` says which conflict to
decide, not which files to write. While another conflict is undecided, mise only
records the decision. The command that decides the last one applies every
incoming change, including other conflicts you decided earlier and files that
never conflicted. To see what it would write without recording anything, add
`--dry-run`:

```sh
mise dot pull --dry-run --take-remote ~/.zshrc
```

mise checks the plan again before it continues, and a
newer local or remote edit can cancel a decision, in which case you choose
again.

Invalid incoming configuration, an unsafe local path, or staged Git changes in
your own checkout of a tracked path also block the whole batch (commit or
unstage them first); `mise dot status` and `mise doctor` name the paths and
the last successful application. A few conflicts cannot be resolved with
`pull`, such as changes to tracking or encryption settings, inactive platform
variants, or histories with several Git merge bases. For those, `status`
prints Git commands to run in a separate clone.

### Keep both sides of append-only files {#union-merge}

Sync already merges changes to different lines of a file. Two machines that
each add a line at the end of the same file changed the same place, so that is a
conflict. For files where the right answer is always to keep both lines, such as
an index, a list, or a log, set `merge = "union"` on the tracked entry:

```toml
[dotfiles]
"~/.config/app/notes" = { mode = "track", merge = "union" }
```

When both sides changed the same lines, sync keeps this side's lines followed by
the other's and does not pause. On a directory, it applies to every file in it.

Use it only where that result is valid. An edited line comes out as both
versions, and a line one side edited while the other removed it stays. In
structured files such as JSON or TOML, the result can be invalid or repeat a
key.

These still pause sync: binary files, symlinks, a file deleted on one side and
changed on the other, and a file both machines created independently, which has
no common version to merge from. `merge = "union"` cannot be combined with
`encrypt`.

The setting travels with the entry to your other machines. Upgrade mise on all of
them before you set it: an older mise cannot read the shared entry.

### Conflict notifications {#conflict-notifications}

mise shows a desktop notification when a sync conflict pauses sharing, and
points you to `mise dot status`. One pause produces one notification; retries
during the same pause stay quiet, and a new pause after recovery can notify
again. Notifications cover sync conflicts only. Other problems, such as a
watcher that cannot save, appear only in `mise doctor` and `mise dot status`.

| Platform                             | Requirement                                                                                                               |
| ------------------------------------ | ------------------------------------------------------------------------------------------------------------------------- |
| Linux                                | `notify-send` installed                                                                                                   |
| macOS, official release builds       | Allow notifications when first asked. mise appears in System Settings > Notifications only after that first notification. |
| macOS, other builds such as Homebrew | Not supported; mise warns when you connect an origin                                                                      |
| Windows, headless systems            | Not supported; use `mise dot status` or `mise doctor`                                                                     |

Run [`mise dot notify`](/cli/dotfiles/notify.html) to send a test notification
and answer the macOS prompt now; it also reports why a notification cannot be
shown. `mise doctor` reports whether notifications can be delivered. A missing
or failing notifier never stops history or sync. To turn notifications off:

```sh
mise settings history.notify=false
```

## Identify commits by machine {#identify-commits-by-machine}

History commits use `mise <mise@localhost>` as author and committer by
default. To see which machine made each new commit in a shared history, add
this to your system or global config:

```toml
[history]
git_name = "{hostname}"
git_email = "mise@{hostname}"
```

mise replaces `{hostname}` with the machine's hostname when it creates a
commit, so a save on `work-mbp.local` uses
`work-mbp.local <mise@work-mbp.local>`. Commit lists such as GitHub's show the
name, so `git_name` is what makes the machine visible there. This also applies
to the watcher's commits and to merge commits that mise makes. Either value can
also be fixed text, such as your own name and email. It affects new commits
only; existing commits keep their identity.

## Move from a symlinked dotfiles repository {#move-from-a-symlinked-repository}

A Git repository of dotfiles that `mise` links into place (`mode = "symlink"`)
and the history `mise dot track` keeps are two separate Git repositories. Your
checkout, such as `~/dev/dotfiles`, holds the files themselves. The history is a
bare repository mise owns, which `mise dot status` lists as Local history under
Repository. Pointing `mise dot origin set` at the checkout's remote therefore
connects two unrelated histories, which mise refuses to combine.

To switch a file from a link to tracking:

1. Replace the symlink with a regular copy of the file it points to. Tracking a
   symlink saves the link, not the file's contents.
2. Replace the entry that declares it with a tracking entry. A tracking entry
   takes no `source`, `content`, or `manifest`, so drop those too:

   ```toml
   [dotfiles]
   "~/.bashrc" = { mode = "track" }
   ```

   Running `mise dot track ~/.bashrc` instead leaves the existing entry alone
   and adds a tracking entry to `~/.config/mise/conf.d/dotfiles-tracking.toml`.
   If you do that, remove the duplicate from the file you edit by hand.

3. Run `mise dot paths` to check which config file each entry comes from, then
   `mise dot save`.

To keep using the same remote instead of a separate empty private repository,
publish your local history to its own branch so the default branch stays
untouched; see [Keep your local checkpoints](#keep-local-checkpoints). See
[resolve unrelated histories](#resolve-unrelated-histories) for the other ways
to connect an origin that already has commits.

## Resolve unrelated histories {#resolve-unrelated-histories}

If your local checkpoints and the origin branch share no Git ancestry,
`mise dot origin set` and `mise dot sync` refuse to combine them. Neither
history is replaced, even if the files have identical contents. Choose which
history to keep before you try again.

A local history that has never held a tracked file is the exception: it has
nothing to keep, so `origin set` drops it and adopts the origin's history.

### Keep your local checkpoints {#keep-local-checkpoints}

Connect an empty repository:

```sh
mise dot origin set <empty-repository-url>
```

To use an existing repository instead, find your local history path under
Repository (`Local history`) in `mise dot status`, push it to a new branch
there, and connect that branch:

```sh
git --git-dir <local-history> push <url> refs/heads/main:refs/heads/mise-history
mise dot origin set <url> --branch mise-history
```

The branch must already exist; `origin set` creates a branch only when the
repository has none.

### Adopt the origin's history {#adopt-the-origins-history}

If the origin holds mise history (a setup repository, such as one that
`mise dot origin set` has published to), you can discard your local
checkpoints and replace them with its history:

```sh
mise bootstrap --adopt <url> --replace-history --yes
```

Back up any local history you want to keep first. The command takes the
history and sync locks, so a running watcher cannot save a checkpoint during
the replacement. Existing files that differ from the incoming setup still
wait for your decision before setup can finish; add `--take-remote-all` to take
the repository's version of each. The replaced versions are saved first, so
`mise dot undo` restores them. A failure restores the previous local branch and
sync state. `--replace-history` applies only to
this adoption; no setting lets the watcher discard divergent history. It
does not work with an ordinary Git repository that holds no mise history. To
replace history in order to remove a secret, see
[remove plaintext from history](/dotfiles/encryption.html#remove-plaintext-from-history).

## How shared history is stored {#how-shared-history-is-stored}

Git stores tracked paths relative to `home/` or `config/`, so each machine
restores them beneath its own home directory or mise config directory. A
[variant](/dotfiles/history.html#variants) gets a suffix, such as
`home@macos/`. The same mapping applies to tracked template sources and
managed files. Other files in the repository, such as a README, stay in Git
and are never restored as live configuration.

Sync uses Git ancestry, fast-forwards, and merge commits. A push keeps the
saved commits and their Git author identities. A rejected push triggers
another fetch and reconciliation. mise never force-pushes, and leaves
divergent or unrelated histories for you to resolve. Before it writes incoming
changes, it checks the complete batch, including configuration, required
sources, committed files, and unsaved local edits.

When you adopt the repository on a new machine, mise restores the shared
configuration and tracked files and then runs bootstrap; later pulls restore
files without running setup. See
[Bootstrap from a repository](/bootstrap/from-repository.html#shared-dotfile-history).

### Git object format (SHA-1 and SHA-256) {#git-object-format}

Git cannot synchronize repositories with different
[object formats](https://git-scm.com/docs/hash-function-transition) (SHA-1 and
SHA-256). A new local history uses the format Git gives any new repository (as
configured by `init.defaultObjectFormat`). When you connect an origin of the
other format:

- mise converts the local history to match, keeping every checkpoint and its
  number, and leaves a backup in `$MISE_STATE_DIR/history/` as
  `repo-<format>-<time>.git` (which you may delete). A conversion waits for any
  running history operation, such as `mise dot capture`, to finish.
- Unapplied conflict decisions are asked again after a conversion, and return
  if the history switches back to their original format (for example, when a
  new origin is refused).
- Detecting the format of an empty origin requires Git 2.41 or later. With
  older Git, publishing to an empty origin of the other format fails and the
  watcher stops synchronizing until you connect another origin or restart it.

### Mixed mise versions {#mixed-mise-versions}

Run the same mise release on every machine that shares a history, and upgrade
them together. A machine whose mise does not recognize something in the shared
setup, such as a tracking key added in a later release, refuses the incoming
setup instead of applying part of it.
