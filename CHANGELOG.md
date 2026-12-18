# Changelog

## [Unreleased]

### Changed

- `mkCargoConfig` nightly dev configs now pass `-Zthreads=8` instead of
  `-Zthreads=0` and honour upstream `mostly-unused` hints
  (`profile-hint-mostly-unused`), from the 2026-11-15 compile-bench: clean
  builds 23-33% faster with the hint, about 10% with 8 threads. Stable configs
  are unchanged. The bench variants `threads8`/`hint` became `threads0`/`nohint`.
  The changed rustflags invalidate dev sccache keys once.

### Breaking

- Flake interface: `osxcross`, `harbor-android`, and `nix-bundle` are no longer
  mandatory root inputs of `harbor-rs`. Linux Rust consumers no longer inherit
  their lock subgraphs (~200 nodes per consumer). They moved to dedicated opt-in
  sub-flakes:
  - macOS cross-compilation (`osxcross`, `publish-macos-sdk`, `realize-macos-sdk`):
    add `github:caniko/harbor-rs?dir=cross-macos` (or pass `osxcross` explicitly
    to `harbor-rs.lib.mkCross`).
  - Android SDK/APK/worker helpers (`harbor-android`, `nixosModules.androidWorker`):
    add `github:caniko/harbor-rs?dir=android` (or `github:caniko/harbor-android`),
    or pass `harbor-android` to `harbor-rs.lib.mkCross` / `mkAndroidWorkerModule`.
  - Portable `nix-bundle` releases (`nix-bundle`, `mkPortableBinaryRelease`):
    add `github:caniko/harbor-rs?dir=bundle` and pass `bundlers` (or use
    `harbor-rs-bundle.lib.mkPortableBinaryRelease`).
- `mkToolchain` resolves toolchains through harbor-rs's own `rust-overlay`
  input on `pkgs.buildPackages`, not through the `rust-bin` of the consumer's
  `pkgs`. `pkgs` no longer needs rust-overlay, and a consumer's older overlay
  can no longer make the pinned `toolchainProfile` channels unavailable
  ("Nightly 2026-10-11 is not available"). `date = "latest"` and a custom
  `toolchainFile` now resolve against harbor-rs's pin too: a channel newer
  than that pin needs a harbor-rs bump,
  `inputs.harbor-rs.inputs.rust-overlay.follows`, or the new explicit
  `rustBin` argument (`rustBin = pkgs.buildPackages.rust-bin`). Importing
  `lib/` directly without `rustOverlay` keeps the previous behavior.
- Flake interface, since `bf92627` (2026-11-02): `treefmt-nix`, `git-hooks`,
  `nix-opencode-lsp` and `nix-cache-pin` are no longer root inputs. They moved
  to the dev partition (`nix/flake.nix`), so
  `inputs.<name>.follows = "harbor-rs/<name>"` no longer resolves for them.
  Migration: declare the input yourself, for example
  `treefmt-nix = { url = "github:numtide/treefmt-nix"; inputs.nixpkgs.follows = "nixpkgs"; };`
  and `git-hooks = { url = "github:cachix/git-hooks.nix"; inputs.nixpkgs.follows = "nixpkgs"; };`.
  That removal shipped without notice. From now on, removing a root input is
  a breaking change: it is listed here with a deprecation note and its
  migration before the input disappears. The
  `harbor-rs-root-inputs-published` check holds the list.

### Added

- `nixosModules.rust-housekeeping`: parameterized NixOS module for periodic
  Cargo cache (`cargo-cache`) and workspace target-directory (`cargo-sweep`)
  housekeeping with configurable `roots`, `schedule`, `retention`, and `unitName`.
- `mkBrowserExtension` and `mkNativeMessagingHost` package Firefox and Floorp extensions and native messaging manifests.

- `compile-bench` (`packages.compile-bench`, `apps.compile-bench`) measures a
  consumer's build against eleven generated Cargo configs: `none`, `current`,
  `threads8`, `nothreads`, `lld`, `wild`, `hint`, `buildopt`, `cranelift`,
  `incremental` and `aslived`, each in a memory-capped systemd user unit and
  reported by hyperfine. Use it before proposing a default:
  `nix develop -c nix run github:caniko/harbor-rs#compile-bench -- --edit-file crates/x/src/lib.rs`.
- `mkCargoConfig` gained `parallelFrontendThreads`, `enableHintMostlyUnused`
  and `devBuildOverrideOptLevel`, and `enableMold` now accepts `null` to keep
  the linker rustc already defaults to. Every new argument's default leaves the
  generated file byte-identical. `mkCargoConfig` also emits at most one
  `[unstable]` and one `[profile.dev]` table now: `devCodegenUnits` together
  with the default dev-profile options used to write two `[profile.dev]`
  tables, which is not valid TOML.
- `mkAtticPush` also pushes every non-derivation path the local store built
  itself (crane deps, toolchains, build tools) when `HARBOR_ATTIC_BUILT_PATHS=1`,
  so ephemeral CI runners stop rebuilding unchanged dependency derivations.
  Paths signed by any substituter are never republished. Set it only on
  ephemeral runners; simit's GitHub prebuild does.
- Every dev shell built from a `mkToolchain` `craneLib` now installs the
  generated Cargo config and the packages that config needs, with no consumer
  edit; before, only `mkDevShell` consumers got it. A bare
  `craneLib.devShell` gains the hook, `clang` and (when a target links with
  mold) `mold`. Set `rsHarborCargoConfig = false` to opt out, or pass a
  `mkCargoConfig` result to replace the toolchain's config. `mkToolchain` also
  takes `cargoConfigArgs` for the config's own knobs. `mkDevShell` installs its
  hook once and still includes the same packages as before.
- Release bundles expose `binstall`, cargo-binstall metadata generated from
  their binary archives, and `lib.mkBinstallCheck` keeps a crate's
  `[package.metadata.binstall]` equal to it and verifies that every archive
  ships the crate's binaries.
- `lib.mkBinstallRelease` wires a whole workspace in one call: it cross-builds
  the host's declared targets, packs every crate's binaries into
  `bin/`-layout `tar.gz`/`zip` archives, and renders the union
  `[package.metadata.binstall]` for all declared systems without evaluating
  another system's toolchain. Per-crate checks arrive ready as
  `release.checks`.

### Fixed

- Dev shells built with `craneLib.devShell` no longer add `clang` to their
  packages. A second cc-wrapper ran its setup hook beside the stdenv's and
  repeated every input's include and library flags, so large shells
  (tartan-ui: `NIX_CFLAGS_COMPILE` 13 KB to 75 KB) failed every link with
  `mktemp: Argument list too long`. The generated Cargo config now names the
  build platform's clang by store path; only `mold` is added.

- The home-manager sccache user daemon no longer hangs after hours of use.
  Stock sccache SIGKILLs a rustc whose client disconnected, and the jobserver
  tokens that rustc borrowed (a `-Zthreads=0` rustc can take the whole pool)
  never return; once the pool is empty every client waits forever
  (mozilla/sccache#2874). `userDaemon.package` now defaults to
  `pkgs.sccache` with a patch (also exported as `packages.sccache-user-daemon`)
  that moves new work to a fresh pool when a compiler sharing the jobserver dies by a signal
  or is cancelled.
- `mkAtticPush` retries a failed `attic push` up to three times (30 s, then
  60 s apart; `HARBOR_ATTIC_PUSH_RETRY_SECONDS` scales the delay), so a
  transient Attic 5xx no longer fails a publish whose build already
  finished. A persistent failure still fails after the third attempt.

- In CI, a dev shell no longer writes its generated Cargo config into the
  runner's shared `CARGO_HOME`. It uses a private Cargo home that links the
  shared registry, git checkouts, `bin` and credentials. Later steps in other
  shells, such as a stable MSRV shell after the nightly default shell or a
  plain crane shell without mold, no longer read this shell's `-Z` flags or
  linker. A project's own config is still left alone.

- `mkBinstallRelease` refuses a crate whose binaries all need
  `required-features`, instead of shipping empty archives that pass the
  metadata check.
- `mkBinstallRelease` builds cross targets without running their tests and
  puts MinGW's compiler and binutils on the Windows build's `PATH`, so
  consumers no longer pass either through `targetArgs`.

- `mkCross` exposes `mingwOpenssl`: Nixpkgs' MinGW openssl without the
  `fix-mingw-linking.patch` reference that Nixpkgs 8edc0c7 lists but does not
  ship, so Windows cross builds evaluate on harbor's root nixpkgs.

- The fleet toolchain profiles select the rustup `minimal` profile and add
  `clippy`, so crane package builds no longer download `rust-docs`. `cargo`,
  `rustc`, `clippy`, `rustfmt`, `rust-src`, and `rust-analyzer` remain
  available.

- In CI, development shells install generated Cargo configuration into a
  preset `CARGO_HOME` that has no Cargo config of its own, such as
  `/tmp/.cargo`, so CI links with the same clang/mold configuration as local
  shells instead of falling back to `cc`. A different existing config is never
  replaced, and a developer's preset `CARGO_HOME` is not written.
- Android Cargo targets retain NDK-owned linkers instead of host clang/mold,
  allowing offline builds to reuse the same Cargo home as dependency fetching.
- Publish the macOS SDK helper as `caniko-harbor-sdk` because `harbor-sdk` is
  owned by an unrelated crates.io project. The `harbor_sdk` library name and
  CLI dependency alias remain stable. CLI path dependencies declare their
  registry versions for packaging.
- Musl cross packages explicitly select target C/C++ compilers and binutils for
  vendored native dependencies, preventing host-glibc OpenSSL objects from
  entering static musl binaries. A locked OpenSSL fixture realizes both musl
  targets, validates their static ELF properties and executes the x86_64 binary.
- Nix builds of `harbor-rs` and `harbor-ci` retain workspace README files used
  by dependency crates as compile-time documentation.
- Direnv loads the Rust tools and OpenCode LSP configuration through one shell,
  preventing the two shell loads from deleting each other's cached profiles.
- Generated GitHub workflows scope required-gate permissions to the job, isolate
  member workflow concurrency, and preserve in-progress crate publication.
- Pages builds retain the output link used by domain validation and artifact upload.
- Both templates pin the treefmt-only hook composition. Their own-lock check
  evaluates the pinned hooks and Rust formatter instead of leaving lazy
  assertions unevaluated.
- Template lock validation uses the pinned flake evaluator to avoid a Nix 2.35.1
  crash when resolving nested template paths.
- Development shells report when an existing `CARGO_HOME` prevents generated
  Cargo configuration from activating, and propagate configuration installation
  failures instead of reporting successful activation.
- Generated Cargo configuration is installed atomically so concurrent shells
  cannot observe a partial file, and an unwritable Cargo home preserves the
  previous configuration.
- Compiler-cache fallback qualification isolates its transport paths so a
  host-mounted cache cannot mask the fallback and fail-closed cases.
- Template formatting hooks use cache-independent `treefmt --ci` checks.

### Added

- `mkCross` exposes `windowsAarch64` (llvm-mingw UCRT cc, ar, windres env for
  `aarch64-pc-windows-gnullvm`), and `mkCrossPackages` accepts a `windows-aarch64`
  target that produces `${pname}-windows-aarch64`. libunwind is linked
  statically, so its binaries run without `libunwind.dll`.
- `nixosModules.cargoHousekeeping` runs `cargo-cache --autoclean` for one
  user's Cargo home on a systemd timer (`services.harborRs.cargoHousekeeping`).
- Command-scoped native Cargo runners compose a shared runtime with an existing
  runner argument list, preserve cross-target runner settings, and reject
  conflicting native runner overrides. Native Linux and macOS checks exercise
  Cargo run, test, and bench while verifying parent-shell isolation.
- Export the native `rust-sccache` package on both macOS systems so portable
  consumers can retain their shared compiler-cache policy.
- Expose `rust-harbor-rs` and `rust-harbor-ci` production packages on both
  native macOS systems, with the Intel-compatible package pin and native tests
  included in the Rust component's qualification aggregate.
- Retain `harbor-sandbox`, `mkDevSandbox`, and the Linux CLI lifecycle for isolated
  warm design previews, with native namespace and nested-desktop qualification.
- Retain named-zone shell configuration, explicit archive timezones, and portable
  release supporting files with declared modes in the shared Harbor workspace.
- Verify archive destination collisions, whitespace-containing filenames, and
  byte reproducibility through the relocated component checks.

- `treefmtModules.rust` for composing rustfmt with harbor-meta Nix and TOML
  modules.

- `mkPkgConfigEnv` and `mkDioxusPackage` helpers, with shape checks and
  packaging documentation.
- `mkToolchain` now handles unavailable source paths safely while inspecting
  Cargo path patches.
- `lib.mkSccacheEnv` — generate `SCCACHE_*` environment variables for
  S3-compatible sccache backends
- `nixosModules.sccache` — NixOS module for declarative sccache setup
  (`programs.harborRs.sccache`)
- Simit CI/release badge markers to README
- Configured canonical domain `harbor-rs.tartanoglu.com` for Codeberg Pages
  with a pre-deploy validation step
- `mkTrunkPackage` now includes `clang` and `mold` in native build inputs for
  Linux mold linker support
- `mkToolchain` now guards Crane dependency-only builds from dummifying
  `[patch.crates-io]` path crates.
- Development shells now inherit the matching Cargo configuration from
  `mkToolchain` unless the caller supplies an override.
- Added the configurable `harbor-ci` command for fast, default, and full Cargo
  validation pipelines, optional keep-going diagnostics, and JSON reports.
- Flake packages and development shells now expose `harbor-ci` for local and
  generated CI checks.

### Changed

- Monorepo crate releases retain credential-free signed-tag archives and publish
  through independent workflows using the protected `simit-crates-io` environment.
- CI and template pre-commit hooks use treefmt as the sole formatter, and
  development shells include the configured treefmt wrapper.
- Cranelift code generation is now opt-in because its unsupported LLVM `\x01`
  no-mangle marker can break C and C++ FFI linkage.
- `mkToolchain` maps legacy crane `stdenv` arguments onto `stdenvSelector`
  so per-derivation stdenv overrides no longer warn.
- Android APK helpers now live in
  [harbor-android](https://github.com/caniko/harbor-android) and are
  re-exported from `harbor-rs.lib` for one migration release.
- `mkToolchain` compiler caching is now opt-in because the sandbox wrapper
  requires host-managed cache transport.
- Sandbox startup is idempotent, and wrapped Rust/CMake derivations no longer
  place the raw `sccache` package on `PATH`.
- Generated Crow checks now invoke `harbor-ci default` instead of duplicating
  Cargo command steps.
