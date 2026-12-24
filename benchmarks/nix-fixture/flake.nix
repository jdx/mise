# The evaluation that release builds are profiled on. See scripts/train-startup.bash.
#
# It has no inputs and builds nothing, so it runs offline. It uses the idioms
# that dominate a nixpkgs evaluation: a package set as a fixed point, overlays,
# callPackage, override functions, a merged module system and derivations.
# generate.sh writes the package files that packages.nix imports.
{
  outputs =
    { self }:
    let
      lib = import ./lib.nix;
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
        "x86_64-darwin"
      ];
      pkgsFor =
        system:
        import ./packages.nix {
          inherit lib system;
          overlays = [
            (final: prev: {
              base = prev.base.override { withDocs = false; };
              renamed = final.pkg1.overrideAttrs (old: {
                pname = "renamed-${old.pname}";
                flags = old.flags ++ [ "--renamed" ];
              });
            })
            (final: prev: lib.mapAttrs' (n: v: lib.nameValuePair "alias-${n}" v) {
              inherit (prev) pkg2 pkg3;
            })
          ];
        };
      systemFor =
        system:
        let
          pkgs = pkgsFor system;
          config = lib.evalModules {
            inherit pkgs;
            modules = import ./modules.nix;
          };
        in
        pkgs.mkDerivation {
          pname = "system";
          version = "1";
          buildInputs = config.environment.packages;
          etc = builtins.toJSON config.environment.etc;
          units = lib.concatStringsSep "\n" (
            lib.mapAttrsToList (n: u: "${n}: ${toString u.after}\n${u.script}") config.units
          );
        };
    in
    {
      packages = lib.genAttrs systems (system: {
        inherit (pkgsFor system) all;
        system = systemFor system;
      });
      training = lib.concatStringsSep "\n" (
        lib.concatMap (system: [
          self.packages.${system}.all.drvPath
          self.packages.${system}.system.drvPath
        ]) systems
      );
    };
}
