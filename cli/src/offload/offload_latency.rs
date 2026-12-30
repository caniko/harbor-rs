//! The timed matrix exercises broker admission, not Git process startup.
//! Keep preflight and Cargo dispatch on the clock; supply only Git's two answers
//! in process. The offload integration suite covers real and stalled Git.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::tempdir;

use super::{
    CargoOffloadArgs, GitDiscovery, OffloadArgs, OffloadCommand, RuntimeContext, run_with_git,
};
use crate::offload;
use crate::offload::artifacts::HostRuntimeSpec;
use crate::offload::cargo_config::{HarborToolchainCapabilities, WorkerCapacity};
use crate::offload::descriptor::{TrustPolicy, current_effective_uid};
use crate::offload::nextest::{HostAffinityPolicy, StaticFixtureProbe};

#[path = "../../tests/fixtures/offload.rs"]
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
    let repo = tempdir().unwrap();
    write_cargo_project(repo.path());
    let repo_dir = repo.path().canonicalize().unwrap();
    let git = GitDiscovery {
        workspace_root: |cwd| Ok(cwd.canonicalize()?),
        origin: |_| None,
    };
    let uid = current_effective_uid();
    let fake_cargo = check_shell(&repo_dir);

    let desc_dir = tempdir().unwrap();

    // 20 attempts each: blackhole, EOF, 403, 429 and missing broker socket.
    let mut max_ms = 0u64;
    let mut total_attempts = 0usize;

    for mode_idx in 0..5usize {
        // Leave time for local dispatch after the blackhole consumes its budget.
        let budget = if mode_idx == 0 {
            100
        } else {
            offload::wire::DEFAULT_PROBE_BUDGET_MS
        };
        let desc_path = write_descriptor_file(desc_dir.path(), "canix/offload.sock", None, budget);
        let (rt, _canix_dir, sock_path) = prepare_runtime_dir();
        let stop_flag = Arc::new(AtomicUsize::new(0));
        let handle = if mode_idx < 4 {
            let listener = UnixListener::bind(&sock_path).unwrap();
            fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).unwrap();
            let stop_clone = Arc::clone(&stop_flag);
            Some(thread::spawn(move || {
                let mut blackhole_posts = 0;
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
                                blackhole_posts += 1;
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
                if mode_idx == 0 {
                    assert_eq!(blackhole_posts, 21, "20 auto reservations and one forced");
                }
            }))
        } else {
            // Mode 4: Missing broker socket (no listener bound).
            None
        };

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
        for _ in 0..20 {
            let start = Instant::now();
            let outcome = run_with_git(
                &args,
                &ctx,
                &sig_verifier,
                &AllowAllNixVerifier,
                &StaticFixtureProbe::default(),
                start,
                git,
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
        let mut remote_ctx = ctx;
        remote_ctx
            .env_vars
            .insert("HARBOR_OFFLOAD".to_string(), "remote".to_string());
        assert!(
            run_with_git(
                &args,
                &remote_ctx,
                &sig_verifier,
                &AllowAllNixVerifier,
                &StaticFixtureProbe::default(),
                Instant::now(),
                git,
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
    let invocations = fs::read_to_string(repo_dir.join("cargo-ran")).unwrap();
    assert!(invocations.lines().eq(std::iter::repeat_n("--locked", 100)));
}
