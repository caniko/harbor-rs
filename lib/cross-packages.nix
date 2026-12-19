# mkCrossPackages :: {
#   pkgs,            # native build-system pkgs
#   craneLib,        # native craneLib from harbor-rs.lib.mkToolchain
#   cross,           # result of harbor-rs.lib.mkCross
#   pname,           # base package name, e.g. "modde"
#   commonArgs,      # base crane args shared across targets; MUST include 'src'
#   targets ? [ "native" ],   # subset of the supported target names
#   targetArgs ? {},          # per-target overrides; appendFlags adds string/list flags after merging
#   toolchainArgs ? {},       # mkToolchain args for non-native targets
#   buildCache ? (craneLib.rsHarborBuildCachePolicy or null),
#                              # explicit policy override/opt-out
# } -> attrset of derivations keyed by OUTPUT ATTR NAME:
#        "native"         -> attr "${pname}"
#        "aarch64-linux"  -> attr "${pname}-aarch64-linux"
#        "windows"        -> attr "${pname}-windows"
#        "windows-aarch64" -> attr "${pname}-windows-aarch64"
#        "x86_64-linux-musl" -> attr "${pname}-x86_64-linux-musl"
#        "aarch64-linux-musl" -> attr "${pname}-aarch64-linux-musl"
#        "darwin-x86_64"  -> attr "${pname}-darwin-x86_64"
#        "darwin-aarch64" -> attr "${pname}-darwin-aarch64"
#
# Each target builds its own cargoArtifacts via buildDepsOnly, then buildPackage,
# applying the right CARGO_BUILD_TARGET + cross env. The aarch64-linux target
# builds a dedicated craneLib from pkgs.pkgsCross.aarch64-multiplatform via
# mkToolchain, and windows-aarch64 (aarch64-pc-windows-gnullvm via llvm-mingw)
# does the same with that std target. Darwin targets fall back to a runCommand
# that exits 1 when cross.osxcrossRustHelpers == null (no realized macOS SDK).
# Only the requested targets' attrs are returned.
#
# This lifts the per-project cross-build boilerplate (previously hand-rolled in
# each consumer flake; see rs-modde flake.nix) into a single reusable helper.
{mkToolchain}: {
  pkgs,
  craneLib,
  cross,
  pname,
  commonArgs,
  targets ? ["native"],
  targetArgs ? {},
  toolchainArgs ? null,
  buildCache ? (craneLib.rsHarborBuildCachePolicy or null),
}: let
  lib = pkgs.lib;

  supportedTargets = [
    "native"
    "aarch64-linux"
    "windows"
    "windows-aarch64"
    "x86_64-linux-musl"
    "aarch64-linux-musl"
    "darwin-x86_64"
    "darwin-aarch64"
  ];

  unknownTargets = lib.filter (t: !(builtins.elem t supportedTargets)) targets;
in
  assert lib.assertMsg (commonArgs ? src)
  "harbor-rs: mkCrossPackages 'commonArgs' must include 'src'";
  assert lib.assertMsg (builtins.isList targets)
  "harbor-rs: mkCrossPackages 'targets' must be a list of target names";
  assert lib.assertMsg (unknownTargets == [])
  "harbor-rs: mkCrossPackages received unsupported target(s): ${lib.concatStringsSep ", " unknownTargets}. Supported: ${lib.concatStringsSep ", " supportedTargets}";
  let
    mergeTargetArgs = base: target: let
      extra = targetArgs.${target} or {};
      appendFlags = extra.appendFlags or {};
      merged = base // builtins.removeAttrs extra ["appendFlags"];
      nonEmpty = lib.filter (flag: flag != "");
      append = name: flags: let
        rawExisting = merged.${name} or null;
        existing =
          if rawExisting == null
          then
            if builtins.isList flags
            then []
            else ""
          else rawExisting;
        items = nonEmpty (
          if builtins.isList flags
          then flags
          else [flags]
        );
      in
        if builtins.isList existing
        then existing ++ items
        else lib.concatStringsSep " " (nonEmpty [existing] ++ items);
    in
      assert lib.assertMsg (builtins.isAttrs extra)
      "harbor-rs: mkCrossPackages targetArgs.${target} must be an attrset";
      assert lib.assertMsg (builtins.isAttrs appendFlags)
      "harbor-rs: mkCrossPackages targetArgs.${target}.appendFlags must be an attrset";
      assert lib.assertMsg (builtins.all (flags: builtins.isString flags || (builtins.isList flags && builtins.all builtins.isString flags)) (builtins.attrValues appendFlags))
      "harbor-rs: mkCrossPackages targetArgs.${target}.appendFlags values must be strings or lists of strings";
      assert lib.assertMsg (builtins.all (name: let
        existing = merged.${name} or null;
      in
        existing == null || builtins.isString existing || (builtins.isList existing && builtins.all builtins.isString existing)) (builtins.attrNames appendFlags))
      "harbor-rs: mkCrossPackages targetArgs.${target}.appendFlags can only append to string, list of strings, or null attributes";
        merged // lib.mapAttrs append appendFlags;
    inheritedToolchainArgs =
      if toolchainArgs == null
      then craneLib.rsHarborToolchainArgs or {}
      else toolchainArgs;
    targetToolchainArgs =
      lib.optionalAttrs (buildCache == null) {cache.enable = false;}
      // inheritedToolchainArgs;

    # --- native -------------------------------------------------------------
    nativeArgs = mergeTargetArgs (commonArgs // {inherit pname;}) "native";
    nativeCargoArtifacts = craneLib.buildDepsOnly nativeArgs;
    nativePkgRaw =
      craneLib.buildPackage (nativeArgs
        // {cargoArtifacts = nativeCargoArtifacts;});
    nativePkg =
      if buildCache == null
      then nativePkgRaw
      else buildCache.withRustCache {package = nativePkgRaw;};

    # --- aarch64-linux ------------------------------------------------------
    aarch64LinuxTarget = "aarch64-unknown-linux-gnu";
    toolchainAarch64 = mkToolchain (
      {
        pkgs = cross.linuxAarch64.pkgsCross;
      }
      // targetToolchainArgs
    );
    craneLibAarch64 = toolchainAarch64.craneLib;
    aarch64LinuxArgs = mergeTargetArgs (
      commonArgs
      // {pname = "${pname}-aarch64-linux";}
      // cross.linuxAarch64.env
      // {
        CARGO_BUILD_TARGET = aarch64LinuxTarget;
        PKG_CONFIG_ALLOW_CROSS = "1";
        depsBuildBuild = [cross.linuxAarch64.cc];
      }
    ) "aarch64-linux";
    aarch64LinuxCargoArtifacts = craneLibAarch64.buildDepsOnly aarch64LinuxArgs;
    aarch64LinuxPkgRaw =
      craneLibAarch64.buildPackage (aarch64LinuxArgs
        // {cargoArtifacts = aarch64LinuxCargoArtifacts;});
    aarch64LinuxPkg =
      if buildCache == null
      then aarch64LinuxPkgRaw
      else
        buildCache.withCrossRust {
          package = aarch64LinuxPkgRaw;
          buildPackageSet' = cross.linuxAarch64.pkgsCross.buildPackages;
        };

    # --- windows (x86_64-pc-windows-gnu via MinGW) --------------------------
    windowsTarget = "x86_64-pc-windows-gnu";
    buildPlatformSuffix =
      lib.strings.toLower pkgs.pkgsBuildHost.stdenv.hostPlatform.rust.cargoEnvVarTarget;
    windowsArgs = mergeTargetArgs (
      commonArgs
      // {pname = "${pname}-windows";}
      // cross.windowsEnv
      // {
        CARGO_BUILD_TARGET = windowsTarget;
        PKG_CONFIG_ALLOW_CROSS = "1";
        "CC_${buildPlatformSuffix}" = "cc";
        "CXX_${buildPlatformSuffix}" = "c++";
      }
    ) "windows";
    windowsCargoArtifacts = craneLib.buildDepsOnly windowsArgs;
    windowsPkgRaw =
      craneLib.buildPackage (windowsArgs
        // {cargoArtifacts = windowsCargoArtifacts;});
    windowsPkg =
      if buildCache == null
      then windowsPkgRaw
      else buildCache.withRustCache {package = windowsPkgRaw;};

    # --- windows-aarch64 (aarch64-pc-windows-gnullvm via llvm-mingw/UCRT) ----
    windowsAarch64Target = "aarch64-pc-windows-gnullvm";
    toolchainWindowsAarch64 = mkToolchain (
      {
        inherit pkgs;
        crossTargets = [windowsAarch64Target];
      }
      // targetToolchainArgs
    );
    craneLibWindowsAarch64 = toolchainWindowsAarch64.craneLib;
    windowsAarch64Args = mergeTargetArgs (
      commonArgs
      // {pname = "${pname}-windows-aarch64";}
      // cross.windowsAarch64.env
      // {
        CARGO_BUILD_TARGET = windowsAarch64Target;
        PKG_CONFIG_ALLOW_CROSS = "1";
        # LLVM binutils exposes target-prefixed tools, not clang's ld.lld.
        depsBuildBuild = [cross.windowsAarch64.cc pkgs.llvmPackages.lld];
      }
    ) "windows-aarch64";
    windowsAarch64CargoArtifacts = craneLibWindowsAarch64.buildDepsOnly windowsAarch64Args;
    windowsAarch64PkgRaw =
      craneLibWindowsAarch64.buildPackage (windowsAarch64Args
        // {cargoArtifacts = windowsAarch64CargoArtifacts;});
    windowsAarch64Pkg =
      if buildCache == null
      then windowsAarch64PkgRaw
      else buildCache.withRustCache {package = windowsAarch64PkgRaw;};

    # Static Linux targets use the build-host rust toolchain with a target
    # extension and the corresponding nixpkgs MUSL linker. This keeps the
    # compiler native to the Atlas runner while making the resulting archive
    # independent of glibc and the Nix store.
    mkMuslPkg = {
      attrName,
      rustTarget,
      targetPkgs,
    }: let
      cc = targetPkgs.stdenv.cc;
      targetSuffix = lib.replaceStrings ["-"] ["_"] rustTarget;
      linkerVar = "CARGO_TARGET_${lib.toUpper (lib.replaceStrings ["-"] ["_"] rustTarget)}_LINKER";
      toolchainMusl = mkToolchain ({
          inherit pkgs;
          crossTargets = [rustTarget];
        }
        // targetToolchainArgs);
      craneLibMusl = toolchainMusl.craneLib;
      args =
        mergeTargetArgs (
          commonArgs
          // {
            pname = "${pname}-${attrName}";
            CARGO_BUILD_TARGET = rustTarget;
            PKG_CONFIG_ALLOW_CROSS = "1";
            depsBuildBuild = [cc];
            ${linkerVar} = "${cc}/bin/${cc.targetPrefix}cc";
            # Rust's linker does not select the tools used by cc/openssl-src.
            # Qualify these by target so native build dependencies retain their
            # build-host compiler while vendored C/C++ uses the target libc.
            "CC_${targetSuffix}" = "${cc}/bin/${cc.targetPrefix}cc";
            "CXX_${targetSuffix}" = "${cc}/bin/${cc.targetPrefix}c++";
            "AR_${targetSuffix}" = "${cc.bintools}/bin/${cc.targetPrefix}ar";
            "RANLIB_${targetSuffix}" = "${cc.bintools}/bin/${cc.targetPrefix}ranlib";
          }
        )
        attrName;
      cargoArtifacts = craneLibMusl.buildDepsOnly args;
      package = craneLibMusl.buildPackage (args // {inherit cargoArtifacts;});
    in
      if buildCache == null
      then package
      else buildCache.withRustCache {inherit package;};

    x86_64LinuxMuslPkg = mkMuslPkg {
      attrName = "x86_64-linux-musl";
      rustTarget = "x86_64-unknown-linux-musl";
      targetPkgs = pkgs.pkgsStatic;
    };
    aarch64LinuxMuslPkg = mkMuslPkg {
      attrName = "aarch64-linux-musl";
      rustTarget = "aarch64-unknown-linux-musl";
      targetPkgs = pkgs.pkgsCross.aarch64-multiplatform-musl;
    };

    # --- darwin (osxcross) --------------------------------------------------
    mkDarwinUnavailable = name:
      pkgs.runCommand name {} ''
        echo "ERROR: ${name} requires osxcross on x86_64-linux with a realized macOS SDK." >&2
        exit 1
      '';

    darwinArgs = darwinPname: target:
      mergeTargetArgs (
        commonArgs
        // lib.optionalAttrs (cross.osxcrossRustHelpers != null) cross.osxcrossRustHelpers.commonEnv
        // {
          pname = darwinPname;
          PKG_CONFIG_ALLOW_CROSS = "1";
        }
      )
      target;

    mkDarwinPkg = target: darwinTriple: let
      darwinPname = "${pname}-${target}";
      args = darwinArgs darwinPname target;
      builder =
        if cross.osxcrossRustHelpers != null
        then
          cross.osxcrossRustHelpers.mkCrossBuilder {
            inherit craneLib;
            target = darwinTriple;
          }
        else null;
    in
      if builder != null
      then let
        raw =
          builder.buildPackage (args
            // {cargoArtifacts = builder.buildDepsOnly args;});
      in
        if buildCache == null
        then raw
        else
          buildCache.withRustCache {
            package = raw;
            telemetry.targetTriple = darwinTriple;
          }
      else mkDarwinUnavailable darwinPname;

    # Map of every supported output attr name -> derivation thunk.
    allOutputs = {
      "native" = {"${pname}" = nativePkg;};
      "aarch64-linux" = {"${pname}-aarch64-linux" = aarch64LinuxPkg;};
      "windows" = {"${pname}-windows" = windowsPkg;};
      "windows-aarch64" = {"${pname}-windows-aarch64" = windowsAarch64Pkg;};
      "x86_64-linux-musl" = {"${pname}-x86_64-linux-musl" = x86_64LinuxMuslPkg;};
      "aarch64-linux-musl" = {"${pname}-aarch64-linux-musl" = aarch64LinuxMuslPkg;};
      "darwin-x86_64" = {"${pname}-darwin-x86_64" = mkDarwinPkg "darwin-x86_64" "x86_64-apple-darwin";};
      "darwin-aarch64" = {"${pname}-darwin-aarch64" = mkDarwinPkg "darwin-aarch64" "aarch64-apple-darwin";};
    };
  in
    lib.foldl' (acc: target: acc // allOutputs.${target}) {} targets
