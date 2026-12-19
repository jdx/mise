#!/usr/bin/env bash
# The verify task of the aube upgrade group: the aube crates mise embeds must
# come from one release, and the aube tool in mise.lock must be that release,
# so local and CI workflows run the aube that mise embeds.
set -euo pipefail

crates=$(awk '
  /^\[\[package\]\]/ { name = "" }
  /^name = / { name = $3 }
  /^version = / && (name == "\"aube\"" || name == "\"aube-registry\"" || name == "\"aube-store\"") { print $3 }
' Cargo.lock | tr -d '"' | sort -u)
if [ "$(printf '%s\n' "$crates" | grep -c .)" != 1 ]; then
	echo "the embedded aube crates come from different releases: ${crates//$'\n'/ }" >&2
	exit 1
fi
tool=$(awk '
  /^\[\[tools\.aube\]\]/ { inside = 1; next }
  /^\[/ { inside = 0 }
  inside && /^version = / { print $3; exit }
' mise.lock | tr -d '"')
if [ "$tool" != "$crates" ]; then
	echo "mise.lock has aube $tool, but mise embeds aube $crates; run mise lock --bump aube" >&2
	exit 1
fi
