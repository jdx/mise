---
description: "Choose a path through mise, from joining a team to building a development environment from scratch."
---

# Learn mise

What brought you here?

- **I cloned a repository with a `mise.toml`.** [Get the project's tools and run its tasks](/learn/join.html) without changing the team's configuration.
- **I'm switching from another tool.** [Migrate one piece at a time](/learn/migrate.html), keeping your version files and scripts.
- **I'm new to mise.** [Get setup steps for my OS, shell and languages](/learn/setup.html) and a ready-to-use `mise.toml`.

Prefer to start with code? [Download a starter project](/learn/starters.html) or take the [quick tour](/getting-started.html).

## Build a project from scratch

Build a small greeting program called Hello. You'll start with an empty folder
and end with a repository that runs the same tests locally and in CI. You need
[mise installed](/installing-mise.html), a terminal and a text editor. Shell
activation is optional. The file commands use a POSIX shell. To pick up midway, unzip a chapter download and open its `hello/` directory. The archive preserves subdirectories and includes the sample local override. Generate the lockfile on your own machine in chapter 7.

| Chapter                                         | What you'll be able to do                                |
| ----------------------------------------------- | -------------------------------------------------------- |
| [1. Run a tool](/learn/run.html)                | Try Node.js without choosing a default                   |
| [2. Choose a runtime](/learn/runtime.html)      | Record a version and write the program                   |
| [3. Load variables](/learn/env.html)            | Separate shared defaults from local values               |
| [4. Write tasks](/learn/tasks.html)             | Give the program a test suite and a single check command |
| [5. Share the project](/learn/team.html)        | Test a clean checkout                                    |
| [6. Run in CI](/learn/ci.html)                  | Run the same check on GitHub Actions                     |
| [7. Lock and upgrade](/learn/lock.html)         | Control when the runtime changes                         |
| [8. Add a second project](/learn/monorepo.html) | Run a task in a subproject                               |
| [9. Set up a machine](/learn/machine.html)      | Preview shell setup on a new computer                    |
