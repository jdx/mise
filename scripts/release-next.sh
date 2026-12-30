#!/usr/bin/env bash
# Look at the open release pull request and say what comes next:
#   publish  its checks have passed and nothing is published yet
#   finish   it is published, so it can be merged back into main
#   none     nothing to do now
# Called by release-plz.yml every few minutes, so it must be safe to repeat.
set -euo pipefail

repo="${GITHUB_REPOSITORY:?}"
checks=(test-ci registry-ci release)

answer() {
	echo "$1: $2"
	{
		echo "step=$1"
		echo "version=${version:-}"
		echo "sha=${sha:-}"
	} >>"${GITHUB_OUTPUT:-/dev/null}"
	exit 0
}

pr="$(gh pr list --repo "$repo" --base main --label release --state open --limit 50 \
	--json number,headRefName,headRefOid,isCrossRepository,isDraft,mergeStateStatus |
	jq -c '[.[]
		| select(.isCrossRepository | not)
		| select(.headRefName | test("^release/[0-9]{4}\\.[0-9]+\\.[0-9]+$"))
	] | sort_by(.number) | .[0] // empty')"
[[ -n $pr ]] || answer none "no release is open"
number="$(jq -r .number <<<"$pr")"
sha="$(jq -r .headRefOid <<<"$pr")"
version="$(jq -r '.headRefName | ltrimstr("release/")' <<<"$pr")"
tag="v$version"

# The endpoint for one tag answers with an error when it is missing. This one
# answers with an empty list, so a failed request can't look like "no tag".
tag_object="$(gh api "repos/$repo/git/matching-refs/tags/$tag" |
	jq -r --arg ref "refs/tags/$tag" '.[] | select(.ref == $ref) | .object.sha')"

if [[ -n $tag_object ]]; then
	published="$(gh api "repos/$repo/releases?per_page=30" |
		jq --arg tag "$tag" 'any(.[]; .tag_name == $tag and (.draft | not))')"
	if [[ $published == true ]]; then
		# Finishing says what is in the way. Once is enough, not at every look.
		state="$(jq -r .mergeStateStatus <<<"$pr")"
		if [[ ${GITHUB_EVENT_NAME:-} == schedule && $state =~ ^(DIRTY|BLOCKED)$ ]]; then
			answer none "$tag is published, but #$number can't be merged back yet ($state)"
		fi
		answer finish "$tag is published, merge #$number back"
	fi

	# Tagging starts release.yml. Start it again when that never happened or
	# the run failed, but not forever: each run builds every tarball.
	runs="$(gh api "repos/$repo/actions/workflows/release.yml/runs?branch=$tag&per_page=20" |
		jq -c '[.workflow_runs[].status]')"
	if jq -e 'any(. != "completed")' <<<"$runs" >/dev/null; then
		answer none "release.yml is publishing $tag"
	elif jq -e 'length >= 3' <<<"$runs" >/dev/null; then
		answer none "release.yml failed for $tag three times, look at its runs"
	fi
	# A run for a new tag takes a moment to show up.
	tagged="$(gh api "repos/$repo/git/tags/$tag_object" | jq -r '.tagger.date | fromdate')"
	if (($(date +%s) - tagged < 900)); then
		answer none "$tag was only just made"
	fi
	gh workflow run release.yml --repo "$repo" --ref "$tag"
	answer none "started release.yml again for $tag"
fi

[[ $(jq -r .isDraft <<<"$pr") != true ]] || answer none "#$number is a draft, so it is on hold"

# Only publish what `communique release start` made: one signed commit on top of
# the commit that it names as its source.
gh api "repos/$repo/commits/$sha" | jq -e '
	(.parents | length) == 1 and .commit.verification.verified and
	(.parents[0].sha as $source
		| .commit.message | split("\n") | any(. == "Release-source: \($source)"))
' >/dev/null || answer none "$sha is not a release commit, so #$number is not published"

for check in "${checks[@]}"; do
	# The same check can run for the push and for the pull request. A skipped one
	# doesn't count: it has tested nothing.
	state="$(gh api "repos/$repo/commits/$sha/check-runs?check_name=$check&filter=latest&per_page=100" |
		jq -r '[.check_runs[] | select(.app.slug == "github-actions") | .conclusion // "pending"]
			| map(select(. != "cancelled"))
			| if any(. == "pending") or length == 0 then "pending"
				elif all(. == "success") then "success"
				else "failed" end')"
	[[ $state == success ]] || answer none "$check is $state for #$number"
done
answer publish "the checks of #$number have passed"
