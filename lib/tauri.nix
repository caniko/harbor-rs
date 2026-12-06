let
  mkTauriNativeLibraries = {
    pkgs,
    extraLibraries ? [],
    includeAppIndicator ? true,
  }:
    pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux (
      [
        pkgs.webkitgtk_4_1
        pkgs.gtk3
        pkgs.glib
        pkgs.libsoup_3
        pkgs.cairo
        pkgs.pango
        pkgs.gdk-pixbuf
        pkgs.librsvg
        pkgs.openssl
        pkgs.dbus
        pkgs.glib-networking
      ]
      ++ pkgs.lib.optional includeAppIndicator pkgs.libayatana-appindicator
    )
    ++ extraLibraries;

  mkTauriPackage = {
    pkgs,
    craneLib,
    pname,
    version,
    src,
    cargoExtraArgs ? null,
    cargoArtifacts ? null,
    commonArgs ? {},
    nativeBuildInputs ? [],
    buildInputs ? [],
    extraLibraries ? [],
    includeAppIndicator ? true,
    preBuild ? "",
    extraWrapperArgs ? [],
    macosSdk ? null,
    macosSdkPin ? null,
    doCheck ? false,
    extraArgs ? {},
  }: let
    inherit (pkgs) lib;
    inherit (pkgs.stdenv) hostPlatform buildPlatform;
    inherit (hostPlatform) isLinux isDarwin;
    libraries = mkTauriNativeLibraries {inherit pkgs extraLibraries includeAppIndicator;};
    sdkFor = value:
      if builtins.isAttrs value && value ? sdkRoot
      then value
      else if builtins.isAttrs value && value ? storePath
      then let
        sdk = import ./macos-sdk-pin.nix {
          inherit (value) sdkVersion outputHash storePath;
          inherit (buildPlatform) system;
          context = "mkTauriPackage";
        };
      in
        value
        // {
          inherit sdk;
          sdkRoot = "${sdk}/MacOSX${value.sdkVersion}.sdk";
        }
      else {
        sdk = value;
        sdkRoot = "${value}";
      };
    sdk =
      if !isDarwin || (macosSdk == null && macosSdkPin == null)
      then null
      else
        assert lib.assertMsg (macosSdk == null || macosSdkPin == null) "harbor-rs.mkTauriPackage: pass only one of macosSdk or macosSdkPin";
          sdkFor (
            if macosSdk != null
            then macosSdk
            else macosSdkPin
          );
    sdkInput =
      if sdk == null
      then null
      else sdk.sdk or null;
    # Re-export SDKROOT after stdenv setup hooks (apple-sdk's sdk-hook.sh
    # overwrites SDKROOT during setup before Cargo runs).
    exportSdkRoot =
      lib.optionalString (sdk != null) "export SDKROOT=${lib.escapeShellArg "${sdk.sdkRoot}"}";
    joinHook = parts:
      lib.concatStringsSep "\n" (builtins.filter (part: part != "") parts);
    baseArgs =
      commonArgs
      // {
        inherit pname version src;
        nativeBuildInputs =
          (commonArgs.nativeBuildInputs or [])
          ++ lib.optionals isLinux [pkgs.pkg-config pkgs.wrapGAppsHook3]
          ++ lib.optional (lib.isDerivation sdkInput) sdkInput
          ++ nativeBuildInputs;
        buildInputs = (commonArgs.buildInputs or []) ++ libraries ++ buildInputs;
      }
      // lib.optionalAttrs (cargoExtraArgs != null) {inherit cargoExtraArgs;}
      // lib.optionalAttrs (sdk != null) {
        SDKROOT = "${sdk.sdkRoot}";
        preConfigure = joinHook [exportSdkRoot (commonArgs.preConfigure or "")];
      };
    depsArgs =
      baseArgs
      // {pname = "${pname}-deps";}
      // lib.optionalAttrs (sdk != null) {
        preBuild = joinHook [exportSdkRoot (commonArgs.preBuild or "")];
      };
    effectiveCargoArtifacts =
      if cargoArtifacts != null
      then cargoArtifacts
      else craneLib.buildDepsOnly depsArgs;
    wrapperArgs =
      lib.optionals includeAppIndicator ["--prefix" "LD_LIBRARY_PATH" ":" (lib.makeLibraryPath [pkgs.libayatana-appindicator])]
      ++ extraWrapperArgs;
    packageArgs =
      baseArgs
      // {inherit doCheck;}
      // extraArgs
      // {
        preBuild = joinHook [
          exportSdkRoot
          (extraArgs.preBuild or (
            if preBuild != ""
            then preBuild
            else (commonArgs.preBuild or "")
          ))
        ];
      }
      // lib.optionalAttrs (sdk != null) {
        preConfigure = joinHook [exportSdkRoot (extraArgs.preConfigure or (commonArgs.preConfigure or ""))];
      };
  in
    craneLib.buildPackage (
      packageArgs
      // lib.optionalAttrs (isLinux && wrapperArgs != []) {
        preFixup = lib.concatStringsSep "\n" [
          (packageArgs.preFixup or "")
          "gappsWrapperArgs+=(${lib.escapeShellArgs wrapperArgs})"
        ];
      }
      // {
        cargoArtifacts = effectiveCargoArtifacts;
        passthru =
          (commonArgs.passthru or {})
          // (extraArgs.passthru or {})
          // {
            tauri = {
              inherit libraries extraWrapperArgs;
              platform = hostPlatform.system;
              macosSdk = sdk;
              cargoArtifacts = effectiveCargoArtifacts;
            };
          };
      }
    );
in {
  inherit mkTauriNativeLibraries mkTauriPackage;
}
