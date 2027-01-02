#!/usr/bin/env bash
# Tests release-windows-run.sh with a stand-in for gh that answers from files.
set -euo pipefail

script="$(cd "$(dirname "$0")" && pwd)/release-windows-run.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir "$work/bin"
commit=0123456789abcdef0123456789abcdef01234567

# Each request takes the next answer of its file, and the last one stays.
cat >"$work/bin/gh" <<'GH'
#!/usr/bin/env bash
set -euo pipefail
case "$1 $2" in
"workflow run") file="$WORK/start" ;;
"api repos/example/none/actions/runs/42") file="$WORK/state" ;;
"api repos/example/none/actions/workflows/"*) file="$WORK/list" ;;
"api rate_limit") echo "0 $(($(date +%s) - 1))" && exit ;;
*) echo "unexpected: $*" >&2 && exit 9 ;;
esac
echo "${file##*/}" >>"$WORK/calls"
answer="$(head -1 "$file")"
if (($(wc -l <"$file") > 1)); then sed -i.bak 1d "$file"; fi
[[ $answer != error ]] || { echo "HTTP 403: API rate limit exceeded" && exit 1; }
echo "$answer"
GH
chmod +x "$work/bin/gh"

run() {
	: >"$work/output" && : >"$work/calls"
	WORK="$work" PATH="$work/bin:$PATH" GITHUB_REPOSITORY=example/none GITHUB_OUTPUT="$work/output" \
		GITHUB_STEP_SUMMARY="$work/summary" RELEASE_WAIT_SECONDS=0 GH_API_RETRY_SECONDS=0 \
		"$script" v2027.1.1 "$commit" 1-1 >"$work/out" 2>&1
}
fails() {
	if run; then echo "expected to fail: $1" && exit 1; fi
	grep -qF "$1" "$work/out" || { cat "$work/out" && echo "expected: $1" && exit 1; }
}
started=https://github.com/example/none/actions/runs/42

# Failed requests end neither the start nor the wait.
echo >"$work/list"
printf '%s\n' error "$started" >"$work/start"
printf '%s\n' error "$commit queued " error error "$commit in_progress " "$commit completed success" >"$work/state"
run || { cat "$work/out" && exit 1; }
[[ $(cat "$work/output") == run-id=42 ]]
[[ $(grep -c start "$work/calls") == 2 ]]
[[ $(grep -c state "$work/calls") == 6 ]]

# It started, but the answer was lost. It isn't started again.
echo error >"$work/start"
echo "$started" >"$work/list"
run || { cat "$work/out" && exit 1; }
[[ $(cat "$work/output") == run-id=42 ]]
[[ $(grep -c start "$work/calls") == 1 ]]

# GitHub didn't say which run it started, and lists it a little later.
echo "started" >"$work/start"
printf '%s\n' "" "$started" >"$work/list"
run || { cat "$work/out" && exit 1; }
[[ $(cat "$work/output") == run-id=42 ]]
[[ $(grep -c start "$work/calls") == 1 ]]
echo "$started" >"$work/start"

echo "$commit completed failure" >"$work/state"
fails "finished with: failure"
echo "other completed success" >"$work/state"
fails "isn't for $commit"
echo error >"$work/state"
fails "Could not read release-windows run 42"
echo "started" >"$work/start"
echo >"$work/list"
fails "Could not find the release-windows run"
echo error >"$work/start"
fails "Could not start release-windows"

echo "release-windows-run: ok"
