#!/usr/bin/env bash
# Exercise the actual classification script offline, with synthetic GitHub responses.
set -eu
cd "$(dirname "$0")"
scan=$(sed -n '/id: self-hosted-queue/,/^  build-ubuntu:/p' workflows/test-impl.yml |
	sed '1,/run: |/d; /^  build-ubuntu:/d; s/^          //')
GITHUB_OUTPUT=$(mktemp)
trap 'rm -f "$GITHUB_OUTPUT"' EXIT
export GITHUB_RUN_ID=20 GITHUB_RUN_NUMBER=101 REPO=example/project
export MAX_RUNS=8 MAX_WAIT_MINUTES=15 WINDOWS_SELF_HOSTED=false MACOS_SELF_HOSTED=false
month=$(date -u +%Y-%m)
window=$month:100:2
namespace='namespace-profile-endev-linux-amd64-large;github.run-id=10;job.priority=2'

gh() {
	case "$*" in
	*status=queued*) return 0 ;;
	*status=in_progress*)
		printf 'a\t10\t%s\nb\t20\tfalse\n' "$release"
		;;
	*/10/jobs*)
		printf '{"total_count":%d,"jobs":[{"status":"queued","labels":["%s"],"created_at":"%s","run_id":10,"name":"lint"},{"status":"%s","labels":["ubuntu-latest"],"run_id":10,"name":"trusted / classify-changes"}]}\n' \
			"$total" "$label" "$(date -u -d "@$((${now:?} - age))" +%FT%TZ)" "$classifier"
		;;
	*/20/jobs*)
		if [[ $extra == error ]]; then return 1; fi
		printf '{"total_count":1,"jobs":[{"status":"in_progress","labels":["%s"],"run_id":20,"name":"trusted / classify-changes"}]}\n' "$extra"
		;;
	*) return 1 ;;
	esac
}

export -f gh
export GITHUB_OUTPUT
check() (
	expected=$1
	shift
	export BOAT_WINDOW=$window BOAT_WAIT=15 FAVOR_RELEASE=false BAMBOO=false
	export release=false total=2 classifier=completed label=$namespace age=900 extra=ubuntu-latest
	for setting in "$@"; do export "${setting?}"; done
	: >"$GITHUB_OUTPUT"
	bash -e -c "$scan" >/dev/null
	if [[ $(cat "$GITHUB_OUTPUT") != "$expected" ]]; then
		echo "Expected '$expected' with $*, got $(cat "$GITHUB_OUTPUT")" >&2
		exit 1
	fi
)
check boat=true
check '' BOAT_WINDOW=
check '' BOAT_WINDOW=2000-01:100:2
check '' BOAT_WINDOW="$month:100:101"
check '' GITHUB_RUN_NUMBER=102
check '' GITHUB_RUN_NUMBER=99
check '' age=899
check '' BOAT_WAIT=0
check boat=true BOAT_WAIT=5 age=300
check '' age=10 release=true
check boat=true age=10 release=true FAVOR_RELEASE=true
check '' age=10 FAVOR_RELEASE=true
check '' label=namespace-profile-endev-macos-arm64
check '' classifier=in_progress
check boat=true classifier=completed
check '' extra=boat-large
check '' extra=error
check '' total=101
check '' MAX_RUNS=1
check bamboo=true BAMBOO=true
