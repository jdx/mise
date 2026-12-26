---
description: "Choose your OS, shell and languages to get installation steps and a downloadable mise.toml."
---

# Set up your project

<script setup>
import SetupPlanner from "../components/setup-planner.vue"
</script>

Choose what you use to get a setup plan. The page runs no commands and
changes no files. If your repository already uses mise, [start with the team's config](/learn/join.html).

<SetupPlanner />

## Next steps

- Prefer a package manager? See [all install methods](/installing-mise.html).
  Follow [shell setup](/shell-setup.html) with the path to your installation.
- To add tools to an existing project, use `mise use node@24` or
  `mise use python@3.14`, then verify the selection with `mise ls --current`.
- For a project with source code and tests, [download a starter](/learn/starters.html)
  or [build Hello step by step](/learn/run.html).
