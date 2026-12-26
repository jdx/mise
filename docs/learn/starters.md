---
description: "Download a working Node.js, Python, Go, Rust or monorepo project and run its tests with mise."
---

# Starter projects

<script setup>
import StarterDownload from "../components/starter-download.vue"
</script>

Choose a project and unzip it into an empty folder. Each ZIP contains the
files shown in its section. Review them, then run these commands from the
folder containing the top-level `mise.toml`.

```sh
mise install
mise run check
```

A successful check exits with status zero. Change the expected answer from
42 to 41 and run it again to see a failure. Restore the test before you
[add it to CI](/learn/ci.html).

## Node.js {#node}

<StarterDownload name="node" />

Use the [Node.js](/lang/node.html) test runner with no npm dependencies.

```toml [mise.toml]
[tools]
node = "24"

[tasks.check]
run = "node --test double.test.mjs"
```

```js [double.mjs]
export const double = (n) => n * 2
```

```js [double.test.mjs]
import assert from "node:assert/strict"
import test from "node:test"
import { double } from "./double.mjs"

test("doubles a number", () => assert.equal(double(21), 42))
```

## Python {#python}

<StarterDownload name="python" />

Start with [Python](/lang/python.html) and its built-in unittest discovery.

```toml [mise.toml]
[tools]
python = "3.14"

[tasks.check]
run = "python -m unittest discover"
```

```python [double.py]
def double(n):
    return n * 2
```

```python [test_double.py]
import unittest
from double import double

class DoubleTest(unittest.TestCase):
    def test_double(self):
        self.assertEqual(double(21), 42)
```

## Go {#go}

<StarterDownload name="go" />

Run the tests in every package in this [Go](/lang/go.html) module.

```toml [mise.toml]
[tools]
go = "1.25"

[tasks.check]
run = "go test ./..."
```

```text [go.mod]
module example.com/double

go 1.25
```

```go [double.go]
package double

func Double(n int) int { return n * 2 }
```

```go [double_test.go]
package double

import "testing"

func TestDouble(t *testing.T) {
    if got := Double(21); got != 42 {
        t.Fatalf("unexpected result %d", got)
    }
}
```

## Rust {#rust}

<StarterDownload name="rust" />

Use Cargo to test a small library. [Rust](/lang/rust.html) needs a system
linker. On Windows install the Visual Studio C++ Build Tools first.

```toml [mise.toml]
[tools]
rust = "1.92.0"

[tasks.check]
run = "cargo test"
```

<!-- schema: skip -->

```toml [Cargo.toml]
[package]
name = "double"
version = "0.1.0"
edition = "2024"
```

```rust [src/lib.rs]
pub fn double(n: i32) -> i32 {
    n * 2
}

#[test]
fn doubles_a_number() {
    assert_eq!(double(21), 42);
}
```

## Monorepo {#monorepo}

<StarterDownload name="monorepo" />

Share Node across two projects. From the root, `mise run check` runs
both tests. To run just the API test, use `mise run //api:test`.
See [monorepo tasks](/tasks/monorepo.html) for larger workspaces.

```toml [mise.toml]
monorepo_root = true

[monorepo]
config_roots = ["api", "web"]

[tools]
node = "24"

[tasks.check]
depends = ["//api:test", "//web:test"]
```

```toml [api/mise.toml]
[tasks.test]
run = "node --test api.test.mjs"
```

```js [api/api.test.mjs]
import assert from "node:assert/strict"
import test from "node:test"

test("API returns a total", () => {
  const response = { total: 21 * 2 }
  assert.equal(response.total, 42)
})
```

```toml [web/mise.toml]
[tasks.test]
run = "node --test web.test.mjs"
```

```js [web/web.test.mjs]
import assert from "node:assert/strict"
import test from "node:test"

test("show the total", () => {
  const label = (total) => "Total: " + total
  assert.equal(label(42), "Total: 42")
})
```
