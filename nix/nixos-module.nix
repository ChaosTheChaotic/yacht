# Only installs the package system wide
# The daemon, watcher and zsh integration live in home-manager so they also start on bare TTY logins
self:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.programs.yacht;
in
{
  options.programs.yacht = {
    enable = lib.mkEnableOption "the yacht package system-wide (root shells, other users)";
    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ cfg.package ];
  };
}
