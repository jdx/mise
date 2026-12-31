#!/usr/bin/env bash
# Three `nix:` tools that need nothing else, in mise's own store: sources that the Nix cache has
# signed (170 kB, needs a network). A local proxy then serves them, slowly with proxy/pace.
require_cmd python3
require_cmd openssl
export MISE_EXPERIMENTAL=1 MISE_NIX_INDEX=nixpkgs MISE_HTTP_RETRIES=0 MISE_TRUSTED_CONFIG_PATHS="$PWD"
# `mise nix store gc` needs mise's own store, and that a short path.
tmp=$(mktemp -d /tmp/mn.XXXXXX)
tmp=$(cd "$tmp" && pwd -P)
trap 'chmod -R u+w "$tmp" && rm -rf "$tmp"' EXIT
unset MISE_NIX_ROOT
export HOME="$tmp" MISE_DATA_DIR="$tmp/data"
mkdir -m 700 "$MISE_DATA_DIR"
store="$MISE_DATA_DIR/nix"
installs="$MISE_DATA_DIR/installs"

mkdir -p proxy/files
download() {
  curl -fsS --retry 3 -o "proxy/files/${1##*/}" "https://cache.nixos.org/$1" || fail "cannot download $1"
}
for hash in rxk2ss7964rx1mnyzl8knvk28v5majdl 0igmmliwbww443l361kicl6fylrd3i6c dk3f4pyagykykq5z5915pkr9h257pfpr; do
  download "$hash.narinfo"
  download "$(sed -n 's/^URL: //p' "proxy/files/$hash.narinfo")"
done

# Sources with a `bin` folder, which are at the same path of the cache for every platform.
export MISE_NIXPKGS_NAR="$PWD/source.nar"
MISE_NIXPKGS_NAR_HASH="$(
  python3 - "$MISE_NIXPKGS_NAR" <<'PY'
import base64, hashlib, sys
from pathlib import Path

module = """{ system, ... }:
let
  mk = program: hash: derivation {
    name = "source";
    inherit system;
    builder = "/unused";
    outputHashMode = "recursive";
    outputHashAlgo = "sha256";
    outputHash = hash;
  } // { version = "1.0"; meta.mainProgram = program; };
in {
  nodenv = mk "nodenv" "sha256-PGeZKL7qsffMAZIsCLB244Fuu48GyWw5Rh67ePu6h38=";
  tfenv = mk "tfenv" "sha256-okFPGBZgKgkwxdou9RiERHphzBr5vQQsidoNzEWT7IM=";
  tmuxifier = mk "tmuxifier" "sha256-7TvJnvtZEo5h45PcSy3tJN09UblswV0mQbTaKjgLyqw=";
}"""
nar = bytearray()
for token in ["nix-archive-1", "(", "type", "directory", "entry", "(", "name",
              "default.nix", "node", "(", "type", "regular", "contents", module, ")", ")", ")"]:
    data = token.encode()
    nar += len(data).to_bytes(8, "little") + data + bytes(-len(data) % 8)
Path(sys.argv[1]).write_bytes(nar)
print("sha256-" + base64.b64encode(hashlib.sha256(nar).digest()).decode())
PY
)"
export MISE_NIXPKGS_NAR_HASH

openssl req -x509 -newkey rsa:2048 -nodes -days 2 -keyout proxy/ca.key -out proxy/ca.pem \
  -subj "/CN=mise e2e" 2>/dev/null
openssl req -newkey rsa:2048 -nodes -keyout proxy/key -out proxy/csr -subj "/CN=cache" 2>/dev/null
openssl x509 -req -in proxy/csr -CA proxy/ca.pem -CAkey proxy/ca.key -CAcreateserial -days 2 \
  -extfile <(printf "%s\n" "subjectAltName=DNS:cache.nixos.org" "extendedKeyUsage=serverAuth") -out proxy/cert 2>/dev/null
echo 404 >proxy/status
python3 "$TEST_ROOT/fixtures/nix_cache_proxy.py" proxy/cert proxy/key proxy &
proxy=$!
trap 'kill "$proxy" 2>/dev/null || true; chmod -R u+w "$tmp" && rm -rf "$tmp"' EXIT
wait_for_file proxy/port "the proxy" 20 "$proxy"
unset NO_PROXY no_proxy https_proxy ALL_PROXY all_proxy
MISE_EXTRA_CA_CERTS="$PWD/proxy/ca.pem"
HTTPS_PROXY="http://127.0.0.1:$(<proxy/port)"
export MISE_EXTRA_CA_CERTS HTTPS_PROXY

copies() {
  find "$store" -mindepth 1 -maxdepth 1 -type d -name '??' | wc -l | tr -d ' '
}
# Not on every file system, for example not on overlay. This needs a store.
can_clean() {
  [[ $(mise nix store gc --dry-run 2>&1) != *"can't clean up the Nix store in"* ]]
}
clean() {
  gc=$(NO_COLOR=1 mise nix store gc "$@" 2>&1) || fail "the cleanup failed: $gc"
}
nodenv_works() {
  assert_succeed "test -x '$installs/nix-nodenv/1.0/bin/nodenv'"
  assert_contains "ls '$store/store'" "rxk2ss7964rx1mnyzl8knvk28v5majdl-source"
}
