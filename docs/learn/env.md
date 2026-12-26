---
description: "Pass a name to Hello through the environment and keep personal values out of version control."
---

# 3. Load variables

Keep `hello.mjs` from [chapter 2](/learn/runtime.html). Add a command-line
entry point in a second file.

```js [main.mjs]
import { greet } from "./hello.mjs"

console.log(greet(process.env.GUEST))
```

Add a shared default to `mise.toml`. The complete file now reads

```toml [mise.toml]
[tools]
node = "24"

[env]
GUEST = "world"
```

Run `mise exec -- node main.mjs`. Expect `Hello, world!`.

## Keep a personal override

Add `mise.local.toml` to `.gitignore` before creating it. Use a harmless
value for this exercise.

```toml [mise.local.toml]
[env]
GUEST = "Ada"
```

**Try it.** Repeat the command. You should see `Hello, Ada!` because the
local file wins. [Explore the order](/concepts/explore.html) and change
the value to your own name. The examples ahead assume a local name of Ada.

Ignoring a file only keeps untracked files out of Git. For credentials,
use a [secret provider](/environments/secrets/) and avoid printing values
in tasks or logs.

[Next · Add tests and tasks](/learn/tasks.html)
