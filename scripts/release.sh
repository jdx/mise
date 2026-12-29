#!/usr/bin/env bash
set -euxo pipefail

if [[ ${DRY_RUN:-0} == 1 && ${GITHUB_REF:-} == refs/tags/v* ]]; then
	echo "Refusing to assemble an unsigned release for a version tag" >&2
	exit 1
fi

echo "::group::Setup"
git config --global user.name mise-en-dev
git config --global user.email 123107610+mise-en-dev@users.noreply.github.com

BASE_DIR="$(pwd)"
MISE_VERSION=$(./scripts/get-version.sh)
RELEASE_DIR=releases
export BASE_DIR MISE_VERSION RELEASE_DIR
rm -rf "${RELEASE_DIR:?}/$MISE_VERSION"
mkdir -p "$RELEASE_DIR/$MISE_VERSION"

echo "::group::Build"
platforms=(
	linux-x64
	linux-x64-musl
	linux-arm64
	linux-arm64-musl
	linux-armv7
	linux-armv7-musl
	macos-x64
	macos-arm64
)
for platform in "${platforms[@]}"; do
	cp artifacts/*/"mise-$MISE_VERSION-$platform.tar.gz" "$RELEASE_DIR/$MISE_VERSION/mise-$MISE_VERSION-$platform.tar.gz"
	cp artifacts/*/"mise-$MISE_VERSION-$platform.tar.xz" "$RELEASE_DIR/$MISE_VERSION/mise-$MISE_VERSION-$platform.tar.xz"
	cp artifacts/*/"mise-$MISE_VERSION-$platform.tar.zst" "$RELEASE_DIR/$MISE_VERSION/mise-$MISE_VERSION-$platform.tar.zst"
	if [[ ${DRY_RUN:-0} != 1 ]]; then
		zipsign sign tar "$RELEASE_DIR/$MISE_VERSION/mise-$MISE_VERSION-$platform.tar.gz" ~/.zipsign/mise.priv
		zipsign verify tar "$RELEASE_DIR/$MISE_VERSION/mise-$MISE_VERSION-$platform.tar.gz" "$BASE_DIR/zipsign.pub"
	fi
	cp "$RELEASE_DIR/$MISE_VERSION/mise-$MISE_VERSION-$platform.tar.gz" "$RELEASE_DIR/mise-latest-$platform.tar.gz"
	cp "$RELEASE_DIR/$MISE_VERSION/mise-$MISE_VERSION-$platform.tar.xz" "$RELEASE_DIR/mise-latest-$platform.tar.xz"
	cp "$RELEASE_DIR/$MISE_VERSION/mise-$MISE_VERSION-$platform.tar.zst" "$RELEASE_DIR/mise-latest-$platform.tar.zst"
	tar -xvzf "$RELEASE_DIR/$MISE_VERSION/mise-$MISE_VERSION-$platform.tar.gz"
	cp -v mise/bin/mise "$RELEASE_DIR/mise-latest-$platform"
	cp -v mise/bin/mise "$RELEASE_DIR/$MISE_VERSION/mise-$MISE_VERSION-$platform"
done

# Best-effort platforms: built without e2e coverage by a job that may fail
# without blocking the release, so ship them only when their build succeeded.
# They get no mise-latest-* aliases, which a release that skipped them would
# leave pointing at an older version.
best_effort_platforms=(
	freebsd-x64
)
for platform in "${best_effort_platforms[@]}"; do
	if ! compgen -G "artifacts/*/mise-$MISE_VERSION-$platform.tar.gz" >/dev/null; then
		echo "::warning::no $platform build for $MISE_VERSION; releasing without it"
		continue
	fi
	for extension in tar.gz tar.xz tar.zst; do
		cp artifacts/*/"mise-$MISE_VERSION-$platform.$extension" "$RELEASE_DIR/$MISE_VERSION/mise-$MISE_VERSION-$platform.$extension"
	done
	if [[ ${DRY_RUN:-0} != 1 ]]; then
		zipsign sign tar "$RELEASE_DIR/$MISE_VERSION/mise-$MISE_VERSION-$platform.tar.gz" ~/.zipsign/mise.priv
		zipsign verify tar "$RELEASE_DIR/$MISE_VERSION/mise-$MISE_VERSION-$platform.tar.gz" "$BASE_DIR/zipsign.pub"
	fi
	tar -xvzf "$RELEASE_DIR/$MISE_VERSION/mise-$MISE_VERSION-$platform.tar.gz"
	cp -v mise/bin/mise "$RELEASE_DIR/$MISE_VERSION/mise-$MISE_VERSION-$platform"
done

windows_platforms=(
	windows-arm64
	windows-x64
)
for platform in "${windows_platforms[@]}"; do
	cp artifacts/*/"mise-$MISE_VERSION-$platform.zip" "$RELEASE_DIR/$MISE_VERSION/mise-$MISE_VERSION-$platform.zip"
	if [[ ${DRY_RUN:-0} != 1 ]]; then
		zipsign sign zip "$RELEASE_DIR/$MISE_VERSION/mise-$MISE_VERSION-$platform.zip" ~/.zipsign/mise.priv
		zipsign verify zip "$RELEASE_DIR/$MISE_VERSION/mise-$MISE_VERSION-$platform.zip" "$BASE_DIR/zipsign.pub"
	fi
	cp "$RELEASE_DIR/$MISE_VERSION/mise-$MISE_VERSION-$platform.zip" "$RELEASE_DIR/mise-latest-$platform.zip"
	unzip -p "$RELEASE_DIR/$MISE_VERSION/mise-$MISE_VERSION-$platform.zip" mise/bin/mise.exe >"$RELEASE_DIR/$MISE_VERSION/mise-$MISE_VERSION-$platform.exe"
	cp "$RELEASE_DIR/$MISE_VERSION/mise-$MISE_VERSION-$platform.exe" "$RELEASE_DIR/mise-latest-$platform.exe"
done

sign_checksums() {
	if [[ ${DRY_RUN:-0} != 1 ]]; then
		gpg --clearsign -u 8B81C9D17413A06D <SHASUMS256.txt >SHASUMS256.asc
		gpg --clearsign -u 8B81C9D17413A06D <SHASUMS512.txt >SHASUMS512.asc
		minisign -WSs "$BASE_DIR/minisign.key" -p "$BASE_DIR/minisign.pub" -m SHASUMS256.txt SHASUMS512.txt </dev/zero
	fi
}

echo "::group::Checksums"
pushd "$RELEASE_DIR"
cp mise-latest-linux-x64 mise-latest-linux-amd64
cp mise-latest-macos-x64 mise-latest-macos-amd64
sha256sum ./mise-latest-* >SHASUMS256.txt
sha512sum ./mise-latest-* >SHASUMS512.txt
sign_checksums
popd

pushd "$RELEASE_DIR/$MISE_VERSION"
sha256sum ./* >SHASUMS256.txt
sha512sum ./* >SHASUMS512.txt
sign_checksums
popd

echo "::group::install.sh"
./scripts/render-install.sh >"$RELEASE_DIR"/install.sh
chmod +x "$RELEASE_DIR"/install.sh
shellcheck "$RELEASE_DIR"/install.sh
if [[ ${DRY_RUN:-0} != 1 ]]; then
	gpg -u 8B81C9D17413A06D --output "$RELEASE_DIR"/install.sh.sig --sign "$RELEASE_DIR"/install.sh
	minisign -WSs "$BASE_DIR/minisign.key" -p "$BASE_DIR/minisign.pub" -m "$RELEASE_DIR"/install.sh </dev/zero
	cp "$RELEASE_DIR"/{install.sh.sig,install.sh.minisig} "$RELEASE_DIR/$MISE_VERSION"
fi
cp "$RELEASE_DIR"/install.sh "$RELEASE_DIR/$MISE_VERSION"

echo "::group::install.ps1"
cp "$BASE_DIR/packaging/standalone/install.ps1" "$RELEASE_DIR"/install.ps1
if [[ ${DRY_RUN:-0} != 1 ]]; then
	gpg -u 8B81C9D17413A06D --output "$RELEASE_DIR"/install.ps1.sig --sign "$RELEASE_DIR"/install.ps1
	minisign -WSs "$BASE_DIR/minisign.key" -p "$BASE_DIR/minisign.pub" -m "$RELEASE_DIR"/install.ps1 </dev/zero
	cp "$RELEASE_DIR"/{install.ps1.sig,install.ps1.minisig} "$RELEASE_DIR/$MISE_VERSION"
fi
cp "$RELEASE_DIR"/install.ps1 "$RELEASE_DIR/$MISE_VERSION"

echo "::group::mise.run scripts"
./scripts/render-mise-run.sh

if [[ ${DRY_RUN:-0} == 1 ]]; then
	exit 0
fi

echo "::group::Sign source tarball"
TMP_FILE="$(mktemp)"
curl -L -o "$TMP_FILE" "https://github.com/jdx/mise/archive/refs/tags/$MISE_VERSION.tar.gz"
gpg --detach-sign -u 8B81C9D17413A06D <"$TMP_FILE" >"$RELEASE_DIR/$MISE_VERSION/$MISE_VERSION.tar.gz.sig"
rm "$TMP_FILE"

# Publishing is now done after GitHub release is created
