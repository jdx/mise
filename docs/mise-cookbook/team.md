---
description: "Share checks across a monorepo, run a coding agent's checks, build a small Docker image and preview macOS setup."
---

# Team automation

## Check two packages from the root {#monorepo}

Start with two npm packages under `packages/api` and `packages/web`, each
with dependencies installed and a `test` script. Put this in the root
`mise.toml`.

```toml
monorepo_root = true

[monorepo]
config_roots = ["packages/api", "packages/web"]

[tools]
node = "24"

[tasks.check]
depends = ["//packages/api:test", "//packages/web:test"]
```

Save this as `mise.toml` in **each** package directory.

```toml
[tasks.test]
run = "npm test"
```

Use `mise tasks --all` to verify both names. `mise run check` should
run both suites in their respective directories. To isolate a failure,
run `mise run //packages/api:test`. See [monorepo tasks](/tasks/monorepo.html).

## Give a coding agent a check command {#agents}

In a repository with Python standard-library tests in `tests/`, give
a non-interactive agent access to the mise binary and a reviewed checkout.

```toml
[tools]
python = "3.14"

[env]
APP_MODE = "test"

[tasks.verify]
run = ["python -V", "python -m unittest discover -s tests"]
```

Put `Run mise run verify from the repository root` in your agent instructions.
Run `mise run verify` from a fresh terminal first. Expect Python 3.14 and
the same test count in both sessions. See [coding agents](/agents.html) if
you need the environment for arbitrary commands.

## Ship a static binary without build tools {#docker}

For a Linux Go project with a root main package, no cgo requirement and
no runtime data files, save this as `mise.toml`.

```toml
[tools]
go = "1.27"

[env]
CGO_ENABLED = "0"

[tasks.build]
run = "go build -o /app/server ."
```

Use Docker with this `Dockerfile` in a trusted checkout. Exclude private
files, local overrides and Git metadata from the context with `.dockerignore`.

```dockerfile
FROM ghcr.io/jdx/mise:debian AS build
WORKDIR /app
COPY . .
RUN mise trust && mise run build

FROM scratch
COPY --from=build /app/server /server
USER 65532:65532
ENTRYPOINT ["/server"]
```

Run `docker build -t hello-server .` and `docker run --rm hello-server`.
Check your program's normal startup output. Only the executable crosses
the stage boundary. Add CA certificates if the service makes TLS requests.
See [Docker images](/mise-cookbook/docker.html) for pinning the build image.

## Preview a new Mac {#mac}

On macOS with mise and Zsh, start in a new personal setup directory
with this `mise.toml`.

```toml
[bootstrap.mise_shell_activate]
zsh = true

[tools]
node = "24"
python = "3.14"

[tasks.bootstrap]
run = ["node --version", "python --version"]
```

Review `mise bootstrap --dry-run` for shell file edits and tool installs.
To apply those changes, run `mise bootstrap`. Expect both versions before
opening a fresh shell. Keep this directory for repeat runs or merge the
settings into your global config. See [machine setup](/bootstrap/setup.html).
