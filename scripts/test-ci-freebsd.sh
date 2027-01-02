#!/usr/bin/env bash
# Keep the classifier inline so it never needs to execute a checked-out script.
set -euo pipefail
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
awk '
  /^        id: capacity$/ { capacity = 1 }
  capacity && /^        run: [|]$/ { body = 1; next }
  body && /^        [^ ]|^$/ { exit }
  body { print }
' .github/workflows/test-impl.yml >"$work/classify"

export GITHUB_OUTPUT="$work/output" GITHUB_STEP_SUMMARY="$work/summary"
export GITHUB_EVENT_NAME=pull_request GITHUB_REPOSITORY=jdx/mise HEAD_REPO=jdx/mise
export GITHUB_BASE_REF=main GITHUB_HEAD_REF=fix/example STARTED=1800000000
date() {
	if [[ $1 == +%s ]]; then echo 1800000000; else command date "$@"; fi
}
export -f date

check() {
	: >"$GITHUB_OUTPUT"
	: >"$GITHUB_STEP_SUMMARY"
	env "${@:2}" bash -e "$work/classify"
	if [[ $1 == pause ]]; then
		grep -qx 'skip-freebsd=true' "$GITHUB_OUTPUT"
		grep -q 'check-freebsd.*UTC' "$GITHUB_STEP_SUMMARY"
	else
		[[ ! -s $GITHUB_OUTPUT && ! -s $GITHUB_STEP_SUMMARY ]]
	fi
}
check pause
check pause STARTED=1799996401
for stamp in '' off 1799996400 1800000001 1800000000x '1+1'; do
	check run STARTED="$stamp"
done
for event in push workflow_dispatch workflow_call pull_request_target; do
	check run GITHUB_EVENT_NAME="$event"
done
for branch in main mise release release/1; do
	check run GITHUB_HEAD_REF="$branch"
done
check run HEAD_REPO=fork/mise
check run GITHUB_BASE_REF=release/1

# Give the task only the stub, even on a machine with an authenticated gh.
printf '%s\n' '#!/bin/sh' 'echo "$*"' >"$work/gh"
chmod +x "$work/gh"
args='variable set MISE_CI_CAPACITY_STARTED --repo github.com/jdx/mise --body'
[[ $(PATH="$work" usage_action=pause "$BASH" xtasks/ci-freebsd) == "$args 1800000000" ]]
[[ $(PATH="$work" usage_action=resume "$BASH" xtasks/ci-freebsd) == "$args off" ]]
