#!/usr/bin/env bash
# Exercise the actual classification script offline, with synthetic GitHub responses.
set -eu
cd "$(dirname "$0")"
scan=$(sed -n '/id: self-hosted-queue/,/^  build-ubuntu:/p' workflows/test-impl.yml |
	sed '1,/run: |/d; /^  build-ubuntu:/d; s/^          //')
GITHUB_OUTPUT=$(mktemp)
trap 'rm -f "$GITHUB_OUTPUT"' EXIT
export GITHUB_RUN_ID=20 REPO=example/project
export MAX_RUNS=8 MAX_WAIT_MINUTES=15 WINDOWS_SELF_HOSTED=false MACOS_SELF_HOSTED=false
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
		jq -nc --argjson queued "$queued" --argjson extra "$((total - 2))" --arg label "$label" \
			--arg created "$(date -u -d "@$((${now:?} - age))" +%FT%TZ)" \
			--arg classifier "$classifier" --arg classifier_label "$classifier_label" '
			[range($queued) | {status: "queued", labels: [$label], created_at: $created, run_id: 10, name: "lint"}] +
			[{status: $classifier, labels: [$classifier_label], run_id: 10, name: "maintainer / classify-changes"}] |
			{total_count: (length + $extra), jobs: .}'
		;;
	*/20/jobs*)
		if [[ $extra == error ]]; then return 1; fi
		printf '{"total_count":1,"jobs":[{"status":"in_progress","labels":["%s"],"run_id":20,"name":"maintainer / classify-changes"}]}\n' "$extra"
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
	export classifier_label=ubuntu-latest run_count=2 GITHUB_HEAD_REF=feature
	export BOAT_ENABLED=true BOAT_WAIT=15 BOAT_QUEUED=3 FAVOR_RELEASE=false BAMBOO=false ELM=false SLOTS=2
	export release=false total=2 classifier=completed label=$namespace age=900 extra=ubuntu-latest queued=3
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
check '' BOAT_ENABLED=false
# A starved job or two is no reason to pay for Boat.
check '' queued=1
check '' queued=2
check boat=true queued=1 BOAT_QUEUED=1
check '' BOAT_QUEUED=0
check '' label=namespace-profile-endev-linux-amd64
check '' label=namespace-profile-endev-linux-amd64-xlarge
check '' age=899
check '' BOAT_WAIT=0
check boat=true BOAT_WAIT=5 age=300
check '' age=10 release=true
check boat=true age=10 release=true FAVOR_RELEASE=true
check boat=true age=10 release=true FAVOR_RELEASE=true queued=1
check '' release=true FAVOR_RELEASE=true queued=0
check '' age=10 FAVOR_RELEASE=true
check '' label=namespace-profile-endev-macos-arm64
check '' classifier=in_progress
check boat=true classifier=completed
check '' extra=boat-large
check '' extra=error
check '' total=101
check '' MAX_RUNS=1
both=$'bamboo=true\nboat=true'
check "$both" BAMBOO=true
check bamboo=true BAMBOO=true age=899
check bamboo=true BAMBOO=true BOAT_ENABLED=false

linux=jdx-linux-trusted-v1
check "$both" BAMBOO=true run_count=40 summary='selected active=40 scanned=40 complete=true occupied=0'
check '' BAMBOO=true run_count=41 summary='scan_limit active=41 scanned=0 complete=false'
check "$both" BAMBOO=true extra=$linux summary='selected active=2 scanned=2 complete=true occupied=1'
check '' BAMBOO=true classifier=in_progress classifier_label=$linux extra=$linux summary='occupied active=2 scanned=2 complete=true occupied=2'
check '' BAMBOO=true label=$linux queued=1 summary='pending active=2 scanned=2 complete=true occupied=0 pending=1'
check '' BAMBOO=true total=101 summary='incomplete_jobs active=2 scanned=2 complete=false occupied=0 pending=0 incomplete=1'
check '' BAMBOO=true extra=error summary='api_error active=2 scanned=1 complete=false'
check bamboo=true BAMBOO=true BOAT_ENABLED=false GITHUB_HEAD_REF=release/1 summary=release_excluded
check '' BAMBOO=true BOAT_ENABLED=false GITHUB_HEAD_REF=release/1 classifier=in_progress classifier_label=$linux extra=$linux summary='release_excluded active=2 scanned=2 complete=true occupied=2'
check '' BAMBOO=true BOAT_ENABLED=false GITHUB_HEAD_REF=Release/1 run_count=41 summary=release_excluded

# More registered runners take more jobs. Ignore a malformed count.
two="BAMBOO=true BOAT_ENABLED=false classifier=in_progress classifier_label=$linux extra=$linux"
# shellcheck disable=SC2086
check bamboo=true $two SLOTS=4
# shellcheck disable=SC2086
check '' $two SLOTS=x

# elm counts its own slots, whatever Bamboo is doing.
rented=jdx-linux-rented-v1
check $'elm=true\nboat=true' ELM=true
check elm=true ELM=true BOAT_ENABLED=false run_count=40
check '' ELM=true BOAT_ENABLED=false run_count=41
check $'bamboo=true\nelm=true\nboat=true' BAMBOO=true ELM=true
check elm=true BAMBOO=true ELM=true BOAT_ENABLED=false classifier=in_progress classifier_label=$linux extra=$linux
check bamboo=true BAMBOO=true ELM=true BOAT_ENABLED=false classifier=in_progress classifier_label=$rented extra=$rented
check elm=true ELM=true BOAT_ENABLED=false extra=$rented
check elm=true ELM=true BOAT_ENABLED=false classifier=in_progress classifier_label=$rented extra=$rented SLOTS=3
check '' ELM=true BOAT_ENABLED=false label=$rented queued=1
check '' ELM=true BOAT_ENABLED=false total=101
check '' ELM=true BOAT_ENABLED=false extra=error

# A successful local job may have declined before checkout.
capacity=$(sed -n '/- id: capacity/,/^      - uses:/p' workflows/build-ubuntu.yml |
	sed '1,/run: |/d; /- uses:/d; s|/capacity/until|"$permit"|')
permit=$(mktemp)
export permit RUNNER_NAME=elm-ci-1
trap 'rm -f "$GITHUB_OUTPUT" "$permit"' EXIT
: >"$GITHUB_OUTPUT"
echo 1000000000 >"$permit"
[[ $(bash -e -c "$capacity") == *"Permit host=elm result=refused "* && ! -s "$GITHUB_OUTPUT" ]]
echo "$(($(date +%s) + 60))" >"$permit"
[[ $(bash -e -c "$capacity") == "Permit host=elm result=admitted" ]]
grep -qx admitted=true "$GITHUB_OUTPUT"
# Run the limits step as written, without credentials or network access.
limits=$(sed -n '/^      - id: limits$/,/^  boat:$/p' workflows/build-ubuntu.yml |
	sed '1,/run: |/d; /^  boat:$/d; s/^          //')
curl() {
	[[ "$*" == *'https://boat.dev/api/v1/limits?org=personal&include=pastDue' ]] || return 1
	[[ "$(cat)" == "Authorization: Bearer fixture" ]] || return 1
	printf '%s' "$response"
	return "$curl_result"
}
export -f curl
plan='{"ok":true,"canStart":true,"pastDue":false,"sandboxPlanKey":"box_100",
"sandboxPlanDollars":100,"activeSandboxes":1,"maxActiveSandboxes":2,
"machineTypes":[{"type":"large","available":true}],
"planIncluded":{"periodEnd":"2099-02-01T00:00:00.000Z","vmHoursRemaining":30},
"overagePrices":{"vmHourDollars":0.036},"wallet":{"balanceDollars":500}}'
budget() (
	expected=$1
	export response=$2 curl_result=${3:-0} BOAT_KEY=${4-fixture}
	: >"$GITHUB_OUTPUT"
	bash -e -c "$limits" >/dev/null
	if [[ $(cat "$GITHUB_OUTPUT") != "$expected" ]]; then
		echo "Unexpected budget decision for $response" >&2
		exit 1
	fi
)
budget allowed=true "$plan"
budget allowed=true "$(jq '.planIncluded.vmHoursRemaining=25 | .overagePrices.vmHourDollars=0.04' <<<"$plan")"
budget '' "$plan" 28
budget '' "$plan" 0 ''
budget '' 'invalid'
budget '' "$plan$plan"
for change in '.teamId="team"' '.canStart=false' '.pastDue=true' '.sandboxPlanKey="trial"' \
	'del(.sandboxPlanKey)' '.sandboxPlanKey=null' '.sandboxPlanKey=""' '.sandboxPlanKey=" "' \
	'.sandboxPlanDollars=20' '.machineTypes[0].available=false' '.activeSandboxes=2' \
	'.planIncluded.vmHoursRemaining=27' '.planIncluded.vmHoursRemaining="100"' \
	'.planIncluded.periodEnd="2020-01-01T00:00:00Z"' 'del(.overagePrices)' 'del(.planIncluded)'; do
	budget '' "$(jq "$change" <<<"$plan")"
done

# A refusal leaves no start marker. A failed build sets one for this attempt.
guard=$(sed -n '/^      - id: started$/,/^      - uses: actions\/checkout/p' workflows/build-ubuntu.yml |
	sed '1,/run: |/d; /^      - uses:/d; s/^          //')
export GITHUB_RUN_ATTEMPT=1
PREVIOUS_START='' bash -e -c "$guard"
if PREVIOUS_START=1 bash -e -c "$guard" >/dev/null; then
	echo "A failed build must not fall through to Namespace" >&2
	exit 1
fi
GITHUB_RUN_ATTEMPT=2 PREVIOUS_START=1 bash -e -c "$guard"
