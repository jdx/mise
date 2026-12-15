#!/usr/bin/env bash
# Unit tests for scripts/registry-add-bins.sh.
#
# publish-s3.sh runs that script on every file of the published floating
# registry, and e2e/cli/test_registry_floating only sees the result after a
# release has uploaded it. Run it on small fixtures instead, parse each result
# as TOML, and check that bins is a top-level key and nothing else changed.
set -euo pipefail

cd "$(dirname "$0")/.."
script=scripts/registry-add-bins.sh

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# tomllib needs Python 3.11; use a mise-installed one where the system's is older.
python=(python3)
if ! python3 -I -c 'import tomllib' 2>/dev/null; then
	python=(mise x python@3.13 -- python3)
fi

failures=0
checks=0

# run_case <name> <bins> <expected top-level bins as JSON> <<< fixture on stdin
run_case() {
	local name=$1 bins=$2 want=$3 file="$tmp/$1.toml" out
	cat >"$file"
	cp "$file" "$file.orig"
	checks=$((checks + 1))
	"$script" "$file" "$bins"
	if out=$("${python[@]}" -I - "$file.orig" "$file" "$want" 2>&1 <<'PY'
import json, sys, tomllib

orig_path, new_path, want = sys.argv[1], sys.argv[2], json.loads(sys.argv[3])
with open(orig_path, "rb") as f:
    orig = tomllib.load(f)
with open(new_path, "rb") as f:
    new = tomllib.load(f)
if new.get("bins") != want:
    sys.exit(f"top-level bins is {new.get('bins')!r}, want {want!r}")
rest = {k: v for k, v in new.items() if k != "bins"}
orig_rest = {k: v for k, v in orig.items() if k != "bins"}
if rest != orig_rest:
    sys.exit(f"other values changed:\n  before {orig_rest!r}\n  after  {rest!r}")
PY
	); then
		echo "ok       $name"
	else
		echo "FAILED   $name: $out"
		echo "--- $file:"
		cat "$file"
		failures=$((failures + 1))
	fi
}

run_case before-completions '["act"]' '["act"]' <<'EOF'
backends = ["aqua:nektos/act"]
description = "Run your GitHub Actions locally"
test = { cmd = "act --version", expected = "act version {{version}}" }

[completions]
act = "act completion {shell}"
EOF

run_case no-tables '["jq"]' '["jq"]' <<'EOF'
backends = ["aqua:jqlang/jq"]
description = "Command-line JSON processor"
EOF

run_case no-trailing-newline '["jq"]' '["jq"]' < <(printf 'backends = ["aqua:jqlang/jq"]')

run_case before-array-of-tables '["tool", "tool-helper"]' '["tool", "tool-helper"]' <<'EOF'
# leading comment
description = "Tool"

[[backends]]
full = "aqua:owner/tool"

[backends.options]
bins = ["only-for-this-backend"]

[[backends]]
full = "github:owner/tool"
EOF

run_case multiline-array-with-bracket-element '["x"]' '["x"]' <<'EOF'
description = "Tool"
aliases = [
  ["a", "b"],
]

[completions]
x = "x completions {shell}"
EOF

run_case keeps-existing-bins '["generated"]' '["explicit"]' <<'EOF'
backends = ["aqua:owner/tool"]
bins = ["explicit"]

[completions]
explicit = "explicit completion {shell}"
EOF

checks=$((checks + 1))
if cmp -s "$tmp/keeps-existing-bins.toml" "$tmp/keeps-existing-bins.toml.orig"; then
	echo "ok       keeps-existing-bins is unchanged byte for byte"
else
	echo "FAILED   keeps-existing-bins was rewritten"
	failures=$((failures + 1))
fi

echo "$((checks - failures))/$checks passed"
[ "$failures" -eq 0 ]
