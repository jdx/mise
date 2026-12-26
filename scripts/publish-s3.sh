#!/usr/bin/env -S mise x aws-cli@2.22.35 -- bash
set -euxo pipefail

cache_short="max-age=300,s-maxage=300,public"
cache_hour="max-age=3600,s-maxage=3600,public"
cache_day="max-age=86400,s-maxage=86400,public,immutable"
cache_week="max-age=604800,s-maxage=604800,public,immutable"

# Configure AWS CLI to use retry mode with exponential backoff
export AWS_RETRY_MODE=adaptive
export AWS_MAX_ATTEMPTS=10

# Upload versioned tarballs to mise-v{version}/ directory
aws s3 cp "$RELEASE_DIR/$MISE_VERSION" "s3://$AWS_S3_BUCKET/$MISE_VERSION/" --cache-control "$cache_week" --no-progress --recursive --include "*.tar.gz" --include "*.tar.xz" --include "*.tar.zst" --include "*.zip" --include "SHASUMS*"

which -a aws
aws --version

# Upload mise-latest-* binaries (excluding archives to avoid conflicts)
# Note: --exclude must come before --include for proper filtering
aws s3 cp "$RELEASE_DIR" "s3://$AWS_S3_BUCKET/" --cache-control "$cache_day" --no-progress --recursive --exclude "*" --include "mise-latest-*" --exclude "*.tar.gz" --exclude "*.tar.xz" --exclude "*.tar.zst" --exclude "*.zip"

# Upload SHASUMS files
aws s3 cp "$RELEASE_DIR" "s3://$AWS_S3_BUCKET/" --cache-control "$cache_day" --no-progress --content-type "text/plain" --recursive --exclude "*" --include "SHASUMS*"

# The public install.sh and signatures are promoted from the versioned objects
# by publish-version.sh, only after its release index is available.
aws s3 cp "./schema/mise.json" "s3://$AWS_S3_BUCKET/schema/mise.json" --cache-control "$cache_day" --no-progress --content-type "application/json"
aws s3 cp "./schema/mise.plugin.json" "s3://$AWS_S3_BUCKET/schema/mise.plugin.json" --cache-control "$cache_day" --no-progress --content-type "application/json"
aws s3 cp "./schema/mise-task.json" "s3://$AWS_S3_BUCKET/schema/mise-task.json" --cache-control "$cache_day" --no-progress --content-type "application/json"

# Publish only the registry files so older mise builds can opt into the registry
# tested by this release without downloading the entire source repository. Materialize
# Aqua-derived bins in the archive because older clients only understand explicit bins.
registry_tmpdir="$(mktemp -d)"
trap 'rm -rf "$registry_tmpdir"' EXIT
registry_archive="$registry_tmpdir/registry.tar.zst"
git archive --format=tar HEAD registry | tar -C "$registry_tmpdir" -xf -
mise registry --json --hide-aliased |
	jq -r '.[] | select(.bins | length > 0) | [.short, (.bins | tojson)] | @tsv' |
	while IFS=$'\t' read -r short bins; do
		registry_file="$registry_tmpdir/registry/$short.toml"
		if [[ -f $registry_file ]]; then
			./scripts/registry-add-bins.sh "$registry_file" "$bins"
		fi
	done
python3 ./scripts/registry-completions.py "$registry_tmpdir/registry"
tar -C "$registry_tmpdir" -cf - registry | zstd -q -10 -c >"$registry_archive"

# Load the archive the way a floating client does before publishing it. A bad
# archive only makes clients warn and fall back to their baked-in registry, so
# fail on that warning. Force warnings on: an inherited quiet setting or a log
# level of error would hide it. Set quiet off rather than unsetting it, so
# `quiet = true` in a config file can't turn it back on.
registry_check_cache="$registry_tmpdir/cache"
mkdir -p "$registry_check_cache/mise-registry"
cp "$registry_archive" "$registry_check_cache/mise-registry/registry.tar.zst"
registry_check="$(env MISE_QUIET=0 MISE_SILENT=0 MISE_LOG_LEVEL=warn \
	MISE_CACHE_DIR="$registry_check_cache" MISE_REGISTRY_FLOATING=1 MISE_PREFER_OFFLINE=1 \
	mise registry --json 2>&1 >/dev/null)"
if grep -q 'floating mise registry' <<<"$registry_check"; then
	echo "$registry_check" >&2
	echo "refusing to publish an invalid registry archive" >&2
	exit 1
fi
aws s3 cp "$registry_archive" "s3://$AWS_S3_BUCKET/registry/latest.tar.zst" --cache-control "$cache_hour" --no-progress --content-type "application/zstd"

# Upload shell-specific mise.run scripts
aws s3 cp artifacts/mise.run/zsh "s3://$AWS_S3_BUCKET/mise.run/zsh" --cache-control "$cache_week" --no-progress --content-type "text/plain"
aws s3 cp artifacts/mise.run/bash "s3://$AWS_S3_BUCKET/mise.run/bash" --cache-control "$cache_week" --no-progress --content-type "text/plain"
aws s3 cp artifacts/mise.run/fish "s3://$AWS_S3_BUCKET/mise.run/fish" --cache-control "$cache_week" --no-progress --content-type "text/plain"

aws s3 cp artifacts/rpm/mise.repo "s3://$AWS_S3_BUCKET/rpm/" --cache-control "$cache_day" --no-progress
aws s3 cp artifacts/rpm/packages/ "s3://$AWS_S3_BUCKET/rpm/packages/" --cache-control "$cache_week" --no-progress --recursive
aws s3 cp artifacts/rpm/repodata/ "s3://$AWS_S3_BUCKET/rpm/repodata/" --cache-control "$cache_day" --no-progress --recursive --exclude "*" --include "repomd.xml*"
aws s3 cp artifacts/rpm/repodata/ "s3://$AWS_S3_BUCKET/rpm/repodata/" --cache-control "$cache_week" --no-progress --recursive --exclude "repomd.xml*"

aws s3 cp artifacts/deb/pool/ "s3://$AWS_S3_BUCKET/deb/pool/" --cache-control "$cache_week" --no-progress --recursive
# The dists/ files live at fixed URLs and are replaced on every release, so they
# must not be cached for a day or marked immutable: a CDN that kept an old
# Packages.gz after InRelease was republished makes apt fail with "File has
# unexpected size". Upload the indexes before the Release files that hash them,
# so a client never sees a new InRelease whose Packages.gz is not live yet.
aws s3 cp artifacts/deb/dists/ "s3://$AWS_S3_BUCKET/deb/dists/" --cache-control "$cache_short" --no-progress --recursive --exclude "*/Release" --exclude "*/Release.gpg" --exclude "*/InRelease"
aws s3 cp artifacts/deb/dists/ "s3://$AWS_S3_BUCKET/deb/dists/" --cache-control "$cache_short" --no-progress --recursive --exclude "*" --include "*/Release" --include "*/Release.gpg" --include "*/InRelease"

# delete ancient CLIs
# since=`date --date '-3 years' +%F 2>/dev/null`
# aws s3api list-objects-v2 --bucket "$AWS_S3_BUCKET" --query 'Contents[?LastModified < `'"$since"'`]' | jq -r '.[].Key' | grep "^(deb|rpm)\/"

# Cache invalidation happens with VERSION after the GitHub release is public,
# making the new latest artifacts and their discovery pointer visible together.
