---
description: "Choose your OS, shell and languages to get installation steps and a downloadable mise.toml."
---

# Set up your project

<script setup>
import SetupPlanner from "../components/setup-planner.vue"
</script>

Choose your OS, shell and tools to get two separate pieces of setup.
The activation line belongs in your personal shell profile. The generated
`mise.toml` belongs in the project directory, where you can share it with
your team. Nothing runs until you copy a command into your terminal.

If you already have a team config, [start with that file](/learn/join.html).

<SetupPlanner />

## Check each change

1. Check that mise installed. Run `~/.local/bin/mise --version` after the
   macOS or Linux installer, or `mise --version` in a new Windows terminal.
   If that fails, [check the install location](/installing-mise.html).
2. Open a new terminal and run `mise doctor` to [check activation](/diagnose.html#activation).
3. From the folder where you saved `mise.toml`, run `mise config` and look
   for that path. Review the file before trusting it.
4. After installation, compare `mise ls --current` with the versions printed
   by the task. A request such as `24` allows a full release such as `24.10.0`.

## Next steps

- Prefer a package manager? See [all install methods](/installing-mise.html).
  Follow [shell setup](/shell-setup.html) with the path to your installation.
- To add tools to an existing project, use `mise use node@24` or
  `mise use python@3.14`, then verify the selection with `mise ls --current`.
- For a project with source code and tests, [download a starter](/learn/starters.html)
  or [build Hello step by step](/learn/run.html).
