{
  description = "Opt-in Android cross-compilation and emulator worker helpers for harbor-rs";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

    harbor-meta = {
      url = "github:caniko/harbor-meta/trunk";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    harbor-android = {
      url = "github:caniko/harbor-android/trunk";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.harbor-meta.follows = "harbor-meta";
    };

    harbor-rs = {
      url = "github:caniko/harbor-rs/trunk";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.harbor-meta.follows = "harbor-meta";
    };
  };

  outputs = {
    self,
    nixpkgs,
    harbor-meta,
    harbor-android,
    harbor-rs,
    ...
  }: let
    systems = ["x86_64-linux" "aarch64-linux"];
    inherit (harbor-meta.lib) timezone;
  in {
    lib = {
      inherit harbor-android;
      inherit
        (harbor-android.lib)
        findLocalMavenCache
        mkAndroidApk
        mkAndroidApkDevBuilder
        mkAndroidFlavorTable
        mkAndroidSdk
        mkAndroidDeviceTools
        ;
      mkAndroidDevShell = args @ {
        pkgs,
        timeZone ? null,
        ...
      }:
        timezone.withShell ({
            inherit pkgs;
            shell = harbor-android.lib.mkAndroidDevShell (builtins.removeAttrs args ["timeZone"]);
          }
          // pkgs.lib.optionalAttrs (timeZone != null) {inherit timeZone;});
      mkCross = args: harbor-rs.lib.mkCross ({inherit harbor-android;} // args);
    };

    nixosModules = {
      androidWorker = import "${harbor-rs}/nix/android-worker-module.nix" {
        inherit (harbor-android.lib) mkAndroidSdk;
      };
    };

    checks = nixpkgs.lib.genAttrs systems (system: let
      pkgs = import nixpkgs {inherit system;};
    in
      {
        android-lib-shape =
          assert self.lib ? mkAndroidSdk;
          assert self.lib ? mkAndroidDevShell;
          assert self.lib ? mkAndroidApk;
            pkgs.runCommand "check-android-lib-shape" {} "touch $out";
      }
      // nixpkgs.lib.optionalAttrs (system == "x86_64-linux") {
        android-worker = import "${harbor-rs}/nix/checks/android-worker.nix" {
          inherit nixpkgs system;
          self = self // {inherit (self) nixosModules;};
        };
      });
  };
}
