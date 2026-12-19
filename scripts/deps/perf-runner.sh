#!/usr/bin/env bash
# The `[deps.perf-runner.upgrade]` provider in mise.toml: pins the perf
# workflows to the current digest of the perf-runner image's tag, and renames
# TAK_RUNNER to match, since the runner name ends in the image digest and a
# new image starts a new series of measurements. Runs in a copy of the files.
set -euo pipefail

image=jdx/perf-runner
files=(.github/workflows/perf.yml .github/workflows/perf-pr.yml)
tag=$(sed -nE "s|.*image: ghcr\.io/${image}:([A-Za-z0-9._-]+)@sha256:[a-f0-9]{64}.*|\1|p" "${files[0]}" | head -1)
old=$(sed -nE "s|.*image: ghcr\.io/${image}:[A-Za-z0-9._-]+@sha256:([a-f0-9]{64}).*|\1|p" "${files[0]}" | head -1)
if [ -z "$tag" ] || [ -z "$old" ]; then
	echo "no pinned ghcr.io/$image image in ${files[0]}" >&2
	exit 1
fi
token=$(curl -fsSL --retry 3 "https://ghcr.io/token?scope=repository:${image}:pull" | jq -r .token)
new=$(curl -fsSI --retry 3 -H "Authorization: Bearer $token" \
	-H "Accept: application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json" \
	"https://ghcr.io/v2/${image}/manifests/${tag}" |
	tr -d '\r' | sed -nE 's/^docker-content-digest: sha256:([a-f0-9]{64})$/\1/Ip')
if ! [[ $new =~ ^[a-f0-9]{64}$ ]]; then
	echo "could not read the digest of ghcr.io/$image:$tag" >&2
	exit 1
fi
if [ "$new" = "$old" ]; then
	exit 0
fi
for file in "${files[@]}"; do
	if ! grep -qE "^  TAK_RUNNER: [A-Za-z0-9._-]+-img${old:0:8}\r?$" "$file"; then
		echo "TAK_RUNNER in $file does not name the image it runs on" >&2
		exit 1
	fi
	sed -i.bak -E \
		-e "s/^(  TAK_RUNNER: [A-Za-z0-9._-]+-img)${old:0:8}(\r?)$/\1${new:0:8}\2/" \
		-e "s/${old}/${new}/g" "$file"
	rm -f "$file.bak"
done
