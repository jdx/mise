#!/usr/bin/env -S mise x aws-cli@2.22.35 -- bash
set -euxo pipefail

# Configure AWS CLI to use retry mode with exponential backoff
export AWS_RETRY_MODE=adaptive
export AWS_MAX_ATTEMPTS=10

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
python3 scripts/release-bucket.py stage "$MISE_VERSION" "$registry_archive"
