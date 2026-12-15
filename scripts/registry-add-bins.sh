#!/usr/bin/env bash
# Usage: registry-add-bins.sh <registry-file> <bins>
#
# Give a registry file a top-level `bins = <bins>` line, where <bins> is a
# TOML array such as ["act"]. publish-s3.sh runs this for the published
# registry archive, because older clients only read explicit bins.
#
# bins is a top-level key, so it goes before the first table header (such as
# [completions]); after one, it would belong to that table. A file that
# already sets a top-level bins is left as it is. Table headers are matched at
# the start of a line, the way the registry files are formatted, so an indented
# `[` inside a multi-line array value is not taken for one.
set -euo pipefail

file=$1
bins=$2

awk -v bins="bins = $bins" '
	{ lines[NR] = $0 }
	!header && /^\[/ { header = NR }
	!header && /^bins[[:space:]]*=/ { has_bins = 1 }
	END {
		for (i = 1; i <= NR; i++) {
			if (!has_bins && i == header) {
				print bins
				print ""
			}
			print lines[i]
		}
		if (!has_bins && !header) {
			if (NR) print ""
			print bins
		}
	}
' "$file" >"$file.tmp"
mv "$file.tmp" "$file"
