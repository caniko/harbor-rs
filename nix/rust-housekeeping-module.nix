# Parameterized NixOS module for periodic Cargo cache and workspace
# target-directory housekeeping.
{
  config,
  lib,
  pkgs,
  ...
}: let
  inherit (lib) mkEnableOption mkOption types;
  cfg = config.services.harborRs.rustHousekeeping;
in {
  options.services.harborRs.rustHousekeeping = {
    enable = mkEnableOption "periodic Rust Cargo cache and build-artifact housekeeping";

    user = mkOption {
      type = types.nonEmptyStr;
      description = "User that runs Rust housekeeping.";
    };

    home = mkOption {
      type = types.str;
      default = config.users.users.${cfg.user}.home;
      defaultText = lib.literalExpression "config.users.users.\${user}.home";
      description = "Home directory of the housekeeping user.";
    };

    cargoHome = mkOption {
      type = types.str;
      default = "${cfg.home}/.cargo";
      defaultText = lib.literalExpression ''"''${home}/.cargo"'';
      description = "Cargo cache directory cleaned by `cargo-cache --autoclean`.";
    };

    roots = mkOption {
      type = types.listOf types.str;
      default = [];
      description = "Workspace or project root directories scanned recursively for stale Cargo target artifacts.";
    };

    schedule = mkOption {
      type = types.str;
      default = "weekly";
      description = "Systemd `OnCalendar` expression for the housekeeping timer.";
    };

    retention = mkOption {
      type = types.ints.positive;
      default = 30;
      description = "Maximum age in days to retain unused Cargo target artifacts under `roots`.";
    };

    randomizedDelaySec = mkOption {
      type = types.str;
      default = "30m";
      description = "Maximum randomized delay for the housekeeping timer.";
    };

    unitName = mkOption {
      type = types.nonEmptyStr;
      default = "harbor-rs-rust-housekeeping";
      description = "Base systemd unit name (without .service or .timer suffix).";
    };

    package = mkOption {
      type = types.package;
      default = pkgs.cargo-cache;
      defaultText = lib.literalExpression "pkgs.cargo-cache";
      description = "Package providing the cargo-cache executable.";
    };

    sweepPackage = mkOption {
      type = types.package;
      default = pkgs.cargo-sweep;
      defaultText = lib.literalExpression "pkgs.cargo-sweep";
      description = "Package providing the cargo-sweep executable used when `roots` is non-empty.";
    };
  };

  config = lib.mkIf cfg.enable {
    systemd.services.${cfg.unitName} = {
      startAt = cfg.schedule;
      description = "Rust Cargo cache and build-artifact housekeeping";
      environment = {
        HOME = cfg.home;
        CARGO_HOME = cfg.cargoHome;
      };
      serviceConfig = {
        Type = "oneshot";
        User = cfg.user;
        WorkingDirectory = cfg.home;
        ExecStart =
          ["${lib.getExe cfg.package} --autoclean"]
          ++ map (
            root: "-${lib.getExe cfg.sweepPackage} sweep --time ${toString cfg.retention} --recursive ${lib.escapeShellArg root}"
          )
          cfg.roots;
      };
    };

    systemd.timers.${cfg.unitName} = {
      description = "Rust Cargo cache and build-artifact housekeeping";
      timerConfig = {
        Persistent = true;
        RandomizedDelaySec = cfg.randomizedDelaySec;
      };
    };
  };
}
