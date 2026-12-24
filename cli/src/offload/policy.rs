//! CLI routing precedence, remote eligibility policy, Apple/SDK guardrails,
//! recursive external path dependency detection, and multi-tier capability selection (§3.4, §4.2–4.3).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use toml_edit::{DocumentMut, Item, TableLike};
use walkdir::WalkDir;

use crate::offload::cargo_config::{
    CargoProjectionReport, inspect_external_cargo_configs, is_apple_target, is_target_spec_path,
    read_regular_file_bounded, resolve_local_cargo_config_env,
};
use crate::offload::local::is_sccache_binary;
use crate::offload::snapshot::forbidden_path_reason;
use crate::offload::wire::{OffloadOperation, PoolStatus, WireOffloadMode};

/// Bounded file read size during pre-reservation policy checks (4 MiB).
const MAX_POLICY_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// Resolved offload execution mode after applying `--local-only > HARBOR_OFFLOAD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EffectiveOffloadMode {
    Local,
    Auto,
    Remote,
}

impl EffectiveOffloadMode {
    /// Convert non-local mode to the wire reservation mode.
    #[must_use]
    pub const fn to_wire_mode(self) -> Option<WireOffloadMode> {
        match self {
            Self::Local => None,
            Self::Auto => Some(WireOffloadMode::Auto),
            Self::Remote => Some(WireOffloadMode::Remote),
        }
    }

    /// Lowercase display string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Auto => "auto",
            Self::Remote => "remote",
        }
    }
}

/// Resolve offload mode with strict precedence: `--local-only` > `HARBOR_OFFLOAD=local|auto|remote`
/// (default `auto`). Invalid `HARBOR_OFFLOAD` values ALWAYS fail with a usage error.
pub fn resolve_offload_mode(
    local_only_flag: bool,
    env_value: Option<&str>,
) -> Result<EffectiveOffloadMode> {
    let env_mode = match env_value {
        None | Some("" | "auto") => EffectiveOffloadMode::Auto,
        Some("local") => EffectiveOffloadMode::Local,
        Some("remote") => EffectiveOffloadMode::Remote,
        Some(other) => {
            bail!(
                "invalid HARBOR_OFFLOAD value `{other}`: expected one of `local`, `auto`, `remote`"
            );
        }
    };
    if local_only_flag {
        Ok(EffectiveOffloadMode::Local)
    } else {
        Ok(env_mode)
    }
}

/// Parsed and authorized remote Cargo invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedInvocation {
    pub operation: OffloadOperation,
    /// Arguments sent to the remote Cargo worker (for `cargo run`, strictly BEFORE `--`;
    /// accepted `--manifest-path` normalized to workspace-relative POSIX path).
    pub remote_argv: Vec<String>,
    /// Post-`--` arguments for `cargo run` kept strictly local (never transmitted to the worker).
    pub local_run_args: Vec<String>,
    /// Explicit `-j` / `--jobs` / `--test-threads` passed on the CLI, if any.
    pub explicit_cli_jobs: Option<u32>,
    /// Explicitly requested single executable name (`--bin <NAME>` or `--example <NAME>`)
    /// for `cargo run` (or a single non-glob build selector).
    pub requested_bin: Option<String>,
    /// Full ordered list of `--bin` / `--example` selectors (including multi-target and globs).
    pub requested_bins: Vec<String>,
    /// Explicitly selected package name (`-p` / `--package`), if any.
    pub selected_package: Option<String>,
    /// Requested `--target` triples from CLI / env / config.
    pub target_triples: Vec<String>,
    /// Optional explicit `--manifest-path` normalized relative to workspace root.
    pub manifest_rel_path: Option<String>,
    /// Explicit nextest configuration that must be staged as a regular file.
    pub nextest_config_rel_path: Option<String>,
}

/// Concrete reason a Cargo invocation is refused for remote generic-K8s offload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteDenial {
    UnsupportedOperation {
        subcommand: String,
        reason: String,
    },
    ForbiddenFlag {
        flag: String,
        reason: String,
    },
    ManifestOutsideWorkspace {
        path: String,
    },
    ExternalPathDependency {
        manifest: String,
        dep: String,
        path: String,
    },
    CustomTargetRunner {
        source: String,
        runner: String,
    },
    AppleDarwinTarget {
        target: String,
    },
    MacosSdkConsumer {
        evidence: String,
    },
    CargoConfigConflict {
        file: String,
        key: String,
        reason: String,
    },
    NonRegularManifest {
        path: String,
        reason: String,
    },
    UnsupportedEnvironmentOverride {
        key: String,
        reason: String,
    },
}
impl std::fmt::Display for RemoteDenial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedOperation { subcommand, reason } => {
                write!(
                    f,
                    "operation `{subcommand}` is not authorized for remote offload: {reason}"
                )
            }
            Self::ForbiddenFlag { flag, reason } => {
                write!(f, "flag `{flag}` is refused for remote offload: {reason}")
            }
            Self::ManifestOutsideWorkspace { path } => {
                write!(f, "--manifest-path `{path}` escapes the workspace root")
            }
            Self::ExternalPathDependency {
                manifest,
                dep,
                path,
            } => {
                write!(
                    f,
                    "external path dependency `{dep}` = `{path}` in `{manifest}` lies outside the snapshot root"
                )
            }
            Self::CustomTargetRunner { source, runner } => {
                write!(
                    f,
                    "custom target runner `{runner}` ({source}) is refused for remote offload"
                )
            }
            Self::AppleDarwinTarget { target } => {
                write!(
                    f,
                    "Apple/macOS target `{target}` is strictly local and forbidden on generic-K8s offload"
                )
            }
            Self::MacosSdkConsumer { evidence } => {
                write!(
                    f,
                    "Apple-licensed `harbor-macos-sdk` consumer ({evidence}) must stay strictly local"
                )
            }
            Self::CargoConfigConflict { file, key, reason } => {
                write!(f, "Cargo config conflict in `{file}` at `{key}`: {reason}")
            }
            Self::NonRegularManifest { path, reason } => {
                write!(
                    f,
                    "non-regular workspace metadata file `{path}` refused: {reason}"
                )
            }
            Self::UnsupportedEnvironmentOverride { key, reason } => {
                write!(
                    f,
                    "environment override `{key}` is refused for remote offload: {reason}"
                )
            }
        }
    }
}

impl std::error::Error for RemoteDenial {}

/// Evaluate whether `cargo <subcommand> <args...>` in `workspace_root` / `working_dir`
/// is authorized for remote generic-K8s offload.
#[allow(
    clippy::too_many_lines,
    reason = "Remote eligibility checks every Cargo flag, alias, target, and environment invariant fail-closed in one place."
)]
pub fn evaluate_remote_eligibility(
    workspace_root: &Path,
    working_dir: &Path,
    subcommand: &str,
    raw_args: &[String],
    env_vars: &BTreeMap<String, String>,
    projection: &CargoProjectionReport,
) -> std::result::Result<AuthorizedInvocation, RemoteDenial> {
    if subcommand.starts_with('+') {
        return Err(RemoteDenial::UnsupportedOperation {
            subcommand: subcommand.to_string(),
            reason: "alternate toolchain overrides are refused for remote offload".to_string(),
        });
    }
    let canonical_root =
        fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let canonical_cwd = fs::canonicalize(working_dir).unwrap_or_else(|_| working_dir.to_path_buf());
    let external_configs =
        inspect_external_cargo_configs(&canonical_root, &canonical_cwd, Some(env_vars));

    if projection
        .configured_aliases
        .iter()
        .chain(external_configs.configured_aliases.iter())
        .any(|alias| alias == subcommand)
    {
        return Err(RemoteDenial::UnsupportedOperation {
            subcommand: subcommand.to_string(),
            reason: "Cargo [alias] commands are refused for remote offload".to_string(),
        });
    }

    let operation = match subcommand {
        "check" => OffloadOperation::CargoCheck,
        "clippy" => OffloadOperation::CargoClippy,
        "build" => OffloadOperation::CargoBuild,
        "run" => OffloadOperation::CargoRun,
        "nextest" => {
            if raw_args.first().map(String::as_str) != Some("run") {
                return Err(RemoteDenial::UnsupportedOperation {
                    subcommand: format!("nextest {}", raw_args.first().map_or("", String::as_str)),
                    reason: "only `cargo nextest run` is authorized for remote offload".to_string(),
                });
            }
            OffloadOperation::CargoNextest
        }
        other => {
            return Err(RemoteDenial::UnsupportedOperation {
                subcommand: other.to_string(),
                reason: "only `check`, `clippy`, `nextest run`, `build`, and `run` are authorized"
                    .to_string(),
            });
        }
    };
    let (cargo_args_slice, post_dash_slice, local_run_args) =
        if operation == OffloadOperation::CargoRun {
            let (cargo_slice, run_args) = split_cargo_run_args(raw_args)?;
            (cargo_slice, None, run_args)
        } else {
            let (cargo_slice, tail) = match raw_args.iter().position(|a| a == "--") {
                Some(idx) => (&raw_args[..idx], Some(&raw_args[idx + 1..])),
                None => (raw_args, None),
            };
            (cargo_slice, tail, Vec::new())
        };

    let mut explicit_cli_jobs: Option<u32> = None;
    let mut requested_bin = None;
    let mut requested_bins = Vec::new();
    let mut selected_package = None;
    let mut has_cli_target = false;
    let mut target_triples = Vec::new();
    let mut manifest_rel_path = None;
    let mut nextest_config_rel_path = None;
    let mut nextest_profile = env_vars.get("NEXTEST_PROFILE");
    let mut rewritten_cargo_args = Vec::with_capacity(cargo_args_slice.len());
    let mut idx = 0usize;
    while idx < cargo_args_slice.len() {
        let arg = &cargo_args_slice[idx];
        if operation == OffloadOperation::CargoNextest {
            let flag = arg.split('=').next().unwrap_or(arg);
            // Both list and run need the same profile default-filter. An
            // explicit CLI profile takes precedence over NEXTEST_PROFILE.
            if flag == "--profile" || arg.starts_with("-P") {
                nextest_profile = None;
            }
            if flag == "--config-file" {
                let invalid = || RemoteDenial::ForbiddenFlag {
                    flag: flag.to_owned(),
                    reason: "nextest requires one regular configuration file inside the snapshot"
                        .to_owned(),
                };
                let raw = take_flag_value(cargo_args_slice, &mut idx, flag).ok_or_else(invalid)?;
                let path = canonical_cwd.join(&raw);
                let resolved = fs::canonicalize(&path).map_err(|_| invalid())?;
                let rel = resolved
                    .strip_prefix(&canonical_root)
                    .ok()
                    .and_then(Path::to_str)
                    .ok_or_else(invalid)?;
                if nextest_config_rel_path.is_some()
                    || resolved != lexical_normalize(&path)
                    || !resolved.is_file()
                    || forbidden_path_reason(rel, true).is_some()
                {
                    return Err(invalid());
                }
                // Both `nextest list` and `run` use the reconstructed working
                // directory, which need not be the workspace root.
                let cwd_rel = canonical_cwd
                    .strip_prefix(&canonical_root)
                    .map_err(|_| invalid())?;
                let prefix = "../".repeat(cwd_rel.components().count());
                rewritten_cargo_args.push(format!("--config-file={prefix}{rel}"));
                nextest_config_rel_path = Some(rel.to_owned());
                continue;
            }
            if matches!(flag, "--tool-config-file" | "--user-config-file") {
                if flag == "--user-config-file"
                    && take_flag_value(cargo_args_slice, &mut idx, flag).as_deref() == Some("none")
                {
                    rewritten_cargo_args.push("--user-config-file=none".to_owned());
                    continue;
                }
                return Err(RemoteDenial::ForbiddenFlag {
                    flag: flag.to_owned(),
                    reason: "nextest tool and user config paths are host-local".to_owned(),
                });
            }
        }
        if arg == "--config" || arg.starts_with("--config=") {
            return Err(RemoteDenial::ForbiddenFlag {
                flag: "--config".to_string(),
                reason: "ad-hoc Cargo --config overrides are refused for remote offload"
                    .to_string(),
            });
        }
        if arg == "--target-dir" || arg.starts_with("--target-dir=") {
            return Err(RemoteDenial::ForbiddenFlag {
                flag: "--target-dir".to_string(),
                reason: "worker owns CARGO_TARGET_DIR=/state/target".to_string(),
            });
        }
        if arg == "--build-dir" || arg.starts_with("--build-dir=") {
            return Err(RemoteDenial::ForbiddenFlag {
                flag: "--build-dir".to_string(),
                reason: "worker owns CARGO_BUILD_BUILD_DIR=/state/build".to_string(),
            });
        }
        if arg == "--out-dir"
            || arg.starts_with("--out-dir=")
            || arg == "--artifact-dir"
            || arg.starts_with("--artifact-dir=")
        {
            return Err(RemoteDenial::ForbiddenFlag {
                flag: arg.split('=').next().unwrap_or(arg).to_string(),
                reason: "custom output directory overrides are refused for remote offload"
                    .to_string(),
            });
        }
        if arg == "--lockfile-path" || arg.starts_with("--lockfile-path=") {
            return Err(RemoteDenial::ForbiddenFlag {
                flag: "--lockfile-path".to_string(),
                reason: "custom Cargo --lockfile-path overrides are refused for remote offload"
                    .to_string(),
            });
        }
        if operation == OffloadOperation::CargoClippy
            && (arg == "--fix" || arg.starts_with("--fix="))
        {
            return Err(RemoteDenial::ForbiddenFlag {
                flag: "--fix".to_string(),
                reason: "source-mutating `cargo clippy --fix` must execute locally".to_string(),
            });
        }

        if let Some(val) =
            take_long_or_short_value_flag(cargo_args_slice, &mut idx, "--manifest-path", "-m")
        {
            let rel = validate_manifest_inside_root(&canonical_root, &canonical_cwd, &val)?;
            // Rewrite absolute/relative workstation manifest path to clean workspace-relative POSIX path!
            rewritten_cargo_args.push("--manifest-path".to_string());
            rewritten_cargo_args.push(rel.clone());
            manifest_rel_path = Some(rel);
            continue;
        }
        if arg == "--target" || arg.starts_with("--target=") {
            let val = take_flag_value(cargo_args_slice, &mut idx, "--target")
                .filter(|target| !target.trim().is_empty() && !is_target_spec_path(target))
                .ok_or_else(|| RemoteDenial::ForbiddenFlag {
                    flag: "--target".to_owned(),
                    reason:
                        "remote builds require a target triple, not a target specification path"
                            .to_owned(),
                })?;
            has_cli_target = true;
            target_triples.push(val.clone());
            rewritten_cargo_args.push("--target".to_string());
            rewritten_cargo_args.push(val);
            continue;
        }
        if let Some(val) =
            take_long_or_short_value_flag(cargo_args_slice, &mut idx, "--package", "-p")
        {
            selected_package = Some(val.clone());
            rewritten_cargo_args.push("--package".to_string());
            rewritten_cargo_args.push(val);
            continue;
        }
        if let Some(val) = take_flag_value(cargo_args_slice, &mut idx, "--bin") {
            requested_bins.push(val.clone());
            rewritten_cargo_args.push("--bin".to_string());
            rewritten_cargo_args.push(val);
            continue;
        }
        if let Some(val) = take_flag_value(cargo_args_slice, &mut idx, "--example") {
            requested_bins.push(val.clone());
            rewritten_cargo_args.push("--example".to_string());
            rewritten_cargo_args.push(val);
            continue;
        }
        if let Some((flag_used, val)) = take_jobs_flag(cargo_args_slice, &mut idx, operation) {
            if let Ok(parsed) = val.parse::<u32>()
                && parsed > 0
            {
                explicit_cli_jobs = Some(match explicit_cli_jobs {
                    Some(prev) => prev.min(parsed),
                    None => parsed,
                });
            }
            rewritten_cargo_args.push(flag_used);
            rewritten_cargo_args.push(val);
            continue;
        }
        rewritten_cargo_args.push(arg.clone());
        idx += 1;
    }
    if operation == OffloadOperation::CargoNextest
        && let Some(profile) = nextest_profile
    {
        rewritten_cargo_args.push(format!("--profile={profile}"));
    }

    if operation == OffloadOperation::CargoRun {
        requested_bin = requested_bins.last().cloned();
        if requested_bin.is_none()
            && let Some(default_run) = resolve_default_run_bin(
                &canonical_root,
                &canonical_cwd,
                manifest_rel_path.as_deref(),
                selected_package.as_deref(),
            )?
        {
            requested_bin = Some(default_run.clone());
            requested_bins.push(default_run.clone());
            rewritten_cargo_args.push("--bin".to_string());
            rewritten_cargo_args.push(default_run);
        }
    } else if requested_bins.len() == 1 && !requested_bins[0].contains(['*', '?', '[']) {
        requested_bin = Some(requested_bins[0].clone());
    }

    if let Some(env_target) = env_vars.get("CARGO_BUILD_TARGET") {
        let trimmed = env_target.trim();
        if !trimmed.is_empty() {
            target_triples.push(trimmed.to_string());
            if !has_cli_target {
                if is_target_spec_path(trimmed) {
                    return Err(RemoteDenial::UnsupportedEnvironmentOverride {
                        key: "CARGO_BUILD_TARGET".to_owned(),
                        reason: "custom target specifications require a local build".to_owned(),
                    });
                }
                rewritten_cargo_args.push("--target".to_string());
                rewritten_cargo_args.push(trimmed.to_string());
            }
        }
    }
    target_triples.extend(projection.configured_targets.iter().cloned());
    target_triples.extend(external_configs.configured_targets.iter().cloned());

    let remote_argv = if operation == OffloadOperation::CargoRun {
        rewritten_cargo_args
    } else {
        let mut combined = rewritten_cargo_args;
        if let Some(tail) = post_dash_slice {
            combined.push("--".to_string());
            combined.extend(tail.iter().cloned());
        }
        combined
    };

    for triple in &target_triples {
        if is_apple_target(triple) {
            return Err(RemoteDenial::AppleDarwinTarget {
                target: triple.clone(),
            });
        }
    }

    // Cargo prefers RUSTC_WRAPPER (including an explicit opt-out) to
    // CARGO_BUILD_RUSTC_WRAPPER. The worker inherits neither. A custom
    // wrapper can change codegen even if it also invokes sccache.
    if let Some((key, wrapper)) = env_vars
        .get_key_value("RUSTC_WRAPPER")
        .or_else(|| env_vars.get_key_value("CARGO_BUILD_RUSTC_WRAPPER"))
        && !wrapper.is_empty()
        && !is_sccache_binary(Path::new(wrapper))
    {
        return Err(RemoteDenial::UnsupportedEnvironmentOverride {
            key: key.clone(),
            reason: "the worker cannot reproduce a custom compiler wrapper".to_owned(),
        });
    }

    for (k, v) in env_vars {
        let is_encoded_flags = matches!(
            k.as_str(),
            "CARGO_ENCODED_RUSTFLAGS" | "CARGO_ENCODED_RUSTDOCFLAGS"
        );
        if (is_encoded_flags && v.is_empty()) || (!is_encoded_flags && v.trim().is_empty()) {
            continue;
        }
        if k.starts_with("CARGO_TARGET_") && k.ends_with("_RUNNER") {
            return Err(RemoteDenial::CustomTargetRunner {
                source: format!("env {k}"),
                runner: v.clone(),
            });
        }
        if k.starts_with("CARGO_TARGET_") && k.ends_with("_RUSTFLAGS") {
            return Err(RemoteDenial::UnsupportedEnvironmentOverride {
                key: k.clone(),
                reason: "target-specific rustflags overrides are not forwarded to remote workers; run locally or configure `target.<triple>.rustflags` in workspace Cargo config".to_string(),
            });
        }
        if is_encoded_flags
            || matches!(
                k.as_str(),
                "RUSTFLAGS"
                    | "CARGO_BUILD_RUSTFLAGS"
                    | "RUSTDOCFLAGS"
                    | "CARGO_BUILD_RUSTDOCFLAGS"
                    | "RUSTC"
                    | "RUSTDOC"
                    | "RUST_TARGET_PATH"
                    | "RUSTC_WORKSPACE_WRAPPER"
                    | "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER"
                    | "CARGO_BUILD_RUSTC"
                    | "CARGO_BUILD_RUSTDOC"
                    | "CARGO_RESOLVER_LOCKFILE_PATH"
            )
            // Even a bare linker name is resolved on the caller's PATH and
            // can override a different linker from the locked dev shell.
            || (k.starts_with("CARGO_TARGET_") && k.ends_with("_LINKER"))
            || k.starts_with("CARGO_PROFILE_")
            || k.starts_with("CARGO_UNSTABLE_")
        {
            return Err(RemoteDenial::UnsupportedEnvironmentOverride {
                key: k.clone(),
                reason: "environment-selected compilation settings are not forwarded to remote workers; run locally or configure them in workspace Cargo config".to_string(),
            });
        }
    }

    // Refuse non-regular `flake.nix` / `flake.lock` (e.g. FIFO blocking trap) and detect macOS SDK consumers.
    if let Some(evidence) = detect_macos_sdk_consumer_checked(&canonical_root, env_vars)? {
        return Err(RemoteDenial::MacosSdkConsumer { evidence });
    }

    if let Some(first) = projection
        .conflicts
        .iter()
        .chain(external_configs.conflicts.iter())
        .next()
    {
        if first.key.ends_with(".runner") {
            return Err(RemoteDenial::CustomTargetRunner {
                source: format!("{}:{}", first.file, first.key),
                runner: first.reason.clone(),
            });
        }
        return Err(RemoteDenial::CargoConfigConflict {
            file: first.file.clone(),
            key: first.key.clone(),
            reason: first.reason.clone(),
        });
    }
    if let Some(conflict) = projection.env_override_conflict(env_vars) {
        return Err(RemoteDenial::CargoConfigConflict {
            file: conflict.file,
            key: conflict.key,
            reason: conflict.reason,
        });
    }

    check_external_path_dependencies(
        &canonical_root,
        &canonical_cwd,
        manifest_rel_path.as_deref(),
        operation == OffloadOperation::CargoRun,
    )?;

    Ok(AuthorizedInvocation {
        operation,
        remote_argv,
        local_run_args,
        explicit_cli_jobs,
        requested_bin,
        requested_bins,
        selected_package,
        target_triples,
        manifest_rel_path,
        nextest_config_rel_path,
    })
}

/// Returns whether a `cargo nextest run` invocation requests compile-only mode (`--no-run`
/// appearing before any `--` test-binary separator).
#[must_use]
pub fn nextest_is_compile_only(args: &[String]) -> bool {
    args.iter()
        .take_while(|a| a.as_str() != "--")
        .any(|a| a == "--no-run")
}

/// Split `cargo run [OPTIONS] [ARGS]...` into Cargo compilation options and local
/// program arguments, matching Cargo's `trailing_var_arg` semantics both with and
/// without an explicit `--` separator.
fn split_cargo_run_args(
    raw_args: &[String],
) -> std::result::Result<(&[String], Vec<String>), RemoteDenial> {
    let mut idx = 0usize;
    while idx < raw_args.len() {
        let arg = &raw_args[idx];
        if arg == "--" {
            return Ok((&raw_args[..idx], raw_args[idx + 1..].to_vec()));
        }
        if !arg.starts_with('-') || arg == "-" {
            return Ok((&raw_args[..idx], raw_args[idx..].to_vec()));
        }
        if arg.contains('=') {
            idx += 1;
            continue;
        }
        if is_cargo_run_value_flag(arg) {
            idx = (idx + 2).min(raw_args.len());
            continue;
        }
        if is_cargo_run_bool_or_attached_flag(arg) {
            idx += 1;
            continue;
        }
        // An unrecognized option before any non-option token is ambiguous without `--`:
        // fail closed so auto mode can fall back locally rather than misclassifying
        // a Cargo option value as a program argument (or vice versa).
        if raw_args[idx + 1..]
            .iter()
            .take_while(|a| a.as_str() != "--")
            .any(|a| !a.starts_with('-') || a == "-")
        {
            return Err(RemoteDenial::UnsupportedOperation {
                subcommand: "run".to_string(),
                reason: format!(
                    "unrecognized `cargo run` option `{arg}` before positional argument; pass `--` or stay local"
                ),
            });
        }
        idx += 1;
    }
    Ok((raw_args, Vec::new()))
}

fn is_cargo_run_value_flag(arg: &str) -> bool {
    matches!(
        arg,
        "--message-format"
            | "--color"
            | "--config"
            | "-Z"
            | "-p"
            | "--package"
            | "--bin"
            | "--example"
            | "-F"
            | "--features"
            | "-j"
            | "--jobs"
            | "--profile"
            | "--target"
            | "--target-dir"
            | "--build-dir"
            | "--out-dir"
            | "--artifact-dir"
            | "-m"
            | "--manifest-path"
            | "--lockfile-path"
            | "-C"
    )
}

fn is_cargo_run_bool_or_attached_flag(arg: &str) -> bool {
    if matches!(
        arg,
        "--verbose"
            | "--quiet"
            | "--help"
            | "--all-features"
            | "--no-default-features"
            | "--keep-going"
            | "--release"
            | "--unit-graph"
            | "--timings"
            | "--ignore-rust-version"
            | "--locked"
            | "--offline"
            | "--frozen"
            | "--future-incompat-report"
    ) {
        return true;
    }
    if arg.starts_with('-')
        && !arg.starts_with("--")
        && arg.len() > 1
        && arg[1..]
            .bytes()
            .all(|b| matches!(b, b'v' | b'q' | b'r' | b'h'))
    {
        return true;
    }
    arg.len() > 2 && matches!(&arg[..2], "-p" | "-F" | "-j" | "-Z" | "-m" | "-C")
}

/// Clamp any explicit `-j` / `--jobs` / `--test-threads` flags in `remote_argv` so
/// CLI parallelism flags can NEVER bypass the computed `worker_jobs` capacity budget.
#[must_use]
pub fn clamp_remote_argv_parallelism(
    argv: &[String],
    operation: OffloadOperation,
    worker_jobs: u32,
) -> Vec<String> {
    let mut out = Vec::with_capacity(argv.len());
    let mut idx = 0usize;
    let mut seen_dash_dash = false;
    let cap_str = worker_jobs.max(1).to_string();

    while idx < argv.len() {
        let cur = &argv[idx];
        if cur == "--" {
            seen_dash_dash = true;
            out.push(cur.clone());
            idx += 1;
            continue;
        }
        if !seen_dash_dash && let Some((flag_name, val)) = take_jobs_flag(argv, &mut idx, operation)
        {
            let clamped = val
                .parse::<u32>()
                .ok()
                .filter(|&n| n > 0 && n <= worker_jobs)
                .map_or_else(|| cap_str.clone(), |n| n.to_string());
            out.push(flag_name);
            out.push(clamped);
            continue;
        }
        out.push(cur.clone());
        idx += 1;
    }
    out
}

/// Detect whether the workspace consumes Apple-licensed `harbor-macos-sdk` (keeping SDK builds strictly local).
#[must_use]
pub fn detect_macos_sdk_consumer(
    workspace_root: &Path,
    env_vars: &BTreeMap<String, String>,
) -> Option<String> {
    detect_macos_sdk_consumer_checked(workspace_root, env_vars)
        .ok()
        .flatten()
}

fn detect_macos_sdk_consumer_checked(
    workspace_root: &Path,
    env_vars: &BTreeMap<String, String>,
) -> std::result::Result<Option<String>, RemoteDenial> {
    for key in ["HARBOR_MACOS_SDK", "OSXCROSS_ROOT", "SDKROOT"] {
        if let Some(val) = env_vars.get(key)
            && !val.trim().is_empty()
        {
            return Ok(Some(format!("environment variable {key} is set")));
        }
    }

    let flake_nix = workspace_root.join("flake.nix");
    if fs::symlink_metadata(&flake_nix).is_ok() {
        let text = read_regular_file_bounded(&flake_nix, MAX_POLICY_FILE_BYTES).map_err(|e| {
            RemoteDenial::NonRegularManifest {
                path: "flake.nix".to_string(),
                reason: e.to_string(),
            }
        })?;
        for (line_no, raw_line) in text.lines().enumerate() {
            let code = strip_nix_line_comment(raw_line);
            for needle in [
                "harbor-macos-sdk-pin",
                "harbor-macos-sdk",
                "macosSdkStorePath",
                "macosSdkOutputHash",
            ] {
                if code.contains(needle) {
                    return Ok(Some(format!(
                        "flake.nix:{} references `{needle}`",
                        line_no + 1
                    )));
                }
            }
        }
    }

    let flake_lock = workspace_root.join("flake.lock");
    if fs::symlink_metadata(&flake_lock).is_ok() {
        let text = read_regular_file_bounded(&flake_lock, MAX_POLICY_FILE_BYTES).map_err(|e| {
            RemoteDenial::NonRegularManifest {
                path: "flake.lock".to_string(),
                reason: e.to_string(),
            }
        })?;
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text)
            && let Some(nodes) = json.get("nodes").and_then(serde_json::Value::as_object)
        {
            for (node_name, node_val) in nodes {
                if node_name.contains("macos-sdk") {
                    return Ok(Some(format!("flake.lock node `{node_name}`")));
                }
                if let Some(repo) = node_val
                    .pointer("/locked/repo")
                    .or_else(|| node_val.pointer("/original/repo"))
                    .and_then(serde_json::Value::as_str)
                    && repo.contains("macos-sdk")
                {
                    return Ok(Some(format!("flake.lock input repo `{repo}`")));
                }
            }
        }
    }

    Ok(None)
}

/// Select the best ready pool matching `system` and every required feature (`generic-baseline`,
/// `userns-nix-sandbox`, `kvm`). Fails closed if no pool satisfies all required features.
#[must_use]
pub fn select_capable_pool<'a>(
    pools: &'a [PoolStatus],
    system: &str,
    required_features: &[String],
) -> Option<&'a PoolStatus> {
    let mut matching: Vec<&PoolStatus> = pools
        .iter()
        .filter(|p| {
            p.system == system
                && (p.ready_slots > 0 || p.scale_from_zero)
                && required_features
                    .iter()
                    .all(|req| p.features.iter().any(|f| f == req))
        })
        .collect();
    matching.sort_by_key(|p| (u8::from(p.ready_slots == 0), p.features.len()));
    matching.into_iter().next()
}

/// Recursively inspect Cargo manifests inside `workspace_root` (workspace members AND
/// transitive local `path = "..."` crates!) for `path` dependencies or `[patch.*]`
/// entries that resolve outside `workspace_root`.
fn check_external_path_dependencies(
    canonical_root: &Path,
    canonical_cwd: &Path,
    manifest_rel_path: Option<&str>,
    forbid_dylib_targets: bool,
) -> std::result::Result<(), RemoteDenial> {
    let mut queue = VecDeque::new();
    let mut visited = BTreeSet::new();

    let enqueue = |path: PathBuf, q: &mut VecDeque<PathBuf>, vis: &mut BTreeSet<PathBuf>| {
        if fs::symlink_metadata(&path).is_ok() {
            let norm = lexical_normalize(&path);
            if vis.insert(norm.clone()) {
                q.push_back(norm);
            }
        }
    };

    enqueue(canonical_root.join("Cargo.toml"), &mut queue, &mut visited);
    // Cargo searches ancestors of the invocation directory, including
    // packages outside the root workspace's declared member set.
    for dir in canonical_cwd
        .ancestors()
        .take_while(|dir| *dir != canonical_root)
    {
        enqueue(dir.join("Cargo.toml"), &mut queue, &mut visited);
    }
    if let Some(rel) = manifest_rel_path {
        enqueue(canonical_root.join(rel), &mut queue, &mut visited);
    }

    while let Some(manifest_path) = queue.pop_front() {
        let rel_manifest = manifest_path
            .strip_prefix(canonical_root)
            .unwrap_or(&manifest_path)
            .display()
            .to_string();
        let raw =
            read_regular_file_bounded(&manifest_path, MAX_POLICY_FILE_BYTES).map_err(|e| {
                RemoteDenial::NonRegularManifest {
                    path: rel_manifest.clone(),
                    reason: e.to_string(),
                }
            })?;
        let Ok(doc) = raw.parse::<DocumentMut>() else {
            continue;
        };
        if forbid_dylib_targets
            && let Some(lib_tbl) = doc.get("lib").and_then(Item::as_table_like)
            && let Some(crate_types) = lib_tbl
                .get("crate-type")
                .or_else(|| lib_tbl.get("crate_type"))
                .and_then(Item::as_array)
        {
            for ct in crate_types.iter().filter_map(toml_edit::Value::as_str) {
                if matches!(ct, "dylib" | "cdylib") {
                    return Err(RemoteDenial::UnsupportedOperation {
                        subcommand: "run".to_string(),
                        reason: format!(
                            "manifest `{rel_manifest}` declares `{ct}` target; `cargo run` requires local dynamic library search paths"
                        ),
                    });
                }
            }
        }
        let m_dir = manifest_path.parent().unwrap_or(canonical_root);

        // Enqueue workspace members.
        if let Some(ws) = doc.get("workspace").and_then(Item::as_table_like)
            && let Some(members) = ws.get("members").and_then(Item::as_array)
        {
            for member_val in members {
                if let Some(pattern) = member_val.as_str() {
                    for candidate in expand_member_manifests(m_dir, pattern) {
                        enqueue(candidate, &mut queue, &mut visited);
                    }
                }
            }
        }

        let mut discovered_local_manifests = Vec::new();
        check_manifest_dependency_tables(
            canonical_root,
            m_dir,
            &rel_manifest,
            &doc,
            &mut discovered_local_manifests,
        )?;
        for nested in discovered_local_manifests {
            enqueue(nested, &mut queue, &mut visited);
        }
    }

    Ok(())
}

fn check_manifest_dependency_tables(
    canonical_root: &Path,
    m_dir: &Path,
    rel_manifest: &str,
    doc: &DocumentMut,
    discovered_local_manifests: &mut Vec<PathBuf>,
) -> std::result::Result<(), RemoteDenial> {
    for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(tbl) = doc.get(section).and_then(Item::as_table_like) {
            check_dep_table(
                canonical_root,
                m_dir,
                rel_manifest,
                tbl,
                discovered_local_manifests,
            )?;
        }
    }
    if let Some(ws) = doc.get("workspace").and_then(Item::as_table_like)
        && let Some(deps) = ws.get("dependencies").and_then(Item::as_table_like)
    {
        check_dep_table(
            canonical_root,
            m_dir,
            rel_manifest,
            deps,
            discovered_local_manifests,
        )?;
    }
    if let Some(targets) = doc.get("target").and_then(Item::as_table_like) {
        for (_, t_item) in targets.iter() {
            if let Some(t_tbl) = t_item.as_table_like() {
                for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
                    if let Some(tbl) = t_tbl.get(section).and_then(Item::as_table_like) {
                        check_dep_table(
                            canonical_root,
                            m_dir,
                            rel_manifest,
                            tbl,
                            discovered_local_manifests,
                        )?;
                    }
                }
            }
        }
    }
    if let Some(patches) = doc.get("patch").and_then(Item::as_table_like) {
        for (_, p_item) in patches.iter() {
            if let Some(p_tbl) = p_item.as_table_like() {
                check_dep_table(
                    canonical_root,
                    m_dir,
                    rel_manifest,
                    p_tbl,
                    discovered_local_manifests,
                )?;
            }
        }
    }
    Ok(())
}

fn check_dep_table(
    canonical_root: &Path,
    manifest_dir: &Path,
    rel_manifest: &str,
    tbl: &dyn TableLike,
    nested_manifests: &mut Vec<PathBuf>,
) -> std::result::Result<(), RemoteDenial> {
    for (dep_name, dep_item) in tbl.iter() {
        let path_str = dep_item
            .as_table_like()
            .and_then(|t| t.get("path"))
            .and_then(Item::as_str);
        if let Some(raw_path) = path_str {
            let dep_path = Path::new(raw_path);
            // Absolute path dependencies cannot survive relocation to `/workspace/<repo>`
            // on the remote worker even if they point inside the local checkout.
            if dep_path.is_absolute() {
                return Err(RemoteDenial::ExternalPathDependency {
                    manifest: rel_manifest.to_string(),
                    dep: dep_name.to_string(),
                    path: raw_path.to_string(),
                });
            }
            let joined = manifest_dir.join(dep_path);
            let normalized = lexical_normalize(&joined);
            let escapes = !normalized.starts_with(canonical_root)
                || (normalized.exists()
                    && fs::canonicalize(&normalized)
                        .map_or(true, |c| !c.starts_with(canonical_root)));
            if escapes {
                return Err(RemoteDenial::ExternalPathDependency {
                    manifest: rel_manifest.to_string(),
                    dep: dep_name.to_string(),
                    path: raw_path.to_string(),
                });
            }
            let inner_manifest = normalized.join("Cargo.toml");
            if fs::symlink_metadata(&inner_manifest).is_ok() {
                nested_manifests.push(inner_manifest);
            }
        }
    }
    Ok(())
}

fn expand_member_manifests(base: &Path, pattern: &str) -> Vec<PathBuf> {
    let mut pat = pattern.trim();
    while let Some(stripped) = pat.strip_prefix("./") {
        pat = stripped;
    }
    pat = pat.trim_end_matches('/');
    if pat.is_empty() || pat == "." {
        let candidate = base.join("Cargo.toml");
        return if fs::symlink_metadata(&candidate).is_ok() {
            vec![candidate]
        } else {
            Vec::new()
        };
    }
    if !pat.contains(['*', '?']) {
        let candidate = base.join(pat).join("Cargo.toml");
        return if fs::symlink_metadata(&candidate).is_ok() {
            vec![candidate]
        } else {
            Vec::new()
        };
    }

    let pat_segs: Vec<&str> = pat.split('/').filter(|s| !s.is_empty()).collect();
    if pat_segs.is_empty() {
        return Vec::new();
    }
    let mut walk = WalkDir::new(base).sort_by_file_name();
    if !pat_segs.contains(&"**") {
        walk = walk.max_depth(pat_segs.len());
    }
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let iter = walk.into_iter().filter_entry(|e| {
        if e.depth() == 0 {
            return true;
        }
        e.file_type().is_dir() && !matches!(e.file_name().to_str(), Some(".git" | "target"))
    });
    for entry in iter.flatten() {
        if entry.depth() == 0 {
            continue;
        }
        let Ok(rel) = posix_rel_path(base, entry.path()) else {
            continue;
        };
        let dir_segs: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
        if glob_segments_match(&pat_segs, &dir_segs) {
            let candidate = entry.path().join("Cargo.toml");
            if fs::symlink_metadata(&candidate).is_ok() && seen.insert(candidate.clone()) {
                out.push(candidate);
            }
        }
    }
    out
}

fn collect_workspace_manifests(
    ws_dir: &Path,
    ws_tbl: &dyn TableLike,
    array_key: &str,
    canonical_root: &Path,
) -> Vec<(PathBuf, DocumentMut)> {
    let Some(patterns) = ws_tbl.get(array_key).and_then(Item::as_array) else {
        return Vec::new();
    };
    let excludes: Vec<&str> = ws_tbl
        .get("exclude")
        .and_then(Item::as_array)
        .map(|arr| arr.iter().filter_map(toml_edit::Value::as_str).collect())
        .unwrap_or_default();
    let canon_ws_dir = fs::canonicalize(ws_dir).unwrap_or_else(|_| ws_dir.to_path_buf());
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for pattern in patterns.iter().filter_map(toml_edit::Value::as_str) {
        for candidate in expand_member_manifests(&canon_ws_dir, pattern) {
            let Ok(canon) = fs::canonicalize(&candidate) else {
                continue;
            };
            if !canon.starts_with(canonical_root) || !seen.insert(canon.clone()) {
                continue;
            }
            if let Some(member_dir) = canon.parent()
                && let Ok(rel_member) = posix_rel_path(&canon_ws_dir, member_dir)
                && !rel_member.is_empty()
                && excludes
                    .iter()
                    .any(|ex| workspace_exclude_matches(ex, &rel_member))
            {
                continue;
            }
            let Ok(m_text) = read_regular_file_bounded(&canon, 2 * 1024 * 1024) else {
                continue;
            };
            let Ok(m_doc) = m_text.parse::<DocumentMut>() else {
                continue;
            };
            if m_doc.get("package").and_then(Item::as_table_like).is_some() {
                out.push((canon, m_doc));
            }
        }
    }
    out
}

fn find_enclosing_workspace_root(
    canonical_root: &Path,
    target_manifest: &Path,
    target_doc: &DocumentMut,
) -> Option<(PathBuf, DocumentMut)> {
    if target_doc
        .get("workspace")
        .and_then(Item::as_table_like)
        .is_some()
    {
        return Some((target_manifest.to_path_buf(), target_doc.clone()));
    }
    let target_dir = target_manifest.parent()?;
    if let Some(ws_raw) = target_doc
        .get("package")
        .and_then(Item::as_table_like)
        .and_then(|pkg| pkg.get("workspace"))
        .and_then(Item::as_str)
    {
        let ws_candidate = if Path::new(ws_raw).is_absolute() {
            PathBuf::from(ws_raw)
        } else {
            target_dir.join(ws_raw)
        };
        let ws_canon = fs::canonicalize(&ws_candidate).ok()?;
        if !ws_canon.starts_with(canonical_root) {
            return None;
        }
        let ws_manifest = fs::canonicalize(ws_canon.join("Cargo.toml")).ok()?;
        if !ws_manifest.starts_with(canonical_root) {
            return None;
        }
        let ws_text = read_regular_file_bounded(&ws_manifest, 2 * 1024 * 1024).ok()?;
        let ws_doc = ws_text.parse::<DocumentMut>().ok()?;
        return Some((ws_manifest, ws_doc));
    }
    let mut anc = target_dir.parent();
    while let Some(dir) = anc {
        if !dir.starts_with(canonical_root) {
            break;
        }
        let anc_manifest = dir.join("Cargo.toml");
        if fs::symlink_metadata(&anc_manifest).is_ok()
            && let Ok(anc_canon) = fs::canonicalize(&anc_manifest)
            && anc_canon.starts_with(canonical_root)
            && let Ok(anc_text) = read_regular_file_bounded(&anc_canon, 2 * 1024 * 1024)
            && let Ok(anc_doc) = anc_text.parse::<DocumentMut>()
            && let Some(ws_tbl) = anc_doc.get("workspace").and_then(Item::as_table_like)
        {
            let rel_target = posix_rel_path(dir, target_dir).ok()?;
            let is_excluded = ws_tbl
                .get("exclude")
                .and_then(Item::as_array)
                .is_some_and(|arr| {
                    arr.iter()
                        .filter_map(toml_edit::Value::as_str)
                        .any(|pat| workspace_exclude_matches(pat, &rel_target))
                });
            return if is_excluded {
                None
            } else {
                Some((anc_canon, anc_doc))
            };
        }
        if dir == canonical_root {
            break;
        }
        anc = dir.parent();
    }
    None
}

fn discover_start_manifest(
    canonical_root: &Path,
    canonical_cwd: &Path,
    manifest_rel_path: Option<&str>,
) -> Option<(PathBuf, DocumentMut)> {
    let manifest_path = if let Some(rel) = manifest_rel_path {
        fs::canonicalize(canonical_root.join(rel)).ok()?
    } else {
        let mut cur = Some(canonical_cwd);
        let mut found = None;
        while let Some(dir) = cur {
            let candidate = dir.join("Cargo.toml");
            if candidate.is_file() {
                found = fs::canonicalize(&candidate).ok();
                break;
            }
            if dir == canonical_root {
                break;
            }
            cur = dir.parent();
        }
        found?
    };
    if !manifest_path.starts_with(canonical_root) {
        return None;
    }
    let text = read_regular_file_bounded(&manifest_path, 2 * 1024 * 1024).ok()?;
    let doc = text.parse::<DocumentMut>().ok()?;
    Some((manifest_path, doc))
}

fn resolve_selected_run_packages(
    canonical_root: &Path,
    canonical_cwd: &Path,
    manifest_rel_path: Option<&str>,
    selected_package: Option<&str>,
) -> Vec<(PathBuf, DocumentMut)> {
    let Some((start_manifest, start_doc)) =
        discover_start_manifest(canonical_root, canonical_cwd, manifest_rel_path)
    else {
        return Vec::new();
    };

    if let Some(wanted) = selected_package {
        let wanted_name = package_spec_name(wanted);
        if let Some(pkg) = start_doc.get("package").and_then(Item::as_table_like)
            && pkg.get("name").and_then(Item::as_str) == Some(wanted_name)
        {
            return vec![(start_manifest, start_doc)];
        }
        if let Some((ws_manifest, ws_doc)) =
            find_enclosing_workspace_root(canonical_root, &start_manifest, &start_doc)
        {
            if let Some(pkg) = ws_doc.get("package").and_then(Item::as_table_like)
                && pkg.get("name").and_then(Item::as_str) == Some(wanted_name)
            {
                return vec![(ws_manifest, ws_doc)];
            }
            if let Some(ws_dir) = ws_manifest.parent()
                && let Some(ws_tbl) = ws_doc.get("workspace").and_then(Item::as_table_like)
            {
                for (m_path, m_doc) in
                    collect_workspace_manifests(ws_dir, ws_tbl, "members", canonical_root)
                {
                    if m_doc
                        .get("package")
                        .and_then(Item::as_table_like)
                        .and_then(|p| p.get("name"))
                        .and_then(Item::as_str)
                        == Some(wanted_name)
                    {
                        return vec![(m_path, m_doc)];
                    }
                }
            }
        }
        return Vec::new();
    }

    if let Some(ws_tbl) = start_doc.get("workspace").and_then(Item::as_table_like) {
        let Some(ws_dir) = start_manifest.parent() else {
            return Vec::new();
        };
        if ws_tbl.get("default-members").is_some() {
            return collect_workspace_manifests(ws_dir, ws_tbl, "default-members", canonical_root);
        }
        if start_doc
            .get("package")
            .and_then(Item::as_table_like)
            .is_some()
        {
            return vec![(start_manifest, start_doc)];
        }
        return collect_workspace_manifests(ws_dir, ws_tbl, "members", canonical_root);
    }

    if start_doc
        .get("package")
        .and_then(Item::as_table_like)
        .is_some()
    {
        vec![(start_manifest, start_doc)]
    } else {
        Vec::new()
    }
}

fn resolve_default_run_bin(
    canonical_root: &Path,
    canonical_cwd: &Path,
    manifest_rel_path: Option<&str>,
    selected_package: Option<&str>,
) -> std::result::Result<Option<String>, RemoteDenial> {
    let selected = resolve_selected_run_packages(
        canonical_root,
        canonical_cwd,
        manifest_rel_path,
        selected_package,
    );
    let mut candidates: Vec<(usize, String)> = Vec::new();
    for (idx, (_, doc)) in selected.iter().enumerate() {
        if let Some(default_run) = doc
            .get("package")
            .and_then(Item::as_table_like)
            .and_then(|pkg| pkg.get("default-run"))
            .and_then(Item::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            candidates.push((idx, default_run.to_string()));
        }
    }
    match candidates.len() {
        0 => Ok(None),
        1 => {
            let (owner_idx, default_run) = &candidates[0];
            let colliding_member = selected.iter().enumerate().any(|(idx, (path, doc))| {
                if idx == *owner_idx {
                    return false;
                }
                let pkg_name = doc
                    .get("package")
                    .and_then(Item::as_table_like)
                    .and_then(|p| p.get("name"))
                    .and_then(Item::as_str)
                    .unwrap_or("");
                member_declares_bin(path, doc, pkg_name, default_run)
            });
            if colliding_member {
                return Err(RemoteDenial::UnsupportedOperation {
                    subcommand: "run".to_string(),
                    reason: format!(
                        "ambiguous workspace `default-run = \"{default_run}\"` matches binaries in multiple selected members; specify `--package` or run locally"
                    ),
                });
            }
            Ok(Some(default_run.clone()))
        }
        _ => Err(RemoteDenial::UnsupportedOperation {
            subcommand: "run".to_string(),
            reason: "multiple selected workspace members declare `default-run`; specify `--package` or `--bin`, or run locally".to_string(),
        }),
    }
}

/// Resolve the workspace-relative POSIX path of the `Cargo.lock` file required by
/// the remote worker's `cargo ... --locked` invocation for `working_dir` (or explicit
/// `manifest_rel_path` inside `workspace_root`).
///
/// Follows Cargo's workspace discovery rules strictly within `workspace_root`:
/// - If the target `Cargo.toml` declares `[workspace]`, its directory owns `Cargo.lock`.
/// - If the target `Cargo.toml` declares `[package].workspace`, that target directory
///   (validated inside `workspace_root`) owns `Cargo.lock`.
/// - Otherwise, the nearest enclosing ancestor `Cargo.toml` with `[workspace]` inside
///   `workspace_root` owns `Cargo.lock` unless `workspace.exclude` excludes the target
///   package directory; if none encloses it, the target package directory itself owns
///   `Cargo.lock`.
pub fn resolve_required_cargo_lockfile(
    workspace_root: &Path,
    working_dir: &Path,
    manifest_rel_path: Option<&str>,
) -> std::result::Result<String, String> {
    let canonical_root = fs::canonicalize(workspace_root)
        .map_err(|e| format!("unable to canonicalize workspace root: {e}"))?;
    let canonical_cwd = fs::canonicalize(working_dir)
        .map_err(|e| format!("unable to canonicalize working directory: {e}"))?;
    if !canonical_cwd.starts_with(&canonical_root) {
        return Err("working directory escapes workspace root".to_string());
    }

    let target_manifest = if let Some(rel) = manifest_rel_path {
        let candidate = canonical_root.join(rel);
        let canon = fs::canonicalize(&candidate)
            .map_err(|e| format!("unable to resolve manifest `{rel}`: {e}"))?;
        if !canon.starts_with(&canonical_root) {
            return Err(format!("manifest `{rel}` escapes workspace root"));
        }
        canon
    } else {
        let mut cur = Some(canonical_cwd.as_path());
        let mut found = None;
        while let Some(dir) = cur {
            let candidate = dir.join("Cargo.toml");
            if fs::symlink_metadata(&candidate).is_ok() {
                let canon = fs::canonicalize(&candidate).map_err(|e| {
                    format!(
                        "unable to resolve Cargo.toml `{}`: {e}",
                        candidate.display()
                    )
                })?;
                if !canon.starts_with(&canonical_root) {
                    return Err("discovered Cargo.toml escapes workspace root".to_string());
                }
                found = Some(canon);
                break;
            }
            if dir == canonical_root {
                break;
            }
            cur = dir.parent();
        }
        found.ok_or_else(|| {
            "unable to locate Cargo.toml within workspace root for locked remote Cargo build"
                .to_string()
        })?
    };

    let target_text = read_regular_file_bounded(&target_manifest, MAX_POLICY_FILE_BYTES)
        .map_err(|e| format!("unable to safely read Cargo.toml: {e}"))?;
    let target_doc = target_text
        .parse::<DocumentMut>()
        .map_err(|e| format!("invalid Cargo.toml syntax: {e}"))?;
    let target_dir = target_manifest
        .parent()
        .ok_or_else(|| "Cargo.toml missing parent directory".to_string())?;

    let cargo_workspace_dir = if target_doc
        .get("workspace")
        .and_then(Item::as_table_like)
        .is_some()
    {
        target_dir.to_path_buf()
    } else if let Some(ws_raw) = target_doc
        .get("package")
        .and_then(Item::as_table_like)
        .and_then(|pkg| pkg.get("workspace"))
        .and_then(Item::as_str)
    {
        let ws_candidate = if Path::new(ws_raw).is_absolute() {
            PathBuf::from(ws_raw)
        } else {
            target_dir.join(ws_raw)
        };
        let ws_canon = fs::canonicalize(&ws_candidate)
            .map_err(|e| format!("unable to resolve package.workspace `{ws_raw}`: {e}"))?;
        if !ws_canon.starts_with(&canonical_root) {
            return Err(format!(
                "package.workspace `{ws_raw}` points outside snapshot root"
            ));
        }
        let ws_manifest = ws_canon.join("Cargo.toml");
        read_regular_file_bounded(&ws_manifest, MAX_POLICY_FILE_BYTES).map_err(|e| {
            format!("package.workspace `{ws_raw}` missing readable Cargo.toml: {e}")
        })?;
        ws_canon
    } else {
        let mut resolved = target_dir.to_path_buf();
        let mut anc = target_dir.parent();
        while let Some(dir) = anc {
            if !dir.starts_with(&canonical_root) {
                break;
            }
            let anc_manifest = dir.join("Cargo.toml");
            if fs::symlink_metadata(&anc_manifest).is_ok() {
                let anc_canon = fs::canonicalize(&anc_manifest).map_err(|e| {
                    format!(
                        "unable to resolve ancestor Cargo.toml `{}`: {e}",
                        anc_manifest.display()
                    )
                })?;
                if !anc_canon.starts_with(&canonical_root) {
                    return Err("ancestor Cargo.toml escapes workspace root".to_string());
                }
                let anc_text = read_regular_file_bounded(&anc_canon, MAX_POLICY_FILE_BYTES)
                    .map_err(|e| format!("unable to safely read ancestor Cargo.toml: {e}"))?;
                let anc_doc = anc_text
                    .parse::<DocumentMut>()
                    .map_err(|e| format!("invalid ancestor Cargo.toml syntax: {e}"))?;
                if let Some(ws_tbl) = anc_doc.get("workspace").and_then(Item::as_table_like) {
                    let rel_target = posix_rel_path(dir, target_dir)?;
                    let is_excluded =
                        ws_tbl
                            .get("exclude")
                            .and_then(Item::as_array)
                            .is_some_and(|arr| {
                                arr.iter()
                                    .filter_map(toml_edit::Value::as_str)
                                    .any(|pat| workspace_exclude_matches(pat, &rel_target))
                            });
                    if !is_excluded {
                        resolved = dir.to_path_buf();
                    }
                    break;
                }
            }
            if dir == canonical_root {
                break;
            }
            anc = dir.parent();
        }
        resolved
    };

    let rel_dir = posix_rel_path(&canonical_root, &cargo_workspace_dir)?;
    Ok(if rel_dir.is_empty() {
        "Cargo.lock".to_string()
    } else {
        format!("{rel_dir}/Cargo.lock")
    })
}

fn posix_rel_path(root: &Path, path: &Path) -> std::result::Result<String, String> {
    let rel = path
        .strip_prefix(root)
        .map_err(|_| format!("path `{}` escapes `{}`", path.display(), root.display()))?;
    Ok(rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/"))
}

fn workspace_exclude_matches(pattern: &str, rel_target: &str) -> bool {
    let mut pat = pattern.trim();
    while let Some(stripped) = pat.strip_prefix("./") {
        pat = stripped;
    }
    pat = pat.trim_end_matches('/');
    let pat_segs: Vec<&str> = pat.split('/').filter(|s| !s.is_empty()).collect();
    let target_segs: Vec<&str> = rel_target.split('/').filter(|s| !s.is_empty()).collect();
    if pat_segs.is_empty() || target_segs.is_empty() {
        return false;
    }
    (1..=target_segs.len())
        .any(|prefix_len| glob_segments_match(&pat_segs, &target_segs[..prefix_len]))
}

fn glob_segments_match(pat: &[&str], path: &[&str]) -> bool {
    if pat.is_empty() {
        return path.is_empty();
    }
    if pat[0] == "**" {
        return glob_segments_match(&pat[1..], path)
            || (!path.is_empty() && glob_segments_match(pat, &path[1..]));
    }
    if path.is_empty() {
        return false;
    }
    glob_part_match(pat[0], path[0]) && glob_segments_match(&pat[1..], &path[1..])
}

fn glob_part_match(pat: &str, text: &str) -> bool {
    let pat_chars: Vec<char> = pat.chars().collect();
    let text_chars: Vec<char> = text.chars().collect();
    let mut pat_idx = 0usize;
    let mut text_idx = 0usize;
    let mut star_pat: Option<usize> = None;
    let mut backtrack_text = 0usize;
    while text_idx < text_chars.len() {
        if pat_idx < pat_chars.len()
            && (pat_chars[pat_idx] == '?' || pat_chars[pat_idx] == text_chars[text_idx])
        {
            pat_idx += 1;
            text_idx += 1;
        } else if pat_idx < pat_chars.len() && pat_chars[pat_idx] == '*' {
            star_pat = Some(pat_idx);
            pat_idx += 1;
            backtrack_text = text_idx;
        } else if let Some(saved_pat) = star_pat {
            pat_idx = saved_pat + 1;
            backtrack_text += 1;
            text_idx = backtrack_text;
        } else {
            return false;
        }
    }
    while pat_idx < pat_chars.len() && pat_chars[pat_idx] == '*' {
        pat_idx += 1;
    }
    pat_idx == pat_chars.len()
}

/// Reconstruct Cargo's runtime `[env]` configuration and `CARGO*` package
/// environment variables for local execution of a remotely built `cargo run`
/// executable using local checkout paths and the current process environment.
#[must_use]
pub fn resolve_cargo_run_env(
    workspace_root: &Path,
    local_cwd: &Path,
    manifest_rel_path: Option<&str>,
    selected_package: Option<&str>,
    bin_name: &str,
    cargo_bin: &Path,
) -> BTreeMap<String, String> {
    let parent_env: BTreeMap<String, String> = std::env::vars().collect();
    resolve_cargo_run_env_with_parent(
        workspace_root,
        local_cwd,
        manifest_rel_path,
        selected_package,
        bin_name,
        cargo_bin,
        &parent_env,
    )
}

/// Reconstruct Cargo's runtime `[env]` configuration (respecting `force` and
/// `relative` semantics against `parent_env`) and `CARGO*` package metadata
/// variables for local execution of a remotely built `cargo run` executable.
#[must_use]
pub fn resolve_cargo_run_env_with_parent(
    workspace_root: &Path,
    local_cwd: &Path,
    manifest_rel_path: Option<&str>,
    selected_package: Option<&str>,
    bin_name: &str,
    cargo_bin: &Path,
    parent_env: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let canonical_root =
        fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let canonical_cwd = fs::canonicalize(local_cwd).unwrap_or_else(|_| local_cwd.to_path_buf());
    let mut env = resolve_local_cargo_config_env(&canonical_cwd, parent_env);
    env.insert("CARGO".to_string(), cargo_bin.display().to_string());

    let Some((manifest_path, pkg_doc)) = find_target_package_manifest(
        &canonical_root,
        &canonical_cwd,
        manifest_rel_path,
        selected_package,
        bin_name,
    ) else {
        return env;
    };
    let Some(manifest_dir) = manifest_path.parent() else {
        return env;
    };
    let workspace = find_enclosing_workspace_root(&canonical_root, &manifest_path, &pkg_doc);
    let ws_pkg = workspace
        .as_ref()
        .and_then(|(_, doc)| doc.get("workspace"))
        .and_then(Item::as_table_like)
        .and_then(|w| w.get("package"))
        .and_then(Item::as_table_like);
    let Some(pkg) = pkg_doc.get("package").and_then(Item::as_table_like) else {
        return env;
    };

    env.insert(
        "CARGO_MANIFEST_DIR".to_string(),
        manifest_dir.display().to_string(),
    );
    env.insert(
        "CARGO_MANIFEST_PATH".to_string(),
        manifest_path.display().to_string(),
    );
    if let Some(name) = pkg.get("name").and_then(Item::as_str) {
        env.insert("CARGO_PKG_NAME".to_string(), name.to_string());
    }
    let version = resolve_pkg_string(pkg, ws_pkg, "version").unwrap_or_default();
    env.insert("CARGO_PKG_VERSION".to_string(), version.clone());
    let (major, minor, patch, pre) = split_semver_components(&version);
    env.insert("CARGO_PKG_VERSION_MAJOR".to_string(), major);
    env.insert("CARGO_PKG_VERSION_MINOR".to_string(), minor);
    env.insert("CARGO_PKG_VERSION_PATCH".to_string(), patch);
    env.insert("CARGO_PKG_VERSION_PRE".to_string(), pre);

    let authors = resolve_pkg_string_list(pkg, ws_pkg, "authors").join(":");
    env.insert("CARGO_PKG_AUTHORS".to_string(), authors);
    env.insert(
        "CARGO_PKG_DESCRIPTION".to_string(),
        resolve_pkg_string(pkg, ws_pkg, "description").unwrap_or_default(),
    );
    env.insert(
        "CARGO_PKG_HOMEPAGE".to_string(),
        resolve_pkg_string(pkg, ws_pkg, "homepage").unwrap_or_default(),
    );
    env.insert(
        "CARGO_PKG_REPOSITORY".to_string(),
        resolve_pkg_string(pkg, ws_pkg, "repository").unwrap_or_default(),
    );
    env.insert(
        "CARGO_PKG_LICENSE".to_string(),
        resolve_pkg_string(pkg, ws_pkg, "license").unwrap_or_default(),
    );
    env.insert(
        "CARGO_PKG_LICENSE_FILE".to_string(),
        resolve_pkg_string(pkg, ws_pkg, "license-file").unwrap_or_default(),
    );
    env.insert(
        "CARGO_PKG_RUST_VERSION".to_string(),
        resolve_pkg_string(pkg, ws_pkg, "rust-version").unwrap_or_default(),
    );
    let readme = match pkg.get("readme") {
        Some(item) if item.as_bool() == Some(true) => "README.md".to_string(),
        Some(item) if item.as_bool() == Some(false) => String::new(),
        _ => resolve_pkg_string(pkg, ws_pkg, "readme").unwrap_or_default(),
    };
    env.insert("CARGO_PKG_README".to_string(), readme);
    env
}

fn find_target_package_manifest(
    canonical_root: &Path,
    canonical_cwd: &Path,
    manifest_rel_path: Option<&str>,
    selected_package: Option<&str>,
    bin_name: &str,
) -> Option<(PathBuf, DocumentMut)> {
    let selected = resolve_selected_run_packages(
        canonical_root,
        canonical_cwd,
        manifest_rel_path,
        selected_package,
    );
    if selected_package.is_some() && selected.len() == 1 {
        return selected.into_iter().next();
    }
    let mut single_selected = None;
    let mut fallback = None;
    let only_one = selected.len() == 1;
    for (candidate, m_doc) in selected {
        let pkg_name = m_doc
            .get("package")
            .and_then(Item::as_table_like)
            .and_then(|p| p.get("name"))
            .and_then(Item::as_str)
            .unwrap_or("");
        if member_declares_executable(&candidate, &m_doc, pkg_name, bin_name) {
            return Some((candidate, m_doc));
        }
        if fallback.is_none() && pkg_name == bin_name {
            fallback = Some((candidate, m_doc));
        } else if only_one && single_selected.is_none() {
            single_selected = Some((candidate, m_doc));
        }
    }
    if fallback.is_some() {
        return fallback;
    }
    if single_selected.is_some() {
        return single_selected;
    }

    let (start_manifest, start_doc) =
        discover_start_manifest(canonical_root, canonical_cwd, manifest_rel_path)?;
    let (ws_manifest, ws_doc) =
        find_enclosing_workspace_root(canonical_root, &start_manifest, &start_doc)?;
    let ws_dir = ws_manifest.parent()?;
    let ws_tbl = ws_doc.get("workspace").and_then(Item::as_table_like)?;
    for (candidate, m_doc) in collect_workspace_manifests(ws_dir, ws_tbl, "members", canonical_root)
    {
        let pkg_name = m_doc
            .get("package")
            .and_then(Item::as_table_like)
            .and_then(|p| p.get("name"))
            .and_then(Item::as_str)
            .unwrap_or("");
        if let Some(wanted) = selected_package {
            if pkg_name == package_spec_name(wanted) {
                return Some((candidate, m_doc));
            }
            continue;
        }
        if member_declares_executable(&candidate, &m_doc, pkg_name, bin_name) {
            return Some((candidate, m_doc));
        }
        if fallback.is_none() && pkg_name == bin_name {
            fallback = Some((candidate, m_doc));
        }
    }
    fallback
}

fn member_declares_bin(
    manifest_path: &Path,
    doc: &DocumentMut,
    pkg_name: &str,
    bin_name: &str,
) -> bool {
    if let Some(items) = doc.get("bin").and_then(Item::as_array_of_tables)
        && items
            .iter()
            .any(|t| t.get("name").and_then(Item::as_str) == Some(bin_name))
    {
        return true;
    }
    let autobins = doc
        .get("package")
        .and_then(Item::as_table_like)
        .and_then(|p| p.get("autobins"))
        .and_then(Item::as_bool)
        .unwrap_or(true);
    if !autobins {
        return false;
    }
    let Some(dir) = manifest_path.parent() else {
        return false;
    };
    if pkg_name == bin_name && dir.join("src/main.rs").is_file() {
        return true;
    }
    dir.join("src/bin").join(format!("{bin_name}.rs")).is_file()
        || dir.join("src/bin").join(bin_name).join("main.rs").is_file()
}

fn member_declares_executable(
    manifest_path: &Path,
    doc: &DocumentMut,
    pkg_name: &str,
    bin_name: &str,
) -> bool {
    for section in ["bin", "example"] {
        if let Some(items) = doc.get(section).and_then(Item::as_array_of_tables)
            && items
                .iter()
                .any(|t| t.get("name").and_then(Item::as_str) == Some(bin_name))
        {
            return true;
        }
    }
    let Some(dir) = manifest_path.parent() else {
        return false;
    };
    if pkg_name == bin_name && dir.join("src/main.rs").is_file() {
        return true;
    }
    dir.join("src/bin").join(format!("{bin_name}.rs")).is_file()
        || dir.join("src/bin").join(bin_name).join("main.rs").is_file()
        || dir
            .join("examples")
            .join(format!("{bin_name}.rs"))
            .is_file()
        || dir
            .join("examples")
            .join(bin_name)
            .join("main.rs")
            .is_file()
}

fn resolve_pkg_string(
    pkg: &dyn TableLike,
    ws_pkg: Option<&dyn TableLike>,
    key: &str,
) -> Option<String> {
    let item = pkg.get(key)?;
    if let Some(s) = item.as_str() {
        return Some(s.to_string());
    }
    if item
        .as_table_like()
        .and_then(|t| t.get("workspace"))
        .and_then(Item::as_bool)
        == Some(true)
    {
        return ws_pkg
            .and_then(|w| w.get(key))
            .and_then(Item::as_str)
            .map(ToString::to_string);
    }
    None
}

fn resolve_pkg_string_list(
    pkg: &dyn TableLike,
    ws_pkg: Option<&dyn TableLike>,
    key: &str,
) -> Vec<String> {
    let Some(item) = pkg.get(key) else {
        return Vec::new();
    };
    if let Some(arr) = item.as_array() {
        return arr
            .iter()
            .filter_map(toml_edit::Value::as_str)
            .map(ToString::to_string)
            .collect();
    }
    if item
        .as_table_like()
        .and_then(|t| t.get("workspace"))
        .and_then(Item::as_bool)
        == Some(true)
        && let Some(arr) = ws_pkg.and_then(|w| w.get(key)).and_then(Item::as_array)
    {
        return arr
            .iter()
            .filter_map(toml_edit::Value::as_str)
            .map(ToString::to_string)
            .collect();
    }
    Vec::new()
}

fn split_semver_components(version: &str) -> (String, String, String, String) {
    let without_build = version.split('+').next().unwrap_or("");
    let (core, pre) = without_build
        .split_once('-')
        .map_or((without_build, ""), |(c, p)| (c, p));
    let mut parts = core.split('.');
    let major = parts.next().unwrap_or("").to_string();
    let minor = parts.next().unwrap_or("").to_string();
    let patch = parts.next().unwrap_or("").to_string();
    (major, minor, patch, pre.to_string())
}

fn validate_manifest_inside_root(
    canonical_root: &Path,
    canonical_cwd: &Path,
    raw_manifest: &str,
) -> std::result::Result<String, RemoteDenial> {
    let p = Path::new(raw_manifest);
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        canonical_cwd.join(p)
    };
    let normalized = lexical_normalize(&joined);
    if !normalized.starts_with(canonical_root) {
        return Err(RemoteDenial::ManifestOutsideWorkspace {
            path: raw_manifest.to_string(),
        });
    }
    if normalized.exists()
        && let Ok(canon) = fs::canonicalize(&normalized)
        && !canon.starts_with(canonical_root)
    {
        return Err(RemoteDenial::ManifestOutsideWorkspace {
            path: raw_manifest.to_string(),
        });
    }
    let rel = normalized
        .strip_prefix(canonical_root)
        .unwrap_or(&normalized);
    Ok(rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/"))
}

fn take_jobs_flag(
    args: &[String],
    idx: &mut usize,
    operation: OffloadOperation,
) -> Option<(String, String)> {
    if let Some(val) = take_flag_value(args, idx, "--jobs") {
        return Some(("--jobs".to_string(), val));
    }
    if operation == OffloadOperation::CargoNextest {
        if let Some(val) = take_flag_value(args, idx, "--test-threads") {
            return Some(("--test-threads".to_string(), val));
        }
        if let Some(val) = take_flag_value(args, idx, "--build-jobs") {
            return Some(("--build-jobs".to_string(), val));
        }
    }
    if let Some(val) = take_short_flag_value(args, idx, "-j") {
        return Some(("-j".to_string(), val));
    }
    None
}

fn take_flag_value(args: &[String], idx: &mut usize, long_flag: &str) -> Option<String> {
    let cur = args.get(*idx)?;
    if cur == long_flag {
        if let Some(val) = args.get(*idx + 1) {
            *idx += 2;
            return Some(val.clone());
        }
        *idx += 1;
        return None;
    }
    let prefix = format!("{long_flag}=");
    if let Some(val) = cur.strip_prefix(&prefix) {
        *idx += 1;
        return Some(val.to_string());
    }
    None
}

fn package_spec_name(spec: &str) -> &str {
    let after_hash = spec.rsplit_once('#').map_or(spec, |(_, tail)| tail);
    after_hash
        .split_once(['@', ':'])
        .map_or(after_hash, |(name, _)| name)
}

fn take_long_or_short_value_flag(
    args: &[String],
    idx: &mut usize,
    long_flag: &str,
    short_flag: &str,
) -> Option<String> {
    if let Some(val) =
        take_flag_value(args, idx, long_flag).or_else(|| take_flag_value(args, idx, short_flag))
    {
        return Some(val);
    }
    let cur = args.get(*idx)?;
    if let Some(rest) = cur.strip_prefix(short_flag)
        && !rest.is_empty()
        && !rest.starts_with('=')
    {
        *idx += 1;
        return Some(rest.to_string());
    }
    None
}

fn take_short_flag_value(args: &[String], idx: &mut usize, short_flag: &str) -> Option<String> {
    let cur = args.get(*idx)?;
    if cur == short_flag {
        if let Some(val) = args.get(*idx + 1) {
            *idx += 2;
            return Some(val.clone());
        }
        *idx += 1;
        return None;
    }
    if let Some(rest) = cur.strip_prefix(short_flag)
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
    {
        *idx += 1;
        return Some(rest.to_string());
    }
    None
}

fn strip_nix_line_comment(line: &str) -> &str {
    let mut in_string = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
        } else if ch == '"' {
            in_string = true;
        } else if ch == '#' {
            return &line[..idx];
        }
    }
    line
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    out
}

/// Detect canonical host-qualified repository ID (e.g. `github.com/caniko/queryfabric`)
/// from Git `origin` URL so distinct forge origins NEVER alias one another's consent
/// grants or portable-test policies.
#[must_use]
pub fn infer_repo_id(workspace_root: &Path) -> String {
    origin_repo_id(workspace_root).unwrap_or_else(|| local_repo_id(workspace_root))
}

pub(super) fn origin_repo_id(cwd: &Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["remote", "get-url", "origin"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_repo_id_from_remote(&String::from_utf8_lossy(&output.stdout))
}

pub(super) fn local_repo_id(workspace_root: &Path) -> String {
    let name = workspace_root
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("workspace");
    format!("local/{name}")
}

/// Parse a Git remote URL into a canonical host-qualified repository ID (`host/owner/repo`)
/// compliant with `canix_offload_contract::validate_repo_id`.
#[must_use]
pub fn parse_repo_id_from_remote(url: &str) -> Option<String> {
    let trimmed = url.trim().trim_end_matches('/').trim_end_matches(".git");
    if trimmed.is_empty() {
        return None;
    }

    let (host, path_part) = if let Some((_, after_scheme)) = trimmed.split_once("://") {
        // `https://[user@]host[:port]/owner/repo`
        let (authority, path) = after_scheme.split_once('/')?;
        let host_port = authority.rsplit('@').next().unwrap_or(authority);
        let host = host_port.split(':').next().unwrap_or(host_port);
        (host, path)
    } else if let Some((left, right)) = trimmed.split_once(':') {
        // SCP-style SSH: `git@github.com:owner/repo`
        let host = left.rsplit('@').next().unwrap_or(left);
        (host, right)
    } else {
        return None;
    };

    let host_clean = host.trim().to_ascii_lowercase();
    if host_clean.is_empty()
        || !host_clean
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return None;
    }

    let parts: Vec<&str> = path_part.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() < 2 {
        return None;
    }
    let candidate = format!("{host_clean}/{}", parts.join("/"));
    if candidate.len() <= 256
        && !candidate.contains("..")
        && candidate
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/'))
    {
        Some(candidate)
    } else {
        None
    }
}

/// Current Nix-style host system string (`x86_64-linux`, `aarch64-linux`, etc.).
#[must_use]
pub fn current_nix_system() -> String {
    let arch = std::env::consts::ARCH;
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    format!("{arch}-{os}")
}
