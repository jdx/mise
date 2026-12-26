---
description: "Rehearse sharing a dotfile between two temporary home directories, keep a local edit during a conflict and inspect the resulting Git history."
---

# Keep an edit on a second machine

Try a conflict before connecting your real machines. This exercise uses
two empty home directories and a local Git repository. You'll see what
travels between machines and which command writes the file.

## Choose the repository layout

| What you're sharing                                                             | Where it lives on the next machine                                        |
| ------------------------------------------------------------------------------- | ------------------------------------------------------------------------- |
| [Global mise config](/bootstrap/from-repository.html#global-mise-configuration) | A Git checkout at `~/.config/mise`                                        |
| [Managed files](/dotfiles/managed.html)                                         | A source such as `~/.dotfiles/.inputrc` and a target such as `~/.inputrc` |
| [Tracked history](/bootstrap/from-repository.html#shared-dotfile-history)       | A local history store and the live files in their original locations      |

This exercise uses tracked history. Only a sample file called `.demo-theme`
is shared. For real files, [review the entire history before connecting](/dotfiles/sync.html#before-you-connect).

## Make two temporary homes

Use Bash on Linux or macOS with Git and mise on PATH. Run the following
blocks in the same shell. The helper gives each machine its own `HOME`.
It points mise at an empty system config directory and stops project
config discovery at `$lab`. The repository stays on this computer.

```bash
lab=$(mktemp -d) &&
  lab=$(cd "$lab" && pwd -P) &&
  mkdir "$lab/laptop" "$lab/desktop" "$lab/system" &&
  git init --bare -b main "$lab/setup.git"

demo_home() (
  cd "$lab/$1" || exit 1
  shift
  env -i HOME="$PWD" PATH="$PATH" MISE_YES=1 \
    MISE_SYSTEM_CONFIG_DIR="$lab/system" MISE_CEILING_PATHS="$lab" \
    GIT_AUTHOR_NAME=Demo GIT_AUTHOR_EMAIL=demo@example.org \
    GIT_COMMITTER_NAME=Demo GIT_COMMITTER_EMAIL=demo@example.org "$@"
)
```

Stop if any setup command fails. `MISE_YES=1` is for this disposable example with a known local repository.
On a real machine, read the preview before approving a connection.

## Share the laptop's copy

Create both files. The laptop prefers a light theme and the desktop already
has a dark one. Track just the laptop file and connect the empty origin.

```bash
echo theme=light > "$lab/laptop/.demo-theme"
echo theme=dark > "$lab/desktop/.demo-theme"
demo_home laptop mise dot track "$lab/laptop/.demo-theme"
demo_home laptop mise dot origin set "$lab/setup.git" --sync manual
```

Tracking saves the first checkpoint. Connecting publishes it even in
manual mode. Later edits need a save and a sync.

## Keep the desktop's copy

```bash
demo_home desktop mise bootstrap --adopt "$lab/setup.git"
```

Expect adoption to stop at a conflict. Check the incoming change and the
actual file before choosing a side. The desktop has no earlier checkpoint,
so the conflict diff alone may show only the incoming contents.

```bash
demo_home desktop mise dot status
demo_home desktop mise dot conflicts "$lab/desktop/.demo-theme"
cat "$lab/desktop/.demo-theme"
```

Keep `theme=dark`. On this new machine with no checkpoints, `--keep-local`
records the live copy. On an established machine, [save the edit first](/dotfiles/sync.html#resolve-a-conflict).

```bash
demo_home desktop mise dot pull --keep-local "$lab/desktop/.demo-theme"
demo_home desktop mise dot sync
git --git-dir="$lab/setup.git" log -2 --oneline
```

Look for the original tracking commit and a newer checkpoint. The desktop
kept its version and published it. The laptop still has `theme=light`.

## Bring the change back

```bash
demo_home laptop mise dot sync --fetch-only
demo_home laptop mise dot pull --dry-run
cat "$lab/laptop/.demo-theme"
demo_home laptop mise dot pull
cat "$lab/laptop/.demo-theme"
```

The first `cat` shows `theme=light`. After the pull it shows `theme=dark`.
There is no separate apply step for a tracked file. A
[copy or template](/dotfiles/sync.html#pull-and-apply) also needs deployment.

## Stop tracking the desktop copy

```bash
demo_home desktop mise dot untrack "$lab/desktop/.demo-theme"
cat "$lab/desktop/.demo-theme"
demo_home desktop mise dot status
```

The file still contains `theme=dark`. Earlier versions remain in Git.
The laptop has its own tracking entry. To keep saving versions on a
machine without sharing them, use [local-only history](/dotfiles/history.html#local-only).
The two temporary homes and the repository are all under `$lab`. You can
discard that directory when you're done.
