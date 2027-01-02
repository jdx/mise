#!/usr/bin/env bash
# Sign macOS files for a release that isn't confirmed yet. release-macos.yml runs
# this from main, in jobs that hold the Developer ID key and run nothing of what
# they sign.
#   sign-macos.sh helpers <dir>
#       sign <dir>/mise-notify.app and <dir>/mise-enclave.app in place
#   sign-macos.sh binary <mise.tar> <helpers dir> <name> <commit> <out dir>
#       sign and notarize the executable in <mise.tar>, and pack the release archives
#
# MISE_SIGN_IDENTITY=- signs ad hoc and skips notarization, for local tests.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
identity="${MISE_SIGN_IDENTITY:-Developer ID Application: Jeffrey Dickey (4993Y37DX6)}"
release_args=()
# --options runtime and --timestamp are what the notary service requires.
[[ $identity == - ]] || release_args=(--options runtime --timestamp)

fail() {
	echo "::error::$1" >&2
	exit 1
}

# Keep the options in step with crates/mise-system/build.rs and build.rs, which
# sign the same apps when a tag is built from source.
sign_app() {
	local app="$1" identifier="$2" expected="$3" files
	files="$(cd "$app" && find . ! -type d ! -path './Contents/_CodeSignature/*' | LC_ALL=C sort | tr '\n' ' ')"
	[[ $files == "$expected " ]] || fail "unexpected files in $app: $files"
	[[ -z "$(find "$app" -type l)" ]] || fail "unexpected link in $app"
	chmod 755 "$app"/Contents/MacOS/*
	/usr/bin/codesign --force --sign "$identity" --identifier "$identifier" \
		${release_args[@]+"${release_args[@]}"} "$app"
}

case "${1:-}" in
helpers)
	sign_app "$2/mise-notify.app" dev.jdx.mise.notifications \
		"./Contents/Info.plist ./Contents/MacOS/mise-notify ./Contents/Resources/mise.icns"
	sign_app "$2/mise-enclave.app" dev.jdx.mise.enclave \
		"./Contents/Info.plist ./Contents/MacOS/mise-enclave"
	;;
binary)
	archive="$(cd "$(dirname "$2")" && pwd)/$(basename "$2")"
	helpers="$(cd "$3" && pwd)"
	name="$4" commit="$5"
	mkdir -p "$6"
	out="$(cd "$6" && pwd)"
	work="$(mktemp -d)"
	trap 'rm -rf "$work"' EXIT
	cd "$work"
	tar -xf "$archive"
	[[ -f mise/bin/mise && -z "$(find mise -type l)" ]] || fail "unexpected contents of $archive"
	codesign -f ${release_args[@]+"${release_args[@]}"} --prefix dev.jdx. -s "$identity" mise/bin/mise
	[[ $identity == - ]] || "$here/notarize-macos.sh" "$work/mise/bin/mise"
	# Nobody has confirmed this release, so no file may look like one of it.
	"$here/pack-tarball.sh" "unreleased-$name"
	mv "unreleased-$name".tar.* "$out/"
	tar -cf "$out/helpers.tar" -C "$helpers" mise-notify.app mise-enclave.app
	cd "$out"
	echo "$commit $name" >COMMIT
	shasum -a 256 COMMIT helpers.tar "unreleased-$name".tar.* >SHA256SUMS
	;;
*) fail "usage: sign-macos.sh helpers|binary ..." ;;
esac
