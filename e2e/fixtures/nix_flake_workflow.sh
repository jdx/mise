#!/usr/bin/env bash
# A small Git flake on the nixpkgs revision mise pins for Nix packages, so
# every output except devShells.local and packages.proj is in the signed
# cache. The narHash is the one mise pins for that revision.
require_cmd git
git init -q
cat >flake.nix <<'NIX'
{
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/dd3cfcafd3168dacca0c76edcb40f60247041ade";
  outputs = { self, nixpkgs }:
    let pkgs = nixpkgs.legacyPackages.x86_64-linux;
    in {
      packages.x86_64-linux = {
        default = pkgs.hello;
        tool = pkgs.jq;
        proj = pkgs.writeShellScriptBin "proj" "echo proj";
      };
      apps.x86_64-linux = {
        default = { type = "app"; program = "${pkgs.hello}/bin/hello"; };
        jq = { type = "app"; program = "${pkgs.jq}/bin/jq"; };
      };
      devShells.x86_64-linux = {
        default = pkgs.mkShell {
          packages = [ pkgs.jq ];
          MIXED = "flake";
          shellHook = "touch hook-ran";
        };
        ci = pkgs.mkShell { packages = [ pkgs.hello ]; };
        # A project script is built locally, never signed.
        local = pkgs.mkShell { packages = [ (pkgs.writeShellScriptBin "proj" "echo proj") ]; };
      };
    };
}
NIX
# The same flake for the host system.
if [[ ${MISE_PLATFORM:-} == macos-arm64 ]]; then
  perl -pi -e 's/x86_64-linux/aarch64-darwin/g' flake.nix
fi
cat >flake.lock <<'JSON'
{
  "nodes": {
    "nixpkgs": {
      "locked": {
        "lastModified": 1796288735,
        "narHash": "sha256-T8KUB70oTLD9fjeCP0yS2gNVD4FiVTParnFUtZy42oI=",
        "owner": "NixOS",
        "repo": "nixpkgs",
        "rev": "dd3cfcafd3168dacca0c76edcb40f60247041ade",
        "type": "github"
      },
      "original": {
        "owner": "NixOS",
        "repo": "nixpkgs",
        "rev": "dd3cfcafd3168dacca0c76edcb40f60247041ade",
        "type": "github"
      }
    },
    "root": { "inputs": { "nixpkgs": "nixpkgs" } }
  },
  "root": "root",
  "version": 7
}
JSON
git add flake.nix flake.lock
git -c user.name=e2e -c user.email=e2e@example.invalid commit -q -m flake
