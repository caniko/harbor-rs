# Rust language servers wired through harbor-rs's pinned toolchain so
# rust-analyzer always matches the toolchain's rustc, rust-src and proc-macro ABI.
# Standalone installs expose only `bin/rust-analyzer` (avoiding cargo/rustc PATH
# collisions with other toolchains) while appending the pinned toolchain to PATH
# as a fallback when no project devShell is active.
{
  mkToolchain,
  rustOverlay ? null,
}: {
  pkgs,
  toolchain ? null,
  toolchainProfile ? "nightly",
  cratesLsp ? pkgs.crates-lsp,
}: let
  isCross = pkgs.stdenv.hostPlatform.system != pkgs.stdenv.buildPlatform.system;
  hostRustBin =
    if isCross && rustOverlay != null
    then rustOverlay.lib.mkRustBin {} pkgs
    else null;
  resolved =
    if toolchain != null
    then toolchain
    else
      mkToolchain ({
          inherit pkgs toolchainProfile;
          cache.enable = false;
        }
        // pkgs.lib.optionalAttrs (hostRustBin != null) {rustBin = hostRustBin;});
  rustAnalyzer =
    pkgs.runCommand "harbor-rust-analyzer-${resolved.rustToolchain.version or "0"}" {
      nativeBuildInputs = [pkgs.buildPackages.makeWrapper];
      meta = {
        mainProgram = "rust-analyzer";
        platforms = pkgs.lib.platforms.unix;
      };
      passthru.unwrapped = resolved.rustToolchain;
    } ''
      mkdir -p "$out/bin"
      makeWrapper "${resolved.rustToolchain}/bin/rust-analyzer" "$out/bin/rust-analyzer" \
        --suffix PATH : "${resolved.rustToolchain}/bin" \
        --set-default RUST_SRC_PATH "${resolved.rustToolchain}/lib/rustlib/src/rust/library"
    '';
in {
  rust-analyzer = rustAnalyzer;
  crates-lsp = cratesLsp;
  toolchain = resolved;
}
