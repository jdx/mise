#!/usr/bin/env bash
# shellcheck shell=bash

# A monorepo whose projects give the tool `kit` different backends. Sourced by the
# test_install_monorepo_tool_alias* tests; leaves the test in the monorepo root.

export MISE_EXPERIMENTAL=1
# installs are kept apart by backend
export MISE_INSTALL_LAYOUT=identity

# A backend whose tool `kit` prints the backend's name, the version and the
# option `flavor`.
backend_plugin() {
  local name="$1"
  mkdir -p "$name/hooks"
  cat >"$name/metadata.lua" <<LUA
PLUGIN = { name = "$name", version = "0.1.0", homepage = "https://example.com", license = "MIT", description = "test" }
LUA
  cat >"$name/hooks/backend_list_versions.lua" <<'LUA'
function PLUGIN:BackendListVersions(ctx)
  return { versions = { "1.0.0", "2.0.0" } }
end
LUA
  cat >"$name/hooks/backend_exec_env.lua" <<'LUA'
function PLUGIN:BackendExecEnv(ctx)
  return { env_vars = { { key = "PATH", value = ctx.install_path .. "/bin" } } }
end
LUA
  cat >"$name/hooks/backend_install.lua" <<LUA
function PLUGIN:BackendInstall(ctx)
  local bin = ctx.install_path .. "/bin"
  local flavor = ctx.options and ctx.options.flavor
  os.execute("mkdir -p '" .. bin .. "'")
  local f = assert(io.open(bin .. "/kit", "w"))
  f:write("#!/bin/sh\\necho $name " .. ctx.version .. (flavor and " " .. flavor or "") .. "\\n")
  f:close()
  os.execute("chmod +x '" .. bin .. "/kit'")
  return {}
end
LUA
}
for name in one two three; do
  backend_plugin "$name"
done
mise plugins link one "$PWD/one"
mise plugins link two "$PWD/two"
# `three` is a plugin that only a project's config names
git -C three init -q
git -C three add -A
git -C three -c user.name=test -c user.email=test@example.com commit -qm init
export THREE="file://$PWD/three"

reset_installs() {
  rm -rf "$MISE_DATA_DIR/installs" "$MISE_CACHE_DIR"
}

# Both projects run the tool their own config names, and nothing is left to install.
assert_kits() {
  assert "cd packages/a && MISE_OFFLINE=1 mise x -- kit" "$1"
  assert "cd packages/b && MISE_OFFLINE=1 mise x -- kit" "$2"
  assert_not_contains "cd packages/a && mise ls kit" "missing"
  assert_not_contains "cd packages/b && mise ls kit" "missing"
  assert_succeed "mise install --monorepo --dry-run-code"
  assert_contains "mise install --monorepo 2>&1" "all tools are installed"
}

mkdir -p repo/packages/{a,b}
cd repo || exit 1
cat >mise.toml <<'TOML'
monorepo_root = true

[monorepo]
config_roots = ["packages/*"]

[tool_alias]
kit = "one:kit"
TOML
cp mise.toml ../root.toml
printf '[tools]\nkit = "1.0.0"\n' >packages/a/mise.toml
printf '[tools]\nkit = "1.0.0"\n\n[tool_alias]\nkit = "two:kit"\n' >packages/b/mise.toml
