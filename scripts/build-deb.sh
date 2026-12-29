#!/usr/bin/env bash
set -euxo pipefail

MISE_VERSION=$(./scripts/get-version.sh)

mkdir -p mise/lib
cat >mise/lib/mise-self-update-instructions.toml <<'TOML'
message = "To update mise from the APT repository, run:\n\n  sudo apt update && sudo apt install --only-upgrade mise\n"
TOML

tar -xvJf "dist/mise-$MISE_VERSION-linux-x64.tar.xz"
fpm -s dir -t deb \
	--name mise \
	--license MIT \
	--version "${MISE_VERSION#v*}" \
	--architecture amd64 \
	--description "Dev tools, env vars, and tasks in one CLI" \
	--url "https://github.com/jdx/mise" \
	--maintainer "Jeff Dickey @jdx" \
	mise/bin/mise=/usr/bin/mise \
	mise/lib/mise-self-update-instructions.toml=/usr/lib/mise/mise-self-update-instructions.toml \
	mise/man/man1/mise.1=/usr/share/man/man1/mise.1 \
	completions/mise.bash=/usr/share/bash-completion/completions/mise \
	completions/_mise=/usr/share/zsh/site-functions/_mise \
	completions/mise.fish=/usr/share/fish/vendor_completions.d/mise.fish

tar -xvJf "dist/mise-$MISE_VERSION-linux-arm64.tar.xz"
fpm -s dir -t deb \
	--name mise \
	--license MIT \
	--version "${MISE_VERSION#v*}" \
	--architecture arm64 \
	--description "Dev tools, env vars, and tasks in one CLI" \
	--url "https://github.com/jdx/mise" \
	--maintainer "Jeff Dickey @jdx" \
	mise/bin/mise=/usr/bin/mise \
	mise/lib/mise-self-update-instructions.toml=/usr/lib/mise/mise-self-update-instructions.toml \
	mise/man/man1/mise.1=/usr/share/man/man1/mise.1 \
	completions/mise.bash=/usr/share/bash-completion/completions/mise \
	completions/_mise=/usr/share/zsh/site-functions/_mise \
	completions/mise.fish=/usr/share/fish/vendor_completions.d/mise.fish

mkdir -p dist/deb/pool/main
cp -v ./*.deb dist/deb/pool/main
mkdir -p dist/deb/dists/stable/main/binary-amd64
mkdir -p dist/deb/dists/stable/main/binary-arm64
cd dist/deb
dpkg-scanpackages --arch amd64 pool/ >dists/stable/main/binary-amd64/Packages
dpkg-scanpackages --arch arm64 pool/ >dists/stable/main/binary-arm64/Packages
gzip -9c <dists/stable/main/binary-amd64/Packages >dists/stable/main/binary-amd64/Packages.gz
gzip -9c <dists/stable/main/binary-arm64/Packages >dists/stable/main/binary-arm64/Packages.gz
cd ../..

cd dist/deb/dists/stable
"$GITHUB_WORKSPACE/packaging/deb/generate-release.sh" >Release
if [[ ${DRY_RUN:-0} != 1 ]]; then
	gpg -u 8B81C9D17413A06D -abs <Release >Release.gpg
	gpg -u 8B81C9D17413A06D -abs --clearsign <Release >InRelease
fi
cd "$GITHUB_WORKSPACE"
