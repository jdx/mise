#!/usr/bin/env bash
# Tests of `nix:` tools that mise builds, with a small nixpkgs of their own. The builder is
# the static BusyBox that nixpkgs starts from, which the cache has (89 kB).
detect_platform
[[ $MISE_PLATFORM == linux-x64 ]] || exit 0
if ! bwrap --ro-bind / / --dev /dev --proc /proc --unshare-all true 2>/dev/null; then
  echo "skipping: local Nix builds need a working Bubblewrap sandbox"
  exit 0
fi
require_cmd python3
export MISE_EXPERIMENTAL=1 MISE_NIX_INDEX=nixpkgs MISE_LOCKFILE=1
# The store path of the harness directory is too long to relocate into.
nix_tmp=$(mktemp -d /tmp/mn.XXXXXX)
export MISE_NIX_ROOT="$nix_tmp"
trap 'chmod -R u+w "$nix_tmp" && rm -rf "$nix_tmp"' EXIT
mkdir -p "$MISE_DATA_DIR"
chmod 700 "$MISE_DATA_DIR"

# Use a nixpkgs whose sample has this version. The second argument is the hash of the Go
# modules of its gotool.
nixpkgs() {
  MISE_NIXPKGS_NAR="$PWD/source-$1.nar"
  MISE_NIXPKGS_NAR_HASH="$(
    python3 - "$MISE_NIXPKGS_NAR" "$1" "${2:-sha256-5xyEKZG1fogU7M2y+W6UH5pztscu77ZwIyLdGwMjrdU=}" <<'PY'
import base64, hashlib, io, sys, tarfile
from pathlib import Path

module = """{ system, config, overlays }:
let
  busybox = derivation {
    inherit system;
    name = "busybox";
    builder = "/unused";
    outputHashMode = "recursive";
    outputHashAlgo = "sha256";
    outputHash = "1m08r8mq0k8fv7nccf3f7x4116dd4appcs2zm4zmccy10jfw9d22";
  };
  # What nixpkgs does with an unfree package.
  unfree = pname: license: script:
    let pkg = sh "${pname}-1" script // { inherit pname; version = "1"; meta = { inherit license; mainProgram = "sample"; }; };
    in if (config.allowUnfreePredicate or (_: false)) pkg then pkg
      else throw "Refusing to evaluate package '${pname}-1' because it has an unfree license";
  driver = unfree "mise-e2e-driver" "mine" "echo from an unfree driver > $out";
  sh = shWith { };
  shWith = extra: name: script: derivation (extra // {
    inherit system name;
    builder = busybox;
    args = [ "sh" "-c" script ];
    # The sandbox takes its /bin/sh from here.
    stdenv = derivation {
      inherit system;
      name = "mise-e2e-stdenv";
      builder = busybox;
      args = [ "sh" "-c" "echo > $out" ];
      shell = busybox;
    };
  });
  # The name of an output, as nixpkgs' netcat is libressl's `nc`.
  partOf = name: text: (shWith { outputs = [ "out" "part" ]; } name (bb + ''
    b mkdir -p $out/bin $out/share $part/bin $part/share
    echo the whole > $out/share/data
    echo ${text} > $part/share/data
    b tar xf ${./sample.tar} -C $part/bin
    b tar xf ${./sample.tar} -C $out/bin
  '')).part // { version = "1"; outputSpecified = true; };
  goModules = derivation {
    inherit system;
    name = "mise-e2e-gotool-1-go-modules";
    # Nothing runs this: mise reads what it would do from the phases of buildGoModule.
    builder = "${busybox}/bin/sh";
    args = [ "-e" ./default-builder.sh ];
    src = ./go;
    outputHash = "MODULES";
    outputHashMode = "recursive";
    outputHashAlgo = "sha256";
    nativeBuildInputs = [ (derivation { inherit system; name = "go-1.24.0"; builder = "/unused"; }) ];
    dontFixup = true;
    configurePhase = ''
      runHook preConfigure
      export GOCACHE=$TMPDIR/go-cache
      export GOPATH="$TMPDIR/go"
      cd "./"
      runHook postConfigure
    '';
    buildPhase = ''
      runHook preBuild
      if [ -d vendor ]; then
        echo "vendor folder exists, please set 'vendorSha256 = null;' in your expression"
        exit 10
      fi
      go mod vendor
      mkdir -p vendor
      runHook postBuild
    '';
    installPhase = ''
      runHook preInstall
      cp -r --reflink=auto vendor $out
      runHook postInstall
    '';
  };
  crowd = name: count: shWith {
    parts = builtins.genList (n: sh "mise-e2e-${name}-${toString n}" "echo > $out") count;
  } "mise-e2e-${name}-1" (bb + ''
    b mkdir -p $out/bin $out/share
    echo ${name} > $out/share/data
    b tar xf ${./sample.tar} -C $out/bin
  '') // { version = "1"; meta.mainProgram = "sample"; };
  bb = "b() { ${busybox} \\"$@\\"; }; ";
in {
  sample = sh "mise-e2e-sample-VERSION" (bb + ''
    b mkdir -p $out/bin $out/share
    echo from the package > $out/share/data
    b tar xf ${./sample.tar} -C $out/bin
  '') // { version = "VERSION"; meta.mainProgram = "sample"; };
  # Not in nixpkgs on the other platforms.
  linux-x64-only = if system != "x86_64-linux" then null else sh "mise-e2e-linux-x64-only-1" (bb + ''
    b mkdir -p $out/bin $out/share
    echo only here > $out/share/data
    b tar xf ${./sample.tar} -C $out/bin
  '') // { version = "1"; meta.mainProgram = "sample"; };
  part = partOf "mise-e2e-whole-1" "a part";
  # With the packages that only they need and the stdenv: 100 and 120 builds.
  hundred = crowd "hundred" 98;
  more = crowd "more" 118;
  # Free, but it needs the unfree driver.
  unfree-part = partOf "mise-e2e-unfree-whole-1" "a part of ${driver}";
  # As buildGoModule makes it, for what mise reads of it.
  gotool = sh "mise-e2e-gotool-1" (bb + ''
    b mkdir -p $out/bin $out/share
    read line < ${goModules}/modules.txt
    echo "$line" > $out/share/data
    b tar xf ${./sample.tar} -C $out/bin
  '') // { version = "1"; meta.mainProgram = "sample"; };
  # Needs the same modules and is never done.
  gotool-endless = sh "mise-e2e-gotool-endless-1" "read line < ${goModules}/modules.txt; while :; do :; done"
    // { version = "1"; };
  # Its source is a repository with a submodule, as nixpkgs' fetchgit gets it. mise reads what
  # to do from the attributes, and knows fetchgit by its builder.sh, which the test provides.
  git-source =
    let source = derivation {
      inherit system;
      name = "mise-e2e-git-source";
      builder = "${busybox}/bin/sh";
      args = [ "-e" (builtins.path { path = ./fetchgit.sh; name = "builder.sh"; }) ];
      fetcher = builtins.path { path = ./fetchgit.sh; name = "nix-prefetch-git"; };
      url = "https://github.com/tmux-plugins/tpm.git";
      rev = "e261deb1b47614eed3400089ce7197dc68acc4eb";
      fetchSubmodules = true;
      outputHash = "sha256-ce/gJXiXD+HOxGIeXwBhrt166CiVEJxDKSU7gbhswIA=";
      outputHashMode = "recursive";
      outputHashAlgo = "sha256";
    }; in sh "mise-e2e-git-tool-1" (bb + ''
      b mkdir -p $out/bin $out/share
      read line < ${source}/lib/tmux-test/README.md
      echo "$line" > $out/share/data
      b tar xf ${./sample.tar} -C $out/bin
    '') // { version = "1"; meta.mainProgram = "sample"; };
  licensed = unfree "mise-e2e-licensed" [ { fullName = "Example Source License 1.1"; } ] (bb + ''
    b mkdir -p $out/bin $out/share
    read line < ${driver}
    echo "$line" > $out/share/data
    b tar xf ${./sample.tar} -C $out/bin
  '');
  # Free, but on Linux arm64 it needs the unfree driver.
  mixed = sh "mise-e2e-mixed-1" (bb + ''
    b mkdir -p $out/bin $out/share
    echo ${if system == "aarch64-linux" then "${driver}" else "free"} > $out/share/data
    b tar xf ${./sample.tar} -C $out/bin
  '') // { version = "1"; meta.mainProgram = "sample"; };
  # Free in version 1.0 only.
  relicensed = (if "VERSION" == "1.0" then sh "mise-e2e-relicensed-1.0" else unfree "mise-e2e-relicensed" "New License") (bb + ''
    b mkdir -p $out/bin $out/share
    echo relicensed > $out/share/data
    b tar xf ${./sample.tar} -C $out/bin
  '') // { version = "VERSION"; meta.mainProgram = "sample"; };
  insecure = throw "Refusing to evaluate package 'insecure-1' because it is marked as insecure";
  # Its license is not what is in the way.
  unfree-insecure = let pkg = { pname = "mise-e2e-both"; meta.license = "mine"; }; in
    if (config.allowUnfreePredicate or (_: false)) pkg
    then throw "Refusing to evaluate package 'mise-e2e-both-1' because it is marked as insecure"
    else throw "Refusing to evaluate package 'mise-e2e-both-1' because it has an unfree license";
  library = sh "mise-e2e-library-1" (bb + "b mkdir -p $out/bin; echo > $out/bin/readme")
    // { version = "1"; };
  endless = sh "mise-e2e-endless-1" "echo it runs; while :; do :; done" // { version = "1"; };
  broken = sh "mise-e2e-broken-1" "for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29; do echo line $i; done; echo '@nix { \\\"action\\\": \\\"setPhase\\\" }'; echo it does not compile; exit 3" // { version = "1"; };
}""".replace("VERSION", sys.argv[2]).replace("MODULES", sys.argv[3])
# This BusyBox has no chmod, but its tar unpacks a program with its mode.
program = f"""#!/nix/store/p9wzypb84a60ymqnhqza17ws0dvlyprg-busybox sh
echo sample {sys.argv[2]}
read line < ${{0%/*}}/../share/data; echo "$line"
""".encode()
gomod = """module example.org/tool

go 1.21

require github.com/google/shlex v0.0.0-20191202100458-e7afc7fbc510
"""
gosum = """github.com/google/shlex v0.0.0-20191202100458-e7afc7fbc510 h1:El6M4kTTCOh6aBiKaUGG7oYTSPP8MxqL4YI3kZKwcP4=
github.com/google/shlex v0.0.0-20191202100458-e7afc7fbc510/go.mod h1:pupxD2MaaD3pAXIBCelhxNneeOaAeabZDe5s4K6zSpQ=
"""
main = """package main

import _ "github.com/google/shlex"

func main() {}
"""
info = tarfile.TarInfo("sample")
info.mode, info.size = 0o755, len(program)
archive = io.BytesIO()
with tarfile.open(fileobj=archive, mode="w") as tar:
    tar.addfile(info, io.BytesIO(program))

files = {
    "default-builder.sh": "",
    "default.nix": module,
    "fetchgit.sh": Path("fetchgit.sh").read_bytes() if Path("fetchgit.sh").exists() else "",
    "go": {"go.mod": gomod, "go.sum": gosum, "main.go": main},
    "sample.tar": archive.getvalue(),
}

def node(content):
    if not isinstance(content, dict):
        return ["(", "type", "regular", "contents", content, ")"]
    entries = [["entry", "(", "name", name, "node", *node(child), ")"]
               for name, child in content.items()]
    return ["(", "type", "directory", *sum(entries, []), ")"]

nar = bytearray()
for token in ["nix-archive-1", *node(files)]:
    data = token.encode() if isinstance(token, str) else token
    nar += len(data).to_bytes(8, "little") + data + bytes(-len(data) % 8)
Path(sys.argv[1]).write_bytes(nar)
# The same files for a flake.
def unpack(path, content):
    if isinstance(content, dict):
        path.mkdir(exist_ok=True)
        for name, child in content.items():
            unpack(path / name, child)
    else:
        path.write_bytes(content.encode() if isinstance(content, str) else content)

unpack(Path(sys.argv[1]).with_suffix(""), files)
print("sha256-" + base64.b64encode(hashlib.sha256(nar).digest()).decode())
PY
  )"
  export MISE_NIXPKGS_NAR MISE_NIXPKGS_NAR_HASH
}
# Ask for the tool $1 with the options $2 in version $3.
tool() {
  printf '[tools]\n"nix:%s" = { version = "%s"%s }\n' "$1" "${3:-latest}" "${2:-}" >mise.toml
}

# mise deletes builds only in its own store, so use one. It is in a home directory with a
# short path. $local_builds has the builds, $records what is known of them, and $slot the
# versions of sample.
own_store() {
  home="$nix_tmp/h"
  unset MISE_NIX_ROOT
  export HOME="$home" MISE_DATA_DIR="$home/data"
  mkdir -m 700 "$home" "$MISE_DATA_DIR"
  local_builds="$home/.mpkg/runtime/local"
  # shellcheck disable=SC2034 # The tests use both.
  records="$home/.mpkg/runtime/builds" slot="$MISE_DATA_DIR/installs/nix-sample"
}
# Count everything that only builds need, in all generations.
inputs() {
  find "$local_builds" -path '*/store/*' -o -path '*/builds/*' | wc -l
}
# Ask for version $1 of sample, built here.
want() {
  nixpkgs "$1"
  tool sample ", build = true" "$1"
}
