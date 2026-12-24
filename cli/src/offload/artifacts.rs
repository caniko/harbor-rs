//! Verified local artifact download, cryptographic Ed25519 attestation, ELF ABI &
//! `/nix/store/*` requisite inspection (`PT_INTERP`, `DT_RUNPATH`, `DT_RPATH`, `DT_NEEDED`),
//! outside-workspace atomic cache installation, and local `cargo run` execution (§4.2).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::Engine;
use goblin::elf::Elf;
use goblin::elf::header::{EM_AARCH64, EM_X86_64};
use ring::signature::{ED25519, UnparsedPublicKey};

use crate::offload::client::BrokerClient;
use crate::offload::descriptor::current_effective_uid;
use crate::offload::wire::{
    ArtifactDescriptor, OffloadOperation, RequestState, TerminalResult, sha256_hex,
    validate_sha256_hex,
};

/// Default timeout for downloading one remote artifact.
pub const ARTIFACT_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);

/// Canonical root-owned host directory containing trusted Ed25519 artifact attestation
/// public keys (`<key-id>.pub`, base64-encoded 32-byte raw Ed25519 public key).
pub const DEFAULT_ARTIFACT_TRUST_KEYS_DIR: &str = "/etc/canix/k8s-offload-keys";

/// Local host runtime characteristics used to verify downloaded ELF executables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostRuntimeSpec {
    pub system: String,
    pub arch: String,
    pub cpu_features: BTreeSet<String>,
    pub expected_owner: Option<String>,
    pub require_signature: bool,
}

impl HostRuntimeSpec {
    /// Production fail-closed runtime spec requiring authenticated owner binding AND
    /// cryptographic Ed25519 artifact signature verification.
    #[must_use]
    pub fn detect_production() -> Self {
        let mut spec = Self::detect_local();
        spec.expected_owner = Some(current_local_owner());
        spec.require_signature = true;
        spec
    }

    /// Detect the current machine's system, architecture, and CPU features (`/proc/cpuinfo` on Linux).
    #[must_use]
    pub fn detect_local() -> Self {
        let arch = std::env::consts::ARCH.to_string();
        let os = match std::env::consts::OS {
            "macos" => "darwin",
            other => other,
        };
        Self {
            system: format!("{arch}-{os}"),
            arch,
            cpu_features: detect_local_cpu_features(),
            expected_owner: Some(current_local_owner()),
            require_signature: true,
        }
    }
}

/// Derive the expected local owner identity for artifact owner attestation.
#[must_use]
pub fn current_local_owner() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("uid:{}", current_effective_uid()))
}

/// Cryptographic signature verifier for remote build artifacts.
pub trait ArtifactSignatureVerifier {
    /// Verify `descriptor.signature` over the canonical attestation payload.
    fn verify_artifact_signature(
        &self,
        manifest_digest: &str,
        terminal: &TerminalResult,
        descriptor: &ArtifactDescriptor,
    ) -> Result<()>;
}

/// Canonical signing payload binding source digest, worker attestation, owner,
/// artifact digest/size, system, CPU requirements, interpreter and Nix closure.
#[must_use]
pub fn canonical_artifact_signing_payload(
    manifest_digest: &str,
    terminal: &TerminalResult,
    descriptor: &ArtifactDescriptor,
) -> Vec<u8> {
    let mut reqs: Vec<_> = descriptor.nix_store_requisites.iter().collect();
    reqs.sort_unstable();
    let payload = serde_json::json!({
        "arch": descriptor.arch,
        "elfInterp": descriptor.elf_interp,
        "manifestDigest": manifest_digest,
        "name": descriptor.name,
        "nixStoreRequisites": reqs,
        "owner": descriptor.owner,
        "podUid": terminal.pod_uid,
        "relPath": descriptor.rel_path,
        "requiredCpuFeatures": descriptor.required_cpu_features,
        "schema": "canix-artifact-attestation-v1",
        "sha256": descriptor.sha256,
        "size": descriptor.size,
        "system": descriptor.system,
        "toolchainDigest": terminal.toolchain_digest,
        "workerDigest": terminal.worker_digest,
    });
    payload.to_string().into_bytes()
}

/// Ed25519 signature verifier checking `<key_id>:<base64url-or-base64-sig>` against
/// trusted 32-byte raw Ed25519 public keys. Fails closed if no trusted key matches.
#[derive(Debug, Default, Clone)]
pub struct Ed25519ArtifactSignatureVerifier {
    trusted_keys: BTreeMap<String, Vec<u8>>,
}

impl Ed25519ArtifactSignatureVerifier {
    /// Construct a verifier from an explicit map of `key_id -> raw 32-byte Ed25519 public key`.
    #[must_use]
    pub fn from_keys(trusted_keys: BTreeMap<String, Vec<u8>>) -> Self {
        Self { trusted_keys }
    }

    /// Load root-owned `0644` `<key_id>.pub` Ed25519 public keys from `/etc/canix/k8s-offload-keys`.
    /// Missing or empty directory produces an empty verifier that fails closed on every artifact.
    #[must_use]
    pub fn from_production_dir() -> Self {
        Self::load_from_dir(Path::new(DEFAULT_ARTIFACT_TRUST_KEYS_DIR), true)
    }

    /// Load `<key_id>.pub` keys from `dir` (enforcing root ownership when `require_root` is true).
    #[must_use]
    pub fn load_from_dir(dir: &Path, require_root: bool) -> Self {
        let mut trusted_keys = BTreeMap::new();
        let Ok(read_dir) = fs::read_dir(dir) else {
            return Self { trusted_keys };
        };
        for entry in read_dir.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("pub") {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                continue;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if require_root && meta.uid() != 0 {
                    continue;
                }
                if (meta.mode() & 0o022) != 0 {
                    continue;
                }
            }
            #[cfg(not(unix))]
            let _ = require_root;

            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            if let Ok(key_bytes) = decode_b64_any(text.trim())
                && key_bytes.len() == 32
            {
                trusted_keys.insert(stem.to_string(), key_bytes);
            }
        }
        Self { trusted_keys }
    }
}

impl ArtifactSignatureVerifier for Ed25519ArtifactSignatureVerifier {
    fn verify_artifact_signature(
        &self,
        manifest_digest: &str,
        terminal: &TerminalResult,
        descriptor: &ArtifactDescriptor,
    ) -> Result<()> {
        let raw_sig = descriptor
            .signature
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .with_context(|| {
                format!(
                    "refusing unsigned artifact `{}` (Ed25519 attestation signature required)",
                    descriptor.name
                )
            })?;
        let (key_id, sig_b64) = raw_sig.split_once(':').with_context(|| {
            format!(
                "refusing malformed artifact signature on `{}` (expected `<key-id>:<base64-ed25519>`)",
                descriptor.name
            )
        })?;
        let pubkey = self.trusted_keys.get(key_id).with_context(|| {
            format!(
                "refusing artifact `{}` signed by untrusted/unknown key `{key_id}`",
                descriptor.name
            )
        })?;
        let sig_bytes = decode_b64_any(sig_b64).with_context(|| {
            format!(
                "refusing artifact `{}` with invalid base64 signature",
                descriptor.name
            )
        })?;
        let message = canonical_artifact_signing_payload(manifest_digest, terminal, descriptor);
        UnparsedPublicKey::new(&ED25519, pubkey)
            .verify(&message, &sig_bytes)
            .map_err(|_| {
                anyhow::anyhow!(
                    "refusing artifact `{}`: Ed25519 signature verification failed for key `{key_id}`",
                    descriptor.name
                )
            })?;
        Ok(())
    }
}

fn decode_b64_any(input: &str) -> Result<Vec<u8>> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(input)
        .or_else(|_| base64::engine::general_purpose::STANDARD.decode(input))
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(input))
        .context("invalid base64 encoding")
}

/// Verification interface for `/nix/store/*` runtime dependencies referenced by an artifact.
pub trait NixStoreRequisiteVerifier {
    /// Verify that `store_root` (e.g. `/nix/store/<hash>-<name>`) exists locally and is
    /// cryptographically trusted/signed.
    fn verify_store_path(&self, store_root: &str) -> Result<()>;

    /// Verify that the exact ELF interpreter binary file (e.g. `/nix/store/.../lib/ld-linux-x86-64.so.2`)
    /// actually exists on the local host (preventing a nonexistent interpreter beneath an existing root).
    fn verify_interpreter_file(&self, interp_path: &str) -> Result<()> {
        if !Path::new(interp_path).is_file() {
            bail!(
                "refusing artifact: ELF PT_INTERP `{interp_path}` does not exist as a file on local host"
            );
        }
        Ok(())
    }
}

/// Production verifier requiring every `/nix/store/*` runtime path to exist locally
/// AND pass cryptographic `nix store verify` trust verification against host trusted keys.
#[derive(Debug, Default, Clone, Copy)]
pub struct LocalNixStoreVerifier {
    /// Require cryptographic `nix store verify` signature/trust validation.
    pub require_nix_signature: bool,
}

impl NixStoreRequisiteVerifier for LocalNixStoreVerifier {
    fn verify_store_path(&self, store_root: &str) -> Result<()> {
        validate_nix_store_path_syntax(store_root)?;
        let p = Path::new(store_root);
        if !p.exists() {
            bail!(
                "missing local /nix/store runtime requisite `{store_root}` (local rebuild or signed fetch required)"
            );
        }
        if self.require_nix_signature {
            // `nix store verify` cryptographically validates the store path NAR hash and
            // Ed25519 signature against `/etc/nix/nix.conf` `trusted-public-keys`!
            let out = Command::new("nix")
                .args(["store", "verify", store_root])
                .output()
                .with_context(|| format!("invoke `nix store verify {store_root}`"))?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                bail!(
                    "refusing unverified/unsigned /nix/store runtime requisite `{store_root}`: {}",
                    stderr.trim()
                );
            }
        }
        Ok(())
    }
}

/// Result of inspecting an ELF binary's ABI, interpreter, `DT_RUNPATH`/`DT_RPATH`,
/// `DT_NEEDED`, and `/nix/store/*` runtime requisites.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElfInspection {
    pub machine: u16,
    pub is_64: bool,
    pub little_endian: bool,
    pub interpreter: Option<String>,
    pub runpaths: Vec<String>,
    pub rpaths: Vec<String>,
    pub needed: Vec<String>,
    pub nix_store_roots: BTreeSet<String>,
}

/// Installed, fully verified artifact on local disk strictly outside the workspace checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedArtifact {
    pub name: String,
    pub sha256: String,
    pub size: u64,
    pub installed_path: PathBuf,
    pub elf: Option<ElfInspection>,
}

/// Match a Cargo target selector pattern (`*`, `?`, or `[...]` character class,
/// or exact name when no glob metacharacters appear).
#[must_use]
pub fn matches_cargo_target_pattern(pattern: &str, candidate: &str) -> bool {
    if !pattern.contains(['*', '?', '[']) {
        return pattern == candidate;
    }
    let p: Vec<char> = pattern.chars().collect();
    let c: Vec<char> = candidate.chars().collect();
    glob_match_slice(&p, &c)
}

fn glob_match_slice(pat: &[char], text: &[char]) -> bool {
    let mut pat_idx = 0usize;
    let mut text_idx = 0usize;
    let mut star_pat_idx: Option<usize> = None;
    let mut star_text_idx = 0usize;
    while text_idx < text.len() {
        if pat_idx < pat.len() && pat[pat_idx] == '*' {
            star_pat_idx = Some(pat_idx);
            star_text_idx = text_idx;
            pat_idx += 1;
        } else if pat_idx < pat.len() && (pat[pat_idx] == '?' || pat[pat_idx] == text[text_idx]) {
            pat_idx += 1;
            text_idx += 1;
        } else if pat_idx < pat.len()
            && pat[pat_idx] == '['
            && let Some((matched, consumed)) = match_char_class(&pat[pat_idx + 1..], text[text_idx])
            && matched
        {
            pat_idx += 1 + consumed;
            text_idx += 1;
        } else if let Some(saved_pat) = star_pat_idx {
            pat_idx = saved_pat + 1;
            star_text_idx += 1;
            text_idx = star_text_idx;
        } else {
            return false;
        }
    }
    while pat_idx < pat.len() && pat[pat_idx] == '*' {
        pat_idx += 1;
    }
    pat_idx == pat.len()
}

fn match_char_class(rest: &[char], ch: char) -> Option<(bool, usize)> {
    let mut idx = 0usize;
    let negated = if matches!(rest.first(), Some('!' | '^')) {
        idx += 1;
        true
    } else {
        false
    };
    let mut matched = false;
    let start = idx;
    while idx < rest.len() {
        if rest[idx] == ']' && idx > start {
            return Some((if negated { !matched } else { matched }, idx + 1));
        }
        if idx + 2 < rest.len() && rest[idx + 1] == '-' && rest[idx + 2] != ']' {
            if ch >= rest[idx] && ch <= rest[idx + 2] {
                matched = true;
            }
            idx += 3;
        } else {
            if ch == rest[idx] {
                matched = true;
            }
            idx += 1;
        }
    }
    None
}

/// Select the exact artifact(s) permitted for `operation` and `requested_bins`.
///
/// For `cargo run`:
/// - When `--bin <NAME>` / `--example <NAME>` was requested, selects ONLY that exact name
///   (refusing missing or duplicate matches).
/// - When no `--bin` was specified, requires an unambiguous single artifact (refusing 0 or >1).
///
/// For `cargo build --fetch-artifacts`:
/// - Supports multiple `--bin` / `--example` selectors and Cargo glob patterns (`tool-*`).
/// - When no selector was specified, selects all returned executable artifacts.
pub fn select_artifacts_for_targets<'a>(
    operation: OffloadOperation,
    requested_bins: &[String],
    artifacts: &'a [ArtifactDescriptor],
) -> Result<Vec<&'a ArtifactDescriptor>> {
    match operation {
        OffloadOperation::CargoRun => {
            if let Some(target_name) = requested_bins.last() {
                let matches: Vec<&ArtifactDescriptor> = artifacts
                    .iter()
                    .filter(|a| a.name == *target_name)
                    .collect();
                match matches.len() {
                    1 => Ok(matches),
                    0 => bail!(
                        "remote `cargo run` did not return requested executable `{target_name}`"
                    ),
                    n => bail!(
                        "remote `cargo run` returned {n} ambiguous artifacts named `{target_name}`"
                    ),
                }
            } else {
                match artifacts.len() {
                    1 => Ok(vec![&artifacts[0]]),
                    0 => bail!("remote `cargo run` succeeded but returned zero executables"),
                    n => bail!(
                        "remote `cargo run` returned {n} executables without `--bin`; refusing ambiguous execution"
                    ),
                }
            }
        }
        OffloadOperation::CargoBuild => {
            if requested_bins.is_empty() {
                return Ok(artifacts.iter().collect());
            }
            for pattern in requested_bins {
                if !artifacts
                    .iter()
                    .any(|a| matches_cargo_target_pattern(pattern, &a.name))
                {
                    bail!(
                        "remote `cargo build --fetch-artifacts` did not return requested target `{pattern}`"
                    );
                }
            }
            Ok(artifacts
                .iter()
                .filter(|a| {
                    requested_bins
                        .iter()
                        .any(|pattern| matches_cargo_target_pattern(pattern, &a.name))
                })
                .collect())
        }
        _ => bail!(
            "artifact fetching is forbidden for operation `{}`",
            operation.as_str()
        ),
    }
}

/// Select the exact artifact(s) permitted for `operation` and an optional single `requested_bin`.
pub fn select_artifacts_for_operation<'a>(
    operation: OffloadOperation,
    requested_bin: Option<&str>,
    artifacts: &'a [ArtifactDescriptor],
) -> Result<Vec<&'a ArtifactDescriptor>> {
    let targets: Vec<String> = requested_bin.into_iter().map(ToString::to_string).collect();
    select_artifacts_for_targets(operation, &targets, artifacts)
}

/// Resolve the local artifact installation root (`$XDG_CACHE_HOME/harbor-rs/artifacts`).
pub fn default_artifact_cache_root() -> Result<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME")
        && !xdg.is_empty()
    {
        return Ok(PathBuf::from(xdg).join("harbor-rs").join("artifacts"));
    }
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .context("neither XDG_CACHE_HOME nor HOME is set")?;
    Ok(PathBuf::from(home)
        .join(".cache")
        .join("harbor-rs")
        .join("artifacts"))
}

/// Parse and extract ABI, `PT_INTERP`, `DT_RUNPATH`, `DT_RPATH`, `DT_NEEDED`, and all
/// `/nix/store/*` roots from an ELF binary.
pub fn inspect_elf_bytes(bytes: &[u8]) -> Result<ElfInspection> {
    let elf = Elf::parse(bytes).context("artifact is not a valid ELF binary")?;
    let interpreter = elf.interpreter.map(ToString::to_string);
    let runpaths: Vec<String> = elf.runpaths.iter().map(|s| (*s).to_string()).collect();
    let rpaths: Vec<String> = elf.rpaths.iter().map(|s| (*s).to_string()).collect();
    let needed: Vec<String> = elf.libraries.iter().map(|s| (*s).to_string()).collect();

    let mut nix_store_roots = BTreeSet::new();
    if let Some(interp) = &interpreter
        && let Some(root) = extract_nix_store_root(interp)?
    {
        nix_store_roots.insert(root);
    }
    for entry in runpaths.iter().chain(rpaths.iter()) {
        for segment in entry.split(':') {
            let trimmed = segment.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(root) = extract_nix_store_root(trimmed)? {
                nix_store_roots.insert(root);
            }
        }
    }
    // Also inspect absolute `/nix/store/...` paths appearing directly in `DT_NEEDED`!
    for lib in &needed {
        if let Some(root) = extract_nix_store_root(lib)? {
            nix_store_roots.insert(root);
        }
    }

    Ok(ElfInspection {
        machine: elf.header.e_machine,
        is_64: elf.is_64,
        little_endian: elf.little_endian,
        interpreter,
        runpaths,
        rpaths,
        needed,
        nix_store_roots,
    })
}

/// Verify artifact metadata, owner, cryptographic signature, binary digest/size, host ABI/CPU
/// features, ELF `PT_INTERP` (both store root AND exact interpreter file), `DT_RUNPATH`,
/// `DT_RPATH`, `DT_NEEDED`, and `/nix/store/*` runtime requisites, then install atomically
/// under `<cache_root>/<sha256>/<name>` strictly outside `workspace_root`.
#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "Artifact verification checks signature, digest, ELF ABI, CPU features, and Nix store closure in one cohesive pass."
)]
pub fn verify_and_install_artifact_bytes(
    expected_manifest_digest: &str,
    terminal: &TerminalResult,
    descriptor: &ArtifactDescriptor,
    bytes: &[u8],
    require_executable_elf: bool,
    host: &HostRuntimeSpec,
    sig_verifier: &dyn ArtifactSignatureVerifier,
    nix_verifier: &dyn NixStoreRequisiteVerifier,
    cache_root: &Path,
    workspace_root: &Path,
) -> Result<VerifiedArtifact> {
    // 0. Enforce outside-workspace cache containment BEFORE touching disk!
    validate_cache_root_outside_workspace(cache_root, workspace_root)?;

    // 1. Verify terminal status and source manifest binding.
    if terminal.state != RequestState::Succeeded || terminal.exit_code != 0 {
        bail!(
            "refusing artifact `{}` from non-succeeded execution (state={}, exit={})",
            descriptor.name,
            terminal.state.as_str(),
            terminal.exit_code
        );
    }
    if terminal.manifest_digest != expected_manifest_digest {
        bail!(
            "refusing artifact `{}`: source manifest digest mismatch (expected {}, got {})",
            descriptor.name,
            expected_manifest_digest,
            terminal.manifest_digest
        );
    }

    // 2. Verify owner, cryptographic Ed25519 signature, safe relative path, and forbid Cargo intermediates.
    if let Some(expected_owner) = &host.expected_owner {
        match &descriptor.owner {
            Some(actual_owner) if actual_owner == expected_owner => {}
            Some(actual_owner) => {
                bail!(
                    "refusing artifact `{}`: owner mismatch (expected `{expected_owner}`, got `{actual_owner}`)",
                    descriptor.name
                );
            }
            None => {
                bail!(
                    "refusing artifact `{}`: missing owner attestation (expected `{expected_owner}`)",
                    descriptor.name
                );
            }
        }
    }
    if host.require_signature {
        sig_verifier.verify_artifact_signature(expected_manifest_digest, terminal, descriptor)?;
    }
    validate_artifact_name_and_rel_path(&descriptor.name, &descriptor.rel_path)?;

    // 3. Verify declared system, arch, and required CPU features.
    if let Some(sys) = &descriptor.system
        && *sys != host.system
    {
        bail!(
            "refusing artifact `{}`: system mismatch (artifact `{sys}`, host `{}`)",
            descriptor.name,
            host.system
        );
    }
    if let Some(arch) = &descriptor.arch
        && *arch != host.arch
    {
        bail!(
            "refusing artifact `{}`: arch mismatch (artifact `{arch}`, host `{}`)",
            descriptor.name,
            host.arch
        );
    }
    for req_feat in &descriptor.required_cpu_features {
        if !host.cpu_features.contains(req_feat) {
            bail!(
                "refusing artifact `{}`: host lacks required CPU feature `{req_feat}`",
                descriptor.name
            );
        }
    }

    // 4. Verify exact byte size and SHA-256 digest.
    validate_sha256_hex("artifact.sha256", &descriptor.sha256)?;
    let actual_size = bytes.len() as u64;
    if actual_size != descriptor.size {
        bail!(
            "refusing artifact `{}`: size mismatch (expected {} bytes, got {actual_size})",
            descriptor.name,
            descriptor.size
        );
    }
    let actual_sha = sha256_hex(bytes);
    if actual_sha != descriptor.sha256 {
        bail!(
            "refusing artifact `{}`: SHA-256 digest mismatch (expected {}, got {actual_sha})",
            descriptor.name,
            descriptor.sha256
        );
    }

    // 5. Inspect ELF ABI, PT_INTERP, DT_RUNPATH, DT_RPATH, DT_NEEDED, and verify every /nix/store/* requisite.
    let is_elf = bytes.starts_with(b"\x7fELF");
    if require_executable_elf && !is_elf {
        bail!(
            "refusing to execute non-ELF artifact `{}` on Linux host",
            descriptor.name
        );
    }

    let elf_info = if is_elf {
        let info = inspect_elf_bytes(bytes)?;
        verify_elf_abi(&descriptor.name, &info, &host.arch)?;

        if let Some(declared_interp) = &descriptor.elf_interp {
            match &info.interpreter {
                Some(actual_interp) if actual_interp == declared_interp => {}
                other => {
                    bail!(
                        "refusing artifact `{}`: PT_INTERP mismatch (declared `{declared_interp}`, actual `{other:?}`)",
                        descriptor.name
                    );
                }
            }
        }
        if let Some(interp) = &info.interpreter {
            if interp.starts_with("/nix/store/") {
                let root =
                    extract_nix_store_root(interp)?.context("invalid /nix/store PT_INTERP path")?;
                nix_verifier.verify_store_path(&root)?;
            }
            // Verify the exact interpreter file exists locally (not only its parent store root!).
            nix_verifier.verify_interpreter_file(interp)?;
        }

        // Verify EVERY `/nix/store/*` path from PT_INTERP, DT_RUNPATH, DT_RPATH, DT_NEEDED, and metadata.
        let mut all_store_roots = info.nix_store_roots.clone();
        for declared in &descriptor.nix_store_requisites {
            let root = extract_nix_store_root(declared)?.with_context(|| {
                format!(
                    "artifact `{}` declared non-/nix/store requisite `{declared}`",
                    descriptor.name
                )
            })?;
            all_store_roots.insert(root);
        }
        for root in &all_store_roots {
            nix_verifier.verify_store_path(root)?;
        }

        Some(info)
    } else {
        for declared in &descriptor.nix_store_requisites {
            let root = extract_nix_store_root(declared)?.with_context(|| {
                format!(
                    "artifact `{}` declared non-/nix/store requisite `{declared}`",
                    descriptor.name
                )
            })?;
            nix_verifier.verify_store_path(&root)?;
        }
        None
    };

    // 6. Atomically install under `<cache_root>/<sha256>/<name>` strictly outside `workspace_root`.
    let installed_path = atomic_install_artifact(
        cache_root,
        workspace_root,
        &descriptor.sha256,
        &descriptor.name,
        bytes,
        is_elf,
    )?;

    Ok(VerifiedArtifact {
        name: descriptor.name.clone(),
        sha256: descriptor.sha256.clone(),
        size: descriptor.size,
        installed_path,
        elf: elf_info,
    })
}

/// Fetch ONLY the selected artifacts for `operation` / `requested_bin` from the broker,
/// verify every security & ABI invariant, and atomically install them strictly outside `workspace_root`.
#[allow(
    clippy::too_many_arguments,
    reason = "Artifact fetch threads the trust root, host runtime, and manifest metadata explicitly."
)]
pub fn fetch_and_install_artifacts(
    client: &BrokerClient,
    request_id: &str,
    expected_manifest_digest: &str,
    operation: OffloadOperation,
    requested_bins: &[String],
    terminal: &TerminalResult,
    host: &HostRuntimeSpec,
    sig_verifier: &dyn ArtifactSignatureVerifier,
    nix_verifier: &dyn NixStoreRequisiteVerifier,
    cache_root: &Path,
    workspace_root: &Path,
) -> Result<Vec<VerifiedArtifact>> {
    validate_cache_root_outside_workspace(cache_root, workspace_root)?;

    let selected = select_artifacts_for_targets(operation, requested_bins, &terminal.artifacts)?;
    if selected.is_empty() {
        return Ok(Vec::new());
    }

    let staging_dir = cache_root.join(".staging");
    ensure_real_dir_outside_workspace(&staging_dir, workspace_root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&staging_dir, fs::Permissions::from_mode(0o700));
    }

    let require_executable_elf = operation == OffloadOperation::CargoRun;
    let mut installed = Vec::with_capacity(selected.len());
    for desc in selected {
        validate_sha256_hex("artifact.sha256", &desc.sha256)?;
        let tmp_name = format!("dl-{}-{}.tmp", desc.sha256, uuid::Uuid::new_v4());
        let tmp_path = staging_dir.join(tmp_name);
        let dl_res = client.download_artifact_verified(
            request_id,
            &desc.sha256,
            desc.size,
            &tmp_path,
            ARTIFACT_DOWNLOAD_TIMEOUT,
        );
        if let Err(e) = dl_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(e);
        }
        let bytes = fs::read(&tmp_path)
            .with_context(|| format!("read downloaded artifact `{}`", tmp_path.display()));
        let _ = fs::remove_file(&tmp_path);
        let bytes = bytes?;

        let verified = verify_and_install_artifact_bytes(
            expected_manifest_digest,
            terminal,
            desc,
            &bytes,
            require_executable_elf,
            host,
            sig_verifier,
            nix_verifier,
            cache_root,
            workspace_root,
        )?;
        installed.push(verified);
    }
    Ok(installed)
}

/// Execute a verified locally installed executable inside the local working directory
/// and dev-shell environment, passing post-`--` arguments kept strictly local.
pub fn execute_verified_artifact(
    artifact: &VerifiedArtifact,
    local_cwd: &Path,
    local_run_args: &[String],
) -> Result<i32> {
    let parent_env: BTreeMap<String, String> = std::env::vars().collect();
    let config_env =
        crate::offload::cargo_config::resolve_local_cargo_config_env(local_cwd, &parent_env);
    execute_verified_artifact_with_env(artifact, local_cwd, local_run_args, &config_env)
}

/// Execute a verified locally installed executable inside the local working directory
/// and dev-shell environment, populating Cargo's runtime `CARGO*` package metadata
/// variables and passing post-`--` arguments kept strictly local.
pub fn execute_verified_artifact_with_env(
    artifact: &VerifiedArtifact,
    local_cwd: &Path,
    local_run_args: &[String],
    cargo_env: &BTreeMap<String, String>,
) -> Result<i32> {
    execute_unless_cancelled(artifact, local_cwd, local_run_args, cargo_env, None)
}

pub(super) fn execute_unless_cancelled(
    artifact: &VerifiedArtifact,
    local_cwd: &Path,
    local_run_args: &[String],
    cargo_env: &BTreeMap<String, String>,
    cancelled: Option<&std::sync::atomic::AtomicBool>,
) -> Result<i32> {
    #[cfg(target_os = "linux")]
    use signal_hook::consts::{SIGCHLD, SIGINT, SIGTERM};
    if artifact.elf.is_none() && cfg!(target_os = "linux") {
        bail!(
            "refusing to execute unverified non-ELF artifact `{}`",
            artifact.installed_path.display()
        );
    }
    // Register before spawning so a fast child exit or a parent-only signal
    // cannot be lost between spawn and wait. The iterator owns its registrations.
    #[cfg(target_os = "linux")]
    let mut signals = signal_hook::iterator::Signals::new([SIGCHLD, SIGINT, SIGTERM])?;
    let mut attempt = 0u32;
    let mut child = loop {
        // The remote handler covers download and verification. Check only
        // after installing the child relay so the handoff has no signal gap.
        if cancelled.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst)) {
            bail!("cancelled before launching the verified artifact");
        }
        let mut cmd = Command::new(&artifact.installed_path);
        cmd.current_dir(local_cwd)
            .envs(cargo_env)
            .args(local_run_args);
        match cmd.spawn() {
            Ok(child) => break child,
            Err(err) if err.kind() == std::io::ErrorKind::ExecutableFileBusy && attempt < 10 => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(10 * u64::from(attempt)));
            }
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "failed to execute verified artifact `{}`",
                        artifact.installed_path.display()
                    )
                });
            }
        }
    };
    #[cfg(target_os = "linux")]
    let status = loop {
        use rustix::process::{Pid, Signal, kill_process};
        if let Some(status) = child.try_wait()? {
            break status;
        }
        // SIGCHLD wakes us to recheck this child. Until reaped its PID
        // cannot be reused, even if it exits while we forward a signal.
        for sig in signals.wait() {
            let signal = match sig {
                SIGINT => Signal::INT,
                SIGTERM => Signal::TERM,
                _ => continue,
            };
            if let Err(err) = kill_process(Pid::from_child(&child), signal)
                && err != rustix::io::Errno::SRCH
            {
                return Err(err).context("forward signal to verified artifact");
            }
        }
    };
    #[cfg(not(target_os = "linux"))]
    let status = child.wait()?;
    Ok(status.code().unwrap_or(1))
}

/// Prove that `cache_root` (and its resolved existing ancestor) stays strictly outside `workspace_root`.
pub fn validate_cache_root_outside_workspace(
    cache_root: &Path,
    workspace_root: &Path,
) -> Result<()> {
    let canon_ws = fs::canonicalize(workspace_root)
        .with_context(|| format!("canonicalize workspace root `{}`", workspace_root.display()))?;
    let resolved_cache = resolve_existing_prefix_canonical(cache_root)?;
    if resolved_cache.starts_with(&canon_ws) || canon_ws.starts_with(&resolved_cache) {
        bail!(
            "refusing artifact cache root `{}` overlapping local workspace checkout `{}` (§3.5 outside-workspace invariant)",
            cache_root.display(),
            canon_ws.display()
        );
    }
    Ok(())
}

fn ensure_real_dir_outside_workspace(dir: &Path, workspace_root: &Path) -> Result<()> {
    let canon_ws = fs::canonicalize(workspace_root)
        .with_context(|| format!("canonicalize workspace root `{}`", workspace_root.display()))?;
    if let Ok(meta) = fs::symlink_metadata(dir)
        && meta.file_type().is_symlink()
    {
        bail!(
            "refusing symlinked artifact directory `{}` (possible workspace escape)",
            dir.display()
        );
    }
    fs::create_dir_all(dir)
        .with_context(|| format!("create artifact directory `{}`", dir.display()))?;
    let canon_dir = fs::canonicalize(dir)
        .with_context(|| format!("canonicalize artifact directory `{}`", dir.display()))?;
    if canon_dir.starts_with(&canon_ws) || canon_ws.starts_with(&canon_dir) {
        bail!(
            "refusing artifact directory `{}` resolving inside workspace `{}`",
            canon_dir.display(),
            canon_ws.display()
        );
    }
    Ok(())
}

fn resolve_existing_prefix_canonical(path: &Path) -> Result<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut existing = abs.as_path();
    let mut tail = Vec::new();
    while !existing.exists() {
        if let Some(name) = existing.file_name() {
            tail.push(name.to_os_string());
        }
        let Some(parent) = existing.parent() else {
            break;
        };
        existing = parent;
    }
    let mut base = if existing.exists() {
        fs::canonicalize(existing)?
    } else {
        existing.to_path_buf()
    };
    for seg in tail.into_iter().rev() {
        base.push(seg);
    }
    Ok(base)
}

fn verify_elf_abi(name: &str, info: &ElfInspection, host_arch: &str) -> Result<()> {
    if !info.is_64 {
        bail!("refusing 32-bit ELF artifact `{name}` on 64-bit host `{host_arch}`");
    }
    let host_le = cfg!(target_endian = "little");
    if info.little_endian != host_le {
        bail!("refusing ELF artifact `{name}` with mismatched endianness");
    }
    let expected_machine = match host_arch {
        "x86_64" => EM_X86_64,
        "aarch64" => EM_AARCH64,
        other => bail!("unsupported host architecture `{other}` for ELF verification"),
    };
    if info.machine != expected_machine {
        bail!(
            "refusing ELF artifact `{name}`: ABI machine mismatch (e_machine={}, expected {expected_machine} for `{host_arch}`)",
            info.machine
        );
    }
    Ok(())
}

fn validate_artifact_name_and_rel_path(name: &str, rel_path: &str) -> Result<()> {
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name == "."
        || name == ".."
    {
        bail!("refusing unsafe artifact name `{name}`");
    }
    if rel_path.is_empty()
        || rel_path.starts_with('/')
        || rel_path.contains('\0')
        || rel_path.contains('\\')
    {
        bail!("refusing unsafe artifact relPath `{rel_path}`");
    }
    for comp in Path::new(rel_path).components() {
        if !matches!(comp, Component::Normal(_)) {
            bail!("refusing artifact relPath `{rel_path}` with traversal component");
        }
    }
    let ext_matches = |target: &str| {
        Path::new(rel_path)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case(target))
    };
    let has_forbidden_parent_dir = Path::new(rel_path).parent().is_some_and(|parent| {
        parent.components().any(|comp| {
            comp.as_os_str().to_str().is_some_and(|seg| {
                matches!(
                    seg,
                    "deps" | ".fingerprint" | "incremental" | "build" | "out"
                )
            })
        })
    });
    if ext_matches("rmeta") || ext_matches("rlib") || ext_matches("d") || has_forbidden_parent_dir {
        bail!(
            "refusing forbidden Cargo build intermediate artifact `{rel_path}` (only executables/assets allowed)"
        );
    }
    Ok(())
}

/// Extract the canonical `/nix/store/<32-nixbase32>-<name>` root from any `/nix/store/...` path.
pub fn extract_nix_store_root(path: &str) -> Result<Option<String>> {
    let Some(rest) = path.strip_prefix("/nix/store/") else {
        return Ok(None);
    };
    if rest.contains("..") || rest.contains('\0') || rest.contains('\\') {
        bail!("invalid /nix/store path traversal in `{path}`");
    }
    let root_entry = rest.split('/').next().unwrap_or("");
    let full_root = format!("/nix/store/{root_entry}");
    validate_nix_store_path_syntax(&full_root)?;
    Ok(Some(full_root))
}

fn validate_nix_store_path_syntax(store_root: &str) -> Result<()> {
    let Some(entry) = store_root.strip_prefix("/nix/store/") else {
        bail!("invalid Nix store path `{store_root}`: must start with `/nix/store/`");
    };
    if entry.contains('/') || entry.contains("..") || entry.len() < 34 {
        bail!("invalid Nix store root `{store_root}`");
    }
    let (hash_part, rest) = entry.split_at(32);
    if !rest.starts_with('-') || rest.len() < 2 {
        bail!("invalid Nix store root `{store_root}`: missing `-<name>`");
    }
    if !hash_part
        .bytes()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'z'))
    {
        bail!("invalid Nix store hash in `{store_root}`");
    }
    Ok(())
}

fn atomic_install_artifact(
    cache_root: &Path,
    workspace_root: &Path,
    sha256: &str,
    name: &str,
    bytes: &[u8],
    executable: bool,
) -> Result<PathBuf> {
    ensure_real_dir_outside_workspace(cache_root, workspace_root)?;
    let dest_dir = cache_root.join(sha256);
    ensure_real_dir_outside_workspace(&dest_dir, workspace_root)?;
    let dest_path = dest_dir.join(name);
    if let Ok(meta) = fs::symlink_metadata(&dest_path)
        && meta.file_type().is_symlink()
    {
        bail!(
            "refusing symlinked artifact destination `{}`",
            dest_path.display()
        );
    }

    let tmp_path = dest_dir.join(format!(".{name}.{}.tmp", uuid::Uuid::new_v4()));
    {
        let mut f = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)
            .with_context(|| format!("create temp artifact `{}`", tmp_path.display()))?;
        std::io::Write::write_all(&mut f, bytes)
            .with_context(|| format!("write temp artifact `{}`", tmp_path.display()))?;
        f.sync_all()
            .with_context(|| format!("fsync temp artifact `{}`", tmp_path.display()))?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if executable { 0o755 } else { 0o644 };
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(mode))
            .with_context(|| format!("chmod temp artifact `{}`", tmp_path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = executable;

    fs::rename(&tmp_path, &dest_path).with_context(|| {
        format!(
            "atomically install artifact `{}` -> `{}`",
            tmp_path.display(),
            dest_path.display()
        )
    })?;
    Ok(dest_path)
}

fn detect_local_cpu_features() -> BTreeSet<String> {
    let mut features = BTreeSet::new();
    #[cfg(target_os = "linux")]
    if let Ok(cpuinfo) = fs::read_to_string("/proc/cpuinfo") {
        for line in cpuinfo.lines() {
            if let Some((_, rhs)) = line.split_once(':') {
                let lhs = line.split(':').next().unwrap_or("").trim();
                if lhs == "flags" || lhs == "Features" {
                    for flag in rhs.split_whitespace() {
                        features.insert(flag.to_string());
                    }
                    break;
                }
            }
        }
    }
    features
}
