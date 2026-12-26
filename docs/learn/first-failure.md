---
description: "Fix a missing Node package in a clean checkout, then teach mise doctor project to explain a missing build output."
---

# I installed the tools. Why does the test fail?

A checkout can have the right Node version and still fail before the first
test. Try this in an empty directory. The only dependency lives inside
the project, so npm can install it offline.

## Reproduce a fresh checkout

Create a `greeting` directory, then save these files at the paths shown.

```toml [mise.toml]
[tools]
node = "24"
```

```json [package.json]
{
  "name": "hello-app",
  "private": true,
  "scripts": { "test": "node test.mjs" },
  "dependencies": { "hello-local": "file:./greeting" }
}
```

```json [greeting/package.json]
{ "name": "hello-local", "version": "1.0.0", "main": "index.cjs" }
```

```js [greeting/index.cjs]
module.exports = name => "Hello, " + name + "!"
```

```js [test.mjs]
import assert from "node:assert/strict"
import greet from "hello-local"

assert.equal(greet("Ada"), "Hello, Ada!")
console.log("Greeting passed")
```

In a real checkout, keep the team's committed `package-lock.json`.
For this exercise, generate the same starting state without populating
`node_modules`. Run these commands beside `mise.toml`.

```sh
mise trust ./mise.toml
mise install
mise exec -- npm install --package-lock-only --offline --ignore-scripts
mise exec -- npm test
```

Expect `ERR_MODULE_NOT_FOUND` for `hello-local`. Node has started, so
reinstalling Node won't fix this failure.

## Install the missing package

Run `mise exec -- node --version`. If you don't see `v24.`, [check the
selected runtime](/diagnose.html) first. Otherwise, look up `hello-local`
in `package.json`. Its source exists in `greeting/`, but the application
imports it by package name. Let npm create the link, then retry.

```sh
mise exec -- npm ci --offline
mise exec -- npm test
```

Look for `Greeting passed`. Commit `package-lock.json` with the app and
ignore `node_modules/`. The npm lockfile describes application packages.
A [`mise.lock`](/dev-tools/mise-lock.html) can pin the runtime used to
install them. To automate the package step, see
[project dependencies](/dev-tools/deps.html) (experimental).

## Check the next missing piece

If a failure names a **generated file**, check the build that writes it.
If it says **connection refused**, check whether the required service is
running and listening on the expected port. Run `mise doctor project`
when the project declares checks. With no checks, a successful exit tells
you nothing about the service.

Try this in the separate [web app and API project](/tasks/web-api.html)
after installing Node and before the first build. Append the check to
that project's `mise.toml`.

```toml
[doctor.checks.routes]
description = "The API route list exists"
run = '''node -e "require('node:fs').accessSync('routes.json')"'''
hint = "Run mise run build from the project root."
```

```sh
mise doctor project
# FAIL routes
#   hint: Run mise run build from the project root.
mise run build
mise doctor project
# PASS routes
mise run check
```

The check explains the missing file. The task's `depends` makes sure a
normal run builds it. For a service, [check the connection](/configuration/project-diagnostics.html)
or [start the service before the test](/mise-cookbook/services.html#databases).
