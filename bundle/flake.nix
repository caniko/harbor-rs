{
  description = "Opt-in nix-bundle portable binary release helpers for harbor-rs";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

    nix-bundle = {
      url = "github:nix-community/nix-bundle";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    harbor-rs = {
      url = "github:caniko/harbor-rs/trunk";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = {
    self,
    nixpkgs,
    nix-bundle,
    harbor-rs,
    ...
  }: let
    systems = ["x86_64-linux" "aarch64-linux"];
    bundlers = builtins.mapAttrs (_: value: value.nix-bundle) nix-bundle.bundlers;
  in {
    lib = {
      nixBundle = nix-bundle;
      inherit bundlers;
      mkPortableBinaryRelease = args:
        harbor-rs.lib.mkPortableBinaryRelease ({inherit bundlers;} // args);
      inherit (harbor-rs.lib) mkPortableReleaseBinaryPackage;
    };

    checks = nixpkgs.lib.genAttrs systems (system: let
      pkgs = import nixpkgs {inherit system;};
    in {
      bundle-lib-shape =
        assert self.lib ? bundlers;
        assert builtins.hasAttr system self.lib.bundlers;
          pkgs.runCommand "check-bundle-lib-shape" {} "touch $out";
    });
  };
}
