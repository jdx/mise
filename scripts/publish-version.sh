#!/usr/bin/env bash
set -euo pipefail

# shellcheck source=scripts/gh-api-retry.sh
source "$(dirname "${BASH_SOURCE[0]}")/gh-api-retry.sh"

TAG=${1:?usage: publish-version.sh <release-tag>}
if ! [[ $TAG =~ ^v[0-9][0-9A-Za-z._+-]*$ ]]; then
	echo "Invalid release tag: $TAG" >&2
	exit 1
fi

version_file=$(mktemp)
release_index=$(mktemp)
trap 'rm -f "$version_file" "$release_index"' EXIT
printf '%s\n' "${TAG#v}" >"$version_file"

export AWS_REGION=auto
export AWS_DEFAULT_OUTPUT=json
export AWS_ENDPOINT_URL=https://6e243906ff257b965bcae8025c2fc344.r2.cloudflarestorage.com
export AWS_ACCESS_KEY_ID=$CLOUDFLARE_ACCESS_KEY_ID
export AWS_SECRET_ACCESS_KEY=$CLOUDFLARE_SECRET_ACCESS_KEY
export AWS_RETRY_MODE=adaptive
export AWS_MAX_ATTEMPTS=10

# A recovery run can publish a draft without rerunning the original CDN staging
# step. Do not expose it as latest unless every archive used by installers is
# already present in R2.
unix_platforms=(
	linux-x64
	linux-x64-musl
	linux-arm64
	linux-arm64-musl
	linux-armv7
	linux-armv7-musl
	macos-x64
	macos-arm64
)
for platform in "${unix_platforms[@]}"; do
	for extension in tar.gz tar.xz tar.zst; do
		aws s3api head-object \
			--bucket mise \
			--key "$TAG/mise-$TAG-$platform.$extension" >/dev/null
	done
done
for platform in windows-arm64 windows-x64; do
	aws s3api head-object \
		--bucket mise \
		--key "$TAG/mise-$TAG-$platform.zip" >/dev/null
done
aws s3api head-object --bucket mise --key "$TAG/SHASUMS256.txt" >/dev/null

# Releases staged before the PowerShell installer existed never uploaded it, and
# this script always runs from the default branch, so a recovery run for one of
# them must still publish. When install.ps1 was staged, require its signatures.
installers=(install.sh install.sh.sig install.sh.minisig)
staged_ps1=$(aws s3api list-objects-v2 --bucket mise --prefix "$TAG/install.ps1" \
	--query 'Contents[].Key' --output text | tr '\t' '\n')
if grep -qxF "$TAG/install.ps1" <<<"$staged_ps1"; then
	installers+=(install.ps1 install.ps1.sig install.ps1.minisig)
else
	echo "$TAG has no install.ps1; leaving the public PowerShell installer unchanged"
fi
for installer in "${installers[@]}"; do
	aws s3api head-object --bucket mise --key "$TAG/$installer" >/dev/null
done

# Publish the complete stable release history after GitHub publication. Consumers
# apply their cutoff at runtime, so aging into eligibility needs no deployment.
gh_api --paginate "repos/${GITHUB_REPOSITORY:-jdx/mise}/releases?per_page=100" |
	jq -sr '
		add | map(select(.draft == false and .prerelease == false)) |
		map(select(.tag_name | test("^v[0-9]+\\.[0-9]+\\.[0-9]+$"))) |
		if length == 0 then error("no stable mise releases") else . end |
		sort_by(.tag_name | ltrimstr("v") | split(".") | map(tonumber)) | reverse |
		.[] | [.tag_name, (.published_at | fromdateiso8601)] | @tsv
	' >"$release_index"
awk -v tag="$TAG" '$1 == tag { found = 1 } END { exit !found }' "$release_index"
# Index generation can wait for an API reset. Recheck under publish-version's
# shared concurrency group immediately before changing any live keys.
latest=$(gh_api "repos/${GITHUB_REPOSITORY:-jdx/mise}/releases/latest" --jq '.tag_name')
if [[ $latest != "$TAG" ]]; then
	echo "Refusing to promote $TAG (latest stable release is $latest)" >&2
	exit 1
fi

# Older tags staged directly to live paths. New stages write this marker
# *first*, so an interrupted stage cannot be mistaken for a legacy release.
marker="$TAG/promotion.json"
keys=$(aws s3api list-objects-v2 --bucket mise --prefix "$marker" --query 'Contents[].Key' --output text | tr '\t' '\n')
if grep -qxF "$marker" <<<"$keys"; then
	python3 "$(dirname "${BASH_SOURCE[0]}")/release-bucket.py" promote "$TAG"
fi

aws s3 cp "$release_index" s3://mise/releases.tsv \
	--cache-control "max-age=300,s-maxage=300,public" \
	--no-progress --content-type "text/plain"

# Promote the installer only after publishing the index it requires. The release
# staging job uploads these files under the tag without changing the public URL.
for installer in "${installers[@]}"; do
	aws s3 cp "s3://mise/$TAG/$installer" "s3://mise/$installer" \
		--cache-control "max-age=86400,s-maxage=86400,public,immutable" \
		--no-progress --content-type "text/plain"
done

aws s3 cp "$version_file" s3://mise/VERSION \
	--cache-control "max-age=86400,s-maxage=86400,public,immutable" \
	--no-progress \
	--content-type "text/plain"

# Purge every zone that fronts release artifacts only after VERSION points at
# the public release. This also makes the already-uploaded latest assets and
# install scripts visible in the same post-publication cache refresh.
ZONES=(
	"jdx.dev:90dfd7997bdcfa8579c52d8ee8dd4cd1"
	"en.dev:531d003297f1f4ae2415b41f7f5da8fa"
	"mise.run:782fc08181b7bbd26c529a00df52a277"
)
for entry in "${ZONES[@]}"; do
	IFS=":" read -r HOST ZONE_ID <<<"$entry"
	echo "Purging CDN cache for $HOST (zone=$ZONE_ID)"
	curl --fail-with-body -X POST "https://api.cloudflare.com/client/v4/zones/$ZONE_ID/purge_cache" \
		-H "Authorization: Bearer $CLOUDFLARE_API_TOKEN" \
		-H "Content-Type: application/json" \
		--data '{ "purge_everything": true }'
done
