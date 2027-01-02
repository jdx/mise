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
		if (( run_count > 2 )); then
			for ((i = 1; i <= run_count; i++)); do printf '%03d\t%d\tfalse\n' "$i" "$i"; done
			return
		fi
		printf 'a\t10\t%s\nb\t20\tfalse\n' "$release"
		;;
	*/10/jobs*)
		printf '{"total_count":%d,"jobs":[{"status":"queued","labels":["%s"],"created_at":"%s","run_id":10,"name":"lint"},{"status":"%s","labels":["%s"],"run_id":10,"name":"trusted / classify-changes"}]}\n' \
			"$total" "$label" "$(date -u -d "@$((${now:?} - age))" +%FT%TZ)" "$classifier" "$classifier_label"
		;;
	*/20/jobs*)
		if [[ $extra == error ]]; then return 1; fi
		printf '{"total_count":1,"jobs":[{"status":"in_progress","labels":["%s"],"run_id":20,"name":"trusted / classify-changes"}]}\n' "$extra"
		;;
	*/jobs*) echo '{"total_count":0,"jobs":[]}' ;;
	*) return 1 ;;
	esac
}

export -f gh
export GITHUB_OUTPUT
check() (
	expected=$1
	shift
	export BOAT_WINDOW=$window BOAT_WAIT=15 FAVOR_RELEASE=false BAMBOO=false
	export classifier_label=ubuntu-latest run_count=2 GITHUB_HEAD_REF=feature
	export release=false total=2 classifier=completed label=$namespace age=900 extra=ubuntu-latest
	for setting in "$@"; do export "${setting?}"; done
	: >"$GITHUB_OUTPUT"
	log=$(bash -e -c "$scan")
	if [[ -n ${summary:-} && "$log" != *"Bamboo routing reason=$summary"* ]]; then
		echo "Expected '$summary' with $*, got $log" >&2
		exit 1
	fi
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

linux=jdx-linux-trusted-v1
check bamboo=true BAMBOO=true run_count=40 summary='selected active=40 scanned=40 complete=true occupied=0'
check '' BAMBOO=true run_count=41 summary='scan_limit active=41 scanned=0 complete=false'
check bamboo=true BAMBOO=true extra=$linux summary='selected active=2 scanned=2 complete=true occupied=1'
check '' BAMBOO=true classifier=in_progress classifier_label=$linux extra=$linux summary='occupied active=2 scanned=2 complete=true occupied=2'
check '' BAMBOO=true label=$linux summary='pending active=2 scanned=2 complete=true occupied=0 pending=1'
check '' BAMBOO=true total=101 summary='incomplete_jobs active=2 scanned=2 complete=false occupied=0 pending=0 incomplete=1'
check '' BAMBOO=true extra=error summary='api_error active=2 scanned=1 complete=false'
check bamboo=true BAMBOO=true GITHUB_HEAD_REF=release/1 summary=release_excluded
check '' BAMBOO=true GITHUB_HEAD_REF=release/1 classifier=in_progress classifier_label=$linux extra=$linux summary='release_excluded active=2 scanned=2 complete=true occupied=2'
check '' BAMBOO=true GITHUB_HEAD_REF=Release/1 run_count=41 summary=release_excluded

# A successful local job may have declined before checkout.
capacity=$(sed -n '/- id: capacity/,/^      - uses:/p' workflows/build-ubuntu.yml |
	sed '1,/run: |/d; /- uses:/d; s|/capacity/until|"$permit"|')
permit=$(mktemp)
export permit
trap 'rm -f "$GITHUB_OUTPUT" "$permit"' EXIT
: >"$GITHUB_OUTPUT"
echo 1000000000 >"$permit"
[[ $(bash -e -c "$capacity") == *"Bamboo permit result=refused "* && ! -s "$GITHUB_OUTPUT" ]]
echo "$(($(date +%s) + 60))" >"$permit"
[[ $(bash -e -c "$capacity") == "Bamboo permit result=admitted" ]]
grep -qx admitted=true "$GITHUB_OUTPUT"
