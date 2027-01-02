#!/usr/bin/env bash
# Start release-windows.yml for a ref and wait until it has succeeded.
#   release-windows-run.sh <ref> <commit> <request id>
# Used by release.yml, which then downloads the files of that run.
set -euo pipefail

repo="${GITHUB_REPOSITORY:?}"
ref="$1" commit="$2" request="$3"
# Without an exhausted quota, give up after about 10 minutes.
export GH_API_RETRY_SECONDS="${GH_API_RETRY_SECONDS:-40}"
# shellcheck source=scripts/gh-api-retry.sh
source "$(dirname "${BASH_SOURCE[0]}")/gh-api-retry.sh"

fail() {
	echo "::error::$1" >&2
	exit 1
}

# The run of this request, if GitHub lists one.
find_run() {
	gh_api "repos/$repo/actions/workflows/release-windows.yml/runs?event=workflow_dispatch&head_sha=$commit&per_page=50" \
		--jq "[.workflow_runs[] | select(.display_title == \"release-windows $request\")][0].html_url // empty"
}

start() {
	local attempt found
	for attempt in 1 2 3 4 5; do
		if gh workflow run release-windows.yml --repo "$repo" --ref "$ref" -f "request_id=$request"; then
			return
		fi
		# It can have started although the answer was lost. A second run would
		# ask SignPath for the same signatures again. Wait first, also after the
		# last attempt, because GitHub lists a new run a little later.
		wait_before_retry "$attempt"
		found="$(find_run)" || return 1
		if [[ -n $found ]]; then
			echo "$found"
			return
		fi
	done
	return 1
}

answer="$(start)" || fail "Could not start release-windows for $ref"
# gh prints the URL of the run that it has started, if GitHub tells it.
for _ in {1..10}; do
	[[ $answer != */actions/runs/* ]] || break
	sleep "${RELEASE_WAIT_SECONDS:-30}"
	answer="$(find_run)" || fail "Could not look up the release-windows run for $ref"
done
[[ $answer =~ /actions/runs/([0-9]+) ]] || fail "Could not find the release-windows run for request $request"
run="${BASH_REMATCH[1]}"
echo "release-windows run: https://github.com/$repo/actions/runs/$run" | tee -a "$GITHUB_STEP_SUMMARY"
echo "run-id=$run" >>"$GITHUB_OUTPUT"

while true; do
	# Not `gh run watch`, which ends at the first failed request.
	state="$(gh_api "repos/$repo/actions/runs/$run" --jq '"\(.head_sha) \(.status) \(.conclusion // "")"')" ||
		fail "Could not read release-windows run $run"
	[[ $state == "$commit "* ]] || fail "release-windows run $run isn't for $commit, because $ref has moved"
	case "${state#* }" in
	"completed success") exit 0 ;;
	"completed "*) fail "release-windows run $run finished with: ${state##* }" ;;
	esac
	sleep "${RELEASE_WAIT_SECONDS:-30}"
done
