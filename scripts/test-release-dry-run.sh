#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"
export HOME="$work" GIT_CONFIG_GLOBAL="$work/.gitconfig" DRY_RUN=1 GITHUB_REF=refs/heads/main
mkdir -p artifacts/test mise/bin bin
ln -s "$root/scripts" scripts
ln -s "$root/packaging" packaging
echo 'version = "2026.1.0"' >Cargo.toml

# Signing and fetching a source archive must never happen during a dry run.
for tool in gpg minisign zipsign curl; do
	printf '#!/bin/sh\necho "$0" >>"$HOME/signing-attempts"\nexit 1\n' >"bin/$tool"
	chmod +x "bin/$tool"
done
export PATH="$work/bin:$PATH"
echo fixture >mise/bin/mise
tar czf fixture.tar.gz mise
for platform in linux-{x64,arm64,armv7}{,-musl} macos-{x64,arm64}; do
	for ext in gz xz zst; do
		cp fixture.tar.gz "artifacts/test/mise-v2026.1.0-$platform.tar.$ext"
	done
done
cp mise/bin/mise mise/bin/mise.exe
for arch in x64 arm64; do
	zip -q "artifacts/test/mise-v2026.1.0-windows-$arch.zip" mise/bin/mise.exe
done

scripts/release.sh
test -s releases/v2026.1.0/install.sh
test -s releases/v2026.1.0/install.ps1
grep -q 'mise-v2026.1.0-windows-arm64.exe' releases/v2026.1.0/SHASUMS256.txt
test ! -e releases/v2026.1.0/SHASUMS256.asc
if GITHUB_REF=refs/tags/v2026.1.0 scripts/release.sh 2>tag-error; then
	echo 'Expected unsigned tag release to fail' >&2
	exit 1
fi

grep -q 'Refusing to assemble an unsigned release' tag-error
test ! -e signing-attempts

# A real tag must stop if it cannot sign the archive.
if DRY_RUN=0 GITHUB_REF=refs/tags/v2026.1.0 scripts/release.sh; then
	echo 'Expected signing failure to stop release assembly' >&2
	exit 1
fi
grep -q '/zipsign$' signing-attempts
