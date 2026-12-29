{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.programs.galaxy-control;
in
{
  options.programs.galaxy-control = {
    enable = lib.mkEnableOption "galaxy-control, Samsung Multi Control for this PC";

    package = lib.mkOption {
      type = lib.types.package;
      default = pkgs.callPackage ./package.nix { };
      defaultText = lib.literalExpression "pkgs.callPackage ./package.nix { }";
      description = "The galaxy-control package to use.";
    };

    users = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "alice" ];
      description = ''
        Users who may run galaxy-control. They join the `input` group, which
        lets every program they run read all keyboards and mice.
      '';
    };

    featurePort = lib.mkOption {
      type = lib.types.port;
      default = 47801;
      description = "Port the phone may connect to for Multi Control. Pass the same value as `--feature-port`.";
    };

    commandPort = lib.mkOption {
      type = lib.types.port;
      default = 47802;
      description = "Port the phone may connect to for commands. Pass the same value as `--command-port`.";
    };

    openFirewall = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Whether to open both ports in the firewall.";
    };
  };

  config = lib.mkIf cfg.enable {
    environment.systemPackages = [ cfg.package ];
    # Lets a desktop's menu start `galaxy-control service`.
    services.dbus.packages = [ cfg.package ];
    hardware.bluetooth.enable = true;
    # Without these the pointer stutters in Bluetooth mode; see src/interval.rs.
    hardware.bluetooth.settings.LE = {
      MinConnectionInterval = lib.mkDefault 9;
      MaxConnectionInterval = lib.mkDefault 12;
      ConnectionLatency = lib.mkDefault 0;
      ConnectionSupervisionTimeout = lib.mkDefault 300;
    };
    users.groups.input.members = cfg.users;
    networking.firewall.allowedTCPPorts = lib.mkIf cfg.openFirewall [
      cfg.featurePort
      cfg.commandPort
    ];
  };
}
