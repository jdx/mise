---
description: "Build a module once for a web app and API, check both in CI and give each worktree its own ports."
---

# Share a build between a web app and API

Suppose a web app and an API both need the same list of routes. Generate
it once, then check that both consumers agree on the route. You can run
this example with just mise and an empty project directory.

## Generate the shared module

Save these files together. The build writes `routes.json`, which you can
ignore in Git.

```js [build.mjs]
import { writeFileSync } from "node:fs"

writeFileSync("routes.json", JSON.stringify({ health: "/health" }))
```

```js [api.mjs]
import { createServer } from "node:http"
import { readFileSync } from "node:fs"
import assert from "node:assert/strict"

const routes = JSON.parse(readFileSync("routes.json", "utf8"))
assert.equal(routes.health, "/health")

if (process.argv.includes("--serve")) {
  createServer((req, res) => {
    res.writeHead(req.url === routes.health ? 200 : 404)
    res.end()
  }).listen(Number(process.env.API_PORT), "127.0.0.1")
}
```

```js [web.mjs]
import { createServer } from "node:http"
import { readFileSync } from "node:fs"
import assert from "node:assert/strict"

const routes = JSON.parse(readFileSync("routes.json", "utf8"))
const link = new URL(routes.health, "http://127.0.0.1:" + (process.env.API_PORT || 4000))
assert.equal(link.pathname, "/health")

if (process.argv.includes("--serve")) {
  createServer((req, res) => {
    res.setHeader("Content-Type", "text/html")
    res.end(`<a href="${link}">Check API health</a>`)
  }).listen(Number(process.env.WEB_PORT), "127.0.0.1")
}
```

## Check both consumers

```toml [mise.toml]
[tools]
node = "24"

[tasks.build]
run = "node build.mjs"
sources = ["build.mjs"]
outputs = ["routes.json"]

[tasks.api]
depends = ["build"]
run = "node api.mjs"

[tasks.web]
depends = ["build"]
run = "node web.mjs"

[tasks.check]
depends = ["api", "web"]
```

Review your files, then run these commands from the project root.

```sh
mise trust ./mise.toml
mise install
mise tasks deps check
mise run check
mise run check
```

The first run builds once because both consumers request the
[same task with the same arguments](/tasks/architecture.html#how-mise-schedules-a-run).
They can then run together. On the second run, `build` can
[skip unchanged work](/tasks/caching.html), but both checks still run.
Change `/health` to `/ready` in `build.mjs` and run `mise run check` again.
The build regenerates the file and the checks catch the change. Restore
`/health` and rerun the check.

To help a teammate who starts a server before building, [add a check for
the generated file](/learn/first-failure.html#check-the-next-missing-piece).

## Run in CI {#ci}

Commit the three scripts and `mise.toml`. After checkout and
[CI setup](/continuous-integration.html), run `mise install` and
`mise run check` from the repository root. A clean checkout builds
`routes.json` from scratch. Keep both checks together on one worker to
share the build. If you [split the run](/tasks/ci.html) across isolated
workers, each needs its own copy of the output.

## Try separate worktree ports {#ports}

For local development, you can also run both servers. This optional step
uses [experimental daemons](/daemons.html#requirements). Check the
requirements first, then append these sections to `mise.toml`.

```toml
[settings]
experimental = true

[daemons.api]
run = "node api.mjs --serve"
port = { auto = true, base = 4000 }

[daemons.web]
run = "node web.mjs --serve"
port = { auto = true, base = 3000 }
```

In each checkout with these files, run `mise run build` before starting
the servers. Both read the generated file at startup.

```sh
mise daemons start
mise exec -- node -p "process.env.WEB_PORT"
mise exec -- node -p "process.env.API_PORT"
```

In the primary checkout, open `http://127.0.0.1:3000`. The link should
return HTTP 200 from port 4000. In a linked Git worktree, use the printed
web port and check that the link points to that worktree's API port.
mise adds the [same offset](/daemons/worktrees.html#automatic-ports) to
each base. Run `mise daemons stop` in each checkout when you're done.
