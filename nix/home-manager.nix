{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.programs.forest;
in
{
  options.programs.forest = {
    enable = lib.mkEnableOption "Forest for this user";
    package = lib.mkOption {
      type = lib.types.nullOr lib.types.package;
      default = pkgs.callPackage ../default.nix { };
      description = "Forest CLI to install; null when NixOS already provides the package.";
    };
    grounds = lib.mkOption {
      type = lib.types.attrsOf (lib.types.strMatching "/.+");
      default = { };
      example = {
        projects = "/home/user/projects";
      };
      description = "Local Ground aliases, addressed as -G name or name:. No checkout is modified.";
    };
    enableZshIntegration = lib.mkEnableOption "the fcd and forest cd shortcuts for Forest navigation";
  };

  config = lib.mkIf cfg.enable {
    home.packages = lib.optional (cfg.package != null) cfg.package;
    xdg.configFile."forest/grounds.json" = lib.mkIf (cfg.grounds != { }) {
      text = builtins.toJSON cfg.grounds;
    };
    programs.zsh.initContent = lib.mkIf cfg.enableZshIntegration ''
      fcd() {
        local dir
        dir="$(command forest path "$@")" || return
        builtin cd -- "$dir"
      }
      forest() {
        if (( $# )) && [[ "$1" == cd ]]; then
          shift
          fcd "$@"
        else
          command forest "$@"
        fi
      }
    '';
  };
}
