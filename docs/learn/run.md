---
description: "Start the Hello project and run a specific Node.js version without changing your shell."
---

# 1. Run a tool

Check that [mise is installed](/installing-mise.html) with `mise --version`.
Create a new directory outside any existing project.

```sh
mkdir hello
cd hello
mise exec node@24 -- node -p "process.versions.node"
```

Expect a version starting with `24.`. The first run can take longer because
mise downloads Node if needed. Everything after `--` is the command to launch.
Only that process and its children get the temporary environment.

**Try it.** Run `node --version` directly. It may print a different version
or report that Node is missing. Look for a `mise.toml` in the new directory.
Neither invocation created one.

[Next · Record the runtime](/learn/runtime.html)
