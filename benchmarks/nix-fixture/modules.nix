let
  # One module per service, as in NixOS. Each reads what others define.
  service =
    index:
    { config, lib, pkgs }:
    let
      name = "service${toString index}";
      # Services come in groups of six. Each turns on the one before it.
      first = index / 6 * 6 == index;
      last = (index + 1) / 6 * 6 == index + 1;
      next = "service${toString (index - 1)}";
      peer = if first then name else next;
      cfg = config.services.${name};
      package = pkgs."pkg${toString index}";
    in
    {
      options.services.${name} = {
        enable = lib.mkOption {
          type = lib.types.bool;
          default = last;
        };
        user = lib.mkOption {
          type = lib.types.str;
          default = name;
        };
        settings = lib.mkOption {
          type = lib.types.attrsOf lib.types.str;
          default = { };
        };
      };
      config = lib.mkIf cfg.enable {
        services = lib.optionalAttrs (!first) { ${next}.enable = lib.mkDefault true; } // {
          ${name}.settings = {
            port = toString (8000 + index);
            root = lib.mkDefault "/var/lib/${name}";
            peer = config.services.${peer}.user;
          };
        };
        environment.packages = [ package ];
        environment.etc."${name}.conf" = {
          text = lib.concatStringsSep "\n" (lib.mapAttrsToList (k: v: "${k} = ${v}") cfg.settings);
        };
        units.${name} = {
          script = "exec ${package}/bin/${name} --config /etc/${name}.conf";
          after = [ "network.target" ] ++ lib.optional (!first) "${next}.service";
        };
      };
    };
in
builtins.genList service 60
++ [
  (
    { lib, ... }:
    {
      options = {
        environment.packages = lib.mkOption {
          type = lib.types.listOf null;
          default = [ ];
        };
        environment.etc = lib.mkOption {
          type = lib.types.attrsOf (
            lib.types.submodule {
              text = lib.mkOption {
                type = lib.types.lines;
                default = "";
              };
              mode = lib.mkOption {
                type = lib.types.str;
                default = "0444";
              };
            }
          );
          default = { };
        };
        units = lib.mkOption {
          type = lib.types.attrsOf (
            lib.types.submodule {
              script = lib.mkOption {
                type = lib.types.lines;
                default = "";
              };
              after = lib.mkOption {
                type = lib.types.listOf null;
                default = [ ];
              };
            }
          );
          default = { };
        };
      };
      config = {
        services.service7.user = lib.mkForce "seven";
        environment.etc.hosts.text = "127.0.0.1 localhost";
      };
    }
  )
]
