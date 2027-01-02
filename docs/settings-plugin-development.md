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
Use [`require("mise.tools").versions(name)`](/package-plugin-development.html#project-tools)
to read a configured tool's versions and installation directories.

## Keys {#keys}

mise flattens the section into dotted keys. `[bootstrap.settings.desk.appearance]`
with `blur = true` becomes the key `appearance.blur` with the value `true`. A
list stays one value.

## SettingsRead {#settingsread}

`ctx.keys` holds the keys mise asks about: every declared key, except after a
write, when it holds only the keys that were written. Return the current value
of each one in `ctx.keys` you know, in `values`. Leave a key out when it is
unset.

`ctx.declared` holds the value of every key the config declares in the plugin's
section, so a value can say what to read, and keys can depend on each other. See
[the declared section](#declared).

For example, this section lets users pick the names of the keys:

```toml [mise.toml]
[bootstrap.settings.android-config.off]
Gmail = "com.google.android.gm"
"Android Auto" = "com.google.android.projection.gearhead"
```

`SettingsRead` gets `ctx.declared["off.Gmail"] = "com.google.android.gm"`. It
returns that same string for `off.Gmail` when the app is off, and something else,
such as `""`, when it is on, so that mise calls `SettingsWrite`.

```lua [hooks/settings_read.lua]
local cmd = require("cmd")
local json = require("json")
local NULL = json.decode("null")

local KEYS = {
  ["appearance.blur"] = { option = "decoration:blur:enabled", as_bool = true },
  ["appearance.blur_strength"] = { option = "decoration:blur:size" },
}

function PLUGIN:SettingsRead(ctx)
  local values = {}
  for _, key in ipairs(ctx.keys) do
    local spec = KEYS[key]
    if spec then
      local out = cmd.exec('hyprctl -j getoption "$OPT"', {
        env = { OPT = spec.option },
      })
      local decoded = json.decode(out)
      local raw = decoded.bool
      if raw == nil or raw == NULL then
        raw = decoded.int
      end
      if raw ~= nil and raw ~= NULL then
        if type(raw) == "boolean" then
          values[key] = raw
        elseif spec.as_bool then
          values[key] = raw ~= 0
        else
          values[key] = raw
        end
      end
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
take for the change to show. `ctx.declared` holds the
[whole section](#declared), including the keys that don't change. This example
uses `hyprctl keyword`, which applies to Hyprland's legacy `hyprland.conf`
configuration:

```lua [hooks/settings_write.lua]
local cmd = require("cmd")

local FOLLOW_UP = "add the values to hyprland.conf to persist across restarts"
local KEYS = {
  ["appearance.blur"] = {
    option = "decoration:blur:enabled",
    format = function(v)
      if type(v) ~= "boolean" then
        error("appearance.blur must be a boolean")
      end
      return v and "true" or "false"
    end,
  },
  ["appearance.blur_strength"] = {
    option = "decoration:blur:size",
    format = function(v)
      if type(v) ~= "number" or math.abs(v) == math.huge or math.floor(v) ~= v then
        error("appearance.blur_strength must be an integer")
      end
      return string.format("%d", v)
    end,
  },
}

function PLUGIN:SettingsWrite(ctx)
  -- Validate every change before mutating any setting.
  local pending = {}
  for _, change in ipairs(ctx.changes) do
    local spec = KEYS[change.key]
    if not spec then
      error("unknown setting: " .. change.key)
    end
    table.insert(pending, { option = spec.option, value = spec.format(change.to) })
  end

  local wrote = false
  for _, item in ipairs(pending) do
    local ok, err = pcall(cmd.exec, 'hyprctl keyword "$OPT" "$VAL"', {
      env = { OPT = item.option, VAL = item.value },
    })
    if not ok then
      if wrote then
        error(tostring(err) .. " (earlier changes applied; " .. FOLLOW_UP .. ")")
      end
      error(err)
    end
    wrote = true
  end

  return { follow_up = { FOLLOW_UP } }
end
```

After `SettingsWrite`, mise calls `SettingsRead` again and fails if a key still
differs, listing the `follow_up` steps in the error. mise compares numbers by
value, so `4` and `4.0` match; other values must have the same type, so `4` and
`"4"` differ. Lua 5.1 stores numbers as 64-bit floats and holds integers exactly
only up to 2^53, so mise refuses to write a larger one. Prefer targeted
key-level commands over decoding and rewriting whole configuration files, which
can lose file permissions, race under concurrent runs, or round unrelated
integers beyond 2^53.

## The declared section {#declared}

Both hooks get `ctx.declared`, a table from each dotted key that the config
declares in the plugin's section to its value. Use it when the keys depend on
each other. In this section, the folder of a profile depends on `root` and on
the profile's name:

```toml [mise.toml]
[bootstrap.settings.profiles]
root = "~/Profiles"

[bootstrap.settings.profiles.profile.music]
name = "Music"
color = "maroon"
```

When only the color changes, `ctx.changes` holds just `profile.music.color`, and
the other values come from `ctx.declared`:

```lua [hooks/settings_write.lua]
local file = require("file")

function PLUGIN:SettingsWrite(ctx)
  for _, change in ipairs(ctx.changes) do
    local id = change.key:match("^profile%.(.+)%.color$")
    if not id then
      error("cannot change " .. change.key)
    end
    local name = ctx.declared["profile." .. id .. ".name"]
    local dir = file.join_path(ctx.declared["root"], name)
    -- write change.to as the color of the profile in dir
  end
end
```

- It always holds the whole section, merged from all config files. That includes
  the `SettingsRead` after a write, where `ctx.keys` holds only the written keys.
  `mise bootstrap settings apply <plugin>` selects whole sections, so it doesn't
  narrow `ctx.declared` either.
- A key whose value holds an integer beyond 2^53 is left out, since Lua would
  round it. It doesn't stop mise from writing other keys as long as
  `SettingsRead` returns its declared value. If it differs, mise refuses to write
  any key of the section. If a hook needs a key that is missing, raise an error
  that names it.
- `SettingsRead` may return values for keys that are not in `ctx.keys`. mise
  ignores them, so looping over `ctx.declared` works too, but reads more than
  needed after a write.
- Older mise versions don't set `ctx.declared` in `SettingsWrite`. In the
  `SettingsRead` after a write, they limit it to the keys in `ctx.keys`, or don't
  set it at all.

## Rules {#rules}

- Never run `sudo`. A settings plugin changes the current user's settings.
- Change only the keys in `ctx.changes`. The rest of `ctx.declared` is only there
  to help write them, and a key that is not declared is not a request to reset
  it.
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
