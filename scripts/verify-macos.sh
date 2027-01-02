#!/usr/bin/env bash
# Check what sign-macos.sh made, before it is kept and before a tag uses it.
#   verify-macos.sh <dir> <name> <commit> <target>
#   verify-macos.sh helpers <dir>
# Fails unless the files belong to this commit, are complete, and the executable
# and both apps inside it are signed by us and the executable is notarized.
#
# MISE_SIGN_IDENTITY=- accepts ad hoc signatures, for local tests.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
team=4993Y37DX6
adhoc=
if [[ ${MISE_SIGN_IDENTITY:-} == - ]]; then
	if [[ ${GITHUB_REF:-} == refs/tags/* ]]; then
		echo "::error::ad hoc signatures are never accepted for a tag" >&2
		exit 1
	fi
	adhoc=1
fi

fail() {
	echo "::error::$1" >&2
	exit 1
}

# A Developer ID Application certificate of our team, issued by Apple.
requirement() {
	echo "=identifier \"$1\" and anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = \"$team\""
}

check_signature() {
	local path="$1" identifier="$2" details
	if [[ -n $adhoc ]]; then
		codesign --verify --strict -R "=identifier \"$identifier\"" "$path" || fail "$path has no valid signature"
		return
	fi
	codesign --verify --strict -R "$(requirement "$identifier")" "$path" ||
		fail "$path isn't signed with our Developer ID as $identifier"
	details="$(codesign --display --verbose=4 "$path" 2>&1)"
	grep -E '^CodeDirectory .*flags=.*runtime' <<<"$details" >/dev/null || fail "$path has no hardened runtime"
	grep '^Timestamp=' <<<"$details" >/dev/null || fail "$path has no secure timestamp"
}

check_helpers() {
	check_signature "$1/mise-notify.app" dev.jdx.mise.notifications
	check_signature "$1/mise-enclave.app" dev.jdx.mise.enclave
}

if [[ $1 == helpers ]]; then
	check_helpers "$2"
	exit
fi

dir="$(cd "$1" && pwd)"
name="$2" commit="$3" target="$4"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

cd "$dir"
archives=("unreleased-$name.tar.gz" "unreleased-$name.tar.xz" "unreleased-$name.tar.zst")
files=(COMMIT helpers.tar "${archives[@]}")
[[ "$(cat COMMIT)" == "$commit $name" ]] || fail "these files are for $(cat COMMIT), not for $commit $name"
[[ "$(awk '{print $2}' SHA256SUMS | LC_ALL=C sort)" == "$(printf '%s\n' "${files[@]}" | LC_ALL=C sort)" ]] ||
	fail "SHA256SUMS doesn't list exactly the expected files"
shasum -a 256 -c SHA256SUMS || fail "a checksum is wrong"

for archive in "${archives[@]}"; do
	mkdir "$work/$archive"
	tar -xf "$archive" -C "$work/$archive"
	diff -r "$work/${archives[0]}" "$work/$archive" || fail "$archive differs from ${archives[0]}"
done
binary="$work/${archives[0]}/mise/bin/mise"
case "$target" in
aarch64-apple-darwin) arch=arm64 ;;
x86_64-apple-darwin) arch=x86_64 ;;
*) fail "unexpected target $target" ;;
esac
[[ "$(lipo -archs "$binary")" == "$arch" ]] || fail "the executable isn't for $arch"
check_signature "$binary" dev.jdx.mise

if [[ -z $adhoc ]]; then
	# Asks Apple for the ticket, which can take a moment to appear.
	for attempt in 1 2 3 4 5 6; do
		if codesign --verify --check-notarization -R "=notarized" "$binary"; then break; fi
		[[ $attempt != 6 ]] || fail "Apple has no notarization ticket for the executable"
		sleep 20
	done
fi

# The apps next to the archives only say what to look for. What is checked is
# rebuilt from the bytes inside the executable.
mkdir "$work/helpers"
tar -xf helpers.tar -C "$work/helpers"
/usr/bin/python3 -I "$here/extract-macos-helpers.py" "$binary" "$work/helpers" "$work/embedded" ||
	fail "the executable doesn't contain the signed apps"
check_helpers "$work/embedded"
echo "$name for $commit is complete and signed"
