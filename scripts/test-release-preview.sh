#!/usr/bin/env bash
set -euo pipefail

preview="$(cd "$(dirname "$0")" && pwd)/release-preview.sh"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"
export GITHUB_OUTPUT="$work/outputs"
git init -q
git config user.name test
git config user.email test@example.com
git config commit.gpgsign false
git config tag.gpgsign false

echo 'version = "2026.1.0"' >Cargo.toml
git add Cargo.toml
git commit -qm 'chore: release 2026.1.0'
git tag v2026.1.0
git commit --allow-empty -qm 'docs: clarify usage'
docs=$(git rev-parse HEAD)
bash "$preview" v2026.1.0 "$docs" | grep '^Skip'
test ! -s "$GITHUB_OUTPUT"
git commit --allow-empty -qm 'fix(task)!: handle spaces'
candidate=$(git rev-parse HEAD)
bash "$preview" v2026.1.0 "$candidate" 2026.1 >preview.txt
grep -Fx 'Proposed version: v2026.1.1' preview.txt
grep -Fx '    fix(task)!: handle spaces' preview.txt
bash "$preview" v2026.1.0 "$candidate" 2026.2 | grep -Fx 'Proposed version: v2026.2.0'
bash "$preview" v2026.1.0 "$candidate" 2027.1 | grep -Fx 'Proposed version: v2027.1.0'
echo 'version = "2026.1.1"' >Cargo.toml
git commit -qam 'chore: release 2026.1.1'
git tag v2026.1.1

# Advancing main must not change the decision for a captured SHA.
: >"$GITHUB_OUTPUT"
bash "$preview" v2026.1.0 "$candidate" 2026.1 | grep '^Hold — v2026.1.1 already exists'
test ! -s "$GITHUB_OUTPUT"
bash "$preview" v2026.1.0 "$candidate" 2026.2 | grep '^Eligible — commits since v2026[.]1[.]0: 2[.]$'
grep -qx eligible=true "$GITHUB_OUTPUT"
if bash "$preview" v2026.1.0 "$(git rev-parse HEAD)"; then
	echo 'Expected a hold while publication is in progress' >&2
	exit 1
fi
if bash "$preview" v2026.1.1 "$candidate"; then
	echo 'Expected a stale candidate to fail' >&2
	exit 1
fi

# Cut a release on the captured source while main continues independently.
git switch -qc ongoing "$candidate"
git commit --allow-empty -qm 'feat: accept new input'
later=$(git rev-parse HEAD)
git switch -qc release "$candidate"
echo 'version = "2026.1.2"' >Cargo.toml
echo 'Released the task fix' >CHANGELOG.md
git add Cargo.toml CHANGELOG.md
git commit -qm 'chore: release 2026.1.2' -m "Release-source: $candidate"
git tag -a v2026.1.2 -m release
release=$(git rev-parse HEAD)
git switch -q ongoing

# Reject an unrelated or stale snapshot even with a valid release trailer.
if bash "$preview" v2026.1.2 "$docs"; then
	echo 'Expected to reject a snapshot older than the release source' >&2
	exit 1
fi
: >"$GITHUB_OUTPUT"
bash "$preview" v2026.1.2 "$candidate" | grep '^Skip'
test ! -s "$GITHUB_OUTPUT"
bash "$preview" v2026.1.2 "$later" >preview.txt
grep '^Pending merge-back.*cleanly' preview.txt
grep '^Eligible — commits since v2026[.]1[.]2: 1[.]$' preview.txt
grep -qx eligible=true "$GITHUB_OUTPUT"
test "$(git rev-parse HEAD)" = "$later"
git diff --exit-code HEAD
test ! -e CHANGELOG.md

# After reconciliation the new feature still belongs to the next release.
git merge -q --no-ff -m 'chore: reconcile release' "$release"
bash "$preview" v2026.1.2 "$(git rev-parse HEAD)" | grep '^Eligible'

# A conflicting edit holds only the next preview. The tag stays put.
git switch -qc conflict "$later"
echo 'Independent edit' >CHANGELOG.md
git add CHANGELOG.md
git commit -qm 'docs: edit the changelog'
: >"$GITHUB_OUTPUT"
bash "$preview" v2026.1.2 "$(git rev-parse HEAD)" | grep '^Hold — reconcile'
test ! -s "$GITHUB_OUTPUT"
test "$(git rev-parse 'v2026.1.2^{commit}')" = "$release"
grep -qx 'Independent edit' CHANGELOG.md
