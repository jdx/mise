#!/usr/bin/env bash
# Pack ./mise as <name>.tar.xz, <name>.tar.gz and <name>.tar.zst.
#   pack-tarball.sh <name>
set -euo pipefail

name="$1"
tar_owner_args=(--owner=0 --group=0)
if tar --version 2>&1 | grep '^bsdtar' >/dev/null; then
	# macOS ships BSD tar, whose ownership flags differ from GNU tar's.
	tar_owner_args=(--uid 0 --gid 0 --uname root --gname root)
fi
XZ_OPT=-9 tar "${tar_owner_args[@]}" -acf "$name.tar.xz" mise
tar "${tar_owner_args[@]}" -cf - mise | gzip -9 >"$name.tar.gz"
ZSTD_NBTHREADS=0 ZSTD_CLEVEL=19 tar "${tar_owner_args[@]}" -acf "$name.tar.zst" mise
ls -oh "$name.tar."*
