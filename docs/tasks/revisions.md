---
description: "Run a task against a different commit and compare the result with your current checkout."
---

# Test another Git revision

Run a task against a different commit and compare the result with your current checkout.

## Run tasks at another revision

`--at REV` runs tasks as they are at another git commit, without touching your
checkout. It answers questions like "does this test fail on `main` too?":

```sh
mise run --at main test
mise run --at HEAD~1 bench > before.txt
```

mise checks REV out into a detached
[`git worktree`](https://git-scm.com/docs/git-worktree) under its state
directory, runs the tasks there with that revision's own config, tasks and
tools, and removes the worktree afterwards, also when a task fails, the tasks
time out (`--timeout`) or you press Ctrl-C. The run exits with the tasks'
status. Uncommitted changes in your checkout play no part: REV is a commit.

- The tasks run in the same directory, relative to the repository root, as
  the one you ran mise from. The worktree directory has your checkout's name.
- Submodules are initialized at REV, using your clones of them as a reference,
  so only objects they lack are fetched. They are initialized only when the
  directory you run from, or one above it in the repository, is trusted in
  your checkout, or a config REV has there is, such as a `conf.d` folder,
  since their URLs are REV's to choose. In paranoid mode they are not
  initialized, not even for config trusted by `trusted_config_paths`. Git hooks do not run, neither your checkout's nor any
  that REV keeps in the repository.
- Ignored files are not there: a fresh worktree has no `target/`,
  `node_modules/` or `.env`. Pass `--at-setup CMD` to prepare them. It runs in
  the worktree's copy of the directory you ran mise from (not a task's `dir`)
  before the tasks start, as a plain shell command outside
  mise's environment, with `MISE_RUN_AT_SOURCE` set to your checkout and
  `MISE_RUN_AT_REV` to the commit. The tasks get both variables too:

  ```sh
  mise run --at main --at-setup 'cp -R "$MISE_RUN_AT_SOURCE/node_modules" .' test
  ```

  With `--dry-run`, mise prints the setup command instead of running it.
  `--timeout` limits only the tasks, not the setup command.

- A `mise run --at` inside a `--at` run (where `MISE_RUN_AT_REV` is set) is
  refused.

- Config is looked up from the worktree and no further up, so a `mise.toml` in
  a directory above your checkout or above the worktree (other than the global
  config) does not apply. The worktree's directory can be read only by you.

- [Daemons](/daemons.html) that the tasks require keep running after the run,
  as they do after any `mise run`, but their project is gone with the worktree.
  `mise daemons prune` stops them and removes their state.

The config at REV is the config of the same project, at another commit, so it
shares the [trust](/cli/trust.html) of the repository's main checkout, as any
linked worktree does. If the main checkout is not trusted, `--at` refuses to
run before anything starts. It never trusts the config at REV on its own: not
by a prompt, not with `--yes`, and not the way `mise run` trusts the config of
the directory you run it in. In [paranoid mode](/paranoid.html), which ties
trust to a file's path and contents, a config at REV is never trusted, because
the worktree is a new path on every run.

Return to [running tasks](/tasks/running-tasks.html).
