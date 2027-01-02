#!/usr/bin/env bash
# Find the release PR's build for this tag. Never take a run ID from a
# dispatch input. Only the tag workflow decides which files it can sign.
set -euo pipefail

repo=${GITHUB_REPOSITORY:?}
sha=${GITHUB_SHA:?}
[[ $GITHUB_REF =~ ^refs/tags/v([0-9]{4}\.[0-9]+\.[0-9]+)$ ]] || exit 0
branch=release/${BASH_REMATCH[1]}

# shellcheck source=scripts/gh-api-retry.sh
source "$(dirname "${BASH_SOURCE[0]}")/gh-api-retry.sh"

# Waiting for the quota to come back is still faster than building again.
# Discovery is optional. A download or digest failure after selection is not.
lookup() {
	local answer attempt
	for attempt in 1 2 3; do
		if answer=$(gh api "$1"); then
			printf '%s\n' "$answer"
			return
		fi
		if [[ $attempt != 3 ]]; then wait_before_retry "$attempt"; fi
	done
	echo "::warning::Release build lookup unavailable. Building from source." >&2
	echo '{"workflow_runs":[],"artifacts":[]}'
}

find_run() {
	local workflow=$1 event=$2 parent=${3:-} runs
	runs=$(lookup "repos/$repo/actions/workflows/$workflow/runs?event=$event&head_sha=$sha&status=success")
	jq -r --arg repo "$repo" --arg sha "$sha" --arg branch "$branch" \
		--arg parent "$parent" --arg workflow "$workflow" --arg event "$event" '
		[.workflow_runs[] | select(
			.path == (".github/workflows/" + $workflow) and .event == $event and
			.status == "completed" and .conclusion == "success" and
			.head_repository.full_name == $repo and .head_branch == $branch and .head_sha == $sha and
			(if $event == "workflow_dispatch" then
				.display_title | test("^release-windows " + $parent + "-[0-9]+-" + $sha + "$")
			else any(.pull_requests[];
				.base.ref == "main" and .head.ref == $branch and .head.sha == $sha) end)
		)] | first.id // empty' <<<"$runs"
}

run=$(find_run release.yml pull_request)
prefix=tarball-
if [[ ${1:-} == windows && -n $run ]]; then
	# Only the standalone Windows build requested by the successful PR run.
	run=$(find_run release-windows.yml workflow_dispatch "$run")
	prefix=unsigned-tarball-
fi
if [[ -z $run ]]; then
	echo "No matching release build for $branch at $sha. Building from source."
	exit 0
fi

# download-artifact verifies the digest. Leave enough time to queue the job.
artifacts=$(lookup "repos/$repo/actions/runs/$run/artifacts?per_page=100")
targets=$(jq -c --arg prefix "$prefix" '
	[.artifacts[] | select(.expired == false and (.expires_at | fromdateiso8601) > now + 3600
		and (.digest // "" | test("^sha256:[0-9a-f]{64}$")) and (.name | startswith($prefix)))
	| .name | ltrimstr($prefix)]' <<<"$artifacts")
[[ $targets != "[]" ]] || exit 0
# Both Windows zips come from one GitHub-hosted run, or both are rebuilt.
if [[ ${1:-} == windows ]] && ! jq -e 'index("aarch64-pc-windows-msvc") and index("x86_64-pc-windows-msvc")' <<<"$targets" >/dev/null; then
	echo "No complete set of unsigned Windows zips. Building from source."
	exit 0
fi
echo "Available from https://github.com/$repo/actions/runs/$run: $targets"
{
	echo "run-id=$run"
	echo "targets=$targets"
} >>"$GITHUB_OUTPUT"
