//! Workspace, broker and Cargo fixtures shared by the offload integration tests.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use harbor_rs::offload::artifacts::{Ed25519ArtifactSignatureVerifier, NixStoreRequisiteVerifier};
use harbor_rs::offload::wire::{HostOffloadDescriptor, OffloadLane};
use ring::signature::{Ed25519KeyPair, KeyPair};
use tempfile::tempdir;

pub(super) struct AllowAllNixVerifier;

impl NixStoreRequisiteVerifier for AllowAllNixVerifier {
    fn verify_store_path(&self, _store_root: &str) -> anyhow::Result<()> {
        Ok(())
    }

    fn verify_interpreter_file(&self, _interp_path: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

pub(super) fn test_ed25519_signer(
    key_id: &str,
) -> (Ed25519KeyPair, Ed25519ArtifactSignatureVerifier) {
    let seed = [0x42u8; 32];
    let kp = Ed25519KeyPair::from_seed_unchecked(&seed).expect("deterministic test Ed25519 key");
    let verifier = Ed25519ArtifactSignatureVerifier::from_keys(BTreeMap::from([(
        key_id.to_string(),
        kp.public_key().as_ref().to_vec(),
    )]));
    (kp, verifier)
}

pub(super) fn write_cargo_project(dir: &Path) {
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

pub(super) fn write_descriptor_file(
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

pub(super) fn prepare_runtime_dir() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let rt = tempdir().unwrap();
    let canix_dir = rt.path().join("canix");
    fs::create_dir_all(&canix_dir).unwrap();
    fs::set_permissions(&canix_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let sock_path = canix_dir.join("offload.sock");
    (rt, canix_dir, sock_path)
}

// Launch an existing executable, not a freshly written shebang script. As
// with the nextest fixture, sh reads the subcommand as a file in the cwd.
pub(super) fn check_shell(cwd: &Path) -> PathBuf {
    fs::write(cwd.join("check"), "echo \"$@\" >> cargo-ran\n").unwrap();
    PathBuf::from("/bin/sh")
}

type MockHttpRequest = (String, String, BTreeMap<String, String>, Vec<u8>);

// Bound fixture waits even if preflight rejects the request before connecting.
pub(super) fn accept_broker(listener: &UnixListener) -> UnixStream {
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
pub(super) fn read_mock_http_request(stream: &mut UnixStream) -> Option<MockHttpRequest> {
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

pub(super) fn write_mock_http_response(
    stream: &mut UnixStream,
    status: u16,
    content_type: &str,
    body: &[u8],
) {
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
