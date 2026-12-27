---
description: "Lock Hello's toolchain for development and Linux CI, then rehearse an upgrade."
---

# 7. Lock and upgrade

The request `24` allows multiple Node releases. To give the
[workflow](/learn/ci.html) and your computer the same release, generate
a lockfile in the original project. Include the CI platform and your
own. This example covers Linux x64 and Apple silicon.

```sh
mise lock --platform linux-x64,macos-arm64
mise install --locked
mise run check
```

Inspect `mise.lock` for a concrete Node version and the platform downloads.
Commit it alongside `mise.toml`. Include any shared files created in
`.mise/locks/`. [Keep personal locks](/dev-tools/mise-lock.html#local-lockfiles)
such as `mise.local.lock` and `.mise/locks/mise.local/` out of Git.
The [GitHub Action](/continuous-integration.html#github-actions) detects a
committed lockfile and installs with `--locked` automatically.

[Review a real Node update](/dev-tools/review-lock.html) to see which
lines should change and how to try the old version again.

**Try it.** Run `mise lock --bump node` and inspect `git diff -- mise.lock`.
An empty diff is normal when the lock is current. After a change, repeat the
locked install and checks before accepting the update. See [lockfiles](/dev-tools/mise-lock.html)
for other platforms and application dependencies.

[Next · Add a subproject](/learn/monorepo.html)
