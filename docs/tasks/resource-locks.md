---
description: "Give tasks that share a database, port or other resource a common lock to limit how many run at once."
---

# Limit concurrent tasks

Give tasks that share a database, port or other resource a common lock to limit how many run at once.

## `lock`

Type: `bool | string | { name, count?, if_pool? } | (string | { name, count?, if_pool? })[]`.
Default: unset.

Resources the task holds while its commands run. A run that needs a lock
another run holds waits until it is free, so tasks that share something take
turns instead of colliding. This matters most when several agents or terminals
run the same tasks at once in separate worktrees.

```mise-toml
[tasks.test]
run = "pytest"
lock = "test-db"

[tasks."e2e:ios"]
run = "./scripts/e2e-ios.sh"
lock = ["ios-simulator", "test-db"]

[tasks.migrate]
run = "./scripts/migrate.sh"
lock = true
```

- A name is shared by every task on this machine that names it, in any project.
  Pick a specific name, such as `shop-test-db` rather than `db`.
- A name can use [templates](/templates.html), so <code v-pre>lock = "{{config_root}}/package-lock.json"</code>
  is shared only by tasks of that project, not by every project on the machine.
- `true` lets one run of the task at a time across every worktree of its
  repository. Another repository with a task of the same name is not affected.
- `{ name = "...", count = N }` takes N slots of a lock that has several, for a
  resource that is limited rather than unique, such as the cores or memory of a
  machine. See [Locks with several slots](/tasks/resource-locks.html#locks-with-several-slots).
- `{ name = "...", if_pool = true }` takes the lock only on a machine whose
  [`task.lock_pools`](/configuration/settings.html#task.lock_pools) declares that
  name, and runs without it elsewhere. Use it to join a pool such as
  `xcode = "2"` where a machine has one, without making every other machine
  take turns on a single exclusive lock. It combines with `count`.
- `false` or an empty list takes no lock, for example to turn off a lock a
  template sets.

A lock name cannot contain a comma or end in `:` and a number, because
`MISE_TASK_LOCKS` joins names with commas and numbers a lock's slots that way.

A task takes its locks after its dependencies finish and once mise has decided
it must run: a task skipped by `skip_if` or fresh `sources`, or restored from
the [cache](/tasks/incremental-builds.html#cache), never waits. It holds them
until its last command ends, including tasks its `run` entries start, and
releases them however it ends. Several names are taken in sorted order. Two
tasks in the same `mise run` that name the same lock also run one after the
other.

Locks are files under `$MISE_STATE_DIR/task-locks` held with an operating-system
file lock, so a lock is released as soon as the mise process holding it exits,
even if it is killed. A command the task left running in the background does
not keep the lock.

If each worktree can have its own copy of a resource, prefer that to a lock:
[daemons](/daemons/worktrees.html) give each worktree its own ports and data.

### Waiting for a lock

While a task waits, it gives up its `--jobs` slot so other tasks in the run keep
going, and mise says who holds the lock:

```text
[test] waiting for lock test-db, held by test in ~/src/shop-pr-42 (pid 4121, for 2m10s)
[test] got lock test-db after 3m02s
```

A task's [`timeout`](/tasks/task-configuration.html#timeout) starts once it holds its locks. To limit the
wait, set [`task.lock_timeout`](/configuration/settings.html#task.lock_timeout)
or pass `mise run --lock-timeout 5m`; the task then fails and names the holder.

A task holds its locks, its `--jobs` slot and its share of the terminal
together, taking all of them or none, and keeps them until it ends. Tasks that
its `{ task = ... }` and `{ tasks = [...] }` entries start run under that slot
and do not take one of their own. This way a run that holds a lock never waits
for something another task in the same run is holding while it waits for that
lock. A locked task that is not [`interactive`](/tasks/task-configuration.html#interactive) shares the
terminal with other tasks, so the tasks it starts cannot prompt for
[secrets](/tasks/task-configuration.html#secrets), and an interactive task
started from it fails; set `interactive = true` on the locked task instead.

### Locks in nested tasks

The task's commands see the locks it holds in `MISE_TASK_LOCKS`. A task started
under it, through a nested `mise run` or a `{ task = ... }` entry, already holds
those locks and does not wait on its parent. It can add locks of its own only if
they sort after the ones it inherits; otherwise it fails and asks you to add the
lock to the parent, so two runs can never each hold a lock the other waits for.

### Locks with several slots

A lock is a pool of slots. By default a name has one, so one run holds it at a
time. Set [`task.lock_pools`](/configuration/settings.html#task.lock_pools) once
per machine to give a name more, and let each task take the share it needs:

```toml
# ~/.config/mise/config.toml
[settings.task.lock_pools]
cpu = "8"
```

```toml
[tasks.lint]
run = "..."
lock = "cpu" # one slot

[tasks.test]
run = "..."
lock = [{ name = "cpu", count = 4 }, "test-db"]
```

Here `lint` and `test` run together while their shares fit in the 8 slots, and
a run that does not fit waits. A task takes all `count` slots or none, so two
waiters never each hold part of what the other needs, and a task that does not
fit leaves room for a smaller one that does. A `count` above the pool's slots
takes all of them. Waiting tasks are not queued, so a steady stream of small
tasks can keep a large one waiting; give the large one the whole pool if that
matters.

`MISE_TASK_LOCKS` lists the slots a task holds, for example
`cpu,cpu:2,cpu:5,cpu:6`: the first slot is the bare name and the others add
`:N`. A task can use the numbers to pick a resource no other running task has,
such as a test database or a port. A nested task that needs no more slots than
its parent holds shares them; one that needs more fails, because two parents
could each wait for the slots the other holds.

Set the number of slots in one place per machine, normally the global config,
not in each project: runs that disagree on how many slots a pool has can exceed
the smaller number between them.

Return to [task configuration](/tasks/task-configuration.html).
