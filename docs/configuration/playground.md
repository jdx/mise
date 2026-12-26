---
aside: false
sidebar: false
pageClass: playground-page
description: "Write a mise.toml in the browser: hover any key to see what it does, get completions for keys and values, and see mistakes as you type."
---

# mise.toml playground

Edit a config and see its tools, environment and task dependencies update as you type. Commands are never executed.

```toml editor share
min_version = "2026.10.0"

[tools]
node = "24"
python = "3.13"
"github:cli/cli" = "latest"

[env]
NODE_ENV = "development"
_.path = ["./node_modules/.bin"]

[tasks.build]
description = "Build the app"
run = "npm run build"
depends = ["install", "syntax"]

[tasks.syntax]
run = "node --check main.js"

[tasks.install]
run = "npm install"
sources = ["package.json", "package-lock.json"]
outputs = ["node_modules/.package-lock.json"]

[settings]
experimental = true
```

## Try it

- **Explore a key.** Click a key or press <kbd>Ctrl</kbd> + <kbd>Enter</kbd>
  (⌘ + Enter on Mac) to pin its reference. Press <kbd>Ctrl</kbd> + <kbd>Space</kbd> for completions.
- **Change the task graph.** In the **Build pipeline** example, remove `"syntax"`
  from the dependencies of `build`. Switch to **Dependency cycle** and remove one
  `depends` line to break the cycle. Check the real plan with [`mise tasks deps`](/cli/tasks/deps.html).
- **Keep your work.** Download `mise.toml` before leaving. Switching examples
  keeps edits until you reload. **Copy link** puts the current config in the URL.
  Anyone who opens it and the server that receives it can read the contents.
  Leave secrets out of shared links.

The preview reads literal tool requests, simple variables and named local dependencies.
It does not resolve versions, read files, run commands or evaluate templates.
Tasks in one column can run together. Each task waits only for its own dependencies.

See the [mise.toml reference](/configuration/reference.html) for every key or
run [`mise config explain`](/cli/config/explain.html) on a file on disk.
