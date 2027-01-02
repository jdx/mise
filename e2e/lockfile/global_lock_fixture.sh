#!/usr/bin/env bash

# Serve both releases and their checksums locally so even a bump is deterministic.
export MISE_MINIMUM_RELEASE_AGE=0
mkdir "$TMPDIR/releases"
(
  cd "$TMPDIR/releases" || exit 1
  printf '2.0.0\n2.1.0\n' >versions
  while read -r version; do
    echo "$version" >"widget-$version"
  done <versions
  shasum -a 256 widget-* >checksums
)
start_http_server --dir "$TMPDIR/releases"
base="http://127.0.0.1:$HTTP_PORT"

# Use the same short name with distinct backend IDs to model a backend change.
widget_config() {
  cat <<TOML
[tool_alias.widget]
backend = "http:$1-fixture"

[tools.widget]
version = "$2"
url = "$base/widget-{{ version }}"
version_list_url = "$base/versions"
checksum_url = "$base/checksums"
TOML
}

pin_global_widget() {
  cat >"$MISE_CONFIG_DIR/mise.lock" <<TOML
lockfile_version = 5

[[tools.widget]]
version = "2.0.0"
backend = "http:global-fixture"
specifiers = ["$1"]
TOML
}

assert_global_widget() {
  local lock="cat $MISE_CONFIG_DIR/mise.lock"
  assert_contains "$lock" 'backend = "http:global-fixture"'
  assert_contains "$lock" "version = \"$1\""
  assert_contains "$lock" "$base/widget-$1"
  assert_contains "$lock" "sha256:$(shasum -a 256 "$TMPDIR/releases/widget-$1" | cut -d ' ' -f1)"
}
