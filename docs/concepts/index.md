---
description: "Follow a command from config discovery through version selection, environment construction and task execution."
---

# How mise works

Why does Hello greet Ada on my laptop and world in CI? Both runs start with
`mise run hello` and the same commit. Follow the command through the two
copies from [Share the project](/learn/team.html), or
[explore config precedence in your browser](/concepts/explore.html).

## 1. Find the inputs

The repository contains a default from [chapter 3](/learn/env.html).

```toml [mise.toml]
[tools]
node = "24"

[env]
GUEST = "world"
```

Only your working copy has this second file.

```toml [mise.local.toml]
[env]
GUEST = "Ada"
```

Run `mise config` at the root of each checkout. Both should list `mise.toml`.
Only the original should list `mise.local.toml`, which takes
[precedence](/configuration.html#configuration-hierarchy) for `GUEST`.
If you see other files, check parent directories and the active
[config environment](/configuration/environments.html). Review any unfamiliar
file before [trusting it](/security.html#configuration-trust).

## 2. Select tools

Run `mise ls --current node` in each copy. Both request `24` from the shared
file. The [Node backend](/lang/node.html) can select different installed
releases that satisfy [that request](/dev-tools/versions.html#how-requests-resolve).
A [lockfile](/dev-tools/mise-lock.html) can pin the release. To find
where the name comes from, follow the task into `main.mjs`.

## 3. Construct the environment

mise puts the selected Node on the task's `PATH` and passes the winning
`[env]` value to the process. This line in `main.mjs` reads it.

```js
console.log(greet(process.env.GUEST))
```

Moving `GUEST` to `[vars]` would make it available to
[templates](/templates.html) without exporting it to Node. Keep it in
[`[env]`](/environments/) for the application to read.

Run `mise run hello` in each directory. The task runs `node main.mjs`, so
`hello` prints `Hello, Ada!` in the original and `Hello, world!` in the clean
clone. You can check the same result with `mise exec -- node main.mjs`
even in a shell without [activation](/shell-setup.html) or [shims](/dev-tools/shims.html).

## 4. Schedule work

Now run `mise run check` in both copies. Inspect the
[task definition](/tasks/task-discovery.html) with `mise tasks info check`.
Its two [dependencies](/tasks/architecture.html) can run together.
`syntax` checks `main.mjs` without executing it. `test` runs the
[chapter 4 test](/learn/tasks.html), which supplies its own argument.

```js
assert.equal(greet("Ada"), "Hello, Ada!")
```

Both checks pass because neither depends on the name in the environment.
Commit the shared default and ignore `mise.local.toml`. For credentials,
use a [secret provider](/environments/secrets/).

Next, [run the check in CI](/learn/ci.html) or change the dependencies in
the [playground](/configuration/playground.html).
