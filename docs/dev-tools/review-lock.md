---
description: "Read a Node update in mise.lock, check the download for each platform and rehearse a rollback in a clean checkout."
---

# Review a lockfile update

Suppose a teammate or an [update PR](/dev-tools/upgrade-prs.html) proposes
a new Node release. Which lines should change? Start with the request in
`mise.toml`. This project asks for `node = "24"` and runs `mise run check`.

## Read one platform at a time

Here is part of a real `mise lock --bump node` diff. It shows the shared
version and the Linux x64 entry. Other platforms and the middle of each
checksum are omitted.

```diff
 [[tools.node]]
-version = "24.14.0"
+version = "24.24.0"
 backend = "core:node"
 specifiers = ["24"]

 [tools.node."platforms.linux-x64"]
-checksum = "sha256:dbf5b866…dfc6d355"
-url = "https://nodejs.org/dist/v24.14.0/node-v24.14.0-linux-x64.tar.gz"
+checksum = "sha256:dde10a3a…fd6ea937"
+url = "https://nodejs.org/dist/v24.24.0/node-v24.24.0-linux-x64.tar.gz"
```

1. **Request and version.** Both releases satisfy `24`. A change to
   `specifiers` calls for a look at the [project config](/configuration.html)
   as well. An exact pin may require changing the request first.
2. **Source.** The backend and download host stayed the same. A new
   backend or host changes where the binary comes from. Check the reason
   for that change and [how the backend verifies downloads](/security/verification.html)
   before running the update.
3. **Platform and checksum.** This Linux archive changed, so its hash
   changed too. Review the full values in the actual diff. A changed
   checksum for the same URL and version needs investigation. See
   [checksum mismatch](/errors.html#checksum-mismatch).
4. **Other files.** Check each runner's platform. A new platform entry may
   add a URL and checksum without changing the release. For package tools,
   review changes in the [dependency graph files](/dev-tools/mise-lock-reference.html#sidecar-locations)
   alongside the lock.

## Rehearse the change

Use a disposable clone of a reviewed project with a committed `mise.lock`
and a `check` task. Start with a clean `git status --short`. Run the first
two commands to establish the baseline, then update Node.

```sh
mise install --locked
mise run check
mise lock --bump node
git diff -- mise.toml mise.lock
git status --short
```

An empty diff can mean the recorded release is already current. Otherwise,
review the changes above. For this Node-only exercise, expect just
`mise.lock` to change. Keep any unrelated edits separate.

```sh
mise install --locked
mise exec -- node --version
mise run check
```

Compare the printed version with the new entry. Have [CI](/dev-tools/lock-ci.html)
repeat the install in a clean environment on each target platform. If a
job restores an existing installation, check [what the cache covers](/dev-tools/verify-tools.html#restored-caches).

## Try the previous version again

In the disposable clone, if the only change is the **unstaged** lockfile
update you just made, discard that change and repeat the install.

```sh
git restore -- mise.lock
mise install --locked
mise exec -- node --version
mise run check
```

The example returns to `v24.14.0`. The newer release can stay installed.
For an update that already landed, revert the update commit as a unit so
the requests, lockfile and shared dependency files stay together.
