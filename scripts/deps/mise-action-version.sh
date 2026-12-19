#!/usr/bin/env bash
# The `[deps.mise-action-version.upgrade]` provider in mise.toml: moves the
# mise release that the docs jobs install with jdx/mise-action (its `version:`
# input) to the latest release. Runs in a copy of the workflow file.
set -euo pipefail

file=.github/workflows/docs-impl.yml
latest=$(curl -fsSL --retry 3 https://mise.jdx.dev/VERSION)
latest=${latest#v}
if ! [[ $latest =~ ^[0-9]{4}\.[0-9]+\.[0-9]+$ ]]; then
	echo "unexpected mise version: $latest" >&2
	exit 1
fi
# Only ever move a pin forward.
pins=$(sed -nE 's/^          version: ([0-9]{4}\.[0-9]+\.[0-9]+)\r?$/\1/p' "$file" | sort -u)
for pin in $pins; do
	newest=$(printf '%s\n%s\n' "$pin" "$latest" | sort -V | tail -1)
	if [ "$pin" != "$latest" ] && [ "$newest" = "$latest" ]; then
		sed -i.bak -E "s/^(          version: )${pin//./\\.}(\r?)$/\1${latest}\2/" "$file"
		rm -f "$file.bak"
	fi
done
