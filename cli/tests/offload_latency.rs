//! Cargo runs integration test binaries sequentially. Keep the 100 timed probes
//! out of the parallel Git, build and worker tests: a child process alone isolates
//! descriptors but still competes with those tests for process launch time.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use harbor_rs::offload::artifacts::HostRuntimeSpec;
use harbor_rs::offload::cargo_config::{HarborToolchainCapabilities, WorkerCapacity};
use harbor_rs::offload::cli::{
    CargoOffloadArgs, OffloadArgs, OffloadCommand, RuntimeContext, run_with_context,
};
use harbor_rs::offload::descriptor::{TrustPolicy, current_effective_uid};
use harbor_rs::offload::nextest::{HostAffinityPolicy, StaticFixtureProbe};
use tempfile::tempdir;

#[path = "fixtures/offload.rs"]
mod fixtures;
use fixtures::{
    AllowAllNixVerifier, accept_broker, check_shell, prepare_runtime_dir, read_mock_http_request,
    test_ed25519_signer, write_cargo_project, write_descriptor_file, write_mock_http_response,
};

#[allow(
    clippy::too_many_lines,
    reason = "The same handoff clock and dispatch invariants apply to all five broker modes."
)]
#[test]
fn fallback_completes_under_200ms_across_100_blackhole_and_error_attempts() {
    // Restrict the fixture PATH to the child without mutating the test environment.
    const CHILD: &str = "HARBOR_TEST_FALLBACK_REPO";
    let Some(repo_dir) = std::env::var_os(CHILD) else {
        let repo = tempdir().unwrap();
        write_cargo_project(repo.path());
        // The slow-Git case in offload.rs tests discovery timeout separately.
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
