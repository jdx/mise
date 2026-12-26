---
description: "Find working recipes for project tools, tasks, services, Docker, CI, coding agents and machine setup."
---

# Cookbook

<script setup>
import RecipeFilter from '/components/recipe-filter.vue'
</script>

Each recipe gives the config and commands for one kind of project or workflow.
Start from the closest one and change its versions, paths and commands to match
your project.

<RecipeFilter />

| Recipe                                                                 | What it sets up                                                                              |
| ---------------------------------------------------------------------- | -------------------------------------------------------------------------------------------- |
| [Switch version managers](/mise-cookbook/workflows.html#version-files) | Keep nvm and pyenv version files and migrate direnv exports                                  |
| [Local credentials](/mise-cookbook/workflows.html#credentials)         | Use an ignored env file for secrets                                                          |
| [Migrate Make](/mise-cookbook/workflows.html#make)                     | Move one Makefile target at a time                                                           |
| [Python with uv](/mise-cookbook/workflows.html#uv)                     | Create a virtual environment for unittest                                                    |
| [Integration tests](/mise-cookbook/services.html#databases)            | Start PostgreSQL and Redis for an npm test script                                            |
| [Git worktrees](/mise-cookbook/services.html#ports)                    | Serve each checkout on a different port                                                      |
| [Monorepo](/mise-cookbook/team.html#monorepo)                          | Run checks across two npm packages                                                           |
| [Coding agents](/mise-cookbook/team.html#agents)                       | Run Python checks in a non-interactive shell                                                 |
| [Minimal Docker image](/mise-cookbook/team.html#docker)                | Build a static Go service with a scratch runtime                                             |
| [New Mac](/mise-cookbook/team.html#mac)                                | Preview macOS bootstrap with Zsh, Node and Python                                            |
| [CI checks](/learn/ci.html)                                            | Run a shared check task in GitHub Actions                                                    |
| [Tips and tricks](/tips-and-tricks.html)                               | Short recipes for everyday commands, scripts, configuration and the shell prompt             |
| [Bazel](/mise-cookbook/bazel.html)                                     | Bazelisk, buildifier and Bazel tasks, plus direct `.bazelversion` integration                |
| [C++ and CMake](/mise-cookbook/cpp.html)                               | CMake and Ninja with cached configure/build tasks, CTest, and project diagnostics            |
| [Neovim](/mise-cookbook/neovim.html)                                   | `mise lsp`, shims on `PATH`, Treesitter script highlighting, and scoped `otter.nvim` LSP     |
| [Node.js](/mise-cookbook/nodejs.html)                                  | npm scripts as tasks, pnpm or aube, and package managers without Corepack                    |
| [Python](/mise-cookbook/python.html)                                   | A cached `requirements.txt` virtualenv, a full uv project with `[deps.uv]`, and uv scripts   |
| [Ruby on Rails](/mise-cookbook/ruby.html)                              | Ruby from `.ruby-version`, Bundler tasks or `[deps.bundler]`, and PostgreSQL/Redis daemons   |
| [Project scaffolding tasks](/mise-cookbook/presets.html)               | A global scaffolding task with `--force` guards, plus shared task templates and git includes |
| [Terraform and OpenTofu](/mise-cookbook/terraform.html)                | Subdirectory tasks with cached `init`, saved plans, `MISE_ENV` environments, and secrets     |
| [Docker](/mise-cookbook/docker.html)                                   | mise in a container image, with build-time installs                                          |

Several recipes define an install task for project packages. The experimental
[`mise deps`](/dev-tools/deps.html) can replace it and run the package manager
only when the manifest or lockfile changes, or when its outputs go missing.

For the reference behind the recipes, see [task configuration](/tasks/task-configuration.html),
[environment variables](/environments/) and [Dev tools](/dev-tools/).

## Share a recipe {#contributing}

Post the recipe in the
[cookbook discussion](https://github.com/jdx/mise/discussions/3645). Include the
prerequisites, a complete config, the command to run and the expected result.
