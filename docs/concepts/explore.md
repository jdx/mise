---
description: "Toggle sample config files and compare version requests, environment variables, PATH and locked installs."
---

# Explore a project

<script setup>
import ProjectExplorer from '/components/project-explorer.vue'
</script>

This model follows one Node project with the default config search order,
two installed releases and an optional lockfile. Change directories or
disable a file to see what changes. It runs entirely in the browser.

<ProjectExplorer />

## Trace the result on your machine

1. **Files.** Run `mise config`. In the example, the project overrides the
   global default. The local file changes the Node request while inheriting
   the project's `GUEST`. Settings such as [global overrides](/configuration.html#override-file)
   can change the order on your machine.
2. **Requests.** Check `mise ls --current`. With a request of `24` and
   only 24.10.0 installed on that line, an ordinary run can use 24.10.0.
   If the lock records 24.11.0, `mise install --locked` installs that exact
   release. A missing entry stops a strict install. [Other backends](/dev-tools/versions.html)
   have their own version rules.
3. **Environment.** Use `mise exec -- node -p process.env.GUEST` to inspect
   just the sample variable. Keep private values out of diagnostics.
4. **PATH.** Compare `mise which node` with `command -v node` in a POSIX
   shell. A [shim](/dev-tools/shims.html) is a dispatcher, so its path differs
   from the final executable. `mise doctor path --full` shows the PATH
   mise would construct.

For task dependencies, [edit a graph in the playground](/configuration/playground.html).
If the command you get differs from the one you expected,
[diagnose the difference](/diagnose.html).
