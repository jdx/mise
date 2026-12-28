---
description: "Use [tool_alias] to point a tool name at a different backend or give a version request a stable name."
---

# Tool aliases

Use `[tool_alias]` to point a tool name at a different backend or to give a
version request a name. Put shared aliases in the project's `mise.toml`, so
teammates get the alias along with the tool declaration, and personal ones in
`~/.config/mise/config.toml`.

Two other things in mise are called aliases. Registry aliases, such as `rg`
for `ripgrep`, are alternate names built into the [registry](/registry.html);
you do not define them. For command shortcuts such as `alias ll='ls -la'`, see
[Shell aliases](/shell-aliases.html).

::: warning Deprecated key
`[alias]` is a deprecated name for `[tool_alias]`. mise still reads it and
prints a warning.
:::

## Backend aliases {#aliased-backends}

A backend alias changes where mise gets a tool. For example, keep mise's
built-in Node.js even if someone has installed a `node` plugin, which would
otherwise take precedence:

```toml [mise.toml]
[tool_alias]
node = "core:node"

[tools]
node = "24"
```

Check the result with `mise tool node`, then run `mise install`. See
[how backend selection works](/dev-tools/backends/#how-backend-selection-works)
when an installed plugin or an environment variable picks a different source
than you expect.

Aliases can also install separate release assets from one GitHub repository
as separate tools:

```toml [mise.toml]
[tool_alias]
dhall-json = "github:dhall-lang/dhall-haskell"
dhall-lsp = "github:dhall-lang/dhall-haskell"

[tools]
dhall-json = { version = "v1.42.2", matching = "dhall-json" }
dhall-lsp = { version = "latest", matching = "dhall-lsp-server" }
```

Each alias has its own version request and
[GitHub asset filter](/dev-tools/backends/github.html#matching), which helps
with repositories that release several tools independently.

## Describe an alias {#metadata}

Write the alias as a table to say what the [registry](/registry.html) says about its own
tools:

```toml [mise.toml]
[tool_alias.deploy]
backend = "github:acme/deploy"
description = "Deploys acme services"
url = "https://wiki.acme.example/deploy"
os = ["linux", "macos/arm64"]

[tools]
deploy = "latest"
```

| Key           | Meaning                                                                                          |
| ------------- | ------------------------------------------------------------------------------------------------ |
| `description` | What the tool is. `mise tool` and `mise search` show it.                                         |
| `url`         | Its homepage or repository, shown in the same places.                                            |
| `os`          | Where the tool is available: an OS, an `os/arch` pair, or a list. mise skips the tool elsewhere. |

Each key also works without a `backend`, where it replaces what the registry says about the
tool. For example, the registry lists `fish` for Linux and macOS only; this makes mise try it
on Android too:

```toml [mise.toml]
[tool_alias.fish]
os = ["linux", "macos", "android"]
```

The registry's own `os` list does not apply to an alias that names a backend, such as
`fish = "aqua:fish-shell/fish-shell"`, because it describes the backends in the registry
entry. An alias for another registry tool, such as `myfish = "fish"`, has the limit of that
tool. To limit one project's use of a tool rather than the alias, set
[`os` on the tool](/dev-tools/tool-options.html#os-specific-tools).

When several configs define the same alias, the closest one wins key by key, except that a
config that sets `backend` does not take `description`, `url` or `os` from the others: they
describe the tool that the other backend installs.

## Version aliases {#aliased-versions}

A version alias gives a name to a version request. This keeps a team's Node.js
release series in one place:

```toml [mise.toml]
[tool_alias.node.versions]
project-lts = "24"

[tools]
node = "project-lts"
```

`project-lts` resolves as the request `24`, so it selects a 24.x release, not
an exact patch version; use [mise.lock](/dev-tools/mise-lock.html) to record
the resolved version. Changing the alias changes the request for every
declaration that uses it.

Some backends provide aliases of their own, such as Node.js `lts` and
`lts-jod`, and Java `lts`. You do not need to redefine them. Legacy asdf
plugins provide theirs through a `bin/list-aliases` script that prints one
alias and version per line.

## Manage aliases from the command line {#manage-aliases}

[`mise tool-alias ls`](/cli/tool-alias/ls.html) lists aliases, including the
ones backends provide:

```sh
mise tool-alias ls node
```

```text
node  lts          26
node  lts-argon    4
node  lts-boron    6
...
```

[`mise tool-alias set`](/cli/tool-alias/set.html) and
[`mise tool-alias unset`](/cli/tool-alias/unset.html) edit your global config.
Edit `mise.toml` directly for project aliases.

```sh
mise tool-alias set node project-lts 24  # version alias
mise tool-alias set mytool github:owner/repo  # backend alias
mise tool-alias unset node project-lts
```

## Templates {#templates}

Version alias values support [templates](/templates.html). For example, read the
release series from an environment variable, with a default:

```toml [mise.toml]
[tool_alias.node.versions]
project-lts = "{{ env.PROJECT_NODE_VERSION | default(value='24') }}"
```

Set `PROJECT_NODE_VERSION` before running mise. Do not compute a tool's
version by running that same tool from its alias template: mise may resolve
the version before the tool is installed, or re-enter itself through a shim.
