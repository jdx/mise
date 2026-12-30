#!/usr/bin/env bash
set -euo pipefail

next="$(cd "$(dirname "$0")" && pwd)/release-next.sh"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export GITHUB_REPOSITORY=jdx/mise GITHUB_OUTPUT="$work/output" ANSWERS="$work"
mkdir "$work/bin"
export PATH="$work/bin:$PATH"

# A `gh` that answers from files and writes down what it was told to start.
cat >"$work/bin/gh" <<'GH'
#!/usr/bin/env bash
case "$*" in
"pr list "*) cat "$ANSWERS/prs" ;;
"workflow run "*) echo "$*" >>"$ANSWERS/started" ;;
*matching-refs*) cat "$ANSWERS/tags" ;;
*releases?*) cat "$ANSWERS/releases" ;;
*release.yml/runs*) cat "$ANSWERS/runs" ;;
*git/tags*) cat "$ANSWERS/tag" ;;
*check-runs*)
	all="$*"
	check="${all#*check_name=}"
	cat "$ANSWERS/${check%%&*}"
	;;
*commits*) cat "$ANSWERS/commit" ;;
*) echo "unexpected: gh $*" >&2; exit 1 ;;
esac
GH
chmod +x "$work/bin/gh"

pr() { # branch, from a fork, draft, merge state
	jq -n --arg head "$1" --argjson fork "$2" --argjson draft "$3" --arg state "${4:-CLEAN}" \
		'[{number: 7, headRefName: $head, headRefOid: "aaa", isCrossRepository: $fork, isDraft: $draft, mergeStateStatus: $state}]' >"$work/prs"
}
checks() { # name, conclusions
	local name=$1
	shift
	jq -n '{check_runs: [$ARGS.positional[] | {app: {slug: "github-actions"}, conclusion: (if . == "" then null else . end)}]}' \
		--args "$@" >"$work/$name"
}
commit() { # message, verified, parents
	jq -n --arg message "$1" --argjson verified "$2" --argjson parents "$3" \
		'{commit: {message: $message, verification: {verified: $verified}}, parents: $parents}' >"$work/commit"
}
good="chore: release 2026.1.1"$'\n\n'"Release-source: bbb"
reset() {
	rm -f "$work/started"
	pr release/2026.1.1 false false
	commit "$good" true '[{"sha": "bbb"}]'
	checks test-ci success success
	checks registry-ci success
	checks release success
	echo '[]' >"$work/tags"
	echo '[]' >"$work/releases"
	echo '{"workflow_runs": []}' >"$work/runs"
	echo '{"tagger": {"date": "2026-01-01T00:00:00Z"}}' >"$work/tag"
}
expect() { # step, why
	: >"$GITHUB_OUTPUT"
	bash "$next" >"$work/log" || {
		cat "$work/log"
		echo "FAILED: $2" >&2
		exit 1
	}
	if ! grep -qx "step=$1" "$GITHUB_OUTPUT"; then
		cat "$work/log"
		echo "expected $1: $2" >&2
		exit 1
	fi
}

reset
expect publish "all checks passed"
grep -qx version=2026.1.1 "$GITHUB_OUTPUT"
grep -qx sha=aaa "$GITHUB_OUTPUT"

echo '[]' >"$work/prs"
expect none "no release is open"
reset && pr release/2026.1.1 true false
expect none "a fork can't publish"
reset && pr release/next false false
expect none "not the name of a version"
reset && pr release/2026.1.1 false true
expect none "a draft is on hold"

for conclusion in "" failure skipped timed_out cancelled; do
	reset && checks release "$conclusion"
	expect none "release is '$conclusion'"
done
reset && checks test-ci success ""
expect none "one of two runs is not finished"
reset && checks test-ci success failure
expect none "one of two runs failed"
reset && checks test-ci cancelled success
expect publish "a cancelled run was replaced"

reset && commit "$good" false '[{"sha": "bbb"}]'
expect none "the commit is not signed"
reset && commit "$good" true '[{"sha": "ccc"}]'
expect none "the source is another commit"
reset && commit "$good" true '[{"sha": "bbb"}, {"sha": "ccc"}]'
expect none "a merge is not a release commit"

# Tagged, but not published.
tagged() {
	reset
	echo '[{"ref": "refs/tags/v2026.1.1", "object": {"sha": "ttt"}}]' >"$work/tags"
	echo '[{"tag_name": "v2026.1.1", "draft": true}]' >"$work/releases"
}
tagged && echo '{"workflow_runs": [{"status": "in_progress"}]}' >"$work/runs"
expect none "it is being published"
test ! -e "$work/started"
tagged && jq -n '{tagger: {date: (now | todate)}}' >"$work/tag"
expect none "the run may not have shown up yet"
test ! -e "$work/started"
tagged
expect none "release.yml has to start again"
grep -q -- "release.yml .*--ref v2026.1.1" "$work/started"
tagged && echo '{"workflow_runs": [{"status": "completed"}, {"status": "completed"}, {"status": "completed"}]}' >"$work/runs"
expect none "it failed too often"
test ! -e "$work/started"

# Published. That also holds for a draft pull request.
tagged && pr release/2026.1.1 false true
echo '[{"tag_name": "v2026.1.1", "draft": false}]' >"$work/releases"
expect finish "it is published"

for state in DIRTY BLOCKED; do
	pr release/2026.1.1 false false $state
	GITHUB_EVENT_NAME=schedule expect none "$state: somebody has to look first"
	GITHUB_EVENT_NAME=release expect finish "$state: communique says what is wrong"
done

# Another tag that starts the same is not this one.
reset && echo '[{"ref": "refs/tags/v2026.1.10", "object": {"sha": "ttt"}}]' >"$work/tags"
expect publish "v2026.1.10 is not v2026.1.1"
echo "release-next: ok"
