---
description: "Write an experimental Lua plugin that reads and writes bootstrap settings from mise.toml, such as desktop or app preferences."
socialDescription: "Write a Lua plugin that applies bootstrap settings, such as the appearance settings of a Linux desktop."
---

# Writing settings plugins <Badge type="warning" text="experimental" />

::: warning Experimental
Settings plugins are experimental. Users must set
[`experimental = true`](/configuration/settings.html#experimental) or
`MISE_EXPERIMENTAL=1` to run them. The built-in `git`, `host`, and `macos`
sections do not require `experimental`.
:::

A settings plugin applies the settings of one program or desktop, such as a
Linux distro's appearance settings, from a `[bootstrap.settings.<plugin>]`
section. The plugin reports current values and writes changed ones; mise
compares them with the config and decides what to write. Users set up a plugin
as described in the bootstrap guide to
[settings plugins](/bootstrap/settings-plugins.html).

## Layout {#layout}

A settings plugin is a Lua plugin with two hooks:

```text
mise-desk/
├── metadata.lua
├── mise.plugin.toml
└── hooks/
    ├── settings_read.lua    # report current values
    └── settings_write.lua   # write changed values
```

mise treats a directory with `metadata.lua` and both `hooks/settings_read.lua`
and `hooks/settings_write.lua` as a settings plugin. A directory that also has
`hooks/backend_install.lua` is a backend plugin instead, so keep a settings
plugin in its own repository.

Link your working copy under the name users write in the section. mise runs the
plugin only for a section that names it, so declare one with a setting that is
safe to change, and turn on
[`experimental`](/configuration/settings.html#experimental):

```toml [mise.toml]
[settings]
experimental = true

[bootstrap.settings.desk.appearance]
blur = true
```

Pick a value that differs from the current one: mise calls `SettingsWrite` only
for keys that differ, so the dry run must list a change. Then apply and check
that the value stuck. Name the plugin so other settings sections are left
alone:

```sh
mise plugins link desk ./mise-desk
mise bootstrap settings status desk
mise bootstrap settings apply --dry-run desk
mise bootstrap settings apply desk
mise bootstrap settings status --missing desk
```

## metadata.lua {#metadata-lua}

`metadata.lua` sits at the plugin root and defines the `PLUGIN` table. `name`
and `version` are required; the other metadata fields are optional:

```lua [metadata.lua]
PLUGIN = {
  name = "desk",
  version = "0.1.0",
  description = "Manage desktop appearance settings",
  homepage = "https://github.com/your-org/mise-desk",
  license = "MIT",
}
```

Keep `metadata.lua` to static assignments: mise executes it every time it loads
the plugin.

## mise.plugin.toml {#mise-plugin-toml}

`mise.plugin.toml` is optional. Its `[bootstrap-settings]` table describes the
plugin's needs; it does not decide the plugin's type, which comes from its
hooks. The table accepts the same keys as
[`[package-manager]`](/package-plugin-development.html#mise-plugin-toml) except
`supports_version_pins`:

```toml [mise.plugin.toml]
[bootstrap-settings]
requires = ["hyprctl"]  # programs the hooks run
os = ["linux"]          # platforms the plugin runs on
```

The hooks run with the same
[environment as package manager hooks](/package-plugin-development.html#hook-environment),
including the `[env]` values of the config mise loaded.

## Keys {#keys}

mise flattens the section into dotted keys. `[bootstrap.settings.desk.appearance]`
with `blur = true` becomes the key `appearance.blur` with the value `true`. A
list stays one value.

## SettingsRead {#settingsread}

`ctx.keys` holds the keys mise asks about: every declared key, except after a
write, when it holds only the keys that were written. Return the current value
of each one in `ctx.keys` you know, in `values`. Leave a key out when it is
unset.

```lua [hooks/settings_read.lua]
local file = require("file")
local json = require("json")
local NULL = json.decode("null")

local function settings_path()
  local home = os.getenv("HOME")
  if not home then
    error("HOME is not set")
  end
  return file.join_path(home, ".config", "desk", "settings.json")
end

function PLUGIN:SettingsRead(ctx)
  local path = settings_path()
  if not file.exists(path) then
    return { values = {} }
  end

  local data = json.decode(file.read(path))
  local values = {}
  for _, key in ipairs(ctx.keys) do
    local current = data[key]
    if current ~= nil and current ~= NULL then
      values[key] = current
    end
  end
  return { values = values }
end
```

mise calls this hook for status, dry runs, and before and after every write.
Keep it free of side effects and prompts.

## SettingsWrite {#settingswrite}

`ctx.changes` holds only the keys whose value differs, each a table with
`key`, `from` (`nil` when unset), and `to`. Write each one without resetting
unrelated keys. Return nothing, or `follow_up`, a list of steps the user must
take for the change to show:

```lua [hooks/settings_write.lua]
local file = require("file")
local json = require("json")

local function settings_dir()
  local home = os.getenv("HOME")
  if not home then
    error("HOME is not set")
  end
  return file.join_path(home, ".config", "desk")
end

function PLUGIN:SettingsWrite(ctx)
  local dir = settings_dir()
  local path = file.join_path(dir, "settings.json")
  file.mkdir(dir)

  local data = {}
  if file.exists(path) then
    data = json.decode(file.read(path))
  end

  for _, change in ipairs(ctx.changes) do
    data[change.key] = change.to
  end

  local encoded = json.encode(data) .. "\n"
  local tmp = path .. ".tmp"
  local handle, open_err = io.open(tmp, "w")
  if not handle then
    error("failed to open " .. tmp .. ": " .. tostring(open_err))
  end
  local ok, write_err = handle:write(encoded)
  local closed, close_err = handle:close()
  if not ok or not closed then
    pcall(file.remove, tmp)
    error("failed to write " .. path .. ": " .. tostring(write_err or close_err))
  end
  file.move(tmp, path)

  return { follow_up = { "log out and back in to apply the new theme" } }
end
```

After `SettingsWrite`, mise calls `SettingsRead` again and fails if a key still
differs, listing the `follow_up` steps in the error. mise compares numbers by
value, so `4` and `4.0` match; other values must have the same type, so `4` and
`"4"` differ. Lua 5.1 stores numbers as 64-bit floats and holds integers exactly
only up to 2^53, so mise refuses to write a larger one. When a plugin decodes
and rewrites a whole JSON file, unrelated integers in that file beyond 2^53 are
also rounded during decode and are not caught by the post-write check, which
inspects only changed keys; prefer targeted key-level commands when the target
store holds large integers.

## Rules {#rules}

- Never run `sudo`. A settings plugin changes the current user's settings.
- Change only the keys in `ctx.changes`. A key that is not declared is not a
  request to reset it.
- List every program the hooks run in `requires`.

The hooks can use the `cmd`, `json`, `file`, and other modules in the
[Plugin Lua reference](/plugin-lua-modules.html).

## Troubleshooting {#troubleshooting}

| Symptom                                                | Cause and fix                                                                                                                                                                         |
| ------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `plugin <name> is not a bootstrap settings plugin`     | The directory must contain `metadata.lua` and both `hooks/settings_read.lua` and `hooks/settings_write.lua`, and must not contain `hooks/backend_install.lua`.                        |
| Command refuses to run a settings plugin section       | Set [`experimental = true`](/configuration/settings.html#experimental) or `MISE_EXPERIMENTAL=1`.                                                                                      |
| `<plugin>: <key> is <actual> after writing <declared>` | The post-write `SettingsRead` returned a different value or type (such as `"4"` instead of `4`). Check that both hooks read and write the same backing store and preserve TOML types. |
| `<plugin> needs '<binary>', which was not found`       | A program listed in `requires` is missing from `PATH` and global `[tools]`. Install it on the host or add it to global `[tools]`.                                                     |
| Integer value rejected before `SettingsWrite` runs     | Lua 5.1 represents numbers as 64-bit floats, which lose precision above 2^53. Store larger integers as strings instead.                                                               |
| Hook fails with an unclear error                       | Run `MISE_DEBUG=1 mise bootstrap settings status <plugin>` or `MISE_DEBUG=1 mise bootstrap settings apply --dry-run <plugin>` to inspect Lua tracebacks and command output.           |

## Shipping with a distro {#system-plugins}

A distro or app can install the plugin in
[`/usr/share/mise/plugins`](/directories.html#system-plugins), so every user on
the machine can use it without installing anything. To publish it for users to
install themselves, see [publishing plugins](/plugin-publishing.html).
