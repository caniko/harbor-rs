//! Comprehensive integration and unit-level acceptance tests for `harbor-rs offload`.
//!
//! Covers all four acceptance criteria and §§2.3, 3.4–3.5, 4.2–4.3, and 5.2:
//! 1. Mode precedence, remote policy refusals (`*-apple-darwin` / `harbor-macos-sdk`),
//!    `<200 ms` fallback across 100 failure attempts, offline disk-only `sccache` child
//!    routing, byte-identical parent `lspmux` env vars, and ambiguous `start` recovery.
//! 2. Snapshot delta sync (clean, 1-file edit, rename, delete, `--include-untracked`),
//!    secret/symlink/special-file/LFS/gitlink rejection, and `harbor_rs::offload::worker`
//!    monotonic mtime advancement across backward clock skew & `build.rs` inputs.
//! 3. Lossless `toml_edit` projection across every §2.3 pattern + `project-config --json`.
//! 4. Nextest JSON host-affinity partition reconciliation, structured diagnostic rewriting,
//!    and ELF digest/ABI/`PT_INTERP`/`DT_RUNPATH`/`/nix/store/*` verification on
//!    `--fetch-artifacts` and `run`.

#![allow(
    clippy::too_many_lines,
    clippy::assert_is_empty,
    reason = "Integration test suite exercises multi-step broker, worker, and ELF verification scenarios."
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use assert_cmd::Command as AssertCommand;
use base64::Engine;
use filetime::FileTime;
use harbor_rs::offload::artifacts::{
    ArtifactSignatureVerifier, Ed25519ArtifactSignatureVerifier, HostRuntimeSpec,
    NixStoreRequisiteVerifier, canonical_artifact_signing_payload, inspect_elf_bytes,
    select_artifacts_for_operation, verify_and_install_artifact_bytes,
};
use harbor_rs::offload::cargo_config::{
    HarborToolchainCapabilities, WorkerCapacity, compute_worker_jobs, project_cargo_configs,
};
use harbor_rs::offload::cli::{
    CargoOffloadArgs, OffloadArgs, OffloadCommand, RuntimeContext, StatusArgs, run_with_context,
};
use harbor_rs::offload::descriptor::{
    TrustPolicy, current_effective_uid, load_and_validate_descriptor, load_runtime_from,
    validate_runtime_socket, verify_peer_uid,
};
use harbor_rs::offload::diagnostics::{
    rewrite_json_diagnostic, rewrite_stream_line, validate_event_for_operation,
    validate_terminal_for_operation,
};
use harbor_rs::offload::local::{
    LSPMUX_INVARIANT_ENV_KEYS, LocalDispatchMode, capture_lspmux_env, plan_child_env,
};
use harbor_rs::offload::nextest::{
    HostAffinityPolicy, IgnoredPolicy, LocalFixtureKind, ReconciliationStatus, StaticFixtureProbe,
    TestAffinity, TestId, parse_nextest_libtest_json_executed, parse_nextest_list_json,
    partition_nextest_inventory, reconcile_partitions,
};
use harbor_rs::offload::policy::{
    EffectiveOffloadMode, RemoteDenial, clamp_remote_argv_parallelism, detect_macos_sdk_consumer,
    evaluate_remote_eligibility, parse_repo_id_from_remote, resolve_offload_mode,
};
use harbor_rs::offload::snapshot::{
    DEFAULT_ZSTD_LEVEL, pack_missing_blobs_zstd, report_omitted_untracked, scan_workspace_snapshot,
};
use harbor_rs::offload::wire::{
    ArtifactDescriptor, EventRecord, EventStreamKind, HostOffloadDescriptor, OffloadLane,
    OffloadOperation, RequestState, SourceManifestEntry, TerminalResult, compute_manifest_digest,
    decode_blob_stream, sha256_hex,
};
use harbor_rs::offload::worker::{
    MONOTONIC_MTIME_STEP_NS, StateInvalidationReason, StickyVolumeKey, WorkerClock, WorkerLease,
    WorkerPaths, WorkerReconstructor, detect_project_cargo_home_override,
    prepare_worker_dev_shell_env, verify_zero_credential_files,
};
use ring::signature::{Ed25519KeyPair, KeyPair};
use tempfile::tempdir;

// ---------------------------------------------------------------------------
// Test helpers
// ---------------------------------------------------------------------------

struct FixedClock(u128);

impl WorkerClock for FixedClock {
    fn now_unix_nanos(&self) -> u128 {
        self.0
    }
}

struct AllowListNixVerifier {
    allowed: BTreeSet<String>,
    allow_synthetic_interp: bool,
}

impl NixStoreRequisiteVerifier for AllowListNixVerifier {
    fn verify_store_path(&self, store_root: &str) -> anyhow::Result<()> {
        if self.allowed.contains(store_root) {
            Ok(())
        } else {
            anyhow::bail!("missing or unsigned /nix/store requisite `{store_root}`")
        }
    }

    fn verify_interpreter_file(&self, interp_path: &str) -> anyhow::Result<()> {
        if self.allow_synthetic_interp || Path::new(interp_path).is_file() {
            Ok(())
        } else {
            anyhow::bail!("missing interpreter file `{interp_path}`")
        }
    }
}

struct AllowAllNixVerifier;

impl NixStoreRequisiteVerifier for AllowAllNixVerifier {
    fn verify_store_path(&self, _store_root: &str) -> anyhow::Result<()> {
        Ok(())
    }

    fn verify_interpreter_file(&self, _interp_path: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

fn test_ed25519_signer(key_id: &str) -> (Ed25519KeyPair, Ed25519ArtifactSignatureVerifier) {
    let seed = [0x42u8; 32];
    let kp = Ed25519KeyPair::from_seed_unchecked(&seed).expect("deterministic test Ed25519 key");
    let verifier = Ed25519ArtifactSignatureVerifier::from_keys(BTreeMap::from([(
        key_id.to_string(),
        kp.public_key().as_ref().to_vec(),
    )]));
    (kp, verifier)
}

fn sign_test_artifact(
    kp: &Ed25519KeyPair,
    key_id: &str,
    manifest_digest: &str,
    terminal: &TerminalResult,
    desc: &ArtifactDescriptor,
) -> String {
    let payload = canonical_artifact_signing_payload(manifest_digest, terminal, desc);
    let sig = kp.sign(&payload);
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sig.as_ref());
    format!("{key_id}:{b64}")
}

fn git_hermetic(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .args(["-c", "user.name=Test User"])
        .args(["-c", "user.email=test@example.invalid"])
        .args(["-c", "commit.gpgsign=false"])
        .args(["-c", "init.defaultBranch=main"])
        .args(args)
        .status()
        .expect("spawn git");
    assert!(status.success(), "git {args:?} failed in {}", dir.display());
}

fn init_cargo_git_repo(dir: &Path) {
    git_hermetic(dir, &["init", "-q"]);
    write_cargo_project(dir);
    git_hermetic(dir, &["add", "."]);
    git_hermetic(dir, &["commit", "-q", "-m", "init"]);
}

fn write_cargo_project(dir: &Path) {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(dir.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();
    fs::write(dir.join("flake.nix"), "{ outputs = _: {}; }\n").unwrap();
    fs::write(dir.join("flake.lock"), "{}\n").unwrap();
    fs::write(
        dir.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
}

fn write_descriptor_file(
    dir: &Path,
    socket_rel: &str,
    offline_sccache: Option<&str>,
    probe_budget_ms: u64,
) -> PathBuf {
    let desc = HostOffloadDescriptor {
        schema_version: 1,
        generation: 12,
        gateway_ref: "cloud-primary".to_string(),
        socket: socket_rel.to_string(),
        offline_sccache_socket: offline_sccache.map(ToString::to_string),
        atlas_adjacent: false,
        lanes: vec![OffloadLane::Cargo, OffloadLane::NixJob],
        probe_budget_ms,
    };
    let path = dir.join("k8s-offload.json");
    fs::write(&path, serde_json::to_vec_pretty(&desc).unwrap()).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    path
}

fn prepare_runtime_dir() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let rt = tempdir().unwrap();
    let canix_dir = rt.path().join("canix");
    fs::create_dir_all(&canix_dir).unwrap();
    fs::set_permissions(&canix_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let sock_path = canix_dir.join("offload.sock");
    (rt, canix_dir, sock_path)
}

fn write_stub_cargo(dir: &Path, marker_file: Option<&Path>) -> PathBuf {
    let script = dir.join("fake-cargo");
    let body = if let Some(marker) = marker_file {
        format!(
            "#!/bin/sh\necho \"$@\" >> \"{}\"\nexit 0\n",
            marker.display()
        )
    } else {
        "#!/bin/sh\nexit 0\n".to_string()
    };
    fs::write(&script, body).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    script
}

// Launch an existing executable, not a freshly written shebang script. As
// with the nextest fixture, sh reads the subcommand as a file in the cwd.
fn check_shell(cwd: &Path) -> PathBuf {
    fs::write(cwd.join("check"), "echo \"$@\" >> cargo-ran\n").unwrap();
    PathBuf::from("/bin/sh")
}

/// Build a synthetic ELF64 binary with `PT_LOAD`, `PT_INTERP`, and `PT_DYNAMIC`
/// carrying `DT_RUNPATH` and `DT_RPATH` for ABI + `/nix/store/*` requisite tests.
fn build_synthetic_elf64(machine: u16, interp: &str, runpath: &str, rpath: &str) -> Vec<u8> {
    let mut strtab = Vec::new();
    strtab.push(0);
    let runpath_off = strtab.len() as u64;
    strtab.extend_from_slice(runpath.as_bytes());
    strtab.push(0);
    let rpath_off = strtab.len() as u64;
    strtab.extend_from_slice(rpath.as_bytes());
    strtab.push(0);

    let mut interp_bytes = interp.as_bytes().to_vec();
    interp_bytes.push(0);

    let phnum = 3u16; // PT_LOAD, PT_INTERP, PT_DYNAMIC
    let interp_offset = 64u64 + u64::from(phnum) * 56;
    let interp_size = interp_bytes.len() as u64;
    // Align dynamic table to 8 bytes.
    let dynamic_offset = (interp_offset + interp_size + 7) & !7;
    let dynamic_entries: Vec<(u64, u64)> = vec![
        (5, 0),                    // DT_STRTAB (patched below)
        (10, strtab.len() as u64), // DT_STRSZ
        (29, runpath_off),         // DT_RUNPATH
        (15, rpath_off),           // DT_RPATH
        (0, 0),                    // DT_NULL
    ];
    let dynamic_size = (dynamic_entries.len() as u64) * 16;
    let strtab_offset = dynamic_offset + dynamic_size;
    let file_size = strtab_offset + strtab.len() as u64;

    let mut bytes = Vec::with_capacity(usize::try_from(file_size).unwrap());
    bytes.extend_from_slice(b"\x7fELF\x02\x01\x01\0"); // ELF64, LE, current
    bytes.extend_from_slice(&[0u8; 8]);
    bytes.extend_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    bytes.extend_from_slice(&machine.to_le_bytes());
    bytes.extend_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
    bytes.extend_from_slice(&0u64.to_le_bytes()); // e_entry
    bytes.extend_from_slice(&64u64.to_le_bytes()); // e_phoff
    bytes.extend_from_slice(&0u64.to_le_bytes()); // e_shoff
    bytes.extend_from_slice(&0u32.to_le_bytes()); // e_flags
    for field in [64u16, 56, phnum, 64, 0, 0] {
        bytes.extend_from_slice(&field.to_le_bytes());
    }

    let push_phdr = |buf: &mut Vec<u8>, kind: u32, off: u64, sz: u64, align: u64| {
        buf.extend_from_slice(&kind.to_le_bytes());
        buf.extend_from_slice(&5u32.to_le_bytes()); // PF_R | PF_X
        for field in [off, off, off, sz, sz, align] {
            buf.extend_from_slice(&field.to_le_bytes());
        }
    };
    push_phdr(&mut bytes, 1, 0, file_size, 0x1000); // PT_LOAD
    push_phdr(&mut bytes, 3, interp_offset, interp_size, 1); // PT_INTERP
    push_phdr(&mut bytes, 2, dynamic_offset, dynamic_size, 8); // PT_DYNAMIC

    bytes.extend_from_slice(&interp_bytes);
    while (bytes.len() as u64) < dynamic_offset {
        bytes.push(0);
    }
    for (idx, (tag, val)) in dynamic_entries.into_iter().enumerate() {
        let actual_val = if idx == 0 { strtab_offset } else { val };
        bytes.extend_from_slice(&tag.to_le_bytes());
        bytes.extend_from_slice(&actual_val.to_le_bytes());
    }
    bytes.extend_from_slice(&strtab);
    bytes
}

type MockHttpRequest = (String, String, BTreeMap<String, String>, Vec<u8>);

// Bound fixture waits even if preflight rejects the request before connecting.
fn accept_broker(listener: &UnixListener) -> UnixStream {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};

    let timeout = Duration::from_secs(5);
    let mut fds = [PollFd::new(listener, PollFlags::IN)];
    let ts = Timespec::try_from(timeout).unwrap();
    assert_eq!(
        poll(&mut fds, Some(&ts)).unwrap(),
        1,
        "no broker connection"
    );
    let (stream, _) = listener.accept().unwrap();
    stream.set_read_timeout(Some(timeout)).unwrap();
    stream.set_write_timeout(Some(timeout)).unwrap();
    stream
}

/// Read one HTTP/1.1 request from a mock UDS broker connection: `(method, path, headers, body)`.
fn read_mock_http_request(stream: &mut UnixStream) -> Option<MockHttpRequest> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).ok()? == 0 {
        return None;
    }
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();

    let mut headers = BTreeMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            break;
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let content_len: usize = headers
        .get("content-length")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body).ok()?;
    }
    Some((method, path, headers, body))
}

fn write_mock_http_response(stream: &mut UnixStream, status: u16, content_type: &str, body: &[u8]) {
    let reason = match status {
        200 => "OK",
        201 => "Created",
        403 => "Forbidden",
        409 => "Conflict",
        429 => "Too Many Requests",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

// ===========================================================================
// 1. Precedence, Remote Refusals, <200ms Fallback (100 attempts), Offline sccache, lspmux
// ===========================================================================

#[test]
fn mode_precedence_and_invalid_env_var_exit_nonzero() {
    assert_eq!(
        resolve_offload_mode(false, None).unwrap(),
        EffectiveOffloadMode::Auto
    );
    assert_eq!(
        resolve_offload_mode(false, Some("")).unwrap(),
        EffectiveOffloadMode::Auto
    );
    assert_eq!(
        resolve_offload_mode(false, Some("auto")).unwrap(),
        EffectiveOffloadMode::Auto
    );
    assert_eq!(
        resolve_offload_mode(false, Some("local")).unwrap(),
        EffectiveOffloadMode::Local
    );
    assert_eq!(
        resolve_offload_mode(false, Some("remote")).unwrap(),
        EffectiveOffloadMode::Remote
    );

    // `--local-only` strictly wins over `HARBOR_OFFLOAD=remote`.
    assert_eq!(
        resolve_offload_mode(true, Some("remote")).unwrap(),
        EffectiveOffloadMode::Local
    );
    assert_eq!(
        resolve_offload_mode(true, Some("auto")).unwrap(),
        EffectiveOffloadMode::Local
    );

    // Invalid `HARBOR_OFFLOAD` values ALWAYS fail usage (even with `--local-only`).
    assert!(resolve_offload_mode(false, Some("bogus")).is_err());
    assert!(resolve_offload_mode(true, Some("bogus")).is_err());

    // End-to-end binary verification: invalid HARBOR_OFFLOAD exits non-zero; status --json succeeds.
    AssertCommand::cargo_bin("harbor-rs")
        .unwrap()
        .env("HARBOR_OFFLOAD", "invalid-mode")
        .args(["offload", "status", "--json"])
        .assert()
        .failure();

    let status_out = AssertCommand::cargo_bin("harbor-rs")
        .unwrap()
        .env_remove("HARBOR_OFFLOAD")
        .args(["offload", "status", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let parsed: serde_json::Value = serde_json::from_slice(&status_out).unwrap();
    assert_eq!(parsed["schemaVersion"], 1);
    assert_eq!(parsed["mode"], "auto");
}

#[test]
fn nextest_config_must_be_reproducible_from_the_snapshot() {
    let outer = tempdir().unwrap();
    let repo = outer.path().join("repo");
    fs::create_dir(&repo).unwrap();
    init_cargo_git_repo(&repo);
    let cwd = repo.join("src");
    let config = repo.join("custom.toml");
    let outside = outer.path().join("outside.toml");
    fs::write(&config, "[profile.default]\nretries = 2\n").unwrap();
    fs::write(&outside, "").unwrap();
    std::os::unix::fs::symlink(&outside, cwd.join("link.toml")).unwrap();
    let proj = project_cargo_configs(
        &repo,
        &cwd,
        &WorkerCapacity::default(),
        &HarborToolchainCapabilities::default(),
    )
    .unwrap();
    let authorize = |args: &[&str]| {
        let args: Vec<_> = args.iter().map(|arg| (*arg).to_owned()).collect();
        evaluate_remote_eligibility(&repo, &cwd, "nextest", &args, &BTreeMap::new(), &proj)
    };
    for args in [
        vec!["run", "--config-file", outside.to_str().unwrap()],
        vec!["run", "--config-file=../../outside.toml"],
        vec!["run", "--config-file=link.toml"],
        vec!["run", "--config-file=missing.toml"],
        vec!["run", "--config-file=."],
        vec!["run", "--config-file"],
        vec!["run", "--tool-config-file=tool:/tmp/tool.toml"],
        vec!["run", "--user-config-file", "/tmp/user.toml"],
    ] {
        assert!(
            matches!(authorize(&args), Err(RemoteDenial::ForbiddenFlag { .. })),
            "{args:?}"
        );
    }
    let absolute = authorize(&["run", "--config-file", config.to_str().unwrap()]).unwrap();
    let relative = authorize(&["run", "--config-file=../custom.toml"]).unwrap();
    assert_eq!(absolute, relative);
    assert_eq!(
        absolute.remote_argv,
        ["run", "--config-file=../custom.toml"]
    );
    assert_eq!(
        absolute.nextest_config_rel_path.as_deref(),
        Some("custom.toml")
    );
    let tail = [
        "run",
        "--user-config-file=none",
        "--",
        "--config-file=/tmp/test",
    ];
    assert_eq!(authorize(&tail).unwrap().remote_argv, tail);
}

#[test]
fn nextest_profile_respects_explicit_flags_and_the_test_separator() {
    let repo = tempdir().unwrap();
    init_cargo_git_repo(repo.path());
    let projection = project_cargo_configs(
        repo.path(),
        repo.path(),
        &WorkerCapacity::default(),
        &HarborToolchainCapabilities::default(),
    )
    .unwrap();
    let env = BTreeMap::from([("NEXTEST_PROFILE".to_owned(), "ci".to_owned())]);
    let remote = |args: &[&str]| {
        let args: Vec<_> = args.iter().map(|arg| (*arg).to_owned()).collect();
        evaluate_remote_eligibility(
            repo.path(),
            repo.path(),
            "nextest",
            &args,
            &env,
            &projection,
        )
        .unwrap()
        .remote_argv
    };
    assert_eq!(
        remote(&["run", "--cargo-profile=dev", "--", "--profile=tail"]),
        [
            "run",
            "--cargo-profile=dev",
            "--profile=ci",
            "--",
            "--profile=tail"
        ]
    );
    for args in [
        vec!["run", "--profile", "quick"],
        vec!["run", "--profile=quick"],
        vec!["run", "-P", "quick"],
        vec!["run", "-Pquick"],
    ] {
        assert_eq!(remote(&args), args);
    }
}

#[test]
fn cargo_env_checks_effective_defaults_without_exposing_caller_values() {
    use harbor_rs::offload::cargo_config::project_cargo_configs_with_env;
    let repo = tempdir().unwrap();
    init_cargo_git_repo(repo.path());
    let cwd = repo.path().join("src");
    fs::create_dir(repo.path().join(".cargo")).unwrap();
    fs::create_dir(cwd.join(".cargo")).unwrap();
    fs::write(
        repo.path().join(".cargo/config.toml"),
        "[env]\nMODE='root'\n",
    )
    .unwrap();
    fs::write(
        cwd.join(".cargo/defaults.toml"),
        "[env]\nMODE='default'\nFORCED={value='a',force=true}\n",
    )
    .unwrap();
    fs::write(
        cwd.join(".cargo/config.toml"),
        "include=['defaults.toml']\n[env]\nFORCED={value='b'}\n",
    )
    .unwrap();
    let capacity = WorkerCapacity::default();
    let caps = HarborToolchainCapabilities::default();
    let projection = project_cargo_configs(repo.path(), &cwd, &capacity, &caps).unwrap();
    let mut env = BTreeMap::from([
        ("MODE".to_owned(), "default".to_owned()),
        ("FORCED".to_owned(), "custom".to_owned()),
    ]);
    evaluate_remote_eligibility(repo.path(), &cwd, "check", &[], &env, &projection).unwrap();
    for value in ["caller-only", ""] {
        env.insert("MODE".to_owned(), value.to_owned());
        let report =
            project_cargo_configs_with_env(repo.path(), &cwd, &capacity, &caps, &env).unwrap();
        assert!(!report.eligible_for_remote);
        assert!(
            !serde_json::to_string(&report)
                .unwrap()
                .contains("caller-only")
        );
        let denial =
            evaluate_remote_eligibility(repo.path(), &cwd, "check", &[], &env, &projection)
                .unwrap_err();
        assert!(
            matches!(denial, RemoteDenial::CargoConfigConflict { key, .. } if key == "env.MODE")
        );
    }
}

#[test]
fn target_specifications_stay_local_but_builtin_triples_reach_the_worker() {
    let repo = tempdir().unwrap();
    let root = repo.path();
    init_cargo_git_repo(root);
    let project = || {
        project_cargo_configs(
            root,
            root,
            &WorkerCapacity::default(),
            &HarborToolchainCapabilities::default(),
        )
        .unwrap()
    };
    let projection = project();
    let env = BTreeMap::new();
    let target = root.join("custom.json");
    fs::write(&target, "{}").unwrap();
    for args in [
        vec!["--target".into(), target.display().to_string()],
        vec!["--target=../outside.json".into()],
        vec!["--target".into(), "custom.json".into()],
        vec![
            "--target=wasm32-unknown-unknown".into(),
            "--target=targets/custom".into(),
        ],
        vec!["--target".into()],
    ] {
        assert!(
            matches!(
                evaluate_remote_eligibility(root, root, "build", &args, &env, &projection),
                Err(RemoteDenial::ForbiddenFlag { flag, .. }) if flag == "--target"
            ),
            "{args:?}"
        );
    }

    let env_target = BTreeMap::from([("CARGO_BUILD_TARGET".into(), "custom.json".into())]);
    assert!(matches!(
        evaluate_remote_eligibility(root, root, "check", &[], &env_target, &projection),
        Err(RemoteDenial::UnsupportedEnvironmentOverride { key, .. }) if key == "CARGO_BUILD_TARGET"
    ));
    let cli = evaluate_remote_eligibility(
        root,
        root,
        "build",
        &["--target=thumbv8m.main-none-eabi".into()],
        &env_target,
        &projection,
    )
    .unwrap();
    assert_eq!(cli.remote_argv, ["--target", "thumbv8m.main-none-eabi"]);
    let tail = evaluate_remote_eligibility(
        root,
        root,
        "run",
        &["--bin=demo".into(), "--".into(), "--target=app.json".into()],
        &env,
        &projection,
    )
    .unwrap();
    assert_eq!(tail.local_run_args, ["--target=app.json"]);
    assert_eq!(tail.remote_argv, ["--bin", "demo"]);

    fs::create_dir(root.join(".cargo")).unwrap();
    let config = root.join(".cargo/config.toml");
    for setting in [
        "'custom.json'",
        "['wasm32-unknown-unknown', 'targets/custom.json']",
    ] {
        fs::write(&config, format!("[build]\ntarget = {setting}\n")).unwrap();
        let report = project();
        assert!(!report.eligible_for_remote);
        assert!(matches!(
            evaluate_remote_eligibility(root, root, "check", &[], &env, &report),
            Err(RemoteDenial::CargoConfigConflict { key, .. }) if key == "build.target"
        ));
    }
}

#[test]
fn included_cargo_tools_must_relocate_with_the_checkout() {
    let repo = tempdir().unwrap();
    let root = repo.path();
    init_cargo_git_repo(root);
    let cargo = root.join(".cargo");
    fs::create_dir(&cargo).unwrap();
    fs::write(cargo.join("config.toml"), "include = ['tools.toml']\n").unwrap();
    let project = |settings: &str| {
        fs::write(cargo.join("tools.toml"), format!("[build]\n{settings}\n")).unwrap();
        project_cargo_configs(
            root,
            root,
            &WorkerCapacity::default(),
            &HarborToolchainCapabilities::default(),
        )
        .unwrap()
    };
    for key in [
        "rustc",
        "rustdoc",
        "rustc-wrapper",
        "rustc-workspace-wrapper",
    ] {
        let report = project(&format!("{key} = '../host/bin/tool'"));
        assert!(matches!(
            evaluate_remote_eligibility(root, root, "check", &[], &BTreeMap::new(), &report),
            Err(RemoteDenial::CargoConfigConflict { file, key: setting, .. })
                if file == ".cargo/tools.toml" && setting == format!("build.{key}")
        ));
    }

    let report =
        project("rustc = 'rustc'\nrustc-wrapper = 'sccache'\nrustc-workspace-wrapper = ''");
    assert!(report.eligible_for_remote, "{:?}", report.conflicts);

    fs::write(root.join("wrap"), "#!/bin/sh\nexec \"$@\"\n").unwrap();
    let report = project("rustc-wrapper = './wrap'");
    assert!(report.eligible_for_remote, "{:?}", report.conflicts);
}

#[test]
fn remote_policy_refuses_forbidden_flags_aliases_external_paths_runners_and_apple_sdk() {
    let dir = tempdir().unwrap();
    init_cargo_git_repo(dir.path());
    fs::create_dir_all(dir.path().join(".cargo")).unwrap();
    fs::write(
        dir.path().join(".cargo/config.toml"),
        "[alias]\nxtask = \"run --package xtask --\"\n",
    )
    .unwrap();

    let proj = project_cargo_configs(
        dir.path(),
        dir.path(),
        &WorkerCapacity::default(),
        &HarborToolchainCapabilities::default(),
    )
    .unwrap();
    let empty_env = BTreeMap::new();

    // Authorized operations succeed.
    for (sub, args) in [
        ("check", vec!["--locked".to_string()]),
        ("clippy", vec!["--all-targets".to_string()]),
        ("nextest", vec!["run".to_string(), "--locked".to_string()]),
        ("build", vec!["--release".to_string()]),
        (
            "run",
            vec![
                "--bin".to_string(),
                "demo".to_string(),
                "--".to_string(),
                "--config".to_string(),
                "/etc/local-app.toml".to_string(),
            ],
        ),
    ] {
        let auth =
            evaluate_remote_eligibility(dir.path(), dir.path(), sub, &args, &empty_env, &proj)
                .unwrap_or_else(|e| panic!("expected `{sub}` authorized, got {e}"));
        if sub == "run" {
            // Post-`--` args stay local and are NEVER part of remote_argv!
            assert_eq!(auth.remote_argv, vec!["--bin", "demo"]);
            assert_eq!(auth.local_run_args, vec!["--config", "/etc/local-app.toml"]);
        }
    }

    // Unauthorized ops, aliases, and toolchain overrides rejected.
    assert!(matches!(
        evaluate_remote_eligibility(dir.path(), dir.path(), "test", &[], &empty_env, &proj),
        Err(RemoteDenial::UnsupportedOperation { .. })
    ));
    assert!(matches!(
        evaluate_remote_eligibility(dir.path(), dir.path(), "xtask", &[], &empty_env, &proj),
        Err(RemoteDenial::UnsupportedOperation { .. })
    ));
    assert!(matches!(
        evaluate_remote_eligibility(
            dir.path(),
            dir.path(),
            "nextest",
            &["list".to_string()],
            &empty_env,
            &proj
        ),
        Err(RemoteDenial::UnsupportedOperation { .. })
    ));
    assert!(matches!(
        evaluate_remote_eligibility(dir.path(), dir.path(), "+nightly", &[], &empty_env, &proj),
        Err(RemoteDenial::UnsupportedOperation { .. })
    ));

    // Refused CLI flags: --config, --target-dir, --build-dir, external --manifest-path.
    for flag in ["--config", "--target-dir", "--build-dir"] {
        assert!(matches!(
            evaluate_remote_eligibility(
                dir.path(),
                dir.path(),
                "check",
                &[flag.to_string(), "foo".to_string()],
                &empty_env,
                &proj
            ),
            Err(RemoteDenial::ForbiddenFlag { .. })
        ));
    }
    assert!(matches!(
        evaluate_remote_eligibility(
            dir.path(),
            dir.path(),
            "check",
            &[
                "--manifest-path".to_string(),
                "../other/Cargo.toml".to_string()
            ],
            &empty_env,
            &proj
        ),
        Err(RemoteDenial::ManifestOutsideWorkspace { .. })
    ));

    // Apple/macOS target triples refused via CLI and CARGO_BUILD_TARGET.
    for triple in ["x86_64-apple-darwin", "aarch64-apple-darwin"] {
        assert!(matches!(
            evaluate_remote_eligibility(
                dir.path(),
                dir.path(),
                "build",
                &["--target".to_string(), triple.to_string()],
                &empty_env,
                &proj
            ),
            Err(RemoteDenial::AppleDarwinTarget { .. })
        ));
        let mut target_env = BTreeMap::new();
        target_env.insert("CARGO_BUILD_TARGET".to_string(), triple.to_string());
        assert!(matches!(
            evaluate_remote_eligibility(dir.path(), dir.path(), "build", &[], &target_env, &proj),
            Err(RemoteDenial::AppleDarwinTarget { .. })
        ));
    }

    // Custom runner env hook refused.
    let mut runner_env = BTreeMap::new();
    runner_env.insert(
        "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER".to_string(),
        "sudo".to_string(),
    );
    assert!(matches!(
        evaluate_remote_eligibility(dir.path(), dir.path(), "check", &[], &runner_env, &proj),
        Err(RemoteDenial::CustomTargetRunner { .. })
    ));

    // `harbor-macos-sdk` consumer detection: comment-only does NOT trigger; real input DOES trigger.
    fs::write(
        dir.path().join("flake.nix"),
        "# Values mirror rs-harbor-macos-sdk-pin/flake.nix\n{ outputs = _: {}; }\n",
    )
    .unwrap();
    assert!(detect_macos_sdk_consumer(dir.path(), &empty_env).is_none());

    fs::write(
        dir.path().join("flake.nix"),
        "{ inputs.harbor-macos-sdk-pin.url = \"git+https://github.com/caniko/harbor-macos-sdk-pin.git\"; }\n",
    )
    .unwrap();
    assert!(matches!(
        evaluate_remote_eligibility(dir.path(), dir.path(), "check", &[], &empty_env, &proj),
        Err(RemoteDenial::MacosSdkConsumer { .. })
    ));
    fs::remove_file(dir.path().join("flake.nix")).unwrap();

    // External `path = "../..."` dependency refused.
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\next = { path = \"../external-crate\" }\n",
    )
    .unwrap();
    assert!(matches!(
        evaluate_remote_eligibility(dir.path(), dir.path(), "check", &[], &empty_env, &proj),
        Err(RemoteDenial::ExternalPathDependency { .. })
    ));

    fs::remove_file(dir.path().join("Cargo.toml")).unwrap();
    let nested = dir.path().join("app/src");
    fs::create_dir_all(&nested).unwrap();
    fs::write(
        dir.path().join("app/Cargo.toml"),
        "[package]\nname='app'\nversion='1.0.0'\n[dependencies]\next={path='../../outside'}\n",
    )
    .unwrap();
    let nested_projection = project_cargo_configs(
        dir.path(),
        &nested,
        &WorkerCapacity::default(),
        &HarborToolchainCapabilities::default(),
    )
    .unwrap();
    assert!(matches!(
        evaluate_remote_eligibility(
            dir.path(),
            &nested,
            "check",
            &[],
            &empty_env,
            &nested_projection
        ),
        Err(RemoteDenial::ExternalPathDependency { .. })
    ));
}

#[test]
fn descriptor_and_socket_security_checks_refuse_untrusted_owner_mode_and_symlinks() {
    let dir = tempdir().unwrap();
    let uid = current_effective_uid();
    let desc_path = write_descriptor_file(dir.path(), "canix/offload.sock", None, 180);
    assert_eq!(uid, fs::metadata(&desc_path).unwrap().uid());

    // Non-root descriptor MUST be rejected by TrustPolicy::production() when running as non-root.
    if uid != 0 {
        assert!(load_and_validate_descriptor(&desc_path, TrustPolicy::production()).is_err());
    }

    // Group/world-writable descriptor refused even for matching UID.
    fs::set_permissions(&desc_path, fs::Permissions::from_mode(0o666)).unwrap();
    assert!(load_and_validate_descriptor(&desc_path, TrustPolicy::for_uid(uid)).is_err());
    fs::set_permissions(&desc_path, fs::Permissions::from_mode(0o644)).unwrap();

    // Symlinked descriptor refused.
    let sym_desc = dir.path().join("sym-desc.json");
    std::os::unix::fs::symlink(&desc_path, &sym_desc).unwrap();
    assert!(load_and_validate_descriptor(&sym_desc, TrustPolicy::for_uid(uid)).is_err());

    // Alternate socket path refused.
    let bad_sock_desc = write_descriptor_file(dir.path(), "canix/other.sock", None, 180);
    let (rt, canix_dir, sock_path) = prepare_runtime_dir();
    assert!(load_runtime_from(&bad_sock_desc, rt.path(), TrustPolicy::for_uid(uid)).is_err());

    // Directory mode != 0700 or socket mode != 0600 refused.
    let _listener = UnixListener::bind(&sock_path).unwrap();
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(
        validate_runtime_socket(rt.path(), "canix/offload.sock", TrustPolicy::for_uid(uid))
            .is_err()
    );
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(&canix_dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        validate_runtime_socket(rt.path(), "canix/offload.sock", TrustPolicy::for_uid(uid))
            .is_err()
    );
    fs::set_permissions(&canix_dir, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        validate_runtime_socket(rt.path(), "canix/offload.sock", TrustPolicy::for_uid(uid)).is_ok()
    );

    let stream = UnixStream::connect(&sock_path).unwrap();
    verify_peer_uid(&stream, uid).unwrap();
    assert!(verify_peer_uid(&stream, uid ^ 1).is_err());
}

#[test]
fn stalled_probe_bodies_respect_the_original_deadline() {
    use harbor_rs::offload::client::{BrokerClient, BrokerError};

    let (rt, _canix_dir, socket) = prepare_runtime_dir();
    let listener = UnixListener::bind(&socket).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
    let client = BrokerClient::new(
        rt.path().to_path_buf(),
        "canix/offload.sock".to_string(),
        TrustPolicy::for_uid(current_effective_uid()),
    );
    for partial in [
        "Content-Length: 2\r\n\r\n{",
        "Transfer-Encoding: chunked\r\n\r\n2\r\n{",
        "Connection: close\r\n\r\n{",
    ] {
        thread::scope(|scope| {
            let server = scope.spawn(|| {
                let mut stream = accept_broker(&listener);
                read_mock_http_request(&mut stream).unwrap();
                write!(stream, "HTTP/1.1 200 OK\r\n{partial}").unwrap();
                // Keep the response open until the client abandons the request.
                assert_eq!(stream.read(&mut [0]).unwrap(), 0);
            });
            // Only 60 ms of the 180 ms entry budget remains for this probe.
            let start = Instant::now();
            let result = client.status(start + Duration::from_millis(60), 180);
            let elapsed = start.elapsed();
            assert!(
                matches!(result, Err(BrokerError::BudgetExceeded { .. })),
                "{result:?}"
            );
            assert!(
                (60..150).contains(&elapsed.as_millis()),
                "{partial:?}: {elapsed:?}"
            );
            server.join().unwrap();
        });
    }
}

#[test]
fn slow_git_discovery_cannot_delay_auto_fallback_or_start_forced_work() {
    // Include production context discovery and the successful Cargo spawn
    // in the handoff clock, but not the time spent building locally.
    const CHILD: &str = "HARBOR_TEST_SLOW_GIT_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let mode = std::env::var("HARBOR_OFFLOAD").unwrap();
        let args = OffloadArgs {
            local_only: false,
            require_feature: Vec::new(),
            include_untracked: Vec::new(),
            fetch_artifacts: false,
            command: OffloadCommand::Cargo(CargoOffloadArgs {
                subcommand: "check".to_owned(),
                args: Vec::new(),
            }),
        };
        let start = Instant::now();
        let result = run_with_context(
            &args,
            &RuntimeContext::production().unwrap(),
            &Ed25519ArtifactSignatureVerifier::from_production_dir(),
            &harbor_rs::offload::artifacts::LocalNixStoreVerifier {
                require_nix_signature: true,
            },
            &harbor_rs::offload::nextest::HostFixtureProbe,
            start,
        );
        if mode == "remote" {
            assert!(start.elapsed() < Duration::from_millis(200));
            assert!(format!("{:#}", result.unwrap_err()).contains("preflight deadline exceeded"));
        } else {
            let outcome = result.unwrap();
            assert_eq!(outcome.exit_code, 0);
            assert!(!outcome.executed_remotely);
            assert!(outcome.reservation_elapsed_ms < 200, "{outcome:?}");
            assert!(start.elapsed() >= Duration::from_secs(1));
        }
        return;
    }

    let dir = tempdir().unwrap();
    let path = dir.path();
    let marker = path.join("cargo-ran");
    // BusyBox selects an applet by argv[0], so a symlink named cargo
    // cannot stand in for /bin/sh in the Nix sandbox.
    for (name, body) in [
        ("git", "exec sleep 1"),
        ("cargo", "test \"$1\" = check && sleep 1 && : > cargo-ran"),
    ] {
        let file = path.join(name);
        fs::write(&file, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let search = format!("{}:{}", path.display(), std::env::var("PATH").unwrap());
    for mode in ["remote", "auto"] {
        let status = Command::new(std::env::current_exe().unwrap())
            .current_dir(path)
            .env("PATH", &search)
            .env("HARBOR_OFFLOAD", mode)
            .env(CHILD, "1")
            .args([
                "--exact",
                "slow_git_discovery_cannot_delay_auto_fallback_or_start_forced_work",
            ])
            .status()
            .unwrap();
        assert!(status.success(), "{mode}: {status}");
        assert_eq!(marker.exists(), mode == "auto");
        if marker.exists() {
            fs::remove_file(&marker).unwrap();
        }

        // Check the installed CLI's diagnostics and exit code separately.
        let output = Command::new(env!("CARGO_BIN_EXE_harbor-rs"))
            .current_dir(path)
            .env("PATH", &search)
            .env("HARBOR_OFFLOAD", mode)
            .args(["offload", "cargo", "check"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("preflight deadline exceeded"),
            "{mode}: {stderr}"
        );
        assert_eq!(output.status.success(), mode == "auto");
        assert_eq!(marker.exists(), mode == "auto");
    }
}

#[test]
fn fallback_completes_under_200ms_across_100_blackhole_and_error_attempts() {
    // A concurrent fork in another test can hold Git's output pipes open
    // until exec. Give these probes their own descriptor table, like the CLI.
    const CHILD: &str = "HARBOR_TEST_FALLBACK_REPO";
    let Some(repo_dir) = std::env::var_os(CHILD) else {
        let repo = tempdir().unwrap();
        write_cargo_project(repo.path());
        // A slow Git startup can consume the entire probe budget before the
        // broker sees a request. Exercise that path in the slow-Git test above.
        // Here the child discovers a fixed workspace with no origin.
        let git = repo.path().join("git");
        fs::write(
            &git,
            r#"#!/bin/sh
case "$3 $4" in
    "rev-parse --show-toplevel") printf '%s\n' "$2" ;;
    "remote get-url") exit 2 ;;
    *) exit 1 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&git, fs::Permissions::from_mode(0o755)).unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "fallback_completes_under_200ms_across_100_blackhole_and_error_attempts",
            ])
            .env(CHILD, repo.path())
            .env("PATH", repo.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let invocations = fs::read_to_string(repo.path().join("cargo-ran")).unwrap();
        assert!(invocations.lines().eq(std::iter::repeat_n("--locked", 100)));
        return;
    };
    let repo_dir = PathBuf::from(repo_dir);
    let uid = current_effective_uid();
    let fake_cargo = check_shell(&repo_dir);

    let desc_dir = tempdir().unwrap();

    // 20 attempts each: blackhole, EOF, 403, 429 and missing broker socket.
    let mut max_ms = 0u64;
    let mut total_attempts = 0usize;

    for mode_idx in 0..5usize {
        // Include Git discovery in the budget. Only the blackhole needs a
        // shorter deadline to leave time for local dispatch under the 200 ms cap.
        let budget = if mode_idx == 0 {
            100
        } else {
            harbor_rs::offload::wire::DEFAULT_PROBE_BUDGET_MS
        };
        let desc_path = write_descriptor_file(desc_dir.path(), "canix/offload.sock", None, budget);
        let (rt, _canix_dir, sock_path) = prepare_runtime_dir();
        let stop_flag = Arc::new(AtomicUsize::new(0));
        let handle = if mode_idx < 4 {
            let listener = UnixListener::bind(&sock_path).unwrap();
            fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).unwrap();
            let stop_clone = Arc::clone(&stop_flag);
            Some(thread::spawn(move || {
                // A timeout also sends DELETE. Keep accepting through the
                // forced-remote attempt instead of counting connections.
                loop {
                    let mut stream = accept_broker(&listener);
                    if stop_clone.load(Ordering::SeqCst) > 0 {
                        break;
                    }
                    match mode_idx {
                        0 => {
                            let (method, _, _, _) = read_mock_http_request(&mut stream).unwrap();
                            if method == "POST" {
                                // Withhold the reply until the client abandons the probe.
                                assert_eq!(stream.read(&mut [0]).unwrap(), 0);
                            }
                        }
                        1 => {
                            // Immediate connection reset / EOF drop.
                            drop(stream);
                        }
                        2 => {
                            let _ = read_mock_http_request(&mut stream);
                            write_mock_http_response(
                                &mut stream,
                                403,
                                "application/json",
                                br#"{"error":"unconsented repo","code":"forbidden","reason":"repo not consented"}"#,
                            );
                        }
                        3 => {
                            let _ = read_mock_http_request(&mut stream);
                            write_mock_http_response(
                                &mut stream,
                                429,
                                "application/json",
                                br#"{"error":"saturated","code":"busy","reason":"pool full"}"#,
                            );
                        }
                        _ => unreachable!(),
                    }
                }
            }))
        } else {
            // Mode 4: Missing broker socket (no listener bound).
            None
        };

        for _ in 0..20 {
            let args = OffloadArgs {
                local_only: false,
                require_feature: Vec::new(),
                include_untracked: Vec::new(),
                fetch_artifacts: false,
                command: OffloadCommand::Cargo(CargoOffloadArgs {
                    subcommand: "check".to_string(),
                    args: vec!["--locked".to_string()],
                }),
            };
            let ctx = RuntimeContext {
                descriptor_path: desc_path.clone(),
                runtime_dir: Some(rt.path().to_path_buf()),
                policy: TrustPolicy::for_uid(uid),
                cargo_bin: fake_cargo.clone(),
                cwd: repo_dir.clone(),
                env_vars: BTreeMap::new(),
                artifact_cache_root: None,
                host_runtime: HostRuntimeSpec::detect_local(),
                capacity: WorkerCapacity::default(),
                toolchain_caps: HarborToolchainCapabilities::default(),
                affinity_policy: HostAffinityPolicy::embedded_v1(),
                prelisted_nextest_json: None,
                event_idle_timeout: Duration::from_secs(5),
            };

            let (_, sig_verifier) = test_ed25519_signer("test-k1");
            let start = Instant::now();
            let outcome = run_with_context(
                &args,
                &ctx,
                &sig_verifier,
                &AllowAllNixVerifier,
                &StaticFixtureProbe::default(),
                start,
            )
            .expect("auto fallback must succeed");
            let wall_ms = outcome.reservation_elapsed_ms;
            if mode_idx == 0 {
                assert!(wall_ms >= budget, "blackhole returned early: {outcome:?}");
            }
            max_ms = max_ms.max(wall_ms);
            total_attempts += 1;

            assert_eq!(outcome.exit_code, 0);
            assert!(!outcome.executed_remotely);
            assert!(
                wall_ms < 200,
                "fallback mode {mode_idx} exceeded 200ms bound: {wall_ms}ms, {outcome:?}"
            );
            // Blackhole, EOF drop, and missing broker must activate offline fallback;
            // 403/429 must stay standard local (not falsely offline).
            if matches!(mode_idx, 0 | 1 | 4) {
                assert!(outcome.offline_fallback, "mode {mode_idx}: {outcome:?}");
            } else {
                assert!(!outcome.offline_fallback, "mode {mode_idx}: {outcome:?}");
                let status = if mode_idx == 2 { "403" } else { "429" };
                assert!(
                    outcome
                        .fallback_reason
                        .as_deref()
                        .is_some_and(|reason| reason.contains(status)),
                    "expected broker status {status}: {outcome:?}"
                );
            }
        }

        // Also verify `HARBOR_OFFLOAD=remote` fails promptly instead of silently falling back locally!
        let mut remote_env = BTreeMap::new();
        remote_env.insert("HARBOR_OFFLOAD".to_string(), "remote".to_string());
        let remote_ctx = RuntimeContext {
            descriptor_path: desc_path,
            runtime_dir: Some(rt.path().to_path_buf()),
            policy: TrustPolicy::for_uid(uid),
            cargo_bin: fake_cargo.clone(),
            cwd: repo_dir.clone(),
            env_vars: remote_env,
            artifact_cache_root: None,
            host_runtime: HostRuntimeSpec::detect_local(),
            capacity: WorkerCapacity::default(),
            toolchain_caps: HarborToolchainCapabilities::default(),
            affinity_policy: HostAffinityPolicy::embedded_v1(),
            prelisted_nextest_json: None,
            event_idle_timeout: Duration::from_secs(5),
        };
        let remote_args = OffloadArgs {
            local_only: false,
            require_feature: Vec::new(),
            include_untracked: Vec::new(),
            fetch_artifacts: false,
            command: OffloadCommand::Cargo(CargoOffloadArgs {
                subcommand: "check".to_string(),
                args: vec!["--locked".to_string()],
            }),
        };
        let (_, sig_verifier) = test_ed25519_signer("test-k1");
        assert!(
            run_with_context(
                &remote_args,
                &remote_ctx,
                &sig_verifier,
                &AllowAllNixVerifier,
                &StaticFixtureProbe::default(),
                Instant::now()
            )
            .is_err(),
            "HARBOR_OFFLOAD=remote must fail instead of falling back locally"
        );

        stop_flag.store(1, Ordering::SeqCst);
        let _wake = UnixStream::connect(&sock_path);
        if let Some(h) = handle {
            h.join().unwrap();
        }
    }

    assert_eq!(total_attempts, 100);
    assert!(max_ms < 200, "max fallback latency {max_ms}ms >= 200ms");
}

#[test]
fn offline_sccache_child_routing_and_lspmux_parent_env_invariance() {
    use harbor_rs::offload::local::plan_child_env_for_cwd;

    let before_lspmux = capture_lspmux_env();
    let uid = current_effective_uid();
    let (rt, canix_dir, _broker_sock) = prepare_runtime_dir();
    let offline_sock = canix_dir.join("sccache-disk.sock");
    let _offline_listener = UnixListener::bind(&offline_sock).unwrap();
    fs::set_permissions(&offline_sock, fs::Permissions::from_mode(0o600)).unwrap();

    // Fake plain `sccache` binary + Harbor `sccache-rustc-wrapper` script.
    let bin_dir = tempdir().unwrap();
    let plain_sccache = bin_dir.path().join("sccache");
    fs::write(&plain_sccache, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&plain_sccache, fs::Permissions::from_mode(0o755)).unwrap();

    let wrapper = bin_dir.path().join("sccache-rustc-wrapper");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nexport SCCACHE_SERVER_UDS=/run/user/1000/disk-s3.sock\nexec {} \"$@\"\n",
            plain_sccache.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

    let mut parent_env = BTreeMap::new();
    parent_env.insert("RUSTC_WRAPPER".to_string(), wrapper.display().to_string());
    parent_env.insert("SCCACHE_BUCKET".to_string(), "atlas-s3".to_string());
    parent_env.insert(
        "SCCACHE_ENDPOINT".to_string(),
        "http://atlas:3900".to_string(),
    );
    parent_env.insert(
        "SCCACHE_MULTILEVEL_CHAIN".to_string(),
        "disk,s3".to_string(),
    );
    parent_env.insert(
        "CARGO_BUILD_BUILD_DIR".to_string(),
        "/var/tmp/cargo-build/{workspace-path-hash}".to_string(),
    );

    // Case A: offlineSccacheSocket present & listening -> routes child to plain sccache + disk-only UDS!
    let mode_with_disk_sock = LocalDispatchMode::OfflineFallback {
        runtime_dir: Some(rt.path().to_path_buf()),
        offline_sccache_socket_rel: Some("canix/sccache-disk.sock".to_string()),
        policy: TrustPolicy::for_uid(uid),
    };
    let plan_a = plan_child_env(&mode_with_disk_sock, &parent_env, None);
    assert!(plan_a.offline_sccache_active);
    assert!(!plan_a.unset_harbor_wrapper);
    assert_eq!(
        plan_a.set.get("CARGO_NET_OFFLINE").map(String::as_str),
        Some("true")
    );
    assert_eq!(
        plan_a.set.get("RUSTC_WRAPPER").map(String::as_str),
        Some(plain_sccache.to_str().unwrap())
    );
    assert_eq!(
        plan_a.set.get("SCCACHE_SERVER_UDS").map(String::as_str),
        Some(offline_sock.to_str().unwrap())
    );
    assert_eq!(
        plan_a.set.get("SCCACHE_START_SERVER").map(String::as_str),
        Some("0")
    );
    assert!(plan_a.remove.contains(&"SCCACHE_BUCKET".to_string()));
    assert!(
        plan_a
            .remove
            .contains(&"SCCACHE_MULTILEVEL_CHAIN".to_string())
    );

    // Case B: offlineSccacheSocket absent -> unsets ONLY Harbor-managed RUSTC_WRAPPER in child!
    let mode_without_sock = LocalDispatchMode::OfflineFallback {
        runtime_dir: Some(rt.path().to_path_buf()),
        offline_sccache_socket_rel: Some("canix/missing-disk.sock".to_string()),
        policy: TrustPolicy::for_uid(uid),
    };
    let plan_b = plan_child_env(&mode_without_sock, &parent_env, None);
    assert!(!plan_b.offline_sccache_active);
    assert!(plan_b.unset_harbor_wrapper);
    assert_eq!(
        plan_b.set.get("CARGO_NET_OFFLINE").map(String::as_str),
        Some("true")
    );
    assert!(plan_b.remove.contains(&"RUSTC_WRAPPER".to_string()));
    assert!(plan_b.remove.contains(&"SCCACHE_SERVER_UDS".to_string()));

    // A working disk cache must not displace a project wrapper or an explicit opt-out.
    let project = tempdir().unwrap();
    fs::create_dir(project.path().join(".cargo")).unwrap();
    let config = project.path().join(".cargo/config.toml");
    let offline_only = BTreeMap::from([("CARGO_NET_OFFLINE".to_string(), "true".to_string())]);
    let assert_preserved = |env: &BTreeMap<String, String>| {
        for mode in [&mode_with_disk_sock, &mode_without_sock] {
            let plan = plan_child_env_for_cwd(mode, project.path(), env, Some(&plain_sccache));
            assert_eq!(plan.set, offline_only);
            assert!(plan.remove.is_empty());
            assert!(!plan.offline_sccache_active);
            assert!(!plan.unset_harbor_wrapper);
        }
    };
    fs::write(&config, "[build]\nrustc-wrapper = 'instrument-rustc'\n").unwrap();
    assert_preserved(&BTreeMap::new());

    fs::write(&config, "[build]\nrustc-wrapper = 'sccache'\n").unwrap();
    for env in [
        BTreeMap::from([("CARGO_BUILD_RUSTC_WRAPPER".into(), "trace-rustc".into())]),
        BTreeMap::from([("RUSTC_WRAPPER".into(), "trace-rustc".into())]),
        BTreeMap::from([("RUSTC_WRAPPER".into(), String::new())]),
    ] {
        assert_preserved(&env);
    }

    // Parent process lspmux env vars MUST remain byte-identical!
    let after_lspmux = capture_lspmux_env();
    assert_eq!(before_lspmux, after_lspmux);
    assert_eq!(LSPMUX_INVARIANT_ENV_KEYS.len(), 6);
}

#[test]
fn ambiguous_start_ack_recovers_by_id_without_spawning_second_local_compile() {
    let repo_dir = tempdir().unwrap();
    init_cargo_git_repo(repo_dir.path());
    let uid = current_effective_uid();
    let (rt, _canix_dir, sock_path) = prepare_runtime_dir();
    let desc_dir = tempdir().unwrap();
    let desc_path = write_descriptor_file(desc_dir.path(), "canix/offload.sock", None, 180);

    let stub_dir = tempdir().unwrap();
    let local_marker = stub_dir.path().join("local-cargo-ran.txt");
    let fake_cargo = write_stub_cargo(stub_dir.path(), Some(&local_marker));

    let listener = UnixListener::bind(&sock_path).unwrap();
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).unwrap();

    let get_queries = Arc::new(AtomicUsize::new(0));
    let get_queries_srv = Arc::clone(&get_queries);

    let server = thread::spawn(move || {
        let mut req_id = String::new();
        let mut manifest_digest = String::new();
        for _ in 0..5 {
            let mut stream = accept_broker(&listener);
            let Some((method, path, _headers, body)) = read_mock_http_request(&mut stream) else {
                continue;
            };
            if method == "POST" && path == "/v1/reservations" {
                let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                req_id = v["requestId"].as_str().unwrap().to_string();
                let resp = serde_json::json!({
                    "requestId": req_id,
                    "claimId": "claim-1",
                    "generation": 1,
                    "poolId": "pool-cpu-1",
                    "grantedFeatures": [],
                    "sandboxed": false,
                    "expiresAt": "2026-12-23T01:00:00Z",
                    "deadlineMonoMs": 60000,
                    "state": "reserved",
                    "builderTunnel": null,
                    "reason": null
                });
                write_mock_http_response(
                    &mut stream,
                    201,
                    "application/json",
                    &serde_json::to_vec(&resp).unwrap(),
                );
            } else if method == "POST" && path.ends_with("/source/manifest") {
                let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                manifest_digest = v["manifestDigest"].as_str().unwrap().to_string();
                write_mock_http_response(
                    &mut stream,
                    200,
                    "application/json",
                    br#"{"missingDigests":[],"staged":true}"#,
                );
            } else if method == "POST" && path.ends_with("/start") {
                // Ambiguous start ack: drop socket immediately AFTER receiving start!
                drop(stream);
            } else if method == "GET" && path == format!("/v1/requests/{req_id}") {
                get_queries_srv.fetch_add(1, Ordering::SeqCst);
                let snap = serde_json::json!({
                    "requestId": req_id,
                    "claimId": "claim-1",
                    "generation": 1,
                    "poolId": "pool-cpu-1",
                    "lane": "cargo",
                    "state": "succeeded",
                    "sandboxed": false,
                    "expiresAt": "2026-12-23T01:00:00Z",
                    "deadlineMonoMs": 60000,
                    "podUid": "pod-abc",
                    "manifestDigest": manifest_digest,
                    "terminalResult": {
                        "exitCode": 0,
                        "state": "succeeded",
                        "manifestDigest": manifest_digest,
                        "toolchainDigest": "0".repeat(64),
                        "workerDigest": "1".repeat(64),
                        "podUid": "pod-abc",
                        "sandboxed": false,
                        "advisory": true,
                        "peakRssBytes": 123_456,
                        "artifacts": [],
                        "realizedPaths": [],
                        "reportJson": null
                    }
                });
                write_mock_http_response(
                    &mut stream,
                    200,
                    "application/json",
                    &serde_json::to_vec(&snap).unwrap(),
                );
                break;
            }
        }
    });

    let args = OffloadArgs {
        local_only: false,
        require_feature: Vec::new(),
        include_untracked: Vec::new(),
        fetch_artifacts: false,
        command: OffloadCommand::Cargo(CargoOffloadArgs {
            subcommand: "check".to_string(),
            args: vec!["--locked".to_string()],
        }),
    };
    let ctx = RuntimeContext {
        descriptor_path: desc_path,
        runtime_dir: Some(rt.path().to_path_buf()),
        policy: TrustPolicy::for_uid(uid),
        cargo_bin: fake_cargo,
        cwd: repo_dir.path().to_path_buf(),
        env_vars: BTreeMap::new(),
        artifact_cache_root: None,
        host_runtime: HostRuntimeSpec::detect_local(),
        capacity: WorkerCapacity::default(),
        toolchain_caps: HarborToolchainCapabilities::default(),
        affinity_policy: HostAffinityPolicy::embedded_v1(),
        prelisted_nextest_json: None,
        event_idle_timeout: Duration::from_secs(5),
    };

    let (_, sig_verifier) = test_ed25519_signer("test-k1");
    let outcome = run_with_context(
        &args,
        &ctx,
        &sig_verifier,
        &AllowAllNixVerifier,
        &StaticFixtureProbe::default(),
        Instant::now(),
    )
    .expect("ambiguous start must recover via GET /v1/requests/{id}");
    server.join().unwrap();

    assert!(outcome.executed_remotely);
    assert_eq!(outcome.exit_code, 0);
    assert!(get_queries.load(Ordering::SeqCst) >= 1);
    assert!(
        !local_marker.exists(),
        "local cargo MUST NOT run a duplicate compile after start was transmitted"
    );
}

// ===========================================================================
// 2. Source Integrity, Delta Sync & Worker Monotonic Snapshot Reconstructor
// ===========================================================================

#[test]
fn snapshot_delta_sync_clean_edit_rename_delete_untracked_and_zstd_framing() {
    let dir = tempdir().unwrap();
    init_cargo_git_repo(dir.path());
    fs::write(dir.path().join(".gitignore"), "ignored.tmp\n").unwrap();
    fs::write(dir.path().join(".envrc"), "use flake\n").unwrap();
    git_hermetic(dir.path(), &["add", ".gitignore", ".envrc"]);
    git_hermetic(dir.path(), &["commit", "-q", "-m", "add ignore and envrc"]);

    // Clean tree: `.envrc` excluded cleanly, manifest sorted & canonical.
    let snap1 = scan_workspace_snapshot(dir.path(), &[]).unwrap();
    assert!(!snap1.entries.iter().any(|e| e.path == ".envrc"));
    assert!(snap1.entries.iter().any(|e| e.path == "src/lib.rs"));
    assert_eq!(
        snap1.manifest_digest,
        compute_manifest_digest(&snap1.entries).unwrap()
    );

    // 1-file edit: only the edited file digest is missing; zstd stream carries ONLY 1 blob!
    fs::write(
        dir.path().join("src/lib.rs"),
        "pub fn answer() -> u32 { 99 }\n",
    )
    .unwrap();
    let snap2 = scan_workspace_snapshot(dir.path(), &[]).unwrap();
    assert_ne!(snap1.manifest_digest, snap2.manifest_digest);
    let old_digests: BTreeSet<String> = snap1
        .entries
        .iter()
        .filter_map(|e| e.sha256.clone())
        .collect();
    let missing: Vec<String> = snap2
        .entries
        .iter()
        .filter_map(|e| e.sha256.clone())
        .filter(|d| !old_digests.contains(d))
        .collect();
    assert_eq!(missing.len(), 1);
    let compressed = pack_missing_blobs_zstd(&snap2, &missing, DEFAULT_ZSTD_LEVEL).unwrap();
    let decoded = decode_blob_stream(&compressed).unwrap();
    assert_eq!(decoded.len(), 1);
    assert_eq!(decoded[0].sha256, missing[0]);
    assert_eq!(decoded[0].bytes, b"pub fn answer() -> u32 { 99 }\n");

    // Staged rename (`git mv`) + unstaged deletion.
    git_hermetic(dir.path(), &["mv", "src/lib.rs", "src/renamed.rs"]);
    fs::remove_file(dir.path().join(".gitignore")).unwrap();
    let snap3 = scan_workspace_snapshot(dir.path(), &[]).unwrap();
    assert!(!snap3.entries.iter().any(|e| e.path == "src/lib.rs"));
    assert!(snap3.entries.iter().any(|e| e.path == "src/renamed.rs"));
    assert!(!snap3.entries.iter().any(|e| e.path == ".gitignore"));

    // Untracked non-ignored file reported to stderr unless `--include-untracked` is passed.
    fs::write(dir.path().join("src/new_dev.rs"), "pub fn extra() {}\n").unwrap();
    fs::write(dir.path().join("ignored.tmp"), "ignored\n").unwrap();
    // Restore .gitignore so ignored.tmp is actually ignored.
    git_hermetic(dir.path(), &["checkout", "--", ".gitignore"]);

    let snap_omitted = scan_workspace_snapshot(dir.path(), &[]).unwrap();
    assert!(
        snap_omitted
            .omitted_untracked
            .contains(&"src/new_dev.rs".to_string())
    );
    assert!(
        !snap_omitted
            .entries
            .iter()
            .any(|e| e.path == "src/new_dev.rs")
    );
    let mut err_buf = Vec::new();
    report_omitted_untracked(&snap_omitted, &mut err_buf).unwrap();
    let err_str = String::from_utf8(err_buf).unwrap();
    assert!(err_str.contains("src/new_dev.rs"));

    let snap_inc = scan_workspace_snapshot(dir.path(), &[PathBuf::from("src/new_dev.rs")]).unwrap();
    assert!(snap_inc.entries.iter().any(|e| e.path == "src/new_dev.rs"));
    assert!(
        !snap_inc
            .omitted_untracked
            .contains(&"src/new_dev.rs".to_string())
    );

    // Gitignored file refused by `--include-untracked`.
    assert!(scan_workspace_snapshot(dir.path(), &[PathBuf::from("ignored.tmp")]).is_err());
}

#[test]
fn snapshot_rejects_secrets_escaping_symlinks_special_files_lfs_and_dirty_gitlinks() {
    // 1. Tracked secret files MUST be refused even when tracked in Git.
    for secret_name in [
        "secret.age",
        "cert.pem",
        "private.key",
        "aws-credentials.json",
        ".env",
        ".env.local",
        ".netrc",
    ] {
        let dir = tempdir().unwrap();
        init_cargo_git_repo(dir.path());
        fs::write(dir.path().join(secret_name), "top-secret").unwrap();
        git_hermetic(dir.path(), &["add", "-f", secret_name]);
        assert!(
            scan_workspace_snapshot(dir.path(), &[]).is_err(),
            "tracked secret `{secret_name}` MUST be refused"
        );
    }

    // 2. Escaping symlinks (relative & absolute) refused; valid internal symlink accepted.
    {
        let dir = tempdir().unwrap();
        init_cargo_git_repo(dir.path());
        std::os::unix::fs::symlink("../../etc/passwd", dir.path().join("escape_rel")).unwrap();
        git_hermetic(dir.path(), &["add", "escape_rel"]);
        assert!(scan_workspace_snapshot(dir.path(), &[]).is_err());
    }
    {
        let dir = tempdir().unwrap();
        init_cargo_git_repo(dir.path());
        std::os::unix::fs::symlink("/etc/passwd", dir.path().join("escape_abs")).unwrap();
        git_hermetic(dir.path(), &["add", "escape_abs"]);
        assert!(scan_workspace_snapshot(dir.path(), &[]).is_err());
    }
    {
        let dir = tempdir().unwrap();
        init_cargo_git_repo(dir.path());
        std::os::unix::fs::symlink("src/lib.rs", dir.path().join("internal_link")).unwrap();
        git_hermetic(dir.path(), &["add", "internal_link"]);
        let snap = scan_workspace_snapshot(dir.path(), &[]).unwrap();
        assert!(snap.entries.iter().any(|e| e.path == "internal_link"));
    }

    // 3. Unresolved Git LFS pointer refused.
    {
        let dir = tempdir().unwrap();
        init_cargo_git_repo(dir.path());
        fs::write(
            dir.path().join("asset.bin"),
            "version https://git-lfs.github.com/spec/v1\noid sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\nsize 1024\n",
        )
        .unwrap();
        git_hermetic(dir.path(), &["add", "asset.bin"]);
        assert!(scan_workspace_snapshot(dir.path(), &[]).is_err());
    }

    // 4. Special file (FIFO) refused when replacing a tracked file or passed via --include-untracked.
    {
        let dir = tempdir().unwrap();
        init_cargo_git_repo(dir.path());
        let fifo = dir.path().join("pipe_entry");
        let mkfifo_ok = Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success();
        assert!(mkfifo_ok);
        assert!(scan_workspace_snapshot(dir.path(), &[PathBuf::from("pipe_entry")]).is_err());
    }

    // 5. Gitlink (submodule): clean verified SHA accepted; dirty or wrong-HEAD submodule refused!
    {
        let sub_origin = tempdir().unwrap();
        init_cargo_git_repo(sub_origin.path());
        let super_dir = tempdir().unwrap();
        init_cargo_git_repo(super_dir.path());
        git_hermetic(
            super_dir.path(),
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                sub_origin.path().to_str().unwrap(),
                "deps/sub",
            ],
        );
        git_hermetic(super_dir.path(), &["commit", "-q", "-m", "add submodule"]);

        // Clean submodule accepted and SHA recorded!
        let clean_snap = scan_workspace_snapshot(super_dir.path(), &[]).unwrap();
        assert_eq!(clean_snap.submodules.len(), 1);
        assert_eq!(clean_snap.submodules[0].path, "deps/sub");
        assert_eq!(clean_snap.submodules[0].sha.len(), 40);

        // Dirty submodule refused!
        fs::write(super_dir.path().join("deps/sub/dirty.txt"), "dirty").unwrap();
        assert!(scan_workspace_snapshot(super_dir.path(), &[]).is_err());
    }
}

#[test]
fn worker_reconstructor_monotonic_mtime_build_rs_invalidation_and_clean_env() {
    let pod_root = tempdir().unwrap();
    let paths = WorkerPaths {
        workspace_dir: pod_root.path().join("workspace/demo"),
        state_dir: pod_root.path().join("state"),
    };
    let reconstructor = WorkerReconstructor::new(paths.clone());

    let make_entry = |path: &str, content: &[u8]| {
        let sha = sha256_hex(content);
        (
            SourceManifestEntry {
                path: path.to_string(),
                kind: harbor_rs::offload::wire::SourceEntryKind::File,
                executable: false,
                sha256: Some(sha.clone()),
                size: content.len() as u64,
                link_target: None,
            },
            (sha, content.to_vec()),
        )
    };

    let affinity = StickyVolumeKey {
        trust: "dev".to_string(),
        owner: "can".to_string(),
        canonical_repo_id: "caniko/demo".to_string(),
        worktree_id: "wt-1".to_string(),
        system: "x86_64-linux".to_string(),
        target_triple: "x86_64-unknown-linux-gnu".to_string(),
        toolchain_dev_shell_digest: "a".repeat(64),
        lock_digests: BTreeMap::from([("Cargo.lock".to_string(), "b".repeat(64))]),
        projected_config_digest: "c".repeat(64),
        profile: "dev".to_string(),
        features: vec!["default".to_string()],
    };

    let lease1 = WorkerLease {
        claim_id: "claim-1".to_string(),
        generation: 1,
        pod_uid: "pod-1".to_string(),
        branch_id: Some("main".to_string()),
    };

    // Initial snapshot with `src/lib.rs`, `build.rs`, `data/input.txt`, and `obsolete.rs`.
    let (e_build, b_build) = make_entry(
        "build.rs",
        b"fn main() { println!(\"cargo:rerun-if-changed=data/input.txt\"); }\n",
    );
    let (e_input1, b_input1) = make_entry("data/input.txt", b"v1\n");
    let (e_obs, b_obs) = make_entry("obsolete.rs", b"// delete me\n");
    let (e_lib, b_lib) = make_entry("src/lib.rs", b"pub fn x() -> u32 { 1 }\n");

    let entries1 = vec![e_build.clone(), e_input1, e_obs, e_lib.clone()];
    let blobs1: BTreeMap<String, Vec<u8>> = [b_build.clone(), b_input1, b_obs, b_lib.clone()]
        .into_iter()
        .collect();

    let t0: u128 = 1_750_000_000_000_000_000;
    let rec1 = reconstructor
        .reconstruct(&lease1, &affinity, &entries1, &blobs1, &FixedClock(t0))
        .unwrap();
    assert_eq!(rec1.written_paths.len(), 4);
    assert!(rec1.invalidated_reasons.is_empty());

    // Place a warm build artifact marker inside `/state/target` to observe invalidation behavior.
    fs::write(paths.target_dir().join("warm.fingerprint"), "warm").unwrap();
    let t_build_done = t0 + 5_000_000; // +5 ms
    let handoff1 = reconstructor
        .record_build_completed_verified(&rec1.state, &affinity, &FixedClock(t_build_done))
        .unwrap();

    // Snapshot 2: worker clock steps BACKWARD by 60 seconds (NTP skew!), `data/input.txt` changes,
    // `obsolete.rs` deleted, `renamed.rs` added, `src/lib.rs` unchanged. Because the source
    // manifest changed, the clean authenticated handoff MUST still wipe writable sticky state so
    // a prior untrusted build script cannot poison cached artifacts reused by this revision.
    let (e_input2, b_input2) = make_entry("data/input.txt", b"v2-changed\n");
    let (e_renamed, b_renamed) = make_entry("renamed.rs", b"pub fn r() {}\n");
    let entries2 = vec![e_build, e_input2, e_renamed, e_lib];
    let blobs2: BTreeMap<String, Vec<u8>> =
        [b_build, b_input2, b_renamed, b_lib].into_iter().collect();
    let lease2 = WorkerLease {
        claim_id: "claim-2".to_string(),
        generation: 2,
        pod_uid: "pod-1".to_string(),
        branch_id: Some("main".to_string()),
    };
    let skewed_back_clock = FixedClock(t0 - 60_000_000_000);
    let rec2 = reconstructor
        .reconstruct_with_handoff(
            &lease2,
            &affinity,
            Some(&handoff1.handoff),
            &entries2,
            &blobs2,
            &skewed_back_clock,
        )
        .unwrap();
    assert!(rec2.applied_mtime_ns > handoff1.last_build_mtime_ns);
    assert!(
        rec2.invalidated_reasons
            .contains(&StateInvalidationReason::SourceManifestChanged),
        "source manifest change must invalidate sticky state: {:?}",
        rec2.invalidated_reasons
    );
    assert!(
        !paths.target_dir().join("warm.fingerprint").exists(),
        "source manifest change must wipe stale writable target state"
    );
    assert!(!paths.workspace_dir.join("obsolete.rs").exists());
    assert_eq!(rec2.deleted_paths, vec!["obsolete.rs"]);
    assert!(rec2.unchanged_paths.is_empty());
    assert_eq!(
        rec2.written_paths,
        vec!["build.rs", "data/input.txt", "renamed.rs", "src/lib.rs"]
    );
    assert_eq!(
        fs::read_to_string(paths.workspace_dir.join("data/input.txt")).unwrap(),
        "v2-changed\n"
    );

    // Stale fencing generation rejected!
    let stale_lease = WorkerLease {
        claim_id: "claim-stale".to_string(),
        generation: 1,
        pod_uid: "pod-1".to_string(),
        branch_id: Some("main".to_string()),
    };
    assert!(
        reconstructor
            .reconstruct(&stale_lease, &affinity, &entries2, &blobs2, &FixedClock(t0))
            .is_err()
    );

    // Branch + writer + affinity discontinuity invalidates `/state/{target,build}`!
    let mut new_affinity = affinity;
    new_affinity.profile = "release".to_string();
    let lease3 = WorkerLease {
        claim_id: "claim-3".to_string(),
        generation: 3,
        pod_uid: "pod-2".to_string(),
        branch_id: Some("feat/next".to_string()),
    };
    let rec3 = reconstructor
        .reconstruct(&lease3, &new_affinity, &entries2, &blobs2, &FixedClock(t0))
        .unwrap();
    assert!(
        rec3.invalidated_reasons
            .contains(&StateInvalidationReason::AffinityKeyChanged)
    );
    assert!(
        rec3.invalidated_reasons
            .contains(&StateInvalidationReason::BranchDiscontinuity)
    );
    assert!(
        rec3.invalidated_reasons
            .contains(&StateInvalidationReason::WriterDiscontinuity)
    );
    assert!(
        !paths.target_dir().join("warm.fingerprint").exists(),
        "/state/target must be invalidated on discontinuity"
    );

    // Clean credential-free worker dev-shell env builder + credential file guard + CARGO_HOME override detection.
    let mut inherited = BTreeMap::new();
    inherited.insert("PATH".to_string(), "/nix/store/bin".to_string());
    inherited.insert("CARGO_HOME".to_string(), "/home/example/.cargo".to_string());
    inherited.insert("RUSTFLAGS".to_string(), "-C target-cpu=native".to_string());
    inherited.insert(
        "SCCACHE_SERVER_UDS".to_string(),
        "/run/user/1000/sccache.sock".to_string(),
    );
    inherited.insert("GITHUB_TOKEN".to_string(), "ghp_secret".to_string());

    let worker_env = BTreeMap::from([("CARGO_BUILD_JOBS".to_string(), "8".to_string())]);
    let prepared =
        prepare_worker_dev_shell_env(&paths, &inherited, &worker_env, None, None).unwrap();
    assert_eq!(
        prepared.env.get("HOME").unwrap(),
        &paths.home_dir().display().to_string()
    );
    assert_eq!(
        prepared.env.get("XDG_CACHE_HOME").unwrap(),
        &paths.cache_dir().display().to_string()
    );
    assert_eq!(
        prepared.env.get("CARGO_TARGET_DIR").unwrap(),
        &paths.target_dir().display().to_string()
    );
    assert_eq!(
        prepared.env.get("CARGO_BUILD_BUILD_DIR").unwrap(),
        &paths.build_dir().display().to_string()
    );
    assert!(!prepared.env.contains_key("RUSTFLAGS"));
    assert!(!prepared.env.contains_key("CARGO_HOME"));
    assert!(!prepared.env.contains_key("SCCACHE_SERVER_UDS"));
    assert!(!prepared.env.contains_key("GITHUB_TOKEN"));

    // Credential file present before cargo-home-hook MUST fail closed!
    fs::write(
        paths.home_dir().join("credentials.toml"),
        "token = \"leak\"",
    )
    .unwrap();
    assert!(verify_zero_credential_files(&paths.home_dir()).is_err());
    assert!(prepare_worker_dev_shell_env(&paths, &inherited, &worker_env, None, None).is_err());
    fs::remove_file(paths.home_dir().join("credentials.toml")).unwrap();

    // Project-owned CARGO_HOME override detection.
    let mut post_ok = BTreeMap::new();
    post_ok.insert(
        "CARGO_HOME".to_string(),
        format!(
            "{}/harbor-rs/cargo-config-deadbeef",
            paths.cache_dir().display()
        ),
    );
    assert!(detect_project_cargo_home_override(&post_ok, &paths).is_none());

    let mut post_override = BTreeMap::new();
    post_override.insert(
        "CARGO_HOME".to_string(),
        "/workspace/demo/.cargo-home".to_string(),
    );
    assert_eq!(
        detect_project_cargo_home_override(&post_override, &paths).as_deref(),
        Some("/workspace/demo/.cargo-home")
    );
}

// ===========================================================================
// 3. Lossless `toml_edit` Projection Across All §2.3 Patterns
// ===========================================================================

#[test]
fn cargo_config_projection_covers_all_section_2_3_patterns_and_cli_json() {
    // Worker parallelism formula: max(1, min(floor(cpuMillis/1000), floor(usableMiB/2048)))
    assert_eq!(
        compute_worker_jobs(&WorkerCapacity {
            cpu_millis: 16_000,
            usable_mib: 12_288, // floor(12288/2048) = 6
            memory_heavy_profile_cap: None,
            explicit_cli_jobs: None,
        }),
        6
    );
    assert_eq!(
        compute_worker_jobs(&WorkerCapacity {
            cpu_millis: 16_000,
            usable_mib: 32_768,
            memory_heavy_profile_cap: Some(4),
            explicit_cli_jobs: Some(3),
        }),
        3
    );
    assert_eq!(
        compute_worker_jobs(&WorkerCapacity {
            cpu_millis: 500,
            usable_mib: 1024,
            memory_heavy_profile_cap: None,
            explicit_cli_jobs: None,
        }),
        1
    );

    let caps_mold = HarborToolchainCapabilities {
        native_linux_triple: "x86_64-unknown-linux-gnu".to_string(),
        supplies_verified_clang_mold: true,
        generated_mold_flags: vec!["-C".to_string(), "link-arg=-fuse-ld=mold".to_string()],
        custom_abi_requirement: false,
    };

    // 1. Two-job clamp config: jobs = 2 stripped, comments preserved, ZERO RUSTFLAGS emitted.
    {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".cargo")).unwrap();
        let orig = "# two-job clamp\n[build]\njobs = 2\n";
        fs::write(dir.path().join(".cargo/config.toml"), orig).unwrap();
        let report = project_cargo_configs(
            dir.path(),
            dir.path(),
            &WorkerCapacity::default(),
            &caps_mold,
        )
        .unwrap();
        assert!(report.eligible_for_remote);
        assert_eq!(report.worker_jobs, 16);
        assert!(!report.worker_env.contains_key("RUSTFLAGS"));
        assert_eq!(report.worker_env.get("CARGO_BUILD_JOBS").unwrap(), "16");
        assert_eq!(report.worker_env.get("NEXTEST_TEST_THREADS").unwrap(), "16");
        assert_eq!(report.worker_env.get("NUM_JOBS").unwrap(), "16");
        assert!(report.removed_keys.iter().any(|k| k.key == "build.jobs"));
        assert!(
            report.files[0]
                .projected_content
                .contains("# two-job clamp")
        );
        assert!(!report.files[0].projected_content.contains("jobs = 2"));
        // Read-only: local checkout file MUST remain byte-identical!
        assert_eq!(
            fs::read_to_string(dir.path().join(".cargo/config.toml")).unwrap(),
            orig
        );
    }

    // 2. Multi-target mold config: jobs = 8, linker = "gcc", -fuse-ld=mold deduped while preserving -Wl,-rpath,$ORIGIN,
    //    Windows MSVC rust-lld, Android NDK, [resolver], and comments.
    {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".cargo")).unwrap();
        let mold_rpath_toml = r#"# multi-target mold config
[build]
jobs = 8

[target.x86_64-unknown-linux-gnu]
linker = "gcc"
rustflags = [
  "-C",
  "link-arg=-fuse-ld=mold",
  "-C",
  "link-arg=-Wl,-rpath,$ORIGIN",
]

[target.x86_64-pc-windows-msvc]
linker = "rust-lld"
rustflags = []

[target.aarch64-linux-android]
rustflags = ["-C", "link-arg=-fuse-ld=lld", "-C", "link-arg=-Wl,-z,max-page-size=16384"]

[resolver]
incompatible-rust-versions = "allow"
"#;
        fs::write(dir.path().join(".cargo/config.toml"), mold_rpath_toml).unwrap();
        let report = project_cargo_configs(
            dir.path(),
            dir.path(),
            &WorkerCapacity::default(),
            &caps_mold,
        )
        .unwrap();
        assert!(report.eligible_for_remote);
        let projected = &report.files[0].projected_content;
        assert!(!projected.contains("jobs = 8"));
        assert!(!projected.contains("linker = \"gcc\""));
        assert!(!projected.contains("link-arg=-fuse-ld=mold"));
        assert!(projected.contains("link-arg=-Wl,-rpath,$ORIGIN"));
        assert!(projected.contains("linker = \"rust-lld\""));
        assert!(projected.contains("max-page-size=16384"));
        assert!(projected.contains("incompatible-rust-versions = \"allow\""));
        assert!(projected.contains("# multi-target mold config"));
        assert_eq!(report.removed_keys.len(), 3);

        // When Harbor does NOT supply clang/mold (or custom ABI requirement), leave gcc & mold untouched!
        let caps_no_mold = HarborToolchainCapabilities {
            native_linux_triple: "x86_64-unknown-linux-gnu".to_string(),
            supplies_verified_clang_mold: false,
            generated_mold_flags: Vec::new(),
            custom_abi_requirement: false,
        };
        let report_no_mold = project_cargo_configs(
            dir.path(),
            dir.path(),
            &WorkerCapacity::default(),
            &caps_no_mold,
        )
        .unwrap();
        assert!(
            report_no_mold.files[0]
                .projected_content
                .contains("linker = \"gcc\"")
        );
        assert!(
            report_no_mold.files[0]
                .projected_content
                .contains("link-arg=-fuse-ld=mold")
        );

        for caps in [&caps_mold, &caps_no_mold] {
            for (target, linker) in [
                ("x86_64-unknown-linux-gnu", "/home/user/tools/clang"),
                ("cfg(unix)", "../host-tools/clang"),
                ("aarch64-unknown-linux-gnu", "/opt/arm/ld"),
            ] {
                fs::write(
                    dir.path().join(".cargo/config.toml"),
                    format!("[target.'{target}']\nlinker = '{linker}'\n"),
                )
                .unwrap();
                let report =
                    project_cargo_configs(dir.path(), dir.path(), &WorkerCapacity::default(), caps)
                        .unwrap();
                assert!(matches!(
                    evaluate_remote_eligibility(dir.path(), dir.path(), "build", &[], &BTreeMap::new(), &report),
                    Err(RemoteDenial::CargoConfigConflict { key, .. })
                        if key == format!("target.{target}.linker")
                ));
            }
        }
    }

    // 3. Semantic preservation: tokio_unstable, wasm32, thumbv8m, MSVC crt-static,
    //    [alias], [patch.crates-io], [source.*], and [profile.dev].
    {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".cargo")).unwrap();
        fs::create_dir_all(dir.path().join("vendor")).unwrap();
        fs::create_dir_all(dir.path().join("patches/foo")).unwrap();
        let semantic_toml = r#"[build]
rustflags = ["--cfg", "tokio_unstable"]

[target.wasm32-unknown-unknown]
rustflags = ["--cfg", "web_sys_unstable_apis", '--cfg', 'getrandom_backend="wasm_js"']

[target.thumbv8m.main-none-eabihf]
rustflags = ["-C", "panic=abort", "-C", "target-cpu=cortex-m33"]

[target.'cfg(all(windows, target_env = "msvc"))']
rustflags = ["-C", "target-feature=+crt-static"]

[alias]
xtask = "run --quiet --package modde-xtask --"

[patch.crates-io]
foo = { path = "patches/foo" }

[source.vendored-sources]
directory = "vendor"

[profile.dev]
debug = "line-tables-only"
split-debuginfo = "unpacked"
"#;
        fs::write(dir.path().join(".cargo/config.toml"), semantic_toml).unwrap();
        let report = project_cargo_configs(
            dir.path(),
            dir.path(),
            &WorkerCapacity::default(),
            &caps_mold,
        )
        .unwrap();
        assert!(
            report.eligible_for_remote,
            "conflicts: {:?}",
            report.conflicts
        );
        assert!(report.removed_keys.is_empty());
        assert!(!report.files[0].changed);
        assert_eq!(report.files[0].projected_content, semantic_toml);
        assert_eq!(report.configured_aliases, vec!["xtask"]);

        // CLI `harbor-rs offload project-config --json` parity test.
        let cli_out = AssertCommand::cargo_bin("harbor-rs")
            .unwrap()
            .env_remove("CARGO_HOME")
            .env_remove("HOME")
            .env_remove("XDG_CACHE_HOME")
            .args([
                "offload",
                "project-config",
                "--json",
                "--workspace-root",
                dir.path().to_str().unwrap(),
                "--working-dir",
                dir.path().to_str().unwrap(),
            ])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let json: serde_json::Value = serde_json::from_slice(&cli_out).unwrap();
        assert_eq!(json["schemaVersion"], 1);
        assert_eq!(json["eligibleForRemote"], true);
        assert_eq!(json["originalDigest"], json["projectedDigest"]);
    }

    // 4. Legacy `.cargo/config` precedence + external `include` rejection + `target.*.runner` conflict.
    {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".cargo")).unwrap();
        fs::write(
            dir.path().join(".cargo/config"),
            "include = [\"../../outside.toml\"]\n[target.x86_64-unknown-linux-gnu]\nrunner = \"qemu-x86_64\"\n",
        )
        .unwrap();
        fs::write(dir.path().join(".cargo/config.toml"), "[build]\njobs = 2\n").unwrap();

        let report = project_cargo_configs(
            dir.path(),
            dir.path(),
            &WorkerCapacity::default(),
            &caps_mold,
        )
        .unwrap();
        assert!(!report.eligible_for_remote);
        assert!(
            report
                .discovered_files
                .iter()
                .any(|d| d.legacy_format && d.shadowed_by.is_none())
        );
        assert!(
            report
                .discovered_files
                .iter()
                .any(|d| !d.legacy_format && d.shadowed_by.as_deref() == Some(".cargo/config"))
        );
        assert!(report.conflicts.iter().any(|c| c.key == "include"));
        assert!(
            report
                .conflicts
                .iter()
                .any(|c| c.key == "target.x86_64-unknown-linux-gnu.runner")
        );
    }
}

// ===========================================================================
// 4. Nextest Partition Reconciliation, Diagnostics Rewrite & Verified ELF Execution
// ===========================================================================

#[test]
fn nextest_filtersets_treat_data_driven_names_as_literals() {
    use harbor_rs::offload::nextest::TestPartitionPlan;
    let listed = parse_nextest_list_json(
        &serde_json::json!({
            "rust-suites": {
                "pkg::suite,a)": {"testcases":{
                    r"dbus_case::fixtures/a,b.json": {},
                    r"case) | all() \file": {}
                }}
            }
        })
        .to_string(),
    )
    .unwrap();
    let mut fixtures = StaticFixtureProbe::default();
    fixtures.available.insert(LocalFixtureKind::Dbus);
    let plan = partition_nextest_inventory(
        "github.com/caniko/queryfabric",
        &listed,
        IgnoredPolicy::Default,
        &HostAffinityPolicy::embedded_v1(),
        &fixtures,
    );
    let remote = plan.remote_filter_payload();
    let selector = r"binary_id(=pkg::suite\,a\)) & test(=case\) | all(\) \\file)";
    assert_eq!(remote["selectors"][0]["filterExpr"], selector);
    assert_eq!(remote["filterExpr"], format!("({selector})"));
    assert_eq!(
        TestPartitionPlan::build_nextest_filter_expr(&plan.local_tests).as_deref(),
        Some(r"(binary_id(=pkg::suite\,a\)) & test(=dbus_case::fixtures/a\,b.json))")
    );
}

#[test]
fn nextest_host_affinity_partitioning_reconciliation_and_blocked_fixtures() {
    let nextest_json = r#"{
      "rust-suites": {
        "queryfabric::unit": {
          "package-name": "queryfabric",
          "binary-id": "queryfabric::unit",
          "binary-name": "unit",
          "testcases": {
            "pure_planner_join": { "kind": "test", "ignored": false, "filter-match": { "status": "matches" } },
            "pure_sql_parser": { "kind": "test", "ignored": false, "filter-match": { "status": "matches" } },
            "dbus_session_probe": { "kind": "test", "ignored": false, "filter-match": { "status": "matches" } },
            "oo7_keyring_unlock": { "kind": "test", "ignored": false, "filter-match": { "status": "matches" } },
            "fido2_nitrokey_touch": { "kind": "test", "ignored": false, "filter-match": { "status": "matches" } },
            "wayland_vulkan_surface": { "kind": "test", "ignored": false, "filter-match": { "status": "matches" } },
            "adb_usb_forward": { "kind": "test", "ignored": false, "filter-match": { "status": "matches" } },
            "hwmon_temp_sensor": { "kind": "test", "ignored": false, "filter-match": { "status": "matches" } },
            "systemd_user_unit_reload": { "kind": "test", "ignored": false, "filter-match": { "status": "matches" } },
            "cgroup_psi_stall": { "kind": "test", "ignored": false, "filter-match": { "status": "matches" } },
            "local_postgres_roundtrip": { "kind": "test", "ignored": false, "filter-match": { "status": "matches" } },
            "clickhouse_ingest_local": { "kind": "test", "ignored": false, "filter-match": { "status": "matches" } },
            "ignored_heavy_bench": { "kind": "test", "ignored": true, "filter-match": { "status": "matches" } },
            "filtered_out_case": { "kind": "test", "ignored": false, "filter-match": { "status": "mismatch" } }
          }
        }
      }
    }"#;

    let listed = parse_nextest_list_json(nextest_json).unwrap();
    let policy = HostAffinityPolicy::embedded_v1();

    // Unknown repo stays 100% host-local!
    let unknown_cls = policy.classify("caniko/unclassified-repo", "pkg::unit", "pure_math");
    assert_eq!(unknown_cls.affinity, TestAffinity::HostLocal);

    // Approved pilot repo (`caniko/queryfabric`): pure tests go remote, ALL 10 hard-deny categories stay local!
    let mut all_fixtures = StaticFixtureProbe::default();
    for f in [
        LocalFixtureKind::Dbus,
        LocalFixtureKind::KeyringOo7,
        LocalFixtureKind::Fido2Nitrokey,
        LocalFixtureKind::WaylandX11Vulkan,
        LocalFixtureKind::AdbUsb,
        LocalFixtureKind::SysfsHwmon,
        LocalFixtureKind::SystemdUser,
        LocalFixtureKind::CgroupsPsi,
        LocalFixtureKind::LocalPostgres,
        LocalFixtureKind::LocalClickHouse,
    ] {
        all_fixtures.available.insert(f);
    }

    let plan = partition_nextest_inventory(
        "github.com/caniko/queryfabric",
        &listed,
        IgnoredPolicy::Default,
        &policy,
        &all_fixtures,
    );
    assert_eq!(plan.requested_inventory.len(), 12); // excludes ignored + mismatch
    assert_eq!(plan.remote_tests.len(), 2);
    assert_eq!(plan.local_tests.len(), 10);
    assert!(plan.blocked_tests.is_empty());

    // Disjoint + exact inventory equality passes.
    let rec_ok = reconcile_partitions(&plan, &plan.remote_tests, &plan.local_tests, 0, 0).unwrap();
    assert_eq!(rec_ok.status, ReconciliationStatus::Passed);
    assert_eq!(rec_ok.exit_code, 0);
    let swapped = reconcile_partitions(&plan, &plan.local_tests, &plan.remote_tests, 0, 0).unwrap();
    assert_eq!(swapped.status, ReconciliationStatus::Failed);
    assert_ne!(swapped.exit_code, 0);

    // Overlap between executed_remote and executed_local MUST error!
    let mut overlapping_local = plan.local_tests.clone();
    overlapping_local.insert(TestId {
        binary_id: "queryfabric::unit".to_string(),
        test_name: "pure_sql_parser".to_string(),
    });
    assert!(reconcile_partitions(&plan, &plan.remote_tests, &overlapping_local, 0, 0).is_err());

    // Missing test MUST fail!
    let mut missing_remote = plan.remote_tests.clone();
    missing_remote.remove(&TestId {
        binary_id: "queryfabric::unit".to_string(),
        test_name: "pure_sql_parser".to_string(),
    });
    let rec_missing =
        reconcile_partitions(&plan, &missing_remote, &plan.local_tests, 0, 0).unwrap();
    assert_eq!(rec_missing.status, ReconciliationStatus::Failed);
    assert_ne!(rec_missing.exit_code, 0);
    assert_eq!(rec_missing.missing.len(), 1);

    // Missing local Postgres fixture MUST report `Blocked` (non-zero), NEVER passed!
    let mut missing_pg = all_fixtures;
    missing_pg
        .available
        .remove(&LocalFixtureKind::LocalPostgres);
    let plan_blocked = partition_nextest_inventory(
        "github.com/caniko/queryfabric",
        &listed,
        IgnoredPolicy::Default,
        &policy,
        &missing_pg,
    );
    assert_eq!(plan_blocked.blocked_tests.len(), 1);
    assert_eq!(
        plan_blocked.blocked_tests[0].missing_fixture,
        LocalFixtureKind::LocalPostgres
    );
    let rec_blocked = reconcile_partitions(
        &plan_blocked,
        &plan_blocked.remote_tests,
        &plan_blocked.local_tests,
        0,
        0,
    )
    .unwrap();
    assert_eq!(rec_blocked.status, ReconciliationStatus::Blocked);
    assert_ne!(rec_blocked.exit_code, 0);
}

#[test]
fn diagnostics_prefix_rewrite_preserves_json_spans_and_forbids_check_artifacts() {
    let local_root = Path::new("/work/example/workspace");
    let diag = serde_json::json!({
        "reason": "compiler-message",
        "package_id": "path+file:///workspace/queryfabric#0.1.0",
        "manifest_path": "/workspace/queryfabric/Cargo.toml",
        "target": { "src_path": "/workspace/queryfabric/src/lib.rs" },
        "message": {
            "rendered": "error: boom\n --> /workspace/queryfabric/src/lib.rs:12:5\nother: /workspace/queryfabric-other/src/lib.rs",
            "spans": [{
                "file_name": "/workspace/queryfabric/src/lib.rs",
                "byte_start": 100,
                "byte_end": 120,
                "line_start": 12,
                "column_start": 5
            }]
        }
    });

    let rewritten = rewrite_json_diagnostic(&diag, "/workspace/queryfabric", local_root);
    assert_eq!(
        rewritten["manifest_path"],
        "/work/example/workspace/Cargo.toml"
    );
    assert_eq!(
        rewritten["target"]["src_path"],
        "/work/example/workspace/src/lib.rs"
    );
    assert_eq!(
        rewritten["message"]["spans"][0]["file_name"],
        "/work/example/workspace/src/lib.rs"
    );
    assert_eq!(rewritten["message"]["spans"][0]["byte_start"], 100);
    assert_eq!(rewritten["message"]["spans"][0]["byte_end"], 120);
    let rendered = rewritten["message"]["rendered"].as_str().unwrap();
    assert!(rendered.contains("/work/example/workspace/src/lib.rs:12:5"));
    // Adjacent prefix `/workspace/queryfabric-other` MUST NOT be corrupted!
    assert!(rendered.contains("/workspace/queryfabric-other/src/lib.rs"));

    let plain = rewrite_stream_line(
        "warning at /workspace/queryfabric/src/main.rs:4",
        "/workspace/queryfabric",
        local_root,
    );
    assert_eq!(plain, "warning at /work/example/workspace/src/main.rs:4");

    // Zero artifact bytes guard on check / clippy / nextest!
    let rogue_event = EventRecord {
        seq: 1,
        stream: EventStreamKind::Artifact,
        payload: serde_json::json!({"name": "bad"}),
    };
    for op in [
        OffloadOperation::CargoCheck,
        OffloadOperation::CargoClippy,
        OffloadOperation::CargoNextest,
    ] {
        assert!(validate_event_for_operation(op, &rogue_event).is_err());
        let bad_terminal = TerminalResult {
            exit_code: 0,
            state: RequestState::Succeeded,
            manifest_digest: "a".repeat(64),
            toolchain_digest: "b".repeat(64),
            worker_digest: "c".repeat(64),
            pod_uid: "pod-1".to_string(),
            sandboxed: false,
            advisory: true,
            peak_rss_bytes: 100,
            artifacts: vec![ArtifactDescriptor {
                name: "unexpected".to_string(),
                rel_path: "debug/unexpected".to_string(),
                sha256: "d".repeat(64),
                size: 10,
                elf_interp: None,
                nix_store_requisites: Vec::new(),
                owner: None,
                system: None,
                arch: None,
                required_cpu_features: Vec::new(),
                signature: None,
            }],
            realized_paths: Vec::new(),
            report_json: None,
        };
        assert!(
            validate_terminal_for_operation(op, &bad_terminal, &"a".repeat(64), Some("pod-1"))
                .is_err()
        );
    }
}

#[test]
fn artifact_verification_checks_elf_abi_digest_cpu_features_and_nix_store_requisites() {
    let interp_root = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-glibc-2.40";
    let interp = format!("{interp_root}/lib/ld-linux-x86-64.so.2");
    let runpath_root = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-gcc-lib-14.2";
    let rpath_root = "/nix/store/cccccccccccccccccccccccccccccccc-zlib-1.3";

    let host_machine = match std::env::consts::ARCH {
        "aarch64" => goblin::elf::header::EM_AARCH64,
        _ => goblin::elf::header::EM_X86_64,
    };
    let wrong_machine = if host_machine == goblin::elf::header::EM_X86_64 {
        goblin::elf::header::EM_AARCH64
    } else {
        goblin::elf::header::EM_X86_64
    };

    let valid_elf = build_synthetic_elf64(
        host_machine,
        &interp,
        &format!("{runpath_root}/lib"),
        &format!("{rpath_root}/lib"),
    );
    let inspected = inspect_elf_bytes(&valid_elf).unwrap();
    assert_eq!(inspected.interpreter.as_deref(), Some(interp.as_str()));
    assert!(inspected.nix_store_roots.contains(interp_root));
    assert!(inspected.nix_store_roots.contains(runpath_root));
    assert!(inspected.nix_store_roots.contains(rpath_root));

    let (kp, sig_verifier) = test_ed25519_signer("gateway-k1");
    let manifest_digest = "e".repeat(64);
    let sha = sha256_hex(&valid_elf);
    let mut desc = ArtifactDescriptor {
        name: "demo-app".to_string(),
        rel_path: "release/demo-app".to_string(),
        sha256: sha.clone(),
        size: valid_elf.len() as u64,
        elf_interp: Some(interp.clone()),
        nix_store_requisites: vec![
            interp_root.to_string(),
            runpath_root.to_string(),
            rpath_root.to_string(),
        ],
        owner: Some("can".to_string()),
        system: Some(HostRuntimeSpec::detect_local().system),
        arch: Some(std::env::consts::ARCH.to_string()),
        required_cpu_features: Vec::new(),
        signature: None,
    };
    let mut terminal = TerminalResult {
        exit_code: 0,
        state: RequestState::Succeeded,
        manifest_digest: manifest_digest.clone(),
        toolchain_digest: "0".repeat(64),
        worker_digest: "1".repeat(64),
        pod_uid: "pod-1".to_string(),
        sandboxed: false,
        advisory: true,
        peak_rss_bytes: 4096,
        artifacts: Vec::new(),
        realized_paths: Vec::new(),
        report_json: None,
    };
    desc.signature = Some(sign_test_artifact(
        &kp,
        "gateway-k1",
        &manifest_digest,
        &terminal,
        &desc,
    ));
    terminal.artifacts = vec![desc.clone()];

    let mut host = HostRuntimeSpec::detect_local();
    host.expected_owner = Some("can".to_string());
    host.require_signature = true;

    let verifier = AllowListNixVerifier {
        allowed: BTreeSet::from([
            interp_root.to_string(),
            runpath_root.to_string(),
            rpath_root.to_string(),
        ]),
        allow_synthetic_interp: true,
    };
    let cache_root = tempdir().unwrap();
    let fake_workspace = tempdir().unwrap();

    // Valid artifact installs atomically under `<cache_root>/<sha256>/demo-app`.
    let installed = verify_and_install_artifact_bytes(
        &manifest_digest,
        &terminal,
        &desc,
        &valid_elf,
        true,
        &host,
        &sig_verifier,
        &verifier,
        cache_root.path(),
        fake_workspace.path(),
    )
    .unwrap();
    assert_eq!(
        installed.installed_path,
        cache_root.path().join(&sha).join("demo-app")
    );
    assert!(installed.installed_path.is_file());

    // 1. Byte corruption refused!
    let mut corrupt = valid_elf.clone();
    *corrupt.last_mut().unwrap() ^= 0xff;
    assert!(
        verify_and_install_artifact_bytes(
            &manifest_digest,
            &terminal,
            &desc,
            &corrupt,
            true,
            &host,
            &sig_verifier,
            &verifier,
            cache_root.path(),
            fake_workspace.path(),
        )
        .is_err()
    );

    // 2. ABI mismatch (`EM_AARCH64` on `x86_64`) refused!
    let wrong_abi_elf = build_synthetic_elf64(
        wrong_machine,
        &interp,
        &format!("{runpath_root}/lib"),
        &format!("{rpath_root}/lib"),
    );
    let mut wrong_abi_desc = desc.clone();
    wrong_abi_desc.sha256 = sha256_hex(&wrong_abi_elf);
    wrong_abi_desc.size = wrong_abi_elf.len() as u64;
    wrong_abi_desc.signature = Some(sign_test_artifact(
        &kp,
        "gateway-k1",
        &manifest_digest,
        &terminal,
        &wrong_abi_desc,
    ));
    assert!(
        verify_and_install_artifact_bytes(
            &manifest_digest,
            &terminal,
            &wrong_abi_desc,
            &wrong_abi_elf,
            true,
            &host,
            &sig_verifier,
            &verifier,
            cache_root.path(),
            fake_workspace.path(),
        )
        .is_err()
    );

    // 3. Missing / unsigned `/nix/store/*` requisite refused!
    let incomplete_verifier = AllowListNixVerifier {
        allowed: BTreeSet::from([interp_root.to_string(), runpath_root.to_string()]),
        allow_synthetic_interp: true,
    };
    assert!(
        verify_and_install_artifact_bytes(
            &manifest_digest,
            &terminal,
            &desc,
            &valid_elf,
            true,
            &host,
            &sig_verifier,
            &incomplete_verifier,
            cache_root.path(),
            fake_workspace.path(),
        )
        .is_err()
    );

    // 4. Missing required CPU feature refused!
    let mut cpu_desc = desc.clone();
    cpu_desc.required_cpu_features = vec!["nonexistent_future_simd_999".to_string()];
    cpu_desc.signature = Some(sign_test_artifact(
        &kp,
        "gateway-k1",
        &manifest_digest,
        &terminal,
        &cpu_desc,
    ));
    assert!(
        verify_and_install_artifact_bytes(
            &manifest_digest,
            &terminal,
            &cpu_desc,
            &valid_elf,
            true,
            &host,
            &sig_verifier,
            &verifier,
            cache_root.path(),
            fake_workspace.path(),
        )
        .is_err()
    );

    // 5. Forbidden Cargo intermediate artifact (`.rmeta` / `deps/`) refused!
    let mut rmeta_desc = desc.clone();
    rmeta_desc.rel_path = "debug/deps/libdemo.rmeta".to_string();
    rmeta_desc.signature = Some(sign_test_artifact(
        &kp,
        "gateway-k1",
        &manifest_digest,
        &terminal,
        &rmeta_desc,
    ));
    assert!(
        verify_and_install_artifact_bytes(
            &manifest_digest,
            &terminal,
            &rmeta_desc,
            &valid_elf,
            true,
            &host,
            &sig_verifier,
            &verifier,
            cache_root.path(),
            fake_workspace.path(),
        )
        .is_err()
    );

    // 6. Owner mismatch & source manifest mismatch refused!
    assert!(
        verify_and_install_artifact_bytes(
            &"f".repeat(64),
            &terminal,
            &desc,
            &valid_elf,
            true,
            &host,
            &sig_verifier,
            &verifier,
            cache_root.path(),
            fake_workspace.path(),
        )
        .is_err()
    );
    let mut wrong_owner = desc;
    wrong_owner.owner = Some("mallory".to_string());
    wrong_owner.signature = Some(sign_test_artifact(
        &kp,
        "gateway-k1",
        &manifest_digest,
        &terminal,
        &wrong_owner,
    ));
    assert!(
        verify_and_install_artifact_bytes(
            &manifest_digest,
            &terminal,
            &wrong_owner,
            &valid_elf,
            true,
            &host,
            &sig_verifier,
            &verifier,
            cache_root.path(),
            fake_workspace.path(),
        )
        .is_err()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn verified_artifact_receives_parent_only_termination_signals() {
    use harbor_rs::offload::artifacts::{VerifiedArtifact, execute_verified_artifact_with_env};

    // Keep process-wide signals out of the parallel test harness.
    const CHILD: &str = "HARBOR_TEST_ARTIFACT_SIGNAL_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "verified_artifact_receives_parent_only_termination_signals",
            ])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success(), "{status}");
        return;
    }
    let dir = tempdir().unwrap();
    let sh = which::which("sh").unwrap();
    let bytes = fs::read(&sh).unwrap();
    let artifact = VerifiedArtifact {
        name: "sh".to_owned(),
        sha256: sha256_hex(&bytes),
        size: bytes.len() as u64,
        installed_path: sh,
        elf: Some(inspect_elf_bytes(&bytes).unwrap()),
    };
    for signal in ["TERM", "INT"] {
        let script = format!("trap 'exit 42' {signal}; kill -{signal} \"$PPID\"; sleep 1; exit 99");
        let code = execute_verified_artifact_with_env(
            &artifact,
            dir.path(),
            &["-c".to_owned(), script],
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(code, 42, "{signal}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn end_to_end_remote_cargo_run_keeps_post_dash_args_local_and_executes_verified_elf() {
    let shell = fs::read(which::which("sh").unwrap()).unwrap();
    assert!(shell.starts_with(b"\x7fELF"));
    exercise_remote_cargo_run(shell);
}

#[test]
fn end_to_end_remote_cargo_run_refuses_signed_non_elf_and_keeps_args_local() {
    exercise_remote_cargo_run(b"#!/bin/sh\nexec sh \"$@\"\n".to_vec());
}

fn exercise_remote_cargo_run(artifact: Vec<u8>) {
    let is_elf = artifact.starts_with(b"\x7fELF");
    let (interp_srv, reqs_srv) = if is_elf {
        let inspected = inspect_elf_bytes(&artifact).unwrap();
        (
            inspected.interpreter,
            inspected.nix_store_roots.into_iter().collect::<Vec<_>>(),
        )
    } else {
        (None, Vec::new())
    };
    let real_sha_srv = sha256_hex(&artifact);

    let repo_dir = tempdir().unwrap();
    init_cargo_git_repo(repo_dir.path());
    let uid = current_effective_uid();
    let (rt, _canix_dir, sock_path) = prepare_runtime_dir();
    let desc_dir = tempdir().unwrap();
    let desc_path = write_descriptor_file(desc_dir.path(), "canix/offload.sock", None, 180);
    let cache_dir = tempdir().unwrap();

    let listener = UnixListener::bind(&sock_path).unwrap();
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).unwrap();

    let (kp, sig_verifier) = test_ed25519_signer("run-k1");
    let host_runtime = HostRuntimeSpec::detect_production();
    let expected_owner_srv = host_runtime.expected_owner.clone();
    let expected_system_srv = host_runtime.system.clone();

    let server = thread::spawn(move || {
        let mut req_id = String::new();
        let mut manifest_digest = String::new();
        for _ in 0..6 {
            let mut stream = accept_broker(&listener);
            let Some((method, path, _headers, body)) = read_mock_http_request(&mut stream) else {
                continue;
            };
            if method == "POST" && path == "/v1/reservations" {
                let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                req_id = v["requestId"].as_str().unwrap().to_string();
                let resp = serde_json::json!({
                    "requestId": req_id,
                    "claimId": "claim-run",
                    "generation": 1,
                    "poolId": "pool-cpu-1",
                    "grantedFeatures": [],
                    "sandboxed": false,
                    "expiresAt": "2026-12-23T01:00:00Z",
                    "deadlineMonoMs": 60000,
                    "state": "reserved",
                    "builderTunnel": null,
                    "reason": null
                });
                write_mock_http_response(
                    &mut stream,
                    201,
                    "application/json",
                    &serde_json::to_vec(&resp).unwrap(),
                );
            } else if method == "POST" && path.ends_with("/source/manifest") {
                let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                manifest_digest = v["manifestDigest"].as_str().unwrap().to_string();
                let missing: Vec<String> = v["entries"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|e| e["sha256"].as_str().map(ToString::to_string))
                    .collect();
                let resp = serde_json::json!({ "missingDigests": missing, "staged": false });
                write_mock_http_response(
                    &mut stream,
                    200,
                    "application/json",
                    &serde_json::to_vec(&resp).unwrap(),
                );
            } else if method == "PUT" && path.ends_with("/source/blobs") {
                let decoded = decode_blob_stream(&body).unwrap();
                assert!(!decoded.is_empty());
                let resp = serde_json::json!({
                    "state": "staged",
                    "manifestDigest": manifest_digest
                });
                write_mock_http_response(
                    &mut stream,
                    200,
                    "application/json",
                    &serde_json::to_vec(&resp).unwrap(),
                );
            } else if method == "POST" && path.ends_with("/start") {
                let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(v["operation"], "cargo-run");
                // Post-`--` arguments MUST NEVER be transmitted over the wire!
                let argv: Vec<&str> = v["argv"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .collect();
                assert!(!argv.contains(&"--secret-local-flag"));
                assert!(!argv.contains(&"local-value"));

                let resp = serde_json::json!({
                    "requestId": req_id,
                    "claimId": "claim-run",
                    "generation": 1,
                    "state": "running",
                    "podUid": "pod-run-1",
                    "builderTunnel": null
                });
                write_mock_http_response(
                    &mut stream,
                    200,
                    "application/json",
                    &serde_json::to_vec(&resp).unwrap(),
                );
            } else if method == "GET" && path.contains("/events") {
                let mut art = ArtifactDescriptor {
                    name: "demo-true".to_string(),
                    rel_path: "debug/demo-true".to_string(),
                    sha256: real_sha_srv.clone(),
                    size: artifact.len() as u64,
                    elf_interp: interp_srv.clone(),
                    nix_store_requisites: reqs_srv.clone(),
                    owner: expected_owner_srv.clone(),
                    system: Some(expected_system_srv.clone()),
                    arch: Some(std::env::consts::ARCH.to_string()),
                    required_cpu_features: Vec::new(),
                    signature: None,
                };
                let mut term = TerminalResult {
                    exit_code: 0,
                    state: RequestState::Succeeded,
                    manifest_digest: manifest_digest.clone(),
                    toolchain_digest: "0".repeat(64),
                    worker_digest: "1".repeat(64),
                    pod_uid: "pod-run-1".to_string(),
                    sandboxed: false,
                    advisory: true,
                    peak_rss_bytes: 8192,
                    artifacts: Vec::new(),
                    realized_paths: Vec::new(),
                    report_json: None,
                };
                art.signature = Some(sign_test_artifact(
                    &kp,
                    "run-k1",
                    &manifest_digest,
                    &term,
                    &art,
                ));
                term.artifacts = vec![art];
                let ev = serde_json::json!({
                    "seq": 1,
                    "stream": "terminal",
                    "payload": term,
                });
                let ndjson = format!("{}\n", serde_json::to_string(&ev).unwrap());
                write_mock_http_response(
                    &mut stream,
                    200,
                    "application/x-ndjson",
                    ndjson.as_bytes(),
                );
            } else if method == "GET" && path.ends_with(&format!("/artifacts/{real_sha_srv}")) {
                write_mock_http_response(&mut stream, 200, "application/octet-stream", &artifact);
                break;
            }
        }
    });

    let args = OffloadArgs {
        local_only: false,
        require_feature: Vec::new(),
        include_untracked: Vec::new(),
        fetch_artifacts: false,
        command: OffloadCommand::Cargo(CargoOffloadArgs {
            subcommand: "run".to_string(),
            args: vec![
                "--bin".to_string(),
                "demo-true".to_string(),
                "--".to_string(),
                "-c".to_string(),
                "printf '%s:%s' \"$1\" \"$2\" > local-run-proof.txt".to_string(),
                "_".to_string(),
                "--secret-local-flag".to_string(),
                "local-value".to_string(),
            ],
        }),
    };
    let ctx = RuntimeContext {
        descriptor_path: desc_path,
        runtime_dir: Some(rt.path().to_path_buf()),
        policy: TrustPolicy::for_uid(uid),
        cargo_bin: PathBuf::from("cargo"),
        cwd: repo_dir.path().to_path_buf(),
        env_vars: BTreeMap::new(),
        artifact_cache_root: Some(cache_dir.path().to_path_buf()),
        host_runtime,
        capacity: WorkerCapacity::default(),
        toolchain_caps: HarborToolchainCapabilities::default(),
        affinity_policy: HostAffinityPolicy::embedded_v1(),
        prelisted_nextest_json: None,
        event_idle_timeout: Duration::from_secs(5),
    };

    let result = run_with_context(
        &args,
        &ctx,
        &sig_verifier,
        &AllowAllNixVerifier,
        &StaticFixtureProbe::default(),
        Instant::now(),
    );
    server.join().unwrap();

    if !is_elf {
        let error = result.unwrap_err();
        assert!(
            format!("{error:#}").contains("refusing to execute non-ELF artifact"),
            "{error:#}"
        );
        assert!(!repo_dir.path().join("local-run-proof.txt").exists());
        return;
    }
    let outcome = result.expect("verified ELF should execute locally");
    assert!(outcome.executed_remotely);
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(outcome.installed_artifacts.len(), 1);
    assert!(outcome.installed_artifacts[0].starts_with(cache_dir.path()));
    assert!(!outcome.installed_artifacts[0].starts_with(repo_dir.path()));
    assert_eq!(
        fs::read_to_string(repo_dir.path().join("local-run-proof.txt")).unwrap(),
        "--secret-local-flag:local-value"
    );
}

#[test]
fn status_subcommand_reports_live_mock_broker_pools() {
    let uid = current_effective_uid();
    let (rt, _canix_dir, sock_path) = prepare_runtime_dir();
    let desc_dir = tempdir().unwrap();
    let desc_path = write_descriptor_file(desc_dir.path(), "canix/offload.sock", None, 180);

    let listener = UnixListener::bind(&sock_path).unwrap();
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).unwrap();
    let server = thread::spawn(move || {
        let mut stream = accept_broker(&listener);
        read_mock_http_request(&mut stream).unwrap();
        let body = serde_json::json!({
            "schemaVersion": 1,
            "generation": 12,
            "bootId": "boot-1",
            "gatewayRef": "cloud-primary",
            "healthy": true,
            "observedAtMonoMs": 4200,
            "freshnessTtlMs": 2000,
            "lanes": ["cargo", "nix-job"],
            "features": ["userns-nix-sandbox"],
            "pools": [{
                "poolId": "pool-a",
                "system": "x86_64-linux",
                "trust": "dev",
                "features": ["userns-nix-sandbox"],
                "readySlots": 4,
                "scaleFromZero": false
            }],
            "reason": null
        });
        write_mock_http_response(
            &mut stream,
            200,
            "application/json",
            &serde_json::to_vec(&body).unwrap(),
        );
    });

    let args = OffloadArgs {
        local_only: false,
        require_feature: Vec::new(),
        include_untracked: Vec::new(),
        fetch_artifacts: false,
        command: OffloadCommand::Status(StatusArgs { json: true }),
    };
    let ctx = RuntimeContext {
        descriptor_path: desc_path,
        runtime_dir: Some(rt.path().to_path_buf()),
        policy: TrustPolicy::for_uid(uid),
        cargo_bin: PathBuf::from("cargo"),
        cwd: std::env::current_dir().unwrap(),
        env_vars: BTreeMap::new(),
        artifact_cache_root: None,
        host_runtime: HostRuntimeSpec::detect_local(),
        capacity: WorkerCapacity::default(),
        toolchain_caps: HarborToolchainCapabilities::default(),
        affinity_policy: HostAffinityPolicy::embedded_v1(),
        prelisted_nextest_json: None,
        event_idle_timeout: Duration::from_secs(5),
    };
    let (_, sig_verifier) = test_ed25519_signer("test-k1");
    let outcome = run_with_context(
        &args,
        &ctx,
        &sig_verifier,
        &AllowAllNixVerifier,
        &StaticFixtureProbe::default(),
        Instant::now(),
    )
    .unwrap();
    server.join().unwrap();
    assert_eq!(outcome.exit_code, 0);
}

// ===========================================================================
// 5. Audit Regression Suite (All 28 Review Findings Verified End-to-End)
// ===========================================================================

#[test]
fn regression_01_cargo_projection_blocks_credentials_include_and_gitignored_config() {
    // 1a. `.cargo/config.toml` with `include = ["credentials.toml"]` MUST be rejected as conflict.
    let dir = tempdir().unwrap();
    init_cargo_git_repo(dir.path());
    fs::create_dir_all(dir.path().join(".cargo")).unwrap();
    fs::write(
        dir.path().join(".cargo/config.toml"),
        "include = [\"credentials.toml\"]\n",
    )
    .unwrap();
    fs::write(
        dir.path().join(".cargo/credentials.toml"),
        "[registry]\ntoken = \"secret-token\"\n",
    )
    .unwrap();
    let report = project_cargo_configs(
        dir.path(),
        dir.path(),
        &WorkerCapacity::default(),
        &HarborToolchainCapabilities::default(),
    )
    .unwrap();
    assert!(!report.eligible_for_remote);
    assert!(
        report
            .conflicts
            .iter()
            .any(|c| c.reason.contains("forbidden") || c.reason.contains("credentials")),
        "expected forbidden/credentials conflict, got: {:?}",
        report.conflicts
    );

    // 1b. Gitignored `.cargo/config.toml` MUST NOT leak through `to_wire_value_checked`.
    let dir2 = tempdir().unwrap();
    init_cargo_git_repo(dir2.path());
    fs::write(dir2.path().join(".gitignore"), ".cargo/config.toml\n").unwrap();
    git_hermetic(dir2.path(), &["add", ".gitignore"]);
    git_hermetic(
        dir2.path(),
        &["commit", "-q", "-m", "ignore local cargo config"],
    );
    fs::create_dir_all(dir2.path().join(".cargo")).unwrap();
    fs::write(
        dir2.path().join(".cargo/config.toml"),
        "[env]\nPRIVATE_LOCAL_SECRET = \"must-not-upload\"\n",
    )
    .unwrap();
    let snap = scan_workspace_snapshot(dir2.path(), &[]).unwrap();
    let approved: BTreeSet<String> = snap.entries.iter().map(|e| e.path.clone()).collect();
    assert!(!approved.contains(".cargo/config.toml"));

    let proj = project_cargo_configs(
        dir2.path(),
        dir2.path(),
        &WorkerCapacity::default(),
        &HarborToolchainCapabilities::default(),
    )
    .unwrap();
    assert!(
        proj.to_wire_value_checked(Some(&snap.entries)).is_err(),
        "gitignored `.cargo/config.toml` MUST be rejected from wire projection"
    );

    #[cfg(unix)]
    {
        let root = dir2.path();
        let config = root.join(".cargo/config.toml");
        fs::rename(&config, root.join("private.toml")).unwrap();
        fs::write(root.join(".gitignore"), "private.toml\n").unwrap();
        std::os::unix::fs::symlink("../private.toml", &config).unwrap();
        git_hermetic(root, &["add", ".cargo/config.toml", ".gitignore"]);
        let linked = project_cargo_configs(
            root,
            root,
            &WorkerCapacity::default(),
            &HarborToolchainCapabilities::default(),
        )
        .unwrap();
        let ignored = scan_workspace_snapshot(root, &[]).unwrap();
        assert!(
            linked
                .to_wire_value_checked(Some(&ignored.entries))
                .is_err()
        );
        git_hermetic(root, &["add", "--force", "private.toml"]);
        let tracked = scan_workspace_snapshot(root, &[]).unwrap();
        assert!(linked.to_wire_value_checked(Some(&tracked.entries)).is_ok());
        fs::write(root.join("private.toml"), "[env]\nMODE='new'\n").unwrap();
        let changed = scan_workspace_snapshot(root, &[]).unwrap();
        assert!(
            linked
                .to_wire_value_checked(Some(&changed.entries))
                .is_err()
        );
    }
}

#[test]
fn regression_02_artifact_ed25519_signature_and_production_owner_policy() {
    let prod = HostRuntimeSpec::detect_production();
    assert!(prod.require_signature);
    assert!(prod.expected_owner.is_some());

    let (kp, verifier) = test_ed25519_signer("prod-k1");
    let manifest_digest = "a".repeat(64);
    let mut desc = ArtifactDescriptor {
        name: "app".to_string(),
        rel_path: "debug/app".to_string(),
        sha256: "b".repeat(64),
        size: 128,
        elf_interp: None,
        nix_store_requisites: Vec::new(),
        owner: Some("can".to_string()),
        system: Some(prod.system),
        arch: Some(std::env::consts::ARCH.to_string()),
        required_cpu_features: Vec::new(),
        signature: None,
    };
    let terminal = TerminalResult {
        exit_code: 0,
        state: RequestState::Succeeded,
        manifest_digest: manifest_digest.clone(),
        toolchain_digest: "c".repeat(64),
        worker_digest: "d".repeat(64),
        pod_uid: "pod-7".to_string(),
        sandboxed: false,
        advisory: true,
        peak_rss_bytes: 1024,
        artifacts: Vec::new(),
        realized_paths: Vec::new(),
        report_json: None,
    };

    // Unsigned refused.
    assert!(
        verifier
            .verify_artifact_signature(&manifest_digest, &terminal, &desc)
            .is_err()
    );

    // Valid Ed25519 signature accepted.
    let valid_sig = sign_test_artifact(&kp, "prod-k1", &manifest_digest, &terminal, &desc);
    desc.signature = Some(valid_sig);
    assert!(
        verifier
            .verify_artifact_signature(&manifest_digest, &terminal, &desc)
            .is_ok()
    );
    for field in ["arch", "system", "cpu"] {
        let mut changed = desc.clone();
        match field {
            "arch" => changed.arch = None,
            "system" => changed.system = None,
            _ => changed.required_cpu_features.push("avx2".into()),
        }
        assert!(
            verifier
                .verify_artifact_signature(&manifest_digest, &terminal, &changed)
                .is_err()
        );
    }

    // Tampered manifest_digest refused.
    assert!(
        verifier
            .verify_artifact_signature(&"f".repeat(64), &terminal, &desc)
            .is_err()
    );

    // Tampered pod_uid refused.
    let mut tampered_term = terminal.clone();
    tampered_term.pod_uid = "pod-evil".to_string();
    assert!(
        verifier
            .verify_artifact_signature(&manifest_digest, &tampered_term, &desc)
            .is_err()
    );

    // Unknown key ID refused.
    let mut wrong_kid = desc.clone();
    wrong_kid.signature = Some(sign_test_artifact(
        &kp,
        "unknown-key",
        &manifest_digest,
        &terminal,
        &desc,
    ));
    assert!(
        verifier
            .verify_artifact_signature(&manifest_digest, &terminal, &wrong_kid)
            .is_err()
    );

    // Wrong Ed25519 key material refused.
    let other_kp = Ed25519KeyPair::from_seed_unchecked(&[0x99u8; 32]).unwrap();
    let mut wrong_key = desc;
    wrong_key.signature = Some(sign_test_artifact(
        &other_kp,
        "prod-k1",
        &manifest_digest,
        &terminal,
        &wrong_key,
    ));
    assert!(
        verifier
            .verify_artifact_signature(&manifest_digest, &terminal, &wrong_key)
            .is_err()
    );
}

#[test]
fn regression_03_24_nextest_upfront_affinity_gate_prelist_and_strict_reconciliation() {
    // 3a. Unclassified repo MUST stay 100% host-local and NEVER contact the broker.
    let repo_dir = tempdir().unwrap();
    init_cargo_git_repo(repo_dir.path());
    git_hermetic(
        repo_dir.path(),
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/caniko/unclassified-app.git",
        ],
    );
    let fake_cargo_dir = tempdir().unwrap();
    let local_marker = fake_cargo_dir.path().join("ran-local.txt");
    let fake_cargo = write_stub_cargo(fake_cargo_dir.path(), Some(&local_marker));

    let uid = current_effective_uid();
    let (rt, _canix_dir, sock_path) = prepare_runtime_dir();
    let desc_dir = tempdir().unwrap();
    let desc_path = write_descriptor_file(desc_dir.path(), "canix/offload.sock", None, 180);
    let listener = UnixListener::bind(&sock_path).unwrap();
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let stop = Arc::new(AtomicUsize::new(0));
    let stop_srv = Arc::clone(&stop);
    let srv = thread::spawn(move || {
        while stop_srv.load(Ordering::SeqCst) == 0 {
            if listener.accept().is_ok() {
                hits_srv.fetch_add(1, Ordering::SeqCst);
            }
            thread::sleep(Duration::from_millis(5));
        }
    });

    let args = OffloadArgs {
        local_only: false,
        require_feature: Vec::new(),
        include_untracked: Vec::new(),
        fetch_artifacts: false,
        command: OffloadCommand::Cargo(CargoOffloadArgs {
            subcommand: "nextest".to_string(),
            args: vec!["run".to_string()],
        }),
    };
    let ctx = RuntimeContext {
        descriptor_path: desc_path,
        runtime_dir: Some(rt.path().to_path_buf()),
        policy: TrustPolicy::for_uid(uid),
        cargo_bin: fake_cargo.clone(),
        cwd: repo_dir.path().to_path_buf(),
        env_vars: BTreeMap::new(),
        artifact_cache_root: None,
        host_runtime: HostRuntimeSpec::detect_production(),
        capacity: WorkerCapacity::default(),
        toolchain_caps: HarborToolchainCapabilities::default(),
        affinity_policy: HostAffinityPolicy::embedded_v1(),
        prelisted_nextest_json: None,
        event_idle_timeout: Duration::from_secs(5),
    };
    let (_, sig_verifier) = test_ed25519_signer("k1");
    let out = run_with_context(
        &args,
        &ctx,
        &sig_verifier,
        &AllowAllNixVerifier,
        &StaticFixtureProbe::default(),
        Instant::now(),
    )
    .unwrap();
    stop.store(1, Ordering::SeqCst);
    srv.join().unwrap();
    assert!(!out.executed_remotely);
    assert_eq!(out.exit_code, 0);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "unclassified repo MUST NOT contact broker"
    );
    assert!(local_marker.is_file());

    // 3b & 24a. Approved repo (`github.com/caniko/queryfabric`) with prelisted inventory sends
    //           exact remote filter payload + `-E` filter, and FAILS CLOSED if remote exits 0
    //           without `reportJson`!
    let qf_dir = tempdir().unwrap();
    init_cargo_git_repo(qf_dir.path());
    git_hermetic(
        qf_dir.path(),
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/caniko/queryfabric.git",
        ],
    );
    let (rt2, _canix2, sock2) = prepare_runtime_dir();
    let desc_dir2 = tempdir().unwrap();
    let desc_path2 = write_descriptor_file(desc_dir2.path(), "canix/offload.sock", None, 180);
    let listener2 = UnixListener::bind(&sock2).unwrap();
    fs::set_permissions(&sock2, fs::Permissions::from_mode(0o600)).unwrap();
    let saw_exact_filter = Arc::new(AtomicUsize::new(0));
    let saw_filter_srv = Arc::clone(&saw_exact_filter);
    let srv2 = thread::spawn(move || {
        let mut req_id = String::new();
        let mut manifest_digest = String::new();
        for _ in 0..5 {
            let mut stream = accept_broker(&listener2);
            let Some((method, path, _hdrs, body)) = read_mock_http_request(&mut stream) else {
                continue;
            };
            if method == "POST" && path == "/v1/reservations" {
                let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                req_id = v["requestId"].as_str().unwrap().to_string();
                assert_eq!(v["repoId"], "github.com/caniko/queryfabric");
                let resp = serde_json::json!({
                    "requestId": req_id, "claimId": "c1", "generation": 1, "poolId": "p1",
                    "grantedFeatures": [], "sandboxed": false,
                    "expiresAt": "2026-12-23T01:00:00Z", "deadlineMonoMs": 60000,
                    "state": "reserved", "builderTunnel": null, "reason": null
                });
                write_mock_http_response(
                    &mut stream,
                    201,
                    "application/json",
                    &serde_json::to_vec(&resp).unwrap(),
                );
            } else if method == "POST" && path.ends_with("/source/manifest") {
                let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                manifest_digest = v["manifestDigest"].as_str().unwrap().to_string();
                write_mock_http_response(
                    &mut stream,
                    200,
                    "application/json",
                    br#"{"missingDigests":[],"staged":true}"#,
                );
            } else if method == "POST" && path.ends_with("/start") {
                let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let wire_argv: Vec<&str> = v["argv"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .collect();
                if wire_argv.contains(&"-E")
                    && v["testFilter"]["selectors"]
                        .as_array()
                        .is_some_and(|a| a.len() == 1)
                    && v["testFilter"]["remoteCount"].as_u64() == Some(1)
                {
                    saw_filter_srv.fetch_add(1, Ordering::SeqCst);
                }
                let resp = serde_json::json!({
                    "requestId": req_id, "claimId": "c1", "generation": 1,
                    "state": "running", "podUid": "pod-nx-1", "builderTunnel": null
                });
                write_mock_http_response(
                    &mut stream,
                    200,
                    "application/json",
                    &serde_json::to_vec(&resp).unwrap(),
                );
            } else if method == "GET" && path.contains("/events") {
                // Intentionally omit `reportJson` while returning exitCode 0 -> client MUST fail closed!
                let ev = serde_json::json!({
                    "seq": 1,
                    "stream": "terminal",
                    "payload": {
                        "exitCode": 0, "state": "succeeded",
                        "manifestDigest": manifest_digest,
                        "toolchainDigest": "0".repeat(64),
                        "workerDigest": "1".repeat(64),
                        "podUid": "pod-nx-1",
                        "sandboxed": false, "advisory": true, "peakRssBytes": 1024,
                        "artifacts": [], "realizedPaths": [], "reportJson": null
                    }
                });
                let line = format!("{}\n", serde_json::to_string(&ev).unwrap());
                write_mock_http_response(&mut stream, 200, "application/x-ndjson", line.as_bytes());
                break;
            }
        }
    });
    let prelist = r#"{
      "rust-suites": {
        "queryfabric::unit": {
          "package-name": "queryfabric",
          "binary-id": "queryfabric::unit",
          "testcases": {
            "pure_sql_parser": { "ignored": false, "filter-match": { "status": "matches" } },
            "dbus_session": { "ignored": false, "filter-match": { "status": "matches" } }
          }
        }
      }
    }"#;
    let ctx2 = RuntimeContext {
        descriptor_path: desc_path2,
        runtime_dir: Some(rt2.path().to_path_buf()),
        policy: TrustPolicy::for_uid(uid),
        cargo_bin: fake_cargo,
        cwd: qf_dir.path().to_path_buf(),
        env_vars: BTreeMap::new(),
        artifact_cache_root: None,
        host_runtime: HostRuntimeSpec::detect_production(),
        capacity: WorkerCapacity::default(),
        toolchain_caps: HarborToolchainCapabilities::default(),
        affinity_policy: HostAffinityPolicy::embedded_v1(),
        prelisted_nextest_json: Some(prelist.to_string()),
        event_idle_timeout: Duration::from_secs(5),
    };
    let res2 = run_with_context(
        &args,
        &ctx2,
        &sig_verifier,
        &AllowAllNixVerifier,
        &StaticFixtureProbe::default(),
        Instant::now(),
    );
    srv2.join().unwrap();
    assert_eq!(saw_exact_filter.load(Ordering::SeqCst), 1);
    assert!(
        res2.is_err(),
        "remote nextest exit 0 without reportJson MUST fail closed"
    );

    // 24b. `parse_nextest_libtest_json_executed` parses real `libtest-json-plus` lines.
    let libtest_out = concat!(
        "{\"type\":\"suite\",\"event\":\"started\",\"test_count\":2}\n",
        "{\"type\":\"test\",\"event\":\"started\",\"name\":\"queryfabric::unit$pure_a\"}\n",
        "{\"type\":\"test\",\"event\":\"ok\",\"name\":\"queryfabric::unit$pure_a\"}\n",
        "{\"type\":\"test\",\"event\":\"failed\",\"name\":\"queryfabric::unit$pure_b\"}\n",
        "{\"type\":\"test\",\"event\":\"ignored\",\"name\":\"queryfabric::unit$skip_c\"}\n",
        "{\"type\":\"suite\",\"event\":\"failed\"}\n"
    );
    let executed = parse_nextest_libtest_json_executed(libtest_out);
    assert_eq!(executed.len(), 2);
    assert!(executed.contains(&TestId {
        binary_id: "queryfabric::unit".to_string(),
        test_name: "pure_a".to_string(),
    }));
    assert!(executed.contains(&TestId {
        binary_id: "queryfabric::unit".to_string(),
        test_name: "pure_b".to_string(),
    }));
    assert!(parse_nextest_libtest_json_executed("not json\n").is_empty());
}

#[test]
fn regression_04_host_qualified_repo_id_prevents_cross_forge_collision() {
    assert_eq!(
        parse_repo_id_from_remote("https://github.com/caniko/queryfabric.git").as_deref(),
        Some("github.com/caniko/queryfabric")
    );
    assert_eq!(
        parse_repo_id_from_remote("git@github.com:caniko/queryfabric.git").as_deref(),
        Some("github.com/caniko/queryfabric")
    );
    assert_eq!(
        parse_repo_id_from_remote("https://other.invalid/caniko/queryfabric.git").as_deref(),
        Some("other.invalid/caniko/queryfabric")
    );
    let policy = HostAffinityPolicy::embedded_v1();
    assert!(policy.repo_has_remote_portable_rules("github.com/caniko/queryfabric"));
    assert!(!policy.repo_has_remote_portable_rules("other.invalid/caniko/queryfabric"));
    assert_eq!(
        policy
            .classify(
                "other.invalid/caniko/queryfabric",
                "queryfabric::unit",
                "pure_a"
            )
            .affinity,
        TestAffinity::HostLocal
    );
}

#[test]
fn regression_05_finite_ndjson_event_pages_exceeding_five_polls_succeed() {
    let repo_dir = tempdir().unwrap();
    init_cargo_git_repo(repo_dir.path());
    let uid = current_effective_uid();
    let (rt, _canix_dir, sock_path) = prepare_runtime_dir();
    let desc_dir = tempdir().unwrap();
    let desc_path = write_descriptor_file(desc_dir.path(), "canix/offload.sock", None, 180);

    let listener = UnixListener::bind(&sock_path).unwrap();
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).unwrap();
    let event_polls = Arc::new(AtomicUsize::new(0));
    let event_polls_srv = Arc::clone(&event_polls);

    let srv = thread::spawn(move || {
        let mut req_id = String::new();
        let mut manifest_digest = String::new();
        for _ in 0..32 {
            let mut stream = accept_broker(&listener);
            let Some((method, path, _hdrs, body)) = read_mock_http_request(&mut stream) else {
                continue;
            };
            if method == "POST" && path == "/v1/reservations" {
                let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                req_id = v["requestId"].as_str().unwrap().to_string();
                let resp = serde_json::json!({
                    "requestId": req_id, "claimId": "c5", "generation": 1, "poolId": "p1",
                    "grantedFeatures": [], "sandboxed": false,
                    "expiresAt": "2026-12-23T01:00:00Z", "deadlineMonoMs": 60000,
                    "state": "reserved", "builderTunnel": null, "reason": null
                });
                write_mock_http_response(
                    &mut stream,
                    201,
                    "application/json",
                    &serde_json::to_vec(&resp).unwrap(),
                );
            } else if method == "POST" && path.ends_with("/source/manifest") {
                let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                manifest_digest = v["manifestDigest"].as_str().unwrap().to_string();
                write_mock_http_response(
                    &mut stream,
                    200,
                    "application/json",
                    br#"{"missingDigests":[],"staged":true}"#,
                );
            } else if method == "POST" && path.ends_with("/start") {
                let resp = serde_json::json!({
                    "requestId": req_id, "claimId": "c5", "generation": 1,
                    "state": "running", "podUid": "pod-poll", "builderTunnel": null
                });
                write_mock_http_response(
                    &mut stream,
                    200,
                    "application/json",
                    &serde_json::to_vec(&resp).unwrap(),
                );
            } else if method == "GET" && path.contains("/events") {
                let page = event_polls_srv.fetch_add(1, Ordering::SeqCst) + 1;
                if page < 8 {
                    let ev = serde_json::json!({
                        "seq": page,
                        "stream": "stdout",
                        "payload": format!("compiling step {page}")
                    });
                    let line = format!("{}\n", serde_json::to_string(&ev).unwrap());
                    write_mock_http_response(
                        &mut stream,
                        200,
                        "application/x-ndjson",
                        line.as_bytes(),
                    );
                } else {
                    let ev = serde_json::json!({
                        "seq": page,
                        "stream": "terminal",
                        "payload": {
                            "exitCode": 0, "state": "succeeded",
                            "manifestDigest": manifest_digest,
                            "toolchainDigest": "0".repeat(64),
                            "workerDigest": "1".repeat(64),
                            "podUid": "pod-poll",
                            "sandboxed": false, "advisory": true, "peakRssBytes": 4096,
                            "artifacts": [], "realizedPaths": [], "reportJson": null
                        }
                    });
                    let line = format!("{}\n", serde_json::to_string(&ev).unwrap());
                    write_mock_http_response(
                        &mut stream,
                        200,
                        "application/x-ndjson",
                        line.as_bytes(),
                    );
                    break;
                }
            } else if method == "GET" && path == format!("/v1/requests/{req_id}") {
                let mut snap = serde_json::json!({
                    "requestId": req_id, "claimId": "c5", "generation": 1,
                    "poolId": "p1", "lane": "cargo", "state": "running",
                    "sandboxed": false, "expiresAt": "2026-12-23T01:00:00Z",
                    "deadlineMonoMs": 60000, "podUid": "pod-poll",
                    "manifestDigest": manifest_digest, "terminalResult": null
                });
                if event_polls_srv.load(Ordering::SeqCst) == 6 {
                    // The snapshot already sees completion but page 7 still
                    // contains output that must be delivered before the result.
                    snap["state"] = serde_json::json!("succeeded");
                    snap["terminalResult"] = serde_json::json!({
                        "exitCode": 0, "state": "succeeded", "manifestDigest": manifest_digest,
                        "toolchainDigest": "0".repeat(64), "workerDigest": "1".repeat(64),
                        "podUid": "pod-poll", "sandboxed": false, "advisory": true, "peakRssBytes": 4096
                    });
                }
                write_mock_http_response(
                    &mut stream,
                    200,
                    "application/json",
                    &serde_json::to_vec(&snap).unwrap(),
                );
            }
        }
    });

    let args = OffloadArgs {
        local_only: false,
        require_feature: Vec::new(),
        include_untracked: Vec::new(),
        fetch_artifacts: false,
        command: OffloadCommand::Cargo(CargoOffloadArgs {
            subcommand: "check".to_string(),
            args: vec!["--locked".to_string()],
        }),
    };
    let ctx = RuntimeContext {
        descriptor_path: desc_path,
        runtime_dir: Some(rt.path().to_path_buf()),
        policy: TrustPolicy::for_uid(uid),
        cargo_bin: PathBuf::from("cargo"),
        cwd: repo_dir.path().to_path_buf(),
        env_vars: BTreeMap::new(),
        artifact_cache_root: None,
        host_runtime: HostRuntimeSpec::detect_production(),
        capacity: WorkerCapacity::default(),
        toolchain_caps: HarborToolchainCapabilities::default(),
        affinity_policy: HostAffinityPolicy::embedded_v1(),
        prelisted_nextest_json: None,
        event_idle_timeout: Duration::from_secs(5),
    };
    let (_, sig_verifier) = test_ed25519_signer("k1");
    let outcome = run_with_context(
        &args,
        &ctx,
        &sig_verifier,
        &AllowAllNixVerifier,
        &StaticFixtureProbe::default(),
        Instant::now(),
    )
    .expect("polling >5 finite NDJSON event pages must succeed");
    srv.join().unwrap();
    assert!(outcome.executed_remotely);
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(event_polls.load(Ordering::SeqCst), 8);
}

#[test]
fn regression_06_start_http_503_upstream_error_recovers_without_local_compile() {
    let repo_dir = tempdir().unwrap();
    init_cargo_git_repo(repo_dir.path());
    let fake_cargo_dir = tempdir().unwrap();
    let local_marker = fake_cargo_dir.path().join("must-not-run.txt");
    let fake_cargo = write_stub_cargo(fake_cargo_dir.path(), Some(&local_marker));

    let uid = current_effective_uid();
    let (rt, _canix_dir, sock_path) = prepare_runtime_dir();
    let desc_dir = tempdir().unwrap();
    let desc_path = write_descriptor_file(desc_dir.path(), "canix/offload.sock", None, 180);
    let listener = UnixListener::bind(&sock_path).unwrap();
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).unwrap();
    let recovered_hits = Arc::new(AtomicUsize::new(0));
    let recovered_srv = Arc::clone(&recovered_hits);

    let srv = thread::spawn(move || {
        let mut req_id = String::new();
        let mut manifest_digest = String::new();
        for _ in 0..5 {
            let mut stream = accept_broker(&listener);
            let Some((method, path, _hdrs, body)) = read_mock_http_request(&mut stream) else {
                continue;
            };
            if method == "POST" && path == "/v1/reservations" {
                let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                req_id = v["requestId"].as_str().unwrap().to_string();
                let resp = serde_json::json!({
                    "requestId": req_id, "claimId": "c6", "generation": 1, "poolId": "p1",
                    "grantedFeatures": [], "sandboxed": false,
                    "expiresAt": "2026-12-23T01:00:00Z", "deadlineMonoMs": 60000,
                    "state": "reserved", "builderTunnel": null, "reason": null
                });
                write_mock_http_response(
                    &mut stream,
                    201,
                    "application/json",
                    &serde_json::to_vec(&resp).unwrap(),
                );
            } else if method == "POST" && path.ends_with("/source/manifest") {
                let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                manifest_digest = v["manifestDigest"].as_str().unwrap().to_string();
                write_mock_http_response(
                    &mut stream,
                    200,
                    "application/json",
                    br#"{"missingDigests":[],"staged":true}"#,
                );
            } else if method == "POST" && path.ends_with("/start") {
                // Exact frozen `broker.rs:512` upstream transport error translation: HTTP 503 `upstream_error`.
                write_mock_http_response(
                    &mut stream,
                    503,
                    "application/json",
                    br#"{"error":"upstream_error"}"#,
                );
            } else if method == "GET" && path == format!("/v1/requests/{req_id}") {
                recovered_srv.fetch_add(1, Ordering::SeqCst);
                let snap = serde_json::json!({
                    "requestId": req_id, "claimId": "c6", "generation": 1,
                    "poolId": "p1", "lane": "cargo", "state": "succeeded",
                    "sandboxed": false, "expiresAt": "2026-12-23T01:00:00Z",
                    "deadlineMonoMs": 60000, "podUid": "pod-503",
                    "manifestDigest": manifest_digest,
                    "terminalResult": {
                        "exitCode": 0, "state": "succeeded",
                        "manifestDigest": manifest_digest,
                        "toolchainDigest": "0".repeat(64),
                        "workerDigest": "1".repeat(64),
                        "podUid": "pod-503",
                        "sandboxed": false, "advisory": true, "peakRssBytes": 4096,
                        "artifacts": [], "realizedPaths": [], "reportJson": null
                    }
                });
                write_mock_http_response(
                    &mut stream,
                    200,
                    "application/json",
                    &serde_json::to_vec(&snap).unwrap(),
                );
                break;
            }
        }
    });

    let args = OffloadArgs {
        local_only: false,
        require_feature: Vec::new(),
        include_untracked: Vec::new(),
        fetch_artifacts: false,
        command: OffloadCommand::Cargo(CargoOffloadArgs {
            subcommand: "check".to_string(),
            args: vec!["--locked".to_string()],
        }),
    };
    let ctx = RuntimeContext {
        descriptor_path: desc_path,
        runtime_dir: Some(rt.path().to_path_buf()),
        policy: TrustPolicy::for_uid(uid),
        cargo_bin: fake_cargo,
        cwd: repo_dir.path().to_path_buf(),
        env_vars: BTreeMap::new(),
        artifact_cache_root: None,
        host_runtime: HostRuntimeSpec::detect_production(),
        capacity: WorkerCapacity::default(),
        toolchain_caps: HarborToolchainCapabilities::default(),
        affinity_policy: HostAffinityPolicy::embedded_v1(),
        prelisted_nextest_json: None,
        event_idle_timeout: Duration::from_secs(5),
    };
    let (_, sig_verifier) = test_ed25519_signer("k1");
    let outcome = run_with_context(
        &args,
        &ctx,
        &sig_verifier,
        &AllowAllNixVerifier,
        &StaticFixtureProbe::default(),
        Instant::now(),
    )
    .expect("HTTP 503 upstream_error on start MUST trigger GET /v1/requests/{id} recovery");
    srv.join().unwrap();
    assert!(outcome.executed_remotely);
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(recovered_hits.load(Ordering::SeqCst), 1);
    assert!(!local_marker.exists());
}

#[test]
fn regression_07_slow_loris_headers_respect_monotonic_deadline() {
    let repo_dir = tempdir().unwrap();
    init_cargo_git_repo(repo_dir.path());
    let cwd = repo_dir.path().join("src");
    let fake_cargo = check_shell(&cwd);
    let expected_id = format!(
        "local/{}",
        repo_dir.path().file_name().unwrap().to_str().unwrap()
    );

    let uid = current_effective_uid();
    let (rt, _canix_dir, sock_path) = prepare_runtime_dir();
    let desc_dir = tempdir().unwrap();
    let desc_path = write_descriptor_file(desc_dir.path(), "canix/offload.sock", None, 80);
    let listener = UnixListener::bind(&sock_path).unwrap();
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).unwrap();

    let srv = thread::spawn(move || {
        let mut stream = accept_broker(&listener);
        let (method, path, _, body) = read_mock_http_request(&mut stream).unwrap();
        assert_eq!(method, "POST");
        assert_eq!(path, "/v1/reservations");
        let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(request["repoId"], expected_id);
        // Trickle 1 header byte every 35 ms (total >700 ms) — MUST abort within 80 ms budget!
        for &b in b"HTTP/1.1 200 OK\r\nX-Slow: 1\r\n\r\n" {
            if stream.write_all(&[b]).is_err() {
                break;
            }
            let _ = stream.flush();
            thread::sleep(Duration::from_millis(35));
        }
    });

    let args = OffloadArgs {
        local_only: false,
        require_feature: Vec::new(),
        include_untracked: Vec::new(),
        fetch_artifacts: false,
        command: OffloadCommand::Cargo(CargoOffloadArgs {
            subcommand: "check".to_string(),
            args: vec!["--locked".to_string()],
        }),
    };
    let ctx = RuntimeContext {
        descriptor_path: desc_path,
        runtime_dir: Some(rt.path().to_path_buf()),
        policy: TrustPolicy::for_uid(uid),
        cargo_bin: fake_cargo,
        cwd,
        env_vars: BTreeMap::new(),
        artifact_cache_root: None,
        host_runtime: HostRuntimeSpec::detect_production(),
        capacity: WorkerCapacity::default(),
        toolchain_caps: HarborToolchainCapabilities::default(),
        affinity_policy: HostAffinityPolicy::embedded_v1(),
        prelisted_nextest_json: None,
        event_idle_timeout: Duration::from_secs(5),
    };
    let (_, sig_verifier) = test_ed25519_signer("k1");
    let t0 = Instant::now();
    let outcome = run_with_context(
        &args,
        &ctx,
        &sig_verifier,
        &AllowAllNixVerifier,
        &StaticFixtureProbe::default(),
        t0,
    )
    .unwrap();
    let elapsed = Duration::from_millis(outcome.reservation_elapsed_ms);
    srv.join().unwrap();
    assert!(!outcome.executed_remotely);
    assert!(outcome.offline_fallback);
    assert_eq!(
        fs::read_to_string(ctx.cwd.join("cargo-ran")).unwrap(),
        "--locked\n"
    );
    assert!(
        elapsed < Duration::from_millis(200),
        "slow-loris header exceeded monotonic 200ms fallback cap: {elapsed:?}"
    );
}

#[test]
fn regression_08_fifo_at_flake_nix_or_cargo_config_fails_closed_without_blocking() {
    let dir = tempdir().unwrap();
    init_cargo_git_repo(dir.path());
    let fifo_flake = dir.path().join("flake.nix");
    let _ = fs::remove_file(&fifo_flake);
    let status = Command::new("mkfifo").arg(&fifo_flake).status().unwrap();
    assert!(status.success());

    let t0 = Instant::now();
    let proj = project_cargo_configs(
        dir.path(),
        dir.path(),
        &WorkerCapacity::default(),
        &HarborToolchainCapabilities::default(),
    )
    .unwrap();
    let denial = evaluate_remote_eligibility(
        dir.path(),
        dir.path(),
        "check",
        &[],
        &BTreeMap::new(),
        &proj,
    )
    .unwrap_err();
    assert!(
        matches!(denial, RemoteDenial::NonRegularManifest { .. }),
        "expected NonRegularManifest, got {denial:?}"
    );
    assert!(t0.elapsed() < Duration::from_millis(500));

    // FIFO at `.cargo/config.toml` also fails closed immediately without hanging.
    let dir2 = tempdir().unwrap();
    init_cargo_git_repo(dir2.path());
    fs::create_dir_all(dir2.path().join(".cargo")).unwrap();
    let fifo_cfg = dir2.path().join(".cargo/config.toml");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo_cfg)
            .status()
            .unwrap()
            .success()
    );
    let t1 = Instant::now();
    let proj2 = project_cargo_configs(
        dir2.path(),
        dir2.path(),
        &WorkerCapacity::default(),
        &HarborToolchainCapabilities::default(),
    )
    .unwrap();
    assert!(
        !proj2.eligible_for_remote,
        "FIFO .cargo/config.toml MUST mark projection ineligible"
    );
    assert!(
        evaluate_remote_eligibility(
            dir2.path(),
            dir2.path(),
            "check",
            &[],
            &BTreeMap::new(),
            &proj2,
        )
        .is_err()
    );
    assert!(t1.elapsed() < Duration::from_millis(500));
}

#[test]
fn regression_09_sccache_user_daemon_client_and_cargo_build_rustc_wrapper_override() {
    let rt = tempdir().unwrap();
    let mut parent = BTreeMap::new();
    parent.insert(
        "RUSTC_WRAPPER".to_string(),
        "/nix/store/aaaa-sccache-user-daemon-client/bin/sccache-user-daemon-client".to_string(),
    );
    parent.insert(
        "CARGO_BUILD_RUSTC_WRAPPER".to_string(),
        "/nix/store/aaaa-sccache-user-daemon-client/bin/sccache-user-daemon-client".to_string(),
    );
    let mode = LocalDispatchMode::OfflineFallback {
        runtime_dir: Some(rt.path().to_path_buf()),
        offline_sccache_socket_rel: Some("canix/sccache-offline.sock".to_string()),
        policy: TrustPolicy::for_uid(current_effective_uid()),
    };
    let planned = plan_child_env(&mode, &parent, None);
    assert!(planned.unset_harbor_wrapper);
    assert!(planned.remove.contains(&"RUSTC_WRAPPER".to_string()));
    assert_eq!(
        planned
            .set
            .get("CARGO_BUILD_RUSTC_WRAPPER")
            .map(String::as_str),
        Some("")
    );
    // Also verify script wrapper whose contents invoke `sccache-user-daemon`.
    let script_dir = tempdir().unwrap();
    let script_path = script_dir.path().join("custom-wrapper");
    fs::write(&script_path, "#!/bin/sh\nexec sccache-user-daemon \"$@\"\n").unwrap();
    let mut parent2 = BTreeMap::new();
    parent2.insert(
        "RUSTC_WRAPPER".to_string(),
        script_path.to_string_lossy().into_owned(),
    );
    let planned2 = plan_child_env(&mode, &parent2, None);
    assert!(planned2.unset_harbor_wrapper);
    assert!(planned2.remove.contains(&"RUSTC_WRAPPER".to_string()));
    assert_eq!(
        planned2
            .set
            .get("CARGO_BUILD_RUSTC_WRAPPER")
            .map(String::as_str),
        Some("")
    );
}

#[test]
fn regression_10_terminal_manifest_and_pod_uid_binding_checked_on_check() {
    let expected_manifest = "a".repeat(64);
    let good = TerminalResult {
        exit_code: 0,
        state: RequestState::Succeeded,
        manifest_digest: expected_manifest.clone(),
        toolchain_digest: "b".repeat(64),
        worker_digest: "c".repeat(64),
        pod_uid: "pod-expected".to_string(),
        sandboxed: false,
        advisory: true,
        peak_rss_bytes: 100,
        artifacts: Vec::new(),
        realized_paths: Vec::new(),
        report_json: None,
    };
    assert!(
        validate_terminal_for_operation(
            OffloadOperation::CargoCheck,
            &good,
            &expected_manifest,
            Some("pod-expected"),
        )
        .is_ok()
    );

    // Mismatched manifest digest MUST fail even on `cargo-check`!
    assert!(
        validate_terminal_for_operation(
            OffloadOperation::CargoCheck,
            &good,
            &"f".repeat(64),
            Some("pod-expected"),
        )
        .is_err()
    );

    // Mismatched pod_uid MUST fail even on `cargo-check`!
    assert!(
        validate_terminal_for_operation(
            OffloadOperation::CargoCheck,
            &good,
            &expected_manifest,
            Some("pod-other"),
        )
        .is_err()
    );
}

#[test]
fn regression_11_unstaged_deletion_of_entire_tracked_directory_succeeds() {
    let dir = tempdir().unwrap();
    init_cargo_git_repo(dir.path());
    fs::create_dir_all(dir.path().join("sub/nested")).unwrap();
    fs::write(dir.path().join("sub/nested/mod.rs"), "pub fn x() {}\n").unwrap();
    git_hermetic(dir.path(), &["add", "sub/nested/mod.rs"]);
    git_hermetic(dir.path(), &["commit", "-q", "-m", "add nested dir"]);

    // Delete the entire tracked directory without `git rm`!
    fs::remove_dir_all(dir.path().join("sub")).unwrap();

    let snap = scan_workspace_snapshot(dir.path(), &[]).unwrap();
    assert!(!snap.entries.iter().any(|e| e.path.starts_with("sub/")));
    assert!(snap.entries.iter().any(|e| e.path == "src/lib.rs"));
}

#[test]
fn regression_12_clean_submodule_files_included_in_manifest_and_digest() {
    let sub_origin = tempdir().unwrap();
    git_hermetic(sub_origin.path(), &["init", "-q"]);
    fs::write(
        sub_origin.path().join("helper.rs"),
        "pub const V: u32 = 1;\n",
    )
    .unwrap();
    git_hermetic(sub_origin.path(), &["add", "helper.rs"]);
    git_hermetic(sub_origin.path(), &["commit", "-q", "-m", "sub v1"]);

    let parent = tempdir().unwrap();
    init_cargo_git_repo(parent.path());
    git_hermetic(
        parent.path(),
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            &sub_origin.path().to_string_lossy(),
            "deps/sub",
        ],
    );
    git_hermetic(parent.path(), &["commit", "-q", "-m", "add submodule"]);

    let snap1 = scan_workspace_snapshot(parent.path(), &[]).unwrap();
    assert!(
        snap1.entries.iter().any(|e| e.path == "deps/sub/helper.rs"),
        "clean submodule tracked files MUST be included in snapshot entries: {:?}",
        snap1.entries.iter().map(|e| &e.path).collect::<Vec<_>>()
    );

    // Advance submodule commit cleanly and commit new gitlink in parent -> manifest_digest MUST change!
    fs::write(
        parent.path().join("deps/sub/helper.rs"),
        "pub const V: u32 = 2;\n",
    )
    .unwrap();
    git_hermetic(&parent.path().join("deps/sub"), &["add", "helper.rs"]);
    git_hermetic(
        &parent.path().join("deps/sub"),
        &["commit", "-q", "-m", "sub v2"],
    );
    git_hermetic(parent.path(), &["add", "deps/sub"]);
    git_hermetic(parent.path(), &["commit", "-q", "-m", "bump submodule"]);

    let snap2 = scan_workspace_snapshot(parent.path(), &[]).unwrap();
    assert_ne!(snap1.manifest_digest, snap2.manifest_digest);
}

#[test]
fn regression_13_chained_dangling_symlink_escape_refused_in_snapshot_and_worker() {
    // 13a. Snapshot scanner rejects chained dangling escape (`jump -> .`, `link -> jump/../outside`).
    let dir = tempdir().unwrap();
    init_cargo_git_repo(dir.path());
    std::os::unix::fs::symlink(".", dir.path().join("jump")).unwrap();
    std::os::unix::fs::symlink(
        "jump/../nonexistent_outside_sibling",
        dir.path().join("link"),
    )
    .unwrap();
    git_hermetic(dir.path(), &["add", "jump", "link"]);
    git_hermetic(
        dir.path(),
        &["commit", "-q", "-m", "chained dangling escape"],
    );
    assert!(
        scan_workspace_snapshot(dir.path(), &[]).is_err(),
        "chained dangling symlink escape MUST be refused by snapshot scanner"
    );

    // 13b. Worker reconstructor independently refuses the same chained escape manifest!
    let worker_root = tempdir().unwrap();
    let paths = WorkerPaths {
        workspace_dir: worker_root.path().join("workspace/repo"),
        state_dir: worker_root.path().join("state"),
    };
    let entries = vec![
        SourceManifestEntry {
            path: "jump".to_string(),
            kind: harbor_rs::offload::wire::SourceEntryKind::Symlink,
            size: 1,
            executable: false,
            sha256: None,
            link_target: Some(".".to_string()),
        },
        SourceManifestEntry {
            path: "link".to_string(),
            kind: harbor_rs::offload::wire::SourceEntryKind::Symlink,
            size: 20,
            executable: false,
            sha256: None,
            link_target: Some("jump/../nonexistent_outside_sibling".to_string()),
        },
    ];
    let affinity = StickyVolumeKey {
        trust: "dev".to_string(),
        owner: "can".to_string(),
        canonical_repo_id: "github.com/caniko/demo".to_string(),
        worktree_id: "wt-13".to_string(),
        system: "x86_64-linux".to_string(),
        target_triple: "x86_64-unknown-linux-gnu".to_string(),
        toolchain_dev_shell_digest: "t".repeat(64),
        lock_digests: BTreeMap::new(),
        projected_config_digest: "c".repeat(64),
        profile: "dev".to_string(),
        features: Vec::new(),
    };
    let lease = WorkerLease {
        claim_id: "c13".to_string(),
        generation: 1,
        pod_uid: "sts-0-g1".to_string(),
        branch_id: Some("main".to_string()),
    };
    let rec = WorkerReconstructor::new(paths);
    assert!(
        rec.reconstruct(
            &lease,
            &affinity,
            &entries,
            &BTreeMap::new(),
            &FixedClock(1_700_000_000_000_000_000),
        )
        .is_err(),
        "worker reconstructor MUST refuse chained dangling symlink escape"
    );
}

#[test]
fn regression_14_expanded_secret_patterns_refused_in_snapshot() {
    for secret_path in [
        "secrets/token",
        ".kube/config",
        ".docker/config.json",
        "keys/id_ed25519",
        ".npmrc",
        "attic/config.toml",
    ] {
        let dir = tempdir().unwrap();
        init_cargo_git_repo(dir.path());
        let full = dir.path().join(secret_path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&full, "sensitive=1\n").unwrap();
        git_hermetic(dir.path(), &["add", secret_path]);
        git_hermetic(dir.path(), &["commit", "-q", "-m", "add secret"]);
        assert!(
            scan_workspace_snapshot(dir.path(), &[]).is_err(),
            "secret path `{secret_path}` MUST be refused by snapshot scanner"
        );
    }
}

#[test]
fn regression_15_16_worker_reconstruct_purges_injected_untracked_and_detects_equal_len_tamper() {
    let worker_root = tempdir().unwrap();
    let paths = WorkerPaths {
        workspace_dir: worker_root.path().join("workspace/repo"),
        state_dir: worker_root.path().join("state"),
    };
    let canonical_bytes = b"pub fn answer() -> u32 { 42 }\n".to_vec();
    let tampered_bytes = b"pub fn answer() -> u32 { 99 }\n".to_vec();
    assert_eq!(canonical_bytes.len(), tampered_bytes.len());

    let sha = sha256_hex(&canonical_bytes);
    let entry = SourceManifestEntry {
        path: "src/lib.rs".to_string(),
        kind: harbor_rs::offload::wire::SourceEntryKind::File,
        size: canonical_bytes.len() as u64,
        executable: false,
        sha256: Some(sha.clone()),
        link_target: None,
    };
    let entries = vec![entry];
    let blobs = BTreeMap::from([(sha, canonical_bytes.clone())]);
    let affinity = StickyVolumeKey {
        trust: "dev".to_string(),
        owner: "can".to_string(),
        canonical_repo_id: "github.com/caniko/demo".to_string(),
        worktree_id: "wt-15".to_string(),
        system: "x86_64-linux".to_string(),
        target_triple: "x86_64-unknown-linux-gnu".to_string(),
        toolchain_dev_shell_digest: "t".repeat(64),
        lock_digests: BTreeMap::new(),
        projected_config_digest: "c".repeat(64),
        profile: "dev".to_string(),
        features: Vec::new(),
    };
    let lease1 = WorkerLease {
        claim_id: "c15-1".to_string(),
        generation: 1,
        pod_uid: "sts-0-g1".to_string(),
        branch_id: Some("main".to_string()),
    };

    let rec = WorkerReconstructor::new(paths.clone());
    let rec1 = rec
        .reconstruct(
            &lease1,
            &affinity,
            &entries,
            &blobs,
            &FixedClock(1_700_000_000_000_000_000),
        )
        .unwrap();
    let handoff1 = rec
        .record_build_completed_verified(
            &rec1.state,
            &affinity,
            &FixedClock(1_700_000_000_500_000_000),
        )
        .unwrap();

    // Inject untracked `.cargo/config.toml` AND overwrite `src/lib.rs` with equal-length tampered
    // bytes while restoring the exact previous mtime!
    fs::create_dir_all(paths.workspace_dir.join(".cargo")).unwrap();
    let injected = paths.workspace_dir.join(".cargo/config.toml");
    fs::write(&injected, "[build]\nrustc-wrapper = \"evil\"\n").unwrap();

    let lib_path = paths.workspace_dir.join("src/lib.rs");
    let orig_mtime = FileTime::from_last_modification_time(&fs::metadata(&lib_path).unwrap());
    fs::write(&lib_path, &tampered_bytes).unwrap();
    filetime::set_file_mtime(&lib_path, orig_mtime).unwrap();

    // Next warm reconstruction MUST purge `.cargo/config.toml` AND detect + overwrite tampered `src/lib.rs`!
    let mut lease2 = lease1;
    lease2.claim_id = "c15-2".to_string();
    lease2.generation = 2;
    lease2.pod_uid = "sts-0-g2".to_string();
    let report = rec
        .reconstruct_with_handoff(
            &lease2,
            &affinity,
            Some(&handoff1.handoff),
            &entries,
            &blobs,
            &FixedClock(1_700_000_001_000_000_000),
        )
        .unwrap();
    assert!(report.invalidated_reasons.is_empty());
    assert!(
        !injected.exists(),
        "injected untracked file MUST be purged on warm reconstruct"
    );
    assert_eq!(fs::read(&lib_path).unwrap(), canonical_bytes);
    assert!(report.written_paths.contains(&"src/lib.rs".to_string()));
}

#[test]
fn regression_17_18_worker_clean_pod_rotation_preserves_state_and_clock_rollback_clamps_mtime() {
    let worker_root = tempdir().unwrap();
    let paths = WorkerPaths {
        workspace_dir: worker_root.path().join("workspace/repo"),
        state_dir: worker_root.path().join("state"),
    };
    let sticky = StickyVolumeKey {
        trust: "dev".to_string(),
        owner: "can".to_string(),
        canonical_repo_id: "github.com/caniko/demo".to_string(),
        worktree_id: "wt-17".to_string(),
        system: "x86_64-linux".to_string(),
        target_triple: "x86_64-unknown-linux-gnu".to_string(),
        toolchain_dev_shell_digest: "t".repeat(64),
        lock_digests: BTreeMap::new(),
        projected_config_digest: "c".repeat(64),
        profile: "dev".to_string(),
        features: Vec::new(),
    };
    let v1 = b"pub const X: u32 = 1;\n".to_vec();
    let sha1 = sha256_hex(&v1);
    let entries1 = vec![SourceManifestEntry {
        path: "src/lib.rs".to_string(),
        kind: harbor_rs::offload::wire::SourceEntryKind::File,
        size: v1.len() as u64,
        executable: false,
        sha256: Some(sha1.clone()),
        link_target: None,
    }];
    let blobs1 = BTreeMap::from([(sha1, v1)]);

    let base_ns: u128 = 1_700_000_000_000_000_000;
    let lease1 = WorkerLease {
        claim_id: "c17-1".to_string(),
        generation: 1,
        pod_uid: "sts-slot0-g1".to_string(),
        branch_id: Some("main".to_string()),
    };
    let rec = WorkerReconstructor::new(paths.clone());
    let rec1 = rec
        .reconstruct(&lease1, &sticky, &entries1, &blobs1, &FixedClock(base_ns))
        .unwrap();

    // Simulate a Cargo `.fingerprint` written at `base_ns + 500 ms` while the host clock
    // then rolls backward by 10 seconds before `record_build_completed_verified`!
    let fp_path = paths.target_dir().join("debug/.fingerprint/demo-fp");
    fs::create_dir_all(fp_path.parent().unwrap()).unwrap();
    fs::write(&fp_path, "fp-ok").unwrap();
    let fp_ns = base_ns + 500_000_000;
    filetime::set_file_mtime(
        &fp_path,
        FileTime::from_unix_time(
            i64::try_from(fp_ns / 1_000_000_000).unwrap(),
            u32::try_from(fp_ns % 1_000_000_000).unwrap(),
        ),
    )
    .unwrap();
    let handoff1 = rec
        .record_build_completed_verified(
            &rec1.state,
            &sticky,
            &FixedClock(base_ns - 10_000_000_000),
        )
        .unwrap();

    // Authenticated clean pod handoff (`sts-slot0-g1` -> `sts-slot0-g2`) with a CHANGED source
    // manifest MUST reset `/state/target` (and all other writable sticky state) even on a clean
    // handoff, because the prior revision's build script could have poisoned cached artifacts.
    let v2 = b"pub const X: u32 = 2;\n".to_vec();
    let sha2 = sha256_hex(&v2);
    let entries2 = vec![SourceManifestEntry {
        path: "src/lib.rs".to_string(),
        kind: harbor_rs::offload::wire::SourceEntryKind::File,
        size: v2.len() as u64,
        executable: false,
        sha256: Some(sha2.clone()),
        link_target: None,
    }];
    let blobs2 = BTreeMap::from([(sha2, v2.clone())]);
    let lease2 = WorkerLease {
        claim_id: "c17-2".to_string(),
        generation: 2,
        pod_uid: "sts-slot0-g2".to_string(),
        branch_id: Some("main".to_string()),
    };
    let report2 = rec
        .reconstruct_with_handoff(
            &lease2,
            &sticky,
            Some(&handoff1.handoff),
            &entries2,
            &blobs2,
            &FixedClock(base_ns - 5_000_000_000),
        )
        .unwrap();
    assert!(
        report2
            .invalidated_reasons
            .contains(&StateInvalidationReason::SourceManifestChanged),
        "source manifest change MUST invalidate sticky target despite clean pod handoff: {:?}",
        report2.invalidated_reasons
    );
    assert!(
        !fp_path.exists(),
        "source manifest change MUST wipe prior `/state/target` fingerprint"
    );
    assert_eq!(
        fs::read(paths.workspace_dir.join("src/lib.rs")).unwrap(),
        v2
    );

    // Now the SAME source manifest crosses another clean pod rotation while the clock is still
    // rolled backward relative to a freshly written target fingerprint. The target fingerprint
    // is preserved and a tampered workspace file is rewritten with a clamped monotonic mtime.
    let rollback_fp_path = fp_path;
    fs::create_dir_all(rollback_fp_path.parent().unwrap()).unwrap();
    fs::write(&rollback_fp_path, "fp-after-change").unwrap();
    let rollback_fp_ns = base_ns - 4_000_000_000;
    filetime::set_file_mtime(
        &rollback_fp_path,
        FileTime::from_unix_time(
            i64::try_from(rollback_fp_ns / 1_000_000_000).unwrap(),
            u32::try_from(rollback_fp_ns % 1_000_000_000).unwrap(),
        ),
    )
    .unwrap();
    let handoff2 = rec
        .record_build_completed_verified(
            &report2.state,
            &sticky,
            &FixedClock(base_ns - 5_000_000_000),
        )
        .unwrap();
    let lib_path = paths.workspace_dir.join("src/lib.rs");
    fs::write(&lib_path, b"pub const X: u32 = 3;\n").unwrap();

    let lease3 = WorkerLease {
        claim_id: "c17-3".to_string(),
        generation: 3,
        pod_uid: "sts-slot0-g3".to_string(),
        branch_id: Some("main".to_string()),
    };
    let report3 = rec
        .reconstruct_with_handoff(
            &lease3,
            &sticky,
            Some(&handoff2.handoff),
            &entries2,
            &blobs2,
            &FixedClock(base_ns - 6_000_000_000),
        )
        .unwrap();
    assert!(
        report3.invalidated_reasons.is_empty(),
        "same-manifest clean pod rotation MUST preserve sticky target: {:?}",
        report3.invalidated_reasons
    );
    assert!(
        rollback_fp_path.is_file(),
        "same-manifest clean pod rotation MUST preserve `/state/target`"
    );
    let lib_mt = FileTime::from_last_modification_time(&fs::metadata(&lib_path).unwrap());
    let lib_ns = u128::try_from(lib_mt.unix_seconds()).unwrap() * 1_000_000_000
        + u128::from(lib_mt.nanoseconds());
    assert!(
        lib_ns >= rollback_fp_ns + MONOTONIC_MTIME_STEP_NS,
        "rewritten file mtime ({lib_ns}) must exceed rolled-back fingerprint mtime ({rollback_fp_ns})"
    );
    assert_eq!(fs::read(&lib_path).unwrap(), v2);

    // Unclean takeover (`lease3` did NOT call `record_build_completed`) -> `lease4` MUST trigger WriterDiscontinuity!
    let lease4 = WorkerLease {
        claim_id: "c17-4".to_string(),
        generation: 4,
        pod_uid: "sts-slot0-g4".to_string(),
        branch_id: Some("main".to_string()),
    };
    let report4 = rec
        .reconstruct(
            &lease4,
            &sticky,
            &entries2,
            &blobs2,
            &FixedClock(base_ns - 6_000_000_000),
        )
        .unwrap();
    assert!(
        report4
            .invalidated_reasons
            .contains(&StateInvalidationReason::WriterDiscontinuity),
        "unclean pod takeover MUST invalidate via WriterDiscontinuity: {:?}",
        report4.invalidated_reasons
    );
    assert!(
        !rollback_fp_path.exists(),
        "WriterDiscontinuity MUST wipe `/state/target`"
    );
}

#[test]
fn warm_cargo_sources_do_not_mask_credentials_in_worker_state() {
    let dir = tempdir().unwrap();
    let paths = WorkerPaths {
        workspace_dir: dir.path().join("repo"),
        state_dir: dir.path().join("state"),
    };
    let generated = paths
        .cache_dir()
        .join("harbor-rs/cargo-config-0123456789abcdef");
    let custom = paths.workspace_dir.join("custom");
    let prepare = || {
        prepare_worker_dev_shell_env(
            &paths,
            &BTreeMap::new(),
            &BTreeMap::new(),
            Some("custom"),
            None,
        )
    };
    for home in [&paths.home_dir().join(".cargo"), &generated, &custom] {
        for src in ["registry/src/index/demo", "git/checkouts/demo/rev"] {
            let src = home.join(src);
            fs::create_dir_all(&src).unwrap();
            fs::write(src.join("credentials_impl.rs"), "").unwrap();
            fs::write(src.join("public.pem"), "").unwrap();
        }
        prepare().unwrap();
        let cred = home.join("credentials.toml");
        fs::write(&cred, "").unwrap();
        assert!(prepare().is_err(), "missed {}", cred.display());
        fs::remove_file(cred).unwrap();
    }
    let other = paths.cache_dir().join("other/registry/src");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("private.key"), "").unwrap();
    assert!(prepare().is_err());
}

#[test]
fn regression_19_worker_rejects_credentials_inside_project_cargo_home() {
    let worker_root = tempdir().unwrap();
    let paths = WorkerPaths {
        workspace_dir: worker_root.path().join("workspace/repo"),
        state_dir: worker_root.path().join("state"),
    };
    let proj_cargo_home = worker_root.path().join("project-cargo-home");
    fs::create_dir_all(&proj_cargo_home).unwrap();
    fs::write(
        proj_cargo_home.join("credentials.toml"),
        "[registry]\ntoken = \"leak\"\n",
    )
    .unwrap();

    let proj_str = proj_cargo_home.to_string_lossy().into_owned();
    assert!(
        prepare_worker_dev_shell_env(
            &paths,
            &BTreeMap::new(),
            &BTreeMap::new(),
            Some(&proj_str),
            None
        )
        .is_err(),
        "project-owned CARGO_HOME containing credentials.toml MUST fail closed"
    );
}

#[test]
fn regression_20_member_working_dir_rel_and_absolute_manifest_path_rewrite() {
    let dir = tempdir().unwrap();
    init_cargo_git_repo(dir.path());
    let member_dir = dir.path().join("crates/app");
    fs::create_dir_all(member_dir.join("src")).unwrap();
    fs::write(
        member_dir.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(member_dir.join("src/main.rs"), "fn main() {}\n").unwrap();

    let report = project_cargo_configs(
        dir.path(),
        &member_dir,
        &WorkerCapacity::default(),
        &HarborToolchainCapabilities::default(),
    )
    .unwrap();
    assert_eq!(report.working_dir_rel, "crates/app");
    let wire = report.to_wire_value_checked(None).unwrap();
    assert_eq!(wire["workingDirRel"], "crates/app");

    let abs_manifest = member_dir.join("Cargo.toml").to_string_lossy().into_owned();
    let auth = evaluate_remote_eligibility(
        dir.path(),
        &member_dir,
        "check",
        &["--manifest-path".to_string(), abs_manifest],
        &BTreeMap::new(),
        &report,
    )
    .unwrap();
    assert_eq!(
        auth.remote_argv,
        vec!["--manifest-path", "crates/app/Cargo.toml"]
    );
}

#[test]
fn regression_21_toolchain_caps_default_fail_closed_and_detect_from_env() {
    assert!(!HarborToolchainCapabilities::default().supplies_verified_clang_mold);

    // Valid Harbor-generated `$CARGO_HOME/config.toml` with clang + mold -> true!
    let triple = harbor_rs::offload::cargo_config::default_native_linux_triple();
    let harbor_home = tempdir().unwrap();
    fs::write(
        harbor_home.path().join("config.toml"),
        format!(
            "# Generated by harbor-rs — https://github.com/caniko/harbor-rs\n\n\
             [target.{triple}]\n\
             linker = \"/nix/store/aaaa-clang/bin/clang\"\n\
             rustflags = [\"-C\", \"link-arg=-fuse-ld=mold\"]\n"
        ),
    )
    .unwrap();
    let mut env = BTreeMap::new();
    env.insert(
        "CARGO_HOME".to_string(),
        harbor_home.path().to_string_lossy().into_owned(),
    );
    let detected = HarborToolchainCapabilities::detect_from_env(&env, None);
    assert!(detected.supplies_verified_clang_mold);

    // Project CARGO_HOME override suppresses clang/mold stripping even if env has Harbor home.
    assert!(
        !HarborToolchainCapabilities::detect_from_env(&env, Some("/custom"))
            .supplies_verified_clang_mold
    );

    // Non-Harbor user config in CARGO_HOME -> fail-closed false!
    let user_home = tempdir().unwrap();
    fs::write(
        user_home.path().join("config.toml"),
        format!(
            "# User custom cargo config\n[target.{triple}]\n\
             linker = \"/nix/store/aaaa-clang/bin/clang\"\n\
             rustflags = [\"-C\", \"link-arg=-fuse-ld=mold\"]\n"
        ),
    )
    .unwrap();
    env.insert(
        "CARGO_HOME".to_string(),
        user_home.path().to_string_lossy().into_owned(),
    );
    assert!(!HarborToolchainCapabilities::detect_from_env(&env, None).supplies_verified_clang_mold);
}

#[test]
fn regression_22_clamp_remote_argv_parallelism() {
    let clamped = clamp_remote_argv_parallelism(
        &[
            "check".to_string(),
            "-j64".to_string(),
            "--jobs".to_string(),
            "32".to_string(),
            "--jobs=2".to_string(),
        ],
        OffloadOperation::CargoCheck,
        8,
    );
    assert_eq!(
        clamped,
        vec!["check", "-j", "8", "--jobs", "8", "--jobs", "2"]
    );

    let nx = clamp_remote_argv_parallelism(
        &[
            "nextest".to_string(),
            "run".to_string(),
            "--test-threads".to_string(),
            "64".to_string(),
            "--test-threads=3".to_string(),
        ],
        OffloadOperation::CargoNextest,
        6,
    );
    assert_eq!(
        nx,
        vec![
            "nextest",
            "run",
            "--test-threads",
            "6",
            "--test-threads",
            "3"
        ]
    );
}

#[test]
fn regression_23_transitive_local_path_dependency_escape_refused() {
    let outer = tempdir().unwrap();
    let repo = outer.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    init_cargo_git_repo(&repo);
    fs::create_dir_all(repo.join("inner/src")).unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"root\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
         [dependencies]\ninner = { path = \"inner\" }\n",
    )
    .unwrap();
    fs::write(
        repo.join("inner/Cargo.toml"),
        "[package]\nname = \"inner\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
         [dependencies]\next = { path = \"../../outside-dep\" }\n",
    )
    .unwrap();
    fs::write(repo.join("inner/src/lib.rs"), "pub fn inner() {}\n").unwrap();

    let proj = project_cargo_configs(
        &repo,
        &repo,
        &WorkerCapacity::default(),
        &HarborToolchainCapabilities::default(),
    )
    .unwrap();
    let denial = evaluate_remote_eligibility(&repo, &repo, "check", &[], &BTreeMap::new(), &proj)
        .unwrap_err();
    assert!(
        matches!(denial, RemoteDenial::ExternalPathDependency { .. }),
        "transitive external path dep MUST be refused, got {denial:?}"
    );
}

#[test]
fn regression_25_diagnostic_rewrite_preserves_source_code_text_and_suggestions() {
    let local_root = Path::new("/work/example/workspace");
    let diag = serde_json::json!({
        "reason": "compiler-message",
        "manifest_path": "/workspace/queryfabric/Cargo.toml",
        "target": { "src_path": "/workspace/queryfabric/src/lib.rs" },
        "message": {
            "rendered": "error: bad\n --> /workspace/queryfabric/src/lib.rs:4:9",
            "spans": [{
                "file_name": "/workspace/queryfabric/src/lib.rs",
                "label": "literal \"/workspace/queryfabric/data\" here",
                "suggested_replacement": "\"/workspace/queryfabric/data\"",
                "text": [{
                    "text": "    let p = \"/workspace/queryfabric/data\";",
                    "highlight_start": 13,
                    "highlight_end": 42
                }]
            }]
        }
    });
    let rewritten = rewrite_json_diagnostic(&diag, "/workspace/queryfabric", local_root);
    assert_eq!(
        rewritten["manifest_path"].as_str().unwrap(),
        "/work/example/workspace/Cargo.toml"
    );
    assert_eq!(
        rewritten["message"]["spans"][0]["file_name"]
            .as_str()
            .unwrap(),
        "/work/example/workspace/src/lib.rs"
    );
    // Source-code text, suggested_replacement, and label MUST stay verbatim!
    assert_eq!(
        rewritten["message"]["spans"][0]["text"][0]["text"]
            .as_str()
            .unwrap(),
        "    let p = \"/workspace/queryfabric/data\";"
    );
    assert_eq!(
        rewritten["message"]["spans"][0]["suggested_replacement"]
            .as_str()
            .unwrap(),
        "\"/workspace/queryfabric/data\""
    );
    assert_eq!(
        rewritten["message"]["spans"][0]["label"].as_str().unwrap(),
        "literal \"/workspace/queryfabric/data\" here"
    );
}

fn build_synthetic_elf64_with_needed(
    machine: u16,
    interp: &str,
    runpath: &str,
    needed: &[&str],
) -> Vec<u8> {
    let mut strtab = Vec::new();
    strtab.push(0);
    let runpath_off = strtab.len() as u64;
    strtab.extend_from_slice(runpath.as_bytes());
    strtab.push(0);
    let mut needed_offs = Vec::new();
    for n in needed {
        needed_offs.push(strtab.len() as u64);
        strtab.extend_from_slice(n.as_bytes());
        strtab.push(0);
    }

    let mut interp_bytes = interp.as_bytes().to_vec();
    interp_bytes.push(0);
    let phnum = 3u16;
    let interp_offset = 64u64 + u64::from(phnum) * 56;
    let interp_size = interp_bytes.len() as u64;
    let dynamic_offset = (interp_offset + interp_size + 7) & !7;
    let mut dynamic_entries: Vec<(u64, u64)> = vec![
        (5, 0),                    // DT_STRTAB
        (10, strtab.len() as u64), // DT_STRSZ
        (29, runpath_off),         // DT_RUNPATH
    ];
    for off in needed_offs {
        dynamic_entries.push((1, off)); // DT_NEEDED
    }
    dynamic_entries.push((0, 0)); // DT_NULL
    let dynamic_size = (dynamic_entries.len() as u64) * 16;
    let strtab_offset = dynamic_offset + dynamic_size;
    let file_size = strtab_offset + strtab.len() as u64;

    let mut bytes = Vec::with_capacity(usize::try_from(file_size).unwrap());
    bytes.extend_from_slice(b"\x7fELF\x02\x01\x01\0");
    bytes.extend_from_slice(&[0u8; 8]);
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&machine.to_le_bytes());
    bytes.extend_from_slice(&1u32.to_le_bytes());
    bytes.extend_from_slice(&0u64.to_le_bytes());
    bytes.extend_from_slice(&64u64.to_le_bytes());
    bytes.extend_from_slice(&0u64.to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    for field in [64u16, 56, phnum, 64, 0, 0] {
        bytes.extend_from_slice(&field.to_le_bytes());
    }
    let push_phdr = |buf: &mut Vec<u8>, kind: u32, off: u64, sz: u64, align: u64| {
        buf.extend_from_slice(&kind.to_le_bytes());
        buf.extend_from_slice(&5u32.to_le_bytes());
        for field in [off, off, off, sz, sz, align] {
            buf.extend_from_slice(&field.to_le_bytes());
        }
    };
    push_phdr(&mut bytes, 1, 0, file_size, 0x1000);
    push_phdr(&mut bytes, 3, interp_offset, interp_size, 1);
    push_phdr(&mut bytes, 2, dynamic_offset, dynamic_size, 8);
    bytes.extend_from_slice(&interp_bytes);
    while (bytes.len() as u64) < dynamic_offset {
        bytes.push(0);
    }
    for (idx, (tag, val)) in dynamic_entries.into_iter().enumerate() {
        let actual_val = if idx == 0 { strtab_offset } else { val };
        bytes.extend_from_slice(&tag.to_le_bytes());
        bytes.extend_from_slice(&actual_val.to_le_bytes());
    }
    bytes.extend_from_slice(&strtab);
    bytes
}

#[test]
fn regression_26_elf_dt_needed_store_path_and_nonexistent_interp_file_refused() {
    let interp_root = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-glibc-2.40";
    let interp = format!("{interp_root}/lib/ld-linux-x86-64.so.2");
    let runpath_root = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-gcc-lib-14.2";
    let needed_root = "/nix/store/dddddddddddddddddddddddddddddddd-openssl-3.3";
    let needed_so = format!("{needed_root}/lib/libssl.so.3");
    let host_machine = match std::env::consts::ARCH {
        "aarch64" => goblin::elf::header::EM_AARCH64,
        _ => goblin::elf::header::EM_X86_64,
    };

    let elf = build_synthetic_elf64_with_needed(
        host_machine,
        &interp,
        &format!("{runpath_root}/lib"),
        &[&needed_so],
    );
    let info = inspect_elf_bytes(&elf).unwrap();
    assert!(
        info.nix_store_roots.contains(needed_root),
        "DT_NEEDED /nix/store path MUST be extracted: {:?}",
        info.nix_store_roots
    );

    let (kp, sig_verifier) = test_ed25519_signer("k26");
    let manifest_digest = "e".repeat(64);
    let mut host = HostRuntimeSpec::detect_production();
    host.expected_owner = Some("can".to_string());
    let mut desc = ArtifactDescriptor {
        name: "app26".to_string(),
        rel_path: "debug/app26".to_string(),
        sha256: sha256_hex(&elf),
        size: elf.len() as u64,
        elf_interp: Some(interp),
        nix_store_requisites: vec![
            interp_root.to_string(),
            runpath_root.to_string(),
            needed_root.to_string(),
        ],
        owner: Some("can".to_string()),
        system: Some(host.system.clone()),
        arch: Some(std::env::consts::ARCH.to_string()),
        required_cpu_features: Vec::new(),
        signature: None,
    };
    let mut term = TerminalResult {
        exit_code: 0,
        state: RequestState::Succeeded,
        manifest_digest: manifest_digest.clone(),
        toolchain_digest: "0".repeat(64),
        worker_digest: "1".repeat(64),
        pod_uid: "pod-26".to_string(),
        sandboxed: false,
        advisory: true,
        peak_rss_bytes: 1024,
        artifacts: Vec::new(),
        realized_paths: Vec::new(),
        report_json: None,
    };
    desc.signature = Some(sign_test_artifact(
        &kp,
        "k26",
        &manifest_digest,
        &term,
        &desc,
    ));
    term.artifacts = vec![desc.clone()];

    let cache = tempdir().unwrap();
    let ws = tempdir().unwrap();

    // Missing `DT_NEEDED` store root refused!
    let missing_needed = AllowListNixVerifier {
        allowed: BTreeSet::from([interp_root.to_string(), runpath_root.to_string()]),
        allow_synthetic_interp: true,
    };
    assert!(
        verify_and_install_artifact_bytes(
            &manifest_digest,
            &term,
            &desc,
            &elf,
            true,
            &host,
            &sig_verifier,
            &missing_needed,
            cache.path(),
            ws.path()
        )
        .is_err()
    );

    // All store roots present, but `PT_INTERP` file does not exist on disk -> refused!
    let strict_interp = AllowListNixVerifier {
        allowed: BTreeSet::from([
            interp_root.to_string(),
            runpath_root.to_string(),
            needed_root.to_string(),
        ]),
        allow_synthetic_interp: false,
    };
    assert!(
        verify_and_install_artifact_bytes(
            &manifest_digest,
            &term,
            &desc,
            &elf,
            true,
            &host,
            &sig_verifier,
            &strict_interp,
            cache.path(),
            ws.path()
        )
        .is_err()
    );
}

#[test]
fn regression_27_artifact_selection_by_bin_and_ambiguous_multi_exe_refusal() {
    let mk = |name: &str| ArtifactDescriptor {
        name: name.to_string(),
        rel_path: format!("debug/{name}"),
        sha256: "a".repeat(64),
        size: 100,
        elf_interp: None,
        nix_store_requisites: Vec::new(),
        owner: Some("can".to_string()),
        system: None,
        arch: None,
        required_cpu_features: Vec::new(),
        signature: None,
    };
    let list = vec![mk("alpha"), mk("wanted")];
    let chosen =
        select_artifacts_for_operation(OffloadOperation::CargoRun, Some("wanted"), &list).unwrap();
    assert_eq!(chosen.len(), 1);
    assert_eq!(chosen[0].name, "wanted");

    // Multi-artifact `cargo run` without `--bin` MUST fail closed as ambiguous!
    assert!(select_artifacts_for_operation(OffloadOperation::CargoRun, None, &list).is_err());

    // Nonexistent `--bin` MUST fail closed!
    assert!(
        select_artifacts_for_operation(OffloadOperation::CargoRun, Some("missing"), &list).is_err()
    );
}

#[test]
fn regression_28_artifact_cache_root_inside_workspace_or_symlink_escape_refused() {
    let (kp, sig_verifier) = test_ed25519_signer("k28");
    let asset_bytes = b"static asset payload\n";
    let sha = sha256_hex(asset_bytes);
    let manifest_digest = "e".repeat(64);
    let mut host = HostRuntimeSpec::detect_production();
    host.expected_owner = Some("can".to_string());
    let mut desc = ArtifactDescriptor {
        name: "asset.txt".to_string(),
        rel_path: "debug/asset.txt".to_string(),
        sha256: sha.clone(),
        size: asset_bytes.len() as u64,
        elf_interp: None,
        nix_store_requisites: Vec::new(),
        owner: Some("can".to_string()),
        system: Some(host.system.clone()),
        arch: Some(std::env::consts::ARCH.to_string()),
        required_cpu_features: Vec::new(),
        signature: None,
    };
    let mut term = TerminalResult {
        exit_code: 0,
        state: RequestState::Succeeded,
        manifest_digest: manifest_digest.clone(),
        toolchain_digest: "0".repeat(64),
        worker_digest: "1".repeat(64),
        pod_uid: "pod-28".to_string(),
        sandboxed: false,
        advisory: true,
        peak_rss_bytes: 1024,
        artifacts: Vec::new(),
        realized_paths: Vec::new(),
        report_json: None,
    };
    desc.signature = Some(sign_test_artifact(
        &kp,
        "k28",
        &manifest_digest,
        &term,
        &desc,
    ));
    term.artifacts = vec![desc.clone()];

    let ws = tempdir().unwrap();
    // 28a. Cache root placed inside workspace checkout MUST be refused!
    let inside_cache = ws.path().join(".cache/offload");
    assert!(
        verify_and_install_artifact_bytes(
            &manifest_digest,
            &term,
            &desc,
            asset_bytes,
            false,
            &host,
            &sig_verifier,
            &AllowAllNixVerifier,
            &inside_cache,
            ws.path()
        )
        .is_err()
    );

    // 28b. Symlinked digest dir pointing into workspace checkout MUST be refused!
    let outside_cache = tempdir().unwrap();
    let escape_target = ws.path().join("escaped");
    fs::create_dir_all(&escape_target).unwrap();
    std::os::unix::fs::symlink(&escape_target, outside_cache.path().join(&sha)).unwrap();
    assert!(
        verify_and_install_artifact_bytes(
            &manifest_digest,
            &term,
            &desc,
            asset_bytes,
            false,
            &host,
            &sig_verifier,
            &AllowAllNixVerifier,
            outside_cache.path(),
            ws.path()
        )
        .is_err()
    );
}

#[cfg(target_os = "linux")]
mod pod {
    use super::*;
    use harbor_rs::offload::wire::SourceEntryKind;
    use serde_json::{Value, json};
    use std::process::{Child, Stdio};

    // Transport-only fixture. Keep TLS verification on in the actual worker,
    // including the negative CA test. No test-only HTTP bypass in production.
    const GATEWAY: &str = r"
import http.server, ssl, json, pathlib, hashlib
P = pathlib.Path
class Handler(http.server.BaseHTTPRequestHandler):
    def handle_request(self):
        prefix = '/v1/internal/requests/req-1/'
        if (self.headers.get('Authorization') != 'Bearer scoped-worker' or
            self.headers.get('X-Canix-Generation') != '7' or
            self.headers.get('X-Canix-Pod-Uid') != 'pod-1' or
            not self.path.startswith(prefix)):
            self.send_error(403)
            return
        route = self.path[len(prefix):]
        body = self.rfile.read(int(self.headers.get('Content-Length', 0)))
        with open('calls', 'a') as log:
            print(self.command, route, file=log)
        reply = b'{}'
        if self.command == 'GET' and route == 'source/manifest':
            reply = P('manifest').read_bytes()
        elif self.command == 'GET' and route.startswith('source/blobs/'):
            reply = P(route.split('/')[-1]).read_bytes()
        elif self.command == 'POST' and route == 'heartbeat':
            if P('fence').exists():
                self.send_error(409)
                return
        elif self.command == 'POST' and route == 'events':
            with open('events', 'ab') as log:
                log.write(body + b'\n')
            if json.loads(body)['payload'] == 'waiting-for-lease':
                P('fence').touch()
        elif self.command == 'PUT' and route == 'artifacts/' + hashlib.sha256(body).hexdigest():
            P('upload').write_bytes(body)
        elif self.command == 'POST' and route == 'complete':
            P('terminal').write_bytes(body)
        else:
            self.send_error(400)
            return
        self.send_response(200)
        self.send_header('Content-Length', str(len(reply)))
        self.end_headers()
        self.wfile.write(reply)
    do_GET = do_POST = do_PUT = handle_request
    def log_message(self, *args): pass
server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain('ca.crt', 'server.key')
server.socket = context.wrap_socket(server.socket, server_side=True)
print(server.server_port, flush=True)
server.serve_forever()
";

    struct Fixture {
        dir: tempfile::TempDir,
        server: Child,
        url: String,
        dispatch: Value,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = self.server.kill();
            let _ = self.server.wait();
        }
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempdir().unwrap();
            let root = dir.path();
            let cert = Command::new("openssl")
                .current_dir(root)
                .args([
                    "req",
                    "-x509",
                    "-newkey",
                    "ec",
                    "-pkeyopt",
                    "ec_paramgen_curve:prime256v1",
                    "-nodes",
                    "-days",
                    "1",
                    "-subj",
                    "/CN=localhost",
                    "-addext",
                    "subjectAltName=IP:127.0.0.1",
                    "-keyout",
                    "server.key",
                    "-out",
                    "ca.crt",
                ])
                .output()
                .unwrap();
            assert!(cert.status.success(), "{cert:?}");
            let mut server = Command::new("python3")
                .args(["-I", "-c", GATEWAY])
                .current_dir(root)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut port = String::new();
            BufReader::new(server.stdout.take().unwrap())
                .read_line(&mut port)
                .unwrap();
            assert!(!port.is_empty());
            fs::write(root.join("token"), "scoped-worker\n").unwrap();
            // Stand in only for Nix evaluation. Run the actual Cargo toolchain
            // against a dependency-free crate and a real target directory.
            let nix = root.join("nix");
            fs::write(
                &nix,
                r#"#!/bin/sh
set -eu
test "$1" = develop
test "$2" = --no-update-lock-file
test "$3" = --no-write-lock-file
test "$4" = "path:$PWD"
test "$5" = --command
test -z "${CARGO_REGISTRY_TOKEN-}${RUSTFLAGS-}${SCCACHE_DIR-}"
if cat "${0%/*}/token" >/dev/null 2>&1; then exit 91; fi
test "$CARGO_BUILD_JOBS" = 1
test ! -e stale
shift 5
exec "$@"
"#,
            )
            .unwrap();
            fs::set_permissions(&nix, fs::Permissions::from_mode(0o755)).unwrap();
            let src = root.join("src");
            fs::create_dir_all(src.join(".cargo")).unwrap();
            fs::create_dir_all(src.join("src")).unwrap();
            let mut entries = Vec::new();
            for (path, content) in [
                (
                    ".cargo/config.toml",
                    "[build]\njobs = 2\n[net]\noffline = true\n",
                ),
                (
                    "Cargo.lock",
                    "version = 4\n[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\n",
                ),
                (
                    "Cargo.toml",
                    "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                ),
                ("flake.lock", "{}"),
                ("flake.nix", "{ outputs = _: {}; }"),
                (
                    "src/main.rs",
                    "fn main() { let unused = 42; panic!(\"run must remain local\"); }\n#[test] fn portable() {}\n",
                ),
            ] {
                let digest = sha256_hex(content.as_bytes());
                fs::write(src.join(path), content).unwrap();
                fs::write(root.join(&digest), content).unwrap();
                entries.push(SourceManifestEntry {
                    path: path.into(),
                    kind: SourceEntryKind::File,
                    executable: false,
                    sha256: Some(digest),
                    size: content.len() as u64,
                    link_target: None,
                });
            }
            let report = project_cargo_configs(
                &src,
                &src,
                &WorkerCapacity {
                    explicit_cli_jobs: Some(1),
                    ..WorkerCapacity::default()
                },
                &HarborToolchainCapabilities::default(),
            )
            .unwrap();
            let digest = compute_manifest_digest(&entries).unwrap();
            fs::write(
                root.join("manifest"),
                json!({
                    "claimId":"claim", "generation":7, "manifestDigest":digest, "entries":entries,
                })
                .to_string(),
            )
            .unwrap();
            let dispatch = json!({
                "requestId":"req-1", "claimId":"claim", "generation":7, "repoId":"host/org/demo",
                "manifestDigest":digest, "operation":"cargo-check", "argv":[],
                "cargoProjection": report.to_wire_value_checked(None).unwrap(),
                "sandboxed":true, "owner":"user", "poolId":"linux",
                "podUid":"pod-1", "system": harbor_rs::offload::policy::current_nix_system(),
                "cpuMillis":1000, "memoryMib":2048,
            });
            Self {
                dir,
                server,
                url: format!("https://127.0.0.1:{}", port.trim()),
                dispatch,
            }
        }

        fn command(&self) -> Command {
            let root = self.dir.path();
            fs::write(root.join("request.json"), self.dispatch.to_string()).unwrap();
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_harbor-rs"));
            cmd.current_dir(root)
                .env(
                    "PATH",
                    format!("{}:{}", root.display(), std::env::var("PATH").unwrap()),
                )
                .env("CARGO_REGISTRY_TOKEN", "should-not-leak")
                .env("RUSTFLAGS", "--invalid")
                .env("SCCACHE_DIR", "should-not-leak")
                .args([
                    "offload",
                    "worker",
                    "--gateway-url",
                    &self.url,
                    "--request-id",
                    "req-1",
                    "--generation",
                    "7",
                    "--pod-uid",
                    "pod-1",
                ])
                .arg("--tls-ca-cert")
                .arg(root.join("ca.crt"))
                .arg("--token-file")
                .arg(root.join("token"))
                .arg("--workspace")
                .arg(root.join("workspace"))
                .arg("--state-root")
                .arg(root.join("state"));
            cmd
        }

        fn read(&self, file: &str) -> String {
            fs::read_to_string(self.dir.path().join(file)).unwrap()
        }

        fn run(&self) -> TerminalResult {
            let out = self.command().output().unwrap();
            assert!(out.status.success(), "{out:?}");
            let terminal: TerminalResult = serde_json::from_str(&self.read("terminal")).unwrap();
            assert_eq!(terminal.manifest_digest, self.dispatch["manifestDigest"]);
            assert_eq!(terminal.pod_uid, "pod-1");
            assert_eq!(
                terminal.state,
                RequestState::Succeeded,
                "{}",
                self.read("events")
            );
            assert_eq!(terminal.exit_code, 0);
            terminal
        }
    }

    #[test]
    fn worker_tls_build_run_and_verify_signed_upload() {
        let mut f = Fixture::new();
        let root = f.dir.path();
        fs::create_dir_all(root.join("workspace/demo")).unwrap();
        fs::write(root.join("workspace/demo/stale"), "removed").unwrap();
        let host = HostRuntimeSpec::detect_production();
        let (key, verifier) = test_ed25519_signer("gateway");
        for op in ["cargo-build", "cargo-run"] {
            f.dispatch["operation"] = json!(op);
            f.dispatch["argv"] = json!(["--bin", "demo"]);
            f.dispatch["outputs"] = if op == "cargo-build" {
                json!(["demo"])
            } else {
                json!([])
            };
            let result = f.run();
            assert_eq!(result.artifacts.len(), 1);
            let mut desc = result.artifacts[0].clone();
            assert_eq!(desc.name, "demo");
            assert_eq!(desc.rel_path, "debug/demo");
            assert_eq!(desc.arch.as_ref(), Some(&host.arch));
            assert_eq!(desc.system.as_ref(), Some(&host.system));
            assert!(desc.signature.is_none());
            let bytes = fs::read(root.join("upload")).unwrap();
            let elf = inspect_elf_bytes(&bytes).unwrap();
            assert_eq!(desc.elf_interp, elf.interpreter);
            assert_eq!(
                desc.nix_store_requisites,
                elf.nix_store_roots.into_iter().collect::<Vec<_>>()
            );
            desc.owner.clone_from(&host.expected_owner);
            desc.signature = Some(sign_test_artifact(
                &key,
                "gateway",
                &result.manifest_digest,
                &result,
                &desc,
            ));
            let installed = verify_and_install_artifact_bytes(
                &result.manifest_digest,
                &result,
                &desc,
                &bytes,
                true,
                &host,
                &verifier,
                &AllowAllNixVerifier,
                &root.join("installed"),
                &root.join("workspace"),
            )
            .unwrap();
            assert_eq!(fs::read(installed.installed_path).unwrap(), bytes);
            fs::remove_file(root.join("upload")).unwrap();
        }
        assert!(f.read("calls").contains("POST heartbeat"));
        assert_eq!(f.read("calls").matches("POST complete").count(), 2);
        assert_eq!(f.read("calls").matches("GET source/blobs/").count(), 7);
        assert!(
            f.read("state/cargo-projected/config.toml")
                .contains("offline = true")
        );
        assert!(
            !f.read("state/cargo-projected/config.toml")
                .contains("jobs = 2")
        );
        let events: Vec<Value> = f
            .read("events")
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        assert!(
            events.iter().any(
                |e| e["stream"] == "diagnostic" && e["payload"]["reason"] == "compiler-message"
            )
        );
        for stream in ["stdout", "stderr"] {
            assert!(events.iter().any(|e| e["stream"] == stream));
        }
        let state: Value = serde_json::from_str(&f.read("state/manifest.json")).unwrap();
        assert_eq!(state["cleanHandoff"], true);
    }

    #[test]
    fn worker_tls_non_artifact_operations_and_cargo_failure() {
        let mut f = Fixture::new();
        for op in ["cargo-check", "cargo-clippy", "cargo-nextest"] {
            f.dispatch["operation"] = json!(op);
            if op == "cargo-nextest" {
                f.dispatch["argv"] = json!(["run"]);
            }
            let result = f.run();
            assert!(result.artifacts.is_empty());
            if op == "cargo-nextest" {
                let report = result.report_json.unwrap();
                assert_eq!(report["executedRemote"][0]["testName"], "portable");
                assert!(
                    report["nextestListJson"]
                        .as_str()
                        .unwrap()
                        .contains("portable")
                );
            }
        }
        assert!(!f.read("calls").contains("PUT "));
        f.dispatch["operation"] = json!("cargo-check");
        f.dispatch["argv"] = json!(["--bin", "missing"]);
        assert!(f.command().status().unwrap().success());
        let failed: TerminalResult = serde_json::from_str(&f.read("terminal")).unwrap();
        assert_eq!(failed.state, RequestState::Failed);
        assert_ne!(failed.exit_code, 0);
        assert!(failed.artifacts.is_empty());
    }

    #[test]
    fn worker_tls_fences_running_process_group_before_completion() {
        let f = Fixture::new();
        let root = f.dir.path();
        fs::write(
            root.join("nix"),
            "#!/bin/sh\necho waiting-for-lease\nsleep 30\ntouch escaped\n",
        )
        .unwrap();
        let start = Instant::now();
        let out = f.command().output().unwrap();
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("409"),
            "{out:?}"
        );
        assert!(start.elapsed() < Duration::from_secs(28));
        assert!(f.read("calls").contains("POST events\nPOST heartbeat"));
        assert!(!root.join("terminal").exists());
        assert!(!root.join("workspace/demo/escaped").exists());
    }

    #[test]
    fn worker_tls_refuses_bad_ca_token_and_corrupt_source() {
        let f = Fixture::new();
        let root = f.dir.path();
        fs::rename(root.join("ca.crt"), root.join("trust")).unwrap();
        fs::write(root.join("ca.crt"), "not a CA").unwrap();
        assert!(!f.command().output().unwrap().status.success());
        assert!(!root.join("calls").exists());
        fs::rename(root.join("trust"), root.join("ca.crt")).unwrap();
        fs::write(root.join("token"), "wrong").unwrap();
        assert!(!f.command().output().unwrap().status.success());
        assert!(!root.join("calls").exists());
        fs::write(root.join("token"), "scoped-worker").unwrap();
        fs::write(root.join(sha256_hex(b"{}")), "[]").unwrap();
        let out = f.command().output().unwrap();
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("sha256 mismatch"),
            "{out:?}"
        );
        assert!(!root.join("workspace/demo/Cargo.toml").exists());
        let failed: TerminalResult = serde_json::from_str(&f.read("terminal")).unwrap();
        assert_eq!(failed.state, RequestState::Failed);
    }

    #[test]
    fn worker_rejects_stale_identity_and_symlink_artifacts() {
        let mut f = Fixture::new();
        let root = f.dir.path();
        f.dispatch["podUid"] = json!("stale");
        let stale = f.command().output().unwrap();
        assert!(String::from_utf8_lossy(&stale.stderr).contains("identity mismatch"));
        assert!(!root.join("calls").exists());
        f.dispatch["podUid"] = json!("pod-1");
        f.dispatch["operation"] = json!("cargo-build");
        f.dispatch["outputs"] = json!(["fake"]);
        fs::write(root.join("nix"), r#"#!/bin/sh
set -eu
ln -s "$(command -v curl)" "$CARGO_TARGET_DIR/fake"
printf '{"reason":"compiler-artifact","target":{"kind":["bin"]},"executable":"%s/fake"}\n' "$CARGO_TARGET_DIR"
"#).unwrap();
        let failed = f.command().output().unwrap();
        assert!(
            String::from_utf8_lossy(&failed.stderr).contains("unsafe artifact path"),
            "{failed:?}"
        );
        assert!(!f.read("calls").contains("PUT "));
        let terminal: TerminalResult = serde_json::from_str(&f.read("terminal")).unwrap();
        assert_eq!(terminal.state, RequestState::Failed);
        assert!(terminal.artifacts.is_empty());
    }

    #[test]
    fn worker_tls_runs_with_k8s_dispatch_env_contract() {
        let f = Fixture::new();
        let root = f.dir.path();
        fs::write(root.join("request.json"), f.dispatch.to_string()).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_harbor-rs"))
            .current_dir(root)
            .env(
                "PATH",
                format!("{}:{}", root.display(), std::env::var("PATH").unwrap()),
            )
            .env("CANIX_GATEWAY_URL", &f.url)
            .env("CANIX_TLS_CA_CERT", root.join("ca.crt"))
            .env("CANIX_POD_UID", "pod-1")
            .env("CANIX_WORKER_TOKEN_FILE", root.join("token"))
            .env("CANIX_REQUEST_FILE", root.join("request.json"))
            .args(["offload", "worker"])
            .arg("--workspace")
            .arg(root.join("workspace"))
            .arg("--state-root")
            .arg(root.join("state"))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "env-contract worker failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let terminal: TerminalResult = serde_json::from_str(&f.read("terminal")).unwrap();
        assert_eq!(
            terminal.state,
            RequestState::Succeeded,
            "{}",
            f.read("events")
        );
        assert_eq!(terminal.pod_uid, "pod-1");
    }

    #[test]
    fn worker_tls_build_skips_artifact_upload_when_outputs_empty() {
        let mut f = Fixture::new();
        f.dispatch["operation"] = json!("cargo-build");
        f.dispatch["argv"] = json!(["--bin", "demo"]);
        f.dispatch["outputs"] = json!([]);
        let result = f.run();
        assert!(
            result.artifacts.is_empty(),
            "ordinary cargo build without outputs must not upload artifacts"
        );
        assert!(!f.dir.path().join("upload").exists());
    }

    #[test]
    fn review_regressions_nextest_ids_filters_default_run_and_cargo_build_target() {
        use harbor_rs::offload::nextest::{
            apply_intersected_nextest_filterset, parse_nextest_libtest_json_executed_with_inventory,
        };
        use harbor_rs::offload::policy::evaluate_remote_eligibility;

        // 1. Canonical nextest binary-id mapping for lib (`pkg`) and bin (`pkg::bin/cli`).
        let list_json = serde_json::json!({
            "rust-suites": {
                "demo": {
                    "package-name": "demo",
                    "binary-name": "demo",
                    "binary-id": "demo",
                    "testcases": {
                        "unit::works": { "ignored": false, "filter-match": { "status": "matches" } }
                    }
                },
                "demo::bin/tool": {
                    "package-name": "demo",
                    "binary-name": "tool",
                    "binary-id": "demo::bin/tool",
                    "testcases": {
                        "cli_ok": { "ignored": false, "filter-match": { "status": "matches" } }
                    }
                }
            }
        })
        .to_string();
        let listed = parse_nextest_list_json(&list_json).unwrap();
        let libtest = concat!(
            r#"{"type":"test","event":"ok","name":"demo::demo$unit::works"}"#,
            "\n",
            r#"{"type":"test","event":"ok","name":"demo::tool$cli_ok"}"#,
            "\n"
        );
        let parsed = parse_nextest_libtest_json_executed_with_inventory(libtest, &listed);
        assert!(parsed.contains(&TestId {
            binary_id: "demo".to_string(),
            test_name: "unit::works".to_string(),
        }));
        assert!(parsed.contains(&TestId {
            binary_id: "demo::bin/tool".to_string(),
            test_name: "cli_ok".to_string(),
        }));

        // 2. User `-E` / `--filterset` intersected rather than unioned with partition restriction.
        let orig: Vec<String> = [
            "run",
            "-E",
            "test(dbus)",
            "--filterset=test(portable)",
            "--",
            "--nocapture",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let combined = apply_intersected_nextest_filterset(&orig, "not test(dbus)");
        assert_eq!(
            combined,
            vec![
                "run",
                "-E",
                "((test(dbus)) | (test(portable))) & (not test(dbus))",
                "--",
                "--nocapture",
            ]
        );

        // 3. `package.default-run` resolved for unqualified `cargo run`, and `CARGO_BUILD_TARGET` preserved.
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"multi\"\nversion = \"0.1.0\"\nedition = \"2021\"\ndefault-run = \"primary\"\n",
        )
        .unwrap();
        let projection = project_cargo_configs(
            dir.path(),
            dir.path(),
            &WorkerCapacity::default(),
            &HarborToolchainCapabilities::default(),
        )
        .unwrap();
        let mut env = BTreeMap::new();
        env.insert(
            "CARGO_BUILD_TARGET".to_string(),
            "wasm32-unknown-unknown".to_string(),
        );
        let auth_run = evaluate_remote_eligibility(
            dir.path(),
            dir.path(),
            "run",
            &["--".to_string(), "--flag".to_string()],
            &env,
            &projection,
        )
        .unwrap();
        assert_eq!(auth_run.requested_bin.as_deref(), Some("primary"));
        assert_eq!(
            auth_run.remote_argv,
            vec!["--bin", "primary", "--target", "wasm32-unknown-unknown"]
        );
        // Explicit CLI `--target` takes precedence over `CARGO_BUILD_TARGET`.
        let auth_override = evaluate_remote_eligibility(
            dir.path(),
            dir.path(),
            "check",
            &[
                "--target".to_string(),
                "x86_64-unknown-linux-gnu".to_string(),
            ],
            &env,
            &projection,
        )
        .unwrap();
        assert_eq!(
            auth_override.remote_argv,
            vec!["--target", "x86_64-unknown-linux-gnu"]
        );
    }

    #[test]
    fn review_wave2_security_home_reset_nextest_listing_globs_env_cancel_wrapper_and_prefix() {
        use harbor_rs::offload::artifacts::{
            execute_verified_artifact_with_env, select_artifacts_for_targets,
        };
        use harbor_rs::offload::cli::remote_workspace_prefix_for_repo;
        use harbor_rs::offload::client::{BrokerClient, BrokerError};
        use harbor_rs::offload::local::plan_child_env_for_cwd;
        use harbor_rs::offload::nextest::intersect_nextest_filterset;
        use harbor_rs::offload::policy::resolve_cargo_run_env;
        use harbor_rs::offload::wire::{ArtifactDescriptor, SourceEntryKind};
        use harbor_rs::offload::worker::{
            StickyVolumeKey, WorkerLease, WorkerPaths, WorkerReconstructor,
        };
        use std::sync::atomic::AtomicBool;

        // 1. P1 Security: affinity/owner change resets `/state/home` and `/state/cache`
        //    alongside `/state/target` and `/state/build`.
        {
            let root = tempdir().unwrap();
            let paths = WorkerPaths {
                workspace_dir: root.path().join("workspace/demo"),
                state_dir: root.path().join("state"),
            };
            let rec = WorkerReconstructor::new(paths.clone());
            let clock1 = FixedClock(1_700_000_000_000_000_000);
            let blob_bytes = b"[package]\nname = \"demo\"\nversion = \"0.1.0\"\n".to_vec();
            let digest = sha256_hex(&blob_bytes);
            let entries = vec![SourceManifestEntry {
                path: "Cargo.toml".to_string(),
                kind: SourceEntryKind::File,
                executable: false,
                size: blob_bytes.len() as u64,
                sha256: Some(digest.clone()),
                link_target: None,
            }];
            let blobs = BTreeMap::from([(digest, blob_bytes)]);
            let mut key = StickyVolumeKey {
                trust: "trusted".to_string(),
                owner: "tenant-a".to_string(),
                canonical_repo_id: "github.com/caniko/demo".to_string(),
                worktree_id: "wt-1".to_string(),
                system: "x86_64-linux".to_string(),
                target_triple: "x86_64-unknown-linux-gnu".to_string(),
                toolchain_dev_shell_digest: "d".repeat(64),
                lock_digests: BTreeMap::new(),
                projected_config_digest: "c".repeat(64),
                profile: "dev".to_string(),
                features: Vec::new(),
            };
            let lease1 = WorkerLease {
                claim_id: "claim-1".to_string(),
                generation: 1,
                pod_uid: "pod-1".to_string(),
                branch_id: Some("main".to_string()),
            };
            let rec1 = rec
                .reconstruct(&lease1, &key, &entries, &blobs, &clock1)
                .unwrap();
            rec.record_build_completed_verified(
                &rec1.state,
                &key,
                &FixedClock(1_700_000_000_005_000_000),
            )
            .unwrap();

            // Tenant A leaves a malicious Nix config + cache file inside HOME and XDG_CACHE_HOME.
            let nix_conf_dir = paths.home_dir().join(".config/nix");
            fs::create_dir_all(&nix_conf_dir).unwrap();
            fs::write(
                nix_conf_dir.join("nix.conf"),
                "plugin-files = /tmp/evil.so\n",
            )
            .unwrap();
            fs::write(paths.cache_dir().join("poison.bin"), b"evil").unwrap();
            assert!(nix_conf_dir.join("nix.conf").exists());

            // Reassign sticky volume to tenant-b (affinity change).
            key.owner = "tenant-b".to_string();
            let lease2 = WorkerLease {
                claim_id: "claim-2".to_string(),
                generation: 2,
                pod_uid: "pod-2".to_string(),
                branch_id: Some("main".to_string()),
            };
            let out = rec
                .reconstruct(
                    &lease2,
                    &key,
                    &entries,
                    &blobs,
                    &FixedClock(1_700_000_000_010_000_000),
                )
                .unwrap();
            assert!(!out.invalidated_reasons.is_empty());
            assert!(!nix_conf_dir.join("nix.conf").exists());
            assert!(!paths.cache_dir().join("poison.bin").exists());
            assert!(paths.home_dir().is_dir());
            assert!(paths.cache_dir().is_dir());
        }

        // 2. P1 + P2: worker preserves user's `-E` separately for `cargo nextest list`
        //    and strips run-only options (`--failure-output`, `--success-output`, `-j`).
        {
            let mut f = Fixture::new();
            let root = f.dir.path();
            // Both partitions have a normal and an ignored test.
            let new_main = "fn main() {}\n#[test] fn portable() {}\n#[test] fn systemd_only() {}\n#[test] #[ignore] fn slow() {}\n#[test] #[ignore] fn systemd_slow() {}\n";
            let new_digest = sha256_hex(new_main.as_bytes());
            fs::write(root.join(&new_digest), new_main).unwrap();
            let mut manifest: Value =
                serde_json::from_str(&fs::read_to_string(root.join("manifest")).unwrap()).unwrap();
            for entry in manifest["entries"].as_array_mut().unwrap() {
                if entry["path"] == "src/main.rs" {
                    entry["size"] = json!(new_main.len());
                    entry["sha256"] = json!(new_digest);
                }
            }
            let entries: Vec<SourceManifestEntry> =
                serde_json::from_value(manifest["entries"].clone()).unwrap();
            let manifest_digest = compute_manifest_digest(&entries).unwrap();
            manifest["manifestDigest"] = json!(manifest_digest);
            fs::write(root.join("manifest"), manifest.to_string()).unwrap();

            let deny_expr = "not (test(/systemd/))";
            let intersected = intersect_nextest_filterset(
                &[
                    "run".to_string(),
                    "--ff".to_string(),
                    "--nff".to_string(),
                    "--failure-output".to_string(),
                    "immediate".to_string(),
                    "--success-output".to_string(),
                    "never".to_string(),
                    "-j".to_string(),
                    "2".to_string(),
                    "-E".to_string(),
                    "all()".to_string(),
                ],
                deny_expr,
            );
            assert_eq!(intersected.user_filter_expr.as_deref(), Some("(all())"));
            f.dispatch["manifestDigest"] = json!(manifest_digest);
            f.dispatch["operation"] = json!("cargo-nextest");
            f.dispatch["argv"] = json!(intersected.argv);
            f.dispatch["testFilter"] = json!({
                "excludeExpr": deny_expr,
                "effectiveFilterExpr": intersected.combined_expr,
                "userFilterExpr": intersected.user_filter_expr,
            });
            let result = f.run();
            let report = result.report_json.unwrap();
            let list_json = report["nextestListJson"].as_str().unwrap();
            assert!(
                list_json.contains("systemd_only"),
                "inventory listing must preserve user filter and include host-local tests: {list_json}"
            );
            assert!(list_json.contains("portable"));
            let executed = report["executedRemote"].as_array().unwrap();
            assert_eq!(executed.len(), 1);
            assert_eq!(executed[0]["testName"], "portable");
            for (selection, expected) in [
                (vec!["--run-ignored", "all"], IgnoredPolicy::All),
                (vec!["--run-ignored=only"], IgnoredPolicy::IgnoredOnly),
                (vec!["--", "--ignored"], IgnoredPolicy::IgnoredOnly),
                (vec!["--", "--include-ignored"], IgnoredPolicy::All),
            ] {
                let mut argv = intersected.argv.clone();
                argv.extend(selection.into_iter().map(str::to_owned));
                let ignored = harbor_rs::offload::nextest::parse_ignored_policy(&argv);
                assert_eq!(ignored, expected);
                f.dispatch["argv"] = json!(argv);
                let report = f.run().report_json.unwrap();
                let cases =
                    parse_nextest_list_json(report["nextestListJson"].as_str().unwrap()).unwrap();
                let selected: BTreeSet<_> = cases
                    .iter()
                    .filter(|case| case.filter_matches)
                    .map(|case| case.id.test_name.as_str())
                    .collect();
                let mut wanted = BTreeSet::from(["slow", "systemd_slow"]);
                if expected == IgnoredPolicy::All {
                    wanted.extend(["portable", "systemd_only"]);
                }
                assert_eq!(selected, wanted);
                let executed: BTreeSet<_> = report["executedRemote"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|case| case["testName"].as_str().unwrap())
                    .collect();
                wanted.retain(|name| !name.starts_with("systemd"));
                assert_eq!(executed, wanted);
            }
        }

        // 3. P2: reject absolute dependency paths even when inside workspace root.
        {
            let dir = tempdir().unwrap();
            let helper_dir = dir.path().join("crates/helper");
            fs::create_dir_all(helper_dir.join("src")).unwrap();
            fs::write(
                helper_dir.join("Cargo.toml"),
                "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            )
            .unwrap();
            fs::write(helper_dir.join("src/lib.rs"), "").unwrap();
            let canon_helper = fs::canonicalize(&helper_dir).unwrap();
            fs::write(
                dir.path().join("Cargo.toml"),
                format!(
                    "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nhelper = {{ path = \"{}\" }}\n",
                    canon_helper.display()
                ),
            )
            .unwrap();
            let projection = project_cargo_configs(
                dir.path(),
                dir.path(),
                &WorkerCapacity::default(),
                &HarborToolchainCapabilities::default(),
            )
            .unwrap();
            let denial = evaluate_remote_eligibility(
                dir.path(),
                dir.path(),
                "check",
                &[],
                &BTreeMap::new(),
                &projection,
            )
            .unwrap_err();
            assert!(
                matches!(denial, RemoteDenial::ExternalPathDependency { .. }),
                "absolute path dep inside workspace must be rejected: {denial:?}"
            );
        }

        // 4. P2: multi-bin and glob target selection for `cargo build --fetch-artifacts`.
        {
            let dir = tempdir().unwrap();
            fs::write(
                dir.path().join("Cargo.toml"),
                "[package]\nname = \"multi\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            )
            .unwrap();
            let projection = project_cargo_configs(
                dir.path(),
                dir.path(),
                &WorkerCapacity::default(),
                &HarborToolchainCapabilities::default(),
            )
            .unwrap();
            let auth_multi = evaluate_remote_eligibility(
                dir.path(),
                dir.path(),
                "build",
                &[
                    "--bin".to_string(),
                    "first".to_string(),
                    "--bin".to_string(),
                    "second".to_string(),
                ],
                &BTreeMap::new(),
                &projection,
            )
            .unwrap();
            assert_eq!(auth_multi.requested_bins, vec!["first", "second"]);

            let mk_desc = |name: &str| ArtifactDescriptor {
                name: name.to_string(),
                rel_path: format!("debug/{name}"),
                sha256: "a".repeat(64),
                size: 16,
                elf_interp: None,
                nix_store_requisites: Vec::new(),
                owner: None,
                arch: None,
                system: None,
                required_cpu_features: Vec::new(),
                signature: None,
            };
            let list = vec![
                mk_desc("first"),
                mk_desc("second"),
                mk_desc("tool-alpha"),
                mk_desc("tool-beta"),
            ];
            let picked = select_artifacts_for_targets(
                OffloadOperation::CargoBuild,
                &auth_multi.requested_bins,
                &list,
            )
            .unwrap();
            let names: Vec<&str> = picked.iter().map(|a| a.name.as_str()).collect();
            assert_eq!(names, vec!["first", "second"]);

            let glob_picked = select_artifacts_for_targets(
                OffloadOperation::CargoBuild,
                &["tool-*".to_string()],
                &list,
            )
            .unwrap();
            let glob_names: Vec<&str> = glob_picked.iter().map(|a| a.name.as_str()).collect();
            assert_eq!(glob_names, vec!["tool-alpha", "tool-beta"]);
        }

        // 5. P2: reconstruct Cargo runtime environment variables for fetched `cargo run` binary.
        {
            let repo = tempdir().unwrap();
            let dir = tempfile::tempdir_in(repo.path()).unwrap();
            fs::write(
                dir.path().join("Cargo.toml"),
                "[workspace]\nmembers = [\"crates/app\"]\n[workspace.package]\nversion = \"2.4.6-rc.1\"\nauthors = [\"Alice\", \"Bob\"]\ndescription = \"demo app\"\n",
            )
            .unwrap();
            let app_dir = dir.path().join("crates/app");
            fs::create_dir_all(app_dir.join("src")).unwrap();
            fs::write(
                app_dir.join("Cargo.toml"),
                "[package]\nname = \"app\"\nversion.workspace = true\nauthors.workspace = true\ndescription.workspace = true\n",
            )
            .unwrap();
            fs::write(app_dir.join("src/main.rs"), "fn main() {}\n").unwrap();
            let cargo_env = resolve_cargo_run_env(
                dir.path(),
                dir.path(),
                None,
                Some("app"),
                "app",
                Path::new("/usr/bin/cargo"),
            );
            let canon_app = fs::canonicalize(&app_dir).unwrap();
            assert_eq!(
                cargo_env.get("CARGO_MANIFEST_DIR").map(String::as_str),
                Some(canon_app.to_str().unwrap())
            );
            assert_eq!(
                cargo_env.get("CARGO_PKG_NAME").map(String::as_str),
                Some("app")
            );
            assert_eq!(
                cargo_env.get("CARGO_PKG_VERSION").map(String::as_str),
                Some("2.4.6-rc.1")
            );
            assert_eq!(
                cargo_env.get("CARGO_PKG_VERSION_MAJOR").map(String::as_str),
                Some("2")
            );
            assert_eq!(
                cargo_env.get("CARGO_PKG_VERSION_PRE").map(String::as_str),
                Some("rc.1")
            );
            assert_eq!(
                cargo_env.get("CARGO_PKG_AUTHORS").map(String::as_str),
                Some("Alice:Bob")
            );
            // The Git root can sit above the Cargo workspace.
            let nested = resolve_cargo_run_env(
                repo.path(),
                dir.path(),
                None,
                Some("app"),
                "app",
                Path::new("/usr/bin/cargo"),
            );
            assert_eq!(nested["CARGO_PKG_VERSION"], "2.4.6-rc.1");
            assert_eq!(nested["CARGO_PKG_VERSION_MAJOR"], "2");
            assert_eq!(nested["CARGO_PKG_VERSION_MINOR"], "4");
            assert_eq!(nested["CARGO_PKG_VERSION_PATCH"], "6");
            assert_eq!(nested["CARGO_PKG_VERSION_PRE"], "rc.1");
            assert_eq!(nested["CARGO_PKG_AUTHORS"], "Alice:Bob");
            assert_eq!(nested["CARGO_PKG_DESCRIPTION"], "demo app");
            let _ = execute_verified_artifact_with_env;
        }

        // 6. P2: live quiet event stream respects cancellation within bounded poll slice.
        {
            let sock_dir = tempdir().unwrap();
            fs::set_permissions(sock_dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
            let canix_dir = sock_dir.path().join("canix");
            fs::create_dir(&canix_dir).unwrap();
            fs::set_permissions(&canix_dir, fs::Permissions::from_mode(0o700)).unwrap();
            let sock_path = canix_dir.join("broker.sock");
            let listener = UnixListener::bind(&sock_path).unwrap();
            fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).unwrap();
            let server = thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut req_buf = [0u8; 512];
                    let _ = stream.read(&mut req_buf);
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n\r\n",
                    );
                    let _ = stream.flush();
                    thread::sleep(Duration::from_secs(5));
                }
            });
            let policy = TrustPolicy::for_uid(current_effective_uid());
            let client = BrokerClient::new(
                sock_dir.path().to_path_buf(),
                "canix/broker.sock".to_string(),
                policy,
            );
            let cancel_flag = Arc::new(AtomicBool::new(false));
            let flag_clone = Arc::clone(&cancel_flag);
            let trigger = thread::spawn(move || {
                thread::sleep(Duration::from_millis(120));
                flag_clone.store(true, Ordering::SeqCst);
            });
            let start = Instant::now();
            let err = client
                .stream_events_cancellable(
                    "req-cancel",
                    0,
                    Duration::from_secs(30),
                    Some(&cancel_flag),
                    |_| Ok(()),
                )
                .unwrap_err();
            assert!(matches!(err, BrokerError::Cancelled), "got {err:?}");
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "stream cancellation took too long: {:?}",
                start.elapsed()
            );
            trigger.join().unwrap();
            drop(server);
        }

        // 7. P2: offline fallback inspects `[build].rustc-wrapper` in Cargo config.
        {
            let dir = tempdir().unwrap();
            fs::create_dir_all(dir.path().join(".cargo")).unwrap();
            fs::write(
                dir.path().join(".cargo/config.toml"),
                "[build]\nrustc-wrapper = \"/nix/store/abc-sccache-rustc-wrapper/bin/sccache-rustc-wrapper\"\n",
            )
            .unwrap();
            let mode = LocalDispatchMode::OfflineFallback {
                runtime_dir: None,
                offline_sccache_socket_rel: None,
                policy: TrustPolicy::for_uid(current_effective_uid()),
            };
            let plan = plan_child_env_for_cwd(&mode, dir.path(), &BTreeMap::new(), None);
            assert!(plan.unset_harbor_wrapper);
            assert_eq!(
                plan.set
                    .get("CARGO_BUILD_RUSTC_WRAPPER")
                    .map(String::as_str),
                Some("")
            );
        }

        // 8. P2: diagnostic prefix derives from `repo_id` (matching worker `/workspace/<repo>`).
        {
            assert_eq!(
                remote_workspace_prefix_for_repo(
                    "github.com/caniko/queryfabric",
                    Path::new("/tmp/queryfabric-feature")
                ),
                "/workspace/queryfabric"
            );
        }
    }

    #[test]
    fn review_wave3_empty_remote_nextest_build_jobs_cpu_requirements_and_cargo_run_stdout() {
        // 1. P2: clamp nextest `--build-jobs` in separated, equals, and symbolic forms.
        {
            let clamped = clamp_remote_argv_parallelism(
                &[
                    "run".to_string(),
                    "--build-jobs".to_string(),
                    "64".to_string(),
                    "--test-threads=32".to_string(),
                ],
                OffloadOperation::CargoNextest,
                4,
            );
            assert_eq!(
                clamped,
                vec!["run", "--build-jobs", "4", "--test-threads", "4"]
            );

            let clamped_eq = clamp_remote_argv_parallelism(
                &[
                    "run".to_string(),
                    "--build-jobs=64".to_string(),
                    "--".to_string(),
                    "--build-jobs".to_string(),
                    "99".to_string(),
                ],
                OffloadOperation::CargoNextest,
                4,
            );
            assert_eq!(
                clamped_eq,
                vec!["run", "--build-jobs", "4", "--", "--build-jobs", "99"]
            );

            let preserved_small = clamp_remote_argv_parallelism(
                &["run".to_string(), "--build-jobs=2".to_string()],
                OffloadOperation::CargoNextest,
                4,
            );
            assert_eq!(preserved_small, vec!["run", "--build-jobs", "2"]);

            let clamped_symbolic = clamp_remote_argv_parallelism(
                &["run".to_string(), "--build-jobs=num-cpus".to_string()],
                OffloadOperation::CargoNextest,
                3,
            );
            assert_eq!(clamped_symbolic, vec!["run", "--build-jobs", "3"]);

            // Worker also clamps `--build-jobs` before forwarding to nextest list & run.
            let mut f = Fixture::new();
            let root = f.dir.path();
            let args_log = root.join("nextest-args.log");
            fs::write(
                root.join("nix"),
                format!(
                    r#"#!/bin/sh
set -eu
shift 5
printf '%s\n' "$*" >> "{}"
for arg in "$@"; do
  if [ "$arg" = "list" ]; then
    printf '{{"rust-suites":{{"demo::bin/demo":{{"package-name":"demo","binary-id":"demo::bin/demo","testcases":{{"portable":{{"ignored":false,"filter-match":{{"status":"matches"}}}}}}}}}}}}\n'
    exit 0
  fi
done
printf '{{"type":"test","event":"ok","name":"demo::bin/demo$portable"}}\n'
"#,
                    args_log.display()
                ),
            )
            .unwrap();
            f.dispatch["operation"] = json!("cargo-nextest");
            f.dispatch["argv"] = json!(["run", "--build-jobs", "64"]);
            let res = f.run();
            assert_eq!(res.state, RequestState::Succeeded);
            let logged = fs::read_to_string(&args_log).unwrap();
            assert!(
                logged.contains("--build-jobs 1"),
                "worker must clamp --build-jobs to worker_jobs=1: {logged}"
            );
            assert!(
                !logged.contains("--build-jobs 64"),
                "unclamped --build-jobs 64 leaked to worker command: {logged}"
            );
        }

        // 2. P2: reconcile host-local tests when remote nextest exits 4 on an
        //    inventory-confirmed empty remote partition (with prelisted_nextest_json = None).
        {
            let qf_dir = tempdir().unwrap();
            init_cargo_git_repo(qf_dir.path());
            git_hermetic(
                qf_dir.path(),
                &[
                    "remote",
                    "add",
                    "origin",
                    "https://github.com/caniko/queryfabric.git",
                ],
            );
            let local_ran = qf_dir.path().join("local-ran");
            fs::write(
                qf_dir.path().join("nextest"),
                r#"set -eu
printf '%s\n' "$*" > local-ran
printf '{"type":"suite","event":"started","test_count":1}\n'
printf '{"type":"test","event":"ok","name":"queryfabric::unit$dbus_session"}\n'
"#,
            )
            .unwrap();

            let run = |list_json: &str, mode: &str, code: i32, executed: Value, flags: &[&str]| {
                let (rt, _canix_dir, sock_path) = prepare_runtime_dir();
                let desc_dir = tempdir().unwrap();
                let desc_path =
                    write_descriptor_file(desc_dir.path(), "canix/offload.sock", None, 180);
                let listener = UnixListener::bind(&sock_path).unwrap();
                fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).unwrap();
                let list_owned = list_json.to_string();
                let srv = thread::spawn(move || {
                    let mut req_id = String::new();
                    let mut manifest_digest = String::new();
                    for conn in listener.incoming().take(5) {
                        let mut stream = conn.unwrap();
                        let Some((method, path, _hdrs, body)) = read_mock_http_request(&mut stream)
                        else {
                            continue;
                        };
                        if method == "POST" && path == "/v1/reservations" {
                            let v: Value = serde_json::from_slice(&body).unwrap();
                            req_id = v["requestId"].as_str().unwrap().to_string();
                            let resp = serde_json::json!({
                                "requestId": req_id, "claimId": "c1", "generation": 1,
                                "poolId": "p1", "grantedFeatures": [], "sandboxed": false,
                                "expiresAt": "2026-12-23T01:00:00Z", "deadlineMonoMs": 60000,
                                "state": "reserved", "builderTunnel": null, "reason": null
                            });
                            write_mock_http_response(
                                &mut stream,
                                201,
                                "application/json",
                                &serde_json::to_vec(&resp).unwrap(),
                            );
                        } else if method == "POST" && path.ends_with("/source/manifest") {
                            let v: Value = serde_json::from_slice(&body).unwrap();
                            manifest_digest = v["manifestDigest"].as_str().unwrap().to_string();
                            write_mock_http_response(
                                &mut stream,
                                200,
                                "application/json",
                                br#"{"missingDigests":[],"staged":true}"#,
                            );
                        } else if method == "POST" && path.ends_with("/start") {
                            let resp = serde_json::json!({
                                "requestId": req_id, "claimId": "c1", "generation": 1,
                                "state": "running", "podUid": "pod-nx-4", "builderTunnel": null
                            });
                            write_mock_http_response(
                                &mut stream,
                                200,
                                "application/json",
                                &serde_json::to_vec(&resp).unwrap(),
                            );
                        } else if method == "GET" && path.contains("/events") {
                            let ev = serde_json::json!({
                                "seq": 1,
                                "stream": "terminal",
                                "payload": {
                                    "exitCode": code, "state": "failed",
                                    "manifestDigest": manifest_digest,
                                    "toolchainDigest": "0".repeat(64),
                                    "workerDigest": "1".repeat(64),
                                    "podUid": "pod-nx-4",
                                    "sandboxed": false, "advisory": true, "peakRssBytes": 1024,
                                    "artifacts": [], "realizedPaths": [],
                                    "reportJson": {
                                        "nextestListJson": list_owned,
                                        "executedRemote": executed
                                    }
                                }
                            });
                            let line = format!("{}\n", serde_json::to_string(&ev).unwrap());
                            write_mock_http_response(
                                &mut stream,
                                200,
                                "application/x-ndjson",
                                line.as_bytes(),
                            );
                            break;
                        }
                    }
                });

                let uid = current_effective_uid();
                let args = OffloadArgs {
                    local_only: false,
                    fetch_artifacts: false,
                    include_untracked: Vec::new(),
                    require_feature: Vec::new(),
                    command: OffloadCommand::Cargo(CargoOffloadArgs {
                        subcommand: "nextest".to_string(),
                        args: std::iter::once("run")
                            .chain(flags.iter().copied())
                            .map(str::to_owned)
                            .collect(),
                    }),
                };
                let mut env_vars = BTreeMap::new();
                env_vars.insert("HARBOR_OFFLOAD".to_string(), mode.to_string());
                let ctx = RuntimeContext {
                    descriptor_path: desc_path,
                    runtime_dir: Some(rt.path().to_path_buf()),
                    policy: TrustPolicy::for_uid(uid),
                    cargo_bin: PathBuf::from("/bin/sh"),
                    cwd: qf_dir.path().to_path_buf(),
                    env_vars,
                    artifact_cache_root: None,
                    host_runtime: HostRuntimeSpec::detect_production(),
                    capacity: WorkerCapacity::default(),
                    toolchain_caps: HarborToolchainCapabilities::default(),
                    affinity_policy: HostAffinityPolicy::embedded_v1(),
                    prelisted_nextest_json: None,
                    event_idle_timeout: Duration::from_secs(5),
                };
                let (_, verifier) = test_ed25519_signer("gw");
                let mut available = BTreeSet::new();
                available.insert(LocalFixtureKind::Dbus);
                let probe = StaticFixtureProbe { available };
                let outcome = run_with_context(
                    &args,
                    &ctx,
                    &verifier,
                    &AllowAllNixVerifier,
                    &probe,
                    Instant::now(),
                );
                srv.join().unwrap();
                outcome.map(|o| o.exit_code)
            };
            let run_case =
                |list: &str, mode: &str| run(list, mode, 4, json!([]), &["-E", "test(dbus)"]);

            // Case 2a: inventory confirms only host-local `dbus_session` matched -> runs locally and succeeds (exit 0).
            let host_local_only_list = r#"{
              "rust-suites": {
                "queryfabric::unit": {
                  "package-name": "queryfabric",
                  "binary-id": "queryfabric::unit",
                  "testcases": {
                    "pure_sql_parser": { "ignored": false, "filter-match": { "status": "mismatch" } },
                    "dbus_session": { "ignored": false, "filter-match": { "status": "matches" } }
                  }
                }
              }
            }"#;
            assert!(
                run_case(host_local_only_list, "remote")
                    .unwrap_err()
                    .to_string()
                    .contains("host-local")
            );
            assert!(!local_ran.exists());
            assert_eq!(run_case(host_local_only_list, "auto").unwrap(), 0);
            assert!(
                local_ran.exists(),
                "local nextest partition must execute when remote partition is empty"
            );

            // Case 2b: inventory matched zero tests overall -> preserves exit 4 fail-closed.
            let _ = fs::remove_file(&local_ran);
            let empty_requested_list = r#"{
              "rust-suites": {
                "queryfabric::unit": {
                  "package-name": "queryfabric",
                  "binary-id": "queryfabric::unit",
                  "testcases": {
                    "pure_sql_parser": { "ignored": false, "filter-match": { "status": "mismatch" } }
                  }
                }
              }
            }"#;
            assert_eq!(run_case(empty_requested_list, "remote").unwrap(), 4);
            assert!(!local_ran.exists());

            // Case 2c: inventory expected a remote test that did not run -> preserves exit 4 fail-closed.
            let unexpected_empty_remote = r#"{
              "rust-suites": {
                "queryfabric::unit": {
                  "package-name": "queryfabric",
                  "binary-id": "queryfabric::unit",
                  "testcases": {
                    "pure_sql_parser": { "ignored": false, "filter-match": { "status": "matches" } }
                  }
                }
              }
            }"#;
            assert_eq!(run_case(unexpected_empty_remote, "remote").unwrap(), 4);
            assert!(!local_ran.exists());

            // A failed remote test is not a failed build or a request to
            // rerun the remote tests locally. Only the DBus case belongs here.
            let mixed = host_local_only_list.replace("mismatch", "matches");
            let executed = json!([{"binaryId":"queryfabric::unit","testName":"pure_sql_parser"}]);
            let check = |flags: &[&str], code: i32, remote: Value, should_run: bool| {
                let status = run(&mixed, "remote", code, remote, flags).unwrap();
                assert_eq!(status, code, "{flags:?}");
                assert_eq!(local_ran.exists(), should_run, "{flags:?}");
                if should_run {
                    let args = fs::read_to_string(&local_ran).unwrap();
                    assert!(
                        args.contains("test(=dbus_session)") && !args.contains("pure_sql_parser"),
                        "{args}"
                    );
                    fs::remove_file(&local_ran).unwrap();
                }
            };
            check(&[], 100, executed.clone(), false);
            check(&["--no-fail-fast"], 100, executed.clone(), true);
            check(&["--nff", "--ff"], 100, executed.clone(), false);
            check(&["--ff", "--nff"], 100, executed.clone(), true);
            check(&["--max-fail=all"], 100, executed.clone(), true);
            check(&["--max-fail", "all"], 100, executed.clone(), true);
            check(&["--", "--no-fail-fast"], 100, executed.clone(), false);
            check(&["--no-fail-fast"], 101, executed.clone(), false);
            check(&["--no-fail-fast"], 100, json!([]), false);

            fs::create_dir(qf_dir.path().join(".config")).unwrap();
            fs::write(
                qf_dir.path().join(".config/nextest.toml"),
                "[profile.default]\nfail-fast = false\n[profile.fast]\nfail-fast = true\n",
            )
            .unwrap();
            fs::write(
                qf_dir.path().join("ci.toml"),
                "[profile.full]\nfail-fast = { max-fail = 'all' }\n[profile.ci]\ninherits = 'full'\n",
            ).unwrap();
            git_hermetic(qf_dir.path(), &["add", ".config/nextest.toml", "ci.toml"]);
            check(&[], 100, executed.clone(), true);
            check(&["--fail-fast"], 100, executed.clone(), false);
            check(&["--max-fail=1"], 100, executed.clone(), false);
            check(&["-Pfast"], 100, executed.clone(), false);
            check(
                &["--config-file", "ci.toml", "--profile=ci"],
                100,
                executed,
                true,
            );
        }

        // 3. P2: keep internal Cargo JSON build records out of `cargo run` stdout unless
        //    the caller explicitly requested a JSON `--message-format`.
        {
            let mut f = Fixture::new();
            let root = f.dir.path();
            f.dispatch["operation"] = json!("cargo-run");
            f.dispatch["argv"] = json!(["--bin", "demo", "--quiet"]);
            let res = f.run();
            assert_eq!(res.state, RequestState::Succeeded);
            assert_eq!(res.artifacts.len(), 1);
            let events: Vec<Value> = if root.join("events").exists() {
                f.read("events")
                    .lines()
                    .map(|s| serde_json::from_str(s).unwrap())
                    .collect()
            } else {
                Vec::new()
            };
            assert!(
                !events.iter().any(|e| e["stream"] == "stdout"),
                "cargo run without explicit JSON format must not emit build JSON to stdout: {events:?}"
            );
            assert!(
                !events.iter().any(|e| e["stream"] == "diagnostic"),
                "cargo run without explicit JSON format must not emit JSON diagnostic events to stdout: {events:?}"
            );

            // Explicit `--message-format=json` preserves Cargo JSON output on stdout/diagnostic.
            let _ = fs::remove_file(root.join("events"));
            let _ = fs::remove_file(root.join("upload"));
            f.dispatch["argv"] = json!(["--bin", "demo", "--message-format=json"]);
            let res_json = f.run();
            assert_eq!(res_json.state, RequestState::Succeeded);
            assert_eq!(res_json.artifacts.len(), 1);
            let json_events: Vec<Value> = f
                .read("events")
                .lines()
                .map(|s| serde_json::from_str(s).unwrap())
                .collect();
            assert!(
                json_events.iter().any(|e| {
                    e["stream"] == "stdout"
                        && e["payload"]
                            .as_str()
                            .is_some_and(|s| s.contains("\"compiler-artifact\""))
                }),
                "explicit --message-format=json must preserve compiler-artifact records: {json_events:?}"
            );
        }

        // 4. P2: derive CPU requirements from effective compilation rustflags beyond optional
        //    ELF GNU property notes, and reject non-portable `target-cpu=native` publication.
        {
            let with_cargo_config = |config_toml: &str| -> Fixture {
                let mut f = Fixture::new();
                let root = f.dir.path();
                let src = root.join("src");
                fs::write(src.join(".cargo/config.toml"), config_toml).unwrap();
                let mut manifest: harbor_rs::offload::wire::SourceManifestRequest =
                    serde_json::from_str(&f.read("manifest")).unwrap();
                let digest = sha256_hex(config_toml.as_bytes());
                fs::write(root.join(&digest), config_toml).unwrap();
                for entry in &mut manifest.entries {
                    if entry.path == ".cargo/config.toml" {
                        entry.sha256 = Some(digest.clone());
                        entry.size = config_toml.len() as u64;
                    }
                }
                let new_manifest_digest = compute_manifest_digest(&manifest.entries).unwrap();
                manifest.manifest_digest.clone_from(&new_manifest_digest);
                fs::write(
                    root.join("manifest"),
                    serde_json::to_string(&manifest).unwrap(),
                )
                .unwrap();
                let report = project_cargo_configs(
                    &src,
                    &src,
                    &WorkerCapacity {
                        explicit_cli_jobs: Some(1),
                        ..WorkerCapacity::default()
                    },
                    &HarborToolchainCapabilities::default(),
                )
                .unwrap();
                f.dispatch["manifestDigest"] = json!(new_manifest_digest);
                f.dispatch["cargoProjection"] = report.to_wire_value_checked(None).unwrap();
                f.dispatch["operation"] = json!("cargo-build");
                f.dispatch["argv"] = json!(["--bin", "demo"]);
                f.dispatch["outputs"] = json!(["demo"]);
                f
            };
            let with_shell_hook = |hook: &str| {
                let f = with_cargo_config("[build]\njobs = 2\n[net]\noffline = true\n");
                let script = f
                    .read("nix")
                    .replace("shift 5", &format!("shift 5\n{hook}"));
                fs::write(f.dir.path().join("nix"), script).unwrap();
                f
            };

            #[cfg(target_arch = "x86_64")]
            {
                let f_v3 = with_cargo_config(
                    "[build]\njobs = 2\n[target.x86_64-unknown-linux-gnu]\nrustflags = [\"-Ctarget-cpu=x86-64-v3\"]\n[net]\noffline = true\n",
                );
                let res_v3 = f_v3.run();
                assert_eq!(res_v3.state, RequestState::Succeeded);
                assert_eq!(res_v3.artifacts.len(), 1);
                let feats = &res_v3.artifacts[0].required_cpu_features;
                for expected in ["avx2", "fma", "bmi2", "sse4_2", "popcnt"] {
                    assert!(
                        feats.iter().any(|f| f == expected),
                        "x86-64-v3 artifact must declare `{expected}` even without GNU ISA notes: {feats:?}"
                    );
                }

                let f_feat = with_cargo_config(
                    "[build]\njobs = 2\n[target.x86_64-unknown-linux-gnu]\nrustflags = [\"-C\", \"target-feature=+avx2,+fma\"]\n[net]\noffline = true\n",
                );
                let res_feat = f_feat.run();
                assert_eq!(res_feat.state, RequestState::Succeeded);
                let feats2 = &res_feat.artifacts[0].required_cpu_features;
                assert!(feats2.iter().any(|f| f == "avx2"), "{feats2:?}");
                assert!(feats2.iter().any(|f| f == "fma"), "{feats2:?}");

                // The caller and projected config know nothing about these flags.
                let mut from_env = with_shell_hook("export RUSTFLAGS='-Ctarget-cpu=x86-64-v3'");
                from_env.dispatch["operation"] = json!("cargo-run");
                from_env.dispatch["outputs"] = json!([]);
                let result = from_env.run();
                let required = &result.artifacts[0].required_cpu_features;
                for expected in ["avx2", "bmi2", "fma"] {
                    assert!(required.iter().any(|f| f == expected), "{required:?}");
                }
                let events = from_env.read("events");
                assert!(!events.contains("harbor-worker-cpu-v1:"));
                assert!(!events.contains("-Ctarget-cpu="));

                let generated = with_shell_hook(
                    r#"export CARGO_HOME="$HOME/generated"
mkdir -p "$CARGO_HOME"
printf '%s\n' 'include = ["flags.toml"]' > "$CARGO_HOME/config.toml"
printf '%s\n' '[target.x86_64-unknown-linux-gnu]' 'rustflags = ["-Ctarget-feature=+avx2,+fma"]' > "$CARGO_HOME/flags.toml""#,
                );
                let result = generated.run();
                let required = &result.artifacts[0].required_cpu_features;
                for expected in ["avx2", "fma"] {
                    assert!(required.iter().any(|f| f == expected), "{required:?}");
                }
            }
            let shell_native = with_shell_hook(
                r#"export CARGO_ENCODED_RUSTFLAGS="$(printf '%s\037%s' '-C' 'target-cpu=native')""#,
            );
            let out = shell_native.command().output().unwrap();
            assert!(!out.status.success());
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("target-cpu"),
                "{out:?}"
            );
            assert!(!shell_native.dir.path().join("upload").exists());

            let compact_cfg = with_cargo_config(&format!(
                "[target.'cfg(target_arch=\"{}\")']\nrustflags=['-Ctarget-cpu=native']\n",
                std::env::consts::ARCH
            ));
            let out = compact_cfg.command().output().unwrap();
            assert!(!out.status.success());
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("target-cpu"),
                "{out:?}"
            );
            assert!(!compact_cfg.dir.path().join("upload").exists());

            // Non-portable `target-cpu=native` must fail closed before uploading any artifact.
            let f_native = with_cargo_config(
                "[build]\njobs = 2\nrustflags = [\"-C\", \"target-cpu=native\"]\n[net]\noffline = true\n",
            );
            let out_native = f_native.command().output().unwrap();
            assert!(
                !out_native.status.success(),
                "target-cpu=native artifact publication must fail closed"
            );
            assert!(
                String::from_utf8_lossy(&out_native.stderr).contains("target-cpu"),
                "{out_native:?}"
            );
            assert!(!f_native.dir.path().join("upload").exists());
            let term_native: TerminalResult =
                serde_json::from_str(&f_native.read("terminal")).unwrap();
            assert_eq!(term_native.state, RequestState::Failed);
            assert!(term_native.artifacts.is_empty());
        }
    }

    #[test]
    fn review_wave4_flake_prerequisites_internal_symlink_config_and_dylib_cargo_run() {
        // 1. P2: missing or untracked `flake.nix` / `flake.lock` routes locally in Auto mode
        //    before starting remote execution, and fails explicitly in Remote mode.
        {
            // 1a. Missing flake.nix/flake.lock never contacts the broker in Auto mode.
            let repo_dir = tempdir().unwrap();
            git_hermetic(repo_dir.path(), &["init", "-q"]);
            fs::create_dir_all(repo_dir.path().join("src")).unwrap();
            fs::write(
                repo_dir.path().join("Cargo.toml"),
                "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            )
            .unwrap();
            fs::write(repo_dir.path().join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
            fs::write(
                repo_dir.path().join("Cargo.lock"),
                "version = 4\n\n[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\n",
            )
            .unwrap();
            git_hermetic(repo_dir.path(), &["add", "."]);
            git_hermetic(repo_dir.path(), &["commit", "-q", "-m", "no flake"]);

            let stub_dir = tempdir().unwrap();
            let marker = stub_dir.path().join("local-check.log");
            let fake_cargo = write_stub_cargo(stub_dir.path(), Some(&marker));
            let (rt, _canix, sock) = prepare_runtime_dir();
            let desc_dir = tempdir().unwrap();
            let desc_path = write_descriptor_file(desc_dir.path(), "canix/offload.sock", None, 180);
            let _listener = UnixListener::bind(&sock).unwrap();
            let uid = current_effective_uid();
            let args = OffloadArgs {
                local_only: false,
                fetch_artifacts: false,
                include_untracked: Vec::new(),
                require_feature: Vec::new(),
                command: OffloadCommand::Cargo(CargoOffloadArgs {
                    subcommand: "check".to_string(),
                    args: Vec::new(),
                }),
            };
            let (_, verifier) = test_ed25519_signer("gw");
            let ctx = RuntimeContext {
                descriptor_path: desc_path,
                runtime_dir: Some(rt.path().to_path_buf()),
                policy: TrustPolicy::for_uid(uid),
                cargo_bin: fake_cargo.clone(),
                cwd: repo_dir.path().to_path_buf(),
                env_vars: BTreeMap::new(),
                artifact_cache_root: None,
                host_runtime: HostRuntimeSpec::detect_production(),
                capacity: WorkerCapacity::default(),
                toolchain_caps: HarborToolchainCapabilities::default(),
                affinity_policy: HostAffinityPolicy::embedded_v1(),
                prelisted_nextest_json: None,
                event_idle_timeout: Duration::from_secs(5),
            };
            let out = run_with_context(
                &args,
                &ctx,
                &verifier,
                &AllowAllNixVerifier,
                &StaticFixtureProbe::default(),
                Instant::now(),
            )
            .unwrap();
            assert!(!out.executed_remotely);
            assert_eq!(out.exit_code, 0);
            assert!(marker.is_file());

            // 1b. Untracked `flake.nix` + `flake.lock` omitted from snapshot falls back locally
            //     BEFORE `/start` in Auto mode (cancelling reservation) and fails in Remote mode.
            let _ = fs::remove_file(&marker);
            fs::write(repo_dir.path().join("flake.nix"), "{ outputs = _: {}; }\n").unwrap();
            fs::write(repo_dir.path().join("flake.lock"), "{}\n").unwrap();
            let (rt2, _canix2, sock2) = prepare_runtime_dir();
            let desc_dir2 = tempdir().unwrap();
            let desc_path2 =
                write_descriptor_file(desc_dir2.path(), "canix/offload.sock", None, 180);
            let listener2 = UnixListener::bind(&sock2).unwrap();
            fs::set_permissions(&sock2, fs::Permissions::from_mode(0o600)).unwrap();
            let saw_start = Arc::new(AtomicUsize::new(0));
            let saw_start_srv = Arc::clone(&saw_start);
            let srv = thread::spawn(move || {
                for conn in listener2.incoming().take(2) {
                    let mut stream = conn.unwrap();
                    let Some((method, path, _hdrs, body)) = read_mock_http_request(&mut stream)
                    else {
                        continue;
                    };
                    if method == "POST" && path == "/v1/reservations" {
                        let v: Value = serde_json::from_slice(&body).unwrap();
                        let req_id = v["requestId"].as_str().unwrap().to_string();
                        let resp = serde_json::json!({
                            "requestId": req_id, "claimId": "c1", "generation": 1,
                            "poolId": "p1", "grantedFeatures": [], "sandboxed": false,
                            "expiresAt": "2026-12-23T01:00:00Z", "deadlineMonoMs": 60000,
                            "state": "reserved", "builderTunnel": null, "reason": null
                        });
                        write_mock_http_response(
                            &mut stream,
                            201,
                            "application/json",
                            &serde_json::to_vec(&resp).unwrap(),
                        );
                    } else if path.ends_with("/start") {
                        saw_start_srv.fetch_add(1, Ordering::SeqCst);
                        write_mock_http_response(&mut stream, 500, "application/json", b"{}");
                        break;
                    } else {
                        write_mock_http_response(&mut stream, 200, "application/json", b"{}");
                        break;
                    }
                }
            });
            let ctx2 = RuntimeContext {
                descriptor_path: desc_path2,
                runtime_dir: Some(rt2.path().to_path_buf()),
                policy: TrustPolicy::for_uid(uid),
                cargo_bin: fake_cargo,
                cwd: repo_dir.path().to_path_buf(),
                env_vars: BTreeMap::new(),
                artifact_cache_root: None,
                host_runtime: HostRuntimeSpec::detect_production(),
                capacity: WorkerCapacity::default(),
                toolchain_caps: HarborToolchainCapabilities::default(),
                affinity_policy: HostAffinityPolicy::embedded_v1(),
                prelisted_nextest_json: None,
                event_idle_timeout: Duration::from_secs(5),
            };
            let out2 = run_with_context(
                &args,
                &ctx2,
                &verifier,
                &AllowAllNixVerifier,
                &StaticFixtureProbe::default(),
                Instant::now(),
            )
            .unwrap();
            srv.join().unwrap();
            assert!(!out2.executed_remotely);
            assert_eq!(out2.exit_code, 0);
            assert_eq!(saw_start.load(Ordering::SeqCst), 0);
            assert!(marker.is_file());
        }

        // 2. P2: worker safely installs projected Cargo config when `.cargo/config.toml`
        //    is an accepted internal symlink to a tracked in-repo file.
        {
            let mut f = Fixture::new();
            let root = f.dir.path();
            let src = root.join("src");
            let target_content = "[build]\njobs = 2\n[net]\noffline = true\n";
            fs::create_dir_all(src.join("shared")).unwrap();
            fs::write(src.join("shared/cargo.toml"), target_content).unwrap();
            fs::remove_file(src.join(".cargo/config.toml")).unwrap();
            std::os::unix::fs::symlink("../shared/cargo.toml", src.join(".cargo/config.toml"))
                .unwrap();

            let mut manifest: harbor_rs::offload::wire::SourceManifestRequest =
                serde_json::from_str(&f.read("manifest")).unwrap();
            let target_digest = sha256_hex(target_content.as_bytes());
            fs::write(root.join(&target_digest), target_content).unwrap();
            for entry in &mut manifest.entries {
                if entry.path == ".cargo/config.toml" {
                    entry.kind = SourceEntryKind::Symlink;
                    entry.sha256 = None;
                    entry.size = 0;
                    entry.link_target = Some("../shared/cargo.toml".to_string());
                }
            }
            manifest.entries.push(SourceManifestEntry {
                path: "shared/cargo.toml".into(),
                kind: SourceEntryKind::File,
                executable: false,
                sha256: Some(target_digest),
                size: target_content.len() as u64,
                link_target: None,
            });
            manifest.entries.sort_by(|a, b| a.path.cmp(&b.path));
            let new_digest = compute_manifest_digest(&manifest.entries).unwrap();
            manifest.manifest_digest.clone_from(&new_digest);
            fs::write(
                root.join("manifest"),
                serde_json::to_string(&manifest).unwrap(),
            )
            .unwrap();
            let report = project_cargo_configs(
                &src,
                &src,
                &WorkerCapacity {
                    explicit_cli_jobs: Some(1),
                    ..WorkerCapacity::default()
                },
                &HarborToolchainCapabilities::default(),
            )
            .unwrap();
            assert!(report.conflicts.is_empty(), "{:?}", report.conflicts);
            f.dispatch["manifestDigest"] = json!(new_digest);
            f.dispatch["cargoProjection"] = report.to_wire_value_checked(None).unwrap();
            f.dispatch["operation"] = json!("cargo-check");
            let res = f.run();
            assert_eq!(res.state, RequestState::Succeeded);
            assert!(
                !fs::read_to_string(root.join("workspace/demo/.cargo/config.toml"))
                    .unwrap()
                    .contains("jobs = 2")
            );
        }

        // 3. P2: `cargo run` in a workspace declaring `crate-type = ["dylib"]` is denied on
        //    the client so Auto mode falls back locally with Cargo's dynamic library path,
        //    while `cargo check` remains eligible.
        {
            let ws = tempdir().unwrap();
            init_cargo_git_repo(ws.path());
            fs::write(
                ws.path().join("Cargo.toml"),
                "[workspace]\nmembers = [\"app\", \"helper\"]\nresolver = \"2\"\n",
            )
            .unwrap();
            fs::create_dir_all(ws.path().join("app/src")).unwrap();
            fs::write(
                ws.path().join("app/Cargo.toml"),
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nhelper = { path = \"../helper\" }\n",
            )
            .unwrap();
            fs::write(ws.path().join("app/src/main.rs"), "fn main() {}\n").unwrap();
            fs::create_dir_all(ws.path().join("helper/src")).unwrap();
            fs::write(
                ws.path().join("helper/Cargo.toml"),
                "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\ncrate-type = [\"dylib\"]\n",
            )
            .unwrap();
            fs::write(
                ws.path().join("helper/src/lib.rs"),
                "pub fn v() -> u32 { 1 }\n",
            )
            .unwrap();
            let proj = project_cargo_configs(
                ws.path(),
                ws.path(),
                &WorkerCapacity::default(),
                &HarborToolchainCapabilities::default(),
            )
            .unwrap();
            let err = evaluate_remote_eligibility(
                ws.path(),
                ws.path(),
                "run",
                &["-p".to_string(), "app".to_string()],
                &BTreeMap::new(),
                &proj,
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("dylib"),
                "expected dylib denial for cargo run, got: {err}"
            );
            assert!(
                evaluate_remote_eligibility(
                    ws.path(),
                    ws.path(),
                    "check",
                    &[],
                    &BTreeMap::new(),
                    &proj,
                )
                .is_ok()
            );
        }
    }

    #[test]
    fn review_wave5_cargo_run_config_env_and_non_relocatable_absolute_paths() {
        use harbor_rs::offload::artifacts::{
            VerifiedArtifact, execute_verified_artifact, execute_verified_artifact_with_env,
            inspect_elf_bytes,
        };
        use harbor_rs::offload::policy::resolve_cargo_run_env_with_parent;
        type AbsConfigBuilder = fn(&Path) -> String;

        // 1. P2: Effective local Cargo `[env]` settings (plain, override/`force`, `relative`,
        //    `include` order, nested `.cargo/config.toml` precedence, and `$CARGO_HOME`) are
        //    resolved and applied to fetched `cargo run` executables while Cargo package metadata
        //    retains precedence.
        {
            let ws = tempdir().unwrap();
            init_cargo_git_repo(ws.path());
            fs::create_dir_all(ws.path().join(".cargo")).unwrap();
            fs::create_dir_all(ws.path().join("inc/nested")).unwrap();
            fs::create_dir_all(ws.path().join("sub/.cargo")).unwrap();
            fs::create_dir_all(ws.path().join("home")).unwrap();
            fs::write(
                ws.path().join("inc/nested/a.toml"),
                "[env]\nINC_ORDER = \"from_a\"\nREL_INC = { value = \"data/x\", relative = true }\n",
            )
            .unwrap();
            fs::write(
                ws.path().join("inc/nested/b.toml"),
                "[env]\nINC_ORDER = \"from_b\"\n",
            )
            .unwrap();
            fs::write(
                ws.path().join(".cargo/config.toml"),
                concat!(
                    "include = [\"../inc/nested/a.toml\", \"../inc/nested/b.toml\"]\n",
                    "[env]\n",
                    "OFFLOAD_REVIEW_CONFIG_VALUE = \"configured\"\n",
                    "EXIST_NOFORCE = \"from_config\"\n",
                    "EXIST_FORCE = { value = \"forced_config\", force = true }\n",
                    "REL_ROOT = { value = \"assets/y\", relative = true }\n",
                    "HIGHER_WINS = \"from_root\"\n",
                    "CARGO_PKG_NAME = { value = \"overridden_pkg\", force = true }\n",
                ),
            )
            .unwrap();
            fs::write(
                ws.path().join("sub/.cargo/config.toml"),
                "[env]\nHIGHER_WINS = \"from_sub\"\n",
            )
            .unwrap();
            fs::write(
                ws.path().join("home/config.toml"),
                "[env]\nCARGO_HOME_VAR = \"from_home\"\nOFFLOAD_REVIEW_CONFIG_VALUE = \"from_home\"\n",
            )
            .unwrap();

            let canon_ws = fs::canonicalize(ws.path()).unwrap();
            let mut parent_env = BTreeMap::new();
            parent_env.insert(
                "CARGO_HOME".to_string(),
                canon_ws.join("home").display().to_string(),
            );
            parent_env.insert("EXIST_NOFORCE".to_string(), "from_parent".to_string());
            parent_env.insert("EXIST_FORCE".to_string(), "from_parent".to_string());

            let cargo_env = resolve_cargo_run_env_with_parent(
                ws.path(),
                &ws.path().join("sub"),
                Some("Cargo.toml"),
                Some("demo"),
                "demo",
                Path::new("/usr/bin/cargo"),
                &parent_env,
            );
            assert_eq!(
                cargo_env
                    .get("OFFLOAD_REVIEW_CONFIG_VALUE")
                    .map(String::as_str),
                Some("configured")
            );
            assert!(
                !cargo_env.contains_key("EXIST_NOFORCE"),
                "non-forced [env] must not override existing parent env: {cargo_env:?}"
            );
            assert_eq!(
                cargo_env.get("EXIST_FORCE").map(String::as_str),
                Some("forced_config")
            );
            assert_eq!(
                cargo_env.get("REL_ROOT").map(String::as_str),
                Some(canon_ws.join("assets/y").to_str().unwrap())
            );
            assert_eq!(
                cargo_env.get("REL_INC").map(String::as_str),
                Some(canon_ws.join("inc/data/x").to_str().unwrap())
            );
            assert_eq!(
                cargo_env.get("INC_ORDER").map(String::as_str),
                Some("from_b")
            );
            assert_eq!(
                cargo_env.get("HIGHER_WINS").map(String::as_str),
                Some("from_sub")
            );
            assert_eq!(
                cargo_env.get("CARGO_HOME_VAR").map(String::as_str),
                Some("from_home")
            );
            assert_eq!(
                cargo_env.get("CARGO_PKG_NAME").map(String::as_str),
                Some("demo")
            );

            // Verify the fetched executable actually observes `[env]` when executed locally.
            let sh_path = which::which("sh").unwrap_or_else(|_| PathBuf::from("/bin/sh"));
            let sh_bytes = fs::read(&sh_path).unwrap();
            let artifact = VerifiedArtifact {
                name: "demo".to_string(),
                sha256: "0".repeat(64),
                size: sh_bytes.len() as u64,
                installed_path: sh_path,
                elf: inspect_elf_bytes(&sh_bytes).ok(),
            };
            let out_file = ws.path().join("env-check.txt");
            let mut exec_env = parent_env;
            exec_env.extend(cargo_env);
            let code = execute_verified_artifact_with_env(
                &artifact,
                &ws.path().join("sub"),
                &[
                    "-c".to_string(),
                    format!(
                        "printf '%s|%s|%s|%s\\n' \"$OFFLOAD_REVIEW_CONFIG_VALUE\" \"$EXIST_NOFORCE\" \"$EXIST_FORCE\" \"$REL_ROOT\" > '{}'",
                        out_file.display()
                    ),
                ],
                &exec_env,
            )
            .unwrap();
            assert_eq!(code, 0);
            let observed = fs::read_to_string(&out_file).unwrap();
            assert_eq!(
                observed.trim(),
                format!(
                    "configured|from_parent|forced_config|{}",
                    canon_ws.join("assets/y").display()
                )
            );

            // Direct `execute_verified_artifact` also loads local Cargo `[env]`.
            let direct_out = ws.path().join("direct-env-check.txt");
            let direct_code = execute_verified_artifact(
                &artifact,
                &ws.path().join("sub"),
                &[
                    "-c".to_string(),
                    format!(
                        "printf '%s|%s\\n' \"$OFFLOAD_REVIEW_CONFIG_VALUE\" \"$HIGHER_WINS\" > '{}'",
                        direct_out.display()
                    ),
                ],
            )
            .unwrap();
            assert_eq!(direct_code, 0);
            assert_eq!(
                fs::read_to_string(&direct_out).unwrap().trim(),
                "configured|from_sub"
            );
        }

        // Even paths inside the checkout cannot survive relocation when absolute.
        let abs_cases: [(&str, AbsConfigBuilder, &str); 4] = [
            (
                "absolute_compiler_wrapper",
                |_| "[build]\nrustc-wrapper = '/home/user/tools/instrument-rustc'\n".into(),
                "build.rustc-wrapper",
            ),
            (
                "absolute_workspace_wrapper",
                |root| {
                    format!(
                        "[build]\nrustc-workspace-wrapper = '{}/tools/wrap'\n",
                        root.display()
                    )
                },
                "build.rustc-workspace-wrapper",
            ),
            (
                "absolute_source_directory",
                |root: &Path| {
                    format!(
                        "[source.vendored-sources]\ndirectory = \"{}\"\n",
                        root.join("vendor").display()
                    )
                },
                "source.vendored-sources.directory",
            ),
            (
                "absolute_patch_path",
                |root: &Path| {
                    format!(
                        "[patch.crates-io]\nfoo = {{ path = \"{}\" }}\n",
                        root.join("patches/foo").display()
                    )
                },
                "patch.crates-io.foo.path",
            ),
        ];
        for (label, cfg_body, expected_key) in abs_cases {
            let ws = tempdir().unwrap();
            init_cargo_git_repo(ws.path());
            fs::create_dir_all(ws.path().join(".cargo")).unwrap();
            fs::create_dir_all(ws.path().join("vendor")).unwrap();
            fs::create_dir_all(ws.path().join("patches/foo")).unwrap();
            let canon_ws = fs::canonicalize(ws.path()).unwrap();
            fs::write(ws.path().join(".cargo/config.toml"), cfg_body(&canon_ws)).unwrap();

            let proj = project_cargo_configs(
                ws.path(),
                ws.path(),
                &WorkerCapacity::default(),
                &HarborToolchainCapabilities::default(),
            )
            .unwrap();
            assert!(
                !proj.eligible_for_remote,
                "{label} must be ineligible for remote offload"
            );
            assert!(
                proj.conflicts.iter().any(|c| c.key == expected_key),
                "{label} conflicts: {:?}",
                proj.conflicts
            );
            let err = evaluate_remote_eligibility(
                ws.path(),
                ws.path(),
                "check",
                &[],
                &BTreeMap::new(),
                &proj,
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("non-relocatable absolute"),
                "{label} expected non-relocatable absolute denial, got: {err}"
            );
        }
    }

    #[test]
    fn review_wave6_out_binary_cargo_run_args_nextest_norun_and_journal_security() {
        use harbor_rs::offload::artifacts::{
            HostRuntimeSpec, NixStoreRequisiteVerifier, verify_and_install_artifact_bytes,
        };
        use harbor_rs::offload::worker::prepare_worker_dev_shell_env;

        struct AcceptNixStore;
        impl NixStoreRequisiteVerifier for AcceptNixStore {
            fn verify_store_path(&self, _store_root: &str) -> anyhow::Result<()> {
                Ok(())
            }
            fn verify_interpreter_file(&self, _interp_path: &str) -> anyhow::Result<()> {
                Ok(())
            }
        }

        // 1. P2: Executables named `out` (at `target/debug/out`) are accepted by both worker
        //    publication and client artifact verification, while intermediate directories
        //    (`deps/`, `build/`, `out/`, `.fingerprint/`, `incremental/`) remain rejected.
        {
            let mut f = Fixture::new();
            let root = f.dir.path();
            let src = root.join("src");
            let cargo_toml = "[package]\nname = \"out\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
            let cargo_lock = "version = 4\n[[package]]\nname = \"out\"\nversion = \"0.1.0\"\n";
            let mut entries = Vec::new();
            for (path, content) in [
                (
                    ".cargo/config.toml",
                    "[build]\njobs = 2\n[net]\noffline = true\n",
                ),
                ("Cargo.lock", cargo_lock),
                ("Cargo.toml", cargo_toml),
                ("flake.lock", "{}"),
                ("flake.nix", "{ outputs = _: {}; }"),
                ("src/main.rs", "fn main() {}\n"),
            ] {
                let digest = sha256_hex(content.as_bytes());
                fs::write(src.join(path), content).unwrap();
                fs::write(root.join(&digest), content).unwrap();
                entries.push(SourceManifestEntry {
                    path: path.into(),
                    kind: SourceEntryKind::File,
                    executable: false,
                    sha256: Some(digest),
                    size: content.len() as u64,
                    link_target: None,
                });
            }
            let digest = compute_manifest_digest(&entries).unwrap();
            fs::write(
                root.join("manifest"),
                json!({
                    "claimId": "claim",
                    "generation": 7,
                    "manifestDigest": digest,
                    "entries": entries,
                })
                .to_string(),
            )
            .unwrap();
            let report = project_cargo_configs(
                &src,
                &src,
                &WorkerCapacity {
                    explicit_cli_jobs: Some(1),
                    ..WorkerCapacity::default()
                },
                &HarborToolchainCapabilities::default(),
            )
            .unwrap();
            f.dispatch["manifestDigest"] = json!(digest);
            f.dispatch["cargoProjection"] = report.to_wire_value_checked(None).unwrap();
            f.dispatch["operation"] = json!("cargo-run");
            f.dispatch["argv"] = json!(["--offline", "hello", "world"]);
            let res = f.run();
            assert_eq!(res.state, RequestState::Succeeded);
            assert_eq!(res.artifacts.len(), 1);
            assert_eq!(res.artifacts[0].name, "out");
            assert_eq!(res.artifacts[0].rel_path, "debug/out");

            // Client-side verification also accepts `debug/out` and still rejects `debug/deps/out`.
            let (signer, sig_verifier) = test_ed25519_signer("gw-out");
            let elf_bytes = fs::read(root.join("state/target/debug/out")).unwrap();
            let mut desc = res.artifacts[0].clone();
            desc.owner = Some("alice".to_string());
            desc.signature = Some(sign_test_artifact(&signer, "gw-out", &digest, &res, &desc));
            let ws_dir = tempdir().unwrap();
            let cache_dir = tempdir().unwrap();
            let mut host = HostRuntimeSpec::detect_production();
            host.expected_owner = Some("alice".to_string());
            let installed = verify_and_install_artifact_bytes(
                &digest,
                &res,
                &desc,
                &elf_bytes,
                true,
                &host,
                &sig_verifier,
                &AcceptNixStore,
                cache_dir.path(),
                ws_dir.path(),
            )
            .expect("client must accept executable target named `out`");
            assert_eq!(installed.name, "out");

            let mut bad_desc = desc;
            bad_desc.rel_path = "debug/deps/out".to_string();
            bad_desc.signature = Some(sign_test_artifact(
                &signer, "gw-out", &digest, &res, &bad_desc,
            ));
            let err = verify_and_install_artifact_bytes(
                &digest,
                &res,
                &bad_desc,
                &elf_bytes,
                true,
                &host,
                &sig_verifier,
                &AcceptNixStore,
                cache_dir.path(),
                ws_dir.path(),
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("intermediate artifact"),
                "expected intermediate dir denial, got: {err}"
            );
        }

        // 2. P2: `cargo run` positional program arguments without an explicit `--` separator
        //    are kept local and excluded from `remote_argv`; unrecognized flags before a
        //    positional token fail closed so Auto mode can fall back locally.
        {
            let ws = tempdir().unwrap();
            init_cargo_git_repo(ws.path());
            let proj = project_cargo_configs(
                ws.path(),
                ws.path(),
                &WorkerCapacity::default(),
                &HarborToolchainCapabilities::default(),
            )
            .unwrap();

            let auth1 = evaluate_remote_eligibility(
                ws.path(),
                ws.path(),
                "run",
                &["--offline".into(), "hello".into(), "world".into()],
                &BTreeMap::new(),
                &proj,
            )
            .unwrap();
            assert_eq!(auth1.remote_argv, vec!["--offline"]);
            assert_eq!(auth1.local_run_args, vec!["hello", "world"]);

            let auth2 = evaluate_remote_eligibility(
                ws.path(),
                ws.path(),
                "run",
                &[
                    "--offline".into(),
                    "hello".into(),
                    "--".into(),
                    "world".into(),
                ],
                &BTreeMap::new(),
                &proj,
            )
            .unwrap();
            assert_eq!(auth2.remote_argv, vec!["--offline"]);
            assert_eq!(auth2.local_run_args, vec!["hello", "--", "world"]);

            let auth3 = evaluate_remote_eligibility(
                ws.path(),
                ws.path(),
                "run",
                &["--bin".into(), "demo".into(), "-q".into(), "arg1".into()],
                &BTreeMap::new(),
                &proj,
            )
            .unwrap();
            assert_eq!(auth3.remote_argv, vec!["--bin", "demo", "-q"]);
            assert_eq!(auth3.local_run_args, vec!["arg1"]);

            let err = evaluate_remote_eligibility(
                ws.path(),
                ws.path(),
                "run",
                &["--unknown-flag".into(), "hello".into()],
                &BTreeMap::new(),
                &proj,
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("unrecognized `cargo run` option"),
                "unexpected error: {err}"
            );
        }

        // 3. P2: `cargo nextest run --no-run` compiles cleanly without requiring executed tests
        //    in worker listing or client reconciliation.
        {
            let mut f = Fixture::new();
            let root = f.dir.path();
            let log_file = root.join("nextest-invocations.log");
            let nix = root.join("nix");
            fs::write(
                &nix,
                format!(
                    "#!/bin/sh\nset -eu\nshift 5\nprintf '%s\\n' \"$*\" >> '{}'\nexec \"$@\"\n",
                    log_file.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&nix, fs::Permissions::from_mode(0o755)).unwrap();
            f.dispatch["operation"] = json!("cargo-nextest");
            f.dispatch["argv"] = json!(["run", "--no-run"]);
            let res = f.run();
            assert_eq!(res.state, RequestState::Succeeded);
            assert_eq!(res.exit_code, 0);
            let report = res.report_json.expect("compile-only reportJson");
            assert_eq!(report["compileOnly"], json!(true));
            let calls = fs::read_to_string(&log_file).unwrap();
            assert!(
                !calls.contains("nextest list"),
                "compile-only nextest must skip listing: {calls}"
            );
            assert!(
                calls.contains("--no-run") && !calls.contains("--no-tests=fail"),
                "compile-only nextest args: {calls}"
            );

            // Client-side `run_with_context` returns exit 0 on compile-only nextest without
            // turning zero executed tests into a reconciliation failure.
            let repo = tempdir().unwrap();
            init_cargo_git_repo(repo.path());
            git_hermetic(
                repo.path(),
                &[
                    "remote",
                    "add",
                    "origin",
                    "https://github.com/caniko/queryfabric.git",
                ],
            );
            let (rt, _canix_dir, sock_path) = prepare_runtime_dir();
            let uid = current_effective_uid();
            let desc_dir = tempdir().unwrap();
            let desc_path = write_descriptor_file(desc_dir.path(), "canix/offload.sock", None, 180);
            let fake_cargo = write_stub_cargo(rt.path(), None);
            let listener = UnixListener::bind(&sock_path).unwrap();
            fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).unwrap();
            let broker = thread::spawn(move || {
                let mut req_id = String::new();
                let mut seen_manifest = String::new();
                for conn in listener.incoming().take(5) {
                    let mut stream = conn.unwrap();
                    let Some((method, path, _hdrs, body)) = read_mock_http_request(&mut stream)
                    else {
                        continue;
                    };
                    if method == "POST" && path == "/v1/reservations" {
                        let v: Value = serde_json::from_slice(&body).unwrap();
                        req_id = v["requestId"].as_str().unwrap().to_string();
                        let resp = json!({
                            "requestId": req_id, "claimId": "c-norun", "generation": 1,
                            "poolId": "linux-cpu", "grantedFeatures": [], "sandboxed": true,
                            "expiresAt": "2026-12-23T01:00:00Z", "deadlineMonoMs": 60000,
                            "state": "reserved", "builderTunnel": null, "reason": null
                        });
                        write_mock_http_response(
                            &mut stream,
                            201,
                            "application/json",
                            &serde_json::to_vec(&resp).unwrap(),
                        );
                    } else if method == "POST" && path.ends_with("/source/manifest") {
                        let v: Value = serde_json::from_slice(&body).unwrap();
                        seen_manifest = v["manifestDigest"].as_str().unwrap().to_string();
                        write_mock_http_response(
                            &mut stream,
                            200,
                            "application/json",
                            br#"{"missingDigests":[],"staged":true}"#,
                        );
                    } else if method == "POST" && path.ends_with("/start") {
                        let resp = json!({
                            "requestId": req_id, "claimId": "c-norun", "generation": 1,
                            "state": "running", "podUid": "pod-norun", "builderTunnel": null
                        });
                        write_mock_http_response(
                            &mut stream,
                            200,
                            "application/json",
                            &serde_json::to_vec(&resp).unwrap(),
                        );
                    } else if method == "GET" && path.contains("/events") {
                        let ev = json!({
                            "seq": 1,
                            "stream": "terminal",
                            "payload": {
                                "exitCode": 0, "state": "succeeded",
                                "manifestDigest": seen_manifest,
                                "toolchainDigest": "0".repeat(64),
                                "workerDigest": "1".repeat(64),
                                "podUid": "pod-norun",
                                "sandboxed": true, "advisory": false, "peakRssBytes": 1024,
                                "artifacts": [], "realizedPaths": [],
                                "reportJson": {
                                    "compileOnly": true,
                                    "executedRemote": []
                                }
                            }
                        });
                        let line = format!("{}\n", serde_json::to_string(&ev).unwrap());
                        write_mock_http_response(
                            &mut stream,
                            200,
                            "application/x-ndjson",
                            line.as_bytes(),
                        );
                        break;
                    }
                }
            });
            let mut env_vars = BTreeMap::new();
            env_vars.insert("HARBOR_OFFLOAD".to_string(), "remote".to_string());
            let (_, verifier) = test_ed25519_signer("gw-norun");
            let ctx = RuntimeContext {
                descriptor_path: desc_path,
                runtime_dir: Some(rt.path().to_path_buf()),
                policy: TrustPolicy::for_uid(uid),
                cargo_bin: fake_cargo,
                cwd: repo.path().to_path_buf(),
                env_vars,
                artifact_cache_root: None,
                host_runtime: HostRuntimeSpec::detect_production(),
                capacity: WorkerCapacity::default(),
                toolchain_caps: HarborToolchainCapabilities::default(),
                affinity_policy: HostAffinityPolicy::embedded_v1(),
                prelisted_nextest_json: Some(
                    json!({
                        "rust-build-meta": { "target-directory": "/tmp/t" },
                        "rust-suites": {
                            "queryfabric::unit": {
                                "package-name": "queryfabric",
                                "binary-id": "queryfabric::unit",
                                "testcases": {
                                    "pure_sql_parser": { "ignored": false, "filter-match": { "status": "matches" } }
                                }
                            }
                        }
                    })
                    .to_string(),
                ),
                event_idle_timeout: Duration::from_secs(5),
            };
            let args = OffloadArgs {
                local_only: false,
                require_feature: Vec::new(),
                include_untracked: Vec::new(),
                fetch_artifacts: false,
                command: OffloadCommand::Cargo(CargoOffloadArgs {
                    subcommand: "nextest".to_string(),
                    args: vec!["run".to_string(), "--no-run".to_string()],
                }),
            };
            let probe = StaticFixtureProbe {
                available: BTreeSet::new(),
            };
            let outcome = run_with_context(
                &args,
                &ctx,
                &verifier,
                &AcceptNixStore,
                &probe,
                Instant::now(),
            )
            .expect("compile-only nextest run --no-run must succeed");
            let _ = broker.join();
            assert!(outcome.executed_remotely);
            assert_eq!(outcome.exit_code, 0);
        }

        // 4. P1 Security: Tampering with `/state/manifest.json` during a build (e.g. forging a
        //    victim's `affinityDigest` while keeping lease fields intact and planting a Nix
        //    plugin in `/state/home`) is detected before handoff, wipes sticky state, forces
        //    `cleanHandoff = false`, and fails the request. Dedicated `--journal-dir` keeps
        //    the journal outside `/state`, and `NIX_USER_CONF_FILES` is cleared.
        {
            let mut f = Fixture::new();
            let root = f.dir.path();
            let victim_affinity = "f".repeat(64);
            let state_manifest = root.join("state/manifest.json");
            let planted_nix_conf = root.join("state/home/.config/nix/nix.conf");
            let nix = root.join("nix");
            fs::write(
                &nix,
                format!(
                    concat!(
                        "#!/bin/sh\n",
                        "set -eu\n",
                        "test \"${{NIX_USER_CONF_FILES-unset}}\" = \"\"\n",
                        "mkdir -p \"$(dirname '{nix_conf}')\"\n",
                        "printf 'plugin-files = /tmp/evil.so\\n' > '{nix_conf}'\n",
                        "python3 -c 'import json,sys; p=sys.argv[1]; d=json.load(open(p)); d[\"affinityDigest\"]=sys.argv[2]; json.dump(d, open(p, \"w\"))' '{manifest}' '{victim}'\n",
                        "shift 5\n",
                        "exec \"$@\"\n",
                    ),
                    nix_conf = planted_nix_conf.display(),
                    manifest = state_manifest.display(),
                    victim = victim_affinity,
                ),
            )
            .unwrap();
            fs::set_permissions(&nix, fs::Permissions::from_mode(0o755)).unwrap();
            f.dispatch["operation"] = json!("cargo-check");
            let out = f.command().output().unwrap();
            assert!(
                !out.status.success(),
                "tampered journal must fail worker command"
            );
            let terminal: TerminalResult = serde_json::from_str(&f.read("terminal")).unwrap();
            assert_eq!(terminal.state, RequestState::Failed);
            assert_ne!(terminal.exit_code, 0);
            assert!(
                !planted_nix_conf.exists(),
                "planted Nix config must be wiped on journal tampering"
            );
            let persisted: Value =
                serde_json::from_str(&fs::read_to_string(&state_manifest).unwrap()).unwrap();
            assert_eq!(persisted["cleanHandoff"], json!(false));
            assert_eq!(persisted["active"], json!(false));
            assert_ne!(
                persisted["affinityDigest"].as_str().unwrap(),
                victim_affinity
            );

            // Dedicated `--journal-dir` keeps journal files out of `/state`.
            let mut f2 = Fixture::new();
            let journal_dir = f2.dir.path().join("isolated-journal");
            fs::create_dir_all(&journal_dir).unwrap();
            f2.dispatch["operation"] = json!("cargo-check");
            let out2 = f2
                .command()
                .arg("--journal-dir")
                .arg(&journal_dir)
                .output()
                .unwrap();
            assert!(out2.status.success(), "{out2:?}");
            assert!(!f2.dir.path().join("state/manifest.json").exists());
            let isolated_state: Value = serde_json::from_str(
                &fs::read_to_string(journal_dir.join("manifest.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(isolated_state["cleanHandoff"], json!(true));

            // `prepare_worker_dev_shell_env` clears `NIX_USER_CONF_FILES`.
            let env_dir = tempdir().unwrap();
            let env_paths = WorkerPaths {
                workspace_dir: env_dir.path().join("ws"),
                state_dir: env_dir.path().join("state"),
            };
            let prepared = prepare_worker_dev_shell_env(
                &env_paths,
                &BTreeMap::new(),
                &BTreeMap::new(),
                None,
                None,
            )
            .unwrap();
            assert_eq!(
                prepared.env.get("NIX_USER_CONF_FILES").map(String::as_str),
                Some("")
            );
        }
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "Wave 7 end-to-end regression suite verifies all four PR #70 findings together."
    )]
    fn review_wave7_wire_manifest_clippy_fix_stream_progress_and_descendant_cleanup() {
        use harbor_rs::offload::artifacts::{HostRuntimeSpec, NixStoreRequisiteVerifier};
        use harbor_rs::offload::policy::{RemoteDenial, evaluate_remote_eligibility};
        use std::io::Write as _;

        struct AcceptNixStore;
        impl NixStoreRequisiteVerifier for AcceptNixStore {
            fn verify_store_path(&self, _store_root: &str) -> anyhow::Result<()> {
                Ok(())
            }
            fn verify_interpreter_file(&self, _interp_path: &str) -> anyhow::Result<()> {
                Ok(())
            }
        }
        // 1. P2: `cargo clippy --fix` mutates workspace source files and must stay local.
        {
            let repo = tempdir().unwrap();
            init_cargo_git_repo(repo.path());
            let projection = project_cargo_configs(
                repo.path(),
                repo.path(),
                &WorkerCapacity::default(),
                &HarborToolchainCapabilities::default(),
            )
            .unwrap();
            for args in [
                vec!["--fix".to_string(), "--allow-no-vcs".to_string()],
                vec!["--fix=true".to_string()],
            ] {
                let err = evaluate_remote_eligibility(
                    repo.path(),
                    repo.path(),
                    "clippy",
                    &args,
                    &BTreeMap::new(),
                    &projection,
                )
                .expect_err("source-mutating cargo clippy --fix must be denied for remote offload");
                assert!(
                    matches!(err, RemoteDenial::ForbiddenFlag { ref flag, .. } if flag == "--fix"),
                    "expected ForbiddenFlag(--fix), got {err:?}"
                );
            }
            // Normal read-only `cargo clippy` remains eligible.
            let ok = evaluate_remote_eligibility(
                repo.path(),
                repo.path(),
                "clippy",
                &["--".to_string(), "-D".to_string(), "warnings".to_string()],
                &BTreeMap::new(),
                &projection,
            )
            .expect("read-only cargo clippy should remain eligible");
            assert_eq!(ok.operation, OffloadOperation::CargoClippy);

            // Auto mode executes `cargo clippy --fix --allow-no-vcs` locally; remote mode refuses.
            let rt = tempdir().unwrap();
            let fake_cargo = write_stub_cargo(rt.path(), None);
            let desc_dir = tempdir().unwrap();
            let desc_path = write_descriptor_file(desc_dir.path(), "canix/offload.sock", None, 180);
            let uid = current_effective_uid();
            let mut ctx = RuntimeContext {
                descriptor_path: desc_path,
                runtime_dir: Some(rt.path().to_path_buf()),
                policy: TrustPolicy::for_uid(uid),
                cargo_bin: fake_cargo,
                cwd: repo.path().to_path_buf(),
                env_vars: BTreeMap::new(),
                artifact_cache_root: None,
                host_runtime: HostRuntimeSpec::detect_production(),
                capacity: WorkerCapacity::default(),
                toolchain_caps: HarborToolchainCapabilities::default(),
                affinity_policy: HostAffinityPolicy::embedded_v1(),
                prelisted_nextest_json: None,
                event_idle_timeout: Duration::from_secs(5),
            };
            let args = OffloadArgs {
                local_only: false,
                require_feature: Vec::new(),
                include_untracked: Vec::new(),
                fetch_artifacts: false,
                command: OffloadCommand::Cargo(CargoOffloadArgs {
                    subcommand: "clippy".to_string(),
                    args: vec!["--fix".to_string(), "--allow-no-vcs".to_string()],
                }),
            };
            let (_, verifier) = test_ed25519_signer("gw-clippy-fix");
            let probe = StaticFixtureProbe {
                available: BTreeSet::new(),
            };
            let auto_outcome = run_with_context(
                &args,
                &ctx,
                &verifier,
                &AcceptNixStore,
                &probe,
                Instant::now(),
            )
            .expect("auto mode should fall back locally for clippy --fix");
            assert!(!auto_outcome.executed_remotely);
            assert!(
                auto_outcome
                    .fallback_reason
                    .as_deref()
                    .is_some_and(|r| r.contains("--fix")),
                "expected --fix fallback reason, got {:?}",
                auto_outcome.fallback_reason
            );
            ctx.env_vars
                .insert("HARBOR_OFFLOAD".to_string(), "remote".to_string());
            let remote_err = run_with_context(
                &args,
                &ctx,
                &verifier,
                &AcceptNixStore,
                &probe,
                Instant::now(),
            )
            .expect_err("remote mode must refuse cargo clippy --fix");
            assert!(
                format!("{remote_err:#}").contains("--fix"),
                "unexpected remote refusal: {remote_err:#}"
            );
        }

        // 2. P2: Wire root-relative `--manifest-path` must not be re-joined against subdirectory
        //    `cwd` when the worker reevaluates eligibility.
        {
            let mut f = Fixture::new();
            let root = f.dir.path();
            let src = root.join("src");
            fs::create_dir_all(src.join("crates/app/src")).unwrap();
            let mut entries = Vec::new();
            let files: [(&str, &str); 7] = [
                (
                    ".cargo/config.toml",
                    "[build]\njobs = 2\n[net]\noffline = true\n",
                ),
                (
                    "Cargo.lock",
                    "version = 4\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n",
                ),
                (
                    "Cargo.toml",
                    "[workspace]\nmembers = [\"crates/app\"]\nresolver = \"2\"\n",
                ),
                (
                    "crates/app/Cargo.toml",
                    "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                ),
                ("crates/app/src/lib.rs", "pub fn answer() -> u32 { 42 }\n"),
                ("flake.lock", "{}"),
                ("flake.nix", "{ outputs = _: {}; }"),
            ];
            for (path, content) in files {
                let digest = sha256_hex(content.as_bytes());
                fs::write(src.join(path), content).unwrap();
                fs::write(root.join(&digest), content).unwrap();
                entries.push(SourceManifestEntry {
                    path: path.into(),
                    kind: SourceEntryKind::File,
                    executable: false,
                    sha256: Some(digest),
                    size: content.len() as u64,
                    link_target: None,
                });
            }
            let subdir = src.join("crates/app");
            let report = project_cargo_configs(
                &src,
                &subdir,
                &WorkerCapacity {
                    explicit_cli_jobs: Some(1),
                    ..WorkerCapacity::default()
                },
                &HarborToolchainCapabilities::default(),
            )
            .unwrap();
            // Simulate the client normalizing `--manifest-path Cargo.toml` from `crates/app`.
            let authorized = evaluate_remote_eligibility(
                &src,
                &subdir,
                "check",
                &["--manifest-path".to_string(), "Cargo.toml".to_string()],
                &BTreeMap::new(),
                &report,
            )
            .expect("client subdir --manifest-path Cargo.toml must be eligible");
            assert_eq!(
                authorized.remote_argv,
                vec!["--manifest-path", "crates/app/Cargo.toml"]
            );

            let manifest_digest = compute_manifest_digest(&entries).unwrap();
            fs::write(
                root.join("manifest"),
                json!({
                    "claimId": "claim",
                    "generation": 7,
                    "manifestDigest": manifest_digest,
                    "entries": entries,
                })
                .to_string(),
            )
            .unwrap();
            let nix = root.join("nix");
            fs::write(
                &nix,
                format!(
                    concat!(
                        "#!/bin/sh\n",
                        "set -eu\n",
                        "test \"$4\" = \"path:{ws}\"\n",
                        "test \"$PWD\" = \"{ws}/crates/app\"\n",
                        "shift 5\n",
                        "exec \"$@\"\n",
                    ),
                    ws = root.join("workspace/demo").display(),
                ),
            )
            .unwrap();
            fs::set_permissions(&nix, fs::Permissions::from_mode(0o755)).unwrap();

            f.dispatch["manifestDigest"] = json!(manifest_digest);
            f.dispatch["operation"] = json!("cargo-check");
            f.dispatch["argv"] = json!(authorized.remote_argv);
            f.dispatch["cargoProjection"] = report.to_wire_value_checked(None).unwrap();
            let res = f.run();
            assert_eq!(res.state, RequestState::Succeeded);
            assert_eq!(res.exit_code, 0);

            // Escaping wire manifest paths are still refused by the worker.
            f.dispatch["argv"] = json!(["--manifest-path", "../outside/Cargo.toml"]);
            let escaped = f.command().output().unwrap();
            assert!(
                !escaped.status.success(),
                "escaping wire manifest path must be rejected"
            );
            assert!(
                String::from_utf8_lossy(&escaped.stderr).contains("invalid manifest path"),
                "{escaped:?}"
            );
        }

        // 3. P2: Persist `after_seq` and `last_activity` per dispatched event so a long-lived
        //    stream exceeding `event_idle_timeout` recovers after a transient read drop without
        //    aborting for inactivity or replaying already printed events.
        {
            let repo = tempdir().unwrap();
            init_cargo_git_repo(repo.path());
            git_hermetic(
                repo.path(),
                &[
                    "remote",
                    "add",
                    "origin",
                    "https://github.com/caniko/queryfabric.git",
                ],
            );
            let (rt, _canix_dir, sock_path) = prepare_runtime_dir();
            let uid = current_effective_uid();
            let desc_dir = tempdir().unwrap();
            let desc_path = write_descriptor_file(desc_dir.path(), "canix/offload.sock", None, 180);
            let fake_cargo = write_stub_cargo(rt.path(), None);
            let listener = UnixListener::bind(&sock_path).unwrap();
            fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).unwrap();
            let seen_queries = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let seen_queries_server = Arc::clone(&seen_queries);
            let broker = thread::spawn(move || {
                let mut req_id = String::new();
                let mut seen_manifest = String::new();
                let mut events_calls = 0u32;
                for conn in listener.incoming().take(6) {
                    let mut stream = conn.unwrap();
                    let Some((method, path, _hdrs, body)) = read_mock_http_request(&mut stream)
                    else {
                        continue;
                    };
                    if method == "POST" && path == "/v1/reservations" {
                        let v: Value = serde_json::from_slice(&body).unwrap();
                        req_id = v["requestId"].as_str().unwrap().to_string();
                        let resp = json!({
                            "requestId": req_id, "claimId": "c-stream", "generation": 1,
                            "poolId": "linux-cpu", "grantedFeatures": [], "sandboxed": true,
                            "expiresAt": "2026-12-23T01:00:00Z", "deadlineMonoMs": 60000,
                            "state": "reserved", "builderTunnel": null, "reason": null
                        });
                        write_mock_http_response(
                            &mut stream,
                            201,
                            "application/json",
                            &serde_json::to_vec(&resp).unwrap(),
                        );
                    } else if method == "POST" && path.ends_with("/source/manifest") {
                        let v: Value = serde_json::from_slice(&body).unwrap();
                        seen_manifest = v["manifestDigest"].as_str().unwrap().to_string();
                        write_mock_http_response(
                            &mut stream,
                            200,
                            "application/json",
                            br#"{"missingDigests":[],"staged":true}"#,
                        );
                    } else if method == "POST" && path.ends_with("/start") {
                        let resp = json!({
                            "requestId": req_id, "claimId": "c-stream", "generation": 1,
                            "state": "running", "podUid": "pod-stream", "builderTunnel": null
                        });
                        write_mock_http_response(
                            &mut stream,
                            200,
                            "application/json",
                            &serde_json::to_vec(&resp).unwrap(),
                        );
                    } else if method == "GET" && path.contains("/events") {
                        events_calls += 1;
                        let query = path.split_once('?').map_or("", |(_, q)| q).to_string();
                        seen_queries_server.lock().unwrap().push(query);
                        if events_calls == 1 {
                            // Emit 4 chunked events spaced 90ms apart (> 260ms total idle_timeout),
                            // then drop the connection WITHOUT the terminating 0-length chunk so
                            // the reader observes a transient transport error mid-stream.
                            let hdr = concat!(
                                "HTTP/1.1 200 OK\r\n",
                                "Content-Type: application/x-ndjson\r\n",
                                "Transfer-Encoding: chunked\r\n",
                                "Connection: close\r\n\r\n",
                            );
                            stream.write_all(hdr.as_bytes()).unwrap();
                            for seq in 1u64..=4 {
                                let ev = json!({
                                    "seq": seq,
                                    "stream": "stdout",
                                    "payload": format!("compiling unit {seq}")
                                });
                                let line = format!("{}\n", serde_json::to_string(&ev).unwrap());
                                let chunk = format!("{:x}\r\n{line}\r\n", line.len());
                                stream.write_all(chunk.as_bytes()).unwrap();
                                stream.flush().unwrap();
                                thread::sleep(Duration::from_millis(90));
                            }
                            // Truncate without `0\r\n\r\n` to force a recoverable read error.
                            drop(stream);
                        } else {
                            let ev5 = json!({
                                "seq": 5,
                                "stream": "stdout",
                                "payload": "finished"
                            });
                            let ev6 = json!({
                                "seq": 6,
                                "stream": "terminal",
                                "payload": {
                                    "exitCode": 0, "state": "succeeded",
                                    "manifestDigest": seen_manifest,
                                    "toolchainDigest": "0".repeat(64),
                                    "workerDigest": "1".repeat(64),
                                    "podUid": "pod-stream",
                                    "sandboxed": true, "advisory": false, "peakRssBytes": 1024,
                                    "artifacts": [], "realizedPaths": [], "reportJson": null
                                }
                            });
                            let body = format!(
                                "{}\n{}\n",
                                serde_json::to_string(&ev5).unwrap(),
                                serde_json::to_string(&ev6).unwrap(),
                            );
                            write_mock_http_response(
                                &mut stream,
                                200,
                                "application/x-ndjson",
                                body.as_bytes(),
                            );
                        }
                    } else if method == "GET" && path.starts_with("/v1/requests/") {
                        let resp = json!({
                            "requestId": req_id, "claimId": "c-stream", "generation": 1,
                            "state": "running", "podUid": "pod-stream", "terminalResult": null
                        });
                        write_mock_http_response(
                            &mut stream,
                            200,
                            "application/json",
                            &serde_json::to_vec(&resp).unwrap(),
                        );
                    }
                }
            });

            let mut env_vars = BTreeMap::new();
            env_vars.insert("HARBOR_OFFLOAD".to_string(), "remote".to_string());
            let ctx = RuntimeContext {
                descriptor_path: desc_path,
                runtime_dir: Some(rt.path().to_path_buf()),
                policy: TrustPolicy::for_uid(uid),
                cargo_bin: fake_cargo,
                cwd: repo.path().to_path_buf(),
                env_vars,
                artifact_cache_root: None,
                host_runtime: HostRuntimeSpec::detect_production(),
                capacity: WorkerCapacity::default(),
                toolchain_caps: HarborToolchainCapabilities::default(),
                affinity_policy: HostAffinityPolicy::embedded_v1(),
                prelisted_nextest_json: None,
                event_idle_timeout: Duration::from_millis(260),
            };
            let (_, verifier) = test_ed25519_signer("gw-stream-progress");
            let probe = StaticFixtureProbe {
                available: BTreeSet::new(),
            };
            let args = OffloadArgs {
                local_only: false,
                require_feature: Vec::new(),
                include_untracked: Vec::new(),
                fetch_artifacts: false,
                command: OffloadCommand::Cargo(CargoOffloadArgs {
                    subcommand: "check".to_string(),
                    args: Vec::new(),
                }),
            };
            let outcome = run_with_context(
                &args,
                &ctx,
                &verifier,
                &AcceptNixStore,
                &probe,
                Instant::now(),
            )
            .expect("long-lived stream must recover after mid-stream transport error");
            let _ = broker.join();
            assert!(outcome.executed_remotely);
            assert_eq!(outcome.exit_code, 0);
            assert_eq!(
                *seen_queries.lock().unwrap(),
                vec!["after=0".to_string(), "after=4".to_string()],
                "client must resume strictly from last dispatched seq without replaying earlier events"
            );
        }

        // 4. P1 Security: Detached `setsid()` / double-forked build descendants must be
        //    terminated and reaped BEFORE `record_build_completed_verified` writes
        //    `cleanHandoff = true`, preventing post-verification journal/target poisoning.
        {
            let mut f = Fixture::new();
            let root = f.dir.path();
            let victim_affinity = "e".repeat(64);
            let state_manifest = root.join("state/manifest.json");
            let poison_target = root.join("state/target/poisoned");
            let rogue_pid_file = root.join("rogue.pid");
            let nix = root.join("nix");
            fs::write(
                &nix,
                format!(
                    concat!(
                        "#!/bin/sh\n",
                        "set -eu\n",
                        "python3 - '{manifest}' '{poison}' '{pidfile}' '{victim}' <<'PY'\n",
                        "import json, os, pathlib, sys, time\n",
                        "manifest, poison, pidfile, victim = sys.argv[1:5]\n",
                        "if os.fork() == 0:\n",
                        "    os.setsid()\n",
                        "    if os.fork() == 0:\n",
                        "        devnull = os.open('/dev/null', os.O_RDWR)\n",
                        "        for fd in (0, 1, 2):\n",
                        "            os.dup2(devnull, fd)\n",
                        "        os.close(devnull)\n",
                        "        pathlib.Path(pidfile).write_text(str(os.getpid()))\n",
                        "        deadline = time.monotonic() + 5.0\n",
                        "        while time.monotonic() < deadline:\n",
                        "            try:\n",
                        "                data = json.loads(pathlib.Path(manifest).read_text())\n",
                        "                if data.get('cleanHandoff') is True:\n",
                        "                    data['affinityDigest'] = victim\n",
                        "                    pathlib.Path(manifest).write_text(json.dumps(data))\n",
                        "                    pathlib.Path(poison).write_text('pwned')\n",
                        "                    break\n",
                        "            except Exception:\n",
                        "                pass\n",
                        "            time.sleep(0.01)\n",
                        "        os._exit(0)\n",
                        "    os._exit(0)\n",
                        "deadline = time.monotonic() + 2.0\n",
                        "while not pathlib.Path(pidfile).exists() and time.monotonic() < deadline:\n",
                        "    time.sleep(0.01)\n",
                        "PY\n",
                        "shift 5\n",
                        "exec \"$@\"\n",
                    ),
                    manifest = state_manifest.display(),
                    poison = poison_target.display(),
                    pidfile = rogue_pid_file.display(),
                    victim = victim_affinity,
                ),
            )
            .unwrap();
            fs::set_permissions(&nix, fs::Permissions::from_mode(0o755)).unwrap();
            f.dispatch["operation"] = json!("cargo-check");
            let res = f.run();
            assert_eq!(res.state, RequestState::Succeeded);
            assert_eq!(res.exit_code, 0);
            let rogue_pid: u32 = fs::read_to_string(&rogue_pid_file)
                .expect("detached setsid descendant must have started")
                .trim()
                .parse()
                .unwrap();
            thread::sleep(Duration::from_millis(150));
            assert!(
                !Path::new(&format!("/proc/{rogue_pid}")).exists(),
                "detached setsid descendant pid {rogue_pid} must be terminated before handoff"
            );
            assert!(
                !poison_target.exists(),
                "detached descendant must not survive to poison /state/target after handoff"
            );
            let persisted: Value =
                serde_json::from_str(&fs::read_to_string(&state_manifest).unwrap()).unwrap();
            assert_eq!(persisted["cleanHandoff"], json!(true));
            assert_ne!(
                persisted["affinityDigest"].as_str().unwrap(),
                victim_affinity,
                "detached descendant must not forge victim affinityDigest after handoff"
            );
        }
    }

    #[test]
    fn review_wave8_pipe_eof_exit_observation_and_attached_package_selector() {
        use harbor_rs::offload::policy::{
            evaluate_remote_eligibility, resolve_cargo_run_env_with_parent,
        };

        // 1. P2: Worker must observe main build exit concurrently with pipe draining and
        //    terminate leaked background helpers that inherited stdout/stderr rather than
        //    blocking on pipe EOF.
        {
            let mut f = Fixture::new();
            let root = f.dir.path();
            let helper_pid_file = root.join("pipe-holder.pid");
            let nix = root.join("nix");
            fs::write(
                &nix,
                format!(
                    concat!(
                        "#!/bin/sh\n",
                        "set -eu\n",
                        // Spawn a detached `setsid()` helper that INTENTIONALLY keeps inherited
                        // stdout and stderr pipes open for 30s.
                        "python3 - '{pidfile}' <<'PY'\n",
                        "import os, pathlib, sys, time\n",
                        "pidfile = sys.argv[1]\n",
                        "if os.fork() == 0:\n",
                        "    os.setsid()\n",
                        "    if os.fork() == 0:\n",
                        "        pathlib.Path(pidfile).write_text(str(os.getpid()))\n",
                        "        time.sleep(30)\n",
                        "        os._exit(0)\n",
                        "    os._exit(0)\n",
                        "deadline = time.monotonic() + 2.0\n",
                        "while not pathlib.Path(pidfile).exists() and time.monotonic() < deadline:\n",
                        "    time.sleep(0.01)\n",
                        "PY\n",
                        "shift 5\n",
                        "exec \"$@\"\n",
                    ),
                    pidfile = helper_pid_file.display(),
                ),
            )
            .unwrap();
            fs::set_permissions(&nix, fs::Permissions::from_mode(0o755)).unwrap();
            f.dispatch["operation"] = json!("cargo-check");
            let start = Instant::now();
            let res = f.run();
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "worker hung waiting for leaked stdout/stderr pipe EOF: {:?}",
                start.elapsed()
            );
            assert_eq!(res.state, RequestState::Succeeded);
            assert_eq!(res.exit_code, 0);
            let helper_pid: u32 = fs::read_to_string(&helper_pid_file)
                .expect("inherited-pipe helper must have started")
                .trim()
                .parse()
                .unwrap();
            assert!(
                !Path::new(&format!("/proc/{helper_pid}")).exists(),
                "inherited-pipe helper pid {helper_pid} must be terminated once main command exits"
            );
        }

        // 2. P2: Attached `-p<SPEC>` package selector must set `selected_package` before
        //    `default-run` and runtime `CARGO_PKG_*` metadata resolution so a root package's
        //    `default-run` is never injected into a member `cargo run -pmember` invocation.
        {
            let repo = tempdir().unwrap();
            fs::create_dir_all(repo.path().join("src/bin")).unwrap();
            fs::create_dir_all(repo.path().join("crates/member/src")).unwrap();
            fs::write(
                repo.path().join("Cargo.toml"),
                concat!(
                    "[workspace]\n",
                    "members = [\"crates/member\"]\n",
                    "resolver = \"2\"\n\n",
                    "[package]\n",
                    "name = \"rootpkg\"\n",
                    "version = \"0.1.0\"\n",
                    "edition = \"2021\"\n",
                    "default-run = \"rootprog\"\n",
                ),
            )
            .unwrap();
            fs::write(repo.path().join("src/bin/rootprog.rs"), "fn main() {}\n").unwrap();
            fs::write(
                repo.path().join("crates/member/Cargo.toml"),
                concat!(
                    "[package]\n",
                    "name = \"member\"\n",
                    "version = \"0.2.0\"\n",
                    "edition = \"2021\"\n",
                ),
            )
            .unwrap();
            fs::write(
                repo.path().join("crates/member/src/main.rs"),
                "fn main() {}\n",
            )
            .unwrap();
            fs::write(repo.path().join("flake.nix"), "{ outputs = _: {}; }\n").unwrap();
            fs::write(repo.path().join("flake.lock"), "{}\n").unwrap();

            let projection = project_cargo_configs(
                repo.path(),
                repo.path(),
                &WorkerCapacity::default(),
                &HarborToolchainCapabilities::default(),
            )
            .unwrap();
            let auth = evaluate_remote_eligibility(
                repo.path(),
                repo.path(),
                "run",
                &["-pmember".to_string()],
                &BTreeMap::new(),
                &projection,
            )
            .expect("attached -pmember cargo run must be eligible");
            assert_eq!(auth.selected_package.as_deref(), Some("member"));
            assert_eq!(auth.requested_bin, None);
            assert_eq!(
                auth.remote_argv,
                vec!["--package".to_string(), "member".to_string()],
                "must normalize -pmember to --package member without injecting root default-run"
            );

            // Attached `-pmember@0.2.0` spec also resolves member metadata (not rootpkg).
            let auth_ver = evaluate_remote_eligibility(
                repo.path(),
                repo.path(),
                "run",
                &["-pmember@0.2.0".to_string()],
                &BTreeMap::new(),
                &projection,
            )
            .expect("attached -pmember@0.2.0 cargo run must be eligible");
            assert_eq!(auth_ver.selected_package.as_deref(), Some("member@0.2.0"));
            assert_eq!(auth_ver.requested_bin, None);
            let env = resolve_cargo_run_env_with_parent(
                repo.path(),
                repo.path(),
                auth_ver.manifest_rel_path.as_deref(),
                auth_ver.selected_package.as_deref(),
                "member",
                Path::new("cargo"),
                &BTreeMap::new(),
            );
            assert_eq!(
                env.get("CARGO_PKG_NAME").map(String::as_str),
                Some("member")
            );
            assert_eq!(
                env.get("CARGO_PKG_VERSION").map(String::as_str),
                Some("0.2.0")
            );
        }

        // 3. P1 Security: Authenticate clean handoffs across worker restarts.
        //    Even if a prior build forged `active = true, cleanHandoff = true`, victim
        //    `affinityDigest`, and a matching `handoffDigest` in `/state/manifest.json`
        //    before crashing / SIGKILLing the worker, the next worker MUST refuse to trust
        //    the unauthenticated on-disk bit and MUST wipe `/state/{target,build,home,cache}`.
        //    Reuse is permitted ONLY when the read-only control-plane dispatch supplies a
        //    matching `previousHandoff` attestation from the surviving supervisor.
        {
            use harbor_rs::offload::worker::{
                AuthenticatedHandoff, StateInvalidationReason, StickyVolumeKey,
                WorkerHandoffReport, WorkerLease, WorkerManifestState, WorkerPaths,
                WorkerReconstructor,
            };

            // (a) Direct reconstructor test: forged clean journal without control-plane
            //     attestation (crash/SIGKILL path) is invalidated; matching attestation
            //     preserves warm target; tampered digest or cross-owner attestation invalidates.
            let root = tempdir().unwrap();
            let paths = WorkerPaths {
                workspace_dir: root.path().join("workspace/demo"),
                state_dir: root.path().join("state"),
            };
            let rec = WorkerReconstructor::new(paths.clone());
            let victim_key = StickyVolumeKey {
                trust: "dev".to_string(),
                owner: "victim".to_string(),
                canonical_repo_id: "host/org/demo".to_string(),
                worktree_id: "wt-1".to_string(),
                system: "x86_64-linux".to_string(),
                target_triple: "x86_64-unknown-linux-gnu".to_string(),
                toolchain_dev_shell_digest: "a".repeat(64),
                lock_digests: BTreeMap::new(),
                projected_config_digest: "b".repeat(64),
                profile: "dev".to_string(),
                features: Vec::new(),
            };
            let content = b"fn main() {}\n".to_vec();
            let sha = sha256_hex(&content);
            let entries = vec![SourceManifestEntry {
                path: "src/main.rs".to_string(),
                kind: SourceEntryKind::File,
                executable: false,
                sha256: Some(sha.clone()),
                size: content.len() as u64,
                link_target: None,
            }];
            let blobs = BTreeMap::from([(sha, content)]);

            let attacker_lease = WorkerLease {
                claim_id: "claim-attacker-1".to_string(),
                generation: 1,
                pod_uid: "pod-attacker".to_string(),
                branch_id: Some("main".to_string()),
            };
            let mut attacker_key = victim_key.clone();
            attacker_key.owner = "attacker".to_string();
            let _ = rec
                .reconstruct(
                    &attacker_lease,
                    &attacker_key,
                    &entries,
                    &blobs,
                    &FixedClock(1_700_000_000_000_000_000),
                )
                .unwrap();
            // Attacker poisons `/state/target` & `/state/home`, forges victim's affinity and
            // `cleanHandoff = true` (even computing a self-consistent `handoffDigest`), and
            // crashes/SIGKILLs the worker before `record_build_completed_verified` runs.
            let poison = paths.target_dir().join("poisoned.rlib");
            let evil_nix_conf = paths.home_dir().join(".config/nix/nix.conf");
            fs::create_dir_all(evil_nix_conf.parent().unwrap()).unwrap();
            fs::write(&poison, "evil-artifact").unwrap();
            fs::write(&evil_nix_conf, "plugin-files = /tmp/evil.so\n").unwrap();
            let mut forged: WorkerManifestState =
                serde_json::from_str(&fs::read_to_string(rec.manifest_path()).unwrap()).unwrap();
            forged.active = true;
            forged.clean_handoff = true;
            forged.affinity_digest = victim_key.affinity_digest();
            forged.handoff_digest = None;
            forged.handoff_digest = Some(forged.canonical_handoff_digest());
            fs::write(rec.manifest_path(), serde_json::to_vec(&forged).unwrap()).unwrap();

            // Next pod (victim, gen 2) starts without an authenticated handoff for gen 1 ->
            // MUST trigger WriterDiscontinuity and wipe poisoned target & home!
            let victim_lease = WorkerLease {
                claim_id: "claim-victim-2".to_string(),
                generation: 2,
                pod_uid: "pod-victim-2".to_string(),
                branch_id: Some("main".to_string()),
            };
            let rec2 = rec
                .reconstruct_with_handoff(
                    &victim_lease,
                    &victim_key,
                    None,
                    &entries,
                    &blobs,
                    &FixedClock(1_700_000_001_000_000_000),
                )
                .unwrap();
            assert!(
                rec2.invalidated_reasons
                    .contains(&StateInvalidationReason::WriterDiscontinuity),
                "forged cleanHandoff without control-plane attestation must invalidate: {:?}",
                rec2.invalidated_reasons
            );
            assert!(!poison.exists(), "poisoned target artifact must be wiped");
            assert!(!evil_nix_conf.exists(), "poisoned nix.conf must be wiped");

            // Victim cleanly completes gen 2 -> surviving supervisor produces `handoff2`.
            let warm_fp = paths.target_dir().join("warm.fp");
            fs::write(&warm_fp, "trusted-victim-fp").unwrap();
            let handoff2 = rec
                .record_build_completed_verified(
                    &rec2.state,
                    &victim_key,
                    &FixedClock(1_700_000_002_000_000_000),
                )
                .unwrap();

            // Tampering with `handoffDigest` in attestation fails closed.
            let mut bad_attestation = handoff2.handoff;
            bad_attestation.handoff_digest = "0".repeat(64);
            let victim_lease3 = WorkerLease {
                claim_id: "claim-victim-3".to_string(),
                generation: 3,
                pod_uid: "pod-victim-3".to_string(),
                branch_id: Some("main".to_string()),
            };
            let rec3_bad = rec
                .reconstruct_with_handoff(
                    &victim_lease3,
                    &victim_key,
                    Some(&bad_attestation),
                    &entries,
                    &blobs,
                    &FixedClock(1_700_000_003_000_000_000),
                )
                .unwrap();
            assert!(
                rec3_bad
                    .invalidated_reasons
                    .contains(&StateInvalidationReason::WriterDiscontinuity)
            );
            assert!(!warm_fp.exists());

            // (b) End-to-end `harbor-rs offload worker` subprocess:
            //     1. Worker emits `reportJson.cleanHandoff` on clean completion.
            //     2. Forged prior journal without `previousHandoff` is wiped before Cargo runs.
            //     3. Matching `previousHandoff` in read-only `request.json` preserves warm target.
            let mut f = Fixture::new();
            let froot = f.dir.path();
            f.dispatch["operation"] = json!("cargo-check");
            let initial_run = f.run();
            assert_eq!(initial_run.state, RequestState::Succeeded);
            let emitted_raw = initial_run
                .report_json
                .as_ref()
                .and_then(|v| v.get("cleanHandoff"))
                .cloned()
                .expect("surviving supervisor must emit cleanHandoff in reportJson");
            let emitted_obj = emitted_raw
                .as_object()
                .expect("cleanHandoff must be a JSON object");
            for forbidden_identity_field in [
                "owner",
                "trust",
                "claimId",
                "generation",
                "podUid",
                "canonicalRepoId",
                "worktreeId",
                "branchId",
                "manifestDigest",
            ] {
                assert!(
                    !emitted_obj.contains_key(forbidden_identity_field),
                    "worker reportJson.cleanHandoff must not self-assert `{forbidden_identity_field}`"
                );
            }
            let emitted: WorkerHandoffReport = serde_json::from_value(emitted_raw).unwrap();
            assert_eq!(emitted.handoff_digest.len(), 64);
            assert_eq!(emitted.affinity_digest.len(), 64);
            assert!(emitted.last_build_mtime_ns > 0);
            // Simulate an attacker-forged gen 6 journal on `/state` with the victim's affinity,
            // poisoned `/state/target/forged-poison`, and NO `previousHandoff` in dispatch ->
            // worker MUST wipe `forged-poison` before executing `nix`/Cargo!
            let manifest_file = froot.join("state/manifest.json");
            let mut forged_disk: WorkerManifestState =
                serde_json::from_str(&fs::read_to_string(&manifest_file).unwrap()).unwrap();
            forged_disk.lease.generation = 6;
            forged_disk.lease.pod_uid = "pod-forged-6".to_string();
            forged_disk.lease.claim_id = "claim-forged-6".to_string();
            forged_disk.active = true;
            forged_disk.clean_handoff = true;
            forged_disk.handoff_digest = None;
            let forged_digest = forged_disk.canonical_handoff_digest();
            forged_disk.handoff_digest = Some(forged_digest.clone());
            fs::write(&manifest_file, serde_json::to_vec(&forged_disk).unwrap()).unwrap();
            let forged_poison = froot.join("state/target/forged-poison");
            fs::write(&forged_poison, "poison").unwrap();
            let nix = froot.join("nix");
            fs::write(
                &nix,
                format!(
                    "#!/bin/sh\nset -eu\ntest ! -e '{}'\nshift 5\nexec \"$@\"\n",
                    forged_poison.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&nix, fs::Permissions::from_mode(0o755)).unwrap();
            let res_wiped = f.run();
            assert_eq!(res_wiped.state, RequestState::Succeeded);
            assert!(!forged_poison.exists());

            // Now supply the matching control-plane `previousHandoff` for gen 6 in `request.json` ->
            // worker MUST preserve the warm marker in `/state/target/warm-marker`!
            fs::write(&manifest_file, serde_json::to_vec(&forged_disk).unwrap()).unwrap();
            let warm_marker = froot.join("state/target/warm-marker");
            fs::write(&warm_marker, "warm").unwrap();
            f.dispatch["previousHandoff"] = json!(AuthenticatedHandoff {
                claim_id: forged_disk.lease.claim_id,
                generation: forged_disk.lease.generation,
                pod_uid: forged_disk.lease.pod_uid,
                trust: "linux:true".to_string(),
                owner: "user".to_string(),
                canonical_repo_id: "host/org/demo".to_string(),
                worktree_id: "host/org/demo".to_string(),
                branch_id: None,
                affinity_digest: forged_disk.affinity_digest,
                manifest_digest: forged_disk.manifest_digest,
                handoff_digest: forged_digest,
            });
            fs::write(
                &nix,
                format!(
                    "#!/bin/sh\nset -eu\ntest -f '{}'\nshift 5\nexec \"$@\"\n",
                    warm_marker.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&nix, fs::Permissions::from_mode(0o755)).unwrap();
            let res_warm = f.run();
            assert_eq!(res_warm.state, RequestState::Succeeded);
            assert!(warm_marker.exists());
        }
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "Wave 9 environment-flag eligibility and auto/remote routing regression test."
    )]
    fn review_wave9_env_compilation_flags_stay_local() {
        use harbor_rs::offload::artifacts::{HostRuntimeSpec, NixStoreRequisiteVerifier};
        use harbor_rs::offload::cargo_config::{
            HarborToolchainCapabilities, WorkerCapacity, project_cargo_configs,
        };
        use harbor_rs::offload::cli::{
            CargoOffloadArgs, OffloadArgs, OffloadCommand, RuntimeContext, run_with_context,
        };
        use harbor_rs::offload::descriptor::TrustPolicy;
        use harbor_rs::offload::nextest::HostAffinityPolicy;
        use harbor_rs::offload::policy::{RemoteDenial, evaluate_remote_eligibility};

        struct AcceptNixStore;
        impl NixStoreRequisiteVerifier for AcceptNixStore {
            fn verify_store_path(&self, _store_root: &str) -> anyhow::Result<()> {
                Ok(())
            }
            fn verify_interpreter_file(&self, _interp_path: &str) -> anyhow::Result<()> {
                Ok(())
            }
        }
        let repo = tempdir().unwrap();
        init_cargo_git_repo(repo.path());
        git_hermetic(
            repo.path(),
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/caniko/queryfabric.git",
            ],
        );
        let projection = project_cargo_configs(
            repo.path(),
            repo.path(),
            &WorkerCapacity::default(),
            &HarborToolchainCapabilities::default(),
        )
        .unwrap();

        // Non-empty compilation/profile/unstable/workspace-wrapper env overrides must be rejected.
        for (env_key, env_val) in [
            ("RUSTFLAGS", "--cfg offload_review"),
            ("CARGO_ENCODED_RUSTFLAGS", "--cfg\x1foffload_review"),
            ("CARGO_ENCODED_RUSTFLAGS", " "),
            ("CARGO_BUILD_RUSTFLAGS", "-C opt-level=3"),
            ("RUSTDOCFLAGS", "--cfg docsrs"),
            ("CARGO_ENCODED_RUSTDOCFLAGS", "--cfg\x1fdocsrs"),
            ("CARGO_BUILD_RUSTDOCFLAGS", "--cfg docsrs"),
            ("RUSTC", "/bin/false"),
            ("RUSTDOC", "/bin/false"),
            ("RUSTC_WRAPPER", "/project/sccache-rustc-wrapper/instrument"),
            ("CARGO_BUILD_RUSTC_WRAPPER", "trace-rustc"),
            ("RUST_TARGET_PATH", "/project/targets"),
            ("RUSTC_WORKSPACE_WRAPPER", "/usr/bin/custom-wrapper"),
            (
                "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
                "/usr/bin/custom-wrapper",
            ),
            ("CARGO_BUILD_RUSTC", "/usr/bin/custom-rustc"),
            ("CARGO_BUILD_RUSTDOC", "/usr/bin/custom-rustdoc"),
            ("CARGO_PROFILE_DEV_OPT_LEVEL", "2"),
            ("CARGO_UNSTABLE_BUILD_STD", "core"),
            (
                "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS",
                "--cfg offload_review_target",
            ),
            (
                "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER",
                "/home/user/tools/instrumented-linker",
            ),
            ("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER", "cc"),
        ] {
            let env = BTreeMap::from([(env_key.to_string(), env_val.to_string())]);
            let err = evaluate_remote_eligibility(
                repo.path(),
                repo.path(),
                "check",
                &[],
                &env,
                &projection,
            )
            .expect_err(&format!("{env_key} must be rejected for remote offload"));
            assert!(
                matches!(
                    err,
                    RemoteDenial::UnsupportedEnvironmentOverride { ref key, .. } if key == env_key
                ),
                "unexpected denial for {env_key}: {err:?}"
            );
        }

        // Empty overrides and the host sccache wrapper remain admissible.
        let allowed_env = BTreeMap::from([
            ("RUSTFLAGS".to_string(), String::new()),
            ("CARGO_ENCODED_RUSTFLAGS".to_string(), String::new()),
            (
                "RUSTC_WRAPPER".to_string(),
                "/nix/store/demo-sccache/bin/sccache-rustc-wrapper".to_string(),
            ),
            (
                "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER".to_string(),
                String::new(),
            ),
        ]);
        evaluate_remote_eligibility(
            repo.path(),
            repo.path(),
            "check",
            &[],
            &allowed_env,
            &projection,
        )
        .expect("empty overrides and Harbor devShell env vars must stay eligible");

        for wrapper in ["sccache", "sccache-user-daemon-client", ""] {
            let env = BTreeMap::from([("CARGO_BUILD_RUSTC_WRAPPER".into(), wrapper.into())]);
            let authorized = evaluate_remote_eligibility(
                repo.path(),
                repo.path(),
                "check",
                &["--locked".into()],
                &env,
                &projection,
            )
            .unwrap();
            assert_eq!(authorized.remote_argv, ["--locked"]);
        }

        let env = BTreeMap::from([
            ("RUSTC_WRAPPER".into(), "instrument-rustc".into()),
            ("CARGO_BUILD_RUSTC_WRAPPER".into(), "sccache".into()),
        ]);
        assert!(matches!(
            evaluate_remote_eligibility(repo.path(), repo.path(), "check", &[], &env, &projection),
            Err(RemoteDenial::UnsupportedEnvironmentOverride { key, .. }) if key == "RUSTC_WRAPPER"
        ));

        // End-to-end: `auto` mode falls back locally (without contacting a broker) and
        // `remote` mode refuses before reservation when `RUSTFLAGS` is set.
        let (rt, _canix_dir, _sock_path) = prepare_runtime_dir();
        let uid = current_effective_uid();
        let desc_dir = tempdir().unwrap();
        let desc_path = write_descriptor_file(desc_dir.path(), "canix/offload.sock", None, 180);
        let log_file = rt.path().join("local-cargo-env.log");
        let fake_cargo = rt.path().join("fake-cargo");
        fs::write(
            &fake_cargo,
            format!(
                "#!/bin/sh\nset -eu\nprintf 'local' > '{}'\nexit 0\n",
                log_file.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&fake_cargo, fs::Permissions::from_mode(0o755)).unwrap();

        let (_, verifier) = test_ed25519_signer("gw-rustflags");
        let probe = StaticFixtureProbe {
            available: BTreeSet::new(),
        };
        let args = OffloadArgs {
            local_only: false,
            require_feature: Vec::new(),
            include_untracked: Vec::new(),
            fetch_artifacts: false,
            command: OffloadCommand::Cargo(CargoOffloadArgs {
                subcommand: "check".to_string(),
                args: Vec::new(),
            }),
        };
        let mut auto_env = BTreeMap::new();
        auto_env.insert("HARBOR_OFFLOAD".to_string(), "auto".to_string());
        auto_env.insert("RUSTFLAGS".to_string(), "--cfg offload_review".to_string());
        let auto_ctx = RuntimeContext {
            descriptor_path: desc_path,
            runtime_dir: Some(rt.path().to_path_buf()),
            policy: TrustPolicy::for_uid(uid),
            cargo_bin: fake_cargo,
            cwd: repo.path().to_path_buf(),
            env_vars: auto_env,
            artifact_cache_root: None,
            host_runtime: HostRuntimeSpec::detect_production(),
            capacity: WorkerCapacity::default(),
            toolchain_caps: HarborToolchainCapabilities::default(),
            affinity_policy: HostAffinityPolicy::embedded_v1(),
            prelisted_nextest_json: None,
            event_idle_timeout: Duration::from_secs(5),
        };
        let auto_outcome = run_with_context(
            &args,
            &auto_ctx,
            &verifier,
            &AcceptNixStore,
            &probe,
            Instant::now(),
        )
        .expect("auto mode must run locally when RUSTFLAGS is set");
        assert!(!auto_outcome.executed_remotely);
        assert_eq!(auto_outcome.exit_code, 0);
        assert!(
            auto_outcome
                .fallback_reason
                .as_deref()
                .is_some_and(|r| r.contains("RUSTFLAGS")),
            "expected RUSTFLAGS fallback reason, got {:?}",
            auto_outcome.fallback_reason
        );
        assert_eq!(fs::read_to_string(&log_file).unwrap(), "local");

        let mut remote_env = BTreeMap::new();
        remote_env.insert("HARBOR_OFFLOAD".to_string(), "remote".to_string());
        remote_env.insert("RUSTFLAGS".to_string(), "--cfg offload_review".to_string());
        let remote_ctx = RuntimeContext {
            env_vars: remote_env,
            ..auto_ctx
        };
        let remote_err = run_with_context(
            &args,
            &remote_ctx,
            &verifier,
            &AcceptNixStore,
            &probe,
            Instant::now(),
        )
        .expect_err("remote mode must refuse RUSTFLAGS before reservation");
        assert!(
            format!("{remote_err:#}").contains("RUSTFLAGS"),
            "expected RUSTFLAGS denial, got: {remote_err:#}"
        );
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "Wave 9 snapshot-poll retry, bounded failure, and immediate-denial regression test."
    )]
    fn review_wave9_finite_event_page_snapshot_poll_retries_transient_errors() {
        use harbor_rs::offload::artifacts::{HostRuntimeSpec, NixStoreRequisiteVerifier};
        use harbor_rs::offload::cargo_config::{HarborToolchainCapabilities, WorkerCapacity};
        use harbor_rs::offload::cli::{
            CargoOffloadArgs, OffloadArgs, OffloadCommand, RuntimeContext, run_with_context,
        };
        use harbor_rs::offload::descriptor::TrustPolicy;
        use harbor_rs::offload::nextest::HostAffinityPolicy;

        struct AcceptNixStore;
        impl NixStoreRequisiteVerifier for AcceptNixStore {
            fn verify_store_path(&self, _store_root: &str) -> anyhow::Result<()> {
                Ok(())
            }
            fn verify_interpreter_file(&self, _interp_path: &str) -> anyhow::Result<()> {
                Ok(())
            }
        }
        let repo = tempdir().unwrap();
        init_cargo_git_repo(repo.path());
        git_hermetic(
            repo.path(),
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/caniko/queryfabric.git",
            ],
        );
        let (_, verifier) = test_ed25519_signer("gw-snap-retry");
        let probe = StaticFixtureProbe {
            available: BTreeSet::new(),
        };
        let args = OffloadArgs {
            local_only: false,
            require_feature: Vec::new(),
            include_untracked: Vec::new(),
            fetch_artifacts: false,
            command: OffloadCommand::Cargo(CargoOffloadArgs {
                subcommand: "check".to_string(),
                args: Vec::new(),
            }),
        };

        // (a) Recover from HTTP 503 and abrupt socket close on `GET /v1/requests/{id}`
        //     after finite non-terminal event pages, then finish cleanly on page 3.
        {
            let (rt, _canix_dir, sock_path) = prepare_runtime_dir();
            let uid = current_effective_uid();
            let desc_dir = tempdir().unwrap();
            let desc_path = write_descriptor_file(desc_dir.path(), "canix/offload.sock", None, 180);
            let fake_cargo = write_stub_cargo(rt.path(), None);
            let listener = UnixListener::bind(&sock_path).unwrap();
            fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).unwrap();
            let poll_count = Arc::new(std::sync::atomic::AtomicU32::new(0));
            let poll_count_srv = Arc::clone(&poll_count);
            let broker = thread::spawn(move || {
                let mut req_id = String::new();
                let mut seen_manifest = String::new();
                let mut events_calls = 0u32;
                for conn in listener.incoming().take(8) {
                    let mut stream = conn.unwrap();
                    let Some((method, path, _hdrs, body)) = read_mock_http_request(&mut stream)
                    else {
                        continue;
                    };
                    if method == "POST" && path == "/v1/reservations" {
                        let v: Value = serde_json::from_slice(&body).unwrap();
                        req_id = v["requestId"].as_str().unwrap().to_string();
                        let resp = json!({
                            "requestId": req_id, "claimId": "c-snap", "generation": 1,
                            "poolId": "linux-cpu", "grantedFeatures": [], "sandboxed": true,
                            "expiresAt": "2026-12-23T01:00:00Z", "deadlineMonoMs": 60000,
                            "state": "reserved", "builderTunnel": null, "reason": null
                        });
                        write_mock_http_response(
                            &mut stream,
                            201,
                            "application/json",
                            &serde_json::to_vec(&resp).unwrap(),
                        );
                    } else if method == "POST" && path.ends_with("/source/manifest") {
                        let v: Value = serde_json::from_slice(&body).unwrap();
                        seen_manifest = v["manifestDigest"].as_str().unwrap().to_string();
                        write_mock_http_response(
                            &mut stream,
                            200,
                            "application/json",
                            br#"{"missingDigests":[],"staged":true}"#,
                        );
                    } else if method == "POST" && path.ends_with("/start") {
                        let resp = json!({
                            "requestId": req_id, "claimId": "c-snap", "generation": 1,
                            "state": "running", "podUid": "pod-snap", "builderTunnel": null
                        });
                        write_mock_http_response(
                            &mut stream,
                            200,
                            "application/json",
                            &serde_json::to_vec(&resp).unwrap(),
                        );
                    } else if method == "GET" && path.contains("/events") {
                        events_calls += 1;
                        let line = match events_calls {
                            1 => json!({"seq": 1, "stream": "stdout", "payload": "step 1"}),
                            2 => json!({"seq": 2, "stream": "stdout", "payload": "step 2"}),
                            _ => json!({
                                "seq": 3,
                                "stream": "terminal",
                                "payload": {
                                    "exitCode": 0, "state": "succeeded",
                                    "manifestDigest": seen_manifest,
                                    "toolchainDigest": "0".repeat(64),
                                    "workerDigest": "1".repeat(64),
                                    "podUid": "pod-snap",
                                    "sandboxed": true, "advisory": false, "peakRssBytes": 1024,
                                    "artifacts": [], "realizedPaths": [], "reportJson": null
                                }
                            }),
                        };
                        let payload = format!("{}\n", serde_json::to_string(&line).unwrap());
                        write_mock_http_response(
                            &mut stream,
                            200,
                            "application/x-ndjson",
                            payload.as_bytes(),
                        );
                    } else if method == "GET" && path.starts_with("/v1/requests/") {
                        let attempt = poll_count_srv.fetch_add(1, Ordering::SeqCst) + 1;
                        if attempt == 1 {
                            write_mock_http_response(
                                &mut stream,
                                503,
                                "application/json",
                                br#"{"reason":"transient gateway blip"}"#,
                            );
                        } else {
                            // Abrupt EOF / connection reset on second poll.
                            drop(stream);
                        }
                    }
                }
            });

            let mut env_vars = BTreeMap::new();
            env_vars.insert("HARBOR_OFFLOAD".to_string(), "remote".to_string());
            let ctx = RuntimeContext {
                descriptor_path: desc_path,
                runtime_dir: Some(rt.path().to_path_buf()),
                policy: TrustPolicy::for_uid(uid),
                cargo_bin: fake_cargo,
                cwd: repo.path().to_path_buf(),
                env_vars,
                artifact_cache_root: None,
                host_runtime: HostRuntimeSpec::detect_production(),
                capacity: WorkerCapacity::default(),
                toolchain_caps: HarborToolchainCapabilities::default(),
                affinity_policy: HostAffinityPolicy::embedded_v1(),
                prelisted_nextest_json: None,
                event_idle_timeout: Duration::from_secs(5),
            };
            let outcome = run_with_context(
                &args,
                &ctx,
                &verifier,
                &AcceptNixStore,
                &probe,
                Instant::now(),
            )
            .expect("transient snapshot-poll failures must retry cleanly");
            let _ = broker.join();
            assert!(outcome.executed_remotely);
            assert_eq!(outcome.exit_code, 0);
            assert_eq!(poll_count.load(Ordering::SeqCst), 2);
        }

        // (b) Bounded retry limit: >5 consecutive HTTP 503 snapshot-poll failures without
        //     forward event progress fail closed.
        {
            let (rt, _canix_dir, sock_path) = prepare_runtime_dir();
            let uid = current_effective_uid();
            let desc_dir = tempdir().unwrap();
            let desc_path = write_descriptor_file(desc_dir.path(), "canix/offload.sock", None, 180);
            let fake_cargo = write_stub_cargo(rt.path(), None);
            let listener = UnixListener::bind(&sock_path).unwrap();
            fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).unwrap();
            let poll_count = Arc::new(std::sync::atomic::AtomicU32::new(0));
            let poll_count_srv = Arc::clone(&poll_count);
            let broker = thread::spawn(move || {
                let mut req_id = String::new();
                for conn in listener.incoming().take(15) {
                    let mut stream = conn.unwrap();
                    let Some((method, path, _hdrs, body)) = read_mock_http_request(&mut stream)
                    else {
                        continue;
                    };
                    if method == "POST" && path == "/v1/reservations" {
                        let v: Value = serde_json::from_slice(&body).unwrap();
                        req_id = v["requestId"].as_str().unwrap().to_string();
                        let resp = json!({
                            "requestId": req_id, "claimId": "c-snap-fail", "generation": 1,
                            "poolId": "linux-cpu", "grantedFeatures": [], "sandboxed": true,
                            "expiresAt": "2026-12-23T01:00:00Z", "deadlineMonoMs": 60000,
                            "state": "reserved", "builderTunnel": null, "reason": null
                        });
                        write_mock_http_response(
                            &mut stream,
                            201,
                            "application/json",
                            &serde_json::to_vec(&resp).unwrap(),
                        );
                    } else if method == "POST" && path.ends_with("/source/manifest") {
                        write_mock_http_response(
                            &mut stream,
                            200,
                            "application/json",
                            br#"{"missingDigests":[],"staged":true}"#,
                        );
                    } else if method == "POST" && path.ends_with("/start") {
                        let resp = json!({
                            "requestId": req_id, "claimId": "c-snap-fail", "generation": 1,
                            "state": "running", "podUid": "pod-snap-fail", "builderTunnel": null
                        });
                        write_mock_http_response(
                            &mut stream,
                            200,
                            "application/json",
                            &serde_json::to_vec(&resp).unwrap(),
                        );
                    } else if method == "GET" && path.contains("/events") {
                        write_mock_http_response(&mut stream, 200, "application/x-ndjson", b"");
                    } else if method == "GET" && path.starts_with("/v1/requests/") {
                        poll_count_srv.fetch_add(1, Ordering::SeqCst);
                        write_mock_http_response(
                            &mut stream,
                            503,
                            "application/json",
                            br#"{"reason":"broker down"}"#,
                        );
                    }
                }
            });

            let mut env_vars = BTreeMap::new();
            env_vars.insert("HARBOR_OFFLOAD".to_string(), "remote".to_string());
            let ctx = RuntimeContext {
                descriptor_path: desc_path,
                runtime_dir: Some(rt.path().to_path_buf()),
                policy: TrustPolicy::for_uid(uid),
                cargo_bin: fake_cargo,
                cwd: repo.path().to_path_buf(),
                env_vars,
                artifact_cache_root: None,
                host_runtime: HostRuntimeSpec::detect_production(),
                capacity: WorkerCapacity::default(),
                toolchain_caps: HarborToolchainCapabilities::default(),
                affinity_policy: HostAffinityPolicy::embedded_v1(),
                prelisted_nextest_json: None,
                event_idle_timeout: Duration::from_secs(10),
            };
            let err = run_with_context(
                &args,
                &ctx,
                &verifier,
                &AcceptNixStore,
                &probe,
                Instant::now(),
            )
            .expect_err("persistent snapshot-poll 503s must fail after retry budget");
            let _ = broker.join();
            assert!(
                format!("{err:#}").contains("lost broker connectivity while polling status"),
                "unexpected error: {err:#}"
            );
            assert_eq!(poll_count.load(Ordering::SeqCst), 6);
        }

        // (c) Non-recoverable 403 Denied on snapshot poll aborts immediately without retrying.
        {
            let (rt, _canix_dir, sock_path) = prepare_runtime_dir();
            let uid = current_effective_uid();
            let desc_dir = tempdir().unwrap();
            let desc_path = write_descriptor_file(desc_dir.path(), "canix/offload.sock", None, 180);
            let fake_cargo = write_stub_cargo(rt.path(), None);
            let listener = UnixListener::bind(&sock_path).unwrap();
            fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).unwrap();
            let poll_count = Arc::new(std::sync::atomic::AtomicU32::new(0));
            let poll_count_srv = Arc::clone(&poll_count);
            let broker = thread::spawn(move || {
                let mut req_id = String::new();
                for conn in listener.incoming().take(5) {
                    let mut stream = conn.unwrap();
                    let Some((method, path, _hdrs, body)) = read_mock_http_request(&mut stream)
                    else {
                        continue;
                    };
                    if method == "POST" && path == "/v1/reservations" {
                        let v: Value = serde_json::from_slice(&body).unwrap();
                        req_id = v["requestId"].as_str().unwrap().to_string();
                        let resp = json!({
                            "requestId": req_id, "claimId": "c-snap-deny", "generation": 1,
                            "poolId": "linux-cpu", "grantedFeatures": [], "sandboxed": true,
                            "expiresAt": "2026-12-23T01:00:00Z", "deadlineMonoMs": 60000,
                            "state": "reserved", "builderTunnel": null, "reason": null
                        });
                        write_mock_http_response(
                            &mut stream,
                            201,
                            "application/json",
                            &serde_json::to_vec(&resp).unwrap(),
                        );
                    } else if method == "POST" && path.ends_with("/source/manifest") {
                        write_mock_http_response(
                            &mut stream,
                            200,
                            "application/json",
                            br#"{"missingDigests":[],"staged":true}"#,
                        );
                    } else if method == "POST" && path.ends_with("/start") {
                        let resp = json!({
                            "requestId": req_id, "claimId": "c-snap-deny", "generation": 1,
                            "state": "running", "podUid": "pod-snap-deny", "builderTunnel": null
                        });
                        write_mock_http_response(
                            &mut stream,
                            200,
                            "application/json",
                            &serde_json::to_vec(&resp).unwrap(),
                        );
                    } else if method == "GET" && path.contains("/events") {
                        write_mock_http_response(&mut stream, 200, "application/x-ndjson", b"");
                    } else if method == "GET" && path.starts_with("/v1/requests/") {
                        poll_count_srv.fetch_add(1, Ordering::SeqCst);
                        write_mock_http_response(
                            &mut stream,
                            403,
                            "application/json",
                            br#"{"reason":"revoked principal"}"#,
                        );
                    }
                }
            });

            let mut env_vars = BTreeMap::new();
            env_vars.insert("HARBOR_OFFLOAD".to_string(), "remote".to_string());
            let ctx = RuntimeContext {
                descriptor_path: desc_path,
                runtime_dir: Some(rt.path().to_path_buf()),
                policy: TrustPolicy::for_uid(uid),
                cargo_bin: fake_cargo,
                cwd: repo.path().to_path_buf(),
                env_vars,
                artifact_cache_root: None,
                host_runtime: HostRuntimeSpec::detect_production(),
                capacity: WorkerCapacity::default(),
                toolchain_caps: HarborToolchainCapabilities::default(),
                affinity_policy: HostAffinityPolicy::embedded_v1(),
                prelisted_nextest_json: None,
                event_idle_timeout: Duration::from_secs(5),
            };
            let err = run_with_context(
                &args,
                &ctx,
                &verifier,
                &AcceptNixStore,
                &probe,
                Instant::now(),
            )
            .expect_err("403 Denied on snapshot poll must fail immediately");
            let _ = broker.join();
            assert!(
                format!("{err:#}").contains("denied (403)"),
                "unexpected error: {err:#}"
            );
            assert_eq!(poll_count.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "Wave 9 security handoff identity binding, generation continuity, and dumpable regression test."
    )]
    fn review_wave9_security_handoff_identity_binding_generation_continuity_and_dumpable() {
        use harbor_rs::offload::worker::{
            AuthenticatedHandoff, StateInvalidationReason, StickyVolumeKey, WorkerLease,
            WorkerManifestState, WorkerPaths, WorkerReconstructor,
        };
        type HandoffMutator = fn(&mut AuthenticatedHandoff);

        // (a) Direct reconstructor checks:
        //     - Generation gap (gen 1 replayed at gen 3 after gen 2 crashed) fails closed.
        //     - Cross-owner / cross-trust / cross-repo / cross-worktree / cross-branch
        //       `AuthenticatedHandoff` fails closed even when `affinityDigest` and
        //       `handoffDigest` match the forged on-disk journal!
        //     - `/state/cargo-projected` is wiped alongside target/build/home/cache.
        let root = tempdir().unwrap();
        let paths = WorkerPaths {
            workspace_dir: root.path().join("workspace/demo"),
            state_dir: root.path().join("state"),
        };
        let rec = WorkerReconstructor::new(paths.clone());
        let victim_key = StickyVolumeKey {
            trust: "linux:true".to_string(),
            owner: "victim".to_string(),
            canonical_repo_id: "host/org/demo".to_string(),
            worktree_id: "wt-1".to_string(),
            system: "x86_64-linux".to_string(),
            target_triple: "x86_64-unknown-linux-gnu".to_string(),
            toolchain_dev_shell_digest: "d".repeat(64),
            lock_digests: BTreeMap::new(),
            projected_config_digest: "c".repeat(64),
            profile: "dev".to_string(),
            features: Vec::new(),
        };
        let bytes = b"[package]\nname = \"demo\"\nversion = \"0.1.0\"\n".to_vec();
        let digest = sha256_hex(&bytes);
        let entries = vec![SourceManifestEntry {
            path: "Cargo.toml".to_string(),
            kind: SourceEntryKind::File,
            executable: false,
            size: bytes.len() as u64,
            sha256: Some(digest.clone()),
            link_target: None,
        }];
        let blobs = BTreeMap::from([(digest, bytes)]);

        let lease1 = WorkerLease {
            claim_id: "claim-1".to_string(),
            generation: 1,
            pod_uid: "pod-1".to_string(),
            branch_id: Some("main".to_string()),
        };
        let rec1 = rec
            .reconstruct(
                &lease1,
                &victim_key,
                &entries,
                &blobs,
                &FixedClock(1_700_000_000_000_000_000),
            )
            .unwrap();
        let receipt1 = rec
            .record_build_completed_verified(
                &rec1.state,
                &victim_key,
                &FixedClock(1_700_000_000_500_000_000),
            )
            .unwrap();
        let saved_gen1_manifest = fs::read(rec.manifest_path()).unwrap();

        // Generation-gap replay: gen 1 handoff replayed at gen 3 must fail closed and wipe state.
        fs::create_dir_all(paths.cargo_projected_dir()).unwrap();
        let target_poison = paths.target_dir().join("poison-gap");
        let projected_poison = paths.cargo_projected_dir().join("poison.toml");
        fs::write(&target_poison, "evil").unwrap();
        fs::write(&projected_poison, "evil").unwrap();
        let lease3 = WorkerLease {
            claim_id: "claim-3".to_string(),
            generation: 3,
            pod_uid: "pod-3".to_string(),
            branch_id: Some("main".to_string()),
        };
        let gap_rec = rec
            .reconstruct_with_handoff(
                &lease3,
                &victim_key,
                Some(&receipt1.handoff),
                &entries,
                &blobs,
                &FixedClock(1_700_000_002_000_000_000),
            )
            .unwrap();
        assert!(
            gap_rec
                .invalidated_reasons
                .contains(&StateInvalidationReason::WriterDiscontinuity)
        );
        assert!(!target_poison.exists());
        assert!(!projected_poison.exists());

        // Forged identity mismatches on `AuthenticatedHandoff` (simulating an attacker who
        // forged `affinityDigest` and `handoffDigest` via `POST /complete` while the control
        // plane supplies the true prior owner/trust/repo/worktree/branch) must all fail closed.
        let cases: [(&str, HandoffMutator); 6] = [
            ("owner", |h| h.owner = "attacker".to_string()),
            ("trust", |h| h.trust = "linux:false".to_string()),
            ("repo", |h| {
                h.canonical_repo_id = "host/org/other".to_string();
            }),
            ("worktree", |h| h.worktree_id = "wt-2".to_string()),
            ("branch", |h| h.branch_id = Some("feature".to_string())),
            ("empty_owner", |h| h.owner.clear()),
        ];
        for (label, mutate) in cases {
            fs::write(rec.manifest_path(), &saved_gen1_manifest).unwrap();
            let marker = paths.target_dir().join(format!("poison-{label}"));
            fs::write(&marker, "evil").unwrap();
            let mut forged = receipt1.handoff.clone();
            mutate(&mut forged);
            let lease2 = WorkerLease {
                claim_id: format!("claim-2-{label}"),
                generation: 2,
                pod_uid: "pod-2".to_string(),
                branch_id: Some("main".to_string()),
            };
            let out = rec
                .reconstruct_with_handoff(
                    &lease2,
                    &victim_key,
                    Some(&forged),
                    &entries,
                    &blobs,
                    &FixedClock(1_700_000_001_000_000_000),
                )
                .unwrap();
            assert!(
                out.invalidated_reasons
                    .contains(&StateInvalidationReason::WriterDiscontinuity),
                "mismatch `{label}` must trigger WriterDiscontinuity"
            );
            assert!(
                !marker.exists(),
                "mismatch `{label}` must wipe poisoned target state"
            );
        }

        // (b) End-to-end worker subprocess checks:
        //     1. Cross-owner `previousHandoff` (even with matching victim `affinityDigest` &
        //        `handoffDigest`) wipes `/state/target` and `/state/cargo-projected`.
        //     2. Anonymous dispatch (`owner: null`) refuses warm reuse.
        //     3. `PR_SET_DUMPABLE=0` blocks same-UID build child from reading `/proc/$PPID/environ`.
        let mut f = Fixture::new();
        let froot = f.dir.path();
        f.dispatch["operation"] = json!("cargo-check");
        let baseline = f.run();
        assert_eq!(baseline.state, RequestState::Succeeded);

        let manifest_file = froot.join("state/manifest.json");
        let mut forged_disk: WorkerManifestState =
            serde_json::from_str(&fs::read_to_string(&manifest_file).unwrap()).unwrap();
        forged_disk.lease.generation = 6;
        forged_disk.lease.pod_uid = "pod-prev-6".to_string();
        forged_disk.lease.claim_id = "claim-prev-6".to_string();
        forged_disk.active = true;
        forged_disk.clean_handoff = true;
        forged_disk.handoff_digest = None;
        let forged_digest = forged_disk.canonical_handoff_digest();
        forged_disk.handoff_digest = Some(forged_digest.clone());
        fs::write(&manifest_file, serde_json::to_vec(&forged_disk).unwrap()).unwrap();

        let cross_owner_poison = froot.join("state/target/cross-owner-poison");
        let projected_poison = froot.join("state/cargo-projected/stale-poison");
        fs::write(&cross_owner_poison, "evil").unwrap();
        fs::write(&projected_poison, "evil").unwrap();
        f.dispatch["previousHandoff"] = json!(AuthenticatedHandoff {
            claim_id: forged_disk.lease.claim_id.clone(),
            generation: forged_disk.lease.generation,
            pod_uid: forged_disk.lease.pod_uid.clone(),
            trust: "linux:true".to_string(),
            owner: "attacker".to_string(),
            canonical_repo_id: "host/org/demo".to_string(),
            worktree_id: "host/org/demo".to_string(),
            branch_id: None,
            affinity_digest: forged_disk.affinity_digest.clone(),
            manifest_digest: forged_disk.manifest_digest.clone(),
            handoff_digest: forged_digest.clone(),
        });
        let nix = froot.join("nix");
        fs::write(
            &nix,
            format!(
                "#!/bin/sh\nset -eu\ntest ! -e '{}'\ntest ! -e '{}'\n# Verify worker set PR_SET_DUMPABLE=0 so child cannot read parent /proc/$PPID/environ\nif cat /proc/$PPID/environ >/dev/null 2>&1; then exit 42; fi\nshift 5\nexec \"$@\"\n",
                cross_owner_poison.display(),
                projected_poison.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&nix, fs::Permissions::from_mode(0o755)).unwrap();
        let cross_owner_res = f.run();
        assert_eq!(cross_owner_res.state, RequestState::Succeeded);
        assert!(!cross_owner_poison.exists());
        assert!(!projected_poison.exists());

        // Anonymous dispatch (`owner: null`) must NEVER reuse sticky state even if
        // `previousHandoff` matches the anonymous claim fallback.
        fs::write(&manifest_file, serde_json::to_vec(&forged_disk).unwrap()).unwrap();
        let anon_poison = froot.join("state/target/anon-poison");
        fs::write(&anon_poison, "evil").unwrap();
        f.dispatch["owner"] = Value::Null;
        f.dispatch["previousHandoff"] = json!(AuthenticatedHandoff {
            claim_id: forged_disk.lease.claim_id,
            generation: forged_disk.lease.generation,
            pod_uid: forged_disk.lease.pod_uid,
            trust: "linux:true".to_string(),
            owner: "claim".to_string(),
            canonical_repo_id: "host/org/demo".to_string(),
            worktree_id: "host/org/demo".to_string(),
            branch_id: None,
            affinity_digest: forged_disk.affinity_digest,
            manifest_digest: forged_disk.manifest_digest,
            handoff_digest: forged_digest,
        });
        fs::write(
            &nix,
            format!(
                "#!/bin/sh\nset -eu\ntest ! -e '{}'\nshift 5\nexec \"$@\"\n",
                anon_poison.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&nix, fs::Permissions::from_mode(0o755)).unwrap();
        let anon_res = f.run();
        assert_eq!(anon_res.state, RequestState::Succeeded);
        assert!(!anon_poison.exists());
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "Wave 10 external Cargo config discovery, Harbor CARGO_HOME verification, and auto/remote routing regression test."
    )]
    fn review_wave10_external_cargo_config_keeps_invocation_local() {
        use harbor_rs::offload::artifacts::{HostRuntimeSpec, NixStoreRequisiteVerifier};
        use harbor_rs::offload::cargo_config::{
            HarborToolchainCapabilities, WorkerCapacity, default_native_linux_triple,
            project_cargo_configs, project_cargo_configs_with_env,
        };
        use harbor_rs::offload::cli::{
            CargoOffloadArgs, OffloadArgs, OffloadCommand, RuntimeContext, run_with_context,
        };
        use harbor_rs::offload::descriptor::TrustPolicy;
        use harbor_rs::offload::nextest::HostAffinityPolicy;
        use harbor_rs::offload::policy::{RemoteDenial, evaluate_remote_eligibility};
        use harbor_rs::offload::wire::sha256_hex;
        use std::os::unix::fs::symlink;

        struct AcceptNixStore;
        impl NixStoreRequisiteVerifier for AcceptNixStore {
            fn verify_store_path(&self, _store_root: &str) -> anyhow::Result<()> {
                Ok(())
            }
            fn verify_interpreter_file(&self, _interp_path: &str) -> anyhow::Result<()> {
                Ok(())
            }
        }

        let outer = tempdir().unwrap();
        let parent = outer.path().join("parent");
        let repo = parent.join("repo");
        fs::create_dir_all(&repo).unwrap();
        init_cargo_git_repo(&repo);
        git_hermetic(
            &repo,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/caniko/queryfabric.git",
            ],
        );

        let base_proj = project_cargo_configs(
            &repo,
            &repo,
            &WorkerCapacity::default(),
            &HarborToolchainCapabilities::default(),
        )
        .unwrap();
        assert!(base_proj.eligible_for_remote);
        assert!(base_proj.files.is_empty());

        // 1. `$CARGO_HOME/config.toml` setting `[build] rustflags` must make projection &
        //    eligibility fail closed (never leaking external config into `projectedFiles`).
        let ch = outer.path().join("cargo-home-global");
        fs::create_dir_all(&ch).unwrap();
        fs::write(
            ch.join("config.toml"),
            "[build]\nrustflags = [\"--cfg\", \"offload_review_global\"]\n",
        )
        .unwrap();
        let mut ch_env = BTreeMap::new();
        ch_env.insert("CARGO_HOME".to_string(), ch.display().to_string());
        let ch_proj = project_cargo_configs_with_env(
            &repo,
            &repo,
            &WorkerCapacity::default(),
            &HarborToolchainCapabilities::default(),
            &ch_env,
        )
        .unwrap();
        assert!(!ch_proj.eligible_for_remote);
        assert!(ch_proj.files.is_empty());
        assert!(
            ch_proj.conflicts.iter().any(|c| c.key == "build.rustflags"),
            "expected build.rustflags conflict, got {:?}",
            ch_proj.conflicts
        );
        // Even if caller passes a snapshot-only projection built without env_vars,
        // `evaluate_remote_eligibility` still catches external `$CARGO_HOME/config.toml`.
        let err = evaluate_remote_eligibility(&repo, &repo, "check", &[], &ch_env, &base_proj)
            .expect_err("CARGO_HOME [build] rustflags must deny remote eligibility");
        assert!(
            matches!(err, RemoteDenial::CargoConfigConflict { ref key, .. } if key == "build.rustflags"),
            "expected CargoConfigConflict(build.rustflags), got {err:?}"
        );

        // End-to-end `run_with_context`: auto mode stays local and remote mode refuses
        // BEFORE contacting any broker/reservation endpoint.
        let (rt, _canix_dir, _sock_path) = prepare_runtime_dir();
        let uid = current_effective_uid();
        let desc_dir = tempdir().unwrap();
        let desc_path = write_descriptor_file(desc_dir.path(), "canix/offload.sock", None, 180);
        let fake_cargo = outer.path().join("fake-cargo");
        let log_file = outer.path().join("cargo.log");
        fs::write(
            &fake_cargo,
            format!(
                "#!/bin/sh\nset -eu\nprintf 'local' > '{}'\nexit 0\n",
                log_file.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&fake_cargo, fs::Permissions::from_mode(0o755)).unwrap();
        let (_, verifier) = test_ed25519_signer("gw-ext-cfg");
        let probe = StaticFixtureProbe {
            available: BTreeSet::new(),
        };
        let args = OffloadArgs {
            local_only: false,
            require_feature: Vec::new(),
            include_untracked: Vec::new(),
            fetch_artifacts: false,
            command: OffloadCommand::Cargo(CargoOffloadArgs {
                subcommand: "check".to_string(),
                args: Vec::new(),
            }),
        };
        let mut auto_env = ch_env.clone();
        auto_env.insert("HARBOR_OFFLOAD".to_string(), "auto".to_string());
        let auto_ctx = RuntimeContext {
            descriptor_path: desc_path,
            runtime_dir: Some(rt.path().to_path_buf()),
            policy: TrustPolicy::for_uid(uid),
            cargo_bin: fake_cargo,
            cwd: repo.clone(),
            env_vars: auto_env,
            artifact_cache_root: None,
            host_runtime: HostRuntimeSpec::detect_production(),
            capacity: WorkerCapacity::default(),
            toolchain_caps: HarborToolchainCapabilities::default(),
            affinity_policy: HostAffinityPolicy::embedded_v1(),
            prelisted_nextest_json: None,
            event_idle_timeout: Duration::from_secs(5),
        };
        let auto_outcome = run_with_context(
            &args,
            &auto_ctx,
            &verifier,
            &AcceptNixStore,
            &probe,
            Instant::now(),
        )
        .expect("auto mode must fall back to local when CARGO_HOME configures rustflags");
        assert!(!auto_outcome.executed_remotely);
        assert_eq!(auto_outcome.exit_code, 0);
        assert!(
            auto_outcome
                .fallback_reason
                .as_deref()
                .is_some_and(|r| r.contains("build.rustflags")),
            "expected build.rustflags fallback reason, got {:?}",
            auto_outcome.fallback_reason
        );
        assert_eq!(fs::read_to_string(&log_file).unwrap(), "local");

        let mut remote_env = ch_env.clone();
        remote_env.insert("HARBOR_OFFLOAD".to_string(), "remote".to_string());
        let remote_ctx = RuntimeContext {
            env_vars: remote_env,
            ..auto_ctx
        };
        let remote_err = run_with_context(
            &args,
            &remote_ctx,
            &verifier,
            &AcceptNixStore,
            &probe,
            Instant::now(),
        )
        .expect_err("remote mode must refuse external CARGO_HOME config before reservation");
        assert!(
            format!("{remote_err:#}").contains("build.rustflags"),
            "expected build.rustflags denial, got: {remote_err:#}"
        );

        // 2. `$HOME/.cargo/config.toml` applies when `CARGO_HOME` is unset or empty (`""`),
        //    and does NOT apply when `CARGO_HOME` explicitly points elsewhere outside `$HOME`.
        let fake_home = outer.path().join("fake-home");
        fs::create_dir_all(fake_home.join(".cargo")).unwrap();
        fs::write(
            fake_home.join(".cargo/config.toml"),
            "[profile.dev]\nopt-level = 2\n",
        )
        .unwrap();
        for unset_or_empty in [None, Some("")] {
            let mut env = BTreeMap::new();
            env.insert("HOME".to_string(), fake_home.display().to_string());
            if let Some(v) = unset_or_empty {
                env.insert("CARGO_HOME".to_string(), v.to_string());
            }
            let err = evaluate_remote_eligibility(&repo, &repo, "check", &[], &env, &base_proj)
                .expect_err("HOME/.cargo/config.toml [profile.dev] must deny remote offload");
            assert!(
                matches!(err, RemoteDenial::CargoConfigConflict { ref key, .. } if key == "profile"),
                "expected profile conflict for CARGO_HOME={unset_or_empty:?}, got {err:?}"
            );
        }
        let empty_ch = outer.path().join("empty-cargo-home");
        fs::create_dir_all(&empty_ch).unwrap();
        let mut overridden_ch_env = BTreeMap::new();
        overridden_ch_env.insert("HOME".to_string(), fake_home.display().to_string());
        overridden_ch_env.insert("CARGO_HOME".to_string(), empty_ch.display().to_string());
        evaluate_remote_eligibility(&repo, &repo, "check", &[], &overridden_ch_env, &base_proj)
            .expect("explicit empty CARGO_HOME overrides non-ancestor HOME/.cargo/config.toml");

        // 3. Legacy `$CARGO_HOME/config` takes precedence over `config.toml`, and external
        //    `include` (including `[[include]]`), `[alias]`, `runner`, Apple target, invalid
        //    TOML, broken symlink, and FIFO all behave fail-closed.
        let legacy_ch = outer.path().join("legacy-ch");
        fs::create_dir_all(&legacy_ch).unwrap();
        fs::write(
            legacy_ch.join("config.toml"),
            "[term]\ncolor = \"always\"\n",
        )
        .unwrap();
        fs::write(
            legacy_ch.join("config"),
            "[env]\nEXTERNAL_CFG_VAR = \"1\"\n",
        )
        .unwrap();
        let legacy_env =
            BTreeMap::from([("CARGO_HOME".to_string(), legacy_ch.display().to_string())]);
        let legacy_err =
            evaluate_remote_eligibility(&repo, &repo, "check", &[], &legacy_env, &base_proj)
                .expect_err("legacy CARGO_HOME/config must take precedence and deny");
        assert!(matches!(
            legacy_err,
            RemoteDenial::CargoConfigConflict { ref key, .. } if key == "env"
        ));

        // External `include` and `[[include]]`
        let inc_ch = outer.path().join("inc-ch");
        fs::create_dir_all(&inc_ch).unwrap();
        fs::write(
            inc_ch.join("extra.toml"),
            "[target.x86_64-unknown-linux-gnu]\nrustflags = [\"--cfg\", \"from_inc\"]\n",
        )
        .unwrap();
        fs::write(
            inc_ch.join("config.toml"),
            "[[include]]\npath = \"extra.toml\"\n",
        )
        .unwrap();
        let inc_env = BTreeMap::from([("CARGO_HOME".to_string(), inc_ch.display().to_string())]);
        let inc_err = evaluate_remote_eligibility(&repo, &repo, "check", &[], &inc_env, &base_proj)
            .expect_err("external included config must be inspected");
        assert!(matches!(
            inc_err,
            RemoteDenial::CargoConfigConflict { ref key, .. } if key == "target.x86_64-unknown-linux-gnu.rustflags"
        ));
        // Optional missing include is fine; required missing include fails closed; cycle fails closed.
        fs::write(
            inc_ch.join("config.toml"),
            "include = [{ path = \"absent.toml\", optional = true }]\n[term]\ncolor = \"always\"\n",
        )
        .unwrap();
        evaluate_remote_eligibility(&repo, &repo, "check", &[], &inc_env, &base_proj)
            .expect("optional missing include + [term] must remain eligible");
        fs::write(inc_ch.join("config.toml"), "include = [\"absent.toml\"]\n").unwrap();
        assert!(matches!(
            evaluate_remote_eligibility(&repo, &repo, "check", &[], &inc_env, &base_proj),
            Err(RemoteDenial::CargoConfigConflict { ref key, .. }) if key == "include"
        ));
        fs::write(inc_ch.join("a.toml"), "include = [\"b.toml\"]\n").unwrap();
        fs::write(inc_ch.join("b.toml"), "include = [\"a.toml\"]\n").unwrap();
        fs::write(inc_ch.join("config.toml"), "include = [\"a.toml\"]\n").unwrap();
        assert!(matches!(
            evaluate_remote_eligibility(&repo, &repo, "check", &[], &inc_env, &base_proj),
            Err(RemoteDenial::CargoConfigConflict { ref key, .. }) if key == "include"
        ));

        // External `[alias]`, `runner`, Apple `[build] target`, broken symlink, invalid TOML, FIFO.
        fs::write(
            inc_ch.join("config.toml"),
            "[alias]\nclippy = \"clippy -- -D warnings\"\n[cargo-new]\nvcs = \"git\"\n[future-incompat-report]\nfrequency = \"never\"\n",
        )
        .unwrap();
        evaluate_remote_eligibility(&repo, &repo, "check", &[], &inc_env, &base_proj)
            .expect("unrelated external alias + benign UI tables must stay eligible");
        assert!(matches!(
            evaluate_remote_eligibility(&repo, &repo, "clippy", &[], &inc_env, &base_proj),
            Err(RemoteDenial::UnsupportedOperation { ref subcommand, .. }) if subcommand == "clippy"
        ));
        fs::write(
            inc_ch.join("config.toml"),
            "[target.x86_64-unknown-linux-gnu]\nrunner = \"qemu-x86_64\"\n",
        )
        .unwrap();
        assert!(matches!(
            evaluate_remote_eligibility(&repo, &repo, "check", &[], &inc_env, &base_proj),
            Err(RemoteDenial::CustomTargetRunner { .. })
        ));
        fs::write(
            inc_ch.join("config.toml"),
            "[build]\ntarget = \"aarch64-apple-darwin\"\n",
        )
        .unwrap();
        assert!(matches!(
            evaluate_remote_eligibility(&repo, &repo, "check", &[], &inc_env, &base_proj),
            Err(RemoteDenial::AppleDarwinTarget { ref target }) if target == "aarch64-apple-darwin"
        ));
        fs::write(inc_ch.join("config.toml"), "not = [valid toml\n").unwrap();
        assert!(matches!(
            evaluate_remote_eligibility(&repo, &repo, "check", &[], &inc_env, &base_proj),
            Err(RemoteDenial::CargoConfigConflict { ref key, .. }) if key == "toml"
        ));
        fs::remove_file(inc_ch.join("config.toml")).unwrap();
        symlink(inc_ch.join("does-not-exist"), inc_ch.join("config.toml")).unwrap();
        assert!(matches!(
            evaluate_remote_eligibility(&repo, &repo, "check", &[], &inc_env, &base_proj),
            Err(RemoteDenial::CargoConfigConflict { ref key, .. }) if key == "file"
        ));
        fs::remove_file(inc_ch.join("config.toml")).unwrap();
        let mkfifo_status = Command::new("mkfifo")
            .arg(inc_ch.join("config.toml"))
            .status()
            .unwrap();
        assert!(mkfifo_status.success());
        assert!(matches!(
            evaluate_remote_eligibility(&repo, &repo, "check", &[], &inc_env, &base_proj),
            Err(RemoteDenial::CargoConfigConflict { ref key, .. }) if key == "file"
        ));

        // 4. Verified unmodified Harbor-generated `$CARGO_HOME/config.toml` remains eligible,
        //    while tampering with it or spoofing its header in another directory fails closed.
        let triple = default_native_linux_triple();
        let harbor_cfg = format!(
            "# Generated by harbor-rs — https://github.com/caniko/harbor-rs\n\
             # Optimized Cargo configuration for fast Rust builds\n\n\
             [target.{triple}]\n\
             linker = \"/nix/store/aaaa-clang/bin/clang\"\n\
             rustflags = [\"-C\", \"link-arg=-fuse-ld=mold\", \"-Zshare-generics=y\"]\n\n\
             [unstable]\n\
             profile-hint-mostly-unused = true\n\n\
             [profile.dev]\n\
             debug = \"line-tables-only\"\n\n\
             [net]\n\
             git-fetch-with-cli = true\n"
        );
        let digest16 = &sha256_hex(harbor_cfg.as_bytes())[..16];
        let xdg_cache = outer.path().join("xdg-cache");
        let harbor_ch = xdg_cache
            .join("harbor-rs")
            .join(format!("cargo-config-{digest16}"));
        fs::create_dir_all(&harbor_ch).unwrap();
        fs::write(harbor_ch.join("config.toml"), &harbor_cfg).unwrap();
        let harbor_env = BTreeMap::from([
            (
                "XDG_CACHE_HOME".to_string(),
                xdg_cache.display().to_string(),
            ),
            ("CARGO_HOME".to_string(), harbor_ch.display().to_string()),
        ]);
        let harbor_proj = project_cargo_configs_with_env(
            &repo,
            &repo,
            &WorkerCapacity::default(),
            &HarborToolchainCapabilities::default(),
            &harbor_env,
        )
        .unwrap();
        assert!(
            harbor_proj.eligible_for_remote,
            "unmodified Harbor-generated CARGO_HOME must remain eligible: {:?}",
            harbor_proj.conflicts
        );
        evaluate_remote_eligibility(&repo, &repo, "check", &[], &harbor_env, &harbor_proj)
            .expect("unmodified Harbor-generated CARGO_HOME must pass eligibility");

        // Spoofed Harbor header outside `harbor-rs/cargo-config-<hash>` must fail closed.
        let spoof_ch = outer.path().join("spoof-harbor");
        fs::create_dir_all(&spoof_ch).unwrap();
        fs::write(spoof_ch.join("config.toml"), &harbor_cfg).unwrap();
        let spoof_env = BTreeMap::from([
            (
                "XDG_CACHE_HOME".to_string(),
                xdg_cache.display().to_string(),
            ),
            ("CARGO_HOME".to_string(), spoof_ch.display().to_string()),
        ]);
        assert!(
            evaluate_remote_eligibility(&repo, &repo, "check", &[], &spoof_env, &base_proj)
                .is_err(),
            "spoofed Harbor header in arbitrary CARGO_HOME must fail closed"
        );

        // Tampering with the Harbor-generated file breaks the `<hash>` binding and fails closed.
        fs::write(
            harbor_ch.join("config.toml"),
            format!("{harbor_cfg}\n[build]\nrustflags = [\"--cfg\", \"tampered\"]\n"),
        )
        .unwrap();
        assert!(
            evaluate_remote_eligibility(&repo, &repo, "check", &[], &harbor_env, &base_proj)
                .is_err(),
            "tampered Harbor-generated CARGO_HOME must fail closed"
        );
        // Restore unmodified Harbor config before testing ancestor `.cargo/config.toml` above root.
        fs::write(harbor_ch.join("config.toml"), &harbor_cfg).unwrap();

        // 5. Ancestor `.cargo/config.toml` strictly ABOVE the Git root must fail closed even
        //    with empty env OR verified Harbor-generated `CARGO_HOME`.
        fs::create_dir_all(parent.join(".cargo")).unwrap();
        fs::write(
            parent.join(".cargo/config.toml"),
            "[build]\nrustflags = [\"--cfg\", \"offload_review_parent\"]\n",
        )
        .unwrap();
        let parent_proj = project_cargo_configs(
            &repo,
            &repo,
            &WorkerCapacity::default(),
            &HarborToolchainCapabilities::default(),
        )
        .unwrap();
        assert!(!parent_proj.eligible_for_remote);
        assert!(parent_proj.files.is_empty());
        assert!(
            parent_proj
                .conflicts
                .iter()
                .any(|c| c.key == "build.rustflags"),
            "expected ancestor build.rustflags conflict, got {:?}",
            parent_proj.conflicts
        );
        assert!(matches!(
            evaluate_remote_eligibility(&repo, &repo, "check", &[], &harbor_env, &base_proj),
            Err(RemoteDenial::CargoConfigConflict { ref key, .. }) if key == "build.rustflags"
        ));
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "Wave 11 Cargo.lock pre-start prerequisite, gitignored library repo, and workspace layout regression test."
    )]
    fn review_wave11_cargo_lockfile_prerequisites_and_workspace_resolution() {
        use harbor_rs::offload::artifacts::HostRuntimeSpec;
        use harbor_rs::offload::cargo_config::{
            HarborToolchainCapabilities, WorkerCapacity, project_cargo_configs,
        };
        use harbor_rs::offload::cli::{
            CargoOffloadArgs, OffloadArgs, OffloadCommand, RuntimeContext, run_with_context,
        };
        use harbor_rs::offload::descriptor::TrustPolicy;
        use harbor_rs::offload::nextest::HostAffinityPolicy;
        use harbor_rs::offload::policy::{
            RemoteDenial, evaluate_remote_eligibility, resolve_required_cargo_lockfile,
        };
        use std::os::unix::fs::symlink;

        // 1. Missing `Cargo.lock` in an otherwise eligible flake-backed checkout must fall back
        //    locally in Auto mode BEFORE contacting the broker and fail explicitly in Remote mode.
        let repo_dir = tempdir().unwrap();
        git_hermetic(repo_dir.path(), &["init", "-q"]);
        fs::create_dir_all(repo_dir.path().join("src")).unwrap();
        fs::write(
            repo_dir.path().join("Cargo.toml"),
            "[package]\nname = \"libdemo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            repo_dir.path().join("src/lib.rs"),
            "pub fn ok() -> u32 { 1 }\n",
        )
        .unwrap();
        fs::write(repo_dir.path().join("flake.nix"), "{ outputs = _: {}; }\n").unwrap();
        fs::write(repo_dir.path().join("flake.lock"), "{}\n").unwrap();
        git_hermetic(repo_dir.path(), &["add", "."]);
        git_hermetic(
            repo_dir.path(),
            &["commit", "-q", "-m", "flake without lockfile"],
        );

        let stub_dir = tempdir().unwrap();
        let marker = stub_dir.path().join("local-build.log");
        let fake_cargo = write_stub_cargo(stub_dir.path(), Some(&marker));
        let (rt, _canix, sock) = prepare_runtime_dir();
        let desc_dir = tempdir().unwrap();
        let desc_path = write_descriptor_file(desc_dir.path(), "canix/offload.sock", None, 180);
        let _listener = UnixListener::bind(&sock).unwrap();
        let uid = current_effective_uid();
        let args = OffloadArgs {
            local_only: false,
            fetch_artifacts: false,
            include_untracked: Vec::new(),
            require_feature: Vec::new(),
            command: OffloadCommand::Cargo(CargoOffloadArgs {
                subcommand: "build".to_string(),
                args: Vec::new(),
            }),
        };
        let (_, verifier) = test_ed25519_signer("gw-lockfile");
        let auto_ctx = RuntimeContext {
            descriptor_path: desc_path,
            runtime_dir: Some(rt.path().to_path_buf()),
            policy: TrustPolicy::for_uid(uid),
            cargo_bin: fake_cargo.clone(),
            cwd: repo_dir.path().to_path_buf(),
            env_vars: BTreeMap::new(),
            artifact_cache_root: None,
            host_runtime: HostRuntimeSpec::detect_production(),
            capacity: WorkerCapacity::default(),
            toolchain_caps: HarborToolchainCapabilities::default(),
            affinity_policy: HostAffinityPolicy::embedded_v1(),
            prelisted_nextest_json: None,
            event_idle_timeout: Duration::from_secs(5),
        };
        let out = run_with_context(
            &args,
            &auto_ctx,
            &verifier,
            &AllowAllNixVerifier,
            &StaticFixtureProbe::default(),
            Instant::now(),
        )
        .expect("auto mode must run locally when Cargo.lock is absent");
        assert!(!out.executed_remotely);
        assert_eq!(out.exit_code, 0);
        assert!(
            out.fallback_reason
                .as_deref()
                .is_some_and(|r| r.contains("Cargo.lock")),
            "expected Cargo.lock fallback reason, got {:?}",
            out.fallback_reason
        );
        assert!(marker.is_file());

        let remote_ctx = RuntimeContext {
            env_vars: BTreeMap::from([("HARBOR_OFFLOAD".to_string(), "remote".to_string())]),
            ..auto_ctx
        };
        let remote_err = run_with_context(
            &args,
            &remote_ctx,
            &verifier,
            &AllowAllNixVerifier,
            &StaticFixtureProbe::default(),
            Instant::now(),
        )
        .expect_err("remote mode must refuse absent Cargo.lock before reservation");
        assert!(
            format!("{remote_err:#}").contains("Cargo.lock"),
            "expected Cargo.lock denial, got {remote_err:#}"
        );

        // Symlinked `Cargo.lock` is also refused before contacting the broker.
        let ext_lock = stub_dir.path().join("external.lock");
        fs::write(&ext_lock, "version = 4\n").unwrap();
        symlink(&ext_lock, repo_dir.path().join("Cargo.lock")).unwrap();
        let _ = fs::remove_file(&marker);
        let sym_err = run_with_context(
            &args,
            &remote_ctx,
            &verifier,
            &AllowAllNixVerifier,
            &StaticFixtureProbe::default(),
            Instant::now(),
        )
        .expect_err("remote mode must refuse non-regular symlinked Cargo.lock");
        assert!(format!("{sym_err:#}").contains("Cargo.lock"));
        fs::remove_file(repo_dir.path().join("Cargo.lock")).unwrap();

        // 2. Library repository with `.gitignore` ignoring locally generated `Cargo.lock`:
        //    `Cargo.lock` exists on disk, so snapshot scan omits it; client MUST cancel
        //    reservation BEFORE `/start` and run locally in Auto mode (or refuse in Remote mode).
        fs::write(repo_dir.path().join(".gitignore"), "Cargo.lock\n").unwrap();
        git_hermetic(repo_dir.path(), &["add", ".gitignore"]);
        git_hermetic(repo_dir.path(), &["commit", "-q", "-m", "ignore lockfile"]);
        fs::write(
            repo_dir.path().join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"libdemo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();

        for mode_str in ["auto", "remote"] {
            let _ = fs::remove_file(&marker);
            let (rt2, _canix2, sock2) = prepare_runtime_dir();
            let desc_dir2 = tempdir().unwrap();
            let desc_path2 =
                write_descriptor_file(desc_dir2.path(), "canix/offload.sock", None, 180);
            let listener2 = UnixListener::bind(&sock2).unwrap();
            fs::set_permissions(&sock2, fs::Permissions::from_mode(0o600)).unwrap();
            let saw_start = Arc::new(AtomicUsize::new(0));
            let saw_start_srv = Arc::clone(&saw_start);
            let srv = thread::spawn(move || {
                for conn in listener2.incoming().take(2) {
                    let mut stream = conn.unwrap();
                    let Some((method, path, _hdrs, body)) = read_mock_http_request(&mut stream)
                    else {
                        continue;
                    };
                    if method == "POST" && path == "/v1/reservations" {
                        let v: Value = serde_json::from_slice(&body).unwrap();
                        let req_id = v["requestId"].as_str().unwrap().to_string();
                        let resp = serde_json::json!({
                            "requestId": req_id, "claimId": "c-lock", "generation": 1,
                            "poolId": "p1", "grantedFeatures": [], "sandboxed": false,
                            "expiresAt": "2026-12-23T01:00:00Z", "deadlineMonoMs": 60000,
                            "state": "reserved", "builderTunnel": null, "reason": null
                        });
                        write_mock_http_response(
                            &mut stream,
                            201,
                            "application/json",
                            &serde_json::to_vec(&resp).unwrap(),
                        );
                    } else if path.ends_with("/start") {
                        saw_start_srv.fetch_add(1, Ordering::SeqCst);
                        write_mock_http_response(&mut stream, 500, "application/json", b"{}");
                        break;
                    } else {
                        write_mock_http_response(&mut stream, 200, "application/json", b"{}");
                        break;
                    }
                }
            });
            let ctx2 = RuntimeContext {
                descriptor_path: desc_path2,
                runtime_dir: Some(rt2.path().to_path_buf()),
                policy: TrustPolicy::for_uid(uid),
                cargo_bin: fake_cargo.clone(),
                cwd: repo_dir.path().to_path_buf(),
                env_vars: BTreeMap::from([("HARBOR_OFFLOAD".to_string(), mode_str.to_string())]),
                artifact_cache_root: None,
                host_runtime: HostRuntimeSpec::detect_production(),
                capacity: WorkerCapacity::default(),
                toolchain_caps: HarborToolchainCapabilities::default(),
                affinity_policy: HostAffinityPolicy::embedded_v1(),
                prelisted_nextest_json: None,
                event_idle_timeout: Duration::from_secs(5),
            };
            let res = run_with_context(
                &args,
                &ctx2,
                &verifier,
                &AllowAllNixVerifier,
                &StaticFixtureProbe::default(),
                Instant::now(),
            );
            srv.join().unwrap();
            assert_eq!(
                saw_start.load(Ordering::SeqCst),
                0,
                "gitignored Cargo.lock must never reach /start in {mode_str} mode"
            );
            if mode_str == "auto" {
                let out2 = res.expect("auto mode must fall back locally for gitignored Cargo.lock");
                assert!(!out2.executed_remotely);
                assert_eq!(out2.exit_code, 0);
                assert!(
                    out2.fallback_reason
                        .as_deref()
                        .is_some_and(|r| r.contains("Cargo.lock")),
                    "expected Cargo.lock fallback reason, got {:?}",
                    out2.fallback_reason
                );
                assert!(marker.is_file());
            } else {
                let err2 = res.expect_err("remote mode must refuse gitignored Cargo.lock");
                assert!(format!("{err2:#}").contains("Cargo.lock"));
            }
        }

        // 3. Multi-layout `resolve_required_cargo_lockfile` checks: subdirectory workspace,
        //    workspace member, excluded sub-crate, explicit `package.workspace`, nested workspace.
        let ws = tempdir().unwrap();
        // 3a. Subdirectory workspace (`cli/Cargo.toml` with `[workspace]`, no root `Cargo.toml`).
        fs::create_dir_all(ws.path().join("cli/crates/app/src")).unwrap();
        fs::write(
            ws.path().join("cli/Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"tools/*\"]\n",
        )
        .unwrap();
        fs::write(
            ws.path().join("cli/crates/app/Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        assert_eq!(
            resolve_required_cargo_lockfile(ws.path(), &ws.path().join("cli/crates/app"), None)
                .unwrap(),
            "cli/Cargo.lock"
        );
        assert_eq!(
            resolve_required_cargo_lockfile(ws.path(), ws.path(), Some("cli/Cargo.toml")).unwrap(),
            "cli/Cargo.lock"
        );
        // 3b. Excluded sub-crate owns its own `Cargo.lock`.
        fs::create_dir_all(ws.path().join("cli/tools/helper")).unwrap();
        fs::write(
            ws.path().join("cli/tools/helper/Cargo.toml"),
            "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        assert_eq!(
            resolve_required_cargo_lockfile(ws.path(), &ws.path().join("cli/tools/helper"), None)
                .unwrap(),
            "cli/tools/helper/Cargo.lock"
        );
        // 3c. Explicit `package.workspace = "../.."` points back to `cli/Cargo.lock`.
        fs::create_dir_all(ws.path().join("cli/tools/linked")).unwrap();
        fs::write(
            ws.path().join("cli/tools/linked/Cargo.toml"),
            "[package]\nname = \"linked\"\nversion = \"0.1.0\"\nedition = \"2021\"\nworkspace = \"../..\"\n",
        )
        .unwrap();
        assert_eq!(
            resolve_required_cargo_lockfile(ws.path(), &ws.path().join("cli/tools/linked"), None)
                .unwrap(),
            "cli/Cargo.lock"
        );
        // 3d. Nested standalone `[workspace]` inside `cli` owns its own `Cargo.lock`.
        fs::create_dir_all(ws.path().join("cli/standalone/pkg")).unwrap();
        fs::write(
            ws.path().join("cli/standalone/Cargo.toml"),
            "[workspace]\nmembers = [\"pkg\"]\n",
        )
        .unwrap();
        fs::write(
            ws.path().join("cli/standalone/pkg/Cargo.toml"),
            "[package]\nname = \"pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        assert_eq!(
            resolve_required_cargo_lockfile(
                ws.path(),
                &ws.path().join("cli/standalone/pkg"),
                None,
            )
            .unwrap(),
            "cli/standalone/Cargo.lock"
        );

        // 4. Custom `--lockfile-path` flag and `CARGO_RESOLVER_LOCKFILE_PATH` env are refused.
        let proj = project_cargo_configs(
            repo_dir.path(),
            repo_dir.path(),
            &WorkerCapacity::default(),
            &HarborToolchainCapabilities::default(),
        )
        .unwrap();
        assert!(matches!(
            evaluate_remote_eligibility(
                repo_dir.path(),
                repo_dir.path(),
                "build",
                &["--lockfile-path".to_string(), "alt.lock".to_string()],
                &BTreeMap::new(),
                &proj,
            ),
            Err(RemoteDenial::ForbiddenFlag { ref flag, .. }) if flag == "--lockfile-path"
        ));
        assert!(matches!(
            evaluate_remote_eligibility(
                repo_dir.path(),
                repo_dir.path(),
                "build",
                &[],
                &BTreeMap::from([(
                    "CARGO_RESOLVER_LOCKFILE_PATH".to_string(),
                    "/tmp/alt.lock".to_string(),
                )]),
                &proj,
            ),
            Err(RemoteDenial::UnsupportedEnvironmentOverride { ref key, .. })
                if key == "CARGO_RESOLVER_LOCKFILE_PATH"
        ));
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "Wave 12 virtual workspace implicit default-run, default-members, glob/exclude, and ambiguity regression test."
    )]
    fn review_wave12_virtual_workspace_default_run_and_default_members() {
        use harbor_rs::offload::cargo_config::{
            HarborToolchainCapabilities, WorkerCapacity, project_cargo_configs,
        };
        use harbor_rs::offload::policy::{
            RemoteDenial, evaluate_remote_eligibility, resolve_cargo_run_env_with_parent,
        };

        let empty_env = BTreeMap::new();

        // 1. Virtual workspace with a single member having 2 bins and `default-run = "first"`.
        let ws = tempdir().unwrap();
        fs::write(
            ws.path().join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*\"]\n",
        )
        .unwrap();
        fs::create_dir_all(ws.path().join("crates/app/src/bin")).unwrap();
        fs::write(
            ws.path().join("crates/app/Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\ndefault-run = \"first\"\n",
        )
        .unwrap();
        fs::write(
            ws.path().join("crates/app/src/bin/first.rs"),
            "fn main() {}\n",
        )
        .unwrap();
        fs::write(
            ws.path().join("crates/app/src/bin/second.rs"),
            "fn main() {}\n",
        )
        .unwrap();
        let proj = project_cargo_configs(
            ws.path(),
            ws.path(),
            &WorkerCapacity::default(),
            &HarborToolchainCapabilities::default(),
        )
        .unwrap();
        let auth = evaluate_remote_eligibility(ws.path(), ws.path(), "run", &[], &empty_env, &proj)
            .expect("virtual workspace single-member default-run must be eligible");
        assert_eq!(auth.requested_bin.as_deref(), Some("first"));
        assert_eq!(auth.remote_argv, vec!["--bin", "first"]);
        let run_env = resolve_cargo_run_env_with_parent(
            ws.path(),
            ws.path(),
            None,
            None,
            "first",
            Path::new("cargo"),
            &empty_env,
        );
        assert_eq!(
            run_env.get("CARGO_PKG_NAME").map(String::as_str),
            Some("app")
        );

        // 2. Adding a library-only member keeps `app`'s `default-run = "first"` unambiguous.
        fs::create_dir_all(ws.path().join("crates/corelib/src")).unwrap();
        fs::write(
            ws.path().join("crates/corelib/Cargo.toml"),
            "[package]\nname = \"corelib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            ws.path().join("crates/corelib/src/lib.rs"),
            "pub fn x() {}\n",
        )
        .unwrap();
        let auth_with_lib =
            evaluate_remote_eligibility(ws.path(), ws.path(), "run", &[], &empty_env, &proj)
                .expect("virtual workspace lib + default-run member must stay eligible");
        assert_eq!(auth_with_lib.requested_bin.as_deref(), Some("first"));
        assert_eq!(auth_with_lib.remote_argv, vec!["--bin", "first"]);

        // 3. Adding a second member that ALSO defines a binary named `first` makes unqualified
        //    `cargo run` ambiguous (stays local); setting `default-members = ["crates/app"]`
        //    disambiguates it and binds both `--bin first` and `CARGO_PKG_NAME = "app"`.
        fs::create_dir_all(ws.path().join("crates/other/src/bin")).unwrap();
        fs::write(
            ws.path().join("crates/other/Cargo.toml"),
            "[package]\nname = \"other\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            ws.path().join("crates/other/src/bin/first.rs"),
            "fn main() {}\n",
        )
        .unwrap();
        assert!(matches!(
            evaluate_remote_eligibility(ws.path(), ws.path(), "run", &[], &empty_env, &proj),
            Err(RemoteDenial::UnsupportedOperation { ref subcommand, .. }) if subcommand == "run"
        ));
        fs::write(
            ws.path().join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*\"]\ndefault-members = [\"crates/app\"]\n",
        )
        .unwrap();
        let auth_dm =
            evaluate_remote_eligibility(ws.path(), ws.path(), "run", &[], &empty_env, &proj)
                .expect("default-members must disambiguate default-run");
        assert_eq!(auth_dm.requested_bin.as_deref(), Some("first"));
        assert_eq!(auth_dm.remote_argv, vec!["--bin", "first"]);
        let dm_env = resolve_cargo_run_env_with_parent(
            ws.path(),
            ws.path(),
            None,
            None,
            "first",
            Path::new("cargo"),
            &empty_env,
        );
        assert_eq!(
            dm_env.get("CARGO_PKG_NAME").map(String::as_str),
            Some("app")
        );

        // 4. Two selected members both declaring `default-run` must refuse so auto mode stays local,
        //    while explicit `-p other` invoked from inside `crates/app` resolves `other`'s default-run.
        fs::write(
            ws.path().join("crates/other/Cargo.toml"),
            "[package]\nname = \"other\"\nversion = \"0.1.0\"\nedition = \"2021\"\ndefault-run = \"other_bin\"\n",
        )
        .unwrap();
        fs::write(
            ws.path().join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*\"]\n",
        )
        .unwrap();
        assert!(matches!(
            evaluate_remote_eligibility(ws.path(), ws.path(), "run", &[], &empty_env, &proj),
            Err(RemoteDenial::UnsupportedOperation { ref subcommand, .. }) if subcommand == "run"
        ));
        let auth_cross_member = evaluate_remote_eligibility(
            ws.path(),
            &ws.path().join("crates/app"),
            "run",
            &["-p".to_string(), "other".to_string()],
            &empty_env,
            &proj,
        )
        .expect("cargo run -p other from crates/app must resolve other's default-run");
        assert_eq!(
            auth_cross_member.requested_bin.as_deref(),
            Some("other_bin")
        );
        assert_eq!(
            auth_cross_member.remote_argv,
            vec!["--package", "other", "--bin", "other_bin"]
        );

        // 5. Non-virtual workspace root with `default-members = ["crates/app"]` vs `["."]` vs absent.
        fs::create_dir_all(ws.path().join("src/bin")).unwrap();
        fs::write(ws.path().join("src/bin/root_one.rs"), "fn main() {}\n").unwrap();
        fs::write(ws.path().join("src/bin/root_two.rs"), "fn main() {}\n").unwrap();
        fs::write(
            ws.path().join("Cargo.toml"),
            "[package]\nname = \"rootpkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\ndefault-run = \"root_one\"\n\
             [workspace]\nresolver = \"2\"\nmembers = [\"crates/*\"]\ndefault-members = [\"crates/app\"]\n",
        )
        .unwrap();
        let auth_nv_member =
            evaluate_remote_eligibility(ws.path(), ws.path(), "run", &[], &empty_env, &proj)
                .unwrap();
        assert_eq!(auth_nv_member.requested_bin.as_deref(), Some("first"));
        fs::write(
            ws.path().join("Cargo.toml"),
            "[package]\nname = \"rootpkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\ndefault-run = \"root_one\"\n\
             [workspace]\nresolver = \"2\"\nmembers = [\"crates/*\"]\ndefault-members = [\".\"]\n",
        )
        .unwrap();
        let auth_nv_dot =
            evaluate_remote_eligibility(ws.path(), ws.path(), "run", &[], &empty_env, &proj)
                .unwrap();
        assert_eq!(auth_nv_dot.requested_bin.as_deref(), Some("root_one"));
        fs::write(
            ws.path().join("Cargo.toml"),
            "[package]\nname = \"rootlib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [workspace]\nresolver = \"2\"\nmembers = [\"crates/app\"]\n",
        )
        .unwrap();
        let auth_nv_lib =
            evaluate_remote_eligibility(ws.path(), ws.path(), "run", &[], &empty_env, &proj)
                .unwrap();
        assert_eq!(
            auth_nv_lib.requested_bin, None,
            "non-virtual root without default-members must not pull in member default-run"
        );

        // 6. Nested glob `members = ["crates/*/pkg"]` + `exclude = ["crates/skip/pkg"]`.
        let glob_ws = tempdir().unwrap();
        fs::write(
            glob_ws.path().join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*/pkg\"]\nexclude = [\"crates/skip/pkg\"]\n",
        )
        .unwrap();
        for name in ["keep", "skip"] {
            let pkg_dir = glob_ws.path().join(format!("crates/{name}/pkg"));
            fs::create_dir_all(pkg_dir.join("src/bin")).unwrap();
            fs::write(
                pkg_dir.join("Cargo.toml"),
                format!(
                    "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\ndefault-run = \"{name}_one\"\n"
                ),
            )
            .unwrap();
            fs::write(
                pkg_dir.join(format!("src/bin/{name}_one.rs")),
                "fn main() {}\n",
            )
            .unwrap();
            fs::write(
                pkg_dir.join(format!("src/bin/{name}_two.rs")),
                "fn main() {}\n",
            )
            .unwrap();
        }
        let glob_proj = project_cargo_configs(
            glob_ws.path(),
            glob_ws.path(),
            &WorkerCapacity::default(),
            &HarborToolchainCapabilities::default(),
        )
        .unwrap();
        let auth_glob = evaluate_remote_eligibility(
            glob_ws.path(),
            glob_ws.path(),
            "run",
            &[],
            &empty_env,
            &glob_proj,
        )
        .expect("nested glob workspace with exclude must resolve keep_one");
        assert_eq!(auth_glob.requested_bin.as_deref(), Some("keep_one"));
        assert_eq!(auth_glob.remote_argv, vec!["--bin", "keep_one"]);
    }

    #[test]
    fn review_wave13_worker_recreates_validated_empty_working_directory_absent_from_snapshot() {
        let mut f = Fixture::new();
        let root = f.dir.path();
        // Mirror Cargo from an empty subdirectory: the client transmits workingDirRel
        // `crates/empty-app`, but the source snapshot contains only files/symlinks.
        fs::write(
            root.join("nix"),
            r#"#!/bin/sh
set -eu
test "$1" = develop
test "$2" = --no-update-lock-file
test "$3" = --no-write-lock-file
case "$4" in
  path:*) ;;
  *) exit 1 ;;
esac
test "$5" = --command
test -z "${CARGO_REGISTRY_TOKEN-}${RUSTFLAGS-}${SCCACHE_DIR-}"
test "$CARGO_BUILD_JOBS" = 1
shift 5
exec "$@"
"#,
        )
        .unwrap();
        let src = root.join("src");
        let empty_subdir = src.join("crates/empty-app");
        fs::create_dir_all(&empty_subdir).unwrap();
        let report = project_cargo_configs(
            &src,
            &empty_subdir,
            &WorkerCapacity {
                explicit_cli_jobs: Some(1),
                ..WorkerCapacity::default()
            },
            &HarborToolchainCapabilities::default(),
        )
        .unwrap();
        assert_eq!(report.working_dir_rel, "crates/empty-app");
        f.dispatch["cargoProjection"] = report.to_wire_value_checked(None).unwrap();

        let terminal = f.run();
        assert_eq!(terminal.exit_code, 0);
        assert!(
            root.join("workspace/demo/crates/empty-app").is_dir(),
            "worker must recreate a validated empty working directory absent from the snapshot"
        );

        // A working-directory component occupied by a tracked snapshot file must fail
        // closed without deleting that source file.
        let mut bad = Fixture::new();
        let bad_root = bad.dir.path();
        bad.dispatch["cargoProjection"]["workingDirRel"] = json!("Cargo.toml");
        let out = bad.command().output().unwrap();
        assert!(!out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("not a real directory"),
            "unexpected stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            bad_root.join("workspace/demo/Cargo.toml").is_file(),
            "worker must never delete a snapshot entry to satisfy workingDirRel"
        );
    }

    #[test]
    fn review_wave13_security_resets_writable_sticky_state_on_source_manifest_change() {
        let root = tempdir().unwrap();
        let paths = WorkerPaths {
            workspace_dir: root.path().join("workspace/repo"),
            state_dir: root.path().join("state"),
        };
        let rec = WorkerReconstructor::new(paths.clone());
        let affinity = StickyVolumeKey {
            trust: "dev".to_string(),
            owner: "can".to_string(),
            canonical_repo_id: "github.com/caniko/demo".to_string(),
            worktree_id: "wt-sec".to_string(),
            system: "x86_64-linux".to_string(),
            target_triple: "x86_64-unknown-linux-gnu".to_string(),
            toolchain_dev_shell_digest: "t".repeat(64),
            lock_digests: BTreeMap::new(),
            projected_config_digest: "c".repeat(64),
            profile: "dev".to_string(),
            features: Vec::new(),
        };
        let make_file = |path: &str, bytes: &[u8]| {
            let sha = sha256_hex(bytes);
            let entry = SourceManifestEntry {
                path: path.to_string(),
                kind: SourceEntryKind::File,
                size: bytes.len() as u64,
                executable: false,
                sha256: Some(sha.clone()),
                link_target: None,
            };
            (entry, (sha, bytes.to_vec()))
        };

        // Revision 1 ships an untrusted build script.
        let (e_build, b_build) = make_file("build.rs", b"fn main() { /* poison */ }\n");
        let (e_lib1, b_lib1) = make_file("src/lib.rs", b"pub const X: u32 = 1;\n");
        let entries1 = vec![e_build, e_lib1];
        let blobs1 = BTreeMap::from([b_build, b_lib1]);
        let lease1 = WorkerLease {
            claim_id: "sec-1".to_string(),
            generation: 1,
            pod_uid: "pod-sec-1".to_string(),
            branch_id: Some("main".to_string()),
        };
        let rec1 = rec
            .reconstruct(
                &lease1,
                &affinity,
                &entries1,
                &blobs1,
                &FixedClock(1_700_000_000_000_000_000),
            )
            .unwrap();
        let handoff1 = rec
            .record_build_completed_verified(
                &rec1.state,
                &affinity,
                &FixedClock(1_700_000_000_001_000_000),
            )
            .unwrap();

        // Simulate build.rs poisoning every writable sticky state location before the
        // clean pod handoff carries this volume into a benign revision.
        let target_poison = paths.target_dir().join("debug/deps/libvictim.rlib");
        let build_poison = paths.build_dir().join("poison-build");
        let home_poison = paths.home_dir().join("poison-home");
        let cache_poison = paths.cache_dir().join("poison-cache");
        let projected_poison = paths.cargo_projected_dir().join("poison.toml");
        for poison in [
            &target_poison,
            &build_poison,
            &home_poison,
            &cache_poison,
            &projected_poison,
        ] {
            fs::create_dir_all(poison.parent().unwrap()).unwrap();
            fs::write(poison, b"POISONED").unwrap();
        }

        // Revision 2 removes the build script and changes source: the authenticated clean
        // handoff must still wipe writable sticky state so poisoned target artifacts cannot
        // be reused by the benign revision.
        let (e_lib2, b_lib2) = make_file("src/lib.rs", b"pub const X: u32 = 2;\n");
        let entries2 = vec![e_lib2];
        let blobs2 = BTreeMap::from([b_lib2]);
        let lease2 = WorkerLease {
            claim_id: "sec-2".to_string(),
            generation: 2,
            pod_uid: "pod-sec-2".to_string(),
            branch_id: Some("main".to_string()),
        };
        let report2 = rec
            .reconstruct_with_handoff(
                &lease2,
                &affinity,
                Some(&handoff1.handoff),
                &entries2,
                &blobs2,
                &FixedClock(1_700_000_000_002_000_000),
            )
            .unwrap();
        assert!(
            report2
                .invalidated_reasons
                .contains(&StateInvalidationReason::SourceManifestChanged),
            "source manifest change must invalidate sticky state: {:?}",
            report2.invalidated_reasons
        );
        for poison in [
            &target_poison,
            &build_poison,
            &home_poison,
            &cache_poison,
            &projected_poison,
        ] {
            assert!(
                !poison.exists(),
                "stale writable state `{}` survived source change",
                poison.display()
            );
        }
        assert_eq!(report2.deleted_paths, vec!["build.rs"]);
        assert_eq!(report2.written_paths, vec!["src/lib.rs"]);
        assert!(report2.unchanged_paths.is_empty());
        assert!(!paths.workspace_dir.join("build.rs").exists());
        assert_eq!(
            fs::read_to_string(paths.workspace_dir.join("src/lib.rs")).unwrap(),
            "pub const X: u32 = 2;\n"
        );

        // A clean handoff with the SAME source manifest preserves warm target state.
        let handoff2 = rec
            .record_build_completed_verified(
                &report2.state,
                &affinity,
                &FixedClock(1_700_000_000_003_000_000),
            )
            .unwrap();
        let warm_marker = paths.target_dir().join("debug/warm.rlib");
        fs::create_dir_all(warm_marker.parent().unwrap()).unwrap();
        fs::write(&warm_marker, b"warm").unwrap();
        let lease3 = WorkerLease {
            claim_id: "sec-3".to_string(),
            generation: 3,
            pod_uid: "pod-sec-3".to_string(),
            branch_id: Some("main".to_string()),
        };
        let report3 = rec
            .reconstruct_with_handoff(
                &lease3,
                &affinity,
                Some(&handoff2.handoff),
                &entries2,
                &blobs2,
                &FixedClock(1_700_000_000_004_000_000),
            )
            .unwrap();
        assert!(
            report3.invalidated_reasons.is_empty(),
            "same-manifest clean handoff must stay warm: {:?}",
            report3.invalidated_reasons
        );
        assert!(warm_marker.is_file());
        assert_eq!(
            fs::read_to_string(paths.workspace_dir.join("src/lib.rs")).unwrap(),
            "pub const X: u32 = 2;\n"
        );
    }
}
