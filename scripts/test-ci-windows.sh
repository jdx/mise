#!/usr/bin/env bash
# Run the newer workflow step against both frozen and current checkouts.
set -euo pipefail
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
awk '
  { sub(/\r$/, "") }
  /^  windows-e2e:$/ { job = 1 }
  job && /^      - name: e2e$/ { step = 1 }
  step && /^        run: [|]$/ { body = 1; next }
  body && !/^          / { exit }
  body { print substr($0, 11) }
' .github/workflows/test-impl.yml >"$work/step.ps1"

cd "$work"
git init -q
git config user.name test
git config user.email test@example.com
mkdir e2e-win
echo 'Write-Output legacy; exit ([int]$env:TEST_EXIT)' >e2e-win/run.ps1
git add e2e-win
git commit -qm legacy
legacy=$(git rev-parse HEAD)
echo 'Write-Output current; exit ([int]$env:TEST_EXIT)' >e2e-win/ci.ps1
git add e2e-win
git commit -qm current

check() {
	local output status=0
	output=$(GITHUB_HEAD_REF="$1" TEST_EXIT="$3" pwsh -NoProfile -File step.ps1) || status=$?
	[[ ${output//$'\r'/} == "$2" && $status == "$3" ]] || {
		echo "Expected $2 ($3), got $output ($status)" >&2
		exit 1
	}
}
check release/1 current 0
check release/1 current 17
check feature current 0
git checkout -q --detach "$legacy"
check release/1 legacy 0
check release/1 legacy 23
[[ $(git rev-parse HEAD) == "$legacy" ]]
if GITHUB_HEAD_REF=feature pwsh -NoProfile -File step.ps1 &>/dev/null; then
	echo "Missing ci.ps1 outside a release must fail" >&2
	exit 1
fi
mv e2e-win/run.ps1 disabled.ps1
if GITHUB_HEAD_REF=release/1 pwsh -NoProfile -File step.ps1 &>/dev/null; then
	echo "Missing both runners must fail" >&2
	exit 1
fi
