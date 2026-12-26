---
description: "Write a test for Hello and give local development and CI a common check task."
---

# 4. Write tasks

Test the function independently of the local name from [chapter 3](/learn/env.html).
Create `hello.test.mjs` in the project root.

```js [hello.test.mjs]
import assert from "node:assert/strict"
import test from "node:test"
import { greet } from "./hello.mjs"

test("greets the guest", () => {
  assert.equal(greet("Ada"), "Hello, Ada!")
})
```

Replace the shared `mise.toml` with this complete version.

```toml [mise.toml]
[tools]
node = "24"

[env]
GUEST = "world"

[tasks]
hello = "node main.mjs"
test = "node --test hello.test.mjs"
syntax = "node --check main.mjs"

[tasks.check]
depends = ["syntax", "test"]
```

Run `mise run hello` to see the greeting and `mise run check` to check
syntax and run the test. Both dependencies can start together when workers
are available. Look for one passing test and a successful exit.

**Try it.** Change the punctuation in the test's expected greeting.
Run the check again and find the failed assertion. Restore the original
expectation before continuing. Try changing the dependencies in the
[task graph](/configuration/playground.html).

[Next · Share a clean checkout](/learn/team.html)
