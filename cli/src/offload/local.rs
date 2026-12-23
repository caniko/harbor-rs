//! Local Cargo dispatch and offline disk-only `sccache` child routing (§§3.4–3.5).
//!
//! Guarantees that parent shell and `lspmux` forwarded environment variables
//! (`CARGO_BUILD_BUILD_DIR`, `CARGO_TARGET_DIR`, `CARGO_HOME`,
//! `CARGO_INCREMENTAL`, `RUSTC_WRAPPER`, `SCCACHE_DIR`) remain byte-identical.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::offload::descriptor::{
    TrustPolicy, connect_unix_with_deadline, validate_runtime_socket,
};

/// Bounded deadline for probing the local host-provisioned offline disk-only `sccache` socket.
const OFFLINE_SCCACHE_PROBE_TIMEOUT: Duration = Duration::from_millis(25);

/// Environment variables forwarded by `lspmux` / Harbor dev shells that must
/// NEVER be mutated in the parent process.
pub const LSPMUX_INVARIANT_ENV_KEYS: &[&str] = &[
    "CARGO_BUILD_BUILD_DIR",
    "CARGO_TARGET_DIR",
    "CARGO_HOME",
    "CARGO_INCREMENTAL",
    "RUSTC_WRAPPER",
    "SCCACHE_DIR",
];

/// Remote/networked `sccache` client environment keys stripped in the offline child
/// when routing to the host-provisioned disk-only `offlineSccacheSocket`.
const REMOTE_SCCACHE_ENV_KEYS: &[&str] = &[
    "SCCACHE_BUCKET",
    "SCCACHE_ENDPOINT",
    "SCCACHE_REGION",
    "SCCACHE_S3_USE_SSL",
    "SCCACHE_S3_KEY_PREFIX",
    "SCCACHE_S3_SERVER_SIDE_ENCRYPTION",
    "SCCACHE_MULTILEVEL_CHAIN",
    "SCCACHE_MULTILEVEL_WRITE_ERROR_POLICY",
    "SCCACHE_REDIS",
    "SCCACHE_REDIS_ENDPOINT",
    "SCCACHE_REDIS_KEY_PREFIX",
    "SCCACHE_REDIS_RW_MODE",
    "SCCACHE_MEMCACHED",
    "SCCACHE_GCS_BUCKET",
    "SCCACHE_AZURE_CONNECTION_STRING",
    "SCCACHE_GHA_ENABLED",
    "SCCACHE_WEBDAV_ENDPOINT",
    "SCCACHE_DIST_URL",
    "SCCACHE_DIST_AUTH_TYPE",
    "SCCACHE_DIST_AUTH_TOKEN",
];

/// Snapshot of parent `lspmux` environment variables for isolation assertions.
#[must_use]
pub fn capture_lspmux_env() -> BTreeMap<String, Option<OsString>> {
    LSPMUX_INVARIANT_ENV_KEYS
        .iter()
        .map(|&k| (k.to_string(), std::env::var_os(k)))
        .collect()
}

/// Strategy describing how the local Cargo child process will be configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalDispatchMode {
    /// Normal local execution preserving the inherited environment verbatim.
    Standard,
    /// Offline fallback (`CARGO_NET_OFFLINE=true`), routing compiler caching in the
    /// child exclusively to a validated host disk-only `offlineSccacheSocket` when
    /// available, or disabling only the Harbor-managed `RUSTC_WRAPPER` otherwise.
    OfflineFallback {
        /// Validated `$XDG_RUNTIME_DIR` root.
        runtime_dir: Option<PathBuf>,
        /// Relative `offlineSccacheSocket` from `/etc/canix/k8s-offload.json`, if declared.
        offline_sccache_socket_rel: Option<String>,
        /// Trust policy for socket validation.
        policy: TrustPolicy,
    },
}

/// Concrete child environment delta computed for a local Cargo child invocation.
///
/// Applied ONLY to the child `std::process::Command`, never to the parent process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildEnvPlan {
    pub set: BTreeMap<String, String>,
    pub remove: Vec<String>,
    pub offline_sccache_active: bool,
    pub unset_harbor_wrapper: bool,
}

/// Compute the child-only environment mutation plan for `mode` given `parent_env`.
///
/// Never talks to the running `disk,s3` daemon with altered client variables:
/// when `offlineSccacheSocket` is present and valid, routes `RUSTC_WRAPPER`
/// directly to the plain `sccache` binary (bypassing `sccache-rustc-wrapper` /
/// `sccache-user-daemon-client`, which otherwise overwrite `SCCACHE_SERVER_UDS`
/// back to the `disk,s3` socket) and sets `SCCACHE_SERVER_UDS` to the disk-only
/// socket with `SCCACHE_START_SERVER=0`.
///
/// When `offlineSccacheSocket` is absent and a Harbor-managed wrapper is active
/// (including via `RUSTC_WRAPPER` or Cargo `build.rustc-wrapper`), disables the
/// wrapper in the child only (`RUSTC_WRAPPER` removed and `CARGO_BUILD_RUSTC_WRAPPER=""`
/// set so configured `[build].rustc-wrapper` cannot re-enable a networked wrapper).
#[must_use]
pub fn plan_child_env(
    mode: &LocalDispatchMode,
    parent_env: &BTreeMap<String, String>,
    plain_sccache_binary: Option<&Path>,
) -> ChildEnvPlan {
    plan_child_env_inner(mode, None, parent_env, plain_sccache_binary)
}

/// Compute the child environment plan for `cwd`, inspecting Cargo's effective
/// `[build].rustc-wrapper` configuration (walking `cwd` ancestors and
/// `$CARGO_HOME` / `$HOME/.cargo` from `parent_env`) before deciding whether
/// offline fallback must bypass a Harbor-managed wrapper.
#[must_use]
pub fn plan_child_env_for_cwd(
    mode: &LocalDispatchMode,
    cwd: &Path,
    parent_env: &BTreeMap<String, String>,
    plain_sccache_binary: Option<&Path>,
) -> ChildEnvPlan {
    plan_child_env_inner(mode, Some(cwd), parent_env, plain_sccache_binary)
}

fn plan_child_env_inner(
    mode: &LocalDispatchMode,
    cwd: Option<&Path>,
    parent_env: &BTreeMap<String, String>,
    plain_sccache_binary: Option<&Path>,
) -> ChildEnvPlan {
    match mode {
        LocalDispatchMode::Standard => ChildEnvPlan {
            set: BTreeMap::new(),
            remove: Vec::new(),
            offline_sccache_active: false,
            unset_harbor_wrapper: false,
        },
        LocalDispatchMode::OfflineFallback {
            runtime_dir,
            offline_sccache_socket_rel,
            policy,
        } => {
            let mut set = BTreeMap::new();
            let mut remove = Vec::new();
            set.insert("CARGO_NET_OFFLINE".to_string(), "true".to_string());

            let validated_offline_socket = match (runtime_dir, offline_sccache_socket_rel) {
                (Some(rt), Some(rel)) => validate_offline_sccache_socket(rt, rel, *policy),
                _ => None,
            };
            let effective_wrapper = resolve_effective_rustc_wrapper(cwd, parent_env);

            let sccache_bin = plain_sccache_binary
                .map(Path::to_path_buf)
                .or_else(|| resolve_plain_sccache_binary(effective_wrapper.as_deref()));

            if let (Some(sock), Some(bin)) = (validated_offline_socket, sccache_bin) {
                set.insert("RUSTC_WRAPPER".to_string(), bin.display().to_string());
                set.insert(
                    "CARGO_BUILD_RUSTC_WRAPPER".to_string(),
                    bin.display().to_string(),
                );
                set.insert("SCCACHE_SERVER_UDS".to_string(), sock.display().to_string());
                set.insert("SCCACHE_START_SERVER".to_string(), "0".to_string());
                for &key in REMOTE_SCCACHE_ENV_KEYS {
                    remove.push(key.to_string());
                }
                ChildEnvPlan {
                    set,
                    remove,
                    offline_sccache_active: true,
                    unset_harbor_wrapper: false,
                }
            } else {
                let mut unset_harbor_wrapper = false;
                if let Some(wrapper) = effective_wrapper.as_deref()
                    && is_harbor_managed_rustc_wrapper(wrapper)
                {
                    remove.push("RUSTC_WRAPPER".to_string());
                    remove.push("SCCACHE_SERVER_UDS".to_string());
                    // Explicitly clear `CARGO_BUILD_RUSTC_WRAPPER` in the child so any
                    // `[build].rustc-wrapper` in Cargo config cannot re-enable the networked wrapper.
                    set.insert("CARGO_BUILD_RUSTC_WRAPPER".to_string(), String::new());
                    unset_harbor_wrapper = true;
                }
                ChildEnvPlan {
                    set,
                    remove,
                    offline_sccache_active: false,
                    unset_harbor_wrapper,
                }
            }
        }
    }
}

fn resolve_effective_rustc_wrapper(
    cwd: Option<&Path>,
    parent_env: &BTreeMap<String, String>,
) -> Option<String> {
    if let Some(val) = parent_env.get("RUSTC_WRAPPER") {
        return (!val.trim().is_empty()).then(|| val.clone());
    }
    if let Some(val) = parent_env.get("CARGO_BUILD_RUSTC_WRAPPER") {
        return (!val.trim().is_empty()).then(|| val.clone());
    }
    if let Some(start_dir) = cwd {
        let mut cur = Some(start_dir);
        while let Some(dir) = cur {
            if let Some(wrapper) = read_rustc_wrapper_from_cargo_dir(&dir.join(".cargo")) {
                return (!wrapper.trim().is_empty()).then_some(wrapper);
            }
            cur = dir.parent();
        }
    }
    let cargo_home = parent_env
        .get("CARGO_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            parent_env
                .get("HOME")
                .filter(|s| !s.is_empty())
                .map(|home| PathBuf::from(home).join(".cargo"))
        });
    if let Some(home_dir) = cargo_home
        && let Some(wrapper) = read_rustc_wrapper_from_cargo_dir(&home_dir)
    {
        return (!wrapper.trim().is_empty()).then_some(wrapper);
    }
    None
}

fn read_rustc_wrapper_from_cargo_dir(cargo_dir: &Path) -> Option<String> {
    for filename in ["config", "config.toml"] {
        let path = cargo_dir.join(filename);
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.len() > 2 * 1024 * 1024 {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(doc) = text.parse::<toml_edit::DocumentMut>() else {
            continue;
        };
        if let Some(wrapper) = doc
            .get("build")
            .and_then(toml_edit::Item::as_table_like)
            .and_then(|b| b.get("rustc-wrapper"))
            .and_then(toml_edit::Item::as_str)
        {
            return Some(wrapper.to_string());
        }
    }
    None
}

/// Returns whether a `RUSTC_WRAPPER` value points to a Harbor-managed `sccache` wrapper
/// (`sccache-rustc-wrapper`, `sccache-user-daemon-client`, or `sccache`).
#[must_use]
pub fn is_harbor_managed_rustc_wrapper(wrapper: &str) -> bool {
    let path = Path::new(wrapper);
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or(wrapper);
    if matches!(
        name,
        "sccache-rustc-wrapper" | "sccache-user-daemon-client" | "sccache"
    ) || wrapper.contains("sccache-rustc-wrapper")
        || wrapper.contains("sccache-user-daemon-client")
    {
        return true;
    }
    // Check small wrapper scripts referencing `sccache-user-daemon` without blocking on non-files.
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.file_type().is_file()
        && meta.len() <= 16 * 1024
        && let Ok(text) = std::fs::read_to_string(path)
        && text.contains("sccache-user-daemon")
    {
        return true;
    }
    false
}

/// Resolve a plain `sccache` binary (never `sccache-rustc-wrapper` or `sccache-user-daemon-client`,
/// which hardcode the `disk,s3` socket) from PATH or by inspecting a Nix store wrapper script.
#[must_use]
pub fn resolve_plain_sccache_binary(current_wrapper: Option<&str>) -> Option<PathBuf> {
    if let Some(wrapper) = current_wrapper {
        let path = Path::new(wrapper);
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if name == "sccache" && path.is_file() {
            return Some(path.to_path_buf());
        }
        if matches!(name, "sccache-rustc-wrapper" | "sccache-user-daemon-client")
            && let Ok(meta) = std::fs::symlink_metadata(path)
            && meta.file_type().is_file()
            && meta.len() <= 16 * 1024
            && let Ok(script) = std::fs::read_to_string(path)
        {
            for line in script.lines().rev() {
                let trimmed = line.trim();
                if let Some(rest) = trimmed.strip_prefix("exec ")
                    && let Some(bin) = rest.split_whitespace().next()
                {
                    let candidate = PathBuf::from(bin);
                    if candidate.file_name().and_then(|s| s.to_str()) == Some("sccache")
                        && candidate.is_file()
                    {
                        return Some(candidate);
                    }
                }
            }
        }
    }
    which::which("sccache").ok()
}

/// Validate that the host disk-only `offlineSccacheSocket` exists, passes `0700`/`0600`/owner/no-symlink
/// checks, and accepts a non-blocking bounded peer-UID-verified connection.
#[must_use]
fn validate_offline_sccache_socket(
    runtime_dir: &Path,
    rel: &str,
    policy: TrustPolicy,
) -> Option<PathBuf> {
    let sock_path = validate_runtime_socket(runtime_dir, rel, policy).ok()?;
    #[cfg(unix)]
    {
        let deadline = Instant::now() + OFFLINE_SCCACHE_PROBE_TIMEOUT;
        let stream = connect_unix_with_deadline(&sock_path, deadline).ok()?;
        crate::offload::descriptor::verify_peer_uid(&stream, policy.expected_runtime_uid).ok()?;
    }
    Some(sock_path)
}

/// Build a configured `std::process::Command` for local Cargo execution without
/// mutating the current process environment.
#[must_use]
pub fn build_local_cargo_command(
    cargo_bin: &Path,
    subcommand: &str,
    args: &[String],
    cwd: &Path,
    plan: &ChildEnvPlan,
) -> Command {
    let mut cmd = Command::new(cargo_bin);
    cmd.current_dir(cwd);
    cmd.arg(subcommand);
    cmd.args(args);
    for key in &plan.remove {
        cmd.env_remove(key);
    }
    for (k, v) in &plan.set {
        cmd.env(k, v);
    }
    cmd
}

/// Dispatch the local Cargo child and return its process exit code.
pub fn run_local_cargo(
    cargo_bin: &Path,
    subcommand: &str,
    args: &[String],
    cwd: &Path,
    mode: &LocalDispatchMode,
) -> Result<i32> {
    let parent_env: BTreeMap<String, String> = std::env::vars().collect();
    let plan = plan_child_env_for_cwd(mode, cwd, &parent_env, None);
    let mut cmd = build_local_cargo_command(cargo_bin, subcommand, args, cwd, &plan);
    let status = cmd
        .status()
        .with_context(|| format!("failed to spawn local cargo `{}`", cargo_bin.display()))?;
    Ok(status.code().unwrap_or(1))
}
