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
  # Nix's outer Landlock domain plus the worker's token isolation denies
  # rustc's cross-directory .rmeta rename (EXDEV), even with REFER on state.
  # Compile these cases here and run them in the required nix_harbor_rs / test
  # job's unfiltered `nix develop -c cargo test -p nix_harbor_rs` instead.
  nativeWorkerTests = [
    "pod::review_wave13_worker_recreates_validated_empty_working_directory_absent_from_snapshot"
    "pod::review_wave4_flake_prerequisites_internal_symlink_config_and_dylib_cargo_run"
    "pod::review_wave7_wire_manifest_clippy_fix_stream_progress_and_descendant_cleanup"
    "pod::review_wave8_pipe_eof_exit_observation_and_attached_package_selector"
    "pod::review_wave9_security_handoff_identity_binding_generation_continuity_and_dumpable"
    "pod::worker_tls_non_artifact_operations_and_cargo_failure"
    "pod::worker_tls_runs_with_k8s_dispatch_env_contract"
  ];
in
  craneLib.buildPackage {
    pname = "harbor-rs";
    inherit version;
    src = rsHarborSrc;
    cargoExtraArgs = "-p nix_harbor_rs";
    cargoTestExtraArgs =
      pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux
      ("-- --exact " + pkgs.lib.concatMapStringsSep " " (test: "--skip ${test}") nativeWorkerTests);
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
