#!/usr/bin/env bash
# A flake that needs one Go module, and a proxy that writes down where mise connects to.
# The tests use what this sets.
# shellcheck disable=SC2034,SC2119,SC2120
# shellcheck source=e2e/fixtures/nix_build_tool.sh
source "$ROOT/e2e/fixtures/nix_build_tool.sh"
unset GOPROXY GOPRIVATE GONOPROXY GOENV
module=github.com/google/shlex
version=v0.0.0-20191202100458-e7afc7fbc510

# flake [HASH]: a project whose package and shell need one Go module.
flake() {
  nixpkgs 1.0 "$@"
  rm -rf project/go project/default.nix
  mkdir -p project
  cp -R source-1.0/. project
  cat >project/flake.nix <<'NIX'
{
  outputs = { self }: let
    pkgs = import ./. { system = "x86_64-linux"; config = { }; overlays = [ ]; };
    sh = name: extra: derivation ({
      inherit name;
      inherit (pkgs.sample) stdenv;
      system = "x86_64-linux";
      builder = pkgs.sample.stdenv.shell;
      args = [ "sh" "-c" "echo it ran > $out" ];
    } // extra);
    pinned = {
      outputHashMode = "flat";
      outputHashAlgo = "sha256";
      outputHash = "sha256-BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBA=";
    };
  in {
    packages.x86_64-linux.default = pkgs.gotool;
    devShells.x86_64-linux.default = self.packages.x86_64-linux.default;
    # Their own builders have network access, and only one of them can have Go.
    packages.x86_64-linux.net-go = sh "go-fetch" (pinned // {
      args = [ "sh" "-c" "echo it would run go mod download > $out" ];
    });
    packages.x86_64-linux.net-other = sh "other-fetch" pinned;
  };
}
NIX
}
flake
project=$(cd project && pwd -P)

# Everything that mise downloads goes through a proxy that writes down the hosts.
mkdir proxy
: >proxy/refused
python3 "$ROOT/e2e/fixtures/connect_proxy.py" proxy &
proxy=$!
trap 'kill $proxy; chmod -R u+w "$nix_tmp" && rm -rf "$nix_tmp"' EXIT
wait_for_file proxy/port "the proxy" 20 "$proxy"
unset http_proxy HTTP_PROXY HTTPS_PROXY all_proxy ALL_PROXY no_proxy NO_PROXY
https_proxy="http://127.0.0.1:$(cat proxy/port)"
export https_proxy

commands=("mise nix build" "mise nix run" "mise nix dev -- true" "mise env --flake")
nothing_sent() {
  assert_not_contains "cat proxy/requests 2>/dev/null || true" "golang.org"
  assert_not_contains "cat proxy/requests 2>/dev/null || true" "storage.googleapis.com"
}
# refuses PREFIX TEXT [COMMAND...]: no command gets the module, and all of them say why.
refuses() {
  local command output
  for command in "${@:3}"; do
    output=$(cd project && eval "$1 $command" 2>&1 </dev/null) && fail "'$1 $command' did not stop: $output"
    assert_contains "cat <<<'${output//\'/}'" "${2//\'/}"
    assert_not_contains "cat <<<'${output//\'/}'" "from proxy.golang.org, which"
  done
  nothing_sent
}

# shown PATH: as a message has it.
shown() { echo "${1/#$HOME/\~}"; }

# What the tests of settings write and expect.
private='GOPRIVATE = "github.com/google/*"'
empty='GOPRIVATE = ""'
env_of() { printf '[env]\n%s\n' "$1"; }
says() { echo "GOPRIVATE in $(shown "$1") says that the Go module $module@$version is private"; }

# asks TEXT [COMMAND...]: nothing is sent, since TEXT could have Go settings that mise doesn't
# see. The user's own GOPRIVATE settles that, also `none`. It needs golang.org in proxy/refused.
sent() {
  local output
  : >proxy/requests
  output=$(cd project && eval "$1" 2>&1 </dev/null) && fail "'$1' got a module: $output"
  grep -q "proxy.golang.org" proxy/requests || fail "'$1' asked for no module: $output"
  : >proxy/requests
}
asks() {
  refuses "$2" "$1" "mise nix build"
  refuses "$2" "Or set GOPRIVATE yourself" "mise nix build"
  sent "$2 GOPRIVATE=none mise nix build"
}
# unreadable FILE PREFIX: a named setting that mise can't read stops it, whatever the user has.
unreadable() { refuses "$2 GOPRIVATE=none" "mise can't tell what GOPRIVATE in $(shown "$1") is" "mise nix build"; }
