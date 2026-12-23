//! Frozen v1 UDS broker wire contract matching `canix-offload-contract` verbatim.

use std::io::{Read, Write};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Frozen v1 offload protocol schema version.
pub const SCHEMA_VERSION: u32 = 1;

/// Canonical root-owned public host offload descriptor path.
pub const DEFAULT_DESCRIPTOR_PATH: &str = "/etc/canix/k8s-offload.json";

/// Fixed relative UDS path beneath `$XDG_RUNTIME_DIR` for the local offload broker.
pub const DEFAULT_SOCKET_REL_PATH: &str = "canix/offload.sock";

/// Relative UDS path beneath `$XDG_RUNTIME_DIR` for the disk-only offline sccache fallback.
pub const DEFAULT_OFFLINE_SCCACHE_SOCKET_REL_PATH: &str = "canix/sccache-disk.sock";

/// Maximum monotonic budget (ms) from CLI entry to reservation reply in `auto` mode.
pub const DEFAULT_PROBE_BUDGET_MS: u64 = 180;

/// Freshness TTL (ms) for background gateway health observations.
pub const DEFAULT_FRESHNESS_TTL_MS: u64 = 2_000;

/// Default single-blob ceiling (64 MiB).
pub const DEFAULT_MAX_BLOB_BYTES: u64 = 64 * 1024 * 1024;

/// Default total decompressed stream ceiling (512 MiB) against zstd bombs.
pub const DEFAULT_MAX_STREAM_BYTES: u64 = 512 * 1024 * 1024;

/// HTTP header carrying the opaque reservation claim ID on binary/streaming routes.
pub const HEADER_CLAIM_ID: &str = "X-Canix-Claim-Id";

/// HTTP header carrying the fencing generation on binary/streaming routes.
pub const HEADER_GENERATION: &str = "X-Canix-Generation";

/// Media type for JSON payloads.
pub const CONTENT_TYPE_JSON: &str = "application/json";

/// Media type for ordered NDJSON event streams.
pub const CONTENT_TYPE_NDJSON: &str = "application/x-ndjson";

/// Media type for zstd-compressed length-prefixed source blob uploads.
pub const CONTENT_TYPE_ZSTD_BLOBS: &str = "application/vnd.canix.offload-blobs+zstd";

/// Execution lane supported by the v1 offload contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum OffloadLane {
    #[serde(rename = "cargo")]
    Cargo,
    #[serde(rename = "nix-job")]
    NixJob,
    #[serde(rename = "nix-builder")]
    NixBuilder,
}

impl OffloadLane {
    /// Wire string representation of this lane.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cargo => "cargo",
            Self::NixJob => "nix-job",
            Self::NixBuilder => "nix-builder",
        }
    }
}

/// Requested routing mode on `POST /v1/reservations`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WireOffloadMode {
    Auto,
    Remote,
}

/// Lifecycle state of an offload request (`reserved -> staged -> running -> terminal`, with `reconciling`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RequestState {
    Reserved,
    Staged,
    Running,
    Reconciling,
    Succeeded,
    Failed,
    Cancelled,
}

impl RequestState {
    /// Returns whether this state is terminal.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }

    /// Lowercase wire string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Reserved => "reserved",
            Self::Staged => "staged",
            Self::Running => "running",
            Self::Reconciling => "reconciling",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Entry kind within a source manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceEntryKind {
    File,
    Symlink,
}

/// Closed set of typed Cargo offload operations permitted by v1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OffloadOperation {
    #[serde(rename = "cargo-check")]
    CargoCheck,
    #[serde(rename = "cargo-clippy")]
    CargoClippy,
    #[serde(rename = "cargo-nextest")]
    CargoNextest,
    #[serde(rename = "cargo-build")]
    CargoBuild,
    #[serde(rename = "cargo-run")]
    CargoRun,
}

impl OffloadOperation {
    /// Wire operation string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CargoCheck => "cargo-check",
            Self::CargoClippy => "cargo-clippy",
            Self::CargoNextest => "cargo-nextest",
            Self::CargoBuild => "cargo-build",
            Self::CargoRun => "cargo-run",
        }
    }

    /// Returns whether this operation must return zero target/artifact bytes.
    #[must_use]
    pub const fn forbids_artifacts(self) -> bool {
        matches!(
            self,
            Self::CargoCheck | Self::CargoClippy | Self::CargoNextest
        )
    }
}

/// Ordered NDJSON stream category on `GET /v1/requests/{id}/events`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EventStreamKind {
    Stdout,
    Stderr,
    Diagnostic,
    Artifact,
    Terminal,
}

/// Public host offload descriptor at `/etc/canix/k8s-offload.json` (`0644`, `root:root`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostOffloadDescriptor {
    pub schema_version: u32,
    pub generation: u64,
    pub gateway_ref: String,
    pub socket: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline_sccache_socket: Option<String>,
    #[serde(default)]
    pub atlas_adjacent: bool,
    pub lanes: Vec<OffloadLane>,
    #[serde(default = "default_probe_budget_ms")]
    pub probe_budget_ms: u64,
}

const fn default_probe_budget_ms() -> u64 {
    DEFAULT_PROBE_BUDGET_MS
}

/// Advisory per-user health hint persisted at `$XDG_RUNTIME_DIR/canix/health.json` (`0600`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthHint {
    pub schema_version: u32,
    pub generation: u64,
    pub boot_id: String,
    pub observed_at_mono_ms: u64,
    pub freshness_ttl_ms: u64,
    pub healthy: bool,
    pub route: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Per-pool capability & readiness entry returned by `GET /v1/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PoolStatus {
    pub pool_id: String,
    pub system: String,
    pub trust: String,
    pub features: Vec<String>,
    pub ready_slots: u32,
    pub scale_from_zero: bool,
}

/// Response payload for `GET /v1/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusResponse {
    pub schema_version: u32,
    pub generation: u64,
    pub boot_id: String,
    pub gateway_ref: String,
    pub healthy: bool,
    pub observed_at_mono_ms: u64,
    pub freshness_ttl_ms: u64,
    pub lanes: Vec<OffloadLane>,
    pub features: Vec<String>,
    pub pools: Vec<PoolStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Request payload for `POST /v1/reservations`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReservationRequest {
    pub request_id: String,
    pub repo_id: String,
    pub lane: OffloadLane,
    pub system: String,
    pub required_bytes: u64,
    #[serde(default)]
    pub required_features: Vec<String>,
    #[serde(default)]
    pub builder_frontier: Option<Value>,
    pub mode: WireOffloadMode,
}

/// Response payload for `POST /v1/reservations` (`201 Created` or `200 OK` replay).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReservationResponse {
    pub request_id: String,
    pub claim_id: String,
    pub generation: u64,
    pub pool_id: String,
    #[serde(default)]
    pub granted_features: Vec<String>,
    pub sandboxed: bool,
    pub expires_at: String,
    pub deadline_mono_ms: u64,
    pub state: RequestState,
    #[serde(default)]
    pub builder_tunnel: Option<Value>,
    #[serde(default)]
    pub reason: Option<String>,
}

/// Single entry inside a sorted source manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceManifestEntry {
    pub path: String,
    pub kind: SourceEntryKind,
    pub executable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_target: Option<String>,
}

/// Request payload for `POST /v1/requests/{id}/source/manifest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceManifestRequest {
    pub claim_id: String,
    pub generation: u64,
    pub manifest_digest: String,
    pub entries: Vec<SourceManifestEntry>,
}

/// Response payload for `POST /v1/requests/{id}/source/manifest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceManifestResponse {
    #[serde(default)]
    pub missing_digests: Vec<String>,
    pub staged: bool,
}

/// Response payload for `PUT /v1/requests/{id}/source/blobs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceBlobsResponse {
    pub state: RequestState,
    pub manifest_digest: String,
}

/// Request payload for `POST /v1/requests/{id}/start`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartRequest {
    pub claim_id: String,
    pub generation: u64,
    pub manifest_digest: String,
    pub operation: OffloadOperation,
    pub argv: Vec<String>,
    #[serde(default)]
    pub cargo_projection: Option<Value>,
    #[serde(default)]
    pub test_filter: Option<Value>,
    #[serde(default)]
    pub flake_check_spec: Option<Value>,
    #[serde(default)]
    pub builder_frontier: Option<Value>,
    #[serde(default)]
    pub outputs: Vec<String>,
}

/// Response payload for `POST /v1/requests/{id}/start`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartResponse {
    pub request_id: String,
    pub claim_id: String,
    pub generation: u64,
    pub state: RequestState,
    #[serde(default)]
    pub pod_uid: Option<String>,
    #[serde(default)]
    pub builder_tunnel: Option<Value>,
}

/// Artifact metadata attached to a [`TerminalResult`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactDescriptor {
    pub name: String,
    pub rel_path: String,
    pub sha256: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elf_interp: Option<String>,
    #[serde(default)]
    pub nix_store_requisites: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_cpu_features: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
}

/// Terminal execution verdict emitted once as the final NDJSON event and cached on `GET /v1/requests/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalResult {
    pub exit_code: i32,
    pub state: RequestState,
    pub manifest_digest: String,
    pub toolchain_digest: String,
    pub worker_digest: String,
    pub pod_uid: String,
    pub sandboxed: bool,
    pub advisory: bool,
    pub peak_rss_bytes: u64,
    #[serde(default)]
    pub artifacts: Vec<ArtifactDescriptor>,
    #[serde(default)]
    pub realized_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_json: Option<Value>,
}

/// Snapshot returned by `GET /v1/requests/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestSnapshot {
    pub request_id: String,
    pub claim_id: String,
    pub generation: u64,
    #[serde(default)]
    pub pool_id: String,
    #[serde(default = "default_cargo_lane")]
    pub lane: OffloadLane,
    pub state: RequestState,
    #[serde(default)]
    pub sandboxed: bool,
    #[serde(default)]
    pub expires_at: String,
    #[serde(default)]
    pub deadline_mono_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pod_uid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builder_tunnel: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_result: Option<TerminalResult>,
}

const fn default_cargo_lane() -> OffloadLane {
    OffloadLane::Cargo
}

/// Ordered NDJSON event record emitted on `GET /v1/requests/{id}/events?after=<seq>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventRecord {
    pub seq: u64,
    pub stream: EventStreamKind,
    pub payload: Value,
}

/// Response payload for `DELETE /v1/requests/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelResponse {
    pub request_id: String,
    pub state: RequestState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Structured HTTP error body returned for `403`, `409`, `429`, `503`, and `400`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorResponse {
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// One content-addressed source blob in the zstd-framed upload stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobRecord {
    pub sha256: String,
    pub bytes: Vec<u8>,
}

/// Lowercase hex encoding helper for SHA-256 digests.
#[must_use]
pub fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Compute lowercase hexadecimal SHA-256 digest of a byte slice.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex_lower(&Sha256::digest(bytes))
}

/// Validate a 64-character lowercase hexadecimal SHA-256 digest.
pub fn validate_sha256_hex(field: &str, digest: &str) -> Result<()> {
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        bail!("invalid {field}: expected 64 lowercase hex characters, got `{digest}`");
    }
    Ok(())
}

/// Compute the deterministic canonical SHA-256 digest of sorted manifest entries.
///
/// Matches `canix_offload_contract::manifest::compute_manifest_digest` byte-for-byte.
pub fn compute_manifest_digest(entries: &[SourceManifestEntry]) -> Result<String> {
    let mut prev: Option<&str> = None;
    let mut hasher = Sha256::new();
    hasher.update(b"canix-offload-manifest-v1\n");
    for entry in entries {
        if let Some(p) = prev
            && entry.path.as_str() <= p
        {
            bail!(
                "manifest entries must be strictly sorted and unique (`{}` after `{p}`)",
                entry.path
            );
        }
        prev = Some(entry.path.as_str());

        let kind_tag = match entry.kind {
            SourceEntryKind::File => {
                let sha = entry
                    .sha256
                    .as_deref()
                    .with_context(|| format!("file `{}` missing sha256", entry.path))?;
                validate_sha256_hex("entries[].sha256", sha)?;
                if entry.link_target.is_some() {
                    bail!("file `{}` must not carry linkTarget", entry.path);
                }
                "F"
            }
            SourceEntryKind::Symlink => {
                if entry.link_target.is_none() {
                    bail!("symlink `{}` missing linkTarget", entry.path);
                }
                if entry.sha256.is_some() {
                    bail!("symlink `{}` must not carry sha256", entry.path);
                }
                "L"
            }
        };
        let exec_tag = if entry.executable { "x" } else { "-" };
        let payload = match entry.kind {
            SourceEntryKind::File => entry.sha256.as_deref().unwrap_or(""),
            SourceEntryKind::Symlink => entry.link_target.as_deref().unwrap_or(""),
        };
        hasher.update(format!(
            "{kind_tag}\t{exec_tag}\t{}\t{}\t{payload}\n",
            entry.size, entry.path
        ));
    }
    Ok(hex_lower(&hasher.finalize()))
}

/// Encode `(sha256_hex[64], size_u64_le[8], raw_bytes[size])` records into a zstd stream.
///
/// Matches `canix_offload_contract::blobs::encode_blob_stream` byte-for-byte.
pub fn encode_blob_stream(records: &[BlobRecord], compression_level: i32) -> Result<Vec<u8>> {
    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), compression_level)
        .context("initialize zstd blob stream encoder")?;

    for rec in records {
        validate_sha256_hex("blob.sha256", &rec.sha256)?;
        let actual = sha256_hex(&rec.bytes);
        if actual != rec.sha256 {
            bail!(
                "refusing to encode corrupt blob: expected {}, actual {actual}",
                rec.sha256
            );
        }
        let size = rec.bytes.len() as u64;
        encoder
            .write_all(rec.sha256.as_bytes())
            .context("write blob sha256 header")?;
        encoder
            .write_all(&size.to_le_bytes())
            .context("write blob size header")?;
        encoder
            .write_all(&rec.bytes)
            .context("write blob payload")?;
    }

    encoder.finish().context("finalize zstd blob stream")
}

/// Decode a zstd-compressed `(sha256_hex[64], size_u64_le[8], raw_bytes[size])` stream
/// using default per-blob and total stream size limits.
pub fn decode_blob_stream(compressed: &[u8]) -> Result<Vec<BlobRecord>> {
    decode_blob_stream_with_limits(compressed, DEFAULT_MAX_BLOB_BYTES, DEFAULT_MAX_STREAM_BYTES)
}

/// Decode a zstd-compressed blob stream with explicit size caps, verifying every SHA-256 digest.
pub fn decode_blob_stream_with_limits(
    compressed: &[u8],
    max_blob_bytes: u64,
    max_stream_bytes: u64,
) -> Result<Vec<BlobRecord>> {
    let mut decoder =
        zstd::stream::read::Decoder::new(compressed).context("invalid zstd blob stream")?;
    let mut records = Vec::new();
    let mut total_bytes: u64 = 0;

    loop {
        let mut digest_buf = [0u8; 64];
        let mut read_so_far = 0usize;
        while read_so_far < 64 {
            let n = decoder
                .read(&mut digest_buf[read_so_far..])
                .context("read blob sha256 header")?;
            if n == 0 {
                if read_so_far == 0 {
                    return Ok(records);
                }
                bail!("truncated sha256 header in blob stream");
            }
            read_so_far += n;
        }

        let sha256 = std::str::from_utf8(&digest_buf)
            .context("non-utf8 sha256 header in blob stream")?
            .to_string();
        validate_sha256_hex("blob.sha256", &sha256)?;

        let mut len_buf = [0u8; 8];
        decoder
            .read_exact(&mut len_buf)
            .context("truncated blob size header")?;
        let size = u64::from_le_bytes(len_buf);
        if size > max_blob_bytes {
            bail!("blob size {size} exceeds per-blob ceiling {max_blob_bytes}");
        }
        let next_total = total_bytes.saturating_add(size);
        if next_total > max_stream_bytes {
            bail!("total blob stream {next_total} exceeds ceiling {max_stream_bytes}");
        }
        total_bytes = next_total;

        let alloc_len =
            usize::try_from(size).context("blob length exceeds addressable memory size")?;
        let mut bytes = vec![0u8; alloc_len];
        decoder
            .read_exact(&mut bytes)
            .context("truncated blob payload")?;

        let actual = sha256_hex(&bytes);
        if actual != sha256 {
            bail!("blob digest mismatch: expected {sha256}, actual {actual}");
        }

        records.push(BlobRecord { sha256, bytes });
    }
}
