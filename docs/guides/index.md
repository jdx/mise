---
description: "Choose a workflow for a project, team, editor, CI runner or development machine."
---

# Find a guide

Start with a [working recipe](/mise-cookbook/) or choose the change you
want to make. For a first project, [learn mise step by step](/learn/).

## Set up a project

| I want to…              | Start here                                           | Then                                                                            |
| ----------------------- | ---------------------------------------------------- | ------------------------------------------------------------------------------- |
| Choose a runtime        | [Language guides](/core-tools.html)                  | [Keep existing version files](/dev-tools/versions.html#idiomatic-version-files) |
| Add a command-line tool | [Find its short name](/registry.html)                | [Install it](/dev-tools/)                                                       |
| Load project variables  | [Use an env file](/environments/#env-file)           | [Protect secrets](/environments/secrets/)                                       |
| Automate commands       | [Write a task](/tasks/)                              | [Run checks in parallel](/tasks/architecture.html)                              |
| Start local services    | [Development stack](/daemons/development-stack.html) | [Separate worktrees](/daemons/worktrees.html)                                   |

## Automate dependency updates

[Preview update pull requests](/dev-tools/upgrade-prs.html) for tools,
project packages, GitHub Actions and Docker images. This experimental
feature publishes on GitHub. If you already use a bot, [move one group
from Renovate or Dependabot](/dev-tools/update-migration.html#pilot)
and compare the first lockfile diff.

## Bring a team on board

- [Adopt mise incrementally](/walkthrough.html) and [verify a new checkout](/learn/join.html).
- [Configure editors](/ide-integration.html), [coding agents](/agents.html) and [MCP](/mcp.html).
- [Lock versions](/dev-tools/mise-lock.html) for [CI](/continuous-integration.html) and [Docker](/mise-cookbook/docker.html).
- [Share tasks in a monorepo](/tasks/monorepo.html) and [check project requirements](/configuration/project-diagnostics.html).

## Set up a computer

[Plan machine setup](/bootstrap/setup.html), [manage dotfiles](/dotfiles.html)
or [activate your shell](/shell-setup.html). For tools outside the registry,
[choose a backend](/dev-tools/backends/) or [write a plugin](/plugins.html).
