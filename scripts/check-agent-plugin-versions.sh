#!/usr/bin/env bash
# Fails when a coding agent plugin changed since <base> and its version did not
# go up. Agents offer an update only for a higher version, so a change without
# one never reaches the people who installed the plugin.
set -euo pipefail

base=${1:?"usage: check-agent-plugin-versions.sh <base-commit>"}
cd "$(git rev-parse --show-toplevel)"

manifests=(
	packaging/agents/mise/plugin.json
	packaging/claude-code/mise/.claude-plugin/plugin.json
)

# Prints the version in a manifest, which has to be three plain numbers.
version_at() {
	git show "$1:$2" | jq -er '.version | select(test("^[0-9]+\\.[0-9]+\\.[0-9]+$"))'
}

failed=0
for manifest in "${manifests[@]}"; do
	dir=${manifest%/plugin.json}
	dir=${dir%/.claude-plugin}

	# The README is for people browsing the repository; no agent loads it.
	changed=$(git diff --name-only --no-renames "$base" HEAD -- "$dir" ":(exclude)$dir/README.md")
	if [[ -z $changed ]]; then
		continue
	fi

	if ! new=$(version_at HEAD "$manifest"); then
		echo "::error file=$manifest::$manifest needs a version like 1.2.3"
		failed=1
		continue
	fi
	# A plugin that is new in this change has nothing to compare with.
	if [[ -z $(git ls-tree "$base" -- "$manifest") ]]; then
		continue
	fi
	old=$(version_at "$base" "$manifest")

	if [[ $new == "$old" || $(printf '%s\n' "$old" "$new" | sort -V | tail -n1) != "$new" ]]; then
		echo "::error file=$manifest::$dir changed, so raise \"version\" in $manifest above $old (it is $new)"
		echo "Changed files:"
		echo "$changed"
		failed=1
	fi
done
exit "$failed"
