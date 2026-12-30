#!/usr/bin/env bash
set -euo pipefail

tag=${1:?expected latest published tag}
source_sha=${2:?expected main commit}
[[ $tag =~ ^v[0-9]{4}\.([1-9]|1[012])\.(0|[1-9][0-9]*)$ && $source_sha =~ ^[a-f0-9]{40}$ ]] || exit 1
base=$(git rev-parse --verify "refs/tags/$tag^{commit}")
echo "## Daily release preview"
echo "Source commit: $source_sha"
echo "Latest published release: $tag ($base)"

# A release cut alongside main has exactly one parent, the captured source.
# Only accept this layout when the release explicitly records that parent.
# A conventional release PR that landed after this snapshot is still stale.
tree=$source_sha
if ! git merge-base --is-ancestor "$base" "$source_sha"; then
	parent=$(git show -s --format=%P "$base")
	recorded=$(git show -s --format='%(trailers:key=Release-source,valueonly)' "$base")
	if [[ ! $parent =~ ^[0-9a-f]{40}$ || $recorded != "$parent" ]] ||
		! git merge-base --is-ancestor "$parent" "$source_sha"; then
		echo "Published release $tag is outside the candidate history" >&2
		exit 1
	fi

	# Preview reconciliation without moving refs, updating the index or
	# including later main commits in the published release.
	if tree=$(git merge-tree --write-tree "$source_sha" "$base"); then
		echo "Pending merge-back of $tag applies cleanly."
	else
		result=$?
		if [[ $result != 1 ]]; then exit "$result"; fi
		echo "Hold — reconcile $tag with a pull request before the next release."
		exit 0
	fi
	base=$parent
fi

# Check the reconciled tree, even if the captured main still has the old
# version. A newer version can indicate an in-flight release PR.
version=$(git show "$tree:Cargo.toml" | awk -F '"' '/^version =/ && !seen++ {print $2}')
if [[ v$version != "$tag" ]]; then
	echo "Hold — workspace version differs from the latest published release."
	exit 1
fi

echo "[Compare changes since $tag](https://github.com/jdx/mise/compare/$base...$source_sha)"

# Match auto-merge-release.yml, including breaking changes and scoped subjects.
range="$base..$source_sha"
subjects=$(git log --format=%s "$range")
changes=$(awk '/^(fix|feat)(\([^)]+\))?!?: /' <<<"$subjects")
if [[ -z $changes ]]; then
	echo "Skip — no fixes or features since $tag."
	exit 0
fi

# Mirror the main package bump in xtasks/release-plz. The optional
# calendar month makes rollover cases reproducible in the fixture.
month=${3:-$(date -u +%Y.%-m)}
[[ $month =~ ^[0-9]{4}\.([1-9]|1[012])$ ]] || exit 1
IFS=. read -r year minor patch <<<"${tag#v}"
if [[ $month == "$year.$minor" ]]; then
	next="v$year.$minor.$((patch + 1))"
elif [[ ${month%.*} == "$year" ]] && ((${month#*.} > minor)); then
	next="v$year.$((minor + 1)).0"
elif ((${month%.*} > year)); then
	next="v${month%.*}.1.0"
else
	echo "Hold — published version is ahead of the calendar."
	exit 1
fi
if git show-ref --verify --quiet "refs/tags/$next"; then
	echo "Hold — $next already exists. Check publication before retrying."
	exit 0
fi

count=$(git rev-list --count "$range")
echo "Eligible — commits since $tag: $count."
echo "Proposed version: $next"
echo
echo "### Fixes and features (up to 50 most recent)"
echo
# Indent as literal Markdown and bound the job summary size.
awk 'NR <= 50 {print "    " substr($0, 1, 240)}' <<<"$changes"
if [[ -n ${GITHUB_OUTPUT:-} ]]; then
	echo "eligible=true" >>"$GITHUB_OUTPUT"
fi
