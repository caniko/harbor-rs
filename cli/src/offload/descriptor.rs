//! Host offload descriptor and runtime UDS security validation (§3.3, §3.4).

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, bail};

use crate::offload::wire::{
    DEFAULT_DESCRIPTOR_PATH, DEFAULT_PROBE_BUDGET_MS, DEFAULT_SOCKET_REL_PATH, HealthHint,
    HostOffloadDescriptor, SCHEMA_VERSION,
};

/// Ownership and permission trust policy for descriptor & socket verification.
///
/// Production always uses [`TrustPolicy::production`], which mandates root-owned
/// (`uid == 0`), non-group/world-writable `/etc/canix/k8s-offload.json` and
/// current-UID-owned `0700` directory + `0600` socket beneath `$XDG_RUNTIME_DIR`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrustPolicy {
    /// Expected owner UID of `/etc/canix/k8s-offload.json` (`0` in production).
    pub expected_descriptor_uid: u32,
    /// Expected owner UID of `$XDG_RUNTIME_DIR/canix/` and sockets (current euid).
    pub expected_runtime_uid: u32,
}

impl TrustPolicy {
    /// Production trust policy: root-owned descriptor, current-UID runtime dir/sockets.
    #[must_use]
    pub fn production() -> Self {
        Self {
            expected_descriptor_uid: 0,
            expected_runtime_uid: current_effective_uid(),
        }
    }

    /// Test-only helper policy allowing a non-root descriptor owner in temp dirs.
    #[must_use]
    pub fn for_uid(uid: u32) -> Self {
        Self {
            expected_descriptor_uid: uid,
            expected_runtime_uid: uid,
        }
    }
}

/// Resolved, validated runtime locations derived from `/etc/canix/k8s-offload.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRuntime {
    pub descriptor_path: PathBuf,
    pub descriptor: HostOffloadDescriptor,
    pub runtime_dir: PathBuf,
    pub socket_path: PathBuf,
    pub offline_sccache_socket_path: Option<PathBuf>,
}

/// Return the current process effective UID (`0` on non-Unix fallback builds).
#[must_use]
pub fn current_effective_uid() -> u32 {
    #[cfg(unix)]
    {
        rustix::process::geteuid().as_raw()
    }
    #[cfg(not(unix))]
    {
        0
    }
}

/// Load and validate `/etc/canix/k8s-offload.json` and resolve `$XDG_RUNTIME_DIR` sockets
/// using the strict production trust policy.
pub fn discover_production_runtime() -> Result<ResolvedRuntime> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .context("XDG_RUNTIME_DIR is unset or empty")?;
    load_runtime_from(
        Path::new(DEFAULT_DESCRIPTOR_PATH),
        &runtime_dir,
        TrustPolicy::production(),
    )
}

/// Load and validate an offload descriptor from `descriptor_path` with explicit runtime dir and trust policy.
pub fn load_runtime_from(
    descriptor_path: &Path,
    runtime_dir: &Path,
    policy: TrustPolicy,
) -> Result<ResolvedRuntime> {
    let descriptor = load_and_validate_descriptor(descriptor_path, policy)?;

    // Reject alternate socket paths outside the fixed relative `canix/offload.sock` location.
    if descriptor.socket != DEFAULT_SOCKET_REL_PATH {
        bail!(
            "untrusted broker socket path `{}`: must be `{DEFAULT_SOCKET_REL_PATH}`",
            descriptor.socket
        );
    }

    let socket_path = resolve_runtime_rel_path(runtime_dir, &descriptor.socket)?;
    let offline_sccache_socket_path = descriptor
        .offline_sccache_socket
        .as_deref()
        .map(|rel| resolve_runtime_rel_path(runtime_dir, rel))
        .transpose()?;

    Ok(ResolvedRuntime {
        descriptor_path: descriptor_path.to_path_buf(),
        descriptor,
        runtime_dir: runtime_dir.to_path_buf(),
        socket_path,
        offline_sccache_socket_path,
    })
}

/// Validate and parse the descriptor file itself (ownership, mode, no symlinks, schema, fields).
pub fn load_and_validate_descriptor(
    descriptor_path: &Path,
    policy: TrustPolicy,
) -> Result<HostOffloadDescriptor> {
    let meta = fs::symlink_metadata(descriptor_path).with_context(|| {
        format!(
            "offload descriptor `{}` is missing or unreadable",
            descriptor_path.display()
        )
    })?;
    if meta.file_type().is_symlink() {
        bail!(
            "refusing symlinked offload descriptor `{}`",
            descriptor_path.display()
        );
    }
    if !meta.file_type().is_file() {
        bail!(
            "offload descriptor `{}` must be a regular file",
            descriptor_path.display()
        );
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let uid = meta.uid();
        if uid != policy.expected_descriptor_uid {
            bail!(
                "untrusted offload descriptor `{}` owner uid={uid}, expected {}",
                descriptor_path.display(),
                policy.expected_descriptor_uid
            );
        }
        let mode = meta.mode() & 0o777;
        if mode & 0o022 != 0 {
            bail!(
                "refusing group/world-writable offload descriptor `{}` (mode {mode:04o})",
                descriptor_path.display()
            );
        }
    }
    #[cfg(not(unix))]
    let _ = policy;

    let raw = fs::read_to_string(descriptor_path).with_context(|| {
        format!(
            "failed to read offload descriptor `{}`",
            descriptor_path.display()
        )
    })?;
    let desc: HostOffloadDescriptor = serde_json::from_str(&raw).with_context(|| {
        format!(
            "failed to parse offload descriptor `{}` as v1 JSON",
            descriptor_path.display()
        )
    })?;
    validate_descriptor_contents(&desc)?;
    Ok(desc)
}

/// Validate v1 descriptor schema, purity, and bounds (matching `canix-offload-contract`).
pub fn validate_descriptor_contents(desc: &HostOffloadDescriptor) -> Result<()> {
    if desc.schema_version != SCHEMA_VERSION {
        bail!(
            "incompatible offload descriptor schemaVersion={}, expected {SCHEMA_VERSION}",
            desc.schema_version
        );
    }
    if desc.generation == 0 {
        bail!("invalid offload descriptor generation=0: must be >= 1");
    }
    validate_gateway_ref(&desc.gateway_ref)?;
    validate_relative_runtime_path("socket", &desc.socket)?;
    if let Some(sccache) = desc.offline_sccache_socket.as_deref() {
        validate_relative_runtime_path("offlineSccacheSocket", sccache)?;
    }
    if desc.lanes.is_empty() {
        bail!("offload descriptor must declare at least one lane");
    }
    if desc.probe_budget_ms == 0 || desc.probe_budget_ms > DEFAULT_PROBE_BUDGET_MS {
        bail!(
            "offload descriptor probeBudgetMs={} out of bounds 1..={DEFAULT_PROBE_BUDGET_MS}",
            desc.probe_budget_ms
        );
    }
    Ok(())
}

/// Validate `gatewayRef`: symbolic identifier only (never URLs, IPs, whitespace, or secrets).
pub fn validate_gateway_ref(gateway_ref: &str) -> Result<()> {
    if gateway_ref.is_empty() || gateway_ref.len() > 64 {
        bail!("invalid gatewayRef `{gateway_ref}`: length must be 1..=64");
    }
    if gateway_ref.contains("://")
        || gateway_ref.contains('/')
        || gateway_ref.contains('@')
        || gateway_ref.contains(':')
    {
        bail!("invalid gatewayRef `{gateway_ref}`: must be a symbolic ref, never a URL or host");
    }
    if !gateway_ref
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        bail!("invalid gatewayRef `{gateway_ref}`: disallowed character");
    }
    Ok(())
}

/// Validate a socket path relative to `$XDG_RUNTIME_DIR`, constrained beneath `canix/`.
pub fn validate_relative_runtime_path(field: &str, rel: &str) -> Result<()> {
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\0') || rel.contains('\\') {
        bail!("invalid {field} `{rel}`: must be a relative POSIX path");
    }
    let path = Path::new(rel);
    let mut parts = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg
                    .to_str()
                    .with_context(|| format!("non-UTF-8 segment in {field}"))?;
                parts.push(s);
            }
            _ => bail!("invalid {field} `{rel}`: path traversal or prefix component forbidden"),
        }
    }
    if parts.len() < 2 || parts[0] != "canix" {
        bail!("invalid {field} `{rel}`: must stay beneath `canix/`");
    }
    Ok(())
}

/// Resolve a validated relative path beneath `runtime_dir` without allowing symlink escapes.
pub fn resolve_runtime_rel_path(runtime_dir: &Path, rel: &str) -> Result<PathBuf> {
    if !runtime_dir.is_absolute() {
        bail!(
            "XDG_RUNTIME_DIR `{}` must be an absolute path",
            runtime_dir.display()
        );
    }
    validate_relative_runtime_path("runtimePath", rel)?;
    Ok(runtime_dir.join(rel))
}

/// Verify directory permissions (`0700`, owned by expected UID, no symlinks) and
/// socket permissions (`0600`, socket file type, owned by expected UID, no symlinks)
/// along every segment from `runtime_dir` down to `rel_path`.
pub fn validate_runtime_socket(
    runtime_dir: &Path,
    rel_path: &str,
    policy: TrustPolicy,
) -> Result<PathBuf> {
    let full_path = resolve_runtime_rel_path(runtime_dir, rel_path)?;

    let rt_meta = fs::symlink_metadata(runtime_dir).with_context(|| {
        format!(
            "runtime directory `{}` does not exist",
            runtime_dir.display()
        )
    })?;
    if rt_meta.file_type().is_symlink() || !rt_meta.file_type().is_dir() {
        bail!(
            "XDG_RUNTIME_DIR `{}` must be a real directory, not a symlink",
            runtime_dir.display()
        );
    }

    let components: Vec<_> = Path::new(rel_path).components().collect();
    let mut cursor = runtime_dir.to_path_buf();
    for (idx, comp) in components.iter().enumerate() {
        let Component::Normal(seg) = comp else {
            bail!("invalid component in runtime socket path `{rel_path}`");
        };
        cursor.push(seg);
        let is_last = idx + 1 == components.len();
        let meta = fs::symlink_metadata(&cursor).with_context(|| {
            format!("runtime socket component `{}` is missing", cursor.display())
        })?;
        if meta.file_type().is_symlink() {
            bail!(
                "refusing symlink escape at `{}` under XDG_RUNTIME_DIR",
                cursor.display()
            );
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::{FileTypeExt, MetadataExt};
            let uid = meta.uid();
            if uid != policy.expected_runtime_uid {
                bail!(
                    "untrusted owner uid={uid} on `{}`, expected {}",
                    cursor.display(),
                    policy.expected_runtime_uid
                );
            }
            let mode = meta.mode() & 0o777;
            if is_last {
                if !meta.file_type().is_socket() {
                    bail!(
                        "runtime socket `{}` is not a Unix domain socket",
                        cursor.display()
                    );
                }
                if mode != 0o600 {
                    bail!(
                        "refusing runtime socket `{}` with mode {mode:04o} (expected 0600)",
                        cursor.display()
                    );
                }
            } else {
                if !meta.file_type().is_dir() {
                    bail!(
                        "runtime socket parent `{}` is not a directory",
                        cursor.display()
                    );
                }
                if mode != 0o700 {
                    bail!(
                        "refusing runtime directory `{}` with mode {mode:04o} (expected 0700)",
                        cursor.display()
                    );
                }
            }
        }
        #[cfg(not(unix))]
        let _ = (is_last, policy);
    }

    Ok(full_path)
}

/// Connect to a Unix domain socket enforcing an absolute monotonic `deadline` even when
/// the listener's accept backlog is saturated (zero `unsafe`).
#[cfg(target_os = "linux")]
pub fn connect_unix_with_deadline(
    path: &Path,
    deadline: Instant,
) -> std::io::Result<std::os::unix::net::UnixStream> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::io::Errno;
    use rustix::net::{
        AddressFamily, SocketAddrUnix, SocketFlags, SocketType, connect, socket_with, sockopt,
    };

    if Instant::now() >= deadline {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "monotonic deadline expired before UDS connect",
        ));
    }

    let fd = socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
        None,
    )
    .map_err(std::io::Error::from)?;
    let addr = SocketAddrUnix::new(path).map_err(std::io::Error::from)?;

    match connect(&fd, &addr) {
        Ok(()) => {}
        Err(Errno::INPROGRESS | Errno::AGAIN) => loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "UDS connect exceeded monotonic deadline",
                ));
            }
            let rem = deadline.saturating_duration_since(now);
            let ts = Timespec::try_from(rem).unwrap_or(Timespec {
                tv_sec: 0,
                tv_nsec: 1_000_000,
            });
            let mut fds = [PollFd::new(
                &fd,
                PollFlags::OUT | PollFlags::ERR | PollFlags::HUP,
            )];
            match poll(&mut fds, Some(&ts)) {
                Ok(0) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "UDS connect timed out waiting for listen backlog",
                    ));
                }
                Ok(_) => {
                    if let Some(so_err) = sockopt::socket_error(&fd)
                        .map_err(std::io::Error::from)?
                        .err()
                    {
                        return Err(std::io::Error::from(so_err));
                    }
                    break;
                }
                Err(Errno::INTR) => {}
                Err(e) => return Err(std::io::Error::from(e)),
            }
        },
        Err(e) => return Err(std::io::Error::from(e)),
    }

    let stream = std::os::unix::net::UnixStream::from(fd);
    stream.set_nonblocking(false)?;
    Ok(stream)
}

/// Non-Linux Unix fallback connector.
#[cfg(all(unix, not(target_os = "linux")))]
pub fn connect_unix_with_deadline(
    path: &Path,
    deadline: Instant,
) -> std::io::Result<std::os::unix::net::UnixStream> {
    if Instant::now() >= deadline {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "monotonic deadline expired before UDS connect",
        ));
    }
    std::os::unix::net::UnixStream::connect(path)
}

/// Verify that the connected Unix socket belongs to the expected local user.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn verify_peer_uid(stream: &std::os::unix::net::UnixStream, expected_uid: u32) -> Result<()> {
    #[cfg(target_os = "linux")]
    let peer_uid = rustix::net::sockopt::socket_peercred(stream)
        .context("failed to read SO_PEERCRED on broker UDS")?
        .uid
        .as_raw();
    #[cfg(target_os = "macos")]
    let peer_uid = nix::unistd::getpeereid(stream)
        .context("failed to read peer credentials on broker UDS")?
        .0
        .as_raw();
    if peer_uid != expected_uid {
        bail!("broker UDS peer UID mismatch: peer={peer_uid}, expected={expected_uid}");
    }
    Ok(())
}

/// Refuse connections when the peer's identity cannot be verified.
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
pub fn verify_peer_uid(_stream: &std::os::unix::net::UnixStream, _expected_uid: u32) -> Result<()> {
    bail!("broker UDS peer UID verification is unsupported on this platform")
}

/// Read the advisory per-user `health.json` hint (`$XDG_RUNTIME_DIR/canix/health.json`, `0600`)
/// if present and valid. Never used as an authorization grant.
#[must_use]
pub fn read_advisory_health_hint(runtime_dir: &Path, policy: TrustPolicy) -> Option<HealthHint> {
    let canix_dir = runtime_dir.join("canix");
    let dir_meta = fs::symlink_metadata(&canix_dir).ok()?;
    if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
        return None;
    }
    let path = canix_dir.join("health.json");
    let meta = fs::symlink_metadata(&path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if dir_meta.uid() != policy.expected_runtime_uid
            || (dir_meta.mode() & 0o777) != 0o700
            || meta.uid() != policy.expected_runtime_uid
            || (meta.mode() & 0o777) != 0o600
        {
            return None;
        }
    }
    #[cfg(not(unix))]
    let _ = policy;

    let raw = fs::read_to_string(path).ok()?;
    let hint: HealthHint = serde_json::from_str(&raw).ok()?;
    if hint.schema_version != SCHEMA_VERSION {
        return None;
    }
    Some(hint)
}
