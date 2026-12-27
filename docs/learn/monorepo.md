---
description: "Give a second project its own task while sharing the Hello repository's Node version."
---

# 8. Add a second project

Give the [Hello repository](/learn/lock.html) a documentation project.
Create a `site` directory. Replace the root `mise.toml` with the following.
The root flag goes before the first table so it belongs to the whole file.

```toml [mise.toml]
monorepo_root = true

[monorepo]
config_roots = ["site"]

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

Create the subproject config.

```toml [site/mise.toml]
[tasks.preview]
run = """node -e "console.log('Site on ' + process.version)" """
```

After reviewing both configs, run `mise tasks --all` from the root. Look for
`//site:preview`. Run it with `mise run //site:preview` and expect
`Site on v24.` followed by the rest of the version. The site inherits Node
from the root.

**Try it.** Change into `site` and run `mise run preview`. Compare the result
with the qualified name. Return to the root and run `mise run check`.
See [monorepo tasks](/tasks/monorepo.html) to include the site in CI.

**Go further.** In a separate project, [change a shared library](/tasks/workspace-example.html)
and predict which packages CI will test.

[Next · Preview machine setup](/learn/machine.html)
