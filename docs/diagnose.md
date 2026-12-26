---
description: "Diagnose a wrong runtime, a missing task or an installation failure one check at a time."
---

# Guided diagnosis

<script setup>
import Diagnosis from '/components/diagnosis.vue'
</script>

Start in the directory where the problem happens. Choose the closest symptom.
The checks run in your terminal. No output needs to be pasted here.

<Diagnosis />

## Check shell activation {#activation}

If `mise doctor` reports missing activation or shims, choose the context
where the command needs to work.

- **Interactive terminal.** Follow [shell setup](/shell-setup.html), open a
  new terminal, then repeat `mise doctor`. In PowerShell, use `Get-Command node`
  to see what wins. On POSIX shells, use `command -v node`.
- **Editor.** [Configure shims or the SDK path](/ide-integration.html).
  Restart the editor so it inherits the new PATH.
- **Script or CI.** Run `mise exec -- node --version` or
  [run a task directly](/continuous-integration.html). No prompt hook is required.

Compare `mise ls --current`, `mise which node` and `node --version`. If the
first two disagree with the project, [trace config precedence](/concepts/explore.html).
If only the last differs, [check PATH order](/troubleshooting.html#the-wrong-version-of-a-tool-is-being-used).

## Check installation and task errors

- **Install failed.** Find the first cause in `mise install --verbose`.
  Check [lockfile entries](/errors.html#not-in-lockfile),
  [HTTP errors](/errors.html#http-403) or [the installer log](/errors.html#failed-to-install).
- **Task missing.** Compare `mise tasks ls` with `mise tasks --all`. Check
  [task discovery](/tasks/task-discovery.html) and [monorepo names](/tasks/monorepo.html).
- **Task failed.** Inspect the definition with `mise tasks info test`
  (replace `test` with the task name), then look for the
  [first failing command](/errors.html#command-failed).

Still stuck? Look up the [exact message](/errors.html) or
[collect diagnostics](/troubleshooting.html#mise-is-failing-or-not-working-right).
Remove secrets and private paths before sharing logs.
