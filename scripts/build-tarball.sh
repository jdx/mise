#!/usr/bin/env bash
set -euo pipefail

error() {
	echo "$@" >&2
	exit 1
}

RUST_TRIPLE=${1:-$(rustc -vV | grep ^host: | cut -d ' ' -f2)}
#region os/arch
get_os() {
	case "$RUST_TRIPLE" in
	*-apple-darwin*)
		echo "macos"
		;;
	*-windows-*)
		echo "windows"
		;;
	*-linux-*)
		echo "linux"
		;;
	*-freebsd)
		echo "freebsd"
		;;
	*)
		error "unsupported OS: $RUST_TRIPLE"
		;;
	esac
}

get_arch() {
	case "$RUST_TRIPLE" in
	aarch64-*)
		echo "arm64"
		;;
	arm*)
		echo "armv7"
		;;
	x86_64-*)
		echo "x64"
		;;
	universal2-*)
		echo "universal"
		;;
	*)
		error "unsupported arch: $RUST_TRIPLE"
		;;
	esac
}
get_suffix() {
	case "$RUST_TRIPLE" in
	*-musl | *-musleabi | *-musleabihf)
		echo "-musl"
		;;
	*)
		echo ""
		;;
	esac
}
#endregion

set -x
os=$(get_os)
arch=$(get_arch)
suffix=$(get_suffix)
version=$(./scripts/get-version.sh)
basename=mise-$version-$os-$arch$suffix

case "$os-$arch" in
linux-arm*)
	# don't use sccache
	unset RUSTC_WRAPPER
	;;
esac

features="rustls-native-roots,self_update,vfox/vendored-lua"
if [[ $os == "linux" || $os == "macos" ]]; then
	# The Nix backend only runs on Linux and macOS.
	features="$features,nix"
fi
if [[ $os == "linux" ]] && [[ $arch == "armv7" ]]; then
	features="$features,aws-lc-rs"
fi

if [[ $RUST_TRIPLE == "armv7-unknown-linux-gnueabihf" ]]; then
	# cross 0.2.5 uses Ubuntu 16.04 for this target, whose libclang 3.8 is
	# too old for aws-lc-sys bindgen. Cross.toml installs libclang 6 here.
	export LIBCLANG_PATH=/usr/lib/llvm-6.0/lib
	export BINDGEN_EXTRA_CLANG_ARGS_armv7_unknown_linux_gnueabihf="--sysroot=/usr/arm-linux-gnueabihf -isystem /usr/lib/llvm-6.0/lib/clang/6.0.1/include"
fi

if [[ $os == "macos" ]]; then
	# Targeting macOS 12+ makes ld emit chained fixups (LC_DYLD_CHAINED_FIXUPS),
	# which dyld applies lazily per page instead of eagerly interpreting ~170k
	# legacy rebase/bind opcodes on every launch. Measurably faster startup for
	# a binary this large. macOS 11 (EOL since 2023) cannot run these binaries.
	export MACOSX_DEPLOYMENT_TARGET=${MACOSX_DEPLOYMENT_TARGET:-12.0}
	# The notification and Secure Enclave helpers are embedded as complete signed
	# apps. Local builds use an ad-hoc identity; release builds use the same
	# Developer ID certificate as the outer mise binary so macOS can validate them
	# after extraction.
	if [[ ${DRY_RUN:-0} == 1 ]]; then
		export MISE_NOTIFICATION_SIGN_IDENTITY=-
	else
		export MISE_NOTIFICATION_SIGN_IDENTITY="Developer ID Application: Jeffrey Dickey (4993Y37DX6)"
	fi
fi

# release-macos.yml builds in steps, so that the signing key is never in a job that
# compiles. `helpers` only makes the two apps, for its signing job. `compile`
# embeds the signed ones from MISE_MACOS_HELPERS_DIR and leaves the executable
# unsigned. Without a step, everything happens here, with the key.
macos_step=${MISE_MACOS_STEP:-}
case "$os:$macos_step" in
*: | macos:compile) ;;
macos:helpers)
	# The build scripts make the apps, and checking is enough to run those.
	messages=$(mktemp)
	MISE_NOTIFICATION_SIGN_IDENTITY=- cargo check --profile=serious --target "$RUST_TRIPLE" --ignore-rust-version \
		--no-default-features --features "$features" --message-format=json-render-diagnostics >"$messages"
	rm -rf dist/helpers
	mkdir -p dist/helpers
	for app in mise-notify mise-enclave; do
		found=
		while IFS= read -r out_dir; do
			if [[ -s "$out_dir/$app.app/Contents/MacOS/$app" ]]; then
				found="$out_dir/$app.app"
			fi
		done < <(jq -r 'select(.reason == "build-script-executed") | .out_dir' "$messages")
		[[ -n $found ]] || error "the build scripts made no $app.app"
		ditto "$found" "dist/helpers/$app.app"
	done
	rm "$messages"
	exit 0
	;;
*) error "unsupported MISE_MACOS_STEP for $os: $macos_step" ;;
esac

case "$RUST_TRIPLE" in
*-linux-gnu | *-linux-gnueabihf)
	# Link the executable at a fixed address instead of as a PIE, so the
	# dynamic loader has no pointers to patch at startup (see link_without_pie
	# in build.rs). About halves the run time of short commands like hook-env.
	export MISE_NO_PIE=1
	;;
esac

if [[ $os == "linux" || $os == "freebsd" ]] && command -v docker >/dev/null 2>&1; then
	# When the retry action's timeout kills a hung attempt it stops the cross
	# client but not its container, which keeps compiling and holds the target
	# directory lock against the next attempt. Each attempt runs on a
	# single-job runner, so any cross container still up is left over.
	stale_containers() {
		docker ps --format '{{.ID}} {{.Image}}' | awk '$2 ~ /cross-rs\/|^cross-custom/ {print $1}'
	}
	stale=$(stale_containers)
	if [[ -n $stale ]]; then
		echo "killing stale cross containers: $stale" >&2
		# shellcheck disable=SC2086
		docker kill $stale >/dev/null 2>&1 || true
		# One may have exited on its own before the kill; only a survivor
		# still holds the lock.
		stale=$(stale_containers)
		[[ -z $stale ]] || error "failed to stop stale cross containers: $stale"
	fi
fi

if [[ -n ${MISE_BOLT:-} ]] && [[ -z ${MISE_PGO:-} ]]; then
	error "MISE_BOLT requires MISE_PGO so BOLT optimizes the PGO release binary"
fi

if [[ -n ${MISE_PGO:-} ]]; then
	# Profile-guided optimization: instrument, train against the hermetic
	# offline workload in scripts/pgo.bash, rebuild with the profile.
	# Only valid for targets whose binaries can execute on this machine.
	build_tool=cargo
	if [[ $os == "linux" ]]; then
		build_tool=cross
	fi
	MISE_PGO_BUILD_TOOL="$build_tool" MISE_PGO_TARGET="$RUST_TRIPLE" \
		bash scripts/pgo.bash --ignore-rust-version --no-default-features --features "$features"
elif [[ $os == "linux" || $os == "freebsd" ]]; then
	# FreeBSD is cross-compiled too, with the image Cross.toml pins.
	cross build --profile=serious --target "$RUST_TRIPLE" --ignore-rust-version --no-default-features --features "$features"
else
	cargo build --profile=serious --target "$RUST_TRIPLE" --ignore-rust-version --no-default-features --features "$features"
fi

# Use CARGO_TARGET_DIR if set, otherwise default to target
target_dir="${CARGO_TARGET_DIR:-target}"
binary_path="$target_dir/$RUST_TRIPLE/serious/mise"

if [[ -n ${MISE_BOLT:-} ]]; then
	case "$RUST_TRIPLE" in
	x86_64-unknown-linux-gnu)
		bash scripts/bolt.bash "$binary_path"
		;;
	*)
		error "BOLT is only enabled for the x86_64 Linux GNU release target: $RUST_TRIPLE"
		;;
	esac
fi

# GNU/Linux release binaries require glibc 2.18 or newer, matching the
# published v2026.9.10 binaries. Reject builds that require a newer version
# so toolchain and dependency updates cannot silently reduce compatibility.
# See docs/installing-mise.md for the policy on raising this minimum and
# instructions for using static musl builds on systems with older glibc.
GLIBC_FLOOR=2.18

case "$RUST_TRIPLE" in
*-linux-gnu | *-linux-gnueabihf)
	echo "Checking glibc compatibility (floor: $GLIBC_FLOOR)..."
	scripts/check-glibc.sh "$binary_path" "$GLIBC_FLOOR" "$RUST_TRIPLE"
	if ! readelf -h "$binary_path" | grep 'Type:.*EXEC' >/dev/null; then
		error "$binary_path is not linked non-PIE; MISE_NO_PIE did not reach build.rs"
	fi
	;;
esac
mkdir -p dist/mise/bin
mkdir -p dist/mise/man/man1
mkdir -p dist/mise/share/fish/vendor_conf.d
# Not `mise*`: that also matches mise.d, cargo's list of the files it compiled.
if [[ $os == "windows" ]]; then
	cp "$target_dir/$RUST_TRIPLE/serious/mise.exe" dist/mise/bin
else
	cp "$binary_path" dist/mise/bin
fi
cp README.md dist/mise/README.md
cp LICENSE dist/mise/LICENSE

if [[ $os != "windows" ]]; then
	cp {,dist/mise/}man/man1/mise.1
	cp {,dist/mise/}share/fish/vendor_conf.d/mise-activate.fish
fi

cd dist

if [[ $macos_step == compile ]]; then
	tar -cf unsigned-mise.tar mise
	exit 0
fi

if [[ $os == "macos" && ${DRY_RUN:-0} != 1 ]]; then
	# --options runtime and --timestamp are what the notary service requires;
	# without them a submission comes back Invalid.
	codesign -f --options runtime --timestamp --prefix dev.jdx. \
		-s "$MISE_NOTIFICATION_SIGN_IDENTITY" mise/bin/mise
fi

if [[ $os == "windows" ]]; then
	zip -r "$basename.zip" mise
	ls -oh "$basename.zip"
else
	../scripts/pack-tarball.sh "$basename"
fi
