#!/usr/bin/env bash
# Have Apple notarize a signed executable, and fail unless it was accepted.
#   notarize-macos.sh <executable>
#
# Signing settles who built the binary; notarization is what Gatekeeper
# demands once an archive carries the quarantine bit, which is to say
# whenever someone downloads it in a browser rather than with curl.
# Without a ticket it is blocked behind a "cannot be verified" dialog that
# only a deliberate override gets past.
#
# The ticket lives on Apple's side and is keyed to the binary's cdhash, so
# nothing here rewrites the binary -- stapling would, but `stapler` only
# writes into bundles, disk images, and installer packages, and this is a
# bare Mach-O in an archive. Gatekeeper resolves the ticket online instead.
set -euo pipefail

binary="$1"

if [ -z "${APPLE_API_KEY_P8:-}" ] || [ -z "${APPLE_API_KEY_ID:-}" ] || [ -z "${APPLE_API_ISSUER_ID:-}" ]; then
	echo "::error title=Notarization credentials missing::App Store Connect credentials are required for macOS releases."
	exit 1
fi

# Outside the workspace, so no later step can sweep the key into an
# artifact, and removed even when notarization fails.
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
printf '%s' "$APPLE_API_KEY_P8" | base64 --decode >"$work/key.p8"

# Apple rejects a binary without the hardened runtime or a secure
# timestamp. Naming a missing one here turns an opaque Invalid verdict
# into a diagnosis; Apple stays the authority on whether to accept.
details="$(codesign --display --verbose=4 "$binary" 2>&1 || true)"
case "$details" in
*runtime*) ;;
*) echo "::warning title=No hardened runtime::$binary is signed without --options runtime, which Apple requires; expect an Invalid verdict below." ;;
esac
case "$details" in
*Timestamp=*) ;;
*) echo "::warning title=No secure timestamp::$binary carries no secure timestamp, which Apple requires; expect an Invalid verdict below." ;;
esac

# notarytool takes a container, never a bare executable. A copy is fine: a
# Mach-O carries its signature inline, so the cdhash the ticket is keyed to
# is the one that ships.
mkdir "$work/stage"
cp "$binary" "$work/stage/"
ditto -c -k --norsrc --noextattr "$work/stage" "$work/submission.zip"

# `--wait` is not a gate on its own: it can return zero on an Invalid
# submission, so the reported status is what decides. plutil reads
# JSON and ships with macOS, which keeps this off jq.
result="$(xcrun notarytool submit "$work/submission.zip" \
	--key "$work/key.p8" \
	--key-id "$APPLE_API_KEY_ID" \
	--issuer "$APPLE_API_ISSUER_ID" \
	--output-format json \
	--timeout 30m \
	--wait)"
echo "$result"

status="$(printf '%s' "$result" | plutil -extract status raw -o - -)"
id="$(printf '%s' "$result" | plutil -extract id raw -o - -)"
if [ "$status" != "Accepted" ]; then
	echo "::error::notarization returned $status for submission $id"
	xcrun notarytool log "$id" \
		--key "$work/key.p8" \
		--key-id "$APPLE_API_KEY_ID" \
		--issuer "$APPLE_API_ISSUER_ID" || true
	exit 1
fi
echo "notarized: submission $id"
