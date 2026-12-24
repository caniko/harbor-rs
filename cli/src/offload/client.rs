//! Synchronous HTTP/1.1-over-UDS client for the local Canix offload broker.
//!
//! Enforces a single monotonic deadline from CLI entry through non-blocking UDS
//! connect, request transmission, header parsing, and body read (`<= 180 ms` in
//! `auto` mode), bidirectional peer UID checks, streaming NDJSON event consumption,
//! ambiguous `start` recovery (including `503 upstream_error`) via `GET /v1/requests/{id}`,
//! and asynchronous release of late reservations.

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

use crate::offload::descriptor::{
    TrustPolicy, connect_unix_with_deadline, validate_runtime_socket,
};
use crate::offload::wire::{
    CONTENT_TYPE_JSON, CONTENT_TYPE_ZSTD_BLOBS, CancelResponse, ErrorResponse, EventRecord,
    HEADER_CLAIM_ID, HEADER_GENERATION, RequestSnapshot, ReservationRequest, ReservationResponse,
    SourceBlobsResponse, SourceManifestRequest, SourceManifestResponse, StartRequest,
    StartResponse, StatusResponse, hex_lower, validate_sha256_hex,
};

/// Default source staging timeout (10 minutes per §3.3).
pub const STAGING_TIMEOUT: Duration = Duration::from_secs(600);

/// Default idle read timeout for running event streams (120 seconds).
pub const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

/// Default timeout for `POST /v1/requests/{id}/start` acknowledgement.
pub const START_TIMEOUT: Duration = Duration::from_secs(15);

/// Default timeout for recovery `GET /v1/requests/{id}` queries.
pub const RECOVERY_TIMEOUT: Duration = Duration::from_secs(5);

/// Default timeout for best-effort `DELETE /v1/requests/{id}` cancellations.
pub const CANCEL_TIMEOUT: Duration = Duration::from_millis(500);

/// Typed broker client error enabling crisp `auto` vs `remote` routing decisions.
#[derive(Debug)]
pub enum BrokerError {
    /// Monotonic deadline expired before receiving a response.
    BudgetExceeded { elapsed_ms: u64, budget_ms: u64 },
    /// Descriptor, socket permissions, peer UID, or UDS connect failure.
    Unavailable(String),
    /// Broker rejected the request with HTTP `403` (unconsented repo or missing capability).
    Denied { status: u16, reason: String },
    /// Broker reported saturation with HTTP `429`.
    Saturated { reason: String },
    /// Broker returned `503` (cluster unavailable / auth expired / capability absent).
    ServiceUnavailable { reason: String },
    /// Broker returned `409` (conflict / mutated start digest).
    Conflict { reason: String },
    /// Ambiguous transport/EOF/timeout or `502`/`503`/`504` upstream failure AFTER `start` was transmitted.
    AmbiguousStart(String),
    /// Caller interrupted the request via SIGINT/SIGTERM.
    Cancelled,
    /// Unexpected HTTP status or malformed payload.
    Protocol(String),
}

impl std::fmt::Display for BrokerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BudgetExceeded {
                elapsed_ms,
                budget_ms,
            } => write!(
                f,
                "broker probe budget exceeded ({elapsed_ms}ms > {budget_ms}ms)"
            ),
            Self::Unavailable(msg) => write!(f, "broker unavailable: {msg}"),
            Self::Denied { status, reason } => write!(f, "broker denied ({status}): {reason}"),
            Self::Saturated { reason } => write!(f, "broker saturated (429): {reason}"),
            Self::ServiceUnavailable { reason } => {
                write!(f, "broker service unavailable (503): {reason}")
            }
            Self::Conflict { reason } => write!(f, "broker conflict (409): {reason}"),
            Self::AmbiguousStart(msg) => {
                write!(f, "ambiguous start acknowledgement: {msg}")
            }
            Self::Cancelled => write!(f, "broker request cancelled by signal"),
            Self::Protocol(msg) => write!(f, "broker protocol error: {msg}"),
        }
    }
}

impl std::error::Error for BrokerError {}

impl BrokerError {
    /// Returns whether this failure represents offline / unreachable infrastructure
    /// (triggering offline disk-only `sccache` + `CARGO_NET_OFFLINE=true` local fallback).
    #[must_use]
    pub const fn indicates_offline(&self) -> bool {
        matches!(
            self,
            Self::BudgetExceeded { .. } | Self::Unavailable(_) | Self::ServiceUnavailable { .. }
        )
    }

    /// Returns whether `auto` mode may fall back to local Cargo on this pre-start error.
    #[must_use]
    pub const fn allows_auto_fallback(&self) -> bool {
        matches!(
            self,
            Self::BudgetExceeded { .. }
                | Self::Unavailable(_)
                | Self::Denied { .. }
                | Self::Saturated { .. }
                | Self::ServiceUnavailable { .. }
        )
    }
}

/// Verified UDS client bound to `$XDG_RUNTIME_DIR/canix/offload.sock`.
#[derive(Debug, Clone)]
pub struct BrokerClient {
    runtime_dir: PathBuf,
    socket_rel: String,
    policy: TrustPolicy,
}

impl BrokerClient {
    /// Construct a client targeting `runtime_dir/socket_rel` under `policy`.
    #[must_use]
    pub fn new(runtime_dir: PathBuf, socket_rel: String, policy: TrustPolicy) -> Self {
        Self {
            runtime_dir,
            socket_rel,
            policy,
        }
    }

    /// Query `GET /v1/status` within `deadline`.
    pub fn status(
        &self,
        deadline: Instant,
        budget_ms: u64,
    ) -> std::result::Result<StatusResponse, BrokerError> {
        let resp = self.request_bytes("GET", "/v1/status", &[], &[], deadline, budget_ms, false)?;
        decode_json_response(&resp, &[200])
    }

    /// Request a slot via `POST /v1/reservations` under a strict monotonic `deadline`.
    ///
    /// If the deadline elapses while awaiting the reply, fires an asynchronous
    /// best-effort `DELETE /v1/requests/{id}` so late grants never linger.
    pub fn reserve(
        &self,
        req: &ReservationRequest,
        deadline: Instant,
        budget_ms: u64,
    ) -> std::result::Result<ReservationResponse, BrokerError> {
        let body = serde_json::to_vec(req)
            .map_err(|e| BrokerError::Protocol(format!("serialize reservation: {e}")))?;
        let headers = [("Content-Type", CONTENT_TYPE_JSON)];
        let result = self.request_bytes(
            "POST",
            "/v1/reservations",
            &headers,
            &body,
            deadline,
            budget_ms,
            false,
        );
        match result {
            Ok(resp) => {
                let parsed: ReservationResponse = decode_json_response(&resp, &[200, 201])?;
                if parsed.request_id != req.request_id {
                    self.spawn_async_cancel(req.request_id.clone());
                    return Err(BrokerError::Protocol(format!(
                        "reservation requestId mismatch: expected `{}`, got `{}`",
                        req.request_id, parsed.request_id
                    )));
                }
                for required in &req.required_features {
                    if !parsed.granted_features.iter().any(|g| g == required) {
                        self.spawn_async_cancel(req.request_id.clone());
                        return Err(BrokerError::Denied {
                            status: 403,
                            reason: format!(
                                "pool `{}` did not grant required feature `{required}`",
                                parsed.pool_id
                            ),
                        });
                    }
                }
                Ok(parsed)
            }
            Err(err) => {
                if matches!(err, BrokerError::BudgetExceeded { .. }) {
                    self.spawn_async_cancel(req.request_id.clone());
                }
                Err(err)
            }
        }
    }

    /// Submit sorted source manifest via `POST /v1/requests/{id}/source/manifest`.
    pub fn upload_manifest(
        &self,
        request_id: &str,
        req: &SourceManifestRequest,
        timeout: Duration,
    ) -> std::result::Result<SourceManifestResponse, BrokerError> {
        let body = serde_json::to_vec(req)
            .map_err(|e| BrokerError::Protocol(format!("serialize manifest: {e}")))?;
        let path = format!("/v1/requests/{request_id}/source/manifest");
        let headers = [("Content-Type", CONTENT_TYPE_JSON)];
        let deadline = Instant::now() + timeout;
        let resp = self.request_bytes(
            "POST",
            &path,
            &headers,
            &body,
            deadline,
            u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            false,
        )?;
        decode_json_response(&resp, &[200])
    }

    /// Upload zstd-framed missing blobs via `PUT /v1/requests/{id}/source/blobs`.
    pub fn upload_blobs(
        &self,
        request_id: &str,
        claim_id: &str,
        generation: u64,
        zstd_payload: &[u8],
        timeout: Duration,
    ) -> std::result::Result<SourceBlobsResponse, BrokerError> {
        let path = format!("/v1/requests/{request_id}/source/blobs");
        let gen_str = generation.to_string();
        let headers = [
            ("Content-Type", CONTENT_TYPE_ZSTD_BLOBS),
            (HEADER_CLAIM_ID, claim_id),
            (HEADER_GENERATION, gen_str.as_str()),
        ];
        let deadline = Instant::now() + timeout;
        let resp = self.request_bytes(
            "PUT",
            &path,
            &headers,
            zstd_payload,
            deadline,
            u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            false,
        )?;
        decode_json_response(&resp, &[200])
    }

    /// Authorize remote execution via `POST /v1/requests/{id}/start`.
    ///
    /// Any transport/EOF/timeout failure OR upstream broker error (`502`/`503`/`504`,
    /// matching frozen `canix-k8s-offload` `broker.rs:512` `503 upstream_error`) AFTER
    /// bytes have been transmitted returns [`BrokerError::AmbiguousStart`] so callers
    /// recover via `GET /v1/requests/{id}` instead of spawning a second local compile.
    pub fn start(
        &self,
        request_id: &str,
        req: &StartRequest,
        timeout: Duration,
    ) -> std::result::Result<StartResponse, BrokerError> {
        let body = serde_json::to_vec(req)
            .map_err(|e| BrokerError::Protocol(format!("serialize start request: {e}")))?;
        let path = format!("/v1/requests/{request_id}/start");
        let headers = [("Content-Type", CONTENT_TYPE_JSON)];
        let deadline = Instant::now() + timeout;
        let resp = self.request_bytes(
            "POST",
            &path,
            &headers,
            &body,
            deadline,
            u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            true,
        )?;
        if (502..=504).contains(&resp.status) {
            let reason = extract_error_reason(resp.status, &resp.body);
            return Err(BrokerError::AmbiguousStart(format!(
                "broker returned HTTP {} after start transmission: {reason}",
                resp.status
            )));
        }
        decode_json_response(&resp, &[200])
    }

    /// Query current execution state & cached terminal result via `GET /v1/requests/{id}`.
    pub fn get_request(
        &self,
        request_id: &str,
        timeout: Duration,
    ) -> std::result::Result<RequestSnapshot, BrokerError> {
        let path = format!("/v1/requests/{request_id}");
        let deadline = Instant::now() + timeout;
        let resp = self.request_bytes(
            "GET",
            &path,
            &[],
            &[],
            deadline,
            u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            false,
        )?;
        decode_json_response(&resp, &[200])
    }

    /// Cancel a reservation or running workload via `DELETE /v1/requests/{id}`.
    pub fn cancel(
        &self,
        request_id: &str,
        timeout: Duration,
    ) -> std::result::Result<CancelResponse, BrokerError> {
        let path = format!("/v1/requests/{request_id}");
        let deadline = Instant::now() + timeout;
        let resp = self.request_bytes(
            "DELETE",
            &path,
            &[],
            &[],
            deadline,
            u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            false,
        )?;
        decode_json_response(&resp, &[200])
    }

    /// Spawn a detached background cancellation so late reservations never block local fallback.
    pub fn spawn_async_cancel(&self, request_id: String) {
        let client = self.clone();
        let _ = std::thread::Builder::new()
            .name("harbor-offload-cancel".to_string())
            .spawn(move || {
                let _ = client.cancel(&request_id, CANCEL_TIMEOUT);
            });
    }

    /// Stream ordered NDJSON events from `GET /v1/requests/{id}/events?after=<after_seq>`.
    #[cfg(unix)]
    pub fn stream_events<F>(
        &self,
        request_id: &str,
        after_seq: u64,
        idle_timeout: Duration,
        on_event: F,
    ) -> std::result::Result<u64, BrokerError>
    where
        F: FnMut(EventRecord) -> Result<()>,
    {
        self.stream_events_cancellable(request_id, after_seq, idle_timeout, None, on_event)
    }

    /// Stream ordered NDJSON events while polling `cancel_flag` on bounded read slices
    /// and between every event so SIGINT/SIGTERM aborts promptly even on quiet or
    /// continuously emitting long-lived streams.
    #[cfg(unix)]
    pub fn stream_events_cancellable<F>(
        &self,
        request_id: &str,
        after_seq: u64,
        idle_timeout: Duration,
        cancel_flag: Option<&AtomicBool>,
        mut on_event: F,
    ) -> std::result::Result<u64, BrokerError>
    where
        F: FnMut(EventRecord) -> Result<()>,
    {
        if is_cancelled(cancel_flag) {
            return Err(BrokerError::Cancelled);
        }
        let deadline = Instant::now() + idle_timeout;
        let mut stream = self.connect_verified(deadline, idle_timeout)?;
        let path = format!("/v1/requests/{request_id}/events?after={after_seq}");
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: localhost\r\nAccept: application/x-ndjson\r\nConnection: close\r\n\r\n"
        );
        stream
            .set_write_timeout(Some(idle_timeout))
            .map_err(|e| BrokerError::Unavailable(e.to_string()))?;
        stream
            .write_all(req.as_bytes())
            .map_err(|e| BrokerError::Unavailable(format!("write events request: {e}")))?;

        let idle_ms = u64::try_from(idle_timeout.as_millis()).unwrap_or(u64::MAX);
        let (head, leftover) =
            read_http_head_cancellable(&mut stream, Some(deadline), idle_ms, false, cancel_flag)?;
        let body_reader = CancellableUnixReader::new(stream, idle_timeout, cancel_flag);
        let mut chained = BufReader::new(Cursor::new(leftover).chain(body_reader));
        if head.status != 200 {
            let body = read_chained_body(&mut chained, &head);
            return Err(map_http_error(head.status, &body));
        }

        let mut last_seq = after_seq;
        if head.chunked {
            let mut chunk_reader = ChunkedReader::new(&mut chained);
            let mut line_reader = BufReader::new(&mut chunk_reader);
            consume_ndjson_lines(&mut line_reader, &mut last_seq, cancel_flag, &mut on_event)?;
        } else if let Some(len) = head.content_length {
            let mut limited = (&mut chained).take(len);
            let mut line_reader = BufReader::new(&mut limited);
            consume_ndjson_lines(&mut line_reader, &mut last_seq, cancel_flag, &mut on_event)?;
        } else {
            consume_ndjson_lines(&mut chained, &mut last_seq, cancel_flag, &mut on_event)?;
        }
        Ok(last_seq)
    }

    /// Non-Unix stub for event streaming.
    #[cfg(not(unix))]
    pub fn stream_events<F>(
        &self,
        request_id: &str,
        after_seq: u64,
        idle_timeout: Duration,
        on_event: F,
    ) -> std::result::Result<u64, BrokerError>
    where
        F: FnMut(EventRecord) -> Result<()>,
    {
        self.stream_events_cancellable(request_id, after_seq, idle_timeout, None, on_event)
    }

    /// Non-Unix stub for cancellable event streaming.
    #[cfg(not(unix))]
    pub fn stream_events_cancellable<F>(
        &self,
        _request_id: &str,
        _after_seq: u64,
        _idle_timeout: Duration,
        _cancel_flag: Option<&AtomicBool>,
        _on_event: F,
    ) -> std::result::Result<u64, BrokerError>
    where
        F: FnMut(EventRecord) -> Result<()>,
    {
        Err(BrokerError::Unavailable(
            "Unix domain sockets are unsupported on this platform".to_string(),
        ))
    }

    /// Download `GET /v1/requests/{id}/artifacts/{sha256}` directly to `dest_file`,
    /// enforcing exact `expected_size` and `expected_sha256` while streaming.
    #[cfg(unix)]
    pub fn download_artifact_verified(
        &self,
        request_id: &str,
        expected_sha256: &str,
        expected_size: u64,
        dest_file: &Path,
        timeout: Duration,
    ) -> Result<()> {
        validate_sha256_hex("artifact.sha256", expected_sha256)?;
        let deadline = Instant::now() + timeout;
        let timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
        let mut stream = self
            .connect_verified(deadline, timeout)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let path = format!("/v1/requests/{request_id}/artifacts/{expected_sha256}");
        let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        stream
            .set_write_timeout(Some(timeout))
            .context("set artifact write timeout")?;
        stream
            .write_all(req.as_bytes())
            .context("write artifact GET request")?;
        stream
            .set_read_timeout(Some(timeout))
            .context("set artifact read timeout")?;

        let (head, leftover) = read_http_head(&mut stream, Some(deadline), timeout_ms, false)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut chained = BufReader::new(Cursor::new(leftover).chain(stream));
        if head.status != 200 {
            let body = read_chained_body(&mut chained, &head);
            bail!("{}", map_http_error(head.status, &body));
        }

        let mut out = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(dest_file)
            .with_context(|| format!("open artifact staging file `{}`", dest_file.display()))?;

        let mut hasher = Sha256::new();
        let mut written: u64 = 0;

        if head.chunked {
            let mut chunk_reader = ChunkedReader::new(&mut chained);
            copy_verified_stream(
                &mut chunk_reader,
                &mut out,
                &mut hasher,
                &mut written,
                expected_size,
            )?;
        } else if let Some(len) = head.content_length {
            if len != expected_size {
                bail!("artifact Content-Length {len} does not match declared size {expected_size}");
            }
            let mut limited = (&mut chained).take(len);
            copy_verified_stream(
                &mut limited,
                &mut out,
                &mut hasher,
                &mut written,
                expected_size,
            )?;
        } else {
            copy_verified_stream(
                &mut chained,
                &mut out,
                &mut hasher,
                &mut written,
                expected_size,
            )?;
        }

        if written != expected_size {
            bail!(
                "artifact byte length mismatch: downloaded {written} bytes, expected {expected_size}"
            );
        }
        let actual_sha = hex_lower(&hasher.finalize());
        if actual_sha != expected_sha256 {
            bail!("artifact SHA-256 mismatch: expected {expected_sha256}, actual {actual_sha}");
        }
        out.sync_all().context("fsync downloaded artifact")?;
        Ok(())
    }

    /// Non-Unix stub for artifact download.
    #[cfg(not(unix))]
    pub fn download_artifact_verified(
        &self,
        _request_id: &str,
        _expected_sha256: &str,
        _expected_size: u64,
        _dest_file: &Path,
        _timeout: Duration,
    ) -> Result<()> {
        bail!("Unix domain sockets are unsupported on this platform")
    }

    #[cfg(unix)]
    fn connect_verified(
        &self,
        deadline: Instant,
        budget: Duration,
    ) -> std::result::Result<std::os::unix::net::UnixStream, BrokerError> {
        let budget_ms = u64::try_from(budget.as_millis()).unwrap_or(u64::MAX);
        if Instant::now() >= deadline {
            return Err(BrokerError::BudgetExceeded {
                elapsed_ms: budget_ms,
                budget_ms,
            });
        }
        let sock_path = validate_runtime_socket(&self.runtime_dir, &self.socket_rel, self.policy)
            .map_err(|e| BrokerError::Unavailable(e.to_string()))?;
        let stream = connect_unix_with_deadline(&sock_path, deadline).map_err(|e| {
            if matches!(
                e.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) {
                BrokerError::BudgetExceeded {
                    elapsed_ms: budget_ms,
                    budget_ms,
                }
            } else {
                BrokerError::Unavailable(format!("connect {}: {e}", sock_path.display()))
            }
        })?;
        crate::offload::descriptor::verify_peer_uid(&stream, self.policy.expected_runtime_uid)
            .map_err(|e| BrokerError::Unavailable(e.to_string()))?;
        Ok(stream)
    }

    #[cfg(unix)]
    #[allow(
        clippy::too_many_arguments,
        reason = "Low-level UDS HTTP helper takes explicit method, path, headers, payload, and timeout bounds."
    )]
    fn request_bytes(
        &self,
        method: &str,
        path: &str,
        extra_headers: &[(&str, &str)],
        body: &[u8],
        deadline: Instant,
        budget_ms: u64,
        ambiguous_after_send: bool,
    ) -> std::result::Result<HttpResponse, BrokerError> {
        let start = Instant::now();
        let mut stream = self.connect_verified(deadline, Duration::from_millis(budget_ms))?;

        let mut head = String::with_capacity(256);
        let _ = write!(
            head,
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        for (k, v) in extra_headers {
            let _ = write!(head, "{k}: {v}\r\n");
        }
        head.push_str("\r\n");

        let rem = remaining_or_timeout(deadline, start, budget_ms)?;
        stream
            .set_write_timeout(Some(rem))
            .map_err(|e| BrokerError::Unavailable(e.to_string()))?;
        stream
            .write_all(head.as_bytes())
            .map_err(|e| map_io_error(&e, start, budget_ms, false))?;
        if !body.is_empty() {
            let rem = remaining_or_timeout(deadline, start, budget_ms)?;
            stream
                .set_write_timeout(Some(rem))
                .map_err(|e| BrokerError::Unavailable(e.to_string()))?;
            stream
                .write_all(body)
                .map_err(|e| map_io_error(&e, start, budget_ms, ambiguous_after_send))?;
        }
        let _ = stream.flush();

        let (resp_head, leftover) =
            read_http_head(&mut stream, Some(deadline), budget_ms, ambiguous_after_send)?;
        let resp_body = read_remaining_body(
            &mut stream,
            leftover,
            &resp_head,
            Some(deadline),
            budget_ms,
            ambiguous_after_send,
        )?;

        Ok(HttpResponse {
            status: resp_head.status,
            body: resp_body,
        })
    }

    #[cfg(not(unix))]
    #[allow(
        clippy::too_many_arguments,
        reason = "Non-Unix stub matches the Unix request_bytes signature."
    )]
    fn request_bytes(
        &self,
        _method: &str,
        _path: &str,
        _extra_headers: &[(&str, &str)],
        _body: &[u8],
        _deadline: Instant,
        _budget_ms: u64,
        _ambiguous_after_send: bool,
    ) -> std::result::Result<HttpResponse, BrokerError> {
        Err(BrokerError::Unavailable(
            "Unix domain sockets are unsupported on this platform".to_string(),
        ))
    }
}

struct HttpResponse {
    status: u16,
    body: Vec<u8>,
}

struct HttpHead {
    status: u16,
    content_length: Option<u64>,
    chunked: bool,
}

fn remaining_or_timeout(
    deadline: Instant,
    start: Instant,
    budget_ms: u64,
) -> std::result::Result<Duration, BrokerError> {
    let now = Instant::now();
    if now >= deadline {
        return Err(BrokerError::BudgetExceeded {
            elapsed_ms: u64::try_from(now.saturating_duration_since(start).as_millis())
                .unwrap_or(budget_ms),
            budget_ms,
        });
    }
    Ok(deadline.saturating_duration_since(now))
}

fn map_io_error(
    err: &std::io::Error,
    start: Instant,
    budget_ms: u64,
    ambiguous_after_send: bool,
) -> BrokerError {
    if ambiguous_after_send {
        return BrokerError::AmbiguousStart(err.to_string());
    }
    if matches!(
        err.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    ) {
        return BrokerError::BudgetExceeded {
            elapsed_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(budget_ms),
            budget_ms,
        };
    }
    BrokerError::Unavailable(err.to_string())
}

#[cfg(unix)]
fn refresh_stream_read_timeout(
    stream: &std::os::unix::net::UnixStream,
    deadline: Option<Instant>,
    budget_ms: u64,
    ambiguous_after_send: bool,
) -> std::result::Result<(), BrokerError> {
    if let Some(dl) = deadline {
        let now = Instant::now();
        if now >= dl {
            return Err(if ambiguous_after_send {
                BrokerError::AmbiguousStart(
                    "timed out waiting for start acknowledgement".to_string(),
                )
            } else {
                BrokerError::BudgetExceeded {
                    elapsed_ms: budget_ms,
                    budget_ms,
                }
            });
        }
        let rem = dl.saturating_duration_since(now);
        stream
            .set_read_timeout(Some(rem))
            .map_err(|e| BrokerError::Unavailable(e.to_string()))?;
    }
    Ok(())
}

#[cfg(unix)]
const STREAM_CANCEL_POLL_SLICE: Duration = Duration::from_millis(100);

fn is_cancelled(cancel_flag: Option<&AtomicBool>) -> bool {
    cancel_flag.is_some_and(|flag| flag.load(Ordering::SeqCst))
}

#[cfg(unix)]
struct CancellableUnixReader<'a> {
    stream: std::os::unix::net::UnixStream,
    idle_timeout: Duration,
    last_activity: Instant,
    cancel_flag: Option<&'a AtomicBool>,
}

#[cfg(unix)]
impl<'a> CancellableUnixReader<'a> {
    fn new(
        stream: std::os::unix::net::UnixStream,
        idle_timeout: Duration,
        cancel_flag: Option<&'a AtomicBool>,
    ) -> Self {
        Self {
            stream,
            idle_timeout,
            last_activity: Instant::now(),
            cancel_flag,
        }
    }
}

#[cfg(unix)]
impl Read for CancellableUnixReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if is_cancelled(self.cancel_flag) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionAborted,
                    "cancelled by signal",
                ));
            }
            let elapsed = self.last_activity.elapsed();
            if elapsed >= self.idle_timeout {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "event stream idle timeout exceeded",
                ));
            }
            let rem = self.idle_timeout.saturating_sub(elapsed);
            let slice = if self.cancel_flag.is_some() {
                rem.min(STREAM_CANCEL_POLL_SLICE)
            } else {
                rem
            };
            self.stream.set_read_timeout(Some(slice))?;
            match self.stream.read(buf) {
                Ok(n) => {
                    if n > 0 {
                        self.last_activity = Instant::now();
                    }
                    return Ok(n);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    if is_cancelled(self.cancel_flag) {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::ConnectionAborted,
                            "cancelled by signal",
                        ));
                    }
                    if self.last_activity.elapsed() >= self.idle_timeout {
                        return Err(e);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                    if is_cancelled(self.cancel_flag) {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::ConnectionAborted,
                            "cancelled by signal",
                        ));
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }
}

/// Read HTTP/1.1 response headers with strict absolute deadline enforcement on EVERY
/// raw `read()` call so slow-loris 1-byte tricklers can never outlive `deadline`.
/// Returns `(HttpHead, leftover_body_bytes)`.
#[cfg(unix)]
fn read_http_head(
    stream: &mut std::os::unix::net::UnixStream,
    deadline: Option<Instant>,
    budget_ms: u64,
    ambiguous_after_send: bool,
) -> std::result::Result<(HttpHead, Vec<u8>), BrokerError> {
    read_http_head_cancellable(stream, deadline, budget_ms, ambiguous_after_send, None)
}

#[cfg(unix)]
fn read_http_head_cancellable(
    stream: &mut std::os::unix::net::UnixStream,
    deadline: Option<Instant>,
    budget_ms: u64,
    ambiguous_after_send: bool,
    cancel_flag: Option<&AtomicBool>,
) -> std::result::Result<(HttpHead, Vec<u8>), BrokerError> {
    const MAX_HEADER_BYTES: usize = 64 * 1024;
    let start = Instant::now();
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];

    let header_end = loop {
        if is_cancelled(cancel_flag) {
            return Err(BrokerError::Cancelled);
        }
        if let Some(dl) = deadline {
            let now = Instant::now();
            if now >= dl {
                return Err(if ambiguous_after_send {
                    BrokerError::AmbiguousStart(
                        "timed out waiting for start acknowledgement".to_string(),
                    )
                } else {
                    BrokerError::BudgetExceeded {
                        elapsed_ms: budget_ms,
                        budget_ms,
                    }
                });
            }
            let rem = dl.saturating_duration_since(now);
            let slice = if cancel_flag.is_some() {
                rem.min(STREAM_CANCEL_POLL_SLICE)
            } else {
                rem
            };
            stream
                .set_read_timeout(Some(slice))
                .map_err(|e| BrokerError::Unavailable(e.to_string()))?;
        }
        let n = match stream.read(&mut chunk) {
            Ok(n) => n,
            Err(e)
                if cancel_flag.is_some()
                    && matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                    ) =>
            {
                if is_cancelled(cancel_flag) {
                    return Err(BrokerError::Cancelled);
                }
                if let Some(dl) = deadline
                    && Instant::now() >= dl
                {
                    return Err(map_io_error(&e, start, budget_ms, ambiguous_after_send));
                }
                continue;
            }
            Err(e) => return Err(map_io_error(&e, start, budget_ms, ambiguous_after_send)),
        };
        if n == 0 {
            return Err(if ambiguous_after_send {
                BrokerError::AmbiguousStart("connection closed before HTTP response".to_string())
            } else {
                BrokerError::Unavailable("connection closed before HTTP response".to_string())
            });
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(end) = find_header_end(&buf) {
            break end;
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err(BrokerError::Protocol(
                "HTTP response headers exceed 64 KiB".to_string(),
            ));
        }
        if let Some(dl) = deadline
            && Instant::now() >= dl
        {
            return Err(if ambiguous_after_send {
                BrokerError::AmbiguousStart(
                    "timed out waiting for start response headers".to_string(),
                )
            } else {
                BrokerError::BudgetExceeded {
                    elapsed_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(budget_ms),
                    budget_ms,
                }
            });
        }
    };

    let head_slice = &buf[..header_end];
    let leftover = buf[header_end..].to_vec();

    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut parsed = httparse::Response::new(&mut headers);
    match parsed.parse(head_slice) {
        Ok(httparse::Status::Complete(_)) => {}
        Ok(httparse::Status::Partial) => {
            return Err(BrokerError::Protocol(
                "incomplete HTTP response headers".to_string(),
            ));
        }
        Err(e) => {
            return Err(BrokerError::Protocol(format!(
                "malformed HTTP response headers: {e}"
            )));
        }
    }
    let status = parsed
        .code
        .ok_or_else(|| BrokerError::Protocol("missing HTTP status code".to_string()))?;

    let mut content_length = None;
    let mut chunked = false;
    for h in parsed.headers {
        if h.name.eq_ignore_ascii_case("content-length") {
            let val = std::str::from_utf8(h.value)
                .map_err(|_| BrokerError::Protocol("non-UTF-8 Content-Length".to_string()))?
                .trim();
            content_length =
                Some(val.parse::<u64>().map_err(|_| {
                    BrokerError::Protocol(format!("invalid Content-Length `{val}`"))
                })?);
        } else if h.name.eq_ignore_ascii_case("transfer-encoding") {
            let val = std::str::from_utf8(h.value).unwrap_or("");
            if val
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("chunked"))
            {
                chunked = true;
            }
        }
    }

    Ok((
        HttpHead {
            status,
            content_length,
            chunked,
        },
        leftover,
    ))
}

#[cfg(unix)]
fn find_header_end(buf: &[u8]) -> Option<usize> {
    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
        return Some(pos + 4);
    }
    if let Some(pos) = buf.windows(2).position(|w| w == b"\n\n") {
        return Some(pos + 2);
    }
    None
}

#[cfg(unix)]
fn read_remaining_body(
    stream: &mut std::os::unix::net::UnixStream,
    leftover: Vec<u8>,
    head: &HttpHead,
    deadline: Option<Instant>,
    budget_ms: u64,
    ambiguous_after_send: bool,
) -> std::result::Result<Vec<u8>, BrokerError> {
    const MAX_JSON_BODY: usize = 32 * 1024 * 1024;
    let start = Instant::now();

    if head.chunked {
        let mut out = Vec::new();
        let deadline_stream = DeadlineUnixReader {
            stream,
            deadline,
            budget_ms,
            ambiguous_after_send,
        };
        let mut chained = BufReader::new(Cursor::new(leftover).chain(deadline_stream));
        let mut chunk_reader = ChunkedReader::new(&mut chained);
        let mut buf = [0u8; 8192];
        loop {
            let n = chunk_reader
                .read(&mut buf)
                .map_err(|e| map_io_error(&e, start, budget_ms, ambiguous_after_send))?;
            if n == 0 {
                break;
            }
            if out.len().saturating_add(n) > MAX_JSON_BODY {
                return Err(BrokerError::Protocol(
                    "HTTP response body exceeds 32 MiB ceiling".to_string(),
                ));
            }
            out.extend_from_slice(&buf[..n]);
        }
        return Ok(out);
    }

    if let Some(len) = head.content_length {
        let alloc = usize::try_from(len)
            .map_err(|_| BrokerError::Protocol("Content-Length exceeds usize".to_string()))?;
        if alloc > MAX_JSON_BODY {
            return Err(BrokerError::Protocol(format!(
                "Content-Length {alloc} exceeds 32 MiB ceiling"
            )));
        }
        let mut out = Vec::with_capacity(alloc);
        let take_left = leftover.len().min(alloc);
        out.extend_from_slice(&leftover[..take_left]);
        let mut tmp = [0u8; 8192];
        while out.len() < alloc {
            refresh_stream_read_timeout(stream, deadline, budget_ms, ambiguous_after_send)?;
            let want = (alloc - out.len()).min(tmp.len());
            let n = stream
                .read(&mut tmp[..want])
                .map_err(|e| map_io_error(&e, start, budget_ms, ambiguous_after_send))?;
            if n == 0 {
                return Err(if ambiguous_after_send {
                    BrokerError::AmbiguousStart("truncated HTTP response body".to_string())
                } else {
                    BrokerError::Unavailable("truncated HTTP response body".to_string())
                });
            }
            out.extend_from_slice(&tmp[..n]);
        }
        return Ok(out);
    }

    let mut out = leftover;
    let mut buf = [0u8; 8192];
    loop {
        refresh_stream_read_timeout(stream, deadline, budget_ms, ambiguous_after_send)?;
        let n = stream
            .read(&mut buf)
            .map_err(|e| map_io_error(&e, start, budget_ms, ambiguous_after_send))?;
        if n == 0 {
            break;
        }
        if out.len().saturating_add(n) > MAX_JSON_BODY {
            return Err(BrokerError::Protocol(
                "HTTP response body exceeds 32 MiB ceiling".to_string(),
            ));
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

#[cfg(unix)]
fn read_chained_body<R: BufRead>(reader: &mut R, head: &HttpHead) -> Vec<u8> {
    const MAX_ERROR_BODY: u64 = 1024 * 1024;
    let limit = MAX_ERROR_BODY;
    let mut out = Vec::new();
    if head.chunked {
        let chunk_reader = ChunkedReader::new(reader);
        let _ = chunk_reader.take(limit).read_to_end(&mut out);
    } else if let Some(len) = head.content_length {
        let _ = reader.take(len.min(limit)).read_to_end(&mut out);
    } else {
        let _ = reader.take(limit).read_to_end(&mut out);
    }
    out
}

#[cfg(unix)]
struct DeadlineUnixReader<'a> {
    stream: &'a mut std::os::unix::net::UnixStream,
    deadline: Option<Instant>,
    budget_ms: u64,
    ambiguous_after_send: bool,
}

#[cfg(unix)]
impl Read for DeadlineUnixReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if let Some(dl) = self.deadline {
            let now = Instant::now();
            if now >= dl {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    if self.ambiguous_after_send {
                        "start acknowledgement deadline exceeded"
                    } else {
                        "monotonic probe budget exceeded"
                    },
                ));
            }
            let rem = dl.saturating_duration_since(now);
            let _ = self.budget_ms;
            self.stream.set_read_timeout(Some(rem))?;
        }
        self.stream.read(buf)
    }
}

fn decode_json_response<T: DeserializeOwned>(
    resp: &HttpResponse,
    expected_statuses: &[u16],
) -> std::result::Result<T, BrokerError> {
    if !expected_statuses.contains(&resp.status) {
        return Err(map_http_error(resp.status, &resp.body));
    }
    serde_json::from_slice(&resp.body).map_err(|e| {
        BrokerError::Protocol(format!(
            "failed to decode JSON response (HTTP {}): {e}",
            resp.status
        ))
    })
}

fn extract_error_reason(status: u16, body: &[u8]) -> String {
    serde_json::from_slice::<ErrorResponse>(body)
        .ok()
        .and_then(|e| {
            e.reason
                .filter(|r| !r.is_empty())
                .or_else(|| (!e.error.is_empty()).then_some(e.error))
                .or_else(|| (!e.code.is_empty()).then_some(e.code))
        })
        .unwrap_or_else(|| {
            let text = String::from_utf8_lossy(body).trim().to_string();
            if text.is_empty() {
                format!("HTTP {status}")
            } else {
                text
            }
        })
}

fn map_http_error(status: u16, body: &[u8]) -> BrokerError {
    let reason = extract_error_reason(status, body);
    match status {
        403 => BrokerError::Denied { status, reason },
        409 => BrokerError::Conflict { reason },
        429 => BrokerError::Saturated { reason },
        503 => BrokerError::ServiceUnavailable { reason },
        _ => BrokerError::Protocol(format!("HTTP {status}: {reason}")),
    }
}

#[cfg(unix)]
fn consume_ndjson_lines<R, F>(
    reader: &mut R,
    last_seq: &mut u64,
    cancel_flag: Option<&AtomicBool>,
    on_event: &mut F,
) -> std::result::Result<(), BrokerError>
where
    R: BufRead,
    F: FnMut(EventRecord) -> Result<()>,
{
    let mut line = String::new();
    loop {
        if is_cancelled(cancel_flag) {
            return Err(BrokerError::Cancelled);
        }
        line.clear();
        let n = match reader.read_line(&mut line) {
            Ok(n) => n,
            Err(e) if is_cancelled(cancel_flag) => {
                let _ = e;
                return Err(BrokerError::Cancelled);
            }
            Err(e) => {
                return Err(BrokerError::Unavailable(format!("read event stream: {e}")));
            }
        };
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let ev: EventRecord = serde_json::from_str(trimmed)
            .map_err(|e| BrokerError::Protocol(format!("malformed NDJSON event: {e}")))?;
        if ev.seq > *last_seq {
            *last_seq = ev.seq;
        }
        on_event(ev).map_err(|e| BrokerError::Protocol(e.to_string()))?;
        if is_cancelled(cancel_flag) {
            return Err(BrokerError::Cancelled);
        }
    }
    Ok(())
}

#[cfg(unix)]
fn copy_verified_stream<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    hasher: &mut Sha256,
    written: &mut u64,
    max_size: u64,
) -> Result<()> {
    let mut buf = vec![0u8; 32 * 1024].into_boxed_slice();
    loop {
        let n = reader.read(&mut buf).context("read artifact stream")?;
        if n == 0 {
            break;
        }
        let next = written.saturating_add(n as u64);
        if next > max_size {
            bail!("artifact stream exceeded declared size {max_size} bytes (received >= {next})");
        }
        hasher.update(&buf[..n]);
        writer
            .write_all(&buf[..n])
            .context("write artifact staging file")?;
        *written = next;
    }
    Ok(())
}

/// Minimal HTTP/1.1 `Transfer-Encoding: chunked` streaming decoder.
#[cfg(unix)]
struct ChunkedReader<'a, R: BufRead> {
    inner: &'a mut R,
    remaining_in_chunk: usize,
    done: bool,
}

#[cfg(unix)]
impl<'a, R: BufRead> ChunkedReader<'a, R> {
    fn new(inner: &'a mut R) -> Self {
        Self {
            inner,
            remaining_in_chunk: 0,
            done: false,
        }
    }

    fn read_chunk_size(&mut self) -> std::io::Result<usize> {
        let mut line = String::new();
        let n = self.inner.read_line(&mut line)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "unexpected EOF reading chunk size",
            ));
        }
        let hex_part = line.split(';').next().unwrap_or("").trim();
        usize::from_str_radix(hex_part, 16).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid chunk size `{hex_part}`: {e}"),
            )
        })
    }

    fn consume_crlf(&mut self) -> std::io::Result<()> {
        let mut line = String::new();
        let _ = self.inner.read_line(&mut line)?;
        Ok(())
    }
}

#[cfg(unix)]
impl<R: BufRead> Read for ChunkedReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.done || buf.is_empty() {
            return Ok(0);
        }
        if self.remaining_in_chunk == 0 {
            let size = self.read_chunk_size()?;
            if size == 0 {
                loop {
                    let mut trailer = String::new();
                    let n = self.inner.read_line(&mut trailer)?;
                    if n == 0 || trailer == "\r\n" || trailer == "\n" {
                        break;
                    }
                }
                self.done = true;
                return Ok(0);
            }
            self.remaining_in_chunk = size;
        }
        let to_read = buf.len().min(self.remaining_in_chunk);
        let n = self.inner.read(&mut buf[..to_read])?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "unexpected EOF inside HTTP chunk",
            ));
        }
        self.remaining_in_chunk -= n;
        if self.remaining_in_chunk == 0 {
            self.consume_crlf()?;
        }
        Ok(n)
    }
}
