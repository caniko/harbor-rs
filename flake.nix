{
  description = "Reusable Rust cross-compilation and toolchain infrastructure for Nix flakes";

  inputs = {
    crane.url = "github:ipetkov/crane";

    flake-parts.url = "github:hercules-ci/flake-parts";

    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    harbor-meta = {
      url = "github:caniko/harbor-meta/trunk";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = inputs @ {
    flake-parts,
    self,
    nixpkgs,
    crane,
    rust-overlay,
    harbor-meta,
    ...
  }: let
    # Opt-in cross-compilation/bundling inputs live in dedicated sub-flakes
    # (./cross-macos, ./android, ./bundle) so Linux Rust consumers never lock
    # osxcross, harbor-android, or nix-bundle. The harbor superproject still
    # injects them via `inputs` without declaring formal arguments here (a
    # formal argument would make standalone Nix resolve it as a registry flake).
    osxcross = inputs.osxcross or null;
    harbor-android = inputs.harbor-android or null;
    nix-bundle = inputs.nix-bundle or null;
    # harbor's superproject root passes itself; a formal argument would make
    # standalone Nix resolve it as a registry flake.
    harborRoot =
      inputs.harborRoot or (harbor-meta.lib.standaloneRoot {
        core = harbor-meta;
        rust = self;
      });
    sccacheLib = import ./sccache/lib {
      inherit nixpkgs;
      sccacheDefault = import ./lib/generated/sccache-default.nix;
    };
  in
    flake-parts.lib.mkFlake {inherit inputs;} {
      imports = [flake-parts.flakeModules.partitions];

      systems = ["x86_64-linux" "aarch64-linux"];

      flake = let
        lib = import ./lib {
          inherit crane osxcross;
          rustOverlay = rust-overlay;
          harbor-meta = harbor-meta.lib;
          nixBundle = nix-bundle;
          harbor-android =
            if harbor-android != null
            then harbor-android.lib
            else null;
        };
        darwinTools =
          if inputs ? harborRoot
          then
            import ./nix/darwin-tools.nix {
              harbor = self;
              inherit (inputs) harborRoot;
              inherit nixpkgs;
              nixpkgsDarwin = inputs.nixpkgs-darwin;
              rustOverlay = rust-overlay;
            }
          else {
            packages = {};
            checks = {};
          };
      in {
        inherit lib;
        # darwinTools.checks join the dev partition, which owns `checks`.
        inherit (darwinTools) packages;
        treefmtModules.rust = ./nix/treefmt/rust.nix;

        sccache = sccacheLib;

        nixosModules = {
          macosSdk = import ./nix/nixos-module.nix;
          sccache = import ./nix/sccache-module.nix;
          buildCache = import ./nix/build-cache-module.nix;
          buildPool = import ./nix/build-pool-module.nix {defaultPackage = system: self.packages.${system}.harbor-rs;};
          androidWorker = import ./nix/android-worker-module.nix {
            mkAndroidSdk =
              if harbor-android != null
              then self.lib.mkAndroidSdk
              else
                _:
                  throw ''
                    harbor-rs.nixosModules.androidWorker: harbor-android is now opt-in and no longer a mandatory root input of harbor-rs.
                    Add `github:caniko/harbor-rs?dir=android` to your flake inputs and import its `nixosModules.androidWorker`,
                    or call `harbor-rs.lib.mkAndroidWorkerModule { inherit mkAndroidSdk; }`.
                  '';
          };
          mavenCache = import ./nix/maven-cache-module.nix;
          cargoHousekeeping = import ./nix/cargo-housekeeping-module.nix;
          rust-housekeeping = import ./nix/rust-housekeeping-module.nix;
        };

        homeManagerModules.sccache = import ./nix/sccache-home.nix;

        templates.default = {
          path = ./templates/default;
          description = "Rust project with harbor-rs";
        };

        templates.bevy = {
          path = ./templates/bevy;
          description = "Bevy game engine project with harbor-rs cross-compilation";
        };
      };

      # Dev-only outputs (devShells, formatter, checks) come from a partition
      # whose inputs live in ./nix/flake.lock, keeping them out of consumers' locks.
      partitions.dev = {
        extraInputsFlake = ./nix;
        module = ./nix/dev-partition.nix;
      };
      partitionedAttrs = {
        devShells = "dev";
        formatter = "dev";
        checks = "dev";
      };

      perSystem = {system, ...}: let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [(import rust-overlay)];
        };

        validateMacosSdk = import ./nix/validate-macos-sdk.nix {
          inherit pkgs;
        };

        toolchain = self.lib.mkToolchain {
          inherit pkgs;
          toolchainProfile = "nightly";
        };
        cross = self.lib.mkCross {inherit pkgs system;};
        rsHarborVersion = (builtins.fromTOML (builtins.readFile ./cli/Cargo.toml)).package.version;

        bootstrapCmdsMig = import ./nix/bootstrap-cmds-mig.nix {
          inherit pkgs;
        };

        rsHarborCli = import ./nix/harbor-rs-cli.nix {
          inherit pkgs;
          inherit (toolchain) craneLib;
          src = ./.;
          version = rsHarborVersion;
        };

        compileBench = import ./nix/compile-bench.nix {
          inherit pkgs;
          inherit (self.lib) mkCargoConfig;
        };

        harborCi = import ./nix/harbor-ci.nix {
          inherit pkgs;
          inherit (toolchain) craneLib;
          src = ./.;
          version = rsHarborVersion;
        };

        rsHarborStaticPackages =
          if system == "x86_64-linux"
          then
            self.lib.mkCrossPackages {
              inherit pkgs cross;
              inherit (toolchain) craneLib;
              pname = "harbor-rs";
              commonArgs = {
                src = ./.;
                cargoExtraArgs = "-p nix_harbor_rs";
                version = rsHarborVersion;
                strictDeps = true;
                doCheck = false;
                nativeBuildInputs = [pkgs.clang pkgs.mold];
                nativeCheckInputs = [pkgs.git];
              };
              targets = ["x86_64-linux-musl" "aarch64-linux-musl"];
            }
          else {};

        rsHarborBinaryRelease =
          if system == "x86_64-linux"
          then
            self.lib.mkBinaryRelease {
              inherit pkgs;
              pname = "harbor-rs";
              version = rsHarborVersion;
              artifacts = {
                x86_64-linux-musl = {
                  package = rsHarborStaticPackages.harbor-rs-x86_64-linux-musl;
                  system = "x86_64-linux";
                  rustTarget = "x86_64-unknown-linux-musl";
                  binutils = pkgs.pkgsStatic.stdenv.cc.bintools;
                  strip = "${pkgs.pkgsStatic.stdenv.cc.bintools}/bin/x86_64-unknown-linux-musl-strip";
                  readelf = "${pkgs.pkgsStatic.stdenv.cc.bintools.bintools}/bin/x86_64-unknown-linux-musl-readelf";
                  binaries = ["harbor-rs"];
                };
                aarch64-linux-musl = {
                  package = rsHarborStaticPackages.harbor-rs-aarch64-linux-musl;
                  system = "aarch64-linux";
                  rustTarget = "aarch64-unknown-linux-musl";
                  binutils = pkgs.pkgsCross.aarch64-multiplatform-musl.stdenv.cc.bintools;
                  strip = "${pkgs.pkgsCross.aarch64-multiplatform-musl.stdenv.cc.bintools}/bin/aarch64-unknown-linux-musl-strip";
                  readelf = "${pkgs.pkgsCross.aarch64-multiplatform-musl.stdenv.cc.bintools.bintools}/bin/aarch64-unknown-linux-musl-readelf";
                  binaries = ["harbor-rs"];
                };
              };
            }
          else null;

        rsHarborReleaseBundle =
          if rsHarborBinaryRelease != null
          then rsHarborBinaryRelease.releaseBundle
          else null;

        macosStaging = self.lib.mkMacosUniversalStager {
          inherit pkgs rsHarborCli;
        };

        macosSdkTools =
          if osxcross != null
          then
            import ./nix/macos-sdk-tools.nix {
              inherit pkgs rsHarborCli validateMacosSdk;
              realizeMacosSdkBin = osxcross.packages.${system}.realize-macos-sdk;
            }
          else null;

        steamRuntimeTools = self.lib.mkSteamRuntimeTools {
          inherit pkgs rsHarborCli;
        };

        # Language-aware `harbor-opencode`: the harbor-meta engine bound to
        # the rust profile registry. The harbor-meta package itself stays
        # profile-less (policy-only).
        harborOpencode = self.lib.opencodeRust.mkCli {inherit pkgs;};
      in {
        packages =
          {
            # Consumers use this build-platform package to keep the
            # compiler-cache executable and version identical across the
            # Atlas fleet and every harbor-rs builder.
            inherit (pkgs) sccache;
            # What the home-manager user daemon runs by default.
            sccache-user-daemon = import ./lib/sccache-user-daemon.nix {inherit pkgs;};
            sccache-user-daemon-client = sccacheLib.mkClientWrapper {
              inherit pkgs;
              sccachePackage = pkgs.sccache;
            };
            validate-macos-sdk = validateMacosSdk;
            stage-macos-universal = macosStaging.stager;
            bootstrap-cmds-mig = bootstrapCmdsMig;
            steam-runtime-cargo-bootstrap = steamRuntimeTools.steamRuntimeCargoBootstrap;
            harbor-rs = rsHarborCli;
            rs-harbor = rsHarborCli;
            harbor-ci = harborCi;
            harbor-opencode = harborOpencode;
            compile-bench = compileBench.package;
          }
          // (
            if rsHarborBinaryRelease != null
            then {
              inherit (rsHarborStaticPackages) harbor-rs-x86_64-linux-musl;
              inherit (rsHarborStaticPackages) harbor-rs-aarch64-linux-musl;
              release-bundle = rsHarborReleaseBundle;
            }
            else {}
          );

        apps =
          (
            if macosSdkTools != null
            then {
              publish-macos-sdk = {
                type = "app";
                program = "${macosSdkTools.publishMacosSdk}/bin/publish-macos-sdk";
              };
              realize-macos-sdk = {
                type = "app";
                program = "${macosSdkTools.realizeMacosSdkBin}/bin/realize-macos-sdk";
              };
            }
            else {}
          )
          // {
            validate-macos-sdk = {
              type = "app";
              program = "${validateMacosSdk}/bin/validate-macos-sdk";
            };
            stage-macos-universal = {
              type = "app";
              program = "${macosStaging.stager}/bin/stage-macos-universal";
            };
            generate-jetbrains-signing-material = {
              type = "app";
              program = "${self.lib.mkJetBrainsSigningMaterial {inherit pkgs;}}/bin/generate-jetbrains-signing-material";
            };
            harbor-opencode = {
              type = "app";
              program = "${harborOpencode}/bin/harbor-opencode";
            };
            compile-bench = {
              type = "app";
              program = "${compileBench.package}/bin/harbor-compile-bench";
            };
          };
      };
    };
}
