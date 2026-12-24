# Changelog

## [0.1.0] - Unreleased

### Added

- Observe-only build pool daemon, status command and MCP tool on Linux.
- The `harbor-rs` command-line entrypoint for build, cache, SDK, and Linux sandbox helpers.
- Versioned registry dependencies for the cache, SDK, and Linux sandbox engines.
- Package documentation, compiler requirement, and original license texts.

### Fixed

- On macOS, offload now reads queued broker replies even when the broker closes the connection immediately after writing them.
- Cargo fallback latency now includes launching the local process and excludes the time Cargo spends building. Harbor still waits for Cargo and returns its exit code.
- Offload now looks up the Git workspace and its origin in parallel so slower Git launches leave more time for the broker to respond.
- Slow Git discovery and stalled broker replies no longer depend on coalesced wakeups for local fallback on Linux and macOS.
- On macOS, offload now checks the broker and offline cache sockets against the caller’s effective user ID instead of requiring root ownership.
- Remote builds now refuse caller overrides of Cargo `[env]` defaults that the worker cannot reproduce. Nextest config files must be part of the uploaded snapshot.
- On Linux, `cargo run` now forwards `SIGINT` and `SIGTERM` to the verified local program after a remote build.
- Warm workers no longer mistake public certificate fixtures in Cargo dependency sources for credentials.
- Split nextest runs now preserve the selected profile, ignored tests and literal test names. With fail-fast disabled, host-local tests still run after remote tests fail. On Linux, cancelling the CLI also stops the local partition.
- Offline fallback now preserves custom Cargo compiler wrappers even when the disk-only cache is available.
- Custom compiler-wrapper overrides, target linker environment overrides and file-based target specifications now stay local. Cargo compiler, wrapper and linker paths must relocate with the checkout. Forced remote builds reject incompatible settings before reserving a worker.
- Downloaded binaries now declare CPU requirements from the worker’s locked dev shell, including Cargo configuration created by shell hooks. Workers refuse to publish binaries built with an unmapped CPU target.
