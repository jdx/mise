---
description: "Save Node 24 in mise.toml and write a greeting program that runs with the project runtime."
---

# 2. Choose a runtime

In the empty `hello` directory from [chapter 1](/learn/run.html), run
`mise use node@24`. It installs Node if needed and writes this request
to `mise.toml` with the default settings.

```toml [mise.toml]
[tools]
node = "24"
```

Save this as `hello.mjs` next to it.

```js [hello.mjs]
export function greet(name) {
  return "Hello, " + name + "!"
}
```

```sh
mise exec -- node --input-type=module -e 'import { greet } from "./hello.mjs"; console.log(greet("world"))'
```

You should see `Hello, world!`. You can omit the version from the command
because mise reads it from the project.

**Try it.** Run `mise ls --current`. Find the request `24`, the full
installed version and the path to the file that selected it.

[Next · Make the name configurable](/learn/env.html)
