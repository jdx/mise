---
description: "Follow a command from config discovery through version selection, environment construction and task execution."
---

# How mise works

Imagine running `mise run test` in a checkout. The directory you start in,
the files mise reads and the process it launches each affect the result.
[Experiment with a sample project](/concepts/explore.html) or follow the
same steps in a repository you trust.

## 1. Find the inputs

`mise config` shows the files in play. Project files can inherit tools
from parent directories. A personal `mise.local.toml` can change a shared
value. [Config environments](/configuration/environments.html) introduce
another file at each level. See [precedence](/configuration.html#configuration-hierarchy)
and [trust](/security.html#configuration-trust) for the rules.

## 2. Select tools

A request like `node = "24"` leaves room for updates. The
[backend](/dev-tools/backends/) interprets the [request](/dev-tools/versions.html).
A [lockfile](/dev-tools/mise-lock.html) can record the concrete release.
Compare the request, source and installed version with `mise ls --current`.

## 3. Construct the environment

The executable your shell finds depends on PATH order. An activated shell
receives updates at the prompt. A [shim](/dev-tools/shims.html) dispatches
a command when you call it. `mise exec` supplies the environment to one
process tree. See [environment variables](/environments/) and
[template evaluation](/templates.html) for values beyond PATH.

## 4. Schedule work

[Task discovery](/tasks/task-discovery.html) determines which definition
of `test` applies. Its dependencies form a [graph](/tasks/architecture.html).
Independent tasks can overlap, and [caching](/tasks/caching.html) can skip
work. Inspect a definition with `mise tasks info test` before running it.
Try editing dependencies in the [playground](/configuration/playground.html).
