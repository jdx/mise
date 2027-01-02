#!/usr/bin/env bash
# Tests release-wait.sh with a stand-in for gh that answers from files.
set -euo pipefail

wait_script="$(cd "$(dirname "$0")" && pwd)/release-wait.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir "$work/bin"
commit=0123456789abcdef0123456789abcdef01234567

# Each request takes the next answer of its file, and the last one stays.
cat >"$work/bin/gh" <<'GH'
#!/usr/bin/env bash
set -euo pipefail
case "$2" in
rate_limit) cat "$ANSWERS/quota" && exit ;;
*check_name=*) name="${2#*check_name=}" && file="$ANSWERS/${name%%&*}" ;;
*/releases*) file="$ANSWERS/releases" ;;
*/actions/workflows/release.yml/runs*) file="$ANSWERS/runs" ;;
*) echo "unexpected: $*" >&2 && exit 9 ;;
esac
answer="$(head -1 "$file")"
if (($(wc -l <"$file") > 1)); then sed -i.bak 1d "$file"; fi
[[ $answer != error ]] || { echo "upstream unavailable" && exit 1; }
echo "$answer"
GH
chmod +x "$work/bin/gh"

# The stand-in has to be the one that runs, also where a login shell or mise
# puts other folders first.
[[ $(PATH="$work/bin:$PATH" bash -c 'command -v gh') == "$work/bin/gh" ]]

run() {
	ANSWERS="$work/answers" PATH="$work/bin:$PATH" GITHUB_REPOSITORY=example/none \
		RELEASE_WAIT_SECONDS=0 GH_API_RETRY_SECONDS=0 "$wait_script" "$@" >"$work/out" 2>&1
}
answers() {
	rm -rf "$work/answers" && mkdir "$work/answers"
	echo "100 0" >"$work/answers/quota"
	for name in test-ci registry-ci release; do runs success >"$work/answers/$name"; done
}
# Check runs with these conclusions. "running" has none yet.
runs() {
	local list=() conclusion
	for conclusion in "$@"; do
		[[ $conclusion == running ]] && conclusion=null || conclusion="\"$conclusion\""
		list+=("{\"app\":{\"slug\":\"github-actions\"},\"conclusion\":$conclusion}")
	done
	(IFS=, && echo "{\"check_runs\":[${list[*]:-}]}")
}
passes() { run "$@" || { cat "$work/out" && echo "expected to pass: $*" && exit 1; }; }
fails() {
	local text="$1" && shift
	if run "$@"; then echo "expected to fail: $*" && exit 1; fi
	says "$text"
}

says() { grep -qF "$1" "$work/out" || { cat "$work/out" && echo "expected: $1" && exit 1; }; }

answers
passes checks "$commit"

# Not started, then running, then done. One failed request doesn't end it.
answers
{ runs && echo error && runs running && runs success running && runs success; } >"$work/answers/release"
passes checks "$commit"
[[ $(grep -c 'waiting for release$' "$work/out") == 3 ]]

answers
runs success failure >"$work/answers/registry-ci"
fails "registry-ci failed for $commit" checks "$commit"
says "first look for a run of it that is newer or was started again at https://github.com/example/none/commit/$commit/checks"
says "If there is none, repeat the check and then this job"

# GitHub counts a skipped check as passed. It has tested nothing.
answers
runs skipped >"$work/answers/release"
fails "release failed" checks "$commit"

# A cancelled run was replaced by another one.
answers
runs cancelled success >"$work/answers/release"
passes checks "$commit"

# An exhausted quota is waited out.
answers
{ echo error && runs success; } >"$work/answers/release"
echo "0 110" >"$work/answers/quota"
echo 'echo 100' >"$work/bin/date"
echo 'echo "slept $1" >&2' >"$work/bin/sleep"
chmod +x "$work/bin/date" "$work/bin/sleep"
passes checks "$commit"
rm "$work/bin/date" "$work/bin/sleep"
grep -q "slept 15" "$work/out"

answers
echo error >"$work/answers/test-ci"
fails "can't read the check test-ci" checks "$commit"
fails "full commit hash" checks main

draft='[{"tag_name":"v2026.12.25","draft":true},{"tag_name":"v2026.12.24","draft":false}]'
published='[{"tag_name":"v2026.12.25","draft":false}]'
run_of() { echo "{\"workflow_runs\":[{\"status\":\"$1\",\"conclusion\":\"$2\",\"created_at\":\"2026-12-25T0$3:00:00Z\",\"html_url\":\"run$3\"}]}"; }
both() { jq -nc --argjson a "$1" --argjson b "$2" '{workflow_runs: ($a.workflow_runs + $b.workflow_runs)}'; }

answers
printf '%s\n' '[]' "$draft" error "$draft" "$published" >"$work/answers/releases"
{ echo '{"workflow_runs":[]}' && run_of in_progress "" 1; } >"$work/answers/runs"
passes published v2026.12.25

answers
echo "$draft" >"$work/answers/releases"
run_of completed failure 1 >"$work/answers/runs"
fails "ended as failure: run1" published v2026.12.25

# Cancelled, and not replaced yet. The replacement can start after this job has
# stopped, so the message must ask for it before it says to repeat anything.
run_of completed cancelled 1 >"$work/answers/runs"
fails "ended as cancelled: run1" published v2026.12.25
says "Don't repeat it yet: first look for a run for v2026.12.25 that is newer or was started again at https://github.com/example/none/actions/workflows/release.yml?query=branch%3Av2026.12.25"
says "If one is going, wait for it."
says "Only if there is none and v2026.12.25 still isn't published, repeat the failed jobs of that run."
says "Once v2026.12.25 is published, repeat only this job"

# Cancelled and replaced: this job, started again, waits for the replacement.
answers
printf '%s\n' "$draft" "$draft" "$published" >"$work/answers/releases"
both "$(run_of in_progress "" 2)" "$(run_of completed cancelled 1)" >"$work/answers/runs"
passes published v2026.12.25
[[ $(grep -c 'waiting for release.yml' "$work/out") == 2 ]]

# The replacement failed too. The message names that one, not the cancelled one.
answers
echo "$draft" >"$work/answers/releases"
both "$(run_of completed cancelled 1)" "$(run_of completed failure 2)" >"$work/answers/runs"
fails "ended as failure: run2" published v2026.12.25

# The older run was started again after the newer one had failed.
answers
printf '%s\n' "$draft" "$published" >"$work/answers/releases"
both "$(run_of in_progress "" 1)" "$(run_of completed failure 2)" >"$work/answers/runs"
passes published v2026.12.25
[[ $(grep -c 'waiting for release.yml' "$work/out") == 1 ]]

# It published the release after the releases were read, and before the runs were.
answers
printf '%s\n' "$draft" "$published" >"$work/answers/releases"
both "$(run_of completed success 1)" "$(run_of completed failure 2)" >"$work/answers/runs"
passes published v2026.12.25

# Already published by the replacement: nothing to wait for, and the runs of
# release.yml don't matter any more. Without an answer for them, gh would fail.
answers
echo "$published" >"$work/answers/releases"
passes published v2026.12.25
[[ $(cat "$work/out") == "v2026.12.25 is published" ]]

# Published in spite of a failed run: somebody finished the draft by hand.
answers
run_of completed failure 1 >"$work/answers/runs"
echo "$published" >"$work/answers/releases"
passes published v2026.12.25

# A failed run that was started again.
answers
printf '%s\n' "$draft" "$published" >"$work/answers/releases"
both "$(run_of completed failure 1)" "$(run_of queued "" 2)" >"$work/answers/runs"
passes published v2026.12.25
[[ $(grep -c 'waiting for release.yml' "$work/out") == 1 ]]
fails "expected a tag" published vfox-v2026.12.1

echo "release-wait: ok"
