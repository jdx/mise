---
description: "Go from a fresh checkout to the first successful task without rewriting the project's tool versions."
---

# Join a project that uses mise

Use the versions the team chose. Save `mise use` for when you intend to
[change those choices](/walkthrough.html).

[Install mise](/installing-mise.html) and open the repository root.
Before running project commands, check which configurations mise finds
here and in parent directories.

```sh
mise trust --show
```

Read the README, the project's `mise.toml`, local overrides and any parent
configs. Check included files, environment files, scripts and download
sources. Hooks, templates and tasks can run code. If you don't recognize
something, ask the team before proceeding.

By default, trust covers the project and can extend from the main checkout
to its Git worktrees. Interactive commands can also grant trust automatically.
[Paranoid mode](/paranoid.html) can require separate approval of individual
configs, environment files and scripts. Review each before trusting its path.

## Install what the project asks for

After review, name the config you want to [trust](/cli/trust.html).
For a checkout with a top-level `mise.toml`, run the following.

```sh
mise trust ./mise.toml
mise config
mise install
mise ls --current
```

If the project commits a lockfile and requires exact versions, use
`mise install --locked` in place of the install step. If it fails, [check the locked
platform and request](/dev-tools/lock-ci.html). If the tool comes from a global
or system config, [check the lock scope](/dev-tools/lock-ci.html#locking-selected-scopes). Check the source column
for the project's config. A parent or local file may also supply tools.
If a tool is missing, check the source path and [diagnose the request](/diagnose.html)
before installing a different version.

## Find the first command

```sh
mise tasks ls
```

Look for setup instructions in the README. If the project defines a `test`
task, inspect it with `mise tasks info test`, then run `mise run test`.
Installing a runtime alone doesn't install your application's dependencies.
A missing module often means you still need the project's package install step.

No tasks? Put the command from the README after `mise exec --`, for example
`mise exec -- npm test`. Both forms work without editing your shell startup files.

If the runtime starts but a package is missing, [reproduce a failing test
and fix the checkout](/learn/first-failure.html). For an existing project
with [diagnostics](/configuration/project-diagnostics.html), run
`mise doctor project` and follow any hints before retrying.

## Check the handoff

Run `git status --short` to spot unexpected tracked changes. If the command
works through mise but fails directly, [activate your shell](/shell-setup.html)
or [configure your editor](/ide-integration.html). For a wrong version,
[start a diagnosis](/diagnose.html).
