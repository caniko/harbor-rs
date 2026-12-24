{
  pkgs,
  craneLib,
  src ? ../.,
  version ? "0.1.0",
}: let
  rsHarborSrc = pkgs.lib.cleanSourceWith {
    inherit src;
    filter = path: type:
      (!pkgs.lib.hasPrefix (toString (src + "/.cargo")) (toString path))
      && (
        (craneLib.filterCargoSources path type)
        # Workspace crates embed their README as compile-time rustdoc.
        || pkgs.lib.hasSuffix "/README.md" (toString path)
        || (builtins.match ".*/tests/fixtures/.*" path != null)
      );
    name = "harbor-rs-source";
  };
in
  craneLib.buildPackage {
    pname = "harbor-rs";
    inherit version;
    src = rsHarborSrc;
    cargoExtraArgs = "-p nix_harbor_rs";
    strictDeps = true;
    doCheck = true;
    nativeBuildInputs = [pkgs.clang] ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [pkgs.mold];
    nativeCheckInputs =
      [
        pkgs.cargo-nextest
        pkgs.curl
        pkgs.git
        pkgs.openssl
        pkgs.python3
      ]
      ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [pkgs.util-linux];
    meta.mainProgram = "harbor-rs";
  }
