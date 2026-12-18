{
  description = "Opt-in macOS cross-compilation (osxcross) helpers and SDK tools for harbor-rs";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

    osxcross = {
      url = "github:caniko/osxcross/flake";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    harbor-rs = {
      url = "github:caniko/harbor-rs/trunk";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = {
    nixpkgs,
    osxcross,
    harbor-rs,
    ...
  }: let
    systems = ["x86_64-linux" "aarch64-linux"];
    forSystem = system: let
      pkgs = import nixpkgs {inherit system;};
      rsHarborCli = harbor-rs.packages.${system}.harbor-rs;
      validateMacosSdk = harbor-rs.packages.${system}.validate-macos-sdk;
      macosSdkTools = import "${harbor-rs}/nix/macos-sdk-tools.nix" {
        inherit pkgs rsHarborCli validateMacosSdk;
        realizeMacosSdkBin = osxcross.packages.${system}.realize-macos-sdk;
      };
    in {
      inherit pkgs macosSdkTools validateMacosSdk;
    };
  in {
    lib = {
      inherit osxcross;
      mkCross = import "${harbor-rs}/lib/cross.nix" {inherit osxcross;};
      inherit (harbor-rs.lib) mkMacosUniversalStager mkOsxcrossHooks;
    };

    packages = nixpkgs.lib.genAttrs systems (system: let
      env = forSystem system;
    in {
      publish-macos-sdk = env.macosSdkTools.publishMacosSdk;
      realize-macos-sdk = env.macosSdkTools.realizeMacosSdkBin;
      validate-macos-sdk = env.validateMacosSdk;
      stage-macos-universal = harbor-rs.packages.${system}.stage-macos-universal;
    });

    apps = nixpkgs.lib.genAttrs systems (system: let
      env = forSystem system;
    in {
      publish-macos-sdk = {
        type = "app";
        program = "${env.macosSdkTools.publishMacosSdk}/bin/publish-macos-sdk";
      };
      realize-macos-sdk = {
        type = "app";
        program = "${env.macosSdkTools.realizeMacosSdkBin}/bin/realize-macos-sdk";
      };
      validate-macos-sdk = {
        type = "app";
        program = "${env.validateMacosSdk}/bin/validate-macos-sdk";
      };
      stage-macos-universal = {
        type = "app";
        program = "${harbor-rs.packages.${system}.stage-macos-universal}/bin/stage-macos-universal";
      };
    });

    checks = nixpkgs.lib.genAttrs systems (system: let
      pkgs = import nixpkgs {inherit system;};
      c = (import "${harbor-rs}/lib/cross.nix" {inherit osxcross;}) {
        inherit pkgs system;
        enableOsxcross = false;
      };
    in {
      cross-macos-shape =
        assert c ? osxcrossToolchain;
        assert c.osxcrossToolchain == null;
          pkgs.runCommand "check-cross-macos-shape" {} "touch $out";
    });
  };
}
