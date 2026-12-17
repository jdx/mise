#!/usr/bin/env bash
# A directory NAR containing just default.nix. These derivations are only
# evaluated. There is no package payload, builder or network dependency.
require_cmd python3
export MISE_OFFLINE=1 MISE_NIX_INDEX=nixpkgs
export MISE_NIXPKGS_NAR="$PWD/source.nar"
export MISE_NIXPKGS_NAR_HASH="sha256-ah9juCwlQCJ8CvjVgYP8aGbD/x2O7NsxksBg1dv4Xqo="
python3 - <<'PY'
from pathlib import Path

module = """{ system, ... }:
let
  mk = name: version: derivation {
    inherit name system;
    builder = "/unused";
    outputs = [ "out" "bin" ];
  } // { inherit version; meta.mainProgram = name; };
in {
  jq = mk "jq" "1.8.2";
  sample = mk "sample" "2.3";
  shfmt = if system == "x86_64-linux" then mk "shfmt" "3.14.1" else throw "unsupported shfmt";
}"""
nar = bytearray()
for token in ["nix-archive-1", "(", "type", "directory", "entry", "(", "name",
              "default.nix", "node", "(", "type", "regular", "contents", module, ")", ")", ")"]:
    data = token.encode()
    nar += len(data).to_bytes(8, "little") + data + bytes(-len(data) % 8)
Path("source.nar").write_bytes(nar)
PY

nix_fixture_receipt() {
  awk -v section="platforms.$MISE_PLATFORM" '
    /^\[/ { selected = index($0,section) }
    selected && /^checksum = / { gsub(/"/, "", $3); checksum = $3 }
    selected && /^nix_record = / { gsub(/"/, "", $3); record = $3 }
    END { printf "%s\n%s", record, checksum }
  ' "$1"
}
