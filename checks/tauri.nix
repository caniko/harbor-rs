{
  pkgs,
  self,
}: let
  inherit (self.lib) mkTauriNativeLibraries mkTauriPackage;
  linuxLibraries = with pkgs; [
    webkitgtk_4_1
    gtk3
    glib
    libsoup_3
    cairo
    pango
    gdk-pixbuf
    librsvg
    openssl
    dbus
    glib-networking
  ];
  darwinSystem = "aarch64-darwin";
  darwinPkgs = {
    inherit (pkgs) lib;
    stdenv = {
      inherit (pkgs.stdenv) buildPlatform;
      hostPlatform = {
        system = darwinSystem;
        isLinux = false;
        isDarwin = true;
      };
    };
  };
  base = {
    inherit pkgs;
    craneLib = {
      buildDepsOnly = args: {depsArgs = args;};
      buildPackage = args: args;
    };
    pname = "tauri-fixture";
    version = "0.1.0";
    src = ../.;
  };
in {
  mkTauriNativeLibraries-shape = let
    linux = mkTauriNativeLibraries {inherit pkgs;};
    extraLibraries = [pkgs.sqlite];
    withoutIndicator = mkTauriNativeLibraries {
      inherit pkgs extraLibraries;
      includeAppIndicator = false;
    };
    darwin = mkTauriNativeLibraries {
      pkgs = darwinPkgs;
      inherit extraLibraries;
    };
  in
    assert linux == linuxLibraries ++ [pkgs.libayatana-appindicator];
    assert withoutIndicator == linuxLibraries ++ extraLibraries;
    assert darwin == extraLibraries;
      pkgs.runCommand "check-mkTauriNativeLibraries-shape" {} "touch $out";

  mkTauriPackage-shape = let
    linux = mkTauriPackage (base
      // {
        cargoExtraArgs = "--locked --features desktop";
        commonArgs = {
          nativeBuildInputs = [pkgs.cmake];
          buildInputs = [pkgs.sqlite];
          passthru.fromCommon = true;
        };
        nativeBuildInputs = [pkgs.ninja];
        buildInputs = [pkgs.zlib];
        preBuild = "generate-assets";
        extraWrapperArgs = ["--set" "FIXTURE" "two words"];
        doCheck = true;
        extraArgs = {
          preFixup = "keep-existing-hook";
          postInstall = "install-desktop-entry";
          passthru.fromExtra = true;
        };
      });
    deps = linux.cargoArtifacts.depsArgs;
    sdkVersion = "26.1";
    sdkFixture = derivation {
      inherit (pkgs.stdenv.buildPlatform) system;
      name = "macosx-sdk-${sdkVersion}";
      builder = "/bin/sh";
      outputHashMode = "recursive";
      outputHashAlgo = "sha256";
      outputHash = builtins.hashString "sha256" "tauri-sdk-fixture";
    };
    pin = {
      inherit sdkVersion;
      inherit (sdkFixture) outputHash;
      storePath = builtins.unsafeDiscardStringContext sdkFixture.outPath;
      attic = {cache = "tauri-fixture";};
    };
    darwinArgs = base // {pkgs = darwinPkgs;};
    commonCargoExtra = mkTauriPackage (base
      // {
        commonArgs.cargoExtraArgs = "--locked --package canicode-desktop";
      });
    pinned = mkTauriPackage (darwinArgs
      // {
        macosSdkPin = pin;
        commonArgs = {
          preConfigure = "common-configure";
          preBuild = "common-build";
        };
        preBuild = "pkg-build";
      });
    direct = mkTauriPackage (darwinArgs // {macosSdk = pkgs.emptyDirectory;});
    reused = mkTauriPackage (darwinArgs
      // {
        craneLib = {
          buildDepsOnly = throw "mkTauriPackage rebuilt supplied Cargo artifacts";
          inherit (base.craneLib) buildPackage;
        };
        cargoArtifacts = "existing-target";
      });
    withoutIndicator = mkTauriPackage (base // {includeAppIndicator = false;});
  in
    assert linux.nativeBuildInputs == [pkgs.cmake pkgs.pkg-config pkgs.wrapGAppsHook3 pkgs.ninja];
    assert linux.buildInputs == [pkgs.sqlite] ++ linuxLibraries ++ [pkgs.libayatana-appindicator pkgs.zlib];
    assert deps.pname == "tauri-fixture-deps";
    assert deps.nativeBuildInputs == linux.nativeBuildInputs;
    assert deps.buildInputs == linux.buildInputs;
    assert deps.cargoExtraArgs == "--locked --features desktop";
    assert !(deps ? preBuild);
    assert linux.preBuild == "generate-assets";
    assert linux.doCheck;
    assert linux.postInstall == "install-desktop-entry";
    assert linux.passthru.fromCommon && linux.passthru.fromExtra;
    assert pkgs.lib.hasPrefix "keep-existing-hook\ngappsWrapperArgs+=(" linux.preFixup;
    assert pkgs.lib.hasInfix (builtins.unsafeDiscardStringContext (pkgs.lib.escapeShellArgs ["--prefix" "LD_LIBRARY_PATH" ":" (pkgs.lib.makeLibraryPath [pkgs.libayatana-appindicator])])) linux.preFixup;
    assert pkgs.lib.hasInfix (pkgs.lib.escapeShellArgs ["--set" "FIXTURE" "two words"]) linux.preFixup;
    assert linux.passthru.tauri.extraWrapperArgs == ["--set" "FIXTURE" "two words"];
    assert linux.passthru.tauri.libraries == linuxLibraries ++ [pkgs.libayatana-appindicator];
    assert linux.passthru.tauri.platform == pkgs.stdenv.hostPlatform.system;
    assert linux.passthru.tauri.cargoArtifacts == linux.cargoArtifacts;
    assert commonCargoExtra.cargoExtraArgs == "--locked --package canicode-desktop";
    assert commonCargoExtra.cargoArtifacts.depsArgs.cargoExtraArgs == "--locked --package canicode-desktop";
    assert !(withoutIndicator ? preFixup);
    assert pinned.SDKROOT == "${pin.storePath}/MacOSX${sdkVersion}.sdk";
    assert builtins.hasContext pinned.SDKROOT;
    assert pinned.cargoArtifacts.depsArgs.SDKROOT == pinned.SDKROOT;
    assert pkgs.lib.hasPrefix "export SDKROOT=" pinned.preConfigure;
    assert pkgs.lib.hasSuffix "\ncommon-configure" pinned.preConfigure;
    assert pkgs.lib.hasPrefix "export SDKROOT=" pinned.cargoArtifacts.depsArgs.preConfigure;
    assert pkgs.lib.hasPrefix "export SDKROOT=" pinned.preBuild;
    assert pkgs.lib.hasSuffix "\npkg-build" pinned.preBuild;
    assert pkgs.lib.hasPrefix "export SDKROOT=" pinned.cargoArtifacts.depsArgs.preBuild;
    assert pkgs.lib.hasSuffix "\ncommon-build" pinned.cargoArtifacts.depsArgs.preBuild;
    assert pinned.nativeBuildInputs == [pinned.passthru.tauri.macosSdk.sdk];
    assert pinned.passthru.tauri.macosSdk.sdkVersion == pin.sdkVersion;
    assert pinned.passthru.tauri.macosSdk.attic == pin.attic;
    assert pinned.passthru.tauri.platform == darwinSystem;
    assert direct.SDKROOT == "${pkgs.emptyDirectory}";
    assert direct.passthru.tauri.macosSdk.sdk == pkgs.emptyDirectory;
    assert direct.nativeBuildInputs == [pkgs.emptyDirectory];
    assert !(reused ? SDKROOT) && reused.passthru.tauri.macosSdk == null;
    assert reused.cargoArtifacts == "existing-target" && !reused.doCheck;
      pkgs.runCommand "check-mkTauriPackage-shape" {} ''
        set -euo pipefail
        expected=${pkgs.lib.escapeShellArg (builtins.unsafeDiscardStringContext direct.SDKROOT)}
        # Simulate apple-sdk's sdk-hook.sh overwriting SDKROOT during stdenv setup.
        SDKROOT=/nix/store/fake-stdenv-apple-sdk
        export SDKROOT
        eval ${pkgs.lib.escapeShellArg (builtins.unsafeDiscardStringContext direct.cargoArtifacts.depsArgs.preConfigure)}
        test "$SDKROOT" = "$expected"

        SDKROOT=/nix/store/fake-stdenv-apple-sdk
        eval ${pkgs.lib.escapeShellArg (builtins.unsafeDiscardStringContext direct.cargoArtifacts.depsArgs.preBuild)}
        test "$SDKROOT" = "$expected"

        SDKROOT=/nix/store/fake-stdenv-apple-sdk
        eval ${pkgs.lib.escapeShellArg (builtins.unsafeDiscardStringContext direct.preConfigure)}
        test "$SDKROOT" = "$expected"

        SDKROOT=/nix/store/fake-stdenv-apple-sdk
        eval ${pkgs.lib.escapeShellArg (builtins.unsafeDiscardStringContext direct.preBuild)}
        test "$SDKROOT" = "$expected"

        touch "$out"
      '';
}
