---
description: "Start PostgreSQL and Redis for integration tests and assign a development port to each Git worktree."
---

# Services and worktrees

These recipes use [experimental daemons](/daemons.html#requirements). Set up
pitchfork first. Use a trusted local development machine. The database
presets are intended for local use and can run without authentication.

## Start PostgreSQL and Redis for tests {#databases}

For a Node project with installed dependencies and an npm test script
that reads `DATABASE_URL` and `REDIS_URL`, put this in `mise.toml`.

```toml
[settings]
experimental = true

[tools]
node = "24"

[daemons.db]
preset = "postgres"
version = "18"
port = "auto"

[daemons.cache]
preset = "redis"
version = "8"
port = "auto"

[tasks.integration]
daemons = ["db", "cache"]
run = "npm test"
```

Run `mise run integration`. Both [presets](/daemons/presets.html) should
be ready before the test script starts. Check `mise daemons status`,
then stop them with `mise daemons stop db cache` when done. Stopping a
service leaves its [data](/daemons/data.html) in place.

## Give each worktree a port {#ports}

In a Git project with a `public` directory of files safe to serve locally,
save this as `mise.toml`. Commit it and create a second worktree from the
same commit.

```toml
[settings]
experimental = true

[tools]
python = "3.14"

[daemons.web]
run = "exec python -m http.server $WEB_PORT --bind 127.0.0.1 --directory public"
port = { auto = true, base = 8000 }
```

In each trusted checkout run `mise daemons start web` and
`mise daemons urls`. Expect port 8000 in the main checkout and a different
port in the linked one. Visit the loopback address and verify that each
serves its own files. Run `mise daemons stop web` in both directories.
See [worktree isolation](/daemons/worktrees.html) for how ports are chosen.
