# Rust language servers wired through harbor-rs's pinned toolchain so
# rust-analyzer always matches the toolchain's rustc, rust-src and proc-macro ABI.
{mkToolchain}: {
  pkgs,
  toolchain ? null,
  toolchainProfile ? "nightly",
  cratesLsp ? pkgs.crates-lsp,
}: let
  resolved =
    if toolchain != null
    then toolchain
    else
      mkToolchain {
        inherit pkgs toolchainProfile;
        cache.enable = false;
      };
in {
  rust-analyzer = resolved.rustToolchain;
  crates-lsp = cratesLsp;
  toolchain = resolved;
}
