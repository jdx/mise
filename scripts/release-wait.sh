#!/usr/bin/env bash
# Wait for the parts of a release that run in other workflows.
#   checks <commit>   until the required checks of the release commit have passed
#   published <tag>   until release.yml has published the release
# Used by release-plz.yml. Fails as soon as waiting longer can't help.
set -euo pipefail

repo="${GITHUB_REPOSITORY:?}"
pause="${RELEASE_WAIT_SECONDS:-120}"
checks=(test-ci registry-ci release)

export GH_API_RETRY_SECONDS="${GH_API_RETRY_SECONDS:-10}"
# shellcheck source=scripts/gh-api-retry.sh
source "$(dirname "${BASH_SOURCE[0]}")/gh-api-retry.sh"

fail() {
	echo "::error::$1"
	exit 1
}

# One failed request must not end hours of waiting, and neither must an exhausted
# quota, which can take an hour to come back. What it printed is dropped,
# because gh also prints the body of an error.
retry() {
	local attempt answer
	for attempt in 1 2 3 4 5; do
		if answer="$("$@")"; then
			printf '%s\n' "$answer"
			return
		fi
		[[ $attempt == 5 ]] || wait_before_retry "$attempt"
	done
	return 1
}

# The same check can run more than once, such as for the pull request and for the
# tag. A skipped one doesn't count: it has tested nothing. Without any run, this
# waits until the job's time is up, and nothing gets published.
check_state() {
	local runs
	runs="$(retry gh api "repos/$repo/commits/$1/check-runs?check_name=$2&filter=latest&per_page=100")" || return 1
	jq -r '[.check_runs[] | select(.app.slug == "github-actions") | .conclusion // "pending"]
		| map(select(. != "cancelled"))
		| if any(. == "pending") or length == 0 then "pending"
			elif all(. == "success") then "success"
			else "failed" end' <<<"$runs"
}

# The endpoint for one tag answers with an error for a draft. This one doesn't,
# so a failed request can't look like "not published".
is_published() {
	local releases
	releases="$(retry gh api "repos/$repo/releases?per_page=30")" || fail "can't read the releases"
	jq -e --arg tag "$1" 'any(.[]; .tag_name == $tag and (.draft | not))' <<<"$releases" >/dev/null
}

case "${1:-}" in
checks)
	commit="${2:-}"
	[[ $commit =~ ^[0-9a-f]{40}$ ]] || fail "expected a full commit hash, got: $commit"
	while true; do
		waiting=()
		for check in "${checks[@]}"; do
			state="$(check_state "$commit" "$check")" || fail "can't read the check $check"
			case "$state" in
			success) ;;
			pending) waiting+=("$check") ;;
			# The build of a tag reports its check on the same commit, so repeating
			# a check can start a second build too.
			*) fail "$check failed for $commit. Don't repeat anything yet: first look for a run of it that is newer or was started again at https://github.com/$repo/commit/$commit/checks and for a newer release that replaced this one. If one is going, wait for it and then repeat only this job. If there is none, repeat the check and then this job, or merge a fix and run start-release.yml again" ;;
			esac
		done
		((${#waiting[@]})) || break
		echo "$(date -u +%H:%M) waiting for ${waiting[*]}"
		sleep "$pause"
	done
	echo "All checks of $commit have passed"
	;;
published)
	tag="${2:-}"
	[[ $tag =~ ^v[0-9]{4}\.[0-9]+\.[0-9]+$ ]] || fail "expected a tag such as v2026.12.25, got: $tag"
	until is_published "$tag"; do
		runs="$(retry gh api "repos/$repo/actions/workflows/release.yml/runs?branch=$tag&per_page=20")" || fail "can't read the runs of release.yml"
		# Any run that is still going can publish it, also an older one that was
		# started again. Otherwise the newest run counts. There is none yet right
		# after the tag was pushed.
		state="$(jq -r '.workflow_runs
			| if any(.status != "completed") then "waiting"
				else max_by(.created_at) // {}
					| if .status == "completed" and .conclusion != "success" then "\(.conclusion) \(.html_url)" else "waiting" end
				end' <<<"$runs")"
		if [[ $state != waiting ]]; then
			# A run may have published it since the releases were read.
			if is_published "$tag"; then break; fi
			# A replacement can start after this job has stopped, so the message
			# can't know whether there is one.
			fail "$tag isn't published. The newest run of release.yml ended as ${state%% *}: ${state#* }. Don't repeat it yet: first look for a run for $tag that is newer or was started again at https://github.com/$repo/actions/workflows/release.yml?query=branch%3A$tag. If one is going, wait for it. Only if there is none and $tag still isn't published, repeat the failed jobs of that run. Once $tag is published, repeat only this job, if the release isn't merged back yet"
		fi
		echo "$(date -u +%H:%M) waiting for release.yml to publish $tag"
		sleep "$pause"
	done
	echo "$tag is published"
	;;
*) fail "usage: release-wait.sh checks <commit> | published <tag>" ;;
esac
