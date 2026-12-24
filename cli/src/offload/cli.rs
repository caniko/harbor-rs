//! Clap CLI surface and end-to-end orchestrator for `harbor-rs offload`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use serde::Serialize;

use crate::offload::artifacts::{
    ArtifactSignatureVerifier, Ed25519ArtifactSignatureVerifier, HostRuntimeSpec,
    LocalNixStoreVerifier, NixStoreRequisiteVerifier, default_artifact_cache_root,
    execute_unless_cancelled, fetch_and_install_artifacts,
};
use crate::offload::cargo_config::{
    CargoProjectionReport, HarborToolchainCapabilities, WorkerCapacity,
    project_cargo_configs_with_env,
};
use crate::offload::client::{
    BrokerClient, BrokerError, CANCEL_TIMEOUT, RECOVERY_TIMEOUT, STAGING_TIMEOUT, START_TIMEOUT,
    STREAM_IDLE_TIMEOUT,
};
use crate::offload::descriptor::{
    ResolvedRuntime, TrustPolicy, load_runtime_from, read_advisory_health_hint,
    validate_runtime_socket,
};
use crate::offload::diagnostics::{
    rewrite_json_diagnostic, rewrite_stream_line, validate_event_for_operation,
    validate_terminal_for_operation,
};
use crate::offload::local::{LocalDispatchMode, run_local_cargo};
use crate::offload::nextest::{
    HostAffinityPolicy, HostFixtureProbe, LocalFixtureProbe, TestId, TestPartitionPlan,
    apply_intersected_nextest_filterset, canonicalize_nextest_test_id, intersect_nextest_filterset,
    parse_ignored_policy, parse_nextest_libtest_json_executed_with_inventory,
    parse_nextest_list_json, partition_nextest_inventory, reconcile_partitions,
};
use crate::offload::policy::{
    AuthorizedInvocation, EffectiveOffloadMode, clamp_remote_argv_parallelism, current_nix_system,
    evaluate_remote_eligibility, local_repo_id, nextest_is_compile_only, origin_repo_id,
    resolve_cargo_run_env_with_parent, resolve_offload_mode, resolve_required_cargo_lockfile,
    select_capable_pool,
};
use crate::offload::snapshot::{
    DEFAULT_ZSTD_LEVEL, find_git_workspace_root, pack_missing_blobs_zstd, report_omitted_untracked,
    scan_workspace_snapshot,
};
use crate::offload::wire::{
    DEFAULT_DESCRIPTOR_PATH, DEFAULT_PROBE_BUDGET_MS, EventRecord, EventStreamKind, HealthHint,
    HostOffloadDescriptor, OffloadLane, OffloadOperation, RequestState, ReservationRequest,
    SourceManifestRequest, StartRequest, StatusResponse, TerminalResult,
};

/// Top-level `harbor-rs offload` arguments.
#[derive(Args, Debug, Clone)]
pub struct OffloadArgs {
    /// Force local Cargo execution without contacting the offload broker.
    #[arg(long)]
    pub local_only: bool,

    /// Require one or more admission-tested cluster pool features (`userns-nix-sandbox`, `kvm`).
    #[arg(long = "require-feature", value_parser = ["userns-nix-sandbox", "kvm"])]
    pub require_feature: Vec<String>,

    /// Explicitly include non-ignored untracked dev path(s) in the source snapshot.
    #[arg(long = "include-untracked")]
    pub include_untracked: Vec<PathBuf>,

    /// Download and verify built executable/asset artifacts locally (for `cargo build`).
    #[arg(long)]
    pub fetch_artifacts: bool,

    #[command(subcommand)]
    pub command: OffloadCommand,
}

/// Subcommands under `harbor-rs offload`.
#[derive(Subcommand, Debug, Clone)]
pub enum OffloadCommand {
    /// Query host descriptor, local UDS broker reachability, and pool readiness.
    Status(StatusArgs),
    /// Report discovered `.cargo/config[.toml]` hierarchy and lossless worker projection.
    #[command(name = "project-config")]
    ProjectConfig(ProjectConfigArgs),
    /// Execute an authorized Cargo operation (`check`, `clippy`, `nextest`, `build`, `run`).
    Cargo(CargoOffloadArgs),
    /// Execute a fenced request inside a Linux worker pod.
    #[cfg(target_os = "linux")]
    Worker(WorkerArgs),
}

/// Pod identity and projected Secret containing the token and sibling `request.json`.
#[cfg(target_os = "linux")]
#[derive(Args, Debug, Clone)]
pub struct WorkerArgs {
    #[arg(long)]
    pub gateway_url: Option<String>,
    #[arg(long)]
    pub tls_ca_cert: Option<PathBuf>,
    #[arg(long)]
    pub request_id: Option<String>,
    #[arg(long)]
    pub generation: Option<u64>,
    #[arg(long)]
    pub pod_uid: Option<String>,
    #[arg(long)]
    pub token_file: Option<PathBuf>,
    #[arg(long)]
    pub request_file: Option<PathBuf>,
    #[arg(long, default_value = "/workspace")]
    pub workspace: PathBuf,
    #[arg(long, default_value = "/state")]
    pub state_root: PathBuf,
    #[arg(long)]
    pub journal_dir: Option<PathBuf>,
}

/// Arguments for `harbor-rs offload status`.
#[derive(Args, Debug, Clone)]
pub struct StatusArgs {
    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}

/// Arguments for `harbor-rs offload project-config`.
#[derive(Args, Debug, Clone)]
pub struct ProjectConfigArgs {
    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,

    /// Optional explicit workspace root (defaults to enclosing Git root or cwd).
    #[arg(long)]
    pub workspace_root: Option<PathBuf>,

    /// Optional explicit working directory (defaults to current directory).
    #[arg(long)]
    pub working_dir: Option<PathBuf>,

    /// Worker CPU budget in millicores used to calculate worker parallelism.
    #[arg(long, default_value_t = 16_000)]
    pub cpu_millis: u32,

    /// Worker usable memory in MiB used to calculate worker parallelism.
    #[arg(long, default_value_t = 32_768)]
    pub usable_mib: u32,
}

/// Arguments for `harbor-rs offload cargo <check|clippy|nextest|build|run> [ARGS...]`.
#[derive(Args, Debug, Clone)]
pub struct CargoOffloadArgs {
    /// Cargo subcommand (`check`, `clippy`, `nextest`, `build`, `run`).
    pub subcommand: String,

    /// Verbatim trailing arguments forwarded to Cargo (post-`--` args for `run` stay local).
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<String>,
}

/// Structured output emitted by `harbor-rs offload status --json`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OffloadStatusOutput {
    pub schema_version: u32,
    pub mode: EffectiveOffloadMode,
    pub descriptor_path: String,
    pub descriptor_valid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub descriptor: Option<HostOffloadDescriptor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socket_path: Option<String>,
    pub broker_reachable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broker_status: Option<StatusResponse>,
    pub offline_sccache_socket_available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub advisory_health_hint: Option<HealthHint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Injectable runtime environment for library & integration testing.
///
/// Production CLI invocations ALWAYS use [`RuntimeContext::production`], which
/// locks descriptor discovery strictly to `/etc/canix/k8s-offload.json` with
/// root-owner validation (`uid == 0`), verifies Harbor clang/mold capability
/// from the actual generated `CARGO_HOME/config.toml` (fail-closed default), and
/// enforces owner + Ed25519 signature verification on every downloaded artifact.
#[derive(Debug, Clone)]
pub struct RuntimeContext {
    pub descriptor_path: PathBuf,
    pub runtime_dir: Option<PathBuf>,
    pub policy: TrustPolicy,
    pub cargo_bin: PathBuf,
    pub cwd: PathBuf,
    pub env_vars: BTreeMap<String, String>,
    pub artifact_cache_root: Option<PathBuf>,
    pub host_runtime: HostRuntimeSpec,
    pub capacity: WorkerCapacity,
    pub toolchain_caps: HarborToolchainCapabilities,
    pub affinity_policy: HostAffinityPolicy,
    /// Optional pre-listed `cargo nextest list --message-format json` inventory enabling
    /// upfront exact-selector remote partitioning before `start`.
    pub prelisted_nextest_json: Option<String>,
    /// Idle timeout for polling finite event pages (`STREAM_IDLE_TIMEOUT` in production).
    pub event_idle_timeout: Duration,
}

impl RuntimeContext {
    /// Strict production runtime context.
    pub fn production() -> Result<Self> {
        let cwd = std::env::current_dir().context("resolve current working directory")?;
        let env_vars: BTreeMap<String, String> = std::env::vars().collect();
        let runtime_dir = env_vars
            .get("XDG_RUNTIME_DIR")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let cargo_bin = which::which("cargo").unwrap_or_else(|_| PathBuf::from("cargo"));
        let artifact_cache_root = default_artifact_cache_root().ok();
        let toolchain_caps = HarborToolchainCapabilities::detect_from_env(&env_vars, None);
        Ok(Self {
            descriptor_path: PathBuf::from(DEFAULT_DESCRIPTOR_PATH),
            runtime_dir,
            policy: TrustPolicy::production(),
            cargo_bin,
            cwd,
            env_vars,
            artifact_cache_root,
            host_runtime: HostRuntimeSpec::detect_production(),
            capacity: WorkerCapacity::default(),
            toolchain_caps,
            affinity_policy: HostAffinityPolicy::embedded_v1(),
            prelisted_nextest_json: None,
            event_idle_timeout: STREAM_IDLE_TIMEOUT,
        })
    }
}

/// Outcome returned by [`run_with_context`] for programmatic & test inspection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OffloadExecutionOutcome {
    pub exit_code: i32,
    pub executed_remotely: bool,
    pub offline_fallback: bool,
    pub reservation_elapsed_ms: u64,
    pub fallback_reason: Option<String>,
    pub installed_artifacts: Vec<PathBuf>,
}

/// CLI binary entrypoint for `TopCommand::Offload`.
pub fn run(args: &OffloadArgs) -> Result<()> {
    #[cfg(target_os = "linux")]
    if let OffloadCommand::Worker(worker) = &args.command {
        return crate::offload::worker::run(worker);
    }
    let entry_instant = Instant::now();
    let ctx = RuntimeContext::production()?;
    let sig_verifier = Ed25519ArtifactSignatureVerifier::from_production_dir();
    let nix_verifier = LocalNixStoreVerifier {
        require_nix_signature: true,
    };
    let fixture_probe = HostFixtureProbe;
    let outcome = run_with_context(
        args,
        &ctx,
        &sig_verifier,
        &nix_verifier,
        &fixture_probe,
        entry_instant,
    )?;
    if outcome.exit_code != 0 {
        std::process::exit(outcome.exit_code);
    }
    Ok(())
}

/// Execute `harbor-rs offload` using explicit injectable runtime context, verifiers, and entry clock.
pub fn run_with_context(
    args: &OffloadArgs,
    ctx: &RuntimeContext,
    sig_verifier: &dyn ArtifactSignatureVerifier,
    nix_verifier: &dyn NixStoreRequisiteVerifier,
    fixture_probe: &dyn LocalFixtureProbe,
    entry_instant: Instant,
) -> Result<OffloadExecutionOutcome> {
    let mode = resolve_offload_mode(
        args.local_only,
        ctx.env_vars.get("HARBOR_OFFLOAD").map(String::as_str),
    )?;

    match &args.command {
        #[cfg(target_os = "linux")]
        OffloadCommand::Worker(worker) => {
            crate::offload::worker::run(worker)?;
            Ok(OffloadExecutionOutcome {
                exit_code: 0,
                executed_remotely: true,
                offline_fallback: false,
                reservation_elapsed_ms: 0,
                fallback_reason: None,
                installed_artifacts: Vec::new(),
            })
        }
        OffloadCommand::Status(status_args) => {
            let status = gather_status(mode, ctx, entry_instant);
            if status_args.json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else {
                println!(
                    "mode={} descriptor_valid={} broker_reachable={} offline_sccache={}",
                    status.mode.as_str(),
                    status.descriptor_valid,
                    status.broker_reachable,
                    status.offline_sccache_socket_available
                );
                if let Some(reason) = &status.reason {
                    println!("reason={reason}");
                }
            }
            Ok(OffloadExecutionOutcome {
                exit_code: 0,
                executed_remotely: false,
                offline_fallback: false,
                reservation_elapsed_ms: elapsed_ms(entry_instant),
                fallback_reason: status.reason,
                installed_artifacts: Vec::new(),
            })
        }
        OffloadCommand::ProjectConfig(pc_args) => {
            let working_dir = pc_args
                .working_dir
                .clone()
                .unwrap_or_else(|| ctx.cwd.clone());
            let workspace_root = match &pc_args.workspace_root {
                Some(root) => root.clone(),
                None => {
                    find_git_workspace_root(&working_dir).unwrap_or_else(|_| working_dir.clone())
                }
            };
            let cap = WorkerCapacity {
                cpu_millis: pc_args.cpu_millis,
                usable_mib: pc_args.usable_mib,
                memory_heavy_profile_cap: ctx.capacity.memory_heavy_profile_cap,
                explicit_cli_jobs: ctx.capacity.explicit_cli_jobs,
            };
            let report = project_cargo_configs_with_env(
                &workspace_root,
                &working_dir,
                &cap,
                &ctx.toolchain_caps,
                &ctx.env_vars,
            )?;
            if pc_args.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "eligible={} worker_jobs={} removed_keys={} conflicts={}",
                    report.eligible_for_remote,
                    report.worker_jobs,
                    report.removed_keys.len(),
                    report.conflicts.len()
                );
                for f in &report.files {
                    if f.changed {
                        print!("{}", f.diff);
                    }
                }
            }
            Ok(OffloadExecutionOutcome {
                exit_code: 0,
                executed_remotely: false,
                offline_fallback: false,
                reservation_elapsed_ms: elapsed_ms(entry_instant),
                fallback_reason: None,
                installed_artifacts: Vec::new(),
            })
        }
        OffloadCommand::Cargo(cargo_args) => run_cargo_offload(
            args,
            cargo_args,
            mode,
            ctx,
            sig_verifier,
            nix_verifier,
            fixture_probe,
            entry_instant,
        ),
    }
}

/// Gather read-only status for `harbor-rs offload status --json`.
#[must_use]
pub fn gather_status(
    mode: EffectiveOffloadMode,
    ctx: &RuntimeContext,
    entry_instant: Instant,
) -> OffloadStatusOutput {
    let advisory_health_hint = ctx
        .runtime_dir
        .as_deref()
        .and_then(|rt| read_advisory_health_hint(rt, ctx.policy));

    let runtime = match ctx.runtime_dir.as_deref() {
        Some(rt) => load_runtime_from(&ctx.descriptor_path, rt, ctx.policy),
        None => Err(anyhow::anyhow!("XDG_RUNTIME_DIR is unset")),
    };

    match runtime {
        Err(err) => OffloadStatusOutput {
            schema_version: 1,
            mode,
            descriptor_path: ctx.descriptor_path.display().to_string(),
            descriptor_valid: false,
            descriptor: None,
            socket_path: None,
            broker_reachable: false,
            broker_status: None,
            offline_sccache_socket_available: false,
            advisory_health_hint,
            reason: Some(err.to_string()),
        },
        Ok(rt) => {
            let offline_sccache_socket_available = rt
                .descriptor
                .offline_sccache_socket
                .as_deref()
                .is_some_and(|rel| {
                    validate_runtime_socket(&rt.runtime_dir, rel, ctx.policy).is_ok()
                });

            let budget_ms = rt.descriptor.probe_budget_ms.min(DEFAULT_PROBE_BUDGET_MS);
            let deadline = entry_instant + Duration::from_millis(budget_ms);
            let client = BrokerClient::new(
                rt.runtime_dir.clone(),
                rt.descriptor.socket.clone(),
                ctx.policy,
            );
            match client.status(deadline, budget_ms) {
                Ok(broker_status) => OffloadStatusOutput {
                    schema_version: 1,
                    mode,
                    descriptor_path: rt.descriptor_path.display().to_string(),
                    descriptor_valid: true,
                    descriptor: Some(rt.descriptor),
                    socket_path: Some(rt.socket_path.display().to_string()),
                    broker_reachable: true,
                    reason: broker_status.reason.clone(),
                    broker_status: Some(broker_status),
                    offline_sccache_socket_available,
                    advisory_health_hint,
                },
                Err(err) => OffloadStatusOutput {
                    schema_version: 1,
                    mode,
                    descriptor_path: rt.descriptor_path.display().to_string(),
                    descriptor_valid: true,
                    descriptor: Some(rt.descriptor),
                    socket_path: Some(rt.socket_path.display().to_string()),
                    broker_reachable: false,
                    broker_status: None,
                    offline_sccache_socket_available,
                    advisory_health_hint,
                    reason: Some(err.to_string()),
                },
            }
        }
    }
}

struct CargoPreflight {
    workspace_root: PathBuf,
    repo_id: String,
    cargo_lock_rel: String,
    projection: CargoProjectionReport,
    authorized: AuthorizedInvocation,
}

fn cargo_preflight(
    ctx: &RuntimeContext,
    args: &CargoOffloadArgs,
    deadline: Instant,
) -> Result<CargoPreflight> {
    // Filesystem discovery, Git and recursive manifest inspection may block.
    // This thread is read-only: only the receiver can reserve or start work.
    let cwd = ctx.cwd.clone();
    let mut capacity = ctx.capacity.clone();
    let caps = ctx.toolchain_caps.clone();
    let env = ctx.env_vars.clone();
    let args = args.clone();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    // EOF signals completion (including a worker panic). The result itself
    // stays in the channel; the main thread never blocks on a late sender.
    #[cfg(unix)]
    let (ready, notify) = io::pipe()?;
    std::thread::Builder::new().name("cargo-preflight".into()).spawn(move || {
        let mut discover = || -> Result<CargoPreflight> {
            // Both Git queries discover the worktree from the same directory.
            // Overlap their startup, but never derive a local ID from a member directory.
            let origin_cwd = cwd.clone();
            let origin = std::thread::Builder::new()
                .name("cargo-origin".into())
                .spawn(move || origin_repo_id(&origin_cwd))?;
            let workspace_root = find_git_workspace_root(&cwd).context("remote offload requires a Git repository")?;
            anyhow::ensure!(Instant::now() < deadline, "preflight deadline exceeded");
            let mut projection = project_cargo_configs_with_env(&workspace_root, &cwd, &capacity, &caps, &env)?;
            let authorized = evaluate_remote_eligibility(&workspace_root, &cwd, &args.subcommand, &args.args, &env, &projection)?;
            let cargo_lock_rel = resolve_required_cargo_lockfile(&workspace_root, &cwd, authorized.manifest_rel_path.as_deref())
                .map_err(anyhow::Error::msg)?;
            for required in ["flake.nix", "flake.lock", cargo_lock_rel.as_str()] {
                if !std::fs::symlink_metadata(workspace_root.join(required)).is_ok_and(|m| m.is_file()) {
                    if required == cargo_lock_rel {
                        bail!("locked remote Cargo build requires `{required}` as a regular tracked file");
                    }
                    bail!("locked remote dev shell requires root `{required}` as a regular tracked file");
                }
            }
            if let Some(jobs) = authorized.explicit_cli_jobs {
                capacity.explicit_cli_jobs = Some(jobs);
                projection = project_cargo_configs_with_env(&workspace_root, &cwd, &capacity, &caps, &env)?;
            }
            anyhow::ensure!(Instant::now() < deadline, "preflight deadline exceeded");
            let repo_id = origin.join().map_err(|_| anyhow::anyhow!("Git origin lookup panicked"))?
                .unwrap_or_else(|| local_repo_id(&workspace_root));
            Ok(CargoPreflight { workspace_root, repo_id, cargo_lock_rel, projection, authorized })
        };
        let _ = tx.send(discover());
        #[cfg(unix)]
        drop(notify);
    })?;
    #[cfg(unix)]
    {
        super::deadline::wait_readable(&ready, deadline).context("preflight deadline exceeded")?;
        rx.try_recv().context("preflight worker disconnected")?
    }
    #[cfg(not(unix))]
    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .context("preflight deadline exceeded")?
}

#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "Remote Cargo offload coordinates policy, snapshot, reservation, execution streaming, and artifact verification in one flow."
)]
fn run_cargo_offload(
    args: &OffloadArgs,
    cargo_args: &CargoOffloadArgs,
    mode: EffectiveOffloadMode,
    ctx: &RuntimeContext,
    sig_verifier: &dyn ArtifactSignatureVerifier,
    nix_verifier: &dyn NixStoreRequisiteVerifier,
    fixture_probe: &dyn LocalFixtureProbe,
    entry_instant: Instant,
) -> Result<OffloadExecutionOutcome> {
    const TEST_RUN_FAILED: i32 = 100;

    // 1. Explicit local mode (`--local-only` or `HARBOR_OFFLOAD=local`): zero broker calls,
    //    zero source upload, verbatim local CLI behavior.
    if mode == EffectiveOffloadMode::Local {
        let exit_code = run_local_cargo(
            &ctx.cargo_bin,
            &cargo_args.subcommand,
            &cargo_args.args,
            &ctx.cwd,
            &LocalDispatchMode::Standard,
        )?;
        return Ok(OffloadExecutionOutcome {
            exit_code,
            executed_remotely: false,
            offline_fallback: false,
            reservation_elapsed_ms: elapsed_ms(entry_instant),
            fallback_reason: Some("local mode requested".to_string()),
            installed_artifacts: Vec::new(),
        });
    }

    let runtime = match ctx.runtime_dir.as_deref() {
        Some(rt) => load_runtime_from(&ctx.descriptor_path, rt, ctx.policy),
        None => Err(anyhow::anyhow!("XDG_RUNTIME_DIR is unset")),
    };
    let budget_ms = runtime.as_ref().map_or(DEFAULT_PROBE_BUDGET_MS, |rt| {
        rt.descriptor.probe_budget_ms.min(DEFAULT_PROBE_BUDGET_MS)
    });
    let reservation_deadline = entry_instant + Duration::from_millis(budget_ms);
    // Leave room for broker admission or launching Cargo on a slow checkout.
    // Discovery and reservation still share the descriptor's absolute deadline.
    let discovery_deadline = reservation_deadline.min(entry_instant + Duration::from_millis(125));
    let CargoPreflight {
        workspace_root,
        repo_id,
        cargo_lock_rel,
        projection,
        authorized,
    } = match cargo_preflight(ctx, cargo_args, discovery_deadline) {
        Ok(preflight) => preflight,
        Err(err) => {
            if mode == EffectiveOffloadMode::Remote {
                bail!("remote offload refused: {err:#}");
            }
            let elapsed = elapsed_ms(entry_instant);
            eprintln!("harbor-rs offload: running locally ({err:#})");
            let exit_code = run_local_cargo(
                &ctx.cargo_bin,
                &cargo_args.subcommand,
                &cargo_args.args,
                &ctx.cwd,
                &LocalDispatchMode::Standard,
            )?;
            return Ok(OffloadExecutionOutcome {
                exit_code,
                executed_remotely: false,
                offline_fallback: false,
                reservation_elapsed_ms: elapsed,
                fallback_reason: Some(err.to_string()),
                installed_artifacts: Vec::new(),
            });
        }
    };

    let nextest_compile_only = authorized.operation == OffloadOperation::CargoNextest
        && nextest_is_compile_only(&authorized.remote_argv);
    // 4. Upfront host-affinity gate for `cargo nextest run` BEFORE any reservation or source upload!
    //    Wholly host-local or unclassified repos NEVER contact the broker or upload source.
    let pre_partition: Option<TestPartitionPlan> = if authorized.operation
        == OffloadOperation::CargoNextest
    {
        if !ctx.affinity_policy.repo_has_remote_portable_rules(&repo_id) {
            let reason = format!(
                "repository `{repo_id}` has no approved remote-portable nextest suites; staying host-local"
            );
            if mode == EffectiveOffloadMode::Remote {
                bail!("remote offload refused: {reason}");
            }
            eprintln!("harbor-rs offload: running locally ({reason})");
            let exit_code = run_local_cargo(
                &ctx.cargo_bin,
                &cargo_args.subcommand,
                &cargo_args.args,
                &ctx.cwd,
                &LocalDispatchMode::Standard,
            )?;
            return Ok(OffloadExecutionOutcome {
                exit_code,
                executed_remotely: false,
                offline_fallback: false,
                reservation_elapsed_ms: elapsed_ms(entry_instant),
                fallback_reason: Some(reason),
                installed_artifacts: Vec::new(),
            });
        }

        if !nextest_compile_only && let Some(prelist_json) = &ctx.prelisted_nextest_json {
            let listed = parse_nextest_list_json(prelist_json)?;
            let ignored_policy = parse_ignored_policy(&cargo_args.args);
            let plan = partition_nextest_inventory(
                &repo_id,
                &listed,
                ignored_policy,
                &ctx.affinity_policy,
                fixture_probe,
            );
            if plan.remote_tests.is_empty() {
                let reason = format!(
                    "all {} selected nextest case(s) for `{repo_id}` are host-local or blocked",
                    plan.requested_inventory.len()
                );
                if mode == EffectiveOffloadMode::Remote {
                    bail!("remote offload refused: {reason}");
                }
                let cancelled = Arc::new(AtomicBool::new(false));
                #[cfg(target_os = "linux")]
                let _sig_guards = super::SignalGuards::install(&cancelled)?;
                let (executed_local, local_exit) = execute_local_nextest_partition(
                    &plan,
                    &ctx.cargo_bin,
                    &cargo_args.args,
                    &ctx.cwd,
                    &cancelled,
                )?;
                let rec =
                    reconcile_partitions(&plan, &BTreeSet::new(), &executed_local, 0, local_exit)?;
                return Ok(OffloadExecutionOutcome {
                    exit_code: rec.exit_code,
                    executed_remotely: false,
                    offline_fallback: false,
                    reservation_elapsed_ms: elapsed_ms(entry_instant),
                    fallback_reason: Some(reason),
                    installed_artifacts: Vec::new(),
                });
            }
            Some(plan)
        } else {
            None
        }
    } else {
        None
    };

    let rt = match runtime {
        Ok(rt) => rt,
        Err(err) => {
            if mode == EffectiveOffloadMode::Remote {
                bail!("remote offload unavailable: {err}");
            }
            let elapsed = elapsed_ms(entry_instant);
            let dispatch_mode = LocalDispatchMode::OfflineFallback {
                runtime_dir: ctx.runtime_dir.clone(),
                offline_sccache_socket_rel: None,
                policy: ctx.policy,
            };
            let exit_code = run_local_cargo(
                &ctx.cargo_bin,
                &cargo_args.subcommand,
                &cargo_args.args,
                &ctx.cwd,
                &dispatch_mode,
            )?;
            return Ok(OffloadExecutionOutcome {
                exit_code,
                executed_remotely: false,
                offline_fallback: true,
                reservation_elapsed_ms: elapsed,
                fallback_reason: Some(err.to_string()),
                installed_artifacts: Vec::new(),
            });
        }
    };

    if !rt.descriptor.lanes.contains(&OffloadLane::Cargo) {
        let reason = "host offload descriptor does not advertise `cargo` lane".to_string();
        if mode == EffectiveOffloadMode::Remote {
            bail!("{reason}");
        }
        let elapsed = elapsed_ms(entry_instant);
        let exit_code = run_local_cargo(
            &ctx.cargo_bin,
            &cargo_args.subcommand,
            &cargo_args.args,
            &ctx.cwd,
            &LocalDispatchMode::Standard,
        )?;
        return Ok(OffloadExecutionOutcome {
            exit_code,
            executed_remotely: false,
            offline_fallback: false,
            reservation_elapsed_ms: elapsed,
            fallback_reason: Some(reason),
            installed_artifacts: Vec::new(),
        });
    }

    let client = BrokerClient::new(
        rt.runtime_dir.clone(),
        rt.descriptor.socket.clone(),
        ctx.policy,
    );

    let request_id = format!("harbor-{}", uuid::Uuid::new_v4());
    let system = current_nix_system();
    let res_req = ReservationRequest {
        request_id: request_id.clone(),
        repo_id: repo_id.clone(),
        lane: OffloadLane::Cargo,
        system,
        required_bytes: 0,
        required_features: args.require_feature.clone(),
        builder_frontier: None,
        mode: mode
            .to_wire_mode()
            .unwrap_or(crate::offload::wire::WireOffloadMode::Auto),
    };

    let reservation = match client.reserve(&res_req, reservation_deadline, budget_ms) {
        Ok(resp) => resp,
        Err(err) => {
            if mode == EffectiveOffloadMode::Remote || !err.allows_auto_fallback() {
                bail!("remote offload reservation failed: {err}");
            }
            let elapsed = elapsed_ms(entry_instant);
            let offline = err.indicates_offline();
            let dispatch_mode = if offline {
                offline_dispatch_mode(&rt, ctx.policy)
            } else {
                LocalDispatchMode::Standard
            };
            let exit_code = run_local_cargo(
                &ctx.cargo_bin,
                &cargo_args.subcommand,
                &cargo_args.args,
                &ctx.cwd,
                &dispatch_mode,
            )?;
            return Ok(OffloadExecutionOutcome {
                exit_code,
                executed_remotely: false,
                offline_fallback: offline,
                reservation_elapsed_ms: elapsed,
                fallback_reason: Some(err.to_string()),
                installed_artifacts: Vec::new(),
            });
        }
    };
    let reservation_elapsed_ms = elapsed_ms(entry_instant);
    let _ = select_capable_pool;

    // 6. Scan workspace snapshot, verify source integrity, report omitted untracked candidates to stderr,
    //    cross-check cargoProjection files against the approved snapshot, and upload manifest + zstd blobs.
    let snapshot = match scan_workspace_snapshot(&workspace_root, &args.include_untracked) {
        Ok(snap) => snap,
        Err(err) => {
            client.spawn_async_cancel(request_id);
            return Err(err);
        }
    };
    let _ = report_omitted_untracked(&snapshot, io::stderr());
    // Verify locked-shell (`flake.nix`, `flake.lock`) and locked-Cargo (`Cargo.lock`)
    // prerequisites are actually included in the approved snapshot BEFORE uploading or
    // starting remote execution (catches gitignored library lockfiles and omitted untracked files).
    for required in ["flake.nix", "flake.lock", cargo_lock_rel.as_str()]
        .into_iter()
        .chain(authorized.nextest_config_rel_path.as_deref())
    {
        let staged_regular = snapshot
            .entries
            .iter()
            .any(|e| e.path == required && e.sha256.is_some());
        if !staged_regular {
            client.spawn_async_cancel(request_id);
            let reason = if required == cargo_lock_rel {
                format!(
                    "locked remote Cargo build requires tracked or included `{required}` in snapshot"
                )
            } else if authorized.nextest_config_rel_path.as_deref() == Some(required) {
                format!("nextest requires tracked or included `{required}` in snapshot")
            } else {
                format!(
                    "locked remote dev shell requires tracked or included root `{required}` in snapshot"
                )
            };
            if mode == EffectiveOffloadMode::Remote {
                bail!("remote offload refused: {reason}");
            }
            eprintln!("harbor-rs offload: running locally ({reason})");
            let exit_code = run_local_cargo(
                &ctx.cargo_bin,
                &cargo_args.subcommand,
                &cargo_args.args,
                &ctx.cwd,
                &LocalDispatchMode::Standard,
            )?;
            return Ok(OffloadExecutionOutcome {
                exit_code,
                executed_remotely: false,
                offline_fallback: false,
                reservation_elapsed_ms,
                fallback_reason: Some(reason),
                installed_artifacts: Vec::new(),
            });
        }
    }

    let cargo_projection_wire = match projection.to_wire_value_checked(Some(&snapshot.entries)) {
        Ok(v) => v,
        Err(err) => {
            client.spawn_async_cancel(request_id);
            return Err(err);
        }
    };
    let manifest_req = SourceManifestRequest {
        claim_id: reservation.claim_id.clone(),
        generation: reservation.generation,
        manifest_digest: snapshot.manifest_digest.clone(),
        entries: snapshot.entries.clone(),
    };
    let manifest_resp = match client.upload_manifest(&request_id, &manifest_req, STAGING_TIMEOUT) {
        Ok(resp) => resp,
        Err(err) => {
            client.spawn_async_cancel(request_id);
            if mode == EffectiveOffloadMode::Auto && err.allows_auto_fallback() {
                let offline = err.indicates_offline();
                let dispatch_mode = if offline {
                    offline_dispatch_mode(&rt, ctx.policy)
                } else {
                    LocalDispatchMode::Standard
                };
                let exit_code = run_local_cargo(
                    &ctx.cargo_bin,
                    &cargo_args.subcommand,
                    &cargo_args.args,
                    &ctx.cwd,
                    &dispatch_mode,
                )?;
                return Ok(OffloadExecutionOutcome {
                    exit_code,
                    executed_remotely: false,
                    offline_fallback: offline,
                    reservation_elapsed_ms,
                    fallback_reason: Some(format!("pre-start manifest upload failed: {err}")),
                    installed_artifacts: Vec::new(),
                });
            }
            bail!("remote source manifest upload failed: {err}");
        }
    };

    if !manifest_resp.staged && !manifest_resp.missing_digests.is_empty() {
        let zstd_payload = match pack_missing_blobs_zstd(
            &snapshot,
            &manifest_resp.missing_digests,
            DEFAULT_ZSTD_LEVEL,
        ) {
            Ok(bytes) => bytes,
            Err(err) => {
                client.spawn_async_cancel(request_id);
                return Err(err);
            }
        };
        if let Err(err) = client.upload_blobs(
            &request_id,
            &reservation.claim_id,
            reservation.generation,
            &zstd_payload,
            STAGING_TIMEOUT,
        ) {
            client.spawn_async_cancel(request_id);
            if mode == EffectiveOffloadMode::Auto && err.allows_auto_fallback() {
                let offline = err.indicates_offline();
                let dispatch_mode = if offline {
                    offline_dispatch_mode(&rt, ctx.policy)
                } else {
                    LocalDispatchMode::Standard
                };
                let exit_code = run_local_cargo(
                    &ctx.cargo_bin,
                    &cargo_args.subcommand,
                    &cargo_args.args,
                    &ctx.cwd,
                    &dispatch_mode,
                )?;
                return Ok(OffloadExecutionOutcome {
                    exit_code,
                    executed_remotely: false,
                    offline_fallback: offline,
                    reservation_elapsed_ms,
                    fallback_reason: Some(format!("pre-start blob upload failed: {err}")),
                    installed_artifacts: Vec::new(),
                });
            }
            bail!("remote source blob upload failed: {err}");
        }
    }

    // 7. Clamp explicit `-j` / `--jobs` / `--test-threads` in `remote_argv` to `worker_jobs`,
    //    attach upfront nextest remote filter / hard-local deny expression, and transmit `start`.
    let mut remote_argv = clamp_remote_argv_parallelism(
        &authorized.remote_argv,
        authorized.operation,
        projection.worker_jobs,
    );

    let test_filter =
        if authorized.operation == OffloadOperation::CargoNextest && !nextest_compile_only {
            let (mut payload, restriction) = if let Some(plan) = &pre_partition {
                (plan.remote_filter_payload(), "filterExpr")
            } else {
                let payload = serde_json::json!({
                    "policyVersion": ctx.affinity_policy.version,
                    "repoId": repo_id,
                    "ignoredPolicy": parse_ignored_policy(&cargo_args.args),
                    "excludeExpr": ctx.affinity_policy.hard_local_deny_filter_expr(),
                });
                (payload, "excludeExpr")
            };
            let expr = payload[restriction]
                .as_str()
                .context("missing nextest partition filter")?;
            let intersected = intersect_nextest_filterset(&remote_argv, expr);
            remote_argv = intersected.argv;
            payload["effectiveFilterExpr"] = serde_json::Value::String(intersected.combined_expr);
            if let Some(user_expr) = intersected.user_filter_expr {
                payload["userFilterExpr"] = serde_json::Value::String(user_expr);
            }
            Some(payload)
        } else {
            None
        };

    let mut outputs = Vec::new();
    if authorized.operation == OffloadOperation::CargoRun {
        if let Some(bin) = &authorized.requested_bin {
            outputs.push(bin.clone());
        } else {
            outputs.push("executables".to_string());
        }
    } else if authorized.operation == OffloadOperation::CargoBuild && args.fetch_artifacts {
        if !authorized.requested_bins.is_empty()
            && authorized
                .requested_bins
                .iter()
                .all(|b| !b.contains(['*', '?', '[']))
        {
            outputs.extend(authorized.requested_bins.iter().cloned());
        } else {
            outputs.push("executables".to_string());
        }
    }

    let start_req = StartRequest {
        claim_id: reservation.claim_id.clone(),
        generation: reservation.generation,
        manifest_digest: snapshot.manifest_digest.clone(),
        operation: authorized.operation,
        argv: remote_argv,
        cargo_projection: Some(cargo_projection_wire),
        test_filter,
        flake_check_spec: None,
        builder_frontier: None,
        outputs,
    };

    let cancel_flag = Arc::new(AtomicBool::new(false));
    #[cfg(target_os = "linux")]
    let _sig_guards = crate::offload::SignalGuards::install(&cancel_flag)?;
    let (started_pod_uid, terminal_from_recovery) = match client.start(
        &request_id,
        &start_req,
        START_TIMEOUT,
    ) {
        Ok(started) => (started.pod_uid, None),
        Err(BrokerError::AmbiguousStart(reason)) => {
            eprintln!(
                "harbor-rs offload: ambiguous start ack ({reason}); querying GET /v1/requests/{request_id}"
            );
            let recovered = recover_after_ambiguous_start(&client, &request_id)?;
            let term = if recovered.state.is_terminal() {
                recovered.terminal_result
            } else {
                None
            };
            (recovered.pod_uid, term)
        }
        Err(err) => {
            bail!("remote start failed: {err}");
        }
    };

    // 8. Relay cancellation signals (SIGINT/SIGTERM) and poll finite NDJSON event pages
    //    until terminal verdict, validating manifest_digest & pod_uid on EVERY operation.
    let remote_workspace_prefix = remote_workspace_prefix_for_repo(&repo_id, &workspace_root);

    let terminal = if let Some(term) = terminal_from_recovery {
        validate_terminal_for_operation(
            authorized.operation,
            &term,
            &snapshot.manifest_digest,
            started_pod_uid.as_deref(),
        )?;
        term
    } else {
        consume_remote_execution_events(
            &client,
            &request_id,
            authorized.operation,
            &snapshot.manifest_digest,
            started_pod_uid.as_deref(),
            &remote_workspace_prefix,
            &workspace_root,
            ctx.event_idle_timeout,
            &cancel_flag,
        )?
    };

    if cancel_flag.load(Ordering::SeqCst) {
        let _ = client.cancel(&request_id, CANCEL_TIMEOUT);
        bail!("offload request `{request_id}` cancelled by signal");
    }

    // Exit 4 can mean an empty remote partition. Nextest's TEST_RUN_FAILED
    // (100) can still require host tests, unlike a build or setup failure.
    let mut final_exit_code = terminal.exit_code;
    let nextest_run =
        authorized.operation == OffloadOperation::CargoNextest && !nextest_compile_only;
    let continue_after_failure = nextest_run
        && final_exit_code == TEST_RUN_FAILED
        && terminal.state == RequestState::Failed
        && terminal.report_json.is_some()
        && super::nextest::fail_fast_disabled(&authorized, &snapshot, &cargo_lock_rel);
    if nextest_run
        && (final_exit_code == 0
            || (final_exit_code == 4 && terminal.report_json.is_some())
            || continue_after_failure)
    {
        let report = terminal.report_json.as_ref().context(
            "remote `cargo nextest run` exited 0 without reconciliation reportJson; refusing unverified pass",
        )?;
        let plan = if let Some(p) = pre_partition {
            Some(p)
        } else if let Some(nextest_list_str) = report
            .get("nextestListJson")
            .and_then(serde_json::Value::as_str)
        {
            let listed = parse_nextest_list_json(nextest_list_str)?;
            let ignored_policy = parse_ignored_policy(&cargo_args.args);
            Some(partition_nextest_inventory(
                &repo_id,
                &listed,
                ignored_policy,
                &ctx.affinity_policy,
                fixture_probe,
            ))
        } else if final_exit_code == 0 {
            bail!(
                "remote `cargo nextest run` reportJson missing `nextestListJson`; refusing unverified pass"
            );
        } else {
            None
        };
        if let Some(plan) = plan {
            if mode == EffectiveOffloadMode::Remote
                && plan.remote_tests.is_empty()
                && !plan.requested_inventory.is_empty()
            {
                bail!(
                    "remote offload refused: all selected nextest cases are host-local or blocked"
                );
            }
            let executed_remote =
                extract_executed_test_ids(report, "executedRemote", &plan.listed_cases)?;
            let empty_remote_partition = final_exit_code == 4
                && !plan.requested_inventory.is_empty()
                && plan.remote_tests.is_empty()
                && executed_remote.is_empty();
            let failed_remote_partition = continue_after_failure
                && !plan.local_tests.is_empty()
                && !plan.remote_tests.is_empty()
                && executed_remote == plan.remote_tests;
            if final_exit_code == 0 || empty_remote_partition || failed_remote_partition {
                let effective_remote_exit = if empty_remote_partition {
                    0
                } else {
                    terminal.exit_code
                };
                let (executed_local, local_exit) = execute_local_nextest_partition(
                    &plan,
                    &ctx.cargo_bin,
                    &cargo_args.args,
                    &ctx.cwd,
                    &cancel_flag,
                )?;
                let reconciliation = reconcile_partitions(
                    &plan,
                    &executed_remote,
                    &executed_local,
                    effective_remote_exit,
                    local_exit,
                )?;
                final_exit_code = reconciliation.exit_code;
            }
        }
    }

    // 10. For `build --fetch-artifacts` and `run`: select requested executable, verify owner,
    //     Ed25519 signature, digest, ABI, ELF `PT_INTERP`/`DT_RUNPATH`/`DT_RPATH`/`DT_NEEDED`,
    //     and `/nix/store/*` requisites, and install atomically strictly outside `workspace_root`.
    let mut installed_artifacts = Vec::new();
    let should_fetch = authorized.operation == OffloadOperation::CargoRun
        || (authorized.operation == OffloadOperation::CargoBuild && args.fetch_artifacts);

    if should_fetch && final_exit_code == 0 {
        let cache_root = match &ctx.artifact_cache_root {
            Some(p) => p.clone(),
            None => default_artifact_cache_root()?,
        };
        let verified = fetch_and_install_artifacts(
            &client,
            &request_id,
            &snapshot.manifest_digest,
            authorized.operation,
            &authorized.requested_bins,
            &terminal,
            &ctx.host_runtime,
            sig_verifier,
            nix_verifier,
            &cache_root,
            &workspace_root,
        )?;

        if authorized.operation == OffloadOperation::CargoRun {
            let exe = verified
                .first()
                .context("remote `cargo run` succeeded but returned zero verified executables")?;
            let mut effective_parent: BTreeMap<String, String> = std::env::vars().collect();
            for (k, v) in &ctx.env_vars {
                effective_parent.insert(k.clone(), v.clone());
            }
            let cargo_env = resolve_cargo_run_env_with_parent(
                &workspace_root,
                &ctx.cwd,
                authorized.manifest_rel_path.as_deref(),
                authorized.selected_package.as_deref(),
                &exe.name,
                &ctx.cargo_bin,
                &effective_parent,
            );
            let mut run_env = ctx.env_vars.clone();
            run_env.extend(cargo_env);
            final_exit_code = execute_unless_cancelled(
                exe,
                &ctx.cwd,
                &authorized.local_run_args,
                &run_env,
                Some(&cancel_flag),
            )?;
        }
        installed_artifacts = verified.into_iter().map(|v| v.installed_path).collect();
    }

    Ok(OffloadExecutionOutcome {
        exit_code: final_exit_code,
        executed_remotely: true,
        offline_fallback: false,
        reservation_elapsed_ms,
        fallback_reason: None,
        installed_artifacts,
    })
}

/// Derive the worker's remote workspace prefix (`/workspace/<repo>`) using the
/// same repository-ID tail convention as `worker.rs`.
#[must_use]
pub fn remote_workspace_prefix_for_repo(repo_id: &str, workspace_root: &Path) -> String {
    let repo_dirname = repo_id
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .or_else(|| workspace_root.file_name().and_then(|s| s.to_str()))
        .unwrap_or("repo");
    format!("/workspace/{repo_dirname}")
}

fn offline_dispatch_mode(rt: &ResolvedRuntime, policy: TrustPolicy) -> LocalDispatchMode {
    LocalDispatchMode::OfflineFallback {
        runtime_dir: Some(rt.runtime_dir.clone()),
        offline_sccache_socket_rel: rt.descriptor.offline_sccache_socket.clone(),
        policy,
    }
}

/// Recover request state via `GET /v1/requests/{id}` after an ambiguous `start` response (§3.4).
fn recover_after_ambiguous_start(
    client: &BrokerClient,
    request_id: &str,
) -> Result<crate::offload::wire::RequestSnapshot> {
    let mut last_err = None;
    for attempt in 0..3u32 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(50 * u64::from(attempt)));
        }
        match client.get_request(request_id, RECOVERY_TIMEOUT) {
            Ok(snap) => {
                if snap.state == RequestState::Reserved || snap.state == RequestState::Staged {
                    bail!(
                        "remote request `{request_id}` remained in `{}` after ambiguous start; refusing duplicate execution",
                        snap.state.as_str()
                    );
                }
                return Ok(snap);
            }
            Err(err) => {
                last_err = Some(err);
            }
        }
    }
    bail!(
        "failed to recover request `{request_id}` after ambiguous start: {}",
        last_err.map_or_else(|| "unknown error".to_string(), |e| e.to_string())
    )
}

#[allow(
    clippy::too_many_arguments,
    reason = "Event dispatch forwards request, manifest, pod UID, and diagnostic rewrite context explicitly."
)]
fn dispatch_event_record(
    ev: EventRecord,
    operation: OffloadOperation,
    expected_manifest_digest: &str,
    expected_pod_uid: Option<&str>,
    remote_prefix: &str,
    local_root: &Path,
    terminal: &mut Option<TerminalResult>,
) -> Result<()> {
    validate_event_for_operation(operation, &ev)?;
    match ev.stream {
        EventStreamKind::Stdout => {
            if let Some(text) = ev.payload.as_str() {
                let rewritten = rewrite_stream_line(text, remote_prefix, local_root);
                let mut out = io::stdout().lock();
                let _ = writeln!(out, "{rewritten}");
            }
        }
        EventStreamKind::Stderr => {
            if let Some(text) = ev.payload.as_str() {
                let rewritten = rewrite_stream_line(text, remote_prefix, local_root);
                let mut err = io::stderr().lock();
                let _ = writeln!(err, "{rewritten}");
            }
        }
        EventStreamKind::Diagnostic => {
            let rewritten = rewrite_json_diagnostic(&ev.payload, remote_prefix, local_root);
            let mut out = io::stdout().lock();
            if let Ok(line) = serde_json::to_string(&rewritten) {
                let _ = writeln!(out, "{line}");
            }
        }
        EventStreamKind::Artifact => {}
        EventStreamKind::Terminal => {
            let parsed: TerminalResult =
                serde_json::from_value(ev.payload).context("decode terminal event payload")?;
            validate_terminal_for_operation(
                operation,
                &parsed,
                expected_manifest_digest,
                expected_pod_uid,
            )?;
            *terminal = Some(parsed);
        }
    }
    Ok(())
}

fn extract_terminal_from_snapshot(
    request_id: &str,
    snap: crate::offload::wire::RequestSnapshot,
    operation: OffloadOperation,
    expected_manifest_digest: &str,
    expected_pod_uid: Option<&str>,
) -> Result<Option<TerminalResult>> {
    if let Some(term) = snap.terminal_result {
        validate_terminal_for_operation(
            operation,
            &term,
            expected_manifest_digest,
            expected_pod_uid.or(snap.pod_uid.as_deref()),
        )?;
        return Ok(Some(term));
    }
    if snap.state.is_terminal() {
        bail!(
            "remote request `{request_id}` reached terminal state `{}` without terminalResult",
            snap.state.as_str()
        );
    }
    Ok(None)
}

/// Consume ordered NDJSON event pages from `GET /v1/requests/{id}/events?after=<seq>`.
///
/// Compatible with BOTH long-lived streaming brokers AND frozen `ad48e79` `gateway.rs`
/// finite-snapshot event pages: polls with bounded backoff (`25ms -> 500ms`) across
/// arbitrarily many non-terminal snapshots while `state` stays active (`Running`/`Reconciling`),
/// only failing on protocol violations, signal cancellation, or sustained idle timeout.
#[allow(
    clippy::too_many_arguments,
    reason = "Event consumer tracks request identity, cancellation, and terminal binding across streamed/polled pages."
)]
fn consume_remote_execution_events(
    client: &BrokerClient,
    request_id: &str,
    operation: OffloadOperation,
    expected_manifest_digest: &str,
    expected_pod_uid: Option<&str>,
    remote_prefix: &str,
    local_root: &Path,
    idle_timeout: Duration,
    cancel_flag: &Arc<AtomicBool>,
) -> Result<TerminalResult> {
    let mut after_seq: u64 = 0;
    let mut terminal: Option<TerminalResult> = None;
    let mut snapshot_terminal = None;
    let mut last_activity = Instant::now();
    let mut backoff_ms: u64 = 25;
    let mut consecutive_transport_errors: u32 = 0;

    loop {
        if cancel_flag.load(Ordering::SeqCst) {
            let _ = client.cancel(request_id, CANCEL_TIMEOUT);
            bail!("offload request `{request_id}` cancelled by signal");
        }
        let elapsed = last_activity.elapsed();
        if elapsed >= idle_timeout {
            bail!(
                "remote request `{request_id}` exceeded idle timeout ({}s) without terminal verdict",
                idle_timeout.as_secs()
            );
        }
        let remaining = idle_timeout.saturating_sub(elapsed);
        let prev_seq = after_seq;
        let stream_res = client.stream_events_cancellable(
            request_id,
            prev_seq,
            remaining,
            Some(cancel_flag),
            |ev| {
                let seq = ev.seq;
                dispatch_event_record(
                    ev,
                    operation,
                    expected_manifest_digest,
                    expected_pod_uid,
                    remote_prefix,
                    local_root,
                    &mut terminal,
                )?;
                if seq > after_seq {
                    after_seq = seq;
                    last_activity = Instant::now();
                    backoff_ms = 25;
                    consecutive_transport_errors = 0;
                }
                Ok(())
            },
        );

        match stream_res {
            Ok(last_seq) => {
                if last_seq > after_seq {
                    after_seq = last_seq;
                    last_activity = Instant::now();
                    backoff_ms = 25;
                    consecutive_transport_errors = 0;
                }
                if cancel_flag.load(Ordering::SeqCst) {
                    let _ = client.cancel(request_id, CANCEL_TIMEOUT);
                    bail!("offload request `{request_id}` cancelled by signal");
                }
                if let Some(term) = terminal {
                    return Ok(term);
                }
                // A terminal snapshot may have raced the last finite event
                // page. Drain diagnostics before accepting its cached result.
                if snapshot_terminal.is_some() {
                    if after_seq == prev_seq
                        && let Some(term) = snapshot_terminal
                    {
                        return Ok(term);
                    }
                    continue;
                }
                match client.get_request(request_id, RECOVERY_TIMEOUT) {
                    Ok(snap) => {
                        consecutive_transport_errors = 0;
                        if let Some(term) = extract_terminal_from_snapshot(
                            request_id,
                            snap,
                            operation,
                            expected_manifest_digest,
                            expected_pod_uid,
                        )? {
                            snapshot_terminal = Some(term);
                            continue;
                        }
                    }
                    Err(BrokerError::Cancelled) => {
                        let _ = client.cancel(request_id, CANCEL_TIMEOUT);
                        bail!("offload request `{request_id}` cancelled by signal");
                    }
                    Err(BrokerError::Protocol(msg)) => {
                        bail!("poll request after event page: {msg}");
                    }
                    Err(BrokerError::Denied { status, reason }) => {
                        bail!("poll request after event page denied ({status}): {reason}");
                    }
                    Err(err) => {
                        if cancel_flag.load(Ordering::SeqCst) {
                            let _ = client.cancel(request_id, CANCEL_TIMEOUT);
                            bail!("offload request `{request_id}` cancelled by signal");
                        }
                        consecutive_transport_errors += 1;
                        if consecutive_transport_errors > 5 {
                            bail!(
                                "remote request `{request_id}` lost broker connectivity while polling status: {err}"
                            );
                        }
                    }
                }
            }
            Err(BrokerError::Cancelled) => {
                let _ = client.cancel(request_id, CANCEL_TIMEOUT);
                bail!("offload request `{request_id}` cancelled by signal");
            }
            Err(BrokerError::Protocol(msg)) => bail!("{msg}"),
            Err(BrokerError::Denied { status, reason }) => {
                bail!("broker denied ({status}): {reason}");
            }
            Err(err) => {
                if cancel_flag.load(Ordering::SeqCst) {
                    let _ = client.cancel(request_id, CANCEL_TIMEOUT);
                    bail!("offload request `{request_id}` cancelled by signal");
                }
                if let Some(term) = terminal {
                    return Ok(term);
                }
                consecutive_transport_errors += 1;
                if consecutive_transport_errors > 5 {
                    bail!("remote request `{request_id}` lost broker connectivity: {err}");
                }
                match client.get_request(request_id, RECOVERY_TIMEOUT) {
                    Ok(snap) => {
                        consecutive_transport_errors = 0;
                        if let Some(term) = extract_terminal_from_snapshot(
                            request_id,
                            snap,
                            operation,
                            expected_manifest_digest,
                            expected_pod_uid,
                        )? {
                            snapshot_terminal = Some(term);
                        }
                    }
                    Err(BrokerError::Cancelled) => {
                        let _ = client.cancel(request_id, CANCEL_TIMEOUT);
                        bail!("offload request `{request_id}` cancelled by signal");
                    }
                    Err(BrokerError::Protocol(msg)) => bail!("{msg}"),
                    Err(BrokerError::Denied { status, reason }) => {
                        bail!("broker denied ({status}): {reason}");
                    }
                    Err(_) => {}
                }
            }
        }
        let mut sleep_remaining = Duration::from_millis(backoff_ms)
            .min(idle_timeout.saturating_sub(last_activity.elapsed()));
        while !sleep_remaining.is_zero() {
            if cancel_flag.load(Ordering::SeqCst) {
                let _ = client.cancel(request_id, CANCEL_TIMEOUT);
                bail!("offload request `{request_id}` cancelled by signal");
            }
            let slice = sleep_remaining.min(Duration::from_millis(50));
            std::thread::sleep(slice);
            sleep_remaining = sleep_remaining.saturating_sub(slice);
        }
        backoff_ms = (backoff_ms * 2).min(500);
    }
}

fn extract_executed_test_ids(
    report: &serde_json::Value,
    key: &str,
    listed: &[crate::offload::nextest::ListedNextestCase],
) -> Result<BTreeSet<TestId>> {
    let arr = report
        .get(key)
        .and_then(serde_json::Value::as_array)
        .with_context(|| format!("nextest reportJson missing `{key}` array"))?;
    let mut set = BTreeSet::new();
    for item in arr {
        let bin = item
            .get("binaryId")
            .and_then(serde_json::Value::as_str)
            .context("executed test entry missing `binaryId`")?;
        let name = item
            .get("testName")
            .and_then(serde_json::Value::as_str)
            .context("executed test entry missing `testName`")?;
        set.insert(canonicalize_nextest_test_id(bin, name, listed));
    }
    Ok(set)
}

/// Execute ONLY `plan.local_tests` locally with `--no-tests=fail` and `--message-format libtest-json-plus`,
/// returning the ACTUAL observed executed `TestId`s (never trusting planned counts blindly).
fn execute_local_nextest_partition(
    plan: &TestPartitionPlan,
    cargo_bin: &Path,
    orig_nextest_args: &[String],
    cwd: &Path,
    cancelled: &AtomicBool,
) -> Result<(BTreeSet<TestId>, i32)> {
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    execute_local_nextest_partition_with(
        plan,
        cargo_bin,
        orig_nextest_args,
        cwd,
        cancelled,
        &mut stdout,
        &mut stderr,
    )
}

fn execute_local_nextest_partition_with(
    plan: &TestPartitionPlan,
    cargo_bin: &Path,
    orig_nextest_args: &[String],
    cwd: &Path,
    cancelled: &AtomicBool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Result<(BTreeSet<TestId>, i32)> {
    if plan.local_tests.is_empty() {
        return Ok((BTreeSet::new(), 0));
    }

    // Strip any user `--no-tests` / `--message-format` flags that could hide zero-test execution.
    let mut local_args = Vec::with_capacity(orig_nextest_args.len() + 6);
    let mut i = 0usize;
    let mut after_dash_dash = false;
    while i < orig_nextest_args.len() {
        let cur = &orig_nextest_args[i];
        if cur == "--" {
            after_dash_dash = true;
            local_args.push(cur.clone());
            i += 1;
            continue;
        }
        if !after_dash_dash {
            if cur == "--no-tests" || cur == "--message-format" {
                i += 2;
                continue;
            }
            if cur.starts_with("--no-tests=") || cur.starts_with("--message-format=") {
                i += 1;
                continue;
            }
        }
        local_args.push(cur.clone());
        i += 1;
    }

    if let Some(expr) = TestPartitionPlan::build_nextest_filter_expr(&plan.local_tests) {
        local_args = apply_intersected_nextest_filterset(&local_args, &expr);
    }
    let insert_pos = local_args
        .iter()
        .position(|a| a == "--")
        .unwrap_or(local_args.len());
    let injected = vec![
        "--no-tests=fail".to_string(),
        "--message-format".to_string(),
        "libtest-json-plus".to_string(),
    ];
    local_args.splice(insert_pos..insert_pos, injected);

    let mut command = Command::new(cargo_bin);
    command
        .current_dir(cwd)
        .env("NEXTEST_EXPERIMENTAL_LIBTEST_JSON", "1")
        .arg("nextest")
        .args(&local_args);
    #[cfg(target_os = "linux")]
    let result = local_nextest_output(&mut command, cancelled);
    #[cfg(not(target_os = "linux"))]
    let result = command.output();
    let out = result.with_context(|| {
        format!(
            "failed to run local nextest partition via `{}`",
            cargo_bin.display()
        )
    })?;

    let stdout_str = String::from_utf8_lossy(&out.stdout);
    let _ = stderr.write_all(&out.stderr);
    let _ = stdout.write_all(&out.stdout);
    let _ = stdout.flush();
    if cancelled.load(Ordering::SeqCst) {
        bail!("local nextest partition cancelled by signal");
    }
    let observed =
        parse_nextest_libtest_json_executed_with_inventory(&stdout_str, &plan.listed_cases);
    Ok((observed, out.status.code().unwrap_or(1)))
}

#[cfg(target_os = "linux")]
fn local_nextest_output(
    command: &mut Command,
    cancelled: &AtomicBool,
) -> io::Result<std::process::Output> {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    use std::process::{Output, Stdio};

    let signals = super::ChildSignals::new()?;
    if cancelled.load(Ordering::SeqCst) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "nextest cancelled",
        ));
    }
    // Cargo and its test runner share a private group. Drain both pipes
    // concurrently while the parent relays signals and owns child reaping.
    let mut child = command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let (Some(mut out), Some(mut err)) = (child.stdout.take(), child.stderr.take()) else {
        unreachable!("both nextest streams are piped");
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let status = std::thread::scope(|scope| {
        let read_out = scope.spawn(|| out.read_to_end(&mut stdout));
        let read_err = scope.spawn(|| err.read_to_end(&mut stderr));
        let status = signals.wait(&mut child, rustix::process::kill_process_group);
        for reader in [read_out, read_err] {
            reader
                .join()
                .map_err(|_| io::Error::other("nextest reader panicked"))??;
        }
        status
    })?;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

fn elapsed_ms(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;

    use super::*;
    use crate::offload::nextest::ListedNextestCase;

    // The first argument to Cargo is "nextest". Let sh read it as a script
    // instead of executing a freshly written file: a parallel fork can inherit
    // its writable descriptor until exec, causing ETXTBSY on Linux.
    fn nextest_shell(dir: &Path, script: &str) -> &'static Path {
        fs::write(dir.join("nextest"), script).expect("write nextest fixture");
        Path::new("/bin/sh")
    }

    fn local_plan() -> TestPartitionPlan {
        let target = TestId {
            binary_id: "queryfabric::unit".to_string(),
            test_name: "dbus_session".to_string(),
        };
        let local_tests = BTreeSet::from([target.clone()]);
        let listed = vec![ListedNextestCase {
            id: target,
            package_name: "queryfabric".to_string(),
            binary_name: "unit".to_string(),
            ignored: false,
            filter_matches: true,
        }];
        TestPartitionPlan {
            policy_version: 1,
            repo_id: "caniko/queryfabric".to_string(),
            requested_inventory: local_tests.clone(),
            remote_tests: BTreeSet::new(),
            local_tests,
            blocked_tests: Vec::new(),
            classifications: BTreeMap::new(),
            listed_cases: listed,
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn local_nextest_cancellation_overrides_success() {
        // Isolate process-wide signal handlers from the other tests.
        const CHILD: &str = "HARBOR_TEST_NEXTEST_SIGNAL_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "offload::cli::tests::local_nextest_cancellation_overrides_success",
                ])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success(), "{status}");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        for signal in ["INT", "TERM"] {
            let cargo = nextest_shell(
                dir.path(),
                &format!(
                    "trap 'echo received; exit 0' {signal}\nkill -{signal} \"$PPID\"\nsleep 1\nexit 42\n"
                ),
            );
            let cancelled = Arc::new(AtomicBool::new(false));
            let _guard = crate::offload::SignalGuards::install(&cancelled).unwrap();
            let mut stdout = Vec::new();
            let err = execute_local_nextest_partition_with(
                &local_plan(),
                cargo,
                &["run".to_owned()],
                dir.path(),
                &cancelled,
                &mut stdout,
                &mut io::sink(),
            )
            .unwrap_err();
            assert_eq!(stdout, b"received\n", "{signal}");
            assert!(err.to_string().contains("cancelled by signal"));
        }
    }

    #[test]
    fn local_nextest_partition_relays_stdout_and_stderr_while_parsing_ids() {
        let dir = tempfile::tempdir().expect("tempdir");
        let args_log = dir.path().join("args.log");
        let stdout_suite = r#"{"type":"suite","event":"started","test_count":1}"#;
        let stdout_test = r#"{"type":"test","event":"ok","name":"queryfabric::unit$dbus_session"}"#;
        let stderr_line = "local nextest diagnostics";
        let cargo = nextest_shell(
            dir.path(),
            &format!(
                "set -eu\nprintf '%s\\n' \"$0 $*\" > args.log\nprintf '%s\\n' '{stdout_suite}' '{stdout_test}'\nprintf '%s\\n' '{stderr_line}' >&2\n"
            ),
        );

        let plan = local_plan();

        let orig_args = vec!["run".to_string(), "--message-format=human".to_string()];
        let mut relayed_stdout = Vec::new();
        let mut relayed_stderr = Vec::new();
        let (executed, exit_code) = execute_local_nextest_partition_with(
            &plan,
            cargo,
            &orig_args,
            dir.path(),
            &AtomicBool::new(false),
            &mut relayed_stdout,
            &mut relayed_stderr,
        )
        .expect("local nextest partition must execute");

        assert_eq!(exit_code, 0);
        assert_eq!(executed, plan.local_tests);
        assert_eq!(
            String::from_utf8(relayed_stdout).expect("utf8 stdout"),
            format!("{stdout_suite}\n{stdout_test}\n"),
            "captured local partition stdout must be relayed unchanged for callers"
        );
        assert_eq!(
            String::from_utf8(relayed_stderr).expect("utf8 stderr"),
            format!("{stderr_line}\n")
        );
        let passed_args = fs::read_to_string(args_log).expect("read args log");
        assert!(passed_args.contains("--no-tests=fail"));
        assert!(passed_args.contains("--message-format libtest-json-plus"));
        assert!(passed_args.contains("binary_id(=queryfabric::unit)"));
        assert!(passed_args.contains("test(=dbus_session)"));
    }
}
