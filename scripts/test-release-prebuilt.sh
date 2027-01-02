#!/usr/bin/env bash
set -euo pipefail

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export GITHUB_REPOSITORY=example/mise GITHUB_REF=refs/tags/v2027.1.0
export GITHUB_SHA=0123456789abcdef0123456789abcdef01234567 GITHUB_OUTPUT="$work/output"
export FIXTURES="$work"
cat >"$work/gh" <<'GH'
#!/usr/bin/env bash
if [[ $2 == rate_limit ]]; then echo "100 0"; exit; fi
if [[ -f $FIXTURES/fail && $2 == *"$(cat "$FIXTURES/fail")"* ]]; then
	echo failure >>"$FIXTURES/attempts"
	exit 1
fi
case "$2" in
*/workflows/release.yml/runs*) cat "$FIXTURES/pr" ;;
*/workflows/release-windows.yml/runs*) cat "$FIXTURES/windows" ;;
*/actions/artifacts?name=*)
	name=${2#*name=}
	jq --arg name "${name%%&*}" '{artifacts: [.artifacts[] | select(.name == $name)]}' "$FIXTURES/signed"
	;;
*/runs/44) cat "$FIXTURES/publish" ;;
*/runs/42/artifacts*) cat "$FIXTURES/unix" ;;
*/runs/43/artifacts*) cat "$FIXTURES/zips" ;;
*) echo "unexpected request: $*" >&2; exit 1 ;;
esac
GH
chmod +x "$work/gh"
export PATH="$work:$PATH"

lookup() {
	: >"$GITHUB_OUTPUT"
	bash "$(dirname "$0")/release-prebuilt.sh" "$@"
}
jq -n --arg sha "$GITHUB_SHA" '{
	workflow_runs: [{id:42, path:".github/workflows/release.yml",event:"pull_request",
	status:"completed",conclusion:"success",head_repository:{full_name:"example/mise"},
	head_branch:"release/2027.1.0",head_sha:$sha,
	pull_requests:[{base:{ref:"main"},head:{ref:"release/2027.1.0",sha:$sha}}]}]
}' >"$work/good"
cp "$work/good" "$work/pr"
jq '.workflow_runs[0] |= (.id=43 | .path=".github/workflows/release-windows.yml" |
	.event="workflow_dispatch" | .display_title=("release-windows 42-1-" + .head_sha))' "$work/pr" >"$work/windows"
jq -n '{artifacts: (["tarball-linux", "tarball-expired", "tarball-missing-digest","deb"]
	| map({name:.,expired:false,expires_at:((now+86400)|todate),digest:("sha256:" + ("a"*64))})
	| .[1].expired=true | .[2].digest=null)}' >"$work/unix"
lookup
grep -qx 'run-id=42' "$GITHUB_OUTPUT"
grep -Fxq 'targets=["linux"]' "$GITHUB_OUTPUT"
for change in '.head_sha="other"' '.head_repository.full_name="fork/mise"' '.head_branch="main"' \
	'.pull_requests[0].base.ref="other"' '.conclusion="failure"' '.event="push"' '.path="other"'; do
	jq ".workflow_runs[0] |= ($change)" "$work/good" >"$work/pr"
	lookup
	[[ ! -s $GITHUB_OUTPUT ]]
done
cp "$work/good" "$work/pr"
jq '{artifacts:[.artifacts[0] | .name=("unsigned-tarball-"+("aarch64","x86_64")+"-pc-windows-msvc")]}' "$work/unix" >"$work/both"
cp "$work/both" "$work/zips"
lookup windows
grep -qx 'run-id=43' "$GITHUB_OUTPUT"
jq '.artifacts[0].expires_at=((now+30)|todate)' "$work/both" >"$work/zips"
lookup windows
[[ ! -s $GITHUB_OUTPUT ]]
cp "$work/both" "$work/zips"
sed -i.bak 's/windows 42-/windows 99-/' "$work/windows"
lookup windows
[[ ! -s $GITHUB_OUTPUT ]]

# macOS comes from release-plz.yml on main, which is still running.
jq '.workflow_runs[0] | .id=44 | .path=".github/workflows/release-plz.yml" | .event="workflow_dispatch" |
	.status="in_progress" | .conclusion=null | .head_branch="main" | .head_sha="main"' "$work/good" >"$work/plz"
jq --arg sha "$GITHUB_SHA" '{artifacts:[.artifacts[0] | .name=("unreleased-"+("aarch64","x86_64")+"-apple-darwin-"+$sha) |
	.created_at="2027-01-01T00:00:00Z" |
	.workflow_run={id:44,head_branch:"main",repository_id:1,head_repository_id:1}]}' "$work/unix" >"$work/bothmac"
cp "$work/plz" "$work/publish"
cp "$work/bothmac" "$work/signed"
lookup macos
grep -Fxq 'macos={"aarch64-apple-darwin":44,"x86_64-apple-darwin":44}' "$GITHUB_OUTPUT"
# One architecture is enough to save its build.
jq 'del(.artifacts[0])' "$work/bothmac" >"$work/signed"
lookup macos
grep -Fxq 'macos={"x86_64-apple-darwin":44}' "$GITHUB_OUTPUT"
for change in '.expired=true' '.expires_at=((now+30)|todate)' '.digest=null' '.workflow_run.head_branch="other"' \
	'.workflow_run.head_repository_id=2' '.name+="0"'; do
	jq ".artifacts[] |= ($change)" "$work/bothmac" >"$work/signed"
	lookup macos
	grep -Fxq 'macos={}' "$GITHUB_OUTPUT"
done
cp "$work/bothmac" "$work/signed"
for change in '.path=".github/workflows/other.yml"' '.event="pull_request"' '.head_branch="release/2027.1.0"' \
	'.head_repository.full_name="fork/mise"'; do
	jq "$change" "$work/plz" >"$work/publish"
	lookup macos
	grep -Fxq 'macos={}' "$GITHUB_OUTPUT"
done

export GH_API_RETRY_SECONDS=0
for request in /workflows/ /artifacts; do
	echo "$request" >"$work/fail"
	: >"$work/attempts"
	lookup
	[[ $(wc -l <"$work/attempts") -eq 3 ]]
	[[ ! -s $GITHUB_OUTPUT ]]
done
