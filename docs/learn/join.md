---
description: "Go from a fresh checkout to the first successful task without rewriting the project's tool versions."
---

# Join a project that uses mise

[Install mise](/installing-mise.html) and open the repository root. Read
the README, `mise.toml` and any files it includes. A config can run code
through hooks, templates and tasks. Review these before granting
[trust](/getting-started.html#trust). If you don't recognize a command or
download source, ask the team before proceeding.

## Install what the project asks for

After review, run the following from the checkout.

```sh
mise trust
mise config
mise install
mise ls --current
```

If the project commits a lockfile and requires exact versions, use
`mise install --locked` in place of the install step. Check the source column
for the project's config. A parent or local file may also supply tools.
`mise use` edits configuration, so save it for when you intend to change the project.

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

## Check the handoff

Run `git status --short` to spot unexpected tracked changes. If the command
works through mise but fails directly, [activate your shell](/shell-setup.html)
or [configure your editor](/ide-integration.html). For a wrong version,
[start a diagnosis](/diagnose.html).
