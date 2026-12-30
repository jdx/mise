#!/usr/bin/env bash
set -euo pipefail

check="$(cd "$(dirname "$0")" && pwd)/check-agent-plugin-versions.sh"
repo=$(mktemp -d)
trap 'rm -rf "$repo"' EXIT
cd "$repo"

export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.com
export GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.com

shared=packaging/agents/mise
claude=packaging/claude-code/mise

set_version() {
	echo "{\"version\": \"$2\"}" >"$1"
}

git init -q
mkdir -p "$shared/skills" "$claude/.claude-plugin" "$claude/hooks"
set_version "$shared/plugin.json" 1.0.0
set_version "$claude/.claude-plugin/plugin.json" 1.9.0
touch "$shared/README.md" "$shared/skills/SKILL.md" "$claude/hooks/start.sh"
git add .
git commit -qm base
base=$(git rev-parse HEAD)

# expect <pass|fail> <description>: commits the edits made since the last call,
# checks them against the base, then goes back to the base. Set $released to check
# the version against another commit.
expect() {
	local result=pass output
	git add .
	git commit -qm change --allow-empty
	output=$("$check" "$base" ${released:+"$released"} 2>&1) || result=fail
	if [[ $result != "$1" ]]; then
		echo "FAIL: $2: expected $1, got $result" >&2
		echo "$output" >&2
		exit 1
	fi
	# A failure has to come from the check, not from a broken command in it.
	if [[ $result == fail && $output != *"::error file="* ]]; then
		echo "FAIL: $2: no error was reported" >&2
		echo "$output" >&2
		exit 1
	fi
	echo "ok: $2"
	git reset -q --hard "$base"
}

echo change >other
expect pass "a change outside the plugins"

echo change >"$shared/README.md"
expect pass "a README change"

echo change >"$shared/skills/SKILL.md"
expect fail "a skill change without a new version"

echo change >"$claude/hooks/start.sh"
expect fail "a hook change without a new version"

git rm -q "$claude/hooks/start.sh"
expect fail "a deleted file without a new version"

echo change >"$claude/hooks/start.sh"
set_version "$shared/plugin.json" 1.0.1
expect fail "a new version of the other plugin"

echo change >"$claude/hooks/start.sh"
set_version "$claude/.claude-plugin/plugin.json" 1.10.0
expect pass "a higher version, compared by number"

set_version "$claude/.claude-plugin/plugin.json" 1.8.0
expect fail "a lower version"

set_version "$shared/plugin.json" next
expect fail "a version that is not three numbers"

set_version "$shared/plugin.json" 1.0.00
expect fail "the same version with a leading zero"

# Another pull request took 1.0.1 after this one's merge commit was made.
set_version "$shared/plugin.json" 1.0.1
git commit -qam "other pull request"
released=$(git rev-parse HEAD)
git reset -q --hard "$base"

echo change >"$shared/skills/SKILL.md"
set_version "$shared/plugin.json" 1.0.1
expect fail "a version the base branch has taken since"

echo change >"$shared/skills/SKILL.md"
set_version "$shared/plugin.json" 1.0.2
expect pass "a version above the current base branch"

echo change >other
expect pass "no plugin change while the base branch moved on"
