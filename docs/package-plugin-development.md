---
description: "Write a Lua plugin that adds a package manager, such as VS Code extensions, to bootstrap packages."
---

# Writing package manager plugins {#package-manager-plugins}

A package manager plugin adds a manager to
[`[bootstrap.packages]`](/bootstrap/packages/) for packages that belong to
another program, such as VS Code extensions, `gh` extensions or Helm plugins.
mise asks the plugin which requested packages are installed, then hands it
batches to install, upgrade or remove. A plugin can also report which versions
are available.

The packages stay in the host program's own state, not in mise's data
directory. Users set up a plugin as described in the bootstrap guide to
[package manager plugins](/bootstrap/packages/plugins.html).

## Quick start {#layout}

A package manager plugin has this layout:

```text
mise-vscode-extensions/
├── metadata.lua
├── mise.plugin.toml
└── hooks/
    ├── package_installed.lua   # required: report what is installed
    ├── package_install.lua     # required: install a batch
    ├── package_upgrade.lua     # optional: upgrade a batch
    ├── package_outdated.lua    # optional: report available versions
    └── package_uninstall.lua   # optional: remove a batch for prune
```

`hooks/package_installed.lua` and `hooks/package_install.lua` together mark
the directory as a package manager plugin; with only one of them, it is a tool
plugin. A directory that also has `hooks/backend_install.lua` is a backend
plugin, so keep a package manager plugin in its own repository.

Users choose the manager name when they install the plugin and use it as the
prefix in `[bootstrap.packages]`. With `vscode = "..."` in `[bootstrap.plugins]`,
packages are `"vscode:ms-python.python"`. `PLUGIN.name` does not have to match,
and the name cannot be one of the built-in managers, such as `brew` or `apt`.

Link your working copy under the manager name, without a `package:` prefix, and
check status before you change anything:

```sh
mise plugins link vscode ./mise-vscode-extensions
mise bootstrap packages status
mise bootstrap packages apply --dry-run
```

## Complete example {#complete-example}

This plugin manages VS Code extensions with the `code` command on Linux and
macOS.

```lua [metadata.lua]
PLUGIN = {
    name = "vscode-extensions",
    version = "0.1.0",
    description = "Manage VS Code extensions",
}
```

```toml [mise.plugin.toml]
[package-manager]
requires = ["code"]
supports_version_pins = true
os = ["macos", "linux"]
```

```lua [hooks/package_installed.lua]
local cmd = require("cmd")

function PLUGIN:PackageInstalled(ctx)
    local installed = {}
    local output = cmd.exec("code --list-extensions --show-versions")
    for line in output:gmatch("[^\r\n]+") do
        local name, version = line:match("^(.+)@([^@]+)$")
        if name then
            installed[name:lower()] = version
        end
    end
    local results = {}
    for _, pkg in ipairs(ctx.packages) do
        local version = installed[pkg.name:lower()]
        table.insert(results, {
            name = pkg.name,
            state = version and "installed" or "missing",
            version = version,
        })
    end
    return { packages = results }
end
```

```lua [hooks/package_install.lua]
local cmd = require("cmd")

function PLUGIN:PackageInstall(ctx)
    for _, pkg in ipairs(ctx.packages) do
        local spec = pkg.version and (pkg.name .. "@" .. pkg.version) or pkg.name
        if ctx.dry_run then
            print("would install " .. spec)
        else
            cmd.exec('code --install-extension "$EXTENSION"', { env = { EXTENSION = spec } })
        end
    end
end
```

```lua [hooks/package_upgrade.lua]
local cmd = require("cmd")

function PLUGIN:PackageUpgrade(ctx)
    for _, pkg in ipairs(ctx.packages) do
        if ctx.dry_run then
            print("would upgrade " .. pkg.name)
        elseif pkg.version then
            cmd.exec('code --install-extension "$EXTENSION"', { env = { EXTENSION = pkg.name .. "@" .. pkg.version } })
        else
            -- --force updates this extension; --update-extensions would update all of them
            cmd.exec('code --install-extension "$EXTENSION" --force', { env = { EXTENSION = pkg.name } })
        end
    end
end
```

```lua [hooks/package_outdated.lua]
local cmd = require("cmd")
local http = require("http")
local json = require("json")

-- `code --install-extension` does not install pre-releases by default. It also
-- skips releases that need a newer VS Code, which this short example does not
-- check: a real plugin should compare Microsoft.VisualStudio.Code.Engine.
local function is_prerelease(version)
    for _, property in ipairs(version.properties or {}) do
        if property.key == "Microsoft.VisualStudio.Code.PreRelease" then
            return property.value == "true"
        end
    end
    return false
end

function PLUGIN:PackageOutdated(ctx)
    -- one request for all extensions; filterType 7 is the full name
    local criteria = {}
    for _, pkg in ipairs(ctx.packages) do
        table.insert(criteria, { filterType = 7, value = pkg.name })
    end
    local resp = http.request({
        method = "POST",
        url = "https://marketplace.visualstudio.com/_apis/public/gallery/extensionquery",
        headers = {
            ["Accept"] = "application/json;api-version=3.0-preview.1",
            ["Content-Type"] = "application/json",
        },
        body = json.encode({
            filters = { { criteria = criteria, pageSize = #criteria } },
            -- the latest release and pre-release of each, with their properties
            flags = 0x10010,
        }),
        timeout = 30,
    })
    if resp.status_code ~= 200 then
        error("the Marketplace answered with status " .. resp.status_code)
    end
    local available = {}
    for _, extension in ipairs(json.decode(resp.body).results[1].extensions) do
        local name = extension.publisher.publisherName .. "." .. extension.extensionName
        for _, version in ipairs(extension.versions) do
            if not is_prerelease(version) then
                available[name:lower()] = version.version
                break
            end
        end
    end
    local installed = "\n" .. cmd.exec("code --list-extensions --show-versions", { timeout = 20 }):lower() .. "\n"
    local results = {}
    for _, pkg in ipairs(ctx.packages) do
        local version = available[pkg.name:lower()]
        if pkg.version then
            -- an upgrade moves a pinned extension to its pin, and no further
            local pinned = "\n" .. (pkg.name .. "@" .. pkg.version):lower() .. "\n"
            if not installed:find(pinned, 1, true) then
                version = pkg.version
            end
        end
        table.insert(results, { name = pkg.name, available_version = version })
    end
    return { packages = results }
end
```

```lua [hooks/package_uninstall.lua]
local cmd = require("cmd")

function PLUGIN:PackageUninstall(ctx)
    for _, pkg in ipairs(ctx.packages) do
        cmd.exec('code --uninstall-extension "$EXTENSION"', { env = { EXTENSION = pkg.name } })
    end
end
```

With the plugin linked as `vscode`, this config installs two extensions:

```toml [mise.toml]
[bootstrap.packages]
"vscode:ms-python.python" = "latest"
"vscode:golang.go" = "0.40.0"
```

`mise bootstrap packages apply` calls `PackageInstalled` with both requests,
then `PackageInstall` with the ones reported missing or at another version, then
`PackageInstalled` again to record which packages mise installed.
`mise bootstrap packages upgrade` calls `PackageUpgrade` with the installed
ones. The commands pass extension names in the `EXTENSION` environment variable
rather than splicing them into the command line.

`mise bootstrap packages outdated` calls `PackageOutdated` with the installed
ones and lists those whose available version is not the installed one.

## mise.plugin.toml {#mise-plugin-toml}

The `[package-manager]` table describes the manager:

| Key                     | Default        | Value                                                                                                 |
| ----------------------- | -------------- | ----------------------------------------------------------------------------------------------------- |
| `requires`              | none           | Host programs the hooks run. mise adds its shims and global tools to `PATH` but does not install them |
| `supports_version_pins` | `false`        | Whether the manager can install a pinned version such as `"0.40.0"`                                   |
| `os`                    | every platform | Platforms the manager runs on: `macos`, `linux` or `windows`                                          |

When a program in `requires` is missing, mise reports the manager as unavailable
and tells the user to add it to `[tools]` or install it. When
`supports_version_pins` is `false`, mise skips pinned requests with a warning.

## Hook environment {#hook-environment}

Package manager hooks run with your environment and the `[env]` values of the
config mise loaded, including variables it unsets. When you select environments
with `-E` or `MISE_ENV`, hooks get `MISE_ENV`, so a `mise` that a hook starts
selects the same ones.

`PATH` is the process `PATH` plus mise's shims and the tools in the global
config. It does not get the project's tools or `_.path` entries. `[env]`
directives with `tools = true` are not applied, because the tools they need may
not be installed yet.

### Look up project tools {#project-tools}

Package manager and settings hooks can look up a configured tool without
running a second mise process or adding the tool to `PATH`.

```lua
local tools = require("mise.tools")
for _, tool in ipairs(tools.versions("artifact")) do
    if tool.install_path then
        print(tool.version, tool.install_path)
    end
end
```

Pass the name in `[tools]`, including an alias defined in `[tool_alias]`.
Each call returns a fresh list of active versions for this platform in
configuration order. An unknown name returns an empty list. The lookup uses
local resolution and the lockfile without installing tools or listing remote
versions. A resolution error raises a Lua error.

- `requested_version` is the version request, such as `"20"`.
- `version` is the resolved version from an installation, a lockfile pin or
  a request that names a release. For an unresolved request it is `nil`.
  For example, with `node = "20"` and no matching installation or pin, a
  cached list of available Node releases does not select a version for the hook.
- `installed` tells you whether mise considers the version installed.
- `install_path` is the installation directory. Missing versions and
  `system` requests have no installation directory from mise.

## Hooks {#hooks}

| Hook               | File                          | Required | mise calls it                                                         |
| ------------------ | ----------------------------- | -------- | --------------------------------------------------------------------- |
| `PackageInstalled` | `hooks/package_installed.lua` | yes      | to read the state of every request, before and after each action      |
| `PackageInstall`   | `hooks/package_install.lua`   | yes      | to install missing packages and packages at another version           |
| `PackageUpgrade`   | `hooks/package_upgrade.lua`   | no       | for `mise bootstrap packages upgrade`; falls back to `PackageInstall` |
| `PackageUninstall` | `hooks/package_uninstall.lua` | no       | for `mise bootstrap packages prune --manager <name>`                  |
| `PackageOutdated`  | `hooks/package_outdated.lua`  | no       | for `mise bootstrap packages outdated`                                |

Each request in `ctx.packages` is a table with `name` and `version`. A hook
fails the whole batch by raising an error with `error()`. mise does not call an
action hook when its batch is empty. Hooks can use the `cmd`, `json`, `file` and
other modules in the [Plugin Lua reference](/plugin-lua-modules.html); see the
[command module](/plugin-lua-modules.html#command-module) for running the host
program. `print()` writes a `mise [vscode] ...` line.

### PackageInstalled {#packageinstalled}

| `ctx` field | Value                                                                              |
| ----------- | ---------------------------------------------------------------------------------- |
| `packages`  | Every request in this run; `version` is the requested pin, or `nil` for `"latest"` |

Return `{ packages = { ... } }` with one entry for every request:

| Field     | Value                                           |
| --------- | ----------------------------------------------- |
| `name`    | The request's `name`                            |
| `state`   | `"installed"` or `"missing"`                    |
| `version` | The installed version, for an installed package |

The requests are the merged `[bootstrap.packages]` declarations, or the subset
named on the command line. mise compares a pinned request's `version` with the
installed version using exact string equality, and treats a mismatch as a
package to install. A missing entry or any other `state` is an error.

This hook drives status, previews and every action, so keep it fast and follow
the [rules](#hard-contracts). A wrong answer causes needless installs or hides
missing packages.

### PackageInstall {#packageinstall}

| `ctx` field | Value                                                                                            |
| ----------- | ------------------------------------------------------------------------------------------------ |
| `packages`  | Requests that `PackageInstalled` reported missing or at another version                          |
| `dry_run`   | `true` for `--dry-run`: print what you would do and change nothing                               |
| `update`    | `true` for `--update` and for every upgrade: refresh the manager's metadata first, if it has any |

Return nothing or a table. Install each request, at `version` when it is set.

### PackageUpgrade {#packageupgrade}

`PackageUpgrade` receives the same `ctx` as `PackageInstall`, with `ctx.update`
always `true`: `mise bootstrap packages upgrade` refreshes metadata before it
upgrades and has no `--update` flag. `ctx.packages` holds the requests that
`PackageInstalled` reported installed, including ones that are already current,
so the hook can skip them. Missing packages are left out;
`mise bootstrap packages upgrade` tells the user to run `apply` for them. Upgrade only the packages in `ctx.packages`: `code --update-extensions`, for
example, updates every extension. Without this hook, mise calls
`PackageInstall` with the same `ctx`.

### PackageUninstall {#packageuninstall}

| `ctx` field | Value                                                      |
| ----------- | ---------------------------------------------------------- |
| `packages`  | The packages to remove; `version` is the installed version |

mise sends `PackageUninstall` only packages it installed itself: one that
`PackageInstalled` reported missing before `PackageInstall` and installed after.
Packages that were already present, and packages still declared in the current
config or in another trusted config mise tracks, are never sent. Dry runs never
call this hook. After the hook returns or fails, mise calls `PackageInstalled`
again and keeps track of anything still installed.

mise keeps its record of what it installed in its state directory, by manager
name, so the record survives removing and reinstalling the plugin, and prune
works even after the last declaration for the manager is gone. After the user
confirms a prune, mise reloads the config and drops any package that has become
declared; it never adds a package the user did not confirm.

### PackageOutdated {#packageoutdated}

`mise bootstrap packages outdated` calls this hook to find out which version an
upgrade would install. It is optional: without it, the plugin's packages are
listed as `unknown`.

| `ctx` field | Value                                                                                                            |
| ----------- | ---------------------------------------------------------------------------------------------------------------- |
| `packages`  | The requests that `PackageInstalled` reported installed; `version` is the requested pin, or `nil` for `"latest"` |

Return `{ packages = { ... } }` with an entry for every package you know the
answer for, also when it is up to date:

| Field               | Value                                                                              |
| ------------------- | ---------------------------------------------------------------------------------- |
| `name`              | The request's `name`                                                               |
| `available_version` | The version `mise bootstrap packages upgrade` would install, as a string, or `nil` |

```lua
return { packages = {
    { name = "golang.go", available_version = "0.41.0" },
} }
```

mise never orders versions. It compares `available_version` with the `version`
from `PackageInstalled` using exact string equality, and any difference is an
update, also when the available version looks older. So return exactly what
`PackageInstalled` would report after an upgrade: the same spelling, and not a
newer release that the host program would refuse.

| The hook                                        | `mise bootstrap packages outdated` lists                   |
| ----------------------------------------------- | ---------------------------------------------------------- |
| returns the installed version                   | `current`, only in the JSON output                         |
| returns another version                         | `outdated`                                                 |
| leaves a package out, or returns no version     | `unknown` for that package                                 |
| returns a package that is not in `ctx.packages` | nothing for it                                             |
| raises an error or returns something else       | `error` for all of the plugin's packages, with the message |
| takes too long                                  | `error` for all of the plugin's packages                   |

Other managers are listed in every case.

For a request with a `version`, return that version if an upgrade would move the
package to it. Otherwise return the newest version on offer: mise lists the
package as `held`, with the version that the pin keeps back.

The hook must only read. It runs in a command that promises to change nothing,
so don't install or upgrade anything, prompt, or refresh an index that the host
program's installs read. mise does not check this. `PackageInstalled` and this
hook share one minute per manager. Look packages up in one request where you
can, and pass a [`timeout`](/plugin-lua-modules.html#command-module) to slow
commands: a command without one can keep running after mise has given up.

## Rules {#hard-contracts}

- Never run `sudo` in any hook. mise never elevates for package manager
  plugins.
- Treat versions as opaque strings and compare them with `==`; never parse or
  sort them.
- Keep `PackageInstalled` and `PackageOutdated` free of side effects and prompts.
- Never treat a package's absence from a batch as a request to remove it. A
  command can target a subset, and removing the last declaration for a manager
  sends no batch at all.
- Make `PackageUninstall` remove only the packages it is given, never every
  package the manager considers unused.
- List every host program the hooks run in `requires`.
- Use the same host profile or scope in every hook, so that `PackageInstalled`
  reports on the packages the action hooks change.

## Testing {#testing}

Test against a throwaway profile of the host program, or a fake command on
`PATH` that records its arguments, before you change real packages. Cover an
empty config, missing and installed packages, a pinned version that differs, a
failing action and a request for a subset on the command line. Check that
`mise bootstrap packages status` and `mise bootstrap packages outdated` change nothing, that each action touches only
`ctx.packages`, and that `--dry-run` changes nothing. Test
`mise bootstrap packages prune --manager vscode --dry-run` and a real prune
separately.

See [Publishing plugins](/plugin-publishing.html#testing-before-publication) for
an isolated test setup.
