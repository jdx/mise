#!/usr/bin/env bash
# Write the flake that release builds are profiled on to a new directory.
#
# It needs no network, takes no inputs and builds nothing. The .nix files beside
# this script use what dominates a nixpkgs evaluation: a package set as a fixed
# point, overlays, callPackage, overrides, a module system and derivations.
# jdix trains its own releases on the same code (scripts/pgo there).
set -euo pipefail

if [ "$#" -ne 1 ]; then
	echo "usage: $0 <directory>" >&2
	exit 1
fi
out=$1
mkdir -p "$out/pkgs"
cp "$(dirname "$0")"/*.nix "$out/"

# Many small package files, so that reading and parsing get their real share.
for ((i = 0; i < 240; i++)); do
	dep=$((i / 2))
	other=$((i / 3))
	cat >"$out/pkgs/pkg$i.nix" <<NIX
# Package $i. A comment, because real packages have them.
{
  lib,
  mkDerivation,
  fetchurl,
  platform,
  base,
  pkg$dep,
  pkg${other}x ? null,
  enableShared ? true,
  enableTests ? !platform.isDarwin,
}:

mkDerivation rec {
  pname = "package-$i";
  version = "1.$i.$((i % 7))";

  src = fetchurl {
    url = "https://example.org/releases/\${pname}-\${version}.tar.gz";
    hash = "$(printf '%064x' "$((i + 1))")";
  };

  outputs = [
    "out"
    "dev"
  ];

  nativeBuildInputs = [ base ];
  buildInputs = [ base ]$([[ $dep == "$i" ]] || echo " ++ lib.optional enableShared pkg$dep");

  flags = [
    "--prefix=/usr"
    "--with-name=\${lib.escapeShellArg "it's \${pname}"}"
    (if enableShared then "--enable-shared" else "--disable-shared")
  ]
  ++ lib.optionals (lib.versionAtLeast version "1.$((i / 2))") [ "--new" ]
  ++ lib.optional enableTests "--enable-tests";

  env.CFLAGS = "-O2 -DVERSION=\"\${version}\"";

  postInstall = ''
    # Install the extra files.
    mkdir -p \$out/share/\${pname} \$dev/lib/pkgconfig
    for f in *.txt; do
      cp "\$f" "\$out/share/\${pname}/''\${f%.txt}"
    done
    substituteInPlace \$dev/lib/pkgconfig/\${pname}.pc \\
      --replace-fail "@version@" "\${version}"
  ''
  + lib.optionalString platform.isLinux ''
    patchelf --set-rpath \$out/lib \$out/bin/\${pname}
  '';

  meta = {
    description = "Package number $i";
    homepage = "https://example.org/\${pname}";
    license = [ "mit" ];
    platforms = [
      "x86_64-linux"
      "aarch64-linux"
      "aarch64-darwin"
    ];
  };
}
NIX
done
