---
description: "Prepare a development environment for an agent and check which configuration follows it into another worktree."
---

# Sandbox setup and worktrees

Prepare a development environment for an agent and check which configuration follows it into another worktree.

## Provision a sandbox {#sandbox-provisioning}

Review the checkout and its mise configuration before running provisioning
commands. Config can load scripts, evaluate templates, and run hooks.
Use [explicit trust](/cli/trust.html) to approve reviewed config files when
needed. In normal mode, `CI=1` and `--yes` can allow mise to trust config
automatically, even during an install preview. They are not a way to inspect an
unreviewed checkout. [Paranoid config mode](/paranoid.html) requires
content-bound trust and does not inherit trust from the main worktree.

With a reviewed checkout and a committed lockfile that covers the sandbox
platform, run the appropriate chain from the project directory. Each chain
stops at the first failure, so later checks cannot mask a failed install.

For a project without configured monorepo roots:

```sh
mise install --locked --include-lazy &&
  mise doctor --json &&
  mise doctor project --json
```

This provisions both eager and lazy tools declared in `[tools]`. For a
sandbox that requires all tool versions to be pinned, declare every required
tool there, including tools used by tasks, and avoid task overrides that
select different versions. Check the sandbox's
[global override files](/configuration.html#override-file) too: an override
can replace a project pin and is exempt from `--locked`. Use a sandbox config
without overrides for the tools that must match the project's lockfile.
Without a lockfile, omit `--locked`.

For a configured monorepo, run this chain instead from the monorepo root:

```sh
mise install --locked --include-lazy &&
  mise install --locked --include-lazy --monorepo &&
  mise doctor --json &&
  mise doctor project --json
```

[`--monorepo`](/cli/install.html) installs the effective tools for each declared
config root. If a child replaces a root tool and no other child inherits it,
the monorepo install alone can leave the root version missing.

If you also want to install tools declared only in `[tasks.<name>.tools]`,
add [`--include-task-tools`](/cli/install.html). This installs those tools
without running the tasks, but even with `--locked`, a task-only tool can
resolve without a matching lockfile entry. Do not use that option as a
substitute for declaring required tools in `[tools]`.

Each check answers a different question:

- [`mise install --dry-run-code`](/cli/install.html) with the same install flags
  previews pending installs; status 1 can mean work is needed or the command
  failed. It does not verify that existing executables still work.
- [`mise doctor --json`](/cli/doctor.html) reports mise diagnostics, including
  missing installations. A populated install directory can still be missing
  its executable. Likewise, [`--locked`](/dev-tools/verify-tools.html#restored-caches)
  checks downloads, not files already present in the install directory.
- [`mise doctor project --json`](/configuration/project-diagnostics.html)
  runs the checks you declare. For tools the agent relies on, check the
  expected executable and version, not just whether a same-named command on
  `PATH` succeeds. Add checks for prerequisites such as system libraries or
  services. These checks run project code and are not sandboxed by mise.

If a specific install is damaged, prefer a clean sandbox or a fresh private
install directory. A forced reinstall can remove the old version before the new
one has succeeded. Use [`mise reshim`](/cli/reshim.html) for stale shims, not
for missing binaries. Don't automatically run `mise prune` to repair a shared
store: [`mise ls --prunable --json`](/cli/ls.html) lists unused versions based on
tracked configurations and running processes, not just the current checkout.

## Worktrees {#worktrees}

Agents often work in a git worktree, such as `.claude/worktrees/<name>`. The
`hook-env` line needs nothing per worktree, because it reads the config of
whichever directory the command runs in. Shims are the likelier trap here: a
worktree is often where `No version is set for shim` appears, since the shim
resolves tools from the worktree's own config.

Installed tools live in mise's data directory, not in the worktree, so a new
worktree does not reinstall them.

Return to [coding agents](/agents.html).
