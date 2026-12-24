{
  lib,
  system,
  overlays,
}:
let
  platform = {
    inherit system;
    isLinux = lib.hasSuffix "-linux" system;
    isDarwin = lib.hasSuffix "-darwin" system;
    parts = lib.splitString "-" system;
  };

  mkDerivation =
    attrs:
    let
      args = if builtins.isFunction attrs then lib.fix attrs else attrs;
      outputs = args.outputs or [ "out" ];
      clean = lib.filterAttrs (n: v: v != null) (
        removeAttrs args [
          "meta"
          "passthru"
          "buildInputs"
          "nativeBuildInputs"
          "env"
        ]
      );
      inputs = lib.unique (
        lib.optionals (args ? buildInputs) (map (d: d.dev or d) (builtins.filter (d: d != null) args.buildInputs))
      );
      drv = derivation (
        clean
        // (args.env or { })
        // {
          inherit system outputs;
          name = args.name or "${args.pname}-${args.version}";
          builder = "/bin/sh";
          args = [
            "-e"
            (builtins.toFile "builder.sh" "echo building; mkdir -p $out")
          ];
          buildInputs = inputs;
          nativeBuildInputs = args.nativeBuildInputs or [ ];
          configureFlags = lib.concatMapStringsSep " " lib.escapeShellArg (args.flags or [ ]);
          passAsFile = [ "script" ];
          script = ''
            ${lib.concatMapStringsSep "\n" (d: "export PATH=${d}/bin:$PATH") inputs}
            ${lib.optionalString platform.isLinux "ldconfig"}
          '';
        }
      );
    in
    drv
    // (args.passthru or { })
    // {
      inherit (args) pname version;
      flags = args.flags or [ ];
      overrideAttrs = f: mkDerivation (args // f args);
      meta = {
        available = builtins.elem system (args.meta.platforms or [ system ]);
        position = builtins.unsafeGetAttrPos "pname" args;
      }
      // args.meta or { };
    };

  packages =
    final:
    let
      callPackage = lib.callPackageWith final;
      files = builtins.readDir ./pkgs;
      names = map (lib.removeSuffix ".nix") (
        builtins.filter (n: files.${n} == "regular" && lib.hasSuffix ".nix" n) (builtins.attrNames files)
      );
    in
    lib.genAttrs names (n: callPackage (./pkgs + "/${n}.nix") { })
    // {
      inherit lib callPackage platform mkDerivation;
      fetchurl =
        { url, hash }:
        derivation {
          name = baseNameOf url;
          inherit system url;
          builder = "builtin:fetchurl";
          outputHashMode = "flat";
          outputHashAlgo = "sha256";
          outputHash = hash;
        };
      base = callPackage (
        { mkDerivation, withDocs ? true }:
        mkDerivation {
          pname = "base";
          version = "1.0";
          docs = withDocs;
        }
      ) { };
      all = mkDerivation (self: {
        pname = "all";
        version = "1";
        name = "${self.pname}-${self.version}";
        buildInputs = map (n: final.${n}) (
          names ++ builtins.filter (lib.hasPrefix "alias-") (builtins.attrNames final) ++ [ "renamed" ]
        );
        manifest = builtins.toJSON (
          lib.genAttrs names (n: {
            inherit (final.${n}) version flags;
            inherit (final.${n}.meta) license available;
          })
        );
      });
    };
in
lib.fix (lib.extends (lib.composeMany overlays) packages)
